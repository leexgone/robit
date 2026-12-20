//! Tool confirmation coordinator for Bot platforms.
//!
//! Unlike the GUI which uses dialog boxes, Bot confirmation happens via inline
//! chat messages: the [`Confirmer`] sends a prompt, then waits for the user to
//! reply with an approve/reject keyword (with a timeout). The
//! [`ChatbotManager`](crate::manager::ChatbotManager) intercepts user messages
//! and routes confirmation replies here via [`Confirmer::check_confirmation_response`].
//!
//! ## More than one pending confirmation per chat (subagent RFC §2 C7 / §7.1 / §9 M0)
//!
//! A subagent bubbles its confirmations to the *same* human (RFC §7), so one chat
//! can hold several pending requests at once. Every reply is therefore
//! addressable, and "which one did the user answer" is decided by a monotonic
//! sequence number — never by `HashMap` iteration order, which used to make the
//! answer random whenever two or more entries were pending (old
//! `pending.keys().find(|k| k.starts_with(..))`):
//!
//! | reply            | target                                                       |
//! | ---------------- | ------------------------------------------------------------ |
//! | `确认`           | oldest pending entry in this chat (FIFO) — legacy behaviour  |
//! | `确认 2`         | 2nd oldest pending entry in this chat                        |
//! | `确认 cal_9f3a`  | the unique pending entry whose `tool_call_id` starts with it |
//!
//! Failures never approve anything: an out-of-range ordinal or an ambiguous prefix
//! replies with a short hint and leaves every waiter pending; an unknown prefix —
//! or anything that is not a keyword-first message — passes through to the Agent.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use robit_agent::error::{AgentError, Result};
use robit_agent::tool::ToolCallInfo;
use tokio::sync::oneshot;

use crate::frontend::PlatformSender;

/// Keywords that trigger approval or rejection of a pending tool call.
#[derive(Debug, Clone)]
pub struct ConfirmKeywords {
    pub approve: Vec<String>,
    pub reject: Vec<String>,
}

impl Default for ConfirmKeywords {
    fn default() -> Self {
        Self {
            approve: vec![
                "确认".into(),
                "同意".into(),
                "yes".into(),
                "y".into(),
                "approve".into(),
                "ok".into(),
                "允许".into(),
            ],
            reject: vec![
                "取消".into(),
                "拒绝".into(),
                "no".into(),
                "n".into(),
                "reject".into(),
                "cancel".into(),
                "deny".into(),
            ],
        }
    }
}

/// A pending confirmation awaiting a user reply.
struct PendingConfirmation {
    /// Oneshot sender used to deliver the user's decision to the waiting
    /// `request()` call.
    sender: Option<oneshot::Sender<bool>>,
    created_at: Instant,
    /// Registration sequence (one counter per `Confirmer`): the single source of
    /// truth for "which pending request came first". FIFO is derived from this
    /// number only, so it cannot depend on `HashMap` iteration order (RFC §7.1).
    seq: u64,
    chat_id: String,
    tool_call_id: String,
    tool_name: String,
    /// Copied from [`ToolCallInfo::origin`] (RFC §7): rendered into the prompt so
    /// the user can tell whether the parent or a subagent is about to touch their
    /// files.
    origin: Option<String>,
    #[allow(dead_code)]
    arguments: String,
}

/// One in-flight confirmation, as reported by [`Confirmer::pending_snapshot`].
///
/// Exposed so hosts (and tests) can observe the exact FIFO order the resolver
/// uses instead of guessing it from `tool_call_id` shapes.
#[derive(Debug, Clone)]
pub struct PendingInfo {
    pub tool_call_id: String,
    pub tool_name: String,
    pub origin: Option<String>,
    /// Monotonic registration sequence; ascending order == FIFO order.
    pub seq: u64,
}

/// Tool confirmation coordinator for Bot platforms.
///
/// One `Confirmer` is shared across all chat sessions (wrapped in `Arc`).
/// Pending confirmations are keyed by `"{chat_id}:{tool_call_id}"`. The key is
/// only a map index — lookups filter on [`PendingConfirmation::chat_id`]
/// instead, because chat ids contain `':'` themselves (e.g. `"group:1"`).
pub struct Confirmer {
    /// `std::sync::Mutex` — held only briefly for HashMap operations.
    pending: Mutex<HashMap<String, PendingConfirmation>>,
    /// Hands out [`PendingConfirmation::seq`]. `Relaxed` is enough: a value is
    /// only ever compared against other values of the same counter, and the
    /// entry itself is published under the `pending` mutex.
    seq_counter: AtomicU64,
    platform_sender: Arc<dyn PlatformSender>,
    timeout: Duration,
    keywords: ConfirmKeywords,
}

impl Confirmer {
    /// Create a new `Confirmer`.
    pub fn new(platform_sender: Arc<dyn PlatformSender>, timeout: Duration) -> Self {
        Self {
            pending: Mutex::new(HashMap::new()),
            seq_counter: AtomicU64::new(1),
            platform_sender,
            timeout,
            keywords: ConfirmKeywords::default(),
        }
    }

    /// Create a `Confirmer` with custom keywords.
    pub fn with_keywords(
        platform_sender: Arc<dyn PlatformSender>,
        timeout: Duration,
        keywords: ConfirmKeywords,
    ) -> Self {
        Self {
            pending: Mutex::new(HashMap::new()),
            seq_counter: AtomicU64::new(1),
            platform_sender,
            timeout,
            keywords,
        }
    }

