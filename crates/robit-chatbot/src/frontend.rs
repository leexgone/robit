//! Per-session Frontend implementation for Bot platforms.
//!
//! [`ChatbotFrontend`] implements [`robit_agent::frontend::Frontend`] for a
//! single chat (group or private). It buffers streaming `TextDelta` events and
//! flushes them in natural-boundary segments (so Markdown and code blocks
//! aren't cut mid-construct), sends a progress hint when tools run, and
//! delegates tool confirmation to the shared [`Confirmer`].
//!
//! Outbound shapes by capability (see [`crate::adapter::PlatformCaps`]):
//!
//! - **in-place edit**（`supports_edit && edits_in_place`，飞书卡片 `PATCH`）：首帧建卡，
//!   之后每次 flush 编辑同一条消息，载荷是**本回合累积全文**（`turn_text`）——PATCH 是整卡
//!   替换，只送增量会把已显示的前一段从屏幕上抹掉（设计 §6.6）。编辑失败**不回落 send**：
//!   本回合判死、内容留在累积里，只在回合收尾时最多补一条兜底。
//! - **alias edit**（`supports_edit && !edits_in_place`，robit-qq：它的 `edit_message` 忽略
//!   `msg_id` 退化成再发一条）：每次 flush 送**本次**缓冲，逐字节维持改动前的行为。
//! - **no edit**（微信）：一次 flush 分成长度受限的多条消息（见 `MAX_OUTBOUND_SEGMENTS`）。
//!
//! # Outbound inventory
//!
//! Every message a Bot sends goes through one of these paths — all of them end
//! up in the platform adapter, so a platform-level send budget covers them:
//!
//! | Path | Trigger | Must deliver? |
//! |---|---|---|
//! | `send_progress_hint` | first tool call of a turn (auto-approve only, once per turn; skipped on `edits_in_place` platforms once the turn's content card exists) | no (policy-dependent) |
//! | `flush_buffer` at `ToolCallRequested` | buffered text before a tool call | yes |
//! | `flush_buffer` at `TurnComplete` | final answer | yes |
//! | `flush_buffer` at `Error` | partial answer before an error | yes |
//! | Async-task hint | `ToolCallResult` with `is_pending` | yes |
//! | Error notice | `AgentEvent::Error` | yes |
//! | [`Confirmer::request`] | confirmation prompt, decision notice, timeout notice (manual mode) | yes |
//! | Slash-command replies (`/clear`, `/stop`, `/cancel`) | manager command handling | yes |
//! | Media sends (`send_media_message`) | `send_file` tool | yes |
//!
//! The progress hint is the only optional one, which is why it is the only
//! path that can be skipped under send-budget pressure.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use robit_agent::error::Result;
use robit_agent::event::AgentEvent;
use robit_agent::frontend::Frontend;
use robit_agent::tool::ToolCallInfo;
use tokio::sync::Mutex;

use crate::adapter::{HintPolicy, PlatformCaps, SendResult, UploadResult};
use crate::confirmer::Confirmer;
/// Abstracted message sending capability (platform-agnostic).
///
/// `ChatbotFrontend` talks to the platform through this trait rather than
/// `PlatformAdapter` directly, so the manager can supply a bridge that wraps
/// the concrete adapter.
#[async_trait]
pub trait PlatformSender: Send + Sync {
    /// Send a text message to a chat; returns the platform message ID.
    async fn send(&self, chat_id: &str, text: &str) -> Result<SendResult>;
    /// Send a text message that may be skipped when the platform cannot take
    /// it right now (`Ok(None)` = skipped, which is acceptable for hints).
    ///
    /// The default implementation is an ordinary [`Self::send`], so the
    /// behavior of every existing sender is unchanged.
    async fn send_best_effort(&self, chat_id: &str, text: &str) -> Result<Option<SendResult>> {
        self.send(chat_id, text).await.map(Some)
    }
    /// Edit a previously-sent message in place.
    async fn edit(&self, chat_id: &str, msg_id: &str, text: &str) -> Result<()>;
    /// Signal the chat's busy state (native typing indicator). Idempotent,
    /// best-effort, and must return promptly (see
    /// [`crate::adapter::PlatformAdapter::set_typing`] for the contract).
    /// Default: no-op — platforms without a native indicator are unchanged.
    async fn set_typing(&self, _chat_id: &str, _active: bool) -> Result<()> {
        Ok(())
    }
    /// Upload a file to the platform. Returns the platform file URL/ID.
    async fn upload_file(
        &self,
        chat_id: &str,
        file_path: &str,
        media_type: &str,
    ) -> Result<UploadResult>;
    /// Send a media message (image/file) to a chat.
    async fn send_media_message(
        &self,
        chat_id: &str,
        file_url: &str,
        file_name: &str,
        media_type: &str,
    ) -> Result<SendResult>;
    /// Platform capabilities (drives streaming strategy).
    fn capabilities(&self) -> PlatformCaps;
}

/// Platform extension for file/media operations.
///
/// Exposed to tools via `ToolContext.extensions` under key `"chatbot.platform_ext"`.
/// `ChatbotFrontend` implements this by delegating to its `PlatformSender`,
/// using the frontend's own `chat_id` internally.
#[async_trait]
pub trait PlatformExt: Send + Sync {
    /// Upload a local file to the platform. Returns the platform identifier.
    async fn upload_file(&self, file_path: &str, media_type: &str) -> Result<UploadResult>;
    /// Send an already-uploaded media file to the chat.
    async fn send_media_message(
        &self,
        file_url: &str,
        file_name: &str,
        media_type: &str,
    ) -> Result<SendResult>;
}

/// Per-session Frontend trait implementation for Bot platforms.
///
/// Each chat (group or private) gets its own `ChatbotFrontend` instance.
/// `TextDelta` events are buffered and flushed once at TurnComplete through
/// the shared outbound guard (content projection + length guard), so every
/// platform gets readable output — including plain-text platforms, whose
/// all-false features produce a plain-text projection.
pub struct ChatbotFrontend {
    /// The chat this frontend belongs to (`group:{id}` or `private:{id}`).
    pub chat_id: String,
    /// The session ID for database storage.
    pub session_id: String,
    /// Platform message sender (shared across all frontends).
    pub platform_sender: Arc<dyn PlatformSender>,
    /// Tool confirmation coordinator (shared).
    pub confirmer: Arc<Confirmer>,
    /// Database connection for persisting messages.
    pub db: Arc<Mutex<rusqlite::Connection>>,
    /// Buffer to accumulate text until TurnComplete.
    pub buffer: Mutex<String>,
    /// 本回合已产生的**全文**（设计 §6.6）：`buffer` 是"自上次 flush 起新增的部分"，
    /// `turn_text` 跨 flush 累积，回合结束（TurnComplete / Error / 硬中止）清零。
    /// 只有 `edits_in_place` 的平台会往里写——PATCH 整卡替换，载荷必须带全量。
    turn_text: Mutex<String>,
    /// 本回合的 in-place 编辑是否已经判死：**只有"这条写不进去"族**才置位
    /// （`AgentError::is_conversation_not_ready()`，即飞书适配器的
    /// `OutboundKind::Unusable` / 不可写族）。瞬态与未知族**不置位**，下一次 flush 再试
    /// （设计 §6.3:186 / plan Task 11 Step 4.5，评审 I-2）。
    edit_broken: Mutex<bool>,
    /// 已经**成功交到适配器手上**的回合正文标量数（评审 I-2 末条）。
    ///
    /// 回合收尾的兜底只能补"`full` 里还没显示过的那一段"——否则已经贴在屏幕上的
    /// 前缀会被再印一遍。整卡替换平台上"一次成功的 send/edit = 交出去的那一段全部上屏"
    /// （适配器自己保证溢出续卡把尾巴送完），所以这里就是那次载荷的标量数。
    displayed: Mutex<usize>,
    /// ID of the last message sent (for edit-based updates, e.g., replacing a
    /// progress hint with the actual response).
    pub last_msg_id: Mutex<Option<String>>,
    /// Whether a progress hint has already been sent this turn (rate limit).
    pub progress_hint_sent: Mutex<bool>,
    /// How progress hints should be delivered on this platform
    /// (see [`HintPolicy`]). Defaults to [`HintPolicy::Always`]; the manager
    /// overrides it with the platform's policy.
    pub hint_policy: HintPolicy,
    /// Resolved typing policy (manager wires `platform.typing_enabled()`).
    /// `false` = the platform hook is never called.
    pub typing_enabled: bool,
    /// Desired typing state; dedupes hook calls (agent events re-assert
    /// constantly, the platform must only see transitions).
    typing_on: Mutex<bool>,
    /// ThinkingDelta events seen this turn, counted for a single end-of-turn
    /// summary log (per-delta logging would flood the log file).
    pub thinking_deltas: AtomicUsize,
    /// Total bytes of ThinkingDelta text seen this turn (same purpose).
    pub thinking_bytes: AtomicUsize,
    /// Auto-approve all tool calls.
    pub auto_approve: bool,
    /// True while a turn is in flight (first delta/tool event → TurnComplete
    /// or Error). Shared with the manager's `AgentHandle` so the idle-session
    /// cleanup never evicts a session mid-turn (H3).
    pub busy: Arc<AtomicBool>,
}