    /// Request tool confirmation. Sends a prompt message to the chat and waits
    /// for the user to reply with an approve/reject keyword.
    ///
    /// - If `auto_approve` is true, returns `true` immediately without sending.
    /// - Returns `true` if approved, `false` if rejected or timed out.
    pub async fn request(
        &self,
        chat_id: &str,
        info: &ToolCallInfo,
        auto_approve: bool,
    ) -> Result<bool> {
        if auto_approve {
            return Ok(true);
        }

        let key = format!("{}:{}", chat_id, info.id);
        let (tx, rx) = oneshot::channel::<bool>();

        // Register *before* rendering the prompt: the `[N/M]` position has to
        // count this very entry, and the sequence number must be handed out by
        // the same lock acquisition that FIFO order is read back from —
        // otherwise two concurrent `request()` calls could print positions the
        // resolver never agrees with.
        let prompt = {
            let mut pending = self.pending.lock().unwrap();
            let seq = self.seq_counter.fetch_add(1, Ordering::Relaxed);
            pending.insert(
                key.clone(),
                PendingConfirmation {
                    sender: Some(tx),
                    created_at: Instant::now(),
                    seq,
                    chat_id: chat_id.to_string(),
                    tool_call_id: info.id.clone(),
                    tool_name: info.name.clone(),
                    origin: info.origin.clone(),
                    arguments: info.arguments.clone(),
                },
            );
            // Re-send of the same `tool_call_id` overwrites the slot and drops
            // the old sender; that waiter sees `RecvError` and treats it as a
            // rejection, exactly as before this rewrite.
            let position = fifo_position(&pending, chat_id, seq);
            format_confirmation_prompt(
                &info.name,
                &info.arguments,
                &info.id,
                info.origin.as_deref(),
                position,
                self.timeout,
                &self.keywords,
            )
        };
        if let Err(e) = self.platform_sender.send(chat_id, &prompt).await {
            tracing::warn!("Failed to send confirmation prompt: {}", e);
        }

        // Wait for a reply or timeout.
        let decision = match tokio::time::timeout(self.timeout, rx).await {
            Ok(Ok(approved)) => approved,
            Ok(Err(_)) => {
                // Sender dropped without a reply — treat as rejection.
                false
            }
            Err(_) => {
                // Timed out.
                self.remove_pending(&key);
                let _ = self
                    .platform_sender
                    .send(chat_id, "⏰ 已超时，操作已取消")
                    .await;
                return Ok(false);
            }
        };

        // Cleanup (the responder may have already removed it).
        self.remove_pending(&key);

        let notice = if decision {
            "✅ 已确认"
        } else {
            "❌ 已取消"
        };
        let _ = self.platform_sender.send(chat_id, notice).await;
        Ok(decision)
    }

    /// Check whether a user message is a confirmation reply for a pending request
    /// in `chat_id`. If it matches, the pending entry is consumed and the waiting
    /// `request()` is unblocked.
    ///
    /// Addressing (module doc): bare keyword == FIFO head of this chat,
    /// `keyword <ordinal>` == n-th pending of this chat (1-based),
    /// `keyword <id prefix>` == the unique match. A designator that cannot resolve
    /// never approves anything: out-of-range ordinals and ambiguous prefixes send
    /// a short hint (best-effort here — see [`Self::handle_confirmation_reply`]
    /// for the awaited variant) and return `None`, so the message still reaches
    /// the Agent.
    ///
    /// Returns `Some(approved)` if the message was a confirmation reply,
    /// `None` if there was no pending confirmation or the message didn't
    /// match a keyword.
    pub fn check_confirmation_response(&self, chat_id: &str, text: &str) -> Option<bool> {
        let (decision, notice) = self.take_confirmation_reply(chat_id, text);
        if let Some(notice) = notice {
            self.spawn_notice(chat_id, &notice);
        }
        decision
    }

    /// Async twin of [`Self::check_confirmation_response`]: awaits the hint send
    /// instead of spawning it, so the notice reaches the platform before the host
    /// forwards the message on. This is the entry point
    /// `ChatbotManager::handle_message` uses (manager.rs:437-451); the synchronous
    /// form stays for hosts that cannot await, with [`Self::spawn_notice`]'s
    /// best-effort ordering.
    pub async fn handle_confirmation_reply(&self, chat_id: &str, text: &str) -> Option<bool> {
        let (decision, notice) = self.take_confirmation_reply(chat_id, text);
        // Let-chain (edition 2024) rather than a nested `if let`: clippy's
        // collapsible_if, and it reads as one condition — "there is a hint and
        // delivering it failed".
        if let Some(notice) = notice
            && let Err(e) = self.platform_sender.send(chat_id, &notice).await
        {
            tracing::warn!("Failed to send confirmation notice: {}", e);
        }
        decision
    }

    /// The addressing rule set, executed in one lock acquisition so the FIFO view
    /// used for addressing and the removal cannot disagree.
    ///
    /// Returns `(decision, notice)`. `Some(..)` means an entry was consumed and its
    /// waiter unblocked (the caller must not forward the message to the Agent);
    /// `None` means nothing was approved. `notice` is only ever set together with
    /// `None`: a message we refuse to act on is still a message the user may want
    /// the Agent to see.
    fn take_confirmation_reply(&self, chat_id: &str, text: &str) -> (Option<bool>, Option<String>) {
        let Some(intent) = self.parse_keyword(text) else {
            return (None, None);
        };

        let mut pending = self.pending.lock().unwrap();
        // This chat's pending queue, oldest first. Filter on `entry.chat_id`
        // rather than the old `key.starts_with("{chat_id}:")` prefix test: chat
        // ids contain `':'` (e.g. `"group:1"`), so the prefix `"group:"` also
        // matched chat `"group"`'s sibling keys and could answer the wrong chat.
        let mut queue: Vec<(String, u64, String)> = pending
            .iter()
            .filter(|(_, entry)| entry.chat_id == chat_id)
            .map(|(key, entry)| (key.clone(), entry.seq, entry.tool_call_id.to_lowercase()))
            .collect();
        queue.sort_by_key(|(_, seq, _)| *seq);

        let approve = intent.approve;
        let keyword = intent.keyword;
        let target_key = match intent.designator.as_deref() {
            None => match queue.first() {
                Some((key, _, _)) => key.clone(),
                // Legacy behaviour, and deliberately silent: "ok" / "n" / "yes"
                // are ordinary chat words, so a stray bare keyword with nothing
                // pending must neither answer the user nor eat the message.
                None => return (None, None),
            },
            Some(raw) => {
                let designator = raw.trim_start_matches('#');
                if !designator.is_empty() && designator.chars().all(|c| c.is_ascii_digit()) {
                    // Ordinal addressing: digits can only have come from a
                    // `[N/M]` we printed, so a miss deserves a hint.
                    match designator.parse::<usize>() {
                        Ok(n) if (1..=queue.len()).contains(&n) => queue[n - 1].0.clone(),
                        Ok(_) | Err(_) => {
                            return (None, Some(ordinal_notice(&keyword, designator, queue.len())))
                        }
                    }
                } else {
                    let hits: Vec<&String> = queue
                        .iter()
                        .filter(|(_, _, id)| id.starts_with(designator))
                        .map(|(key, _, _)| key)
                        .collect();
                    match hits.len() {
                        // Not a prefix of any pending id — most likely prose
                        // ("yes please"), so leave the message to the Agent.
                        0 => return (None, None),
                        1 => hits[0].clone(),
                        // Ambiguous: refusing to guess whose file edit this
                        // approves is safer than picking a random one.
                        n => return (None, Some(ambiguous_notice(designator, n, &keyword))),
                    }
                }
            }
        };

        let entry = match pending.remove(&target_key) {
            Some(entry) => entry,
            None => return (None, None),
        };
        // A dropped sender means the waiting `request()` is already gone; the slot
        // still had to be consumed so the next reply addresses a live one.
        if let Some(sender) = entry.sender {
            let _ = sender.send(approve);
        }
        (Some(approve), None)
    }

    /// Split `text` into `keyword [designator]`, reusing [`ConfirmKeywords`] —
    /// there is deliberately no second keyword table here.
    ///
    /// Two guards keep ordinary messages out of the resolver:
    /// - the *whole first token* must be a keyword, not merely start with one
    ///   ("确认一下这个逻辑" is a question, not an approval);
    /// - at most one further token, so "yes let's go" stays prose.
    ///
    /// `manager.rs:435` already hands us `trim().to_lowercase()`; normalising again
    /// keeps direct callers working and makes `tool_call_id` prefix matching
    /// case-insensitive (provider ids are mixed case, the reply arrives lowercased).
    fn parse_keyword(&self, text: &str) -> Option<ReplyIntent> {
        let lowered = text.trim().to_lowercase();
        let mut tokens = lowered.split_whitespace();
        let head = tokens.next()?;
        // Same precedence as the old exact-match check (approve was tested first,
        // confirmer.rs:183-184): a word configured on both lists approves.
        let approve = self.keywords.approve.iter().any(|k| k == head);
        let reject = self.keywords.reject.iter().any(|k| k == head);
        if !approve && !reject {
            return None;
        }
        let designator = tokens.next();
        if tokens.next().is_some() {
            return None;
        }
        // A designator of nothing but '#' ("确认 #") carries no address, so it
        // degrades to the bare form instead of matching every pending id.
        let designator = designator
            .filter(|d| !d.trim_start_matches('#').is_empty())
            .map(str::to_string);
        Some(ReplyIntent {
            approve,
            keyword: head.to_string(),
            designator,
        })
    }

    /// This chat's in-flight confirmations, oldest first (FIFO order).
    pub fn pending_snapshot(&self, chat_id: &str) -> Vec<PendingInfo> {
        let pending = self.pending.lock().unwrap();
        let mut out: Vec<PendingInfo> = pending
            .iter()
            .filter(|(_, entry)| entry.chat_id == chat_id)
            .map(|(_, entry)| PendingInfo {
                tool_call_id: entry.tool_call_id.clone(),
                tool_name: entry.tool_name.clone(),
                origin: entry.origin.clone(),
                seq: entry.seq,
            })
            .collect();
        out.sort_by_key(|info| info.seq);
        out
    }

    /// Periodically clean up expired pending confirmations.
    ///
    /// Expired entries are removed; their waiting `request()` calls will then
    /// time out on their own `tokio::time::timeout`.
    pub fn cleanup_expired(&self) {
        let now = Instant::now();
        let mut pending = self.pending.lock().unwrap();
        pending.retain(|_, entry| now.duration_since(entry.created_at) < self.timeout);
    }

    fn remove_pending(&self, key: &str) {
        let mut pending = self.pending.lock().unwrap();
        pending.remove(key);
    }

    /// Fire-and-forget hint for the synchronous entry point. `handle_message` is
    /// async (manager.rs:433), so a runtime is available in production; outside
    /// one we only log, because losing a hint must never block or break routing.
    fn spawn_notice(&self, chat_id: &str, text: &str) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            tracing::debug!("confirmation hint not sent (no runtime): {}", text);
            return;
        };
        let sender = Arc::clone(&self.platform_sender);
        let chat = chat_id.to_string();
        let message = text.to_string();
        handle.spawn(async move {
            if let Err(e) = sender.send(&chat, &message).await {
                tracing::warn!("Failed to send confirmation notice: {}", e);
            }
        });
    }
}

/// How a user message addressed the pending queue (see [`Confirmer::parse_keyword`]).
struct ReplyIntent {
    approve: bool,
    /// The keyword token as typed, echoed back in hints.
    keyword: String,
    designator: Option<String>,
}

/// `[N/M]` for a freshly registered entry: `N` is its 1-based FIFO rank among this
/// chat's pending confirmations, `M` how many there are.
///
/// It is a snapshot: once an older entry is answered the survivors shift up, which
/// is why the prompt also prints the `tool_call_id` prefix — that addressing form
/// does not move.
fn fifo_position(
    pending: &HashMap<String, PendingConfirmation>,
    chat_id: &str,
    seq: u64,
) -> (usize, usize) {
    let mut rank = 1usize;
    let mut total = 0usize;
    for entry in pending.values() {
        if entry.chat_id != chat_id {
            continue;
        }
        total += 1;
        if entry.seq < seq {
            rank += 1;
        }
    }
    (rank, total)
}