impl ChatbotFrontend {
    /// Create a new `ChatbotFrontend` for `chat_id`.
    pub fn new(
        chat_id: String,
        session_id: String,
        platform_sender: Arc<dyn PlatformSender>,
        confirmer: Arc<Confirmer>,
        db: Arc<Mutex<rusqlite::Connection>>,
        auto_approve: bool,
    ) -> Self {
        Self {
            chat_id,
            session_id,
            platform_sender,
            confirmer,
            db,
            buffer: Mutex::new(String::new()),
            turn_text: Mutex::new(String::new()),
            edit_broken: Mutex::new(false),
            displayed: Mutex::new(0),
            last_msg_id: Mutex::new(None),
            progress_hint_sent: Mutex::new(false),
            hint_policy: HintPolicy::Always,
            typing_enabled: false,
            typing_on: Mutex::new(false),
            thinking_deltas: AtomicUsize::new(0),
            thinking_bytes: AtomicUsize::new(0),
            auto_approve,
            busy: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Override the platform's default progress-hint policy.
    pub fn with_hint_policy(mut self, policy: HintPolicy) -> Self {
        self.hint_policy = policy;
        self
    }

    /// Override the typing policy (manager wires `platform.typing_enabled()`).
    pub fn with_typing_enabled(mut self, enabled: bool) -> Self {
        self.typing_enabled = enabled;
        self
    }

    /// Transition the desired typing state; calls the platform hook only on
    /// change. Never fails the turn: hook errors are logged and swallowed.
    async fn set_typing_state(&self, on: bool) {
        if !self.typing_enabled {
            return;
        }
        let mut cur = self.typing_on.lock().await;
        if *cur == on {
            return;
        }
        *cur = on;
        tracing::debug!(
            "[chatbot] typing {}: chat_id='{}'",
            if on { "on" } else { "off" },
            self.chat_id
        );
        if let Err(e) = self.platform_sender.set_typing(&self.chat_id, on).await {
            tracing::warn!(
                "[chatbot] set_typing({}) failed: chat_id='{}', error={}",
                on,
                self.chat_id,
                e
            );
        }
    }

    /// Light the busy indicator right after a user turn was successfully
    /// injected (manager calls this). Earliest correct point — covers the
    /// LLM first-token latency before any agent event arrives.
    pub async fn notify_turn_started(&self) {
        self.set_typing_state(true).await;
    }

    /// 回合结束（TurnComplete / Error / manager 硬中止）时清零**全部**回合级状态。
    ///
    /// 为什么这里只有一份清单：Task 11 评审前，三个调用点各自手抄一遍且**字段集不一致**
    /// （Error 与 abort 两处漏了 `progress_hint_sent`，硬中止不发任何完成事件，于是提示位
    /// 一路挂到下一回合，之后永远没有进度提示）。收成一处，日后加字段只需要改这里。
    ///
    /// 行为差异（`edits_in_place = false` 的平台，即 QQ/微信）与要进 CHANGELOG 的措辞见
    /// 设计 §6.6 r19 与 Task 12 的 CHANGELOG 草案；`flush_buffer` 的分族判据同在 §6.6 r19。
    async fn reset_turn_state(&self) {
        *self.progress_hint_sent.lock().await = false;
        *self.last_msg_id.lock().await = None;
        *self.turn_text.lock().await = String::new();
        *self.edit_broken.lock().await = false;
        *self.displayed.lock().await = 0;
    }

    /// Force the busy indicator off when a turn ends **without any completion
    /// event** — the manager's hard-abort path (drain stage 3) kills the task
    /// before it can emit `TurnComplete`, so the F2 hook never runs. Without
    /// this the platform's typing refresh loop would stay lit indefinitely.
    /// Idempotent (deduped by [`Self::set_typing_state`]); also clears `busy`
    /// so session bookkeeping stays consistent.
    pub async fn notify_turn_aborted(&self) {
        self.busy.store(false, Ordering::Relaxed);
        self.reset_turn_state().await;
        self.set_typing_state(false).await;
    }

    /// Save an assistant message to the database.
    async fn save_assistant_message(&self, content: &str) {
        let db = self.db.lock().await;
        // Don't save empty messages - they cause problems with LLM API
        if content.is_empty() {
            tracing::debug!("Not saving empty assistant message to DB");
            return;
        }
        match robit_agent::storage::insert_message(
            &db,
            &self.session_id,
            "assistant",
            content,
            None,
            None,
            None,
            None,
        ) {
            Ok(_) => {
                tracing::debug!(
                    "Saved assistant message to DB: session_id={}",
                    self.session_id
                );
                let _ = robit_agent::storage::touch_session(&db, &self.session_id);
            }
            Err(e) => tracing::warn!("Failed to save assistant message: {}", e),
        }
    }

    /// Save a user message to the database (called from manager).
    pub async fn save_user_message(&self, content: &str) {
        self.save_user_message_with_source(content, None).await;
    }

    /// Save a user message with an origin marker. `source` is `None` for real
    /// platform messages, or a label (e.g. "scheduler") for host-injected
    /// turns so the archive can distinguish them (H1).
    pub async fn save_user_message_with_source(&self, content: &str, source: Option<&str>) {
        let db = self.db.lock().await;
        match robit_agent::storage::insert_message(
            &db,
            &self.session_id,
            "user",
            content,
            None,
            None,
            None,
            source,
        ) {
            Ok(_) => {
                tracing::debug!("Saved user message to DB: session_id={}", self.session_id);
                let _ = robit_agent::storage::touch_session(&db, &self.session_id);
            }
            Err(e) => tracing::warn!("Failed to save user message: {}", e),
        }
    }

    /// Append a delta to the buffer (no streaming send, just accumulate).
    /// For QQ Bot, we send the full sanitized message at TurnComplete to
    /// avoid duplicate messages and ensure proper Markdown handling.
    async fn append_delta(&self, delta: &str) {
        let mut buffer = self.buffer.lock().await;
        buffer.push_str(delta);
    }

    /// Emit one log line summarizing this turn's (unrendered) thinking deltas,
    /// then reset the counters. No-op if no thinking arrived.
    fn log_thinking_summary(&self) {
        let deltas = self.thinking_deltas.swap(0, Ordering::Relaxed);
        let bytes = self.thinking_bytes.swap(0, Ordering::Relaxed);
        if deltas > 0 {
            tracing::trace!(
                "[chatbot] thinking deltas received (not rendered): chat_id='{}', deltas={}, bytes={}",
                self.chat_id, deltas, bytes
            );
        }
    }

    /// Flush the buffer: take all accumulated text, sanitize it, send it, and save to DB.
    /// `final_flush` = 这一次是回合的收尾（TurnComplete / Error），写不进去才允许补兜底。
    async fn flush_buffer(&self, final_flush: bool) {
        let caps = self.platform_sender.capabilities();

        // 整卡替换的平台（飞书 `PATCH`：请求体就是卡片的新内容，没写的部分从屏幕上消失）
        // 走回合级累积，见 [`Self::flush_in_place`] 与设计 §6.6。另外两族保持改动前的语义
        // 一个字节不变：QQ 的 `edit_message` 忽略 msg_id、退化成再发一条
        // （`crates/robit-qq/src/platform.rs:397-403`），带全量会把前一段重复印一遍；
        // 微信根本不能编辑，走分段 send。
        if caps.supports_edit && caps.edits_in_place {
            self.flush_in_place(&caps, final_flush).await;
            return;
        }

        let mut buffer = self.buffer.lock().await;
        if buffer.is_empty() {
            return;
        }
        let text = std::mem::take(&mut *buffer);
        drop(buffer);

        tracing::trace!(
            "[chatbot] flush_buffer: chat_id='{}', text_len={}",
            self.chat_id,
            text.len()
        );

        // Shared outbound guard: content projection (platform readability)
        // followed by the length guard. Projection runs on EVERY platform —
        // all-false features mean plain-text projection, not "skip". It is
        // idempotent, so the adapter calling `prepare_outbound` again on each
        // segment is a byte-level no-op.
        let outbound = prepare_outbound(&text, &caps);

        let mut last_msg_id = self.last_msg_id.lock().await;

        if caps.supports_edit {
            // Edit-capable platforms keep the single-message model: the first
            // message of the turn is edited in place into the final answer.
            // （`edits_in_place = false` 的一族：载荷仍是**本次**缓冲，旧语义。）
            let prepared = &outbound.segments[0];
            match last_msg_id.clone() {
                Some(msg_id) => {
                    if self
                        .platform_sender
                        .edit(&self.chat_id, &msg_id, prepared)
                        .await
                        .is_err()
                    {
                        // Edit failed, fall back to send.
                        if let Ok(res) = self.platform_sender.send(&self.chat_id, prepared).await {
                            *last_msg_id = Some(res.msg_id);
                        }
                    }
                }
                None => match self.platform_sender.send(&self.chat_id, prepared).await {
                    Ok(res) => {
                        *last_msg_id = Some(res.msg_id);
                        tracing::trace!(
                            "[chatbot] reply sent: chat_id='{}', msg_len={}",
                            self.chat_id,
                            prepared.len()
                        );
                    }
                    Err(e) => tracing::warn!(
                        "[chatbot] failed to send reply to platform: chat_id='{}', error={}",
                        self.chat_id,
                        e
                    ),
                },
            }
        } else {
            // No in-place edit: a long answer must be split into bounded
            // segments. Truncating a single message would silently drop the
            // tail of the reply.
            if outbound.truncated {
                tracing::warn!(
                    "[chatbot] reply truncated after {} segments: chat_id='{}', text_len={}",
                    MAX_OUTBOUND_SEGMENTS,
                    self.chat_id,
                    text.chars().count()
                );
            }
            for segment in &outbound.segments {
                match self.platform_sender.send(&self.chat_id, segment).await {
                    Ok(res) => {
                        *last_msg_id = Some(res.msg_id);
                        tracing::trace!(
                            "[chatbot] reply segment sent: chat_id='{}', msg_len={}",
                            self.chat_id,
                            segment.len()
                        );
                    }
                    Err(e) => {
                        tracing::warn!(
                            "[chatbot] failed to send reply segment: chat_id='{}', error={}",
                            self.chat_id,
                            e
                        );
                        break;
                    }
                }
            }
        }

        // Save the original (un-truncated) message to database
        if !text.is_empty() {
            self.save_assistant_message(&text).await;
        }
    }

    /// 整卡替换平台（`edits_in_place`）的 flush，设计 §6.6 + §2 反目标。
    ///
    /// 三条口径：
    /// 1. **回合内累积**：`buffer` 每次 flush 清空，`turn_text` 保留到回合结束；编辑载荷
    ///    取 `turn_text` 的全量（不是本次增量），否则已显示的前一段会被 PATCH 抹掉。
    ///    长度/投影闸门仍只有 [`prepare_outbound`] 一处出口——但**溢出时把完整全文交给
    ///    适配器**（`truncated=true` 即触发）：整卡替换平台上"一次成功的 send/edit = 那
    ///    一整段全部上屏"由适配器保证（它会溢出续卡），基座若在交接前就砍掉尾巴，尾巴是
    ///    被物理销毁的，任何适配器侧的补救都拿不回来。不溢出时载荷与改前逐字节相同。
    /// 2. **编辑失败按错误族分流，不是"任何 Err 都判死"**（评审 I-2）：
    ///    `is_conversation_not_ready()` ⇒ 这条写不进去，判死本回合编辑，之后不再对它刷
    ///    PATCH（适配器侧也会零请求拒）；其余（限流 / internal / 未知 / 传输层）⇒ 瞬态，
    ///    本次 PATCH 作废、下一次 flush 继续试，与设计 §6.3:186 及"适配器自己
    ///    `Attempt::Rejected(err, None)` 绝不判死"的口径对齐。
    /// 3. **收尾兜底只补没上屏的那一段**：`displayed` 记账已成功交给适配器的字符数，
    ///    收尾时 `turn_text` 里 `skip(displayed)` 之后的残余才发出去；全都在屏幕上就一条
    ///    都不发。一次回合最多一条兜底（发完 `turn_text` 在收尾处清零，再来一次空转）。
    async fn flush_in_place(&self, caps: &PlatformCaps, final_flush: bool) {
        let mut buffer = self.buffer.lock().await;
        let text = std::mem::take(&mut *buffer);
        drop(buffer);
        if text.is_empty() && !final_flush {
            // 没有新增内容、又不是回合收尾：无事可做（与"空缓冲直接返回"的旧形状一致）。
            return;
        }
        if !text.is_empty() {
            self.turn_text.lock().await.push_str(&text);
        }
        let full = self.turn_text.lock().await.clone();
        if full.is_empty() {
            // 整个回合一个字都没吐：不发空卡片。
            return;
        }
        tracing::trace!(
            "[chatbot] flush_buffer(in_place): chat_id='{}', delta_len={}, turn_len={}",
            self.chat_id,
            text.len(),
            full.chars().count()
        );
        // 评审 C-1：**只有真的砍到东西**时才把未截断的全文交给适配器。
        //
        // 编辑型 caps 上 `prepare_outbound` 只截断不分段，所以 `segments[0]` 就是"砍完的
        // 首卡"，尾巴在这一刀里物理消失 ⇒ 适配器侧无论怎么写都补不回续卡。改成溢出时
        // 传全量，让适配器（`outbound_budget::shrink_to_card_budget` → 同一个
        // `prepare_outbound`）自己切第一张、并把尾巴送成续卡。
        //
        // 长度闸门仍然只在 `prepare_outbound` 收口，且**没溢出时载荷与改动前逐字节相同**
        // （`full` 未溢出 ⇒ `segments[0] == 投影结果`，适配器再走一遍是幂等 no-op），
        // 所以对不重复过闸门的第三方适配器也是零行为差异。
        let outbound = prepare_outbound(&full, caps);
        let prepared = if outbound.truncated {
            tracing::warn!(
                "[chatbot] 回合正文超出单卡预算，交完整全文由适配器溢出续卡: chat_id='{}', turn_len={}, cap={}",
                self.chat_id,
                full.chars().count(),
                caps.max_message_length
            );
            full.clone()
        } else {
            outbound.segments.into_iter().next().unwrap_or_default()
        };

        let mut last_msg_id = self.last_msg_id.lock().await;
        let mut broken = self.edit_broken.lock().await;
        let mut displayed = self.displayed.lock().await;
        let full_chars = full.chars().count();
        let mut written = false;

        if *broken {
            tracing::debug!(
                "[chatbot] 本回合编辑已判死，剩余 {} 字随回合累积等待收尾: chat_id='{}'",
                full.chars().count(),
                self.chat_id
            );
        } else if let Some(msg_id) = last_msg_id.clone() {
            match self
                .platform_sender
                .edit(&self.chat_id, &msg_id, &prepared)
                .await
            {
                Ok(()) => {
                    written = true;
                    *displayed = full_chars;
                }
                // 评审 I-2：**按族处置**，不是一律判死。
                // - `is_rate_limited()` ⇒ 真瞬态（单卡 5 QPS 一撞就是这一族）：这次 PATCH
                //   作废，下一次 flush 再试（设计 §6.3:186 / plan Task 11 Step 4.5）。
                // - `is_conversation_not_ready()` ⇒ 适配器明说"这条写不进去"（飞书的
                //   `OutboundKind::Unusable`）：等/重启/原样重发同样无效，判死本回合编辑。
                // - 其余（internal / 未知 / 传输层）⇒ 按瞬态处理，与适配器自己
                //   `Attempt::Rejected(err, None)` "绝不判死"的选择对齐。
                Err(e) if e.is_conversation_not_ready() => {
                    *broken = true;
                    tracing::warn!(
                        "[chatbot] in-place edit refused（写不进去族 ⇒ 本回合判死，不回落 send）: chat_id='{}', msg_id='{}', error={}",
                        self.chat_id, msg_id, e
                    );
                }
                Err(e) => tracing::warn!(
                    "[chatbot] in-place edit 瞬态失败（不判死，下一次 flush 再试）: chat_id='{}', msg_id='{}', error={}",
                    self.chat_id, msg_id, e
                ),
            }
        } else {
            // 回合首帧：这条 send 是**建卡**，不是兜底（卡片还不存在，无从编辑）。
            match self.platform_sender.send(&self.chat_id, &prepared).await {
                Ok(res) => {
                    *last_msg_id = Some(res.msg_id);
                    written = true;
                    *displayed = full_chars;
                    tracing::trace!(
                        "[chatbot] card created: chat_id='{}', msg_len={}",
                        self.chat_id,
                        prepared.len()
                    );
                }
                Err(e) => tracing::warn!(
                    "[chatbot] failed to create card: chat_id='{}', error={}",
                    self.chat_id,
                    e
                ),
            }
        }

        if !written && final_flush {
            // 兜底只补**还没上屏**的那一段（评审 I-2 末条）：整卡替换平台上，
            // 已经成功过一次就说明前 `displayed` 个标量已经在屏幕上，重发整串会把
            // 已显示的前缀印两遍。全都在屏幕上 ⇒ 一条都不发。
            let remainder: String = full.chars().skip(*displayed).collect();
            if remainder.trim().is_empty() {
                tracing::debug!(
                    "[chatbot] 回合收尾：已显示部分不必重复，无需兜底: chat_id='{}', displayed={}",
                    self.chat_id,
                    *displayed
                );
            } else {
                match self.platform_sender.send(&self.chat_id, &remainder).await {
                    Ok(res) => {
                        *last_msg_id = Some(res.msg_id);
                        *displayed = full_chars;
                        tracing::warn!(
                            "[chatbot] 编辑不可用，回合收尾补发未显示的 {} 字: chat_id='{}'",
                            remainder.chars().count(),
                            self.chat_id
                        );
                    }
                    Err(e) => tracing::warn!(
                        "[chatbot] 兜底发送也失败: chat_id='{}', error={}",
                        self.chat_id,
                        e
                    ),
                }
            }
        }

        // Save the original (un-truncated) message to database
        if !text.is_empty() {
            self.save_assistant_message(&text).await;
        }
    }

    /// Send a brief progress hint. Only sends once per turn to avoid spam.
    ///
    /// Delivery follows [`ChatbotFrontend::hint_policy`]: `Off` skips entirely,
    /// `BestEffort` skips silently when the platform's send budget is
    /// saturated, `Always` is an ordinary (queued) send.
    async fn send_progress_hint(&self, tool_name: &str) {
        // 整卡替换的平台上，本回合已经有一张内容卡（`ToolCallRequested` 先 flush 后发提示，
        // 模型在第一个工具调用前吐过文本时就是这种顺序）：这时发提示只有两种坏结果——
        // 覆盖 `last_msg_id` 让后续 PATCH 打到提示那条（开场文本被印两遍、内容卡冻在旧
        // 前缀上），或者留一条永远不会被改写的独立提示消息。用户已经看得见正文在流，
        // 提示的价值没了 ⇒ 直接跳过（§2 反目标：能不发消息就不发）。
        //
        // QQ / 微信不受影响：这个 early-return 只在 `edits_in_place` 上判定，而
        // `PlatformCaps::qq()` / `wechat()` 该位为 false（走 `Default`，见 adapter.rs 的
        // `qq()` 注释）。QQ 即便走到"提示抢卡"的顺序也无所谓：它的 `edit_message` 忽略
        // `msg_id`、永远再发一条新消息（`crates/robit-qq/src/platform.rs:397-403`），
        // 所以消息集合与顺序与 `last_msg_id` 指向谁无关。
        if self.platform_sender.capabilities().edits_in_place
            && self.last_msg_id.lock().await.is_some()
        {
            tracing::trace!(
                "[chatbot] progress hint skipped (回合已有内容卡): chat_id='{}', tool='{}'",
                self.chat_id,
                tool_name
            );
            return;
        }

        if self.hint_policy == HintPolicy::Off {
            tracing::trace!(
                "[chatbot] progress hint suppressed by policy: chat_id='{}', tool='{}'",
                self.chat_id,
                tool_name
            );
            return;
        }

        let mut sent = self.progress_hint_sent.lock().await;
        if *sent {
            return;
        }
        *sent = true;
        drop(sent);

        let hint = match tool_name {
            "bash" => "🔧 正在执行命令...".to_string(),
            "read" => "📖 正在读取文件...".to_string(),
            "write" => "✏️ 正在写入文件...".to_string(),
            "edit" => "✏️ 正在编辑文件...".to_string(),
            "grep" => "🔍 正在搜索...".to_string(),
            "find" => "🔍 正在查找...".to_string(),
            _ => "🔧 正在处理...".to_string(),
        };

        if self.hint_policy == HintPolicy::BestEffort {
            match self
                .platform_sender
                .send_best_effort(&self.chat_id, &hint)
                .await
            {
                Ok(Some(res)) => {
                    *self.last_msg_id.lock().await = Some(res.msg_id);
                    tracing::trace!(
                        "[chatbot] progress hint sent: chat_id='{}', tool='{}'",
                        self.chat_id,
                        tool_name
                    );
                }
                Ok(None) => tracing::trace!(
                    "[chatbot] progress hint skipped (platform throttled): chat_id='{}', tool='{}'",
                    self.chat_id,
                    tool_name
                ),
                Err(e) => tracing::warn!(
                    "[chatbot] failed to send progress hint: chat_id='{}', tool='{}', error={}",
                    self.chat_id,
                    tool_name,
                    e
                ),
            }
            return;
        }

        match self.platform_sender.send(&self.chat_id, &hint).await {
            Ok(res) => {
                *self.last_msg_id.lock().await = Some(res.msg_id);
                tracing::trace!(
                    "[chatbot] progress hint sent: chat_id='{}', tool='{}'",
                    self.chat_id,
                    tool_name
                );
            }
            Err(e) => tracing::warn!(
                "[chatbot] failed to send progress hint: chat_id='{}', tool='{}', error={}",
                self.chat_id,
                tool_name,
                e
            ),
        }
    }
}

#[async_trait]
impl Frontend for ChatbotFrontend {
    async fn on_event(&self, event: AgentEvent) -> Result<()> {
        match event {
            AgentEvent::TextDelta(delta) => {
                self.busy.store(true, Ordering::Relaxed);
                self.set_typing_state(true).await;
                self.append_delta(&delta).await;
            }
            AgentEvent::ThinkingDelta(delta) => {
                self.busy.store(true, Ordering::Relaxed);
                self.set_typing_state(true).await;
                // Silent by design: thinking text is long-form and would
                // flood the platform's message segmentation (QQ 等消息长度
                // 受限)，Bot 面本轮不渲染思考过程。
                // Count only — a per-delta trace line floods the log file;
                // `log_thinking_summary` emits one line at end of turn.
                self.thinking_deltas.fetch_add(1, Ordering::Relaxed);
                self.thinking_bytes
                    .fetch_add(delta.len(), Ordering::Relaxed);
            }
            AgentEvent::ToolCallRequested { name, .. } => {
                self.busy.store(true, Ordering::Relaxed);
                self.set_typing_state(true).await;
                tracing::trace!(
                    "[chatbot] ToolCallRequested received: chat_id='{}', tool='{}' (auto_approve={})",
                    self.chat_id, name, self.auto_approve
                );
                // Flush any buffered text before showing tool progress.
                self.flush_buffer(false).await;
                // In auto-approve mode, send a progress hint so the user knows
                // the bot is working. In manual mode, the Confirmer already
                // sends a confirm prompt — no extra hint needed.
                if self.auto_approve {
                    self.send_progress_hint(&name).await;
                }
            }
            AgentEvent::ToolCallResult {
                tool_call_id,
                ref result,
            } => {
                // Async task started: in manual mode (no progress hint was
                // sent for this call) tell the user the task is running in the
                // background. In auto-approve mode the ToolCallRequested hint
                // already covered "working on it".
                if result.is_pending && !self.auto_approve {
                    let task_id = result.pending_task_id.as_deref().unwrap_or("?");
                    let msg = format!("🎨 后台任务已启动(task_id={}),完成后自动通知", task_id);
                    if let Err(e) = self.platform_sender.send(&self.chat_id, &msg).await {
                        tracing::warn!(
                            "[chatbot] failed to send async-task hint: chat_id='{}', error={}",
                            self.chat_id,
                            e
                        );
                    }
                }
                // Tool outputs are internal; the user only sees the final text
                // reply. Traced for diagnostics.
                tracing::trace!(
                    "[chatbot] ToolCallResult received: chat_id='{}', tool_call_id='{}', is_pending={}, is_error={}, content_len={}",
                    self.chat_id, tool_call_id, result.is_pending, result.is_error, result.content.len()
                );
            }
            AgentEvent::TurnComplete => {
                tracing::trace!(
                    "[chatbot] TurnComplete received: chat_id='{}', flushing buffered reply",
                    self.chat_id
                );
                self.flush_buffer(true).await;
                self.log_thinking_summary();
                self.reset_turn_state().await;
                self.busy.store(false, Ordering::Relaxed);
                self.set_typing_state(false).await;
            }
            AgentEvent::Error(e) => {
                tracing::trace!(
                    "[chatbot] Error received: chat_id='{}', error={}",
                    self.chat_id,
                    e
                );
                self.flush_buffer(true).await;
                self.log_thinking_summary();
                // Error 同样是回合结束，状态一次清干净（含提示位，见 `reset_turn_state`）。
                self.reset_turn_state().await;
                self.busy.store(false, Ordering::Relaxed);
                self.set_typing_state(false).await;
                let msg = format!("❌ Error: {}", e);
                if let Err(send_err) = self.platform_sender.send(&self.chat_id, &msg).await {
                    tracing::warn!(
                        "[chatbot] failed to send error message to platform: chat_id='{}', error={}",
                        self.chat_id, send_err
                    );
                }
            }
            AgentEvent::SkillTriggered { ref name, .. } => {
                tracing::trace!(
                    "[chatbot] SkillTriggered received (silent by design): chat_id='{}', skill='{}'",
                    self.chat_id, name
                );
            }
            AgentEvent::ContextInfo { ref report, mode } => {
                // 兜底路径（范式 P3）：主路径是 Manager 层本地读 ContextWatcher
                // 直接回复，不进 Agent。这里只服务「宿主把 `/context` 原样
                // 转发进来」的场景。先 flush 已在流式的回合文本，避免报告
                // 与回复混成一条消息。回合还没结束 ⇒ 非收尾 flush。
                self.flush_buffer(false).await;
                let text = report.render(mode);
                if let Err(e) = self.platform_sender.send(&self.chat_id, &text).await {
                    tracing::warn!(
                        "[chatbot] failed to send context report: chat_id='{}', error={}",
                        self.chat_id,
                        e
                    );
                }
            }
            AgentEvent::AsyncToolCompleted {
                task_id,
                tool_call_id,
                result,
            } => {
                // Silent: the Agent wakes the LLM, whose reply is delivered
                // via TextDelta and flushed to the chat as usual. Traced so
                // completion is observable in logs.
                tracing::trace!(
                    "[chatbot] AsyncToolCompleted: chat_id='{}', task_id='{}', tool_call_id='{}', is_error={}",
                    self.chat_id, task_id, tool_call_id, result.is_error
                );
            }
            AgentEvent::ScheduledTaskFired { task_id, title } => {
                // Silent: the injected turn's reply is delivered via TextDelta
                // as usual. Traced so fires are observable in logs.
                tracing::trace!(
                    "[chatbot] ScheduledTaskFired: chat_id='{}', task_id='{}', title='{}'",
                    self.chat_id,
                    task_id,
                    title
                );
            }
            AgentEvent::SubagentUpdate {
                ref parent_tool_call_id,
                ref subagent_id,
                ref label,
                phase,
                ref summary,
            } => {
                // M1: traced only. IM has no cheap place to put a nested progress
                // stream — every extra message costs outbound quota and edits are
                // rate-limited, so child progress stays invisible until M3 decides
                // how it folds into the existing progress line. Same "safe to
                // ignore" discipline the event doc promises
                // (`robit-agent/src/event.rs`, SubagentUpdate).
                tracing::trace!(
                    "[chatbot] SubagentUpdate: chat_id='{}', parent_tool_call_id='{}', subagent_id='{}', label='{}', phase={:?}, summary='{}'",
                    self.chat_id,
                    parent_tool_call_id,
                    subagent_id,
                    label,
                    phase,
                    summary
                );
            }
        }
        Ok(())
    }

    async fn request_tool_confirmation(&self, info: &ToolCallInfo) -> Result<bool> {
        if self.auto_approve {
            // Immediate decision — pausing here would only flicker the
            // indicator (cancel + re-send) for no user-visible benefit.
            return self
                .confirmer
                .request(&self.chat_id, info, self.auto_approve)
                .await;
        }
        // Manual mode: while waiting for the user's reply the agent is idle,
        // so the busy indicator must not claim "typing". Re-light after the
        // decision (approve / reject / timeout alike); the turn-end event
        // turns it off again.
        self.set_typing_state(false).await;
        let decision = self
            .confirmer
            .request(&self.chat_id, info, self.auto_approve)
            .await;
        self.set_typing_state(true).await;
        decision
    }
}

#[async_trait]
impl PlatformExt for ChatbotFrontend {
    async fn upload_file(&self, file_path: &str, media_type: &str) -> Result<UploadResult> {
        self.platform_sender
            .upload_file(&self.chat_id, file_path, media_type)
            .await
    }

    async fn send_media_message(
        &self,
        file_url: &str,
        file_name: &str,
        media_type: &str,
    ) -> Result<SendResult> {
        self.platform_sender
            .send_media_message(&self.chat_id, file_url, file_name, media_type)
            .await
    }
}

// Outbound length handling is delegated to the public `outbound` module so
// that adapter direct-send paths share the exact same logic.  The constants
// and helpers that used to live here are now in `crate::outbound`.
use crate::outbound::{prepare_outbound, MAX_OUTBOUND_SEGMENTS};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::MarkdownFeatures;
    use std::sync::Mutex as StdMutex;

    /// `edit` 的失败族（评审 I-2：基座必须按族处置，不能一律判死）。
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum EditFail {
        /// 编辑总是成功
        Never,
        /// `RateLimited` —— 真瞬态，下一次 flush 该再试
        Transient,
        /// `InternalError` —— 未知/内部/传输层，同样按瞬态处理
        Internal,
        /// `ConversationNotReady` —— "这条写不进去"，这才是要判死的族
        Refused,
    }

    struct MockSender {
        sent: StdMutex<Vec<(String, String)>>,
        edits: StdMutex<Vec<(String, String, String)>>,
        caps: PlatformCaps,
        /// When true, `send_best_effort` reports "skipped" (budget saturated).
        skip_best_effort: bool,
        /// Recorded `set_typing` transitions, in order.
        typing: StdMutex<Vec<(String, bool)>>,
        /// When true, `set_typing` records the call then returns an error.
        fail_typing: bool,
        /// `edit` 的失败族（记的是**尝试**，含失败的那次）。
        fail_edit: EditFail,
        /// 判死族生效**之前**允许几次 `edit` 真的成功（0 = 一上来就失败；
        /// 1 = "先成功一次把内容推上屏、之后写不进去"那个形状）。
        ok_first: usize,
    }

    impl MockSender {
        fn new_with_edit(edit: bool) -> Arc<Self> {
            Self::new_full(edit, false)
        }

        fn new_full(edit: bool, skip_best_effort: bool) -> Arc<Self> {
            Arc::new(Self {
                sent: StdMutex::new(Vec::new()),
                edits: StdMutex::new(Vec::new()),
                skip_best_effort,
                typing: StdMutex::new(Vec::new()),
                fail_typing: false,
                fail_edit: EditFail::Never,
                caps: PlatformCaps {
                    supports_edit: edit,
                    returns_msg_id: true,
                    supports_markdown: true,
                    markdown_features: MarkdownFeatures::qq(),
                    supports_images: true,
                    supports_files: true,
                    max_upload_size: 20 * 1024 * 1024,
                    progress_hints: HintPolicy::Always,
                    ..Default::default()
                },
                ok_first: usize::MAX,
            })
        }
        /// WeChat-style sender: plain-text caps, no in-place edit.
        fn new_wechat() -> Arc<Self> {
            Arc::new(Self {
                sent: StdMutex::new(Vec::new()),
                edits: StdMutex::new(Vec::new()),
                skip_best_effort: false,
                typing: StdMutex::new(Vec::new()),
                fail_typing: false,
                fail_edit: EditFail::Never,
                caps: PlatformCaps::wechat(),
                ok_first: usize::MAX,
            })
        }
        /// Feishu-shaped sender: 生产 caps（`supports_edit` **且** `edits_in_place`），
        /// 编辑一律成功。用 `PlatformCaps::feishu()` 而不是手搓，口径就钉在基座取值上。
        fn new_feishu() -> Arc<Self> {
            Self::new_feishu_editing(true)
        }
        /// 同上，但 `edit` 回 `RateLimited`（Task 11 Step 4.5 的用例形状）。
        fn new_feishu_edit_failing() -> Arc<Self> {
            Self::new_feishu_editing(false)
        }
        fn new_feishu_editing(edit_ok: bool) -> Arc<Self> {
            Self::with_edit_fail(
                if edit_ok {
                    EditFail::Never
                } else {
                    EditFail::Transient
                },
                if edit_ok { usize::MAX } else { 0 },
            )
        }
        /// `edit` 回 `ConversationNotReady`（飞书"这条写不进去"族的形状）。
        fn new_feishu_edit_refused() -> Arc<Self> {
            Self::with_edit_fail(EditFail::Refused, 0)
        }
        /// `edit` 回 `InternalError`（未知/内部/传输层一族）。
        fn new_feishu_edit_internal() -> Arc<Self> {
            Self::with_edit_fail(EditFail::Internal, 0)
        }
        /// 前 `n` 次 `edit` 成功，之后回 `ConversationNotReady`——
        /// 用来造"屏幕上已经有一段、后面写不进去"的那个形状。
        fn new_feishu_edit_once_then_refused() -> Arc<Self> {
            Self::with_edit_fail(EditFail::Refused, 1)
        }
        fn with_edit_fail(fail: EditFail, ok_first: usize) -> Arc<Self> {
            Arc::new(Self {
                sent: StdMutex::new(Vec::new()),
                edits: StdMutex::new(Vec::new()),
                skip_best_effort: false,
                typing: StdMutex::new(Vec::new()),
                fail_typing: false,
                fail_edit: fail,
                caps: PlatformCaps::feishu(),
                ok_first,
            })
        }
        /// Sender whose typing hook always fails (best-effort contract test).
        fn new_failing_typing() -> Arc<Self> {
            Arc::new(Self {
                sent: StdMutex::new(Vec::new()),
                edits: StdMutex::new(Vec::new()),
                skip_best_effort: false,
                typing: StdMutex::new(Vec::new()),
                fail_typing: true,
                fail_edit: EditFail::Never,
                caps: PlatformCaps::qq(),
                ok_first: usize::MAX,
            })
        }
        fn sent_texts(&self) -> Vec<String> {
            self.sent
                .lock()
                .unwrap()
                .iter()
                .map(|(_, t)| t.clone())
                .collect()
        }
        /// 记录的编辑载荷（丢掉 chat_id / msg_id，专看送了什么文本）。
        fn edit_texts(&self) -> Vec<String> {
            self.edits
                .lock()
                .unwrap()
                .iter()
                .map(|(_, _, t)| t.clone())
                .collect()
        }
        /// 记录的编辑目标 msg_id（专看是不是在同一条上刷）。
        fn edit_msg_ids(&self) -> Vec<String> {
            self.edits
                .lock()
                .unwrap()
                .iter()
                .map(|(_, m, _)| m.clone())
                .collect()
        }
        fn typing_calls(&self) -> Vec<(String, bool)> {
            self.typing.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl PlatformSender for MockSender {
        async fn send(&self, chat_id: &str, text: &str) -> Result<SendResult> {
            self.sent
                .lock()
                .unwrap()
                .push((chat_id.to_string(), text.to_string()));
            Ok(SendResult {
                msg_id: format!("msg-{}", self.sent.lock().unwrap().len()),
            })
        }
        async fn send_best_effort(&self, chat_id: &str, text: &str) -> Result<Option<SendResult>> {
            if self.skip_best_effort {
                return Ok(None);
            }
            self.send(chat_id, text).await.map(Some)
        }
        async fn edit(&self, chat_id: &str, msg_id: &str, text: &str) -> Result<()> {
            // 记的是**尝试**（含失败的这一次），用例数的是"有没有继续刷 PATCH"。
            self.edits.lock().unwrap().push((
                chat_id.to_string(),
                msg_id.to_string(),
                text.to_string(),
            ));
            // 「第几次尝试」直接数自己记下的 edits，不再另配一个计数器（少一处会走岔的状态）。
            let attempt = self.edits.lock().unwrap().len();
            if self.fail_edit == EditFail::Never || attempt <= self.ok_first {
                return Ok(());
            }
            Err(match self.fail_edit {
                EditFail::Never | EditFail::Transient => robit_agent::AgentError::RateLimited {
                    retry_after_secs: Some(1),
                    message: "mock: patch throttled".into(),
                },
                EditFail::Internal => {
                    robit_agent::AgentError::InternalError("mock: transport/internal".into())
                }
                EditFail::Refused => robit_agent::AgentError::ConversationNotReady {
                    reason: robit_agent::error::NotReadyReason::SessionExpired,
                    message: "mock: card not writable".into(),
                },
            })
        }
        async fn set_typing(&self, chat_id: &str, active: bool) -> Result<()> {
            self.typing
                .lock()
                .unwrap()
                .push((chat_id.to_string(), active));
            if self.fail_typing {
                return Err(robit_agent::AgentError::InternalError(
                    "typing unavailable".into(),
                ));
            }
            Ok(())
        }
        async fn upload_file(
            &self,
            _chat_id: &str,
            _file_path: &str,
            _media_type: &str,
        ) -> Result<UploadResult> {
            Ok(UploadResult {
                file_id: "mock-file-id".into(),
                url: "/mock/upload.png".into(),
            })
        }
        async fn send_media_message(
            &self,
            chat_id: &str,
            _file_url: &str,
            file_name: &str,
            media_type: &str,
        ) -> Result<SendResult> {
            self.sent.lock().unwrap().push((
                chat_id.to_string(),
                format!("[media:{}] {}", media_type, file_name),
            ));
            Ok(SendResult {
                msg_id: format!("msg-{}", self.sent.lock().unwrap().len()),
            })
        }
        fn capabilities(&self) -> PlatformCaps {
            self.caps.clone()
        }
    }

    async fn make_frontend(sender: Arc<dyn PlatformSender>, auto_approve: bool) -> ChatbotFrontend {
        let confirmer = Arc::new(Confirmer::new(
            sender.clone(),
            std::time::Duration::from_secs(60),
        ));
        // 创建一个内存中的 SQLite 连接用于测试
        let db = Arc::new(Mutex::new(rusqlite::Connection::open_in_memory().unwrap()));
        // 初始化数据库 schema
        {
            let db = db.lock().await;
            robit_agent::storage::init_db(&db).unwrap();
        }
        ChatbotFrontend::new(
            "group:1".to_string(),
            "test-session-1".to_string(),
            sender,
            confirmer,
            db,
            auto_approve,
        )
    }

    #[tokio::test]
    async fn textdelta_accumulates_until_turn_complete() {
        let sender = MockSender::new_with_edit(false);
        let fe = make_frontend(sender.clone(), false).await;
        // Text deltas only accumulate, nothing is sent until TurnComplete.
        fe.on_event(AgentEvent::TextDelta("你好".to_string()))
            .await
            .unwrap();
        fe.on_event(AgentEvent::TextDelta("世界".to_string()))
            .await
            .unwrap();
        assert!(sender.sent_texts().is_empty());
        // Nothing sent until TurnComplete.
        fe.on_event(AgentEvent::TurnComplete).await.unwrap();
        assert_eq!(sender.sent_texts().len(), 1);
        assert!(sender.sent_texts()[0].contains("你好世界"));
    }

    #[tokio::test]
    async fn turn_complete_flushes_accumulated_text() {
        let sender = MockSender::new_with_edit(false);
        let fe = make_frontend(sender.clone(), false).await;
        fe.on_event(AgentEvent::TextDelta("一段未被刷新的文本".to_string()))
            .await
            .unwrap();
        assert!(sender.sent_texts().is_empty());
        fe.on_event(AgentEvent::TurnComplete).await.unwrap();
        assert_eq!(sender.sent_texts().len(), 1);
        assert!(sender.sent_texts()[0].contains("一段未被刷新的文本"));
    }

    #[tokio::test]
    async fn progress_hint_rate_limited_per_turn() {
        let sender = MockSender::new_with_edit(false);
        let fe = make_frontend(sender.clone(), true).await; // auto_approve
                                                            // Two tool calls in one turn — only one hint should be sent.
        fe.on_event(AgentEvent::ToolCallRequested {
            tool_call_id: "tc1".into(),
            name: "bash".into(),
            arguments: "{}".into(),
        })
        .await
        .unwrap();
        fe.on_event(AgentEvent::ToolCallRequested {
            tool_call_id: "tc2".into(),
            name: "read".into(),
            arguments: "{}".into(),
        })
        .await
        .unwrap();
        let hints: Vec<_> = sender
            .sent_texts()
            .into_iter()
            .filter(|t| t.contains("正在"))
            .collect();
        assert_eq!(hints.len(), 1);
    }

    #[tokio::test]
    async fn progress_hint_resets_on_turn_complete() {
        let sender = MockSender::new_with_edit(false);
        let fe = make_frontend(sender.clone(), true).await;
        fe.on_event(AgentEvent::ToolCallRequested {
            tool_call_id: "tc1".into(),
            name: "bash".into(),
            arguments: "{}".into(),
        })
        .await
        .unwrap();
        fe.on_event(AgentEvent::TurnComplete).await.unwrap();
        // After TurnComplete, a new tool call should send another hint.
        fe.on_event(AgentEvent::ToolCallRequested {
            tool_call_id: "tc2".into(),
            name: "bash".into(),
            arguments: "{}".into(),
        })
        .await
        .unwrap();
        let hints: Vec<_> = sender
            .sent_texts()
            .into_iter()
            .filter(|t| t.contains("正在"))
            .collect();
        assert_eq!(hints.len(), 2);
    }

    #[tokio::test]
    async fn no_hint_in_manual_mode() {
        let sender = MockSender::new_with_edit(false);
        let fe = make_frontend(sender.clone(), false).await; // manual confirm
        fe.on_event(AgentEvent::ToolCallRequested {
            tool_call_id: "tc1".into(),
            name: "bash".into(),
            arguments: "{}".into(),
        })
        .await
        .unwrap();
        // No progress hint in manual mode (Confirmer sends the prompt instead).
        assert!(!sender.sent_texts().iter().any(|t| t.contains("正在")));
    }

    #[tokio::test]
    async fn hint_policy_off_suppresses_hint_but_keeps_answer() {
        let sender = MockSender::new_with_edit(false);
        let fe = make_frontend(sender.clone(), true)
            .await
            .with_hint_policy(HintPolicy::Off);
        fe.on_event(AgentEvent::ToolCallRequested {
            tool_call_id: "tc1".into(),
            name: "bash".into(),
            arguments: "{}".into(),
        })
        .await
        .unwrap();
        fe.on_event(AgentEvent::TextDelta("答案".into()))
            .await
            .unwrap();
        fe.on_event(AgentEvent::TurnComplete).await.unwrap();

        let texts = sender.sent_texts();
        assert!(
            !texts.iter().any(|t| t.contains("正在")),
            "hint must not be sent: {texts:?}"
        );
        assert_eq!(texts.len(), 1, "the final answer is still delivered");
        assert!(texts[0].contains("答案"));
    }

    #[tokio::test]
    async fn hint_policy_best_effort_skips_when_throttled() {
        let sender = MockSender::new_full(false, true); // reports "skipped"
        let fe = make_frontend(sender.clone(), true)
            .await
            .with_hint_policy(HintPolicy::BestEffort);
        fe.on_event(AgentEvent::ToolCallRequested {
            tool_call_id: "tc1".into(),
            name: "bash".into(),
            arguments: "{}".into(),
        })
        .await
        .unwrap();
        fe.on_event(AgentEvent::TextDelta("答案".into()))
            .await
            .unwrap();
        fe.on_event(AgentEvent::TurnComplete).await.unwrap();

        let texts = sender.sent_texts();
        assert!(
            !texts.iter().any(|t| t.contains("正在")),
            "hint must be skipped: {texts:?}"
        );
        assert_eq!(texts.len(), 1);
        assert!(texts[0].contains("答案"));
    }

    #[tokio::test]
    async fn hint_policy_best_effort_sends_when_budget_allows() {
        let sender = MockSender::new_full(false, false); // "send" succeeds
        let fe = make_frontend(sender.clone(), true)
            .await
            .with_hint_policy(HintPolicy::BestEffort);
        fe.on_event(AgentEvent::ToolCallRequested {
            tool_call_id: "tc1".into(),
            name: "bash".into(),
            arguments: "{}".into(),
        })
        .await
        .unwrap();
        assert!(sender.sent_texts().iter().any(|t| t.contains("正在")));
    }

    // ------------------------------------------------------------------
    // Outbound segmentation (platforms without in-place edit)
    // These tests exercise the same logic via the public `outbound` module.
    // ------------------------------------------------------------------

    fn non_edit_test_caps(max_len: usize) -> PlatformCaps {
        PlatformCaps {
            returns_msg_id: true,
            markdown_features: MarkdownFeatures::wechat(),
            max_message_length: max_len,
            supports_images: true,
            supports_files: true,
            max_upload_size: 20 * 1024 * 1024,
            ..Default::default()
        }
    }

    #[test]
    fn split_keeps_short_text_in_one_segment() {
        let caps = non_edit_test_caps(10);
        let result = prepare_outbound("你好", &caps);
        assert_eq!(result.segments, vec!["你好".to_string()]);
        assert!(!result.truncated);
    }

    #[test]
    fn split_prefers_paragraph_boundaries() {
        let caps = non_edit_test_caps(200);
        let text = format!("{}\n\n{}", "A".repeat(120), "B".repeat(120));
        let result = prepare_outbound(&text, &caps);
        assert!(!result.truncated);
        assert_eq!(result.segments.len(), 2);
        assert!(result.segments[0].ends_with("\n\n"));
        assert_eq!(result.segments.concat(), text);
        assert!(result.segments.iter().all(|s| s.chars().count() <= 200));
    }

    #[test]
    fn split_caps_segment_count_and_marks_truncation() {
        let caps = non_edit_test_caps(100);
        let text = "X".repeat(700);
        let result = prepare_outbound(&text, &caps);
        assert!(result.truncated);
        assert_eq!(result.segments.len(), 3);
        assert!(result.segments.last().unwrap().ends_with("已截断）"));
        assert!(result.segments.iter().all(|s| s.chars().count() <= 100));
    }

    #[test]
    fn split_does_not_cut_inside_a_closed_code_fence() {
        // QQ features keep fences through projection; the split heuristic
        // must still avoid cutting inside them.
        let caps = PlatformCaps {
            markdown_features: MarkdownFeatures::qq(),
            ..non_edit_test_caps(220)
        };
        let text = format!("```\n{}\n```\n\n{}", "x".repeat(170), "z".repeat(100));
        let result = prepare_outbound(&text, &caps);
        assert!(
            result.segments[0].contains("```"),
            "fence stays in the first segment"
        );
        assert!(result.segments[0].ends_with("\n\n"));
    }

    #[test]
    fn split_hard_cuts_unbroken_text() {
        let caps = non_edit_test_caps(200);
        let text = "A".repeat(500);
        let result = prepare_outbound(&text, &caps);
        assert_eq!(result.segments[0].chars().count(), 200);
        // All original content preserved across segments (minus truncation marker).
        let concat: String = result
            .segments
            .iter()
            .map(|s| s.replace(crate::outbound::TRUNCATION_MARKER, ""))
            .collect();
        assert_eq!(concat, text);
    }

    #[test]
    fn split_empty_text_yields_single_empty_segment() {
        let caps = non_edit_test_caps(200);
        let result = prepare_outbound("", &caps);
        assert_eq!(result.segments, vec!["".to_string()]);
        assert!(!result.truncated);
    }

    #[tokio::test]
    async fn long_reply_is_split_into_bounded_segments_without_edit() {
        let sender = MockSender::new_with_edit(false); // 2000-char cap, no edit
        let fe = make_frontend(sender.clone(), false).await;
        fe.on_event(AgentEvent::TextDelta("a".repeat(7000)))
            .await
            .unwrap();
        fe.on_event(AgentEvent::TurnComplete).await.unwrap();

        let texts = sender.sent_texts();
        assert_eq!(texts.len(), 3, "7000 chars must not become a message storm");
        assert_eq!(texts[0].chars().count(), 2000);
        assert!(texts.last().unwrap().contains("已截断"));
        assert!(texts.iter().all(|t| t.chars().count() <= 2000));
    }

    #[tokio::test]
    async fn long_reply_stays_one_message_when_edit_is_supported() {
        let sender = MockSender::new_with_edit(true);
        let fe = make_frontend(sender.clone(), false).await;
        fe.on_event(AgentEvent::TextDelta("a".repeat(7000)))
            .await
            .unwrap();
        fe.on_event(AgentEvent::TurnComplete).await.unwrap();

        let texts = sender.sent_texts();
        // QQ-style platforms keep the single-message behavior (zero regression).
        assert_eq!(texts.len(), 1);
        assert!(texts[0].chars().count() <= 2000);
        assert!(texts[0].ends_with('…'));
        assert!(sender.edits.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn edit_platform_merges_progress_hint_into_the_answer() {
        let sender = MockSender::new_with_edit(true);
        let fe = make_frontend(sender.clone(), true).await; // auto-approve → hint
        fe.on_event(AgentEvent::ToolCallRequested {
            tool_call_id: "tc1".into(),
            name: "bash".into(),
            arguments: "{}".into(),
        })
        .await
        .unwrap();
        fe.on_event(AgentEvent::TextDelta("最终答案".into()))
            .await
            .unwrap();
        fe.on_event(AgentEvent::TurnComplete).await.unwrap();

        // One message (the hint), edited in place into the answer: no extra
        // message is produced, which is why hints are free on these platforms.
        assert_eq!(sender.sent_texts().len(), 1);
        let edits = sender.edits.lock().unwrap();
        assert_eq!(edits.len(), 1);
        assert!(edits[0].2.contains("最终答案"));
    }

    // ------------------------------------------------------------------
    // 回合级累积（设计 §6.6）：整卡替换的平台每次编辑都带**本回合全文**
    // ------------------------------------------------------------------

    /// 测试用事件构造：一次工具调用 = 回合内的一次 flush 触发点（走 `on_event` 生产接缝）。
    fn tool_call(id: &str) -> AgentEvent {
        AgentEvent::ToolCallRequested {
            tool_call_id: id.into(),
            name: "bash".into(),
            arguments: "{}".into(),
        }
    }

    #[tokio::test]
    async fn edit_platform_receives_monotonic_full_turn_text() {
        let sender = MockSender::new_feishu();
        let fe = make_frontend(sender.clone(), true).await; // auto_approve：提示消息当卡片
        fe.on_event(tool_call("tc1")).await.unwrap(); // send #1 = 本回合的卡
        fe.on_event(AgentEvent::TextDelta("A".into()))
            .await
            .unwrap();
        fe.on_event(tool_call("tc2")).await.unwrap(); // flush → edit
        fe.on_event(AgentEvent::TextDelta("B".into()))
            .await
            .unwrap();
        // 第三次 flush：载荷必须仍是回合全文（"AB"），不是最后一段增量。
        fe.on_event(tool_call("tc3")).await.unwrap();
        // 单调性用**全量**断言：edits[1] == "AB"，不是 "B"。
        assert_eq!(
            sender.edit_texts(),
            vec!["A".to_string(), "AB".to_string()],
            "PATCH 是整卡替换，漏掉前一段就等于把已显示的文字从屏幕上抹掉"
        );
        assert_eq!(
            sender.sent_texts().len(),
            1,
            "回合内不得因为 flush 而新增消息: {:?}",
            sender.sent_texts()
        );
    }

    #[tokio::test]
    async fn turn_complete_flush_is_final_and_full() {
        let sender = MockSender::new_feishu();
        let fe = make_frontend(sender.clone(), true).await;
        fe.on_event(tool_call("tc1")).await.unwrap();
        fe.on_event(AgentEvent::TextDelta("A".into()))
            .await
            .unwrap();
        fe.on_event(tool_call("tc2")).await.unwrap(); // edit "A"
        fe.on_event(AgentEvent::TextDelta("B".into()))
            .await
            .unwrap();
        fe.on_event(AgentEvent::TurnComplete).await.unwrap(); // 末次 edit = 全量
        let edits = sender.edit_texts();
        assert_eq!(
            edits.last(),
            Some(&"AB".to_string()),
            "TurnComplete 那一次必须是回合全文: {edits:?}"
        );
        assert_eq!(
            edits.iter().filter(|e| e.as_str() == "AB").count(),
            1,
            "全量那一条只能出现一次（收尾不得重复刷两遍）: {edits:?}"
        );
    }

    #[tokio::test]
    async fn qq_alias_edit_keeps_per_flush_increment() {
        // QQ 形（supports_edit=true，edits_in_place=false：它的 edit_message 忽略 msg_id、
        // 退化成再发一条）。载荷必须仍是**增量**，否则后一条会把前一条重复印一遍。
        let sender = MockSender::new_with_edit(true);
        let fe = make_frontend(sender.clone(), false).await;
        fe.on_event(AgentEvent::TextDelta("A".into()))
            .await
            .unwrap();
        fe.on_event(tool_call("tc1")).await.unwrap(); // 无卡 ⇒ send 建条，载荷 "A"
        fe.on_event(AgentEvent::TextDelta("B".into()))
            .await
            .unwrap();
        fe.on_event(tool_call("tc2")).await.unwrap(); // edit=再发一条 ⇒ 只能带 "B"
        assert_eq!(
            sender.sent_texts(),
            vec!["A".to_string()],
            "首帧发送的必须是本段内容"
        );
        assert_eq!(
            sender.edit_texts(),
            vec!["B".to_string()],
            "QQ 形平台第二次 flush 的载荷必须仍是增量"
        );
    }

    #[tokio::test]
    async fn non_edit_platform_unchanged() {
        // 微信形（supports_edit=false）：分段 send 一条不多一条不少，载荷与改前逐字节一致。
        let sender = MockSender::new_wechat();
        let fe = make_frontend(sender.clone(), false).await;
        fe.on_event(AgentEvent::TextDelta("甲".repeat(1500)))
            .await
            .unwrap();
        fe.on_event(tool_call("tc1")).await.unwrap();
        let after_first = sender.sent_texts();
        assert_eq!(after_first, vec!["甲".repeat(1500)], "第一段原样送出");
        assert!(
            sender.edits.lock().unwrap().is_empty(),
            "非编辑平台不得走 edit 路径"
        );

        fe.on_event(AgentEvent::TextDelta("乙".repeat(1500)))
            .await
            .unwrap();
        fe.on_event(AgentEvent::TurnComplete).await.unwrap();
        let texts = sender.sent_texts();
        assert_eq!(texts.len(), 2, "两次 flush ⇒ 两条消息，不叠加: {texts:?}");
        assert_eq!(
            texts[1],
            "乙".repeat(1500),
            "第二条只能有本段内容，混进回合累积就是回归"
        );
        assert_eq!(
            fe.turn_text.lock().await.as_str(),
            "",
            "非整卡替换的平台不参与回合累积（不付这份内存）"
        );

        // 超长正文仍按 caps 分段（3 段封顶），与改动前同一形状。
        let long = MockSender::new_wechat();
        let fe2 = make_frontend(long.clone(), false).await;
        fe2.on_event(AgentEvent::TextDelta("a".repeat(7000)))
            .await
            .unwrap();
        fe2.on_event(AgentEvent::TurnComplete).await.unwrap();
        let segs = long.sent_texts();
        assert_eq!(segs.len(), 3, "7000 字必须分段而不是消息风暴: {segs:?}");
        assert!(segs.iter().all(|s| s.chars().count() <= 2000));
        assert!(segs.last().unwrap().contains("已截断"));
    }

    /// **评审 C-1 的接缝钉子**：整卡替换的 flush 必须把**未截断**的回合全文交给适配器。
    ///
    /// 断言的比较对象是 `MockSender` 记下的 edit/send 载荷长度，不是任何内部状态。
    /// 改前是 `prepare_outbound(&full, caps).segments[0]`：在编辑型 caps 上基座自己就把
    /// 尾巴砍了（`outbound.rs:127-132`），适配器拿到的永远只有前 7400 标量 ⇒ 溢出续卡
    /// 在适配器里**物理上不可能实现**（尾巴已经不存在）。长度闸门仍然只在
    /// `prepare_outbound` 收口——适配器侧（`outbound_budget::shrink_to_card_budget`）
    /// 本来就要再过一遍同一个函数，这里少切一刀不会让任何字节绕过闸门。
    #[tokio::test]
    async fn in_place_flush_hands_the_adapter_the_untruncated_turn_text() {
        let sender = MockSender::new_feishu();
        let fe = make_frontend(sender.clone(), false).await;
        let cap = PlatformCaps::feishu().max_message_length;
        let full = "甲".repeat(cap + 2_000);
        fe.on_event(AgentEvent::TextDelta(full.clone()))
            .await
            .unwrap();
        fe.on_event(AgentEvent::TurnComplete).await.unwrap();

        let sent = sender.sent_texts();
        assert_eq!(sent.len(), 1, "首帧是建卡: {sent:?}");
        assert_eq!(
            sent[0].chars().count(),
            cap + 2_000,
            "基座提前截断 ⇒ 适配器永远看不到尾巴（C-1 的根因就在这一刀）"
        );
    }

    /// C-1 的另一半：**没溢出时载荷与改动前逐字节相同**（幂等 pass-through），
    /// 所以这条改动对任何"自己不重复过闸门"的第三方 `edits_in_place` 适配器也只是
    /// 少了一次冗余裁剪，不改变可见结果。
    #[tokio::test]
    async fn in_place_flush_payload_is_unchanged_when_text_fits() {
        let sender = MockSender::new_feishu();
        let fe = make_frontend(sender.clone(), false).await;
        let text = "| 持仓 | 现价 |\n|---|---|\n| 贵州茅台 | 105.00 |\n";
        fe.on_event(AgentEvent::TextDelta(text.into()))
            .await
            .unwrap();
        fe.on_event(AgentEvent::TurnComplete).await.unwrap();
        let expected = prepare_outbound(text, &PlatformCaps::feishu())
            .segments
            .into_iter()
            .next()
            .unwrap();
        assert_eq!(
            sender.sent_texts(),
            vec![expected],
            "投影口径必须由 prepare_outbound 唯一决定（未溢出时不得变样）"
        );
    }

    /// Transient 族（`is_rate_limited()`）：编辑失败**不判死**，下一次 flush 还要再试。
    ///
    /// 改前：`frontend.rs:497-499` 对**任何** `Err` 都 `*broken = true`，直接违反
    /// 设计 §6.3:186 与 plan Task 11 Step 4.5 写下的"本回合后续暂停编辑、
    /// **下一次 flush 再试**"。一次卡片级 429（单卡 5 QPS，刷太快就会撞到）就把
    /// 整回合的原地编辑判死，用户看到的是"卡片冻在半途 + 收尾再冒一条全文"。
    ///
    /// 断言的比较对象：`edit_texts()` 的**条数**（继续刷 = 条数增长），以及
    /// `sent_texts()` 不得因为瞬态失败而多出一条。
    #[tokio::test]
    async fn transient_edit_failure_is_retried_on_the_next_flush() {
        let sender = MockSender::new_feishu_editing(false); // 回 RateLimited
        let fe = make_frontend(sender.clone(), true).await;
        fe.on_event(tool_call("tc1")).await.unwrap(); // 建卡
        for i in 0..4 {
            fe.on_event(AgentEvent::TextDelta(format!("段{i}")))
                .await
                .unwrap();
            fe.on_event(tool_call(&format!("tc{i}"))).await.unwrap();
        }
        let edits = sender.edit_texts();
        assert_eq!(
            edits.len(),
            4,
            "瞬态失败之后每次 flush 都必须再试 PATCH，实际只试了 {} 次: {edits:?}",
            edits.len()
        );
        assert_eq!(
            edits.last().map(String::as_str),
            Some("段0段1段2段3"),
            "最后一次 PATCH 必须带满回合全文"
        );
        assert_eq!(
            sender.sent_texts().len(),
            1,
            "瞬态失败不得变成新消息: {:?}",
            sender.sent_texts()
        );
        assert!(
            !*fe.edit_broken.lock().await,
            "RateLimited 不是「这条写不进去」，不能判死"
        );
    }

    /// Refused 族（`is_conversation_not_ready()`，即飞书的"写不进去/不可编辑"）：
    /// **这才是要判死的那一族**——等、重启、原样重发同样无效。
    ///
    /// 断言：只打一次 PATCH（判死后不再白烧额度），且回合收尾兜底恰好一条。
    #[tokio::test]
    async fn refused_edit_failure_marks_broken_and_stops_patching() {
        let sender = MockSender::new_feishu_edit_refused();
        let fe = make_frontend(sender.clone(), true).await;
        fe.on_event(tool_call("tc1")).await.unwrap();
        for i in 0..4 {
            fe.on_event(AgentEvent::TextDelta(format!("段{i}")))
                .await
                .unwrap();
            fe.on_event(tool_call(&format!("tc{i}"))).await.unwrap();
        }
        assert_eq!(
            sender.edit_texts().len(),
            1,
            "写不进去的族判死后不得再对同一条刷 PATCH"
        );
        assert!(*fe.edit_broken.lock().await, "refused 族必须判死本回合编辑");
        fe.on_event(AgentEvent::TurnComplete).await.unwrap();
        let expect = "段0段1段2段3";
        assert_eq!(
            sender
                .sent_texts()
                .iter()
                .filter(|t| t.as_str() == expect)
                .count(),
            1,
            "收尾兜底最多一条: {:?}",
            sender.sent_texts()
        );
    }

    /// Unknown / internal / 传输层失败 ⇒ 按瞬态处理，与适配器自己
    /// `Attempt::Rejected(err, None)` "绝不判死"的选择对齐（评审 I-1 的基座半边）。
    #[tokio::test]
    async fn internal_edit_failure_is_treated_as_transient() {
        let sender = MockSender::new_feishu_edit_internal();
        let fe = make_frontend(sender.clone(), true).await;
        fe.on_event(tool_call("tc1")).await.unwrap();
        for i in 0..3 {
            fe.on_event(AgentEvent::TextDelta(format!("内{i}")))
                .await
                .unwrap();
            fe.on_event(tool_call(&format!("tc{i}"))).await.unwrap();
        }
        assert_eq!(
            sender.edit_texts().len(),
            3,
            "internal 族不得判死，要一刷一试"
        );
        assert!(
            !*fe.edit_broken.lock().await,
            "internal 族不得判死，要一刷一试"
        );
    }

    /// **重复可见前缀的钉子**（I-2 末条）：收尾兜底只能补"还没显示过的那一段"。
    ///
    /// 场景：`A` 那一次 PATCH 成功（屏幕上已经有 A），随后编辑被判死，`B` 从未上过屏；
    /// 回合收尾的兜底必须只发 `B`。改前发的是**整串 `AB`** ⇒ 用户看见 A 两遍
    /// （一条卡里一遍、兜底那条里又一遍）。
    ///
    /// 断言的比较对象是 `sent_texts()` 里兜底那一条的**内容**。
    #[tokio::test]
    async fn final_fallback_sends_only_the_not_yet_displayed_remainder() {
        let sender = MockSender::new_feishu_edit_once_then_refused();
        let fe = make_frontend(sender.clone(), true).await;
        fe.on_event(tool_call("tc1")).await.unwrap(); // 建卡
        fe.on_event(AgentEvent::TextDelta("A".into()))
            .await
            .unwrap();
        fe.on_event(tool_call("tc2")).await.unwrap(); // 这次 PATCH 成功 ⇒ A 已上屏
        assert_eq!(
            sender.edit_texts(),
            vec!["A".to_string()],
            "前置条件：第一次编辑必须真的成功过（A 已经在屏幕上）"
        );
        fe.on_event(AgentEvent::TextDelta("B".into()))
            .await
            .unwrap();
        fe.on_event(tool_call("tc3")).await.unwrap(); // 这次被判死 ⇒ B 没上屏
        fe.on_event(AgentEvent::TurnComplete).await.unwrap();

        let texts = sender.sent_texts();
        assert!(
            !texts.iter().any(|t| t == "AB"),
            "兜底不得重发已显示的整串（A 会被印两遍）: {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t == "B"),
            "兜底必须把没显示过的尾巴送到: {texts:?}"
        );
    }

    #[tokio::test]
    async fn buffer_cleared_but_turn_text_kept_until_turn_end() {
        let sender = MockSender::new_feishu();
        let fe = make_frontend(sender.clone(), false).await;
        fe.on_event(AgentEvent::TextDelta("甲".into()))
            .await
            .unwrap();
        fe.on_event(tool_call("tc1")).await.unwrap(); // flush：建卡 + 累积保留
        assert_eq!(
            fe.buffer.lock().await.as_str(),
            "",
            "flush 必须清空增量缓冲"
        );
        assert_eq!(
            fe.turn_text.lock().await.as_str(),
            "甲",
            "但回合全文要留到回合结束（下一次 flush 还得带上它）"
        );
        fe.on_event(AgentEvent::TurnComplete).await.unwrap();
        assert_eq!(
            fe.turn_text.lock().await.as_str(),
            "",
            "TurnComplete 之后清零，否则下一回合会叠加上一回合的文字"
        );
    }

    #[tokio::test]
    async fn error_flush_reuses_same_message() {
        let sender = MockSender::new_feishu();
        let fe = make_frontend(sender.clone(), true).await;
        fe.on_event(tool_call("tc1")).await.unwrap(); // 建卡（send #1）
        fe.on_event(AgentEvent::TextDelta("部分答案".into()))
            .await
            .unwrap();
        fe.on_event(AgentEvent::Error(robit_agent::AgentError::ToolError(
            "boom".into(),
        )))
        .await
        .unwrap();
        assert_eq!(
            sender.edit_texts(),
            vec!["部分答案".to_string()],
            "Error 收尾的 flush 也要编辑同一条卡片"
        );
        assert_eq!(
            sender.edit_msg_ids(),
            vec!["msg-1".to_string()],
            "编辑目标必须还是那张卡，不是新消息"
        );
        let texts = sender.sent_texts();
        assert_eq!(texts.len(), 2, "只多一条错误通知：{:?}", texts);
        assert!(texts[1].contains("Error"), "错误通知: {texts:?}");
        assert_eq!(
            fe.turn_text.lock().await.as_str(),
            "",
            "Error 也是回合结束：卡片状态必须清零，下一回合不能改这张卡"
        );
        assert!(fe.last_msg_id.lock().await.is_none());
    }

    /// §2 反目标的核心钉子，按评审 I-2 的新口径重述：
    /// **瞬态**族失败 ⇒ 不回落 send（不得多一条消息），并且**继续刷 PATCH**
    /// （旧实现"任何 Err 一律判死"违反设计 §6.3:186"下一次 flush 再试"，
    /// 所以这里断的正是"判死没发生"）。
    #[tokio::test]
    async fn edit_failure_does_not_fall_back_to_send() {
        let sender = MockSender::new_feishu_edit_failing();
        let fe = make_frontend(sender.clone(), true).await;
        fe.on_event(tool_call("tc1")).await.unwrap(); // 建卡 send #1
        for i in 0..4 {
            fe.on_event(AgentEvent::TextDelta(format!("段{i}")))
                .await
                .unwrap();
            fe.on_event(tool_call(&format!("tc{i}"))).await.unwrap(); // edit 瞬态失败
        }
        // 改前：每次失败立刻 send ⇒ 这里会多出一串新消息（§2 反目标）。
        assert_eq!(
            sender.sent_texts().len(),
            1,
            "编辑失败不得变成新消息: {:?}",
            sender.sent_texts()
        );
        assert_eq!(
            sender.edit_texts().len(),
            4,
            "瞬态族必须下一次 flush 再试，不得一撞就判死"
        );
        assert!(
            !*fe.edit_broken.lock().await,
            "RateLimited 不是「这条写不进去」，不能判死"
        );
        let mut expect = String::new();
        for i in 0..4 {
            expect.push_str(&format!("段{i}"));
        }
        assert_eq!(
            fe.turn_text.lock().await.as_str(),
            expect.as_str(),
            "写不进去的内容必须留在回合累积里，一个字都不能丢"
        );
    }

    #[tokio::test]
    async fn edit_failure_emits_exactly_one_final_fallback() {
        let sender = MockSender::new_feishu_edit_failing();
        let fe = make_frontend(sender.clone(), true).await;
        fe.on_event(tool_call("tc1")).await.unwrap(); // 建卡 send #1（此时无内容卡 ⇒ 提示可用）
        fe.on_event(AgentEvent::TextDelta("A".into()))
            .await
            .unwrap();
        fe.on_event(tool_call("tc2")).await.unwrap(); // edit 失败 ⇒ 本回合判死
        fe.on_event(AgentEvent::TextDelta("B".into()))
            .await
            .unwrap();
        // 收尾相接用生产事件：Error 触发 final flush，紧随其后的 TurnComplete 再触发一次。
        fe.on_event(AgentEvent::Error(robit_agent::AgentError::ToolError(
            "boom".into(),
        )))
        .await
        .unwrap();
        fe.on_event(AgentEvent::TurnComplete).await.unwrap();
        let texts = sender.sent_texts();
        assert_eq!(
            texts.iter().filter(|t| t.as_str() == "AB").count(),
            1,
            "兜底那条最多一次: {texts:?}"
        );
        assert_eq!(
            texts[1], "AB",
            "兜底那条带的必须是回合全文（一条就把话说完）"
        );
        assert!(
            texts.last().unwrap().contains("Error"),
            "错误通知仍照常: {texts:?}"
        );
        assert_eq!(texts.len(), 3, "建卡/兜底/错误通知，没有第四条: {texts:?}");
    }

    #[tokio::test]
    async fn progress_hint_does_not_steal_the_turn_card() {
        // 模型在第一个工具调用**之前**就吐了文本：那一帧的 flush 已经建好本回合的卡，
        // 提示不得把 last_msg_id 抢过去（否则后续 PATCH 打到提示那条 ⇒ 开场文本印两遍，
        // 内容卡冻在旧前缀上），也得多冒出一条独立消息。
        let sender = MockSender::new_feishu();
        let fe = make_frontend(sender.clone(), true).await; // auto_approve ⇒ 会尝试发提示
        fe.on_event(AgentEvent::TextDelta("A".into()))
            .await
            .unwrap();
        fe.on_event(tool_call("tc1")).await.unwrap();
        fe.on_event(AgentEvent::TextDelta("B".into()))
            .await
            .unwrap();
        fe.on_event(AgentEvent::TurnComplete).await.unwrap();

        let texts = sender.sent_texts();
        assert_eq!(
            texts,
            vec!["A".to_string()],
            "整回合只能有一条消息（内容卡），提示必须让位"
        );
        assert!(
            !texts.iter().any(|t| t.contains("正在")),
            "内容卡已存在时不再发提示: {texts:?}"
        );
        assert_eq!(
            sender.edit_texts(),
            vec!["AB".to_string()],
            "PATCH 落在内容卡上，带的是回合全文"
        );
        assert_eq!(
            sender.edit_msg_ids(),
            vec!["msg-1".to_string()],
            "编辑目标必须是 flush 建的那张卡，不是提示那条"
        );
    }

    #[tokio::test]
    async fn hint_flag_resets_after_error_turn() {
        // `progress_hint_sent` 是回合级状态：Error / 硬中止不清它，下一回合就永远没有提示
        // （agent 硬中止路径根本不发完成事件）。
        let sender = MockSender::new_feishu();
        let fe = make_frontend(sender.clone(), true).await;
        fe.on_event(tool_call("tc1")).await.unwrap();
        assert!(
            sender.sent_texts().iter().any(|t| t.contains("正在")),
            "首回合的提示照常发"
        );
        assert!(*fe.progress_hint_sent.lock().await);
        fe.on_event(AgentEvent::Error(robit_agent::AgentError::ToolError(
            "boom".into(),
        )))
        .await
        .unwrap();
        assert!(
            !*fe.progress_hint_sent.lock().await,
            "Error 即回合结束，提示位必须复位"
        );
        fe.on_event(tool_call("tc2")).await.unwrap();
        assert_eq!(
            sender
                .sent_texts()
                .iter()
                .filter(|t| t.contains("正在"))
                .count(),
            2,
            "下一回合要能再拿到提示: {:?}",
            sender.sent_texts()
        );
    }

    #[tokio::test]
    async fn aborted_turn_resets_card_state() {
        // manager 的硬中止路径不发 TurnComplete，卡片状态必须由 abort 自己清干净。
        let sender = MockSender::new_feishu();
        let fe = make_frontend(sender.clone(), true).await;
        fe.on_event(tool_call("tc1")).await.unwrap();
        fe.on_event(AgentEvent::TextDelta("半成品".into()))
            .await
            .unwrap();
        fe.on_event(tool_call("tc2")).await.unwrap();
        assert!(!fe.turn_text.lock().await.is_empty());
        fe.notify_turn_aborted().await;
        assert_eq!(
            fe.turn_text.lock().await.as_str(),
            "",
            "中止即回合结束：文本没 flush 的那部分随回合作废，留着下一回合会和新书叠在一张卡里"
        );
        assert!(
            fe.last_msg_id.lock().await.is_none(),
            "下一回合必须新建卡片，不能 PATCH 上一回合那张"
        );
        assert!(
            !*fe.progress_hint_sent.lock().await,
            "中止的回合不能把提示位带到下一回合"
        );
    }

    // ------------------------------------------------------------------
    // Plain-text platform projection (T2: WeChat no longer skips the
    // projection; all-false features = plain-text projection).
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn wechat_table_reply_is_linearized() {
        let sender = MockSender::new_wechat();
        let fe = make_frontend(sender.clone(), false).await;
        let md = "| 持仓 | 现价 | 盈亏 | 仓位 |\n|---|---|---|---|\n| 贵州茅台 | 105.00 | -4.59% | 28.0% |\n";
        fe.on_event(AgentEvent::TextDelta(md.into())).await.unwrap();
        fe.on_event(AgentEvent::TurnComplete).await.unwrap();

        let texts = sender.sent_texts();
        assert_eq!(texts.len(), 1);
        assert_eq!(
            texts[0],
            "贵州茅台 — 现价: 105.00 · 盈亏: -4.59% · 仓位: 28.0%\n"
        );
        assert!(!texts[0].contains('|'), "raw pipe syntax must not leak");
    }

    #[tokio::test]
    async fn wechat_plain_reply_is_byte_exact() {
        // Plain text takes the fast path: no trailing newline, no changes.
        let sender = MockSender::new_wechat();
        let fe = make_frontend(sender.clone(), false).await;
        fe.on_event(AgentEvent::TextDelta("你好世界".into()))
            .await
            .unwrap();
        fe.on_event(AgentEvent::TurnComplete).await.unwrap();
        assert_eq!(sender.sent_texts(), vec!["你好世界".to_string()]);
    }

    #[tokio::test]
    async fn wechat_markdown_reply_is_projected_to_plain_text() {
        let sender = MockSender::new_wechat();
        let fe = make_frontend(sender.clone(), false).await;
        let md = "# 标题\n\n**加粗** 与 `code`\n\n```\nlet x = 1;\n```\n";
        fe.on_event(AgentEvent::TextDelta(md.into())).await.unwrap();
        fe.on_event(AgentEvent::TurnComplete).await.unwrap();

        let texts = sender.sent_texts();
        assert_eq!(texts.len(), 1);
        assert_eq!(texts[0], "标题\n\n加粗 与 code\n\nlet x = 1;\n");
    }

    #[tokio::test]
    async fn error_sends_error_message() {
        let sender = MockSender::new_with_edit(false);
        let fe = make_frontend(sender.clone(), false).await;
        fe.on_event(AgentEvent::Error(robit_agent::AgentError::ToolError(
            "boom".into(),
        )))
        .await
        .unwrap();
        assert!(sender
            .sent_texts()
            .iter()
            .any(|t| t.contains("Error") && t.contains("boom")));
    }

    // ------------------------------------------------------------------
    // Typing (busy-state signal) lifecycle
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn typing_lights_on_turn_start_and_off_on_complete() {
        let sender = MockSender::new_with_edit(false);
        let fe = make_frontend(sender.clone(), false)
            .await
            .with_typing_enabled(true);
        fe.notify_turn_started().await;
        fe.on_event(AgentEvent::TextDelta("你好".into()))
            .await
            .unwrap();
        fe.on_event(AgentEvent::TextDelta("世界".into()))
            .await
            .unwrap();
        fe.on_event(AgentEvent::TurnComplete).await.unwrap();
        assert_eq!(
            sender.typing_calls(),
            vec![
                ("group:1".to_string(), true),
                ("group:1".to_string(), false)
            ]
        );
    }

    #[tokio::test]
    async fn typing_off_on_error() {
        let sender = MockSender::new_with_edit(false);
        let fe = make_frontend(sender.clone(), false)
            .await
            .with_typing_enabled(true);
        fe.notify_turn_started().await;
        fe.on_event(AgentEvent::Error(robit_agent::AgentError::ToolError(
            "boom".into(),
        )))
        .await
        .unwrap();
        assert_eq!(
            sender.typing_calls(),
            vec![
                ("group:1".to_string(), true),
                ("group:1".to_string(), false)
            ]
        );
    }

    #[tokio::test]
    async fn typing_off_even_when_answer_is_empty() {
        let sender = MockSender::new_with_edit(false);
        let fe = make_frontend(sender.clone(), false)
            .await
            .with_typing_enabled(true);
        fe.notify_turn_started().await;
        // No deltas at all: flush sends nothing, but the indicator must still
        // be cancelled — turn end must not depend on a reply being delivered.
        fe.on_event(AgentEvent::TurnComplete).await.unwrap();
        assert!(sender.sent_texts().is_empty());
        assert_eq!(
            sender.typing_calls(),
            vec![
                ("group:1".to_string(), true),
                ("group:1".to_string(), false)
            ]
        );
    }

    #[tokio::test]
    async fn typing_dedupes_repeated_events() {
        let sender = MockSender::new_with_edit(false);
        let fe = make_frontend(sender.clone(), true)
            .await
            .with_typing_enabled(true);
        fe.notify_turn_started().await;
        for i in 0..5 {
            fe.on_event(AgentEvent::TextDelta(format!("d{i}")))
                .await
                .unwrap();
            fe.on_event(AgentEvent::ToolCallRequested {
                tool_call_id: format!("tc{i}"),
                name: "bash".into(),
                arguments: "{}".into(),
            })
            .await
            .unwrap();
        }
        fe.on_event(AgentEvent::TurnComplete).await.unwrap();
        // Exactly one transition each way despite 10 re-asserting events.
        assert_eq!(
            sender.typing_calls(),
            vec![
                ("group:1".to_string(), true),
                ("group:1".to_string(), false)
            ]
        );
    }

    #[tokio::test]
    async fn typing_disabled_never_calls_the_hook() {
        let sender = MockSender::new_with_edit(false);
        let fe = make_frontend(sender.clone(), true).await; // default: disabled
        fe.notify_turn_started().await;
        fe.on_event(AgentEvent::TextDelta("答案".into()))
            .await
            .unwrap();
        fe.on_event(AgentEvent::TurnComplete).await.unwrap();
        assert!(sender.typing_calls().is_empty());
        // The answer path is untouched.
        assert_eq!(sender.sent_texts().len(), 1);
    }

    #[tokio::test]
    async fn typing_hook_error_does_not_fail_the_turn() {
        let sender = MockSender::new_failing_typing();
        let fe = make_frontend(sender.clone(), false)
            .await
            .with_typing_enabled(true);
        fe.notify_turn_started().await;
        fe.on_event(AgentEvent::TextDelta("答案".into()))
            .await
            .unwrap();
        fe.on_event(AgentEvent::TurnComplete).await.unwrap();
        // Hook errors are swallowed; the answer is still delivered.
        assert_eq!(sender.sent_texts(), vec!["答案".to_string()]);
        assert_eq!(sender.typing_calls().len(), 2);
    }

    #[tokio::test]
    async fn typing_no_pause_in_auto_approve_mode() {
        let sender = MockSender::new_with_edit(false);
        let fe = make_frontend(sender.clone(), true)
            .await
            .with_typing_enabled(true);
        fe.notify_turn_started().await;
        let info = ToolCallInfo {
            id: "tc1".into(),
            name: "bash".into(),
            arguments: "{}".into(),
            origin: None,
        };
        assert!(fe.request_tool_confirmation(&info).await.unwrap());
        // Immediate decision: no cancel/re-light flicker.
        assert_eq!(sender.typing_calls(), vec![("group:1".to_string(), true)]);
    }

    #[tokio::test]
    async fn typing_pauses_while_awaiting_manual_confirmation() {
        let sender = MockSender::new_with_edit(false);
        let fe = Arc::new(
            make_frontend(sender.clone(), false)
                .await
                .with_typing_enabled(true),
        );
        fe.notify_turn_started().await;
        let info = ToolCallInfo {
            id: "tc1".into(),
            name: "bash".into(),
            arguments: "{}".into(),
            origin: None,
        };
        let fe2 = Arc::clone(&fe);
        let handle = tokio::spawn(async move { fe2.request_tool_confirmation(&info).await });

        // Wait for the confirmation prompt; by then typing must be paused.
        let mut prompt_seen = false;
        for _ in 0..400 {
            if !sender.sent_texts().is_empty() {
                prompt_seen = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(prompt_seen, "confirmation prompt must be sent");
        assert_eq!(
            sender.typing_calls(),
            vec![
                ("group:1".to_string(), true),
                ("group:1".to_string(), false)
            ],
            "typing must be off while waiting for the user"
        );

        // Approve; the decision re-lights typing (turn end turns it off later).
        let mut approved = None;
        for _ in 0..400 {
            if let Some(v) = fe.confirmer.check_confirmation_response("group:1", "确认") {
                approved = Some(v);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(approved, Some(true));
        assert!(handle.await.unwrap().unwrap());
        assert_eq!(
            sender.typing_calls(),
            vec![
                ("group:1".to_string(), true),
                ("group:1".to_string(), false),
                ("group:1".to_string(), true),
            ]
        );
    }

    #[test]
    fn platform_caps_default_baseline_and_constructors() {
        let d = PlatformCaps::default();
        assert!(!d.supports_edit && !d.supports_typing);
        assert_eq!(d.progress_hints, HintPolicy::Off);
        assert_eq!(d.max_message_length, 2000);
        // Capability declarations (regression pin for QQ/Feishu/WeChat).
        assert!(!PlatformCaps::qq().supports_typing);
        // 飞书没有 typing 端点，但 `set_typing` 在它那一端**有真实渲染**（表情回复徽章，
        // `crates/robit-feishu/src/ack.rs`），所以这里是 true 而不是"顺手打开一个没实现的
        // 钩子"。原来的钉子挡的正是后者，它现在的对应物是 `typing_enabled()` 的配置门。
        assert!(PlatformCaps::feishu().supports_typing);
        assert!(PlatformCaps::wechat().supports_typing);
        assert!(PlatformCaps::qq().supports_edit);
        assert!(!PlatformCaps::wechat().supports_edit);
        // §6.5 的三项取值（C13：改取值是行为变更，进 CHANGELOG）。
        // 飞书卡片预算不是"平台限额直译"：7400 = C6 的 30KB 卡片上限穿两层 JSON
        // 转义（C10）后再留余量的结果，见设计 §6.3 的算术。
        assert_eq!(PlatformCaps::feishu().max_message_length, 7400);
        // 有 per-chat 预算（§6.7 rate_limit），进度提示可丢不可占额度 ⇒ BestEffort。
        assert_eq!(
            PlatformCaps::feishu().progress_hints,
            HintPolicy::BestEffort
        );
        // C12：文件上传上限 30MB（图片另在 upload 处按 10MB 单独校验）。
        assert_eq!(PlatformCaps::feishu().max_upload_size, 30 * 1024 * 1024);
        // 编辑分型（§6.6）：只有"PATCH 整卡替换"的平台才该带回合全文；QQ 的 edit 是
        // 再发一条，必须留在增量口径上。行为半边由
        // `edit_platform_receives_monotonic_full_turn_text` /
        // `qq_alias_edit_keeps_per_flush_increment` 钉。
        assert!(PlatformCaps::feishu().edits_in_place);
        assert!(!PlatformCaps::qq().edits_in_place);
        assert!(!PlatformCaps::wechat().edits_in_place);
    }
}