/// `ToolCallInfo::origin` is stamped like `"subagent a1b2"` (RFC §7). Render it as
/// Chinese prose — "来自 subagent a1b2" reads badly in a Bot chat — and pass any
/// unexpected label through verbatim so it never silently disappears.
fn origin_label(origin: Option<&str>) -> Option<String> {
    let raw = origin?.trim();
    if raw.is_empty() {
        return None;
    }
    let id = raw
        .strip_prefix("subagent")
        .map(str::trim)
        .filter(|rest| !rest.is_empty());
    match id {
        Some(id) => Some(format!("子智能体 {}", id)),
        None => Some(raw.to_string()),
    }
}

/// Short form of a `tool_call_id` for prefix addressing. Providers use long opaque
/// ids; the resolver accepts any prefix, so a truncated form stays usable.
fn short_call_id(tool_call_id: &str) -> String {
    const KEEP: usize = 12;
    let chars: Vec<char> = tool_call_id.chars().collect();
    if chars.len() > KEEP {
        format!("{}…", chars[..KEEP].iter().collect::<String>())
    } else {
        tool_call_id.to_string()
    }
}

/// Hint for an ordinal that is not on the queue (including "nothing pending", which
/// is only reachable with an explicit number — a bare keyword stays silent).
fn ordinal_notice(keyword: &str, wanted: &str, total: usize) -> String {
    if total == 0 {
        return format!("ℹ️ 当前没有待确认的工具调用，\"{} {}\" 未生效。", keyword, wanted);
    }
    format!(
        "ℹ️ 没有第 {} 条待确认（当前共 {} 条），未批准任何调用。可用 \"{} 1\" ~ \"{} {}\"，或回复 \"{}\" 处理最早一条。",
        wanted, total, keyword, keyword, total, keyword
    )
}

fn ambiguous_notice(designator: &str, matches: usize, keyword: &str) -> String {
    format!(
        "ℹ️ \"{}\" 同时匹配 {} 条待确认，未批准任何调用。请改用序号，例如 \"{} 1\"。",
        designator, matches, keyword
    )
}

/// Build the inline confirmation prompt shown to the user.
///
/// `position` comes from [`fifo_position`] and is what makes `确认 N` usable;
/// `tool_call_id` is printed short so `确认 <前缀>` is usable too. The extra
/// addressing line only appears when the chat really holds several pending entries
/// — the common single-prompt case stays as short as before.
fn format_confirmation_prompt(
    tool_name: &str,
    arguments: &str,
    tool_call_id: &str,
    origin: Option<&str>,
    position: (usize, usize),
    timeout: Duration,
    keywords: &ConfirmKeywords,
) -> String {
    let secs = timeout.as_secs();
    let (rank, total) = position;
    let approve_hint = keywords
        .approve
        .first()
        .cloned()
        .unwrap_or_else(|| "确认".into());
    let reject_hint = keywords
        .reject
        .first()
        .cloned()
        .unwrap_or_else(|| "取消".into());
    // Pretty-print the arguments JSON if possible.
    let pretty_args = serde_json::from_str::<serde_json::Value>(arguments)
        .ok()
        .and_then(|v| serde_json::to_string_pretty(&v).ok())
        .unwrap_or_else(|| arguments.to_string());

    // Name the requester: the user must know whose file edit they are approving.
    let source = match origin_label(origin) {
        Some(label) => format!(" · 来自{}", label),
        None => String::new(),
    };
    let addressing = if total > 1 {
        format!(
            "\n多条待批：可用 \"{} {}\" 按序号，或 \"{} {}\" 指定本条",
            approve_hint,
            rank,
            approve_hint,
            short_call_id(tool_call_id)
        )
    } else {
        String::new()
    };

    format!(
        "⚠️ 需要确认工具调用 [{}/{}]{}\n\n工具: {}\n参数: {}\n\n回复 \"{}\" 或 \"{}\"{}\n({}秒内有效)",
        rank,
        total,
        source,
        tool_name,
        pretty_args,
        approve_hint,
        reject_hint,
        addressing,
        secs
    )
}

#[allow(dead_code)]
fn _ensure_agent_error_used() -> AgentError {
    // Keeps the AgentError import live for the public Result type.
    AgentError::InternalError(String::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::{MarkdownFeatures, PlatformCaps, SendResult, UploadResult};
    use async_trait::async_trait;
    use std::sync::Mutex as StdMutex;
    use tokio::sync::Mutex;

    struct MockSender {
        sent: StdMutex<Vec<(String, String)>>,
        caps: PlatformCaps,
    }

    impl MockSender {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                sent: StdMutex::new(Vec::new()),
                caps: PlatformCaps {
                    supports_edit: true,
                    returns_msg_id: true,
                    supports_markdown: true,
                    markdown_features: MarkdownFeatures::qq(),
                    supports_images: true,
                    supports_files: true,
                    max_upload_size: 20 * 1024 * 1024,
                    progress_hints: crate::adapter::HintPolicy::Always,
                    ..Default::default()
                },
            })
        }

        fn messages(&self) -> Vec<(String, String)> {
            self.sent.lock().unwrap().clone()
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
                msg_id: "mock-id".to_string(),
            })
        }
        async fn edit(&self, _chat_id: &str, _msg_id: &str, _text: &str) -> Result<()> {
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
            _chat_id: &str,
            _file_url: &str,
            _file_name: &str,
            _media_type: &str,
        ) -> Result<SendResult> {
            Ok(SendResult {
                msg_id: "mock-media-id".to_string(),
            })
        }
        fn capabilities(&self) -> PlatformCaps {
            self.caps.clone()
        }
    }

    fn tool_info(id: &str, name: &str) -> ToolCallInfo {
        ToolCallInfo {
            id: id.to_string(),
            name: name.to_string(),
            arguments: "{}".to_string(),
            origin: None,
        }
    }

    fn tool_info_origin(id: &str, name: &str, origin: Option<&str>) -> ToolCallInfo {
        ToolCallInfo {
            id: id.to_string(),
            name: name.to_string(),
            arguments: "{}".to_string(),
            origin: origin.map(str::to_string),
        }
    }

    /// Poll until `cond` holds (spawned `request()` tasks register behind an
    /// `await`, so registration order is genuinely racy in these tests — that is
    /// the point: the assertions read the order back from `pending_snapshot`).
    async fn wait_until(cond: impl Fn() -> bool) {
        for _ in 0..400 {
            if cond() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("condition not reached in time");
    }

    /// Spawn one `request()` per `(id, name)` and wait until all are pending.
    async fn spawn_pending(
        confirmer: &Arc<Confirmer>,
        chat_id: &str,
        infos: &[(&str, &str)],
    ) -> Vec<tokio::task::JoinHandle<bool>> {
        let mut handles = Vec::new();
        for (id, name) in infos {
            let c = confirmer.clone();
            let info = tool_info(id, name);
            let chat = chat_id.to_string();
            handles.push(tokio::spawn(async move {
                c.request(&chat, &info, false).await.unwrap()
            }));
        }
        let want = infos.len();
        let cid = chat_id.to_string();
        let c = confirmer.clone();
        wait_until(move || c.pending_snapshot(&cid).len() == want).await;
        handles
    }

    #[tokio::test]
    async fn auto_approve_skips_prompt() {
        let sender = MockSender::new();
        let confirmer = Confirmer::new(sender.clone(), Duration::from_secs(60));
        let info = tool_info("tc1", "bash");
        let approved = confirmer.request("group:1", &info, true).await.unwrap();
        assert!(approved);
        // No prompt message should have been sent.
        assert!(sender.messages().is_empty());
    }

    #[tokio::test]
    async fn approve_keyword_resolves_pending() {
        let sender = MockSender::new();
        let confirmer = Arc::new(Confirmer::new(sender.clone(), Duration::from_secs(5)));
        let info = tool_info("tc2", "write");

        let confirmer_clone = confirmer.clone();
        let handle =
            tokio::spawn(async move { confirmer_clone.request("group:1", &info, false).await });

        // Give the request a moment to register.
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Simulate the user replying with an approve keyword.
        let result = confirmer.check_confirmation_response("group:1", "确认");
        assert_eq!(result, Some(true));

        let approved = handle.await.unwrap().unwrap();
        assert!(approved);
        // A confirm prompt + an "已确认" notice were sent.
        let msgs = sender.messages();
        assert!(msgs.iter().any(|(_, t)| t.contains("需要确认")));
        assert!(msgs.iter().any(|(_, t)| t.contains("已确认")));
    }

    #[tokio::test]
    async fn reject_keyword_resolves_pending() {
        let sender = MockSender::new();
        let confirmer = Arc::new(Confirmer::new(sender.clone(), Duration::from_secs(5)));
        let info = tool_info("tc3", "bash");

        let confirmer_clone = confirmer.clone();
        let handle =
            tokio::spawn(async move { confirmer_clone.request("group:2", &info, false).await });

        tokio::time::sleep(Duration::from_millis(50)).await;
        let result = confirmer.check_confirmation_response("group:2", "取消");
        assert_eq!(result, Some(false));

        let approved = handle.await.unwrap().unwrap();
        assert!(!approved);
    }

    #[tokio::test]
    async fn non_keyword_message_returns_none() {
        let sender = MockSender::new();
        let confirmer = Arc::new(Confirmer::new(sender.clone(), Duration::from_secs(60)));
        let info = tool_info("tc4", "bash");

        // Register a pending request (don't await it).
        let confirmer_clone = confirmer.clone();
        let handle = tokio::spawn(async move {
            // Use a short timeout so the test doesn't hang if logic is wrong;
            // we'll resolve it before then.
            confirmer_clone.request("group:3", &info, false).await
        });
        tokio::time::sleep(Duration::from_millis(50)).await;

        // A normal chat message is not a confirmation reply.
        assert_eq!(
            confirmer.check_confirmation_response("group:3", "hello world"),
            None
        );

        // Resolve so the spawned task exits cleanly.
        assert_eq!(
            confirmer.check_confirmation_response("group:3", "yes"),
            Some(true)
        );
        let _ = handle.await.unwrap();
    }

    #[tokio::test]
    async fn no_pending_returns_none() {
        let sender = MockSender::new();
        let confirmer = Confirmer::new(sender.clone(), Duration::from_secs(5));
        // No pending confirmation → keyword is treated as a normal message.
        assert_eq!(
            confirmer.check_confirmation_response("group:9", "确认"),
            None
        );
        // ...and silently: "ok"/"n" are ordinary chat words, so answering them
        // with "没有待确认的工具调用" would be noise.
        assert_eq!(confirmer.handle_confirmation_reply("group:9", "ok").await, None);
        assert!(sender.messages().is_empty());
    }

    #[tokio::test]
    async fn timeout_returns_false() {
        let sender = MockSender::new();
        let confirmer = Confirmer::new(sender.clone(), Duration::from_millis(80));
        let info = tool_info("tc5", "bash");

        let approved = confirmer.request("group:4", &info, false).await.unwrap();
        assert!(!approved);
        // A timeout notice was sent.
        assert!(sender.messages().iter().any(|(_, t)| t.contains("超时")));
    }

    /// FIFO determinism. Replaces the old `only_first_pending_per_chat_resolved`,
    /// which only asserted "some entry got resolved" because "the first prefix
    /// match" of a `HashMap` is not observable (confirmer.rs:191-194 before the
    /// rewrite). Under the old code this test's core assertion is a coin flip.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_inserts_drain_in_seq_order() {
        let sender = MockSender::new();
        // Long timeout: nothing here may resolve by accident.
        let confirmer = Arc::new(Confirmer::new(sender.clone(), Duration::from_secs(30)));

        let infos: Vec<(String, &'static str)> =
            (0..8).map(|i| (format!("call_{i:02}"), "bash")).collect();
        let pairs: Vec<(&str, &str)> = infos
            .iter()
            .map(|(id, name)| (id.as_str(), *name))
            .collect();
        let handles = spawn_pending(&confirmer, "group:5", &pairs).await;

        let queue = confirmer.pending_snapshot("group:5");
        assert_eq!(queue.len(), 8);
        assert!(
            queue.windows(2).all(|w| w[0].seq < w[1].seq),
            "snapshot must be ascending by registration sequence, got {:?}",
            queue.iter().map(|p| (p.tool_call_id.as_str(), p.seq)).collect::<Vec<_>>()
        );

        // Eight bare approvals must consume the queue strictly oldest-first.
        for step in 0..8 {
            let before = confirmer.pending_snapshot("group:5");
            let head = before[0].clone();
            assert_eq!(
                confirmer.check_confirmation_response("group:5", "确认"),
                Some(true),
                "step {step}"
            );
            let after = confirmer.pending_snapshot("group:5");
            assert_eq!(after.len(), before.len() - 1, "step {step}");
            assert!(
                !after.iter().any(|p| p.tool_call_id == head.tool_call_id),
                "bare 确认 must answer the FIFO head ({}), not an arbitrary slot",
                head.tool_call_id
            );
        }

        for handle in handles {
            assert!(handle.await.unwrap(), "every waiter was approved");
        }
    }

    /// Two concurrent registrations + a bare keyword: the entry that was
    /// registered first (lowest seq) must be the one answered.
    #[tokio::test]
    async fn bare_approve_answers_earliest_registered() {
        let sender = MockSender::new();
        let confirmer = Arc::new(Confirmer::new(sender.clone(), Duration::from_secs(2)));
        let handles =
            spawn_pending(&confirmer, "group:6", &[("tc-a", "bash"), ("tc-b", "write")]).await;

        let queue = confirmer.pending_snapshot("group:6");
        let (first, second) = (&queue[0], &queue[1]);
        assert!(first.seq < second.seq);

        assert_eq!(
            confirmer.check_confirmation_response("group:6", "确认"),
            Some(true)
        );
        let after = confirmer.pending_snapshot("group:6");
        assert_eq!(after.len(), 1);
        assert_eq!(
            after[0].tool_call_id, second.tool_call_id,
            "the survivor must be the later registration"
        );

        // The other waiter now takes the rejection; both futures settle.
        assert_eq!(
            confirmer.check_confirmation_response("group:6", "取消"),
            Some(false)
        );
        assert!(confirmer.pending_snapshot("group:6").is_empty());
        let mut waiters = handles.into_iter();
        let decisions = [
            waiters.next().unwrap().await.unwrap(),
            waiters.next().unwrap().await.unwrap(),
        ];
        assert_eq!(decisions.iter().filter(|d| **d).count(), 1);
        assert_eq!(decisions.iter().filter(|d| !**d).count(), 1);
    }

    #[tokio::test]
    async fn ordinal_designator_addresses_nth_in_fifo_order() {
        let sender = MockSender::new();
        let confirmer = Arc::new(Confirmer::new(sender.clone(), Duration::from_secs(10)));
        let handles = spawn_pending(
            &confirmer,
            "group:7",
            &[("call_1", "bash"), ("call_2", "write"), ("call_3", "edit")],
        )
        .await;

        let queue = confirmer.pending_snapshot("group:7");
        // "确认 2" hits the middle entry, not the head.
        assert_eq!(
            confirmer.check_confirmation_response("group:7", "确认 2"),
            Some(true)
        );
        let after = confirmer.pending_snapshot("group:7");
        assert_eq!(after.len(), 2);
        assert_eq!(
            after.iter().map(|p| p.seq).collect::<Vec<_>>(),
            vec![queue[0].seq, queue[2].seq],
            "序号 2 应消费 FIFO 第二条"
        );

        // Positions shift: "取消 1" now means the oldest survivor.
        assert_eq!(
            confirmer.check_confirmation_response("group:7", "取消 1"),
            Some(false)
        );
        let after = confirmer.pending_snapshot("group:7");
        assert_eq!(after[0].seq, queue[2].seq);

        // Drain the last one so the spawned waiters finish.
        assert_eq!(
            confirmer.check_confirmation_response("group:7", "取消"),
            Some(false)
        );
        for handle in handles {
            handle.await.unwrap();
        }
    }

    #[tokio::test]
    async fn id_prefix_unique_match_resolves_that_entry() {
        let sender = MockSender::new();
        let confirmer = Arc::new(Confirmer::new(sender.clone(), Duration::from_secs(10)));
        let handles = spawn_pending(
            &confirmer,
            "group:8",
            &[("call_alpha_111", "bash"), ("call_beta_222", "write")],
        )
        .await;

        // Prefix matching is case-insensitive: the manager lowercases the reply
        // (manager.rs:435) while provider ids are mixed case.
        assert_eq!(
            confirmer.check_confirmation_response("group:8", "确认 call_alpha"),
            Some(true)
        );
        let after = confirmer.pending_snapshot("group:8");
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].tool_call_id, "call_beta_222");

        // The printed short id (truncated) is a valid prefix too.
        assert_eq!(
            confirmer.check_confirmation_response("group:8", "取消 call_beta"),
            Some(false)
        );
        assert!(confirmer.pending_snapshot("group:8").is_empty());
        for handle in handles {
            handle.await.unwrap();
        }
    }

    #[tokio::test]
    async fn ambiguous_prefix_approves_nothing_and_hints() {
        let sender = MockSender::new();
        let confirmer = Arc::new(Confirmer::new(sender.clone(), Duration::from_secs(10)));
        let handles = spawn_pending(
            &confirmer,
            "group:9",
            &[("call_a1_left", "bash"), ("call_a1_right", "write")],
        )
        .await;

        // "确认 call_a1" matches both → ambiguity notice, nothing approved.
        assert_eq!(
            confirmer.handle_confirmation_reply("group:9", "确认 call_a1").await,
            None
        );
        assert_eq!(confirmer.pending_snapshot("group:9").len(), 2);
        let sent = sender.messages();
        let hint = sent
            .iter()
            .find(|(_, t)| t.contains("同时匹配"))
            .expect("歧义提示");
        assert!(hint.1.contains("未批准任何调用"), "got: {}", hint.1);

        // Drain so the waiters do not linger.
        for _ in 0..2 {
            confirmer.check_confirmation_response("group:9", "取消");
        }
        for handle in handles {
            handle.await.unwrap();
        }
    }

    #[tokio::test]
    async fn ordinal_out_of_range_approves_nothing_and_hints() {
        let sender = MockSender::new();
        let confirmer = Arc::new(Confirmer::new(sender.clone(), Duration::from_secs(10)));
        let handles =
            spawn_pending(&confirmer, "group:10", &[("call_x", "bash"), ("call_y", "write")]).await;

        assert_eq!(
            confirmer.handle_confirmation_reply("group:10", "确认 9").await,
            None
        );
        assert_eq!(confirmer.pending_snapshot("group:10").len(), 2);
        assert!(sender
            .messages()
            .iter()
            .any(|(_, t)| t.contains("没有第 9 条待确认")));

        // "确认 0" is not a slot either (1-based), and 序号 beyond usize still
        // parses as an ordinal rather than as an id prefix.
        assert_eq!(confirmer.check_confirmation_response("group:10", "取消 0"), None);
        assert_eq!(
            confirmer.check_confirmation_response("group:10", "取消 99999999999999999999999"),
            None
        );
        assert_eq!(confirmer.pending_snapshot("group:10").len(), 2);

        for _ in 0..2 {
            confirmer.check_confirmation_response("group:10", "取消");
        }
        for handle in handles {
            handle.await.unwrap();
        }
    }

    /// Guard against eating ordinary messages — the whole reason parsing is
    /// keyword-first and token-strict.
    #[tokio::test]
    async fn ordinary_messages_are_not_confirmation_replies() {
        let sender = MockSender::new();
        let confirmer = Arc::new(Confirmer::new(sender.clone(), Duration::from_secs(10)));
        let handles = spawn_pending(&confirmer, "group:11", &[("call_keep", "bash")]).await;

        for text in [
            "确认一下这个逻辑对不对",   // starts with the keyword, but is a sentence
            "yes please",              // trailing prose, not an id prefix
            "ok then let us ship it",  // 3+ tokens
            "no way that works",       // reject keyword + prose
            "取消 这条 规则",            // ordinal slot + trailing token
        ] {
            assert_eq!(
                confirmer.handle_confirmation_reply("group:11", text).await,
                None,
                "{text:?} must not be eaten by the confirmer"
            );
        }
        assert_eq!(confirmer.pending_snapshot("group:11").len(), 1);
        // None of them may draw a hint either: a bot that answers every "ok" with
        // "当前没有待确认的工具调用" is unusable in a group chat.
        assert_eq!(
            sender
                .messages()
                .iter()
                .filter(|(_, t)| t.contains("ℹ️"))
                .count(),
            0,
            "prose must not trigger confirmation hints: {:?}",
            sender.messages()
        );

        assert_eq!(
            confirmer.check_confirmation_response("group:11", "取消"),
            Some(false)
        );
        for handle in handles {
            handle.await.unwrap();
        }
    }

    /// Cross-chat safety: `chat_id` contains `':'`, so the old
    /// `key.starts_with("{chat_id}:")` lookup let chat `"group"` steal the pending
    /// entry of chat `"group:1"`.
    #[tokio::test]
    async fn replies_never_cross_chats() {
        let sender = MockSender::new();
        let confirmer = Arc::new(Confirmer::new(sender.clone(), Duration::from_secs(10)));
        let other = {
            let c = confirmer.clone();
            let info = tool_info("call_other_chat", "write");
            tokio::spawn(async move { c.request("group:1", &info, false).await.unwrap() })
        };
        wait_until(|| confirmer.pending_snapshot("group:1").len() == 1).await;
        let mine = {
            let c = confirmer.clone();
            let info = tool_info("call_mine", "bash");
            tokio::spawn(async move { c.request("group", &info, false).await.unwrap() })
        };
        wait_until(|| confirmer.pending_snapshot("group").len() == 1).await;

        assert_eq!(confirmer.check_confirmation_response("group", "确认"), Some(true));
        assert!(confirmer.pending_snapshot("group").is_empty());
        assert_eq!(
            confirmer.pending_snapshot("group:1").len(),
            1,
            "the other chat's pending entry must survive"
        );

        confirmer.check_confirmation_response("group:1", "取消");
        assert!(mine.await.unwrap());
        assert!(!other.await.unwrap());
    }

    /// The single-pending case must keep the legacy shape: position printed, no
    /// source line, no extra addressing line. `request()` is driven to its
    /// timeout so the call returns without an external reply.
    #[tokio::test]
    async fn prompt_of_lone_pending_keeps_legacy_shape() {
        let sender = MockSender::new();
        let confirmer = Confirmer::new(sender.clone(), Duration::from_millis(80));

        let approved = confirmer
            .request("group:12", &tool_info("call_parent", "bash"), false)
            .await
            .unwrap();
        assert!(!approved, "unanswered request times out as a rejection");

        let prompt = &sender.messages()[0].1;
        assert!(prompt.contains("⚠️ 需要确认工具调用 [1/1]"), "got: {prompt}");
        assert!(!prompt.contains("子智能体"), "got: {prompt}");
        assert!(!prompt.contains("多条待批"), "got: {prompt}");
        assert!(prompt.contains("工具: bash"), "got: {prompt}");
        assert!(prompt.contains("回复 \"确认\" 或 \"取消\""), "got: {prompt}");
    }

    /// Second entry of two pending must advertise `[2/2]`, the subagent source,
    /// and both addressing forms.
    #[tokio::test]
    async fn prompt_names_subagent_origin() {
        let sender = MockSender::new();
        let confirmer = Arc::new(Confirmer::new(sender.clone(), Duration::from_secs(10)));

        let parent = {
            let c = confirmer.clone();
            let info = tool_info_origin("call_parent", "bash", None);
            tokio::spawn(async move { c.request("group:13", &info, false).await.unwrap() })
        };
        wait_until(|| confirmer.pending_snapshot("group:13").len() == 1).await;
        let child = {
            let c = confirmer.clone();
            let info = tool_info_origin("call_child_9f3a1b2c4d5e6f70", "write", Some("subagent a1b2"));
            tokio::spawn(async move { c.request("group:13", &info, false).await.unwrap() })
        };
        wait_until(|| confirmer.pending_snapshot("group:13").len() == 2).await;

        let prompts: Vec<String> = sender
            .messages()
            .iter()
            .filter(|(_, t)| t.contains("需要确认"))
            .map(|(_, t)| t.clone())
            .collect();
        assert_eq!(prompts.len(), 2, "got: {prompts:?}");
        // `[N/M]` is the snapshot at render time: the parent was still the only
        // pending entry when its prompt went out, so it prints `[1/1]` and keeps
        // the short legacy shape (no addressing line). The bubbled child, printed
        // with two entries queued, must carry both the slot and the source.
        assert!(
            prompts[0].contains("[1/1]"),
            "parent prompt must show its slot at render time: {}",
            prompts[0]
        );
        assert!(
            !prompts[0].contains("多条待批"),
            "a lone pending entry must not get the addressing line: {}",
            prompts[0]
        );
        let child_prompt = prompts.iter().find(|p| p.contains("工具: write")).unwrap();
        assert!(
            child_prompt.contains("[2/2]"),
            "child prompt must show its FIFO slot: {child_prompt}"
        );
        assert!(
            child_prompt.contains("来自子智能体 a1b2"),
            "child prompt must name the requester: {child_prompt}"
        );
        assert!(
            child_prompt.contains("call_child_9…"),
            "child prompt must print a usable (truncated) id prefix: {child_prompt}"
        );
        assert!(
            child_prompt.contains("确认 2") && child_prompt.contains("多条待批"),
            "child prompt must teach the addressing forms: {child_prompt}"
        );

        for reply in ["确认", "取消"] {
            confirmer.check_confirmation_response("group:13", reply);
        }
        parent.await.unwrap();
        child.await.unwrap();
    }

    /// The core §7.1 case: one entry from the parent and one bubbled up by a
    /// subagent pending in the same chat. An ordinal reply must hit the right one,
    /// and `origin` must only affect the wording — never the addressing.
    #[tokio::test]
    async fn parent_and_subagent_pending_are_addressed_separately() {
        let sender = MockSender::new();
        let confirmer = Arc::new(Confirmer::new(sender.clone(), Duration::from_secs(10)));

        // Registered first on purpose (waited for), so FIFO head == parent.
        let parent = {
            let c = confirmer.clone();
            let info = tool_info_origin("call_parent", "bash", None);
            tokio::spawn(async move { c.request("group:14", &info, false).await.unwrap() })
        };
        wait_until(|| confirmer.pending_snapshot("group:14").len() == 1).await;
        let child = {
            let c = confirmer.clone();
            let info =
                tool_info_origin("call_child", "write", Some("subagent a1b2"));
            tokio::spawn(async move { c.request("group:14", &info, false).await.unwrap() })
        };
        wait_until(|| confirmer.pending_snapshot("group:14").len() == 2).await;

        let queue = confirmer.pending_snapshot("group:14");
        assert_eq!(queue[0].origin, None, "head is the parent's call");
        assert_eq!(
            queue[1].origin.as_deref(),
            Some("subagent a1b2"),
            "the bubbled entry keeps its source while pending"
        );

        // "确认 2" == the subagent's entry; the parent's must stay untouched.
        assert_eq!(
            confirmer.check_confirmation_response("group:14", "确认 2"),
            Some(true)
        );
        let left = confirmer.pending_snapshot("group:14");
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].tool_call_id, "call_parent");

        // A bare keyword now points at the surviving (oldest) entry: the parent's.
        assert_eq!(
            confirmer.check_confirmation_response("group:14", "取消"),
            Some(false)
        );
        assert!(confirmer.pending_snapshot("group:14").is_empty());

        assert!(
            child.await.unwrap(),
            "序号答复必须落到子的那条等待者身上"
        );
        assert!(
            !parent.await.unwrap(),
            "父的那条必须由裸「取消」拒掉，不能被顺带批准"
        );
    }

    #[test]
    fn format_prompt_helpers() {
        let keywords = ConfirmKeywords::default();
        let plain = format_confirmation_prompt(
            "edit",
            "{\"path\":\"a.txt\"}",
            "call_short",
            None,
            (1, 1),
            Duration::from_secs(60),
            &keywords,
        );
        assert!(plain.contains("[1/1]"), "got: {plain}");
        assert!(plain.contains("工具: edit"), "got: {plain}");
        assert!(plain.contains("\"path\": \"a.txt\""), "got: {plain}");
        assert!(plain.contains("(60秒内有效)"), "got: {plain}");
        assert!(!plain.contains("多条待批"), "got: {plain}");

        let bubbled = format_confirmation_prompt(
            "write",
            "{}",
            "call_0123456789abcdef",
            Some("subagent a1b2"),
            (3, 4),
            Duration::from_secs(45),
            &keywords,
        );
        assert!(bubbled.contains("[3/4] · 来自子智能体 a1b2"), "got: {bubbled}");
        assert!(bubbled.contains("工具: write"), "got: {bubbled}");
        // Truncated id keeps the prompt readable and stays a valid prefix.
        assert!(bubbled.contains("call_0123456…"), "got: {bubbled}");
        assert!(bubbled.contains("确认 3"), "got: {bubbled}");

        // Unknown origin labels are shown, never dropped.
        let odd = format_confirmation_prompt(
            "bash",
            "{}",
            "id",
            Some("worker-7"),
            (1, 2),
            Duration::from_secs(5),
            &keywords,
        );
        assert!(odd.contains("来自worker-7"), "got: {odd}");    }

    #[test]
    fn cleanup_expired_removes_old_entries() {
        // cleanup_expired only touches the map; we can't easily test timing
        // without a pending entry registered via request(). This is a smoke
        // test that it doesn't panic on an empty map.
        let sender = MockSender::new();
        let confirmer = Confirmer::new(sender, Duration::from_secs(1));
        confirmer.cleanup_expired();
    }

    // Suppress unused-import warning for Mutex (kept for potential future tests).
    #[allow(dead_code)]
    fn _use_mutex() -> Mutex<()> {
        Mutex::new(())
    }
}
