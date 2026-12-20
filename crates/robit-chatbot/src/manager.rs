//! Multi-session Bot orchestrator.
//!
//! [`ChatbotManager<T>`] is the core of `robit-chatbot`. It connects to a
//! platform via [`PlatformAdapter`](crate::adapter::PlatformAdapter), receives
//! chat events, and routes each message to an independent Agent session — one
//! Agent per chat, matching the `robit-gui` pattern. Sessions are persisted to
//! SQLite keyed by platform `chat_id`, so a chat that messages the bot again
//! after its in-memory Agent expired gets a fresh session backed by the same
//! DB record.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use robit_agent::event::{FrontendMessage, SessionId};
use robit_agent::frontend::Frontend;
use robit_agent::schedule::{
    self, FireInfo, Owner, ScheduleBinding, ScheduleContext, ScheduleDelivery, ScheduleSettings,
    ScheduleStore, ScheduledTask, Scheduler, TaskScope, TaskStatus,
};
use robit_agent::storage::{self, resolve_db_path};
use robit_agent::tool::ToolCallInfo;
use robit_agent::{Agent, AgentError, SkillRegistry, ToolRegistry};
use robit_ai::config::{BotConfig, MediaRetentionConfig, RobitConfig};
use robit_ai::LlmClient;
use rusqlite::Connection;
use tokio::sync::{mpsc, Mutex};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::adapter::{
    ChatMessage, PlatformAdapter, PlatformCaps, PlatformEvent, SendResult, UploadResult,
};
use crate::confirmer::{ConfirmKeywords, Confirmer};
use crate::extensions::PlatformExtWrapper;
use crate::frontend::{ChatbotFrontend, PlatformExt, PlatformSender};

/// How often the cleanup loop scans for idle sessions.
const CLEANUP_INTERVAL: Duration = Duration::from_secs(300); // 5 minutes

/// Bounded window on shutdown for in-flight Agent turns to finish before the
/// process exits. The bot binaries exit immediately on a second Ctrl+C, so a
/// long turn cannot hold the process hostage.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(15);

/// 第 2 级（取消回合）之后再给的收尾窗口。比 `SHUTDOWN_GRACE` 短得多：
/// `TurnCancel` 的检查点在 step 边界与逐 chunk，正常情况几百毫秒内就退出；
/// 还不退的基本是卡在不可控 I/O 上的，直接进第 3 级 abort。
const CANCEL_GRACE: Duration = Duration::from_secs(5);

/// Handle to a running Agent instance for one chat.
pub struct AgentHandle {
    /// Send messages (user input) to the Agent loop.
    pub message_tx: mpsc::Sender<FrontendMessage>,
    pub session_id: String,
    pub last_active_at: Instant,
    /// Frontend reference for saving user messages.
    pub frontend: Arc<ChatbotFrontend>,
    /// True while a turn is in flight (shared with the frontend). The idle
    /// cleanup skips busy sessions so long turns are never evicted mid-run.
    pub busy: Arc<AtomicBool>,
    /// Join handle of the Agent loop task. Retained so shutdown can wait for
    /// in-flight turns to finish (see `drain_agents`).
    task: tokio::task::JoinHandle<()>,
    /// 回合取消句柄（`/stop`）。此前 `/stop` 只是往 `message_rx` 塞一条
    /// `Cancel` 再回一句"已发送停止信号"——而该通道在回合进行中根本不读，
    /// 于是回显是假的、停止也没发生。
    pub turn_cancel: robit_agent::TurnCancel,
    /// 上下文自省快照（`/context` 主路径：Manager 本地读，不入档案、不等回合）。
    pub context: robit_agent::ContextWatcher,
}

/// Bridge from a concrete `PlatformAdapter` to the platform-agnostic
/// `PlatformSender` trait used by `ChatbotFrontend` and `Confirmer`.
struct PlatformSenderBridge<T: PlatformAdapter> {
    platform: Arc<T>,
    caps: PlatformCaps,
}

#[async_trait]
impl<T: PlatformAdapter> PlatformSender for PlatformSenderBridge<T> {
    async fn send(&self, chat_id: &str, text: &str) -> robit_agent::error::Result<SendResult> {
        self.platform.send_message(chat_id, text).await
    }
    /// Must delegate explicitly: the trait's default implementation would call
    /// `send` and silently turn "best effort" back into a queued send.
    async fn send_best_effort(
        &self,
        chat_id: &str,
        text: &str,
    ) -> robit_agent::error::Result<Option<SendResult>> {
        self.platform.send_message_best_effort(chat_id, text).await
    }
    /// Must delegate explicitly: the trait's default is a no-op, which would
    /// silently swallow the platform's typing implementation.
    async fn set_typing(&self, chat_id: &str, active: bool) -> robit_agent::error::Result<()> {
        self.platform.set_typing(chat_id, active).await
    }
    async fn edit(
        &self,
        chat_id: &str,
        msg_id: &str,
        text: &str,
    ) -> robit_agent::error::Result<()> {
        self.platform.edit_message(chat_id, msg_id, text).await
    }
    async fn upload_file(
        &self,
        chat_id: &str,
        file_path: &str,
        media_type: &str,
    ) -> robit_agent::error::Result<UploadResult> {
        self.platform
            .upload_file(chat_id, file_path, media_type)
            .await
    }
    async fn send_media_message(
        &self,
        chat_id: &str,
        file_url: &str,
        file_name: &str,
        media_type: &str,
    ) -> robit_agent::error::Result<SendResult> {
        self.platform
            .send_media_message(chat_id, file_url, file_name, media_type)
            .await
    }
    fn capabilities(&self) -> PlatformCaps {
        self.caps.clone()
    }
}

/// Shared scheduled-task handle (store + wake + resolved settings), present
/// only when `[app.schedule] enabled = true`. Cloned into every session's
/// `ScheduleContext` and into the host-level scheduler loop.
#[derive(Clone)]
struct ScheduleShared {
    store: ScheduleStore,
    wake: Arc<tokio::sync::Notify>,
    settings: ScheduleSettings,
}

/// Core orchestrator for multi-session Bot operations.
pub struct ChatbotManager<T: PlatformAdapter> {
    /// The connected platform adapter, shared with the sender bridge.
    platform: Arc<T>,
    /// Active Agent instances, keyed by chat_id. Shared with the cleanup loop.
    agents: Arc<Mutex<HashMap<String, AgentHandle>>>,
    /// Platform identifier recorded as session `source` (from the adapter).
    source: &'static str,
    /// Instance namespace for session identity (`[app.bot] instance_id`,
    /// default `""`); separates same-platform instances sharing one DB (H4).
    namespace: String,
    /// Host-provided persona prompt (config `[app.bot] system_prompt` /
    /// `system_prompt_file`); `None` keeps the `AGENTS.md` file lookup
    /// (legacy `agent.md` is still accepted).
    custom_prompt: Option<String>,
    /// Retention policy for the inbound `media/` directory (default off).
    media_retention: MediaRetentionConfig,
    /// SQLite connection for session persistence.
    db: Arc<Mutex<Connection>>,
    config: RobitConfig,
    working_dir: PathBuf,
    llm_client: Arc<LlmClient>,
    tool_registry: Arc<ToolRegistry>,
    skill_registry: Arc<SkillRegistry>,
    /// Shared platform sender (wraps the adapter).
    platform_sender: Arc<dyn PlatformSender>,
    /// Shared tool confirmation coordinator.
    confirmer: Arc<Confirmer>,
    auto_approve: bool,
    context_window: Option<u64>,
    /// Idle session expiry.
    session_timeout: Duration,
    /// Scheduled-task handle (`[app.schedule]`); `None` = feature off.
    schedule: Option<ScheduleShared>,
}

impl<T: PlatformAdapter> ChatbotManager<T> {
    /// Create a new `ChatbotManager`.
    ///
    /// Opens (or creates) the session database and initializes the shared
    /// `Confirmer` and platform sender bridge. `platform` must already be
    /// connected (the platform crate owns connection lifecycle).
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        platform: Arc<T>,
        config: RobitConfig,
        working_dir: PathBuf,
        llm_client: Arc<LlmClient>,
        tool_registry: Arc<ToolRegistry>,
        skill_registry: Arc<SkillRegistry>,
    ) -> Result<Self, ManagerError> {
        let caps = T::capabilities();
        let platform_sender: Arc<dyn PlatformSender> = Arc::new(PlatformSenderBridge {
            platform: Arc::clone(&platform),
            caps: caps.clone(),
        });

        // Resolve bot settings (with defaults).
        let bot = config.app.as_ref().and_then(|a| a.bot.as_ref());
        let auto_approve = config
            .app
            .as_ref()
            .and_then(|a| a.auto_approve)
            .unwrap_or(false);
        let confirm_timeout =
            Duration::from_secs(bot.and_then(|b| b.confirm_timeout_secs).unwrap_or(60));
        let session_timeout =
            Duration::from_secs(bot.and_then(|b| b.session_timeout_minutes).unwrap_or(30) * 60);
        let global_storage = config
            .app
            .as_ref()
            .and_then(|a| a.global_storage)
            .unwrap_or(false);
        let context_window = llm_client.resolved().context_window;
        let custom_prompt = resolve_custom_prompt(bot, &working_dir);
        let media_retention = bot.and_then(|b| b.media.clone()).unwrap_or_default();
        let namespace = bot.and_then(|b| b.instance_id.clone()).unwrap_or_default();

        // Build the confirmer (optionally with custom keywords).
        let confirmer = match bot.and_then(|b| b.confirm_keywords.as_ref()) {
            Some(kw) => Confirmer::with_keywords(
                Arc::clone(&platform_sender),
                confirm_timeout,
                ConfirmKeywords {
                    approve: kw.approve.clone().unwrap_or_default(),
                    reject: kw.reject.clone().unwrap_or_default(),
                },
            ),
            None => Confirmer::new(Arc::clone(&platform_sender), confirm_timeout),
        };
        let confirmer = Arc::new(confirmer);

        // Open and initialize the database.
        let db_path = resolve_db_path(&working_dir, global_storage)?;
        if let Some(parent) = db_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let conn = Connection::open(&db_path).map_err(ManagerError::DbOpen)?;
        storage::init_db(&conn).map_err(ManagerError::DbInit)?;
        let db = Arc::new(Mutex::new(conn));

        // Scheduled tasks: open a second connection to the same DB (same
        // pattern as the memory tools) only when the feature is enabled.
        let schedule_settings = ScheduleSettings::from_config(&config);
        let schedule = if schedule_settings.enabled {
            let store = ScheduleStore::open(&db_path)
                .map_err(|e| ManagerError::ScheduleOpen(e.to_string()))?;
            Some(ScheduleShared {
                store,
                wake: Arc::new(tokio::sync::Notify::new()),
                settings: schedule_settings,
            })
        } else {
            None
        };

        Ok(Self {
            platform,
            agents: Arc::new(Mutex::new(HashMap::new())),
            source: T::platform_name(),
            namespace,
            custom_prompt,
            media_retention,
            db,
            config,
            working_dir,
            llm_client,
            tool_registry,
            skill_registry,
            platform_sender,
            confirmer,
            auto_approve,
            context_window,
            session_timeout,
            schedule,
        })
    }

    /// The connected adapter.
    ///
    /// Hosts normally keep their own `Arc<Adapter>` from `connect()` and do not
    /// need this; it exists so a host that only retained the manager can still
    /// reach adapter-specific read APIs (e.g. an adapter's outbound-budget
    /// snapshot for a "can I push now?" UI). Adapters that enforce a send budget
    /// should expose that state per the convention documented on
    /// [`PlatformAdapter`](crate::adapter::PlatformAdapter).
    pub fn platform(&self) -> Arc<T> {
        Arc::clone(&self.platform)
    }

    /// Main event loop. Connects to the platform, then processes events forever.
    /// Returns when the platform disconnects, an error occurs, or `shutdown`
    /// is cancelled (Ctrl+C in the main binary). Before returning, in-flight
    /// Agent turns get up to [`SHUTDOWN_GRACE`] to finish their current reply.
    pub async fn run(&self, shutdown: CancellationToken) -> Result<(), AgentError> {
        // Spawn the idle-session cleanup loop (checks shutdown).
        let cleanup_agents = Arc::clone(&self.agents);
        let session_timeout = self.session_timeout;
        let media_dir = self.working_dir.join("media");
        let media_retention = self.media_retention.clone();
        let cleanup_shutdown = shutdown.clone();
        tokio::spawn(async move {
            cleanup_loop(
                cleanup_agents,
                session_timeout,
                media_dir,
                media_retention,
                cleanup_shutdown,
            )
            .await;
        });

        // ── Scheduler wiring (RFC M1) ──
        // Fires route back through THIS loop via mpsc, so injection reuses
        // `inject_message` (dead-handle self-healing, source marking) and
        // serializes with platform messages. The scheduler is stopped before
        // drain_agents on exit (RFC §5.3 ordering).
        let (inj_tx, mut inj_rx) = mpsc::channel::<(ScheduledTask, FireInfo)>(16);
        let mut inj_closed = false;
        let sched_shutdown = CancellationToken::new();
        let sched_handle = if let Some(shared) = &self.schedule {
            let delivery: Arc<dyn ScheduleDelivery> =
                Arc::new(BotInjectionDelivery { tx: inj_tx.clone() });
            let handle = Scheduler::spawn(
                shared.store.clone(),
                Owner {
                    source: self.source.to_string(),
                    namespace: self.namespace.clone(),
                },
                shared.settings.clone(),
                Arc::clone(&shared.wake),
                delivery,
                sched_shutdown.clone(),
            );
            // Propagate process shutdown into the scheduler's own token
            // (platform disconnect cancels it explicitly below).
            let outer = shutdown.clone();
            let inner = sched_shutdown.clone();
            Some((
                handle,
                tokio::spawn(async move {
                    outer.cancelled().await;
                    inner.cancel();
                }),
            ))
        } else {
            drop(inj_tx);
            None
        };

        let result = loop {
            tokio::select! {
                event = self.platform.recv_event() => {
                    match event {
                        Ok(PlatformEvent::Message(msg)) => {
                            self.handle_message(msg).await;
                        }
                        Ok(PlatformEvent::Disconnected) => {
                            tracing::warn!("Platform disconnected");
                            break Ok(());
                        }
                        Ok(PlatformEvent::Other(v)) => {
                            tracing::debug!("Ignoring platform event: {}", v);
                        }
                        Err(e) => {
                            tracing::error!("Platform recv error: {}", e);
                            break Err(e);
                        }
                    }
                }
                fire = inj_rx.recv(), if !inj_closed => {
                    match fire {
                        Some((task, info)) => {
                            if let Some(chat_id) = task.target_chat_id() {
                                let text = schedule::wrap_prompt(&task, &info);
                                if let Err(e) =
                                    self.inject_message(chat_id, &text, "scheduler").await
                                {
                                    tracing::error!(
                                        "schedule injection failed for chat {}: {}",
                                        chat_id, e
                                    );
                                }
                            } else {
                                tracing::error!(
                                    "schedule task {} has no chat target; cannot deliver",
                                    task.id
                                );
                            }
                        }
                        None => inj_closed = true,
                    }
                }
                // Level-triggered: the cancellation is remembered even when it
                // arrives while `handle_message` is running, unlike
                // `Notify::notify_waiters`, which is edge-triggered and would
                // drop the signal if nothing is parked on it at that instant.
                _ = shutdown.cancelled() => {
                    tracing::info!("Shutdown signal received, stopping event loop...");
                    break Ok(());
                }
            }
        };

        // Stop the scheduler BEFORE draining agents: no new turns may be
        // injected while sessions are closing. In-flight fires left 'claimed'
        // are reconciled at the next startup (RFC §5.3).
        sched_shutdown.cancel();
        if let Some((handle, linker)) = sched_handle {
            linker.abort();
            if tokio::time::timeout(Duration::from_secs(2), handle)
                .await
                .is_err()
            {
                tracing::warn!("Scheduler did not stop within 2s; abandoning");
            }
        }

        // Close every session's input channel and give the Agent tasks a
        // bounded window to finish the turn they are already running, so a
        // Ctrl+C does not cut a reply off mid-stream.
        self.drain_agents(SHUTDOWN_GRACE, CANCEL_GRACE).await;

        result
    }

    /// Process a single incoming chat message.
    async fn handle_message(&self, msg: ChatMessage) {
        let chat_id = msg.sender.chat_id.clone();
        let text = msg.text.trim().to_lowercase();

        // If this is a confirmation reply, route it to the Confirmer (not the Agent).
        // Awaited entry point: when the reply carries an address that cannot be
        // resolved (`确认 9` out of range, or an id prefix matching several
        // entries) the Confirmer sends a hint first and approves nothing — awaiting
        // it keeps that hint ordered *before* the message falls through to the
        // Agent, so the user does not watch the Agent answer while the "未批准任何
        // 调用" notice is still in flight (subagent RFC §7.1 / §9 M0-C7-Bot).
        if self
            .confirmer
            .handle_confirmation_reply(&chat_id, &text)
            .await
            .is_some()
        {
            return;
        }

        // Check for command messages
        let trimmed_text = msg.text.trim();
        if trimmed_text.eq_ignore_ascii_case("/clear") {
            self.handle_clear_command(&chat_id).await;
            return;
        }
        if trimmed_text.eq_ignore_ascii_case("/stop") {
            self.handle_stop_command(&chat_id).await;
            return;
        }
        // /context 必须拦在这里：落到下面就会写进对话档案（Q5 已定不落库）
        // 并且要等当前回合跑完才被处理。
        if trimmed_text.eq_ignore_ascii_case("/context")
            || trimmed_text.to_lowercase().starts_with("/context ")
        {
            self.handle_context_command(&chat_id, trimmed_text).await;
            return;
        }
        if trimmed_text.eq_ignore_ascii_case("/cancel")
            || trimmed_text.to_lowercase().starts_with("/cancel ")
        {
            let arg = trimmed_text.strip_prefix("/cancel").unwrap_or("").trim();
            self.handle_cancel_command(&chat_id, arg).await;
            return;
        }
        if trimmed_text.eq_ignore_ascii_case("/new") {
            self.handle_new_command(&chat_id).await;
            return;
        }
        if trimmed_text.eq_ignore_ascii_case("/list") {
            self.handle_list_command(&chat_id).await;
            return;
        }
        if trimmed_text.to_lowercase().starts_with("/switch ") {
            self.handle_switch_command(&chat_id, &trimmed_text["/switch ".len()..])
                .await;
            return;
        }
        if trimmed_text.eq_ignore_ascii_case("/schedule")
            || trimmed_text.to_lowercase().starts_with("/schedule ")
        {
            self.handle_schedule_command(&chat_id, trimmed_text).await;
            return;
        }
        if trimmed_text.eq_ignore_ascii_case("/help") {
            self.handle_help_command(&chat_id).await;
            return;
        }

        // Download and save media files locally, backfilling the saved path
        // into each attachment: the agent encodes images from the local copy
        // (CDN URLs expire), and host-side tools can consume the file.
        let media_dir = self.working_dir.join("media");
        let max_media_bytes = self
            .config
            .app
            .as_ref()
            .and_then(|a| a.context.as_ref())
            .and_then(|c| c.max_media_bytes)
            .unwrap_or(robit_agent::context::DEFAULT_MAX_MEDIA_BYTES);
        let mut attachments: Vec<robit_agent::event::MediaAttachment> =
            Vec::with_capacity(msg.attachments.len());
        for att in msg.attachments {
            // Adapters that must download media themselves (e.g. WeChat's
            // AES-encrypted CDN) fill `local_path` directly; keep that copy and
            // skip the generic URL download, which would fetch ciphertext.
            let local_path = if att.local_path.is_some() {
                att.local_path.clone()
            } else {
                let opts = robit_agent::media::MediaDownloadOptions {
                    max_bytes: max_media_bytes,
                    content_type: Some(att.content_type.clone()),
                };
                match robit_agent::media::download_media_with_opts(
                    &att.url,
                    att.filename.as_deref(),
                    &media_dir,
                    &opts,
                )
                .await
                {
                    Ok(path) => Some(path),
                    Err(e) => {
                        tracing::warn!("Failed to download media {}: {}", att.url, e);
                        None
                    }
                }
            };
            let mut converted: robit_agent::event::MediaAttachment = att.into();
            converted.local_path = local_path;
            attachments.push(converted);
        }

        // Archive/title text carries one annotation line per attachment
        // (including the local saved path when present); model-bound text
        // stays raw — the agent annotates it exactly once.
        let archive_text = annotated_text(&msg.text, &attachments, &self.working_dir);

        // Normal message → route to (or create) the chat's Agent session.
        // The archive row is written only AFTER the agent accepted the input,
        // so a dead handle can never leave "archived but never seen" messages.
        match self
            .route_user_input(&chat_id, &archive_text, msg.text, attachments)
            .await
        {
            Ok(()) => {}
            Err(e) => {
                tracing::error!("Failed to get/create session for {}: {}", chat_id, e);
                let _ = self
                    .platform_sender
                    .send(&chat_id, &format!("❌ 内部错误，无法处理消息：{}", e))
                    .await;
            }
        }
    }

    /// Deliver a user turn to the chat's Agent, self-healing dead handles.
    ///
    /// On send failure (e.g. the Agent task exited after `/exit` while the
    /// handle lingered in the map) the stale handle is evicted and the session
    /// is recreated from the DB once. The archive row is written only after a
    /// successful send. Returns the last error if the retry also fails.
    async fn route_user_input(
        &self,
        chat_id: &str,
        archive_text: &str,
        text: String,
        attachments: Vec<robit_agent::event::MediaAttachment>,
    ) -> Result<(), AgentError> {
        let (tx, frontend) = self.get_or_create_session(chat_id, archive_text).await?;
        let input = FrontendMessage::UserInput {
            text: text.clone(),
            attachments: attachments.clone(),
        };
        if tx.send(input).await.is_ok() {
            frontend.notify_turn_started().await;
            frontend.save_user_message(archive_text).await;
            return Ok(());
        }

        // Dead channel: evict the stale handle and respawn from the DB.
        tracing::warn!(
            "Agent channel dead for {}; evicting handle and recreating session",
            chat_id
        );
        self.agents.lock().await.remove(chat_id);
        let (tx, frontend) = self.get_or_create_session(chat_id, archive_text).await?;
        let input = FrontendMessage::UserInput { text, attachments };
        tx.send(input).await.map_err(|e| {
            AgentError::InternalError(format!("Failed to deliver message after respawn: {}", e))
        })?;
        frontend.notify_turn_started().await;
        frontend.save_user_message(archive_text).await;
        Ok(())
    }

    /// Inject a user turn into a chat's session from the host side
    /// (scheduler, automation, etc.) — the public alternative to synthesizing
    /// fake inbound platform events (H1).
    ///
    /// Unlike real messages this bypasses confirmation-keyword routing and
    /// slash-command parsing: `text` reaches the model verbatim. The archive
    /// row is marked with `source` (e.g. `"scheduler"`) so injected turns are
    /// distinguishable from real user messages; injected content remains part
    /// of the session history the model sees on later turns. Tool execution
    /// still goes through the normal confirmation flow.
    ///
    /// Fails with an error when the session cannot be created or the input
    /// cannot be delivered (after one dead-handle respawn); the caller decides
    /// whether/how to notify anyone.
    pub async fn inject_message(
        &self,
        chat_id: &str,
        text: &str,
        source: &str,
    ) -> Result<(), AgentError> {
        if source.trim().is_empty() {
            return Err(AgentError::InternalError(
                "inject_message: source must be a non-empty label".to_string(),
            ));
        }
        let (tx, frontend) = self.get_or_create_session(chat_id, text).await?;
        let input = FrontendMessage::UserInput {
            text: text.to_string(),
            attachments: vec![],
        };
        let frontend = if tx.send(input).await.is_ok() {
            frontend
        } else {
            tracing::warn!(
                "Agent channel dead for {} during injection; recreating session",
                chat_id
            );
            self.agents.lock().await.remove(chat_id);
            let (tx, frontend) = self.get_or_create_session(chat_id, text).await?;
            tx.send(FrontendMessage::UserInput {
                text: text.to_string(),
                attachments: vec![],
            })
            .await
            .map_err(|e| {
                AgentError::InternalError(format!("Failed to inject after respawn: {}", e))
            })?;
            frontend
        };
        frontend.notify_turn_started().await;
        frontend
            .save_user_message_with_source(text, Some(source))
            .await;
        Ok(())
    }

    /// Handle /clear command: clear the current conversation context (in-memory only).
    async fn handle_clear_command(&self, chat_id: &str) {
        // Send "/clear" as a user message to Agent - Agent already has built-in handling for this
        match self.get_or_create_session(chat_id, "clear command").await {
            Ok((tx, _)) => {
                if let Err(e) = tx.send("/clear".into()).await {
                    tracing::warn!("Failed to send /clear to agent: {}", e);
                    let _ = self.platform_sender.send(chat_id, "❌ 清空失败").await;
                }
            }
            Err(e) => {
                tracing::error!("Failed to get session for /clear: {}", e);
                let _ = self
                    .platform_sender
                    .send(chat_id, &format!("❌ 无法执行清空：{}", e))
                    .await;
            }
        }
    }

    /// Handle /stop command: abort the in-flight turn for real.
    ///
    /// 旧实现只发了一条 `FrontendMessage::Cancel` 就回"已发送停止信号"——而
    /// `message_rx` 在 `run_turn().await` 期间根本不读，于是那句回显是假的、
    /// 停止也没发生（`Cancel` 真正管的只有 async 后台任务）。现在改走
    /// `TurnCancel` 共享句柄。
    async fn handle_stop_command(&self, chat_id: &str) {
        let agents = self.agents.lock().await;
        if let Some(handle) = agents.get(chat_id) {
            // ① 中止正在进行的 LLM 回合：停流式、不再进下一步、不再跑下一批工具
            let had_turn = handle.turn_cancel.cancel();
            // ② 顺带取消 async 后台任务（生图那类），保留既有语义
            if let Err(e) = handle
                .message_tx
                .send(robit_agent::event::FrontendMessage::Cancel)
                .await
            {
                tracing::warn!("Failed to send Cancel to agent: {}", e);
                let _ = self.platform_sender.send(chat_id, "❌ 停止失败").await;
                return;
            }
            // 回显必须诚实：没回合可停的时候不能谎称"已停止"
            let msg = if had_turn {
                "⏹️ 已停止当前回合（正在执行的工具会跑完当前一批）"
            } else {
                "ℹ️ 当前没有进行中的回合，已请求取消后台任务"
            };
            let _ = self.platform_sender.send(chat_id, msg).await;
        } else {
            let _ = self
                .platform_sender
                .send(chat_id, "ℹ️ 当前没有活动的会话")
                .await;
        }
    }

    /// Handle /context command: 读 Agent 每步写好的上下文快照，Manager 本地回复。
    ///
    /// 为什么要拦在 Manager 而不是让它落到 Agent：
    /// 1. **不入档案**（RFC 拍板 Q5）：走到 `route_user_input` 会把这行文本写成
    ///    一条 user 消息存进 SQLite，但自省命令不是用户发言；
    /// 2. **即时**：Agent 正跑长回合时那条队列要等整个回合结束才轮到它，
    ///    而用户最想知道用量的时刻恰恰是 Agent 正忙的时候。
    async fn handle_context_command(&self, chat_id: &str, text: &str) {
        let arg = text.trim().strip_prefix("/context").unwrap_or("").trim();
        let mode = match robit_agent::ContextMode::parse(arg) {
            Some(m) => m,
            None => {
                let _ = self
                    .platform_sender
                    .send(
                        chat_id,
                        &format!(
                            "未识别的 /context 子命令：{}\n用法：{}",
                            arg,
                            robit_agent::ContextMode::usage()
                        ),
                    )
                    .await;
                return;
            }
        };
        // 取快照后再发消息：不要跨 `send().await` 持有 agents 锁
        let report = {
            let agents = self.agents.lock().await;
            agents.get(chat_id).and_then(|h| h.context.snapshot())
        };
        let Some(report) = report else {
            let _ = self
                .platform_sender
                .send(chat_id, "ℹ️ 上下文信息尚未就绪（先发一条消息开始对话）")
                .await;
            return;
        };
        // render() 是 IM 安全纯文本（无表格、无 ANSI）；detail 模式偏长，
        // 超出平台限制时由既有出站长度守卫分段处理。
        let rendered = report.render(mode);
        if let Err(e) = self.platform_sender.send(chat_id, &rendered).await {
            tracing::warn!(
                "Failed to send context report: chat_id='{}', error={}",
                chat_id,
                e
            );
        }
    }

    /// Handle /cancel command: cancel async background task(s).
    ///
    /// `/cancel` with no argument cancels all pending tasks; `/cancel <task_id>`
    /// cancels a specific one.
    async fn handle_cancel_command(&self, chat_id: &str, arg: &str) {
        let agents = self.agents.lock().await;
        if let Some(handle) = agents.get(chat_id) {
            let msg = if arg.is_empty() {
                let _ = handle
                    .message_tx
                    .send(robit_agent::event::FrontendMessage::Cancel)
                    .await;
                "⏹️ 已发送取消全部后台任务的信号".to_string()
            } else {
                let _ = handle
                    .message_tx
                    .send(robit_agent::event::FrontendMessage::CancelTask {
                        task_id: arg.to_string(),
                    })
                    .await;
                format!("⏹️ 已发送取消任务 {} 的信号", arg)
            };
            let _ = self.platform_sender.send(chat_id, &msg).await;
        } else {
            let _ = self
                .platform_sender
                .send(chat_id, "ℹ️ 当前没有活动的会话")
                .await;
        }
    }

    /// Handle /new command: create a fresh conversation session.
    async fn handle_new_command(&self, chat_id: &str) {
        let mut agents = self.agents.lock().await;

        // 1. 如果有当前会话，先关闭它
        if let Some(old_handle) = agents.remove(chat_id) {
            // 把旧会话标记为不活跃
            let db = self.db.lock().await;
            if let Err(e) = robit_agent::storage::delete_session(&db, &old_handle.session_id) {
                tracing::warn!("Failed to deactivate old session: {}", e);
            }
            drop(db);

            // 丢弃旧的 Agent 通道，让任务自然结束
            drop(old_handle);
        }
        drop(agents);

        // 2. 创建新会话（会自动触发 get_or_create_session）
        match self.get_or_create_session(chat_id, "新会话").await {
            Ok((_, frontend)) => {
                let msg = format!(
                    "✨ 已创建新会话\n会话ID: {}\n旧会话已归档，使用 /list 查看历史",
                    frontend.session_id
                );
                let _ = self.platform_sender.send(chat_id, &msg).await;
            }
            Err(e) => {
                tracing::error!("Failed to create new session: {}", e);
                let _ = self
                    .platform_sender
                    .send(chat_id, &format!("❌ 创建新会话失败：{}", e))
                    .await;
            }
        }
    }

    /// Handle /list command: list all sessions for this chat.
    async fn handle_list_command(&self, chat_id: &str) {
        let db = self.db.lock().await;
        match robit_agent::storage::list_all_sessions_by_chat_id(
            &db,
            chat_id,
            self.source,
            &self.namespace,
        ) {
            Ok(sessions) if sessions.is_empty() => {
                let _ = self.platform_sender.send(chat_id, "ℹ️ 暂无历史会话").await;
            }
            Ok(sessions) => {
                let mut list_text = String::from("📜 历史会话列表\n\n");
                for (i, session) in sessions.iter().enumerate() {
                    let indicator = if i == 0 { "👉" } else { "  " };
                    let current_mark = if i == 0 { " [当前]" } else { "" };
                    list_text.push_str(&format!(
                        "{} {}. {}{}\n",
                        indicator,
                        i + 1,
                        session.title,
                        current_mark
                    ));
                    list_text.push_str(&format!(
                        "   ID: {} | 创建: {}\n\n",
                        session.id, session.created_at
                    ));
                }
                list_text.push_str("💡 使用 /switch <序号> 切换到对应会话");
                let _ = self.platform_sender.send(chat_id, &list_text).await;
            }
            Err(e) => {
                tracing::error!("Failed to list sessions: {}", e);
                let _ = self
                    .platform_sender
                    .send(chat_id, &format!("❌ 获取会话列表失败：{}", e))
                    .await;
            }
        }
    }

    /// Handle /switch command: switch to a specific session.
    async fn handle_switch_command(&self, chat_id: &str, arg: &str) {
        let trimmed_arg = arg.trim();

        // 解析序号（支持数字）
        let session_index = match trimmed_arg.parse::<usize>() {
            Ok(n) if n > 0 => n - 1, // 转换为0-based索引
            _ => {
                let _ = self
                    .platform_sender
                    .send(chat_id, "❌ 请输入有效的会话序号，如 /switch 1")
                    .await;
                return;
            }
        };

        // 获取会话列表
        let db = self.db.lock().await;
        let sessions = match robit_agent::storage::list_all_sessions_by_chat_id(
            &db,
            chat_id,
            self.source,
            &self.namespace,
        ) {
            Ok(s) => s,
            Err(e) => {
                tracing::error!("Failed to list sessions: {}", e);
                let _ = self
                    .platform_sender
                    .send(chat_id, &format!("❌ 获取会话列表失败：{}", e))
                    .await;
                return;
            }
        };
        drop(db);

        // 检查序号是否有效
        if session_index >= sessions.len() {
            let _ = self
                .platform_sender
                .send(
                    chat_id,
                    &format!("❌ 会话序号无效，共有 {} 个会话", sessions.len()),
                )
                .await;
            return;
        }

        let target_session = &sessions[session_index];
        let target_id = target_session.id.clone();

        // 如果已经是当前会话，不需要切换
        {
            let agents = self.agents.lock().await;
            if let Some(current) = agents.get(chat_id) && current.session_id == target_id {
                let _ = self
                    .platform_sender
                    .send(chat_id, "ℹ️ 已经是当前会话")
                    .await;
                return;
            }
        }

        // 在数据库中激活目标会话，停用其他会话
        let db = self.db.lock().await;
        if let Err(e) = robit_agent::storage::activate_session(
            &db,
            &target_id,
            chat_id,
            self.source,
            &self.namespace,
        ) {
            tracing::error!("Failed to activate session: {}", e);
            let _ = self
                .platform_sender
                .send(chat_id, &format!("❌ 切换失败：{}", e))
                .await;
            return;
        }
        drop(db);

        // 替换内存中的 Agent
        let mut agents = self.agents.lock().await;
        // 先移除旧的
        agents.remove(chat_id);
        drop(agents);

        // 创建新的 Agent
        match self.get_or_create_session(chat_id, "切换会话").await {
            Ok((_, _frontend)) => {
                let _ = self
                    .platform_sender
                    .send(
                        chat_id,
                        &format!("✅ 已切换到会话：{}", target_session.title),
                    )
                    .await;
            }
            Err(e) => {
                tracing::error!("Failed to create agent after switch: {}", e);
                let _ = self
                    .platform_sender
                    .send(chat_id, &format!("❌ 会话加载失败：{}", e))
                    .await;
            }
        }
    }

    /// Handle /help command: show available commands.
    async fn handle_help_command(&self, chat_id: &str) {
        let help_text = r#"🤖 Robit 帮助

可用指令：
- /clear - 清空当前对话上下文（仅内存中）
- /context [summary|detail|json] - 查看上下文用量、窗口占比、结构分解与最大消息归因
- /stop - 中止当前回合（正在执行的那一批工具会跑完）
- /cancel [task_id] - 取消后台任务（无参数取消全部）
- /new - 创建新会话（旧会话归档）
- /list - 列出所有历史会话
- /switch <序号> - 切换到指定会话
- /schedule [list] - 列出本聊天的计划任务
- /schedule pause|resume|delete <id前缀> - 管理计划任务
- /help - 显示此帮助

提示：直接发送消息与机器人对话即可。"#;
        let _ = self.platform_sender.send(chat_id, help_text).await;
    }

    /// Handle `/schedule` — direct user management of this chat's scheduled
    /// tasks (no LLM round-trip). Shares the ScheduleStore with the tools;
    /// scoped to (source, namespace, chat_id) so chats stay isolated.
    async fn handle_schedule_command(&self, chat_id: &str, text: &str) {
        let Some(shared) = &self.schedule else {
            let _ = self
                .platform_sender
                .send(
                    chat_id,
                    "计划任务未启用（需配置 [app.schedule] enabled = true）。",
                )
                .await;
            return;
        };
        let scope = TaskScope {
            source: self.source.to_string(),
            namespace: self.namespace.clone(),
            chat_id: Some(chat_id.to_string()),
        };
        let args = text.trim()["/schedule".len()..].trim();
        let (sub, rest) = match args.split_once(char::is_whitespace) {
            Some((s, r)) => (s, r.trim()),
            None => (args, ""),
        };

        let reply = match sub {
            "" | "list" => match shared.store.list_scoped(&scope, None, 20, 0) {
                Ok(tasks) if tasks.is_empty() => "当前聊天没有计划任务。".to_string(),
                Ok(tasks) => {
                    let mut s = String::from("⏰ 计划任务：\n");
                    for t in tasks {
                        let next = t
                            .next_run_at
                            .map(|dt| {
                                dt.with_timezone(&chrono::Local)
                                    .format("%m-%d %H:%M")
                                    .to_string()
                            })
                            .unwrap_or_else(|| "-".into());
                        s.push_str(&format!(
                            "• {} | {} | {} | 下次: {}\n",
                            &t.id[..8.min(t.id.len())],
                            t.title,
                            t.status.as_str(),
                            next
                        ));
                    }
                    s.push_str("管理：/schedule pause|resume|delete <id前缀>");
                    s
                }
                Err(e) => format!("❌ 查询失败：{}", e),
            },
            "pause" | "resume" | "delete" => {
                if rest.is_empty() {
                    format!("用法：/schedule {} <id前缀>", sub)
                } else {
                    self.apply_schedule_action(shared, &scope, sub, rest).await
                }
            }
            _ => "用法：/schedule [list] | pause <id前缀> | resume <id前缀> | delete <id前缀>"
                .to_string(),
        };
        let _ = self.platform_sender.send(chat_id, &reply).await;
    }

    /// Resolve a task by id prefix within scope and apply pause/resume/delete.
    async fn apply_schedule_action(
        &self,
        shared: &ScheduleShared,
        scope: &TaskScope,
        action: &str,
        id_prefix: &str,
    ) -> String {
        let candidates = match shared.store.list_scoped(scope, None, 100, 0) {
            Ok(tasks) => tasks
                .into_iter()
                .filter(|t| t.id.starts_with(id_prefix))
                .collect::<Vec<_>>(),
            Err(e) => return format!("❌ 查询失败：{}", e),
        };
        let mut task = match candidates.len() {
            0 => return format!("未找到 id 以 '{}' 开头的任务。", id_prefix),
            1 => candidates.into_iter().next().unwrap(),
            _ => return format!("id 前缀 '{}' 匹配到多个任务，请加长前缀。", id_prefix),
        };
        let expected = schedule::fmt_ts(task.updated_at);
        let now = chrono::Utc::now();
        match action {
            "pause" => {
                task.status = TaskStatus::Paused;
                task.next_run_at = None;
            }
            "resume" => {
                let tz = match task.tz() {
                    Ok(tz) => tz,
                    Err(e) => return format!("❌ 时区错误：{}", e),
                };
                task.next_run_at = task.schedule.next_after(now, &tz, task.created_at);
                task.status = if task.next_run_at.is_none() {
                    TaskStatus::Completed
                } else {
                    TaskStatus::Active
                };
            }
            "delete" => {
                task.status = TaskStatus::Deleted;
                task.next_run_at = None;
            }
            _ => return format!("未知操作：{}", action),
        }
        task.updated_at = now;
        match shared.store.save_expected(&task, &expected) {
            Ok(true) => {
                shared.wake.notify_one();
                let next = task
                    .next_run_at
                    .map(schedule::local_display)
                    .unwrap_or_else(|| "-".into());
                format!(
                    "✅ 任务「{}」已{}。状态：{}，下次触发：{}",
                    task.title,
                    match action {
                        "pause" => "暂停",
                        "resume" => "恢复",
                        _ => "删除",
                    },
                    task.status.as_str(),
                    next
                )
            }
            Ok(false) => "❌ 任务刚被并发修改，请重试。".to_string(),
            Err(e) => format!("❌ 保存失败：{}", e),
        }
    }

    /// Get an existing Agent session for `chat_id`, or create a new one.
    async fn get_or_create_session(
        &self,
        chat_id: &str,
        first_message: &str,
    ) -> Result<(mpsc::Sender<FrontendMessage>, Arc<ChatbotFrontend>), AgentError> {
        let mut agents = self.agents.lock().await;
        if let Some(handle) = agents.get_mut(chat_id) {
            handle.last_active_at = Instant::now();
            tracing::debug!(
                "get_or_create_session: found active agent in memory for chat_id={}, session_id={}",
                chat_id,
                handle.session_id
            );
            return Ok((handle.message_tx.clone(), handle.frontend.clone()));
        }
        drop(agents);

        // No active Agent. Check the DB for a persisted session.
        let session_id = {
            let db = self.db.lock().await;
            match storage::find_session_by_chat_id(&db, chat_id, self.source, &self.namespace)
                .map_err(|e| AgentError::InternalError(format!("DB lookup failed: {}", e)))?
            {
                Some(info) => {
                    tracing::info!("get_or_create_session: found existing session in DB for chat_id={}, session_id={}, title={}", chat_id, info.id, info.title);
                    info.id
                }
                None => {
                    // Create a new DB session record.
                    let id = Uuid::new_v4().to_string();
                    let title = generate_title(first_message, self.source);
                    let model = self
                        .config
                        .default_model
                        .clone()
                        .unwrap_or_else(|| self.llm_client.model().to_string());
                    tracing::info!("get_or_create_session: creating new session in DB for chat_id={}, session_id={}, title={}", chat_id, id, title);
                    storage::insert_session(
                        &db,
                        &id,
                        Some(chat_id),
                        &title,
                        &model,
                        self.source,
                        &self.namespace,
                    )
                    .map_err(|e| AgentError::InternalError(format!("DB insert failed: {}", e)))?;
                    id
                }
            }
        };

        let (tx, frontend, task, turn_cancel, context) =
            self.spawn_session_agent(chat_id, &session_id).await?;

        let mut agents = self.agents.lock().await;
        agents.insert(
            chat_id.to_string(),
            AgentHandle {
                message_tx: tx.clone(),
                session_id,
                last_active_at: Instant::now(),
                busy: frontend.busy.clone(),
                frontend: frontend.clone(),
                task,
                turn_cancel,
                context,
            },
        );
        Ok((tx, frontend))
    }

    /// Create a `ChatbotFrontend` + `Agent` for a chat and spawn its loop.
    ///
    /// Returns the input sender, the frontend, and the Agent task's join
    /// handle (retained by [`AgentHandle`] for shutdown draining).
    async fn spawn_session_agent(
        &self,
        chat_id: &str,
        session_id: &str,
    ) -> Result<
        (
            mpsc::Sender<FrontendMessage>,
            Arc<ChatbotFrontend>,
            tokio::task::JoinHandle<()>,
            robit_agent::TurnCancel,
            robit_agent::ContextWatcher,
        ),
        AgentError,
    > {
        tracing::info!(
            "spawn_session_agent: chat_id={}, session_id={}",
            chat_id,
            session_id
        );

        let frontend = Arc::new(
            ChatbotFrontend::new(
                chat_id.to_string(),
                session_id.to_string(),
                Arc::clone(&self.platform_sender),
                Arc::clone(&self.confirmer),
                Arc::clone(&self.db),
                self.auto_approve,
            )
            .with_hint_policy(self.platform.hint_policy())
            .with_typing_enabled(self.platform.typing_enabled()),
        );

        let (message_tx, message_rx) = mpsc::channel::<FrontendMessage>(16);

        // Load historical messages from database
        tracing::debug!("spawn_session_agent: loading history messages from DB...");
        let db = self.db.lock().await;
        let history_messages =
            robit_agent::storage::load_chat_messages(&db, session_id).unwrap_or_default();
        drop(db);

        tracing::info!(
            "spawn_session_agent: loaded {} history messages",
            history_messages.len()
        );

        // Parse session_id string to SessionId
        let session_id_obj = SessionId::from(session_id.to_string());

        tracing::debug!("spawn_session_agent: creating Agent with history...");
        let memory = robit_agent::memory::resolve_memory_settings(&self.config, &self.working_dir)?;
        // `MemorySettings` is moved into `Agent::with_history` below, so the
        // subagent handle's memory dir (which must be the same one the parent's
        // `ToolContext.memory_dir` gets — agent.rs:291) is cloned here.
        let sub_memory_dir = memory.dir.clone();
        let agent = Agent::with_history(
            Arc::clone(&self.llm_client),
            Arc::clone(&self.tool_registry),
            Arc::clone(&self.skill_registry),
            Arc::clone(&frontend) as Arc<dyn Frontend>,
            self.config.app.as_ref().and_then(|a| a.context.as_ref()),
            self.context_window,
            self.working_dir.clone(),
            self.auto_approve,
            {
                let mut exts = HashMap::new();
                let platform_ext: Arc<dyn PlatformExt> = frontend.clone();
                exts.insert(
                    crate::extensions::keys::PLATFORM_EXT.to_string(),
                    PlatformExtWrapper::new(platform_ext),
                );
                exts
            },
            session_id_obj,
            history_messages,
            memory,
            self.custom_prompt.clone(),
        );
        // LLM-call retry + timeout policy from [app.retry] (defaults apply
        // when the section is absent). Guards against hung requests freezing
        // this chat's loop — see robit_agent::retry.
        let agent = agent.with_retry_settings(robit_agent::RetrySettings::from_config(
            self.config.app.as_ref().and_then(|a| a.retry.as_ref()),
        ));
        // Per-turn LLM step cap from [app] max_steps (default 20 when absent).
        // 触顶时回合以提示收尾而非报内部错误；上限同时打进 "Agent started" 日志，
        // 远端（NAS/服务器）排查「Max iterations」类问题时能直接看到生效值。
        let agent = agent.with_max_steps(self.config.app.as_ref().and_then(|a| a.max_steps));
        // Attach the scheduled-task handle bound to this chat/session so the
        // schedule_* tools create tasks owned by (source, namespace, chat_id).
        let agent = match &self.schedule {
            Some(shared) => agent.with_schedule(ScheduleContext {
                store: shared.store.clone(),
                wake: Arc::clone(&shared.wake),
                settings: shared.settings.clone(),
                binding: ScheduleBinding {
                    source: self.source.to_string(),
                    namespace: self.namespace.clone(),
                    session_id: session_id.to_string(),
                    chat_id: Some(chat_id.to_string()),
                },
            }),
            None => agent,
        };

        // 子智能体接线（子智能体 RFC §7 / §9 M0–M1；TUI 先接，这里是 Bot 侧）。
        //
        // 与 `with_max_steps` 的先后**无关**：子的回合步数在每次把句柄交给工具时现取父
        // 当前的 `max_loop_iterations`（`Agent::subagent_context_for_call`）。早先那条
        // "必须晚于 with_max_steps"是硬要求，但它是一条静默不变式——写反了不报错、不
        // 警告，子的步数悄悄退回构造期默认 20，而 `subagent` 字段私有、外部无从断言。
        // 现在改成使用点继承，不变式被消灭而不是被注释守住。
        //
        // 判定只走 `resolve_subagent_enabled`：它的缺省方向是**真**（D4），与
        // `[app.schedule]` 的缺省假相反，手抄 `unwrap_or(..)` 迟早和 robit-ai 漂移。
        // 漏接这个句柄的形态更糟：四个 `subagent*` 工具由 bootstrap 无条件注册进共享
        // registry（robit-ai 里那份），模型看得见、每次调用却回 "not enabled in this
        // session"——"工具可见但必失败"。
        //
        // **每 chat 一份 `SubAgentContext`（因而一份 `SubAgentGroup`）是有意语义**：
        // 在途子并发上限 4 计的是「这个会话有几个子」，不是全局（RFC §5.6）。把它提到
        // `ChatbotManager` 上跨会话共享看着更省，实际是一个群跑满就饿死另一个群。
        let agent = if robit_ai::config::resolve_subagent_enabled(&self.config) {
            let sub_ctx = robit_agent::SubAgentContext::new(
                Arc::clone(&self.llm_client),
                Arc::clone(&self.tool_registry),
                Arc::clone(&self.skill_registry),
                // 父前端 = 本 chat 的 `ChatbotFrontend`：子的确认冒泡（走同一个
                // `Confirmer`，于是落进刚做的 FIFO 寻址）与 `SubagentUpdate` 里程碑
                // 都回到这个 chat（RFC §7）。
                Arc::clone(&frontend) as Arc<dyn Frontend>,
                self.working_dir.clone(),
                sub_memory_dir,
                self.config
                    .app
                    .as_ref()
                    .and_then(|a| a.context.as_ref())
                    .cloned(),
                self.context_window,
                // 与上面传给 `Agent::with_history` 的 `auto_approve` 同源：子的确认
                // 姿态继承父（RFC §7），两个值不一致等于给子开了另一档权限。
                self.auto_approve,
                // `[app.subagent] max_parallel` 原值；缺省/钳位在 SubAgentGroup 里收口。
                // 注意语义是**每 chat** 一份配额（下面注释解释过为何不跨会话共享）。
                robit_ai::config::resolve_subagent_max_parallel(&self.config),
                // `[app.subagent] timeout_secs` 原值；缺省 900s 与 `0 = 不限` 在实现侧解释。
                robit_ai::config::resolve_subagent_timeout_secs(&self.config),
            );
            agent.with_subagent(
                sub_ctx
                    .with_dump_transcripts(robit_ai::config::resolve_subagent_dump(&self.config)),
            )
        } else {
            agent
        };

        // 宿主侧句柄必须在 agent 被 move 进后台任务之前取走。
        let turn_cancel = agent.turn_cancel();
        let context = agent.context_watcher();

        let sid = session_id.to_string();
        let cid = chat_id.to_string();
        let task = tokio::spawn(async move {
            agent.run(message_rx).await;
            tracing::info!("Agent task ended for chat {} (session {})", cid, sid);
        });

        Ok((message_tx, frontend, task, turn_cancel, context))
    }

    /// 关闭所有会话的输入通道，并**保证**在有限时间内让 Agent 任务真正停止。
    ///
    /// 三级升级，既保留「不砍断正在回复的用户」的善意，又保证进程一定能退出：
    ///
    /// 1. 关输入 + 等 `grace`：让在途回合自然跑完（原设计意图）。
    /// 2. 超时 → 对每个会话 `turn_cancel.cancel()`：中止 LLM 流与后续步骤。
    /// 3. 再等 `cancel_grace` 仍未完 → `JoinHandle::abort()` 硬停。
    ///
    /// `grace` / `cancel_grace` 作参数而非常量，是为了让升级链路能在测试里被
    /// 真实走一遍——否则测一次「卡死任务是否真被停掉」要睡满 20 秒。
    ///
    /// 两个必须绕开的陷阱：
    ///
    /// - **drop JoinHandle ≠ 停止任务**，那只是脱钩，任务会继续跑。原实现是
    ///   `timeout(grace, async { for t in tasks { t.await } })`——超时一来整个
    ///   async block 被 drop，里面的 JoinHandle 跟着被 drop，日志写着 "abandoning
    ///   in-flight turns" 却什么都没停。之后 `#[tokio::main]` 丢 Runtime 时按
    ///   tokio 文档「blocks until all spawned work has been stopped … waits
    ///   forever」，进程就此退不掉。
    ///   → 所以这里**不在可被丢弃的 future 里 await**：改用 `is_finished()` 轮询，
    ///   JoinHandle 始终归 `Vec` 所有，随时可以 abort。
    /// - 之前 `AgentHandle { message_tx, task, session_id, .. }` 里那个 `..`
    ///   字面上把 `turn_cancel` 丢掉了，导致第 2 级根本无从下手。
    async fn drain_agents(&self, grace: Duration, cancel_grace: Duration) {
        const POLL: Duration = Duration::from_millis(50);

        let handles: Vec<(String, AgentHandle)> = {
            let mut agents = self.agents.lock().await;
            std::mem::take(&mut *agents).into_iter().collect()
        };
        if handles.is_empty() {
            return;
        }

        // (chat_id, turn_cancel, frontend, task)：四个都得留着，否则无法升级
        // ——frontend 是第 3 级 abort 前灭 typing 灯的唯一途径（任务被硬停后
        // 不会发 TurnComplete，F2 挂点永远不会执行）。
        let mut pending: Vec<(
            String,
            robit_agent::TurnCancel,
            Arc<ChatbotFrontend>,
            tokio::task::JoinHandle<()>,
        )> = Vec::with_capacity(handles.len());
        for (chat_id, handle) in handles {
            let AgentHandle {
                message_tx,
                task,
                session_id,
                turn_cancel,
                frontend,
                ..
            } = handle;
            // 关掉输入通道：Agent 处理完当前回合后会在 `recv()` 上拿到 None 并退出。
            drop(message_tx);
            tracing::info!(
                "Shutdown: waiting for in-flight turn of chat {} (session {})",
                chat_id,
                session_id
            );
            pending.push((chat_id, turn_cancel, frontend, task));
        }

        let alive = |pending: &[(
            String,
            robit_agent::TurnCancel,
            Arc<ChatbotFrontend>,
            tokio::task::JoinHandle<()>,
        )]| {
            pending
                .iter()
                .filter(|(_, _, _, t)| !t.is_finished())
                .count()
        };

        // 第 1 级：给在途回合自然跑完的窗口。
        tracing::info!(
            "Waiting up to {:?} for {} agent turn(s) to finish",
            grace,
            pending.len()
        );
        let deadline = tokio::time::Instant::now() + grace;
        while tokio::time::Instant::now() < deadline && alive(&pending) > 0 {
            tokio::time::sleep(POLL).await;
        }

        // 第 2 级：宽限到期仍未结束的，中止其回合（停流式 + 不再进步骤）。
        if alive(&pending) > 0 {
            tracing::warn!(
                "Grace period ({:?}) expired with {} turn(s) still running; cancelling them",
                grace,
                alive(&pending)
            );
            for (chat_id, tc, _frontend, task) in pending.iter_mut() {
                if !task.is_finished() && tc.cancel() {
                    tracing::debug!("Cancelled in-flight turn of chat {}", chat_id);
                }
            }
            let deadline = tokio::time::Instant::now() + cancel_grace;
            while tokio::time::Instant::now() < deadline && alive(&pending) > 0 {
                tokio::time::sleep(POLL).await;
            }
        }

        // 第 3 级：取消点也救不了的（卡在无超时的外部 I/O 里），硬停。
        // 走到这里说明任务持有者不可控；留着它们只会让整个进程退不出去。
        for (chat_id, _, frontend, task) in pending.iter_mut() {
            if !task.is_finished() {
                tracing::warn!(
                    "Chat {} agent task survived cancel; aborting it to let the process exit",
                    chat_id
                );
                // abort 不给任务任何执行机会——TurnComplete 永远不会发，
                // typing 灯只能由我们隔着 Arc 替它灭掉（幂等）。
                frontend.notify_turn_aborted().await;
                task.abort();
            }
        }
    }

    /// Number of currently active Agent sessions (for diagnostics / tests).
    pub async fn active_session_count(&self) -> usize {
        self.agents.lock().await.len()
    }
}

/// Scheduler delivery terminal: hands fires back to the manager run loop via
/// mpsc. Success = queued for injection (the loop calls `inject_message`);
/// a closed channel means the host is shutting down.
struct BotInjectionDelivery {
    tx: mpsc::Sender<(ScheduledTask, FireInfo)>,
}

#[async_trait]
impl ScheduleDelivery for BotInjectionDelivery {
    async fn deliver(&self, task: &ScheduledTask, fire: &FireInfo) -> Result<(), AgentError> {
        self.tx
            .send((task.clone(), fire.clone()))
            .await
            .map_err(|e| AgentError::InternalError(format!("injection channel closed: {}", e)))
    }
}

/// Errors that can occur while constructing a [`ChatbotManager`].
#[derive(Debug, thiserror::Error)]
pub enum ManagerError {
    #[error("Failed to resolve DB path: {0}")]
    DbPath(#[from] robit_agent::AgentError),
    #[error("Failed to open database: {0}")]
    DbOpen(#[from] rusqlite::Error),
    #[error("Failed to initialize database: {0}")]
    DbInit(rusqlite::Error),
    #[error("Failed to open schedule store: {0}")]
    ScheduleOpen(String),
}

/// Build archive/title text: raw message text plus one annotation line per
/// attachment, using the same `describe` implementation the agent applies to
/// model-bound text (including the `本地路径` segment when a local copy was
/// saved — M1). Keeps attachment-only messages from archiving as empty.
fn annotated_text(
    text: &str,
    attachments: &[robit_agent::event::MediaAttachment],
    working_dir: &std::path::Path,
) -> String {
    if attachments.is_empty() {
        return text.to_string();
    }
    let descs: Vec<String> = attachments
        .iter()
        .map(|a| a.describe_with_local(Some(working_dir)))
        .collect();
    if text.is_empty() {
        descs.join("\n")
    } else {
        format!("{}\n{}", text, descs.join("\n"))
    }
}

/// Generate a short session title from the first user message.
/// `platform` names the fallback title when the message is empty.
fn generate_title(message: &str, platform: &str) -> String {
    let trimmed = message.trim();
    const MAX: usize = 30;
    let chars: Vec<char> = trimmed.chars().take(MAX).collect();
    let mut title: String = chars.into_iter().collect();
    if trimmed.chars().count() > MAX {
        title.push('…');
    }
    if title.is_empty() {
        format!("{} 会话", platform)
    } else {
        title
    }
}

/// Periodically remove idle/dead in-memory Agent sessions and rotate the
/// inbound media directory (H3 + M7).
///
/// The DB session record is preserved (persistence); only the live Agent task
/// is dropped. Dropping the `AgentHandle` drops its `message_tx`, causing the
/// Agent's `run()` loop to exit when it next awaits on the closed channel.
/// A chat that messages again afterwards gets a fresh Agent backed by the
/// same DB record (`get_or_create_session`).
///
/// Busy sessions (turn in flight, including tool-confirmation waits) are never
/// evicted. Dead handles (Agent task exited, e.g. after `/exit`) are removed
/// regardless of age so the next message respawns instead of hitting a closed
/// channel.
async fn cleanup_loop(
    agents: Arc<Mutex<HashMap<String, AgentHandle>>>,
    timeout: Duration,
    media_dir: PathBuf,
    media_retention: MediaRetentionConfig,
    shutdown: CancellationToken,
) {
    loop {
        tokio::select! {
            _ = tokio::time::sleep(CLEANUP_INTERVAL) => {
                cleanup_tick(&agents, timeout, &media_dir, &media_retention).await;
            }
            _ = shutdown.cancelled() => {
                tracing::debug!("cleanup loop received shutdown signal");
                return;
            }
        }
    }
}

/// One cleanup pass: evict idle sessions, remove dead handles, rotate media.
async fn cleanup_tick(
    agents: &Arc<Mutex<HashMap<String, AgentHandle>>>,
    timeout: Duration,
    media_dir: &std::path::Path,
    media_retention: &MediaRetentionConfig,
) {
    let mut idle_evicted = 0usize;
    let mut dead_removed = 0usize;
    {
        let mut map = agents.lock().await;
        map.retain(|chat_id, handle| {
            if handle.message_tx.is_closed() {
                tracing::info!(
                    "cleanup: removing dead agent handle for chat {} (session {})",
                    chat_id,
                    handle.session_id
                );
                dead_removed += 1;
                return false;
            }
            if !handle.busy.load(Ordering::Relaxed) && handle.last_active_at.elapsed() > timeout {
                tracing::info!(
                    "cleanup: evicting idle session for chat {} (session {}, idle {:?})",
                    chat_id,
                    handle.session_id,
                    handle.last_active_at.elapsed()
                );
                idle_evicted += 1;
                return false;
            }
            true
        });
    }
    if idle_evicted > 0 || dead_removed > 0 {
        tracing::debug!(
            "cleanup tick: {} idle evicted, {} dead removed",
            idle_evicted,
            dead_removed
        );
    }
    rotate_media(media_dir, media_retention).await;
}

/// Apply the media retention policy (M7). Both knobs default to 0 = off.
/// Only top-level files in `media_dir` are considered (no recursion).
async fn rotate_media(media_dir: &std::path::Path, retention: &MediaRetentionConfig) {
    let retention_days = retention.retention_days.unwrap_or(0);
    let max_files = retention.max_files.unwrap_or(0);
    if retention_days == 0 && max_files == 0 {
        return;
    }

    let mut entries: Vec<(PathBuf, std::time::SystemTime)> = Vec::new();
    let mut read_dir = match tokio::fs::read_dir(media_dir).await {
        Ok(rd) => rd,
        Err(_) => return, // directory not created yet — nothing to rotate
    };
    while let Ok(Some(entry)) = read_dir.next_entry().await {
        let path = entry.path();
        let meta = match entry.metadata().await {
            Ok(m) if m.is_file() => m,
            _ => continue,
        };
        if let Ok(mtime) = meta.modified() {
            entries.push((path, mtime));
        }
    }

    let mut removed = 0usize;
    if retention_days > 0 {
        let cutoff = std::time::SystemTime::now() - Duration::from_secs(retention_days * 24 * 3600);
        let (old, fresh): (Vec<_>, Vec<_>) =
            entries.into_iter().partition(|(_, mtime)| *mtime < cutoff);
        for (path, _) in old {
            if tokio::fs::remove_file(&path).await.is_ok() {
                removed += 1;
            }
        }
        entries = fresh;
    }
    if max_files > 0 && entries.len() > max_files {
        // Newest first; drop the tail beyond the count cap.
        entries.sort_by_key(|(_, mtime)| std::cmp::Reverse(*mtime));
        for (path, _) in entries.iter().skip(max_files) {
            if tokio::fs::remove_file(path).await.is_ok() {
                removed += 1;
            }
        }
    }
    if removed > 0 {
        tracing::info!(
            "media rotation: removed {} file(s) from {}",
            removed,
            media_dir.display()
        );
    }
}

/// Resolve the host-provided persona prompt (H6):
/// `system_prompt` string > `system_prompt_file` contents > `None`
/// (the Agent then falls back to the `AGENTS.md` file lookup, unchanged;
/// the legacy `agent.md` name is still read by that lookup).
fn resolve_custom_prompt(bot: Option<&BotConfig>, working_dir: &std::path::Path) -> Option<String> {
    let bot = bot?;
    if let Some(prompt) = &bot.system_prompt {
        return Some(prompt.clone());
    }
    if let Some(file) = &bot.system_prompt_file {
        // `join` keeps absolute paths as-is and resolves relative ones
        // against the working directory.
        let path = working_dir.join(file);
        match std::fs::read_to_string(&path) {
            Ok(content) => return Some(content),
            Err(e) => tracing::warn!(
                "Failed to read system_prompt_file {}: {}; falling back to AGENTS.md lookup",
                path.display(),
                e
            ),
        }
    }
    None
}

// Keeps ToolCallInfo import referenced for the public surface documentation.
#[allow(dead_code)]
fn _tool_call_info_used(_i: &ToolCallInfo) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::{ChatType, SenderInfo};
    use std::collections::VecDeque;

    /// A mock platform that queues events and records sent messages.
    #[allow(dead_code)]
    struct MockPlatform {
        events: Mutex<VecDeque<PlatformEvent>>,
        sent: std::sync::Mutex<Vec<(String, String)>>,
        /// When true, `send_message_best_effort` reports "skipped", which lets
        /// tests prove the bridge routes hints through the adapter's
        /// best-effort path instead of the plain `send` default.
        skip_best_effort: AtomicBool,
        /// Recorded `set_typing` transitions, in call order.
        typing: std::sync::Mutex<Vec<(String, bool)>>,
    }

    #[allow(dead_code)]
    impl MockPlatform {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                events: Mutex::new(VecDeque::new()),
                sent: std::sync::Mutex::new(Vec::new()),
                skip_best_effort: AtomicBool::new(false),
                typing: std::sync::Mutex::new(Vec::new()),
            })
        }

        async fn push_message(&self, chat_id: &str, text: &str) {
            self.events
                .lock()
                .await
                .push_back(PlatformEvent::Message(ChatMessage {
                    text: text.to_string(),
                    sender: SenderInfo {
                        user_id: "u1".into(),
                        chat_id: chat_id.to_string(),
                        chat_type: ChatType::Group,
                    },
                    attachments: vec![],
                }));
        }

        fn sent(&self) -> Vec<(String, String)> {
            self.sent.lock().unwrap().clone()
        }

        fn typing_calls(&self) -> Vec<(String, bool)> {
            self.typing.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl PlatformAdapter for MockPlatform {
        fn capabilities() -> PlatformCaps {
            PlatformCaps::qq()
        }
        fn platform_name() -> &'static str {
            "mock"
        }
        async fn send_message(
            &self,
            chat_id: &str,
            text: &str,
        ) -> robit_agent::error::Result<SendResult> {
            self.sent
                .lock()
                .unwrap()
                .push((chat_id.to_string(), text.to_string()));
            Ok(SendResult {
                msg_id: "m1".into(),
            })
        }
        async fn send_message_best_effort(
            &self,
            chat_id: &str,
            text: &str,
        ) -> robit_agent::error::Result<Option<SendResult>> {
            if self.skip_best_effort.load(Ordering::Relaxed) {
                return Ok(None);
            }
            self.send_message(chat_id, text).await.map(Some)
        }
        async fn recv_event(&self) -> robit_agent::error::Result<PlatformEvent> {
            // Block-ish: spin until an event is available (test injects events).
            loop {
                if let Some(ev) = self.events.lock().await.pop_front() {
                    return Ok(ev);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        async fn set_typing(&self, chat_id: &str, active: bool) -> robit_agent::error::Result<()> {
            self.typing
                .lock()
                .unwrap()
                .push((chat_id.to_string(), active));
            Ok(())
        }
    }

    fn att(content_type: &str, filename: Option<&str>) -> robit_agent::event::MediaAttachment {
        robit_agent::event::MediaAttachment {
            content_type: content_type.to_string(),
            url: "http://example.invalid/f".to_string(),
            filename: filename.map(|s| s.to_string()),
            size: Some(1024),
            width: None,
            height: None,
            local_path: None,
        }
    }

    #[test]
    fn annotated_text_appends_one_line_per_attachment() {
        let atts = vec![
            att("text/csv", Some("a.csv")),
            att("image/png", Some("b.png")),
        ];
        let out = annotated_text("看看", &atts, std::path::Path::new("."));
        assert!(out.starts_with("看看\n"));
        assert_eq!(out.matches("[用户发送了").count(), 2);
        assert!(!out.contains("本地路径"), "no local copy → no path segment");
    }

    #[test]
    fn annotated_text_includes_relative_local_path() {
        let base = std::path::Path::new("/srv/bot");
        let mut a = att("text/csv", Some("对账单.csv"));
        a.local_path = Some(base.join("media/对账单.csv"));
        let out = annotated_text("", &[a], base);
        assert_eq!(
            out,
            "[用户发送了文件: 对账单.csv (1.0KB), 本地路径: media/对账单.csv]"
        );
    }

    #[test]
    fn annotated_text_attachment_only_message_is_not_empty() {
        let atts = vec![att("text/csv", Some("对账单.csv"))];
        let out = annotated_text("", &atts, std::path::Path::new("."));
        assert_eq!(out, "[用户发送了文件: 对账单.csv (1.0KB)]");
        // Title derived from it must not degrade to the empty fallback.
        assert_ne!(generate_title(&out, "qq"), "qq 会话");
    }

    #[test]
    fn annotated_text_without_attachments_is_unchanged() {
        assert_eq!(
            annotated_text("普通消息", &[], std::path::Path::new(".")),
            "普通消息"
        );
    }

    #[test]
    fn generate_title_truncates_long_messages() {
        let long = "x".repeat(100);
        let title = generate_title(&long, "qq");
        assert!(title.ends_with('…'));
        assert!(title.chars().count() <= 31);
    }

    #[test]
    fn generate_title_short_message() {
        assert_eq!(generate_title("hello", "qq"), "hello");
    }

    #[test]
    fn generate_title_empty_message() {
        assert_eq!(generate_title("   ", "qq"), "qq 会话");
        assert_eq!(generate_title("", "wechat"), "wechat 会话");
    }

    // ========================================================================
    // Manager-level tests (offline LLM client: construction and routing only)
    // ========================================================================

    use robit_agent::{SkillRegistry, ToolRegistry};
    use robit_ai::LlmClient;

    fn offline_config() -> RobitConfig {
        toml::from_str(
            r#"
            default_model = "test/text"
            [providers.test]
            base_url = "http://127.0.0.1:1"
            api_key = "sk-test"
            [[providers.test.models]]
            id = "text"
            "#,
        )
        .unwrap()
    }

    fn make_manager(working_dir: PathBuf, config: RobitConfig) -> ChatbotManager<MockPlatform> {
        let llm = Arc::new(LlmClient::from_config(&config, None).unwrap());
        ChatbotManager::new(
            MockPlatform::new(),
            config,
            working_dir,
            llm,
            Arc::new(ToolRegistry::new()),
            Arc::new(SkillRegistry::new(vec![], &[])),
        )
        .unwrap()
    }

    fn make_handle(manager: &ChatbotManager<MockPlatform>, session_id: &str) -> AgentHandle {
        let (tx, _rx) = mpsc::channel::<FrontendMessage>(16);
        // Keep the receiver alive so the channel stays open.
        std::mem::forget(_rx);
        let frontend = Arc::new(ChatbotFrontend::new(
            "chat".to_string(),
            session_id.to_string(),
            Arc::clone(&manager.platform_sender),
            Arc::clone(&manager.confirmer),
            Arc::clone(&manager.db),
            false,
        ));
        AgentHandle {
            message_tx: tx,
            session_id: session_id.to_string(),
            last_active_at: Instant::now(),
            busy: frontend.busy.clone(),
            frontend,
            task: tokio::spawn(async {}),
            turn_cancel: robit_agent::TurnCancel::new(),
            context: robit_agent::ContextWatcher::new(),
        }
    }

    #[tokio::test]
    async fn inject_message_bypasses_slash_parsing_and_marks_source() {
        let dir = tempfile::tempdir().unwrap();
        let manager = make_manager(dir.path().to_path_buf(), offline_config());

        manager
            .inject_message("group:1", "/help", "scheduler")
            .await
            .unwrap();

        // Archive row carries the injection marker and the verbatim text.
        let db = manager.db.lock().await;
        let session = storage::find_session_by_chat_id(&db, "group:1", "mock", "")
            .unwrap()
            .expect("session created");
        // H2: source comes from the adapter, not a hardcoded "qq".
        assert_eq!(session.source, "mock");
        let messages = storage::get_messages(&db, &session.id).unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].content, "/help");
        assert_eq!(messages[0].source.as_deref(), Some("scheduler"));
        drop(db);

        // Slash parsing must NOT have run: no help text was sent. (The agent
        // turn itself fails against the offline LLM — that reply is an error
        // notice, never the /help command output.)
        let sent = manager.platform.sent();
        assert!(
            !sent.iter().any(|(_, text)| text.contains("可用指令")),
            "injected /help must reach the model verbatim, got {:?}",
            sent
        );
    }

    #[tokio::test]
    async fn inject_message_rejects_empty_source() {
        let dir = tempfile::tempdir().unwrap();
        let manager = make_manager(dir.path().to_path_buf(), offline_config());
        assert!(manager.inject_message("group:1", "hi", "  ").await.is_err());
    }

    // ========================================================================
    // Scheduled tasks (RFC M1)
    // ========================================================================

    fn schedule_config() -> RobitConfig {
        toml::from_str(
            r#"
            default_model = "test/text"
            [providers.test]
            base_url = "http://127.0.0.1:1"
            api_key = "sk-test"
            [[providers.test.models]]
            id = "text"
            [app.schedule]
            enabled = true
            "#,
        )
        .unwrap()
    }

    fn mock_task(
        id: &str,
        chat_id: &str,
        next: Option<chrono::DateTime<chrono::Utc>>,
    ) -> ScheduledTask {
        let now = chrono::Utc::now();
        ScheduledTask {
            id: id.into(),
            title: format!("任务{id}"),
            prompt: "生成日报".into(),
            schedule: robit_agent::schedule::ScheduleSpec::Interval {
                every_secs: 3600,
                anchor: None,
            },
            timezone: String::new(),
            target: robit_agent::schedule::TargetSpec::ThisSession {
                session_id: "s".into(),
                chat_id: Some(chat_id.into()),
            },
            source: "mock".into(),
            namespace: String::new(),
            status: TaskStatus::Active,
            max_runs: None,
            run_count: 0,
            next_run_at: next,
            last_run_at: None,
            created_at: now,
            updated_at: now,
        }
    }

    #[tokio::test]
    async fn context_command_reads_watcher_and_does_not_archive() {
        let dir = tempfile::tempdir().unwrap();
        let manager = make_manager(dir.path().to_path_buf(), offline_config());

        let handle = make_handle(&manager, "s-ctx");
        let watcher = handle.context.clone();
        let tc = handle.turn_cancel.clone();
        // 喂一份真实报告（空历史即可，重点是渲染链路通不通）
        let mgr = robit_agent::context::ContextManager::new(Some(65536), None);
        watcher.update(mgr.build_report(
            &[],
            None,
            0,
            &robit_agent::ReportMeta {
                session_id: "s-ctx".into(),
                model: "deepseek/deepseek-chat",
                model_max_output_tokens: None,
                steps_this_turn: 0,
                max_steps: 20,
                tool_calls_this_turn: 0,
                compressions_this_session: Some(0),
                truncations_this_session: Some(0),
                generated_at: 1_700_000_000_000,
            },
        ));
        manager
            .agents
            .lock()
            .await
            .insert("group:9".to_string(), handle);

        manager.handle_context_command("group:9", "/context").await;
        let sent = manager.platform.sent();
        let report = sent
            .iter()
            .find(|(_, t)| t.contains("上下文 ·"))
            .expect("应回复报告");
        assert!(
            report.1.contains("65,536"),
            "窗口分母必须在场：{}",
            report.1
        );
        assert!(report.1.contains("提示：/context detail"));
        // 中文渲染（RFC D11）
        assert!(report.1.contains("对话  0 轮"));

        // **核心契约（Q5）**：命令绝不能进对话档案
        let db = manager.db.lock().await;
        let rows = robit_agent::storage::load_chat_messages(&db, "s-ctx").unwrap();
        assert!(
            rows.is_empty(),
            "/context 不该产生档案行，实际 {} 条",
            rows.len()
        );
        drop(db);

        // detail 模式带分桶明细与自洽核对行。
        // 注意不能筛「分解」二字——summary 结尾的提示语「/context detail 看完整分解」
        // 也含它，会误命中第一条回复。
        manager
            .handle_context_command("group:9", "/context detail")
            .await;
        let detail = manager
            .platform
            .sent()
            .into_iter()
            .find(|(_, t)| t.contains("── 合计"))
            .expect("detail 应包含合计行");
        assert!(detail.1.contains("✓ 自洽"));
        assert!(detail.1.contains("限制  单次输出"));

        // 未识别子命令 → 列用法，不静默降级成 summary
        manager
            .handle_context_command("group:9", "/context compact")
            .await;
        assert!(manager
            .platform
            .sent()
            .iter()
            .any(|(_, t)| t.contains("未识别的 /context 子命令")));

        // /stop 在空闲时必须如实说"没有进行中的回合"，不能谎称已停止
        assert!(!tc.is_active());
        manager.handle_stop_command("group:9").await;
        assert!(manager
            .platform
            .sent()
            .iter()
            .any(|(_, t)| t.contains("当前没有进行中的回合")));
    }

    #[tokio::test]
    async fn context_command_without_snapshot_reports_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let manager = make_manager(dir.path().to_path_buf(), offline_config());
        let handle = make_handle(&manager, "s-empty");
        manager
            .agents
            .lock()
            .await
            .insert("group:10".to_string(), handle);

        manager.handle_context_command("group:10", "/context").await;
        assert!(manager
            .platform
            .sent()
            .iter()
            .any(|(_, t)| t.contains("尚未就绪")));
    }

    #[tokio::test]
    async fn stop_command_aborts_active_turn() {
        let dir = tempfile::tempdir().unwrap();
        let manager = make_manager(dir.path().to_path_buf(), offline_config());
        let handle = make_handle(&manager, "s-stop");
        let tc = handle.turn_cancel.clone();
        manager
            .agents
            .lock()
            .await
            .insert("group:11".to_string(), handle);

        // 模拟一个进行中的回合
        let turn = tc.begin();
        assert!(tc.is_active());
        manager.handle_stop_command("group:11").await;
        assert!(turn.is_cancelled(), "/stop 必须真的取消进行中的回合 token");
        assert!(!tc.is_active());
        assert!(manager
            .platform
            .sent()
            .iter()
            .any(|(_, t)| t.contains("已停止当前回合")));
    }

    #[tokio::test]
    async fn schedule_command_disabled_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let manager = make_manager(dir.path().to_path_buf(), offline_config());
        assert!(manager.schedule.is_none());
        manager
            .handle_schedule_command("group:1", "/schedule")
            .await;
        let sent = manager.platform.sent();
        assert!(sent.iter().any(|(_, t)| t.contains("未启用")), "{:?}", sent);
    }

    #[tokio::test]
    async fn schedule_command_lists_and_manages_tasks() {
        let dir = tempfile::tempdir().unwrap();
        let manager = make_manager(dir.path().to_path_buf(), schedule_config());
        let shared = manager.schedule.as_ref().expect("schedule enabled");
        let future = chrono::Utc::now() + chrono::TimeDelta::hours(1);
        shared
            .store
            .insert(&mock_task("abcd1234-rest", "group:1", Some(future)))
            .unwrap();
        // Another chat's task must stay invisible.
        shared
            .store
            .insert(&mock_task("ffff9999-rest", "group:2", Some(future)))
            .unwrap();

        manager
            .handle_schedule_command("group:1", "/schedule")
            .await;
        let sent = manager.platform.sent();
        let list = sent.iter().find(|(_, t)| t.contains("计划任务")).unwrap();
        assert!(list.1.contains("abcd1234"));
        assert!(!list.1.contains("ffff9999"));

        manager
            .handle_schedule_command("group:1", "/schedule pause abcd")
            .await;
        let scope = TaskScope {
            source: "mock".into(),
            namespace: String::new(),
            chat_id: Some("group:1".into()),
        };
        let t = shared
            .store
            .get_scoped("abcd1234-rest", &scope)
            .unwrap()
            .unwrap();
        assert_eq!(t.status, TaskStatus::Paused);
        assert!(t.next_run_at.is_none());

        manager
            .handle_schedule_command("group:1", "/schedule resume abcd")
            .await;
        let t = shared
            .store
            .get_scoped("abcd1234-rest", &scope)
            .unwrap()
            .unwrap();
        assert_eq!(t.status, TaskStatus::Active);
        assert!(t.next_run_at.is_some());

        manager
            .handle_schedule_command("group:1", "/schedule delete abcd")
            .await;
        let t = shared
            .store
            .get_scoped("abcd1234-rest", &scope)
            .unwrap()
            .unwrap();
        assert_eq!(t.status, TaskStatus::Deleted);

        // Ambiguous prefix is refused.
        shared
            .store
            .insert(&mock_task("zzzz0001", "group:1", Some(future)))
            .unwrap();
        shared
            .store
            .insert(&mock_task("zzzz0002", "group:1", Some(future)))
            .unwrap();
        manager
            .handle_schedule_command("group:1", "/schedule pause zzzz")
            .await;
        let sent = manager.platform.sent();
        assert!(sent.iter().any(|(_, t)| t.contains("多个任务")));
    }

    #[tokio::test]
    async fn scheduler_fire_injects_wrapped_turn_via_run_loop() {
        let dir = tempfile::tempdir().unwrap();
        let manager = make_manager(dir.path().to_path_buf(), schedule_config());
        let shared = manager.schedule.as_ref().unwrap();
        // Due immediately → startup catch-up fire → injection channel → run
        // loop → inject_message → archive row marked source="scheduler".
        let now = chrono::Utc::now();
        let mut task = mock_task("fire-1", "group:sched", Some(now));
        task.schedule = robit_agent::schedule::ScheduleSpec::Once {
            at: schedule::fmt_ts(now),
        };
        shared.store.insert(&task).unwrap();

        let shutdown = CancellationToken::new();
        let run_shutdown = shutdown.clone();
        let handle = tokio::spawn(async move { manager.run(run_shutdown).await });
        tokio::time::sleep(Duration::from_millis(800)).await;
        shutdown.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(20), handle).await;

        // Re-open the DB to inspect the archived injection.
        let db_path = resolve_db_path(dir.path(), false).unwrap();
        let conn = Connection::open(&db_path).unwrap();
        let session = storage::find_session_by_chat_id(&conn, "group:sched", "mock", "")
            .unwrap()
            .expect("session created by injection");
        let messages = storage::get_messages(&conn, &session.id).unwrap();
        assert!(
            messages
                .iter()
                .any(|m| m.source.as_deref() == Some("scheduler")
                    && m.content.contains("[Scheduled task \"任务fire-1\"")
                    && m.content.contains("生成日报")),
            "expected wrapped scheduler turn, got {:?}",
            messages
                .iter()
                .map(|m| (&m.source, &m.content))
                .collect::<Vec<_>>()
        );
        // Run row finalized as delivered.
        let store = ScheduleStore::open(&db_path).unwrap();
        let runs = store.runs_for("fire-1", 10).unwrap();
        assert_eq!(runs[0].status, "delivered");
        assert!(runs[0].catch_up);
    }

    #[tokio::test]
    async fn platform_sender_bridge_forwards_best_effort_to_the_adapter() {
        let dir = tempfile::tempdir().unwrap();
        let manager = make_manager(dir.path().to_path_buf(), offline_config());
        manager
            .platform
            .skip_best_effort
            .store(true, Ordering::SeqCst);

        let bridge = PlatformSenderBridge {
            platform: Arc::clone(&manager.platform),
            caps: PlatformCaps::qq(),
        };

        // Best-effort traffic must be *skipped*, not silently queued through
        // the plain `send` path (the trait's default implementation).
        assert!(bridge
            .send_best_effort("chat", "hint")
            .await
            .unwrap()
            .is_none());
        assert!(
            manager.platform.sent().is_empty(),
            "a skipped hint must not be sent"
        );

        manager
            .platform
            .skip_best_effort
            .store(false, Ordering::SeqCst);
        assert!(bridge
            .send_best_effort("chat", "hint")
            .await
            .unwrap()
            .is_some());
        assert_eq!(manager.platform.sent().len(), 1);
    }

    #[tokio::test]
    async fn drain_agents_closes_channels_and_waits_for_turns() {
        let dir = tempfile::tempdir().unwrap();
        let manager = make_manager(dir.path().to_path_buf(), offline_config());

        // Simulated Agent turn loop: exits once its input channel closes.
        let (tx, mut rx) = mpsc::channel::<FrontendMessage>(16);
        let finished = Arc::new(AtomicBool::new(false));
        let finished_task = Arc::clone(&finished);
        let task = tokio::spawn(async move {
            while rx.recv().await.is_some() {}
            finished_task.store(true, Ordering::SeqCst);
        });

        let frontend = Arc::new(ChatbotFrontend::new(
            "chat".to_string(),
            "s-drain".to_string(),
            Arc::clone(&manager.platform_sender),
            Arc::clone(&manager.confirmer),
            Arc::clone(&manager.db),
            false,
        ));
        manager.agents.lock().await.insert(
            "chat".to_string(),
            AgentHandle {
                message_tx: tx,
                session_id: "s-drain".to_string(),
                last_active_at: Instant::now(),
                busy: frontend.busy.clone(),
                frontend,
                task,
                turn_cancel: robit_agent::TurnCancel::new(),
                context: robit_agent::ContextWatcher::new(),
            },
        );

        manager
            .drain_agents(Duration::from_secs(2), Duration::from_secs(1))
            .await;

        assert!(
            finished.load(Ordering::SeqCst),
            "drain must wait for the agent task to finish"
        );
        assert_eq!(manager.active_session_count().await, 0);
    }

    /// 注册一个持有指定 task / turn_cancel 的会话句柄，用于精确测试 drain 的升级链路。
    async fn insert_handle_with_task(
        manager: &ChatbotManager<MockPlatform>,
        chat_id: &str,
        session_id: &str,
        task: tokio::task::JoinHandle<()>,
        turn_cancel: robit_agent::TurnCancel,
    ) {
        let frontend = Arc::new(
            ChatbotFrontend::new(
                chat_id.to_string(),
                session_id.to_string(),
                Arc::clone(&manager.platform_sender),
                Arc::clone(&manager.confirmer),
                Arc::clone(&manager.db),
                false,
            )
            // Drain 链路测的是「回合死了之后」的状态清理，typing 门必须开着
            // 才能观察第 3 级 abort 的代灭灯（其余 drain 测试不受影响：
            // 合成任务不发任何事件，除显式点亮外零 typing 调用）。
            .with_typing_enabled(true),
        );
        let (tx, _rx) = mpsc::channel::<FrontendMessage>(1);
        manager.agents.lock().await.insert(
            chat_id.to_string(),
            AgentHandle {
                message_tx: tx,
                session_id: session_id.to_string(),
                last_active_at: Instant::now(),
                busy: frontend.busy.clone(),
                frontend,
                task,
                turn_cancel,
                context: robit_agent::ContextWatcher::new(),
            },
        );
    }

    /// 第 2 级：宽限到期后必须**取消回合**，而不是像旧实现那样脱钩了事。
    #[tokio::test]
    async fn drain_cancels_inflight_turn_after_grace() {
        let dir = tempfile::tempdir().unwrap();
        let manager = make_manager(dir.path().to_path_buf(), offline_config());
        let tc = robit_agent::TurnCancel::new();
        let ended = Arc::new(std::sync::atomic::AtomicBool::new(false));
        // 与真实 Agent 用法一致：begin() 抓**本回合** token 快照，之后只看这份
        // 快照（cancel() 会换上新 token，直接查 tc.current() 会漏掉取消）。
        let turn = tc.begin();
        let ended_task = Arc::clone(&ended);
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = turn.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_millis(10)) => {}
                }
            }
            ended_task.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        insert_handle_with_task(&manager, "chat-grace", "s-grace", task, tc.clone()).await;

        // grace 极短 → 必然升级到第 2 级
        manager
            .drain_agents(Duration::from_millis(80), Duration::from_secs(2))
            .await;

        assert!(
            ended.load(std::sync::atomic::Ordering::SeqCst),
            "旧实现在这里只会 drop JoinHandle（脱钩），任务继续跑，\
             导致 Runtime drop 永远等不到 —— 必须真正取消并等它收工"
        );
        assert_eq!(manager.active_session_count().await, 0);
        // cancel() 已装填新 token，供下一回合使用
        assert!(!tc.current().is_cancelled());
    }

    /// 第 3 级：连取消都不理的任务（卡在不可控 I/O 上）必须被 abort。
    #[tokio::test]
    async fn drain_aborts_task_that_ignores_cancellation() {
        use std::sync::atomic::{AtomicBool, Ordering};

        /// 任务被取消/中止时 Drop 会把 flag 置回 false——这是唯一能事后观察
        /// 「它真的停了」的钩子（abort 不会给任务任何代码执行机会）。
        struct RunningFlag(Arc<AtomicBool>);
        impl Drop for RunningFlag {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let manager = make_manager(dir.path().to_path_buf(), offline_config());
        let running = Arc::new(AtomicBool::new(true));
        let flag = Arc::clone(&running);
        let task = tokio::spawn(async move {
            let _g = RunningFlag(flag);
            // 死循环，不看任何 token：只有 abort 能停它。
            loop {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        insert_handle_with_task(
            &manager,
            "chat-stubborn",
            "s-stubborn",
            task,
            robit_agent::TurnCancel::new(),
        )
        .await;

        // 两级窗口都给极短值 → 必须落到第 3 级
        manager
            .drain_agents(Duration::from_millis(60), Duration::from_millis(60))
            .await;

        // abort 的 drop 发生在 worker 侧，给它一拍
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !running.load(Ordering::SeqCst),
            "取消无效的任务必须被 abort，否则它会一直活着；\
             只要还有活的 spawn 任务，进程退出时 Runtime::drop 就会无限等待"
        );
    }

    /// 第 3 级 abort 的副作用清理：任务被硬停后没机会发 `TurnComplete`，
    /// F2 灭灯挂点永远不会跑——manager 必须隔着 Arc 代它灭掉 typing 灯。
    /// 否则适配器的刷新循环会无限重发 sendtyping（2026-12-02 真机探针
    /// 实测到该形态：回合卡在无超时 I/O，灯亮了整整 87 秒直到进程退出）。
    #[tokio::test]
    async fn drain_abort_clears_typing_indicator() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct RunningFlag(Arc<AtomicBool>);
        impl Drop for RunningFlag {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let manager = make_manager(dir.path().to_path_buf(), offline_config());
        let running = Arc::new(AtomicBool::new(true));
        let flag = Arc::clone(&running);
        let task = tokio::spawn(async move {
            let _g = RunningFlag(flag);
            loop {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        insert_handle_with_task(
            &manager,
            "chat-stubborn-typing",
            "s-stubborn-typing",
            task,
            robit_agent::TurnCancel::new(),
        )
        .await;

        // 模拟回合开始的 F1 点亮（真实路径即 manager.route_user_input 的这句）
        {
            let agents = manager.agents.lock().await;
            agents
                .get("chat-stubborn-typing")
                .unwrap()
                .frontend
                .notify_turn_started()
                .await;
        }
        assert_eq!(
            manager.platform.typing_calls(),
            vec![("chat-stubborn-typing".to_string(), true)]
        );

        manager
            .drain_agents(Duration::from_millis(60), Duration::from_millis(60))
            .await;

        let calls = manager.platform.typing_calls();
        assert!(
            calls.contains(&("chat-stubborn-typing".to_string(), false)),
            "硬 abort 必须代任务灭灯，否则 typing 刷新循环永不停止；实际调用序列: {calls:?}"
        );
        assert_eq!(
            calls.iter().filter(|(_, on)| !on).count(),
            1,
            "灭灯必须幂等（dedup），不得重复打平台钩子"
        );

        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!running.load(Ordering::SeqCst), "任务仍应被硬停");
    }

    #[tokio::test]
    async fn route_user_input_self_heals_dead_handle() {
        let dir = tempfile::tempdir().unwrap();
        let manager = make_manager(dir.path().to_path_buf(), offline_config());

        // Plant a dead handle: receiver dropped → channel closed.
        let (tx, rx) = mpsc::channel::<FrontendMessage>(16);
        drop(rx);
        let frontend = Arc::new(ChatbotFrontend::new(
            "group:2".to_string(),
            "dead-session".to_string(),
            Arc::clone(&manager.platform_sender),
            Arc::clone(&manager.confirmer),
            Arc::clone(&manager.db),
            false,
        ));
        manager.agents.lock().await.insert(
            "group:2".to_string(),
            AgentHandle {
                message_tx: tx,
                session_id: "dead-session".to_string(),
                last_active_at: Instant::now(),
                busy: frontend.busy.clone(),
                frontend,
                task: tokio::spawn(async {}),
                turn_cancel: robit_agent::TurnCancel::new(),
                context: robit_agent::ContextWatcher::new(),
            },
        );

        manager
            .route_user_input("group:2", "你好", "你好".to_string(), vec![])
            .await
            .unwrap();

        // Handle was replaced with a live one; archive row written once.
        let agents = manager.agents.lock().await;
        let handle = agents.get("group:2").unwrap();
        assert_ne!(handle.session_id, "dead-session");
        assert!(!handle.message_tx.is_closed());
        drop(agents);
        let db = manager.db.lock().await;
        let session = storage::find_session_by_chat_id(&db, "group:2", "mock", "")
            .unwrap()
            .unwrap();
        let messages = storage::get_messages(&db, &session.id).unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].content, "你好");
        assert!(
            messages[0].source.is_none(),
            "real message must have no marker"
        );
    }

    #[tokio::test]
    async fn cleanup_tick_evicts_idle_and_dead_but_spares_busy() {
        let dir = tempfile::tempdir().unwrap();
        let manager = make_manager(dir.path().to_path_buf(), offline_config());
        let timeout = Duration::from_secs(60);

        let mut idle = make_handle(&manager, "s-idle");
        idle.last_active_at = Instant::now() - Duration::from_secs(120);
        let fresh = make_handle(&manager, "s-fresh");
        let mut busy = make_handle(&manager, "s-busy");
        busy.last_active_at = Instant::now() - Duration::from_secs(120);
        busy.busy.store(true, Ordering::Relaxed);
        let mut dead = make_handle(&manager, "s-dead");
        // Close the channel by dropping the sender's receiver counterpart:
        // make_handle forgot the rx, so simulate death via a fresh closed pair.
        let (tx, rx) = mpsc::channel::<FrontendMessage>(16);
        drop(rx);
        dead.message_tx = tx;

        {
            let mut map = manager.agents.lock().await;
            map.insert("idle".into(), idle);
            map.insert("fresh".into(), fresh);
            map.insert("busy".into(), busy);
            map.insert("dead".into(), dead);
        }

        cleanup_tick(
            &manager.agents,
            timeout,
            &dir.path().join("media"),
            &MediaRetentionConfig::default(),
        )
        .await;

        let map = manager.agents.lock().await;
        assert!(!map.contains_key("idle"), "idle session must be evicted");
        assert!(!map.contains_key("dead"), "dead handle must be removed");
        assert!(map.contains_key("fresh"), "recent session must stay");
        assert!(
            map.contains_key("busy"),
            "busy session must never be evicted"
        );
    }

    #[tokio::test]
    async fn rotate_media_applies_age_and_count_caps() {
        use std::time::SystemTime;
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("media");
        tokio::fs::create_dir_all(&media).await.unwrap();

        let now = SystemTime::now();
        let old = now - Duration::from_secs(10 * 24 * 3600);
        for (name, mtime) in [
            ("old1.bin", old),
            ("old2.bin", old),
            ("new1.bin", now - Duration::from_secs(3600)),
            ("new2.bin", now - Duration::from_secs(1800)),
            ("new3.bin", now),
        ] {
            let path = media.join(name);
            tokio::fs::write(&path, b"x").await.unwrap();
            let f = std::fs::File::options().write(true).open(&path).unwrap();
            f.set_modified(mtime).unwrap();
        }

        // Age cap removes the two 10-day-old files.
        let retention = MediaRetentionConfig {
            retention_days: Some(7),
            max_files: None,
        };
        rotate_media(&media, &retention).await;
        assert!(!media.join("old1.bin").exists());
        assert!(!media.join("old2.bin").exists());
        assert!(media.join("new3.bin").exists());

        // Count cap keeps only the newest 2 of the remaining 3.
        let retention = MediaRetentionConfig {
            retention_days: None,
            max_files: Some(2),
        };
        rotate_media(&media, &retention).await;
        assert!(!media.join("new1.bin").exists(), "oldest survivor must go");
        assert!(media.join("new2.bin").exists());
        assert!(media.join("new3.bin").exists());

        // Default (both off) is a no-op.
        rotate_media(&media, &MediaRetentionConfig::default()).await;
        assert!(media.join("new2.bin").exists());
    }

    #[test]
    fn resolve_custom_prompt_priority_string_over_file_over_none() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("persona.md"), "FROM FILE").unwrap();

        let bot: BotConfig = toml::from_str(
            r#"
            system_prompt = "FROM STRING"
            system_prompt_file = "persona.md"
            "#,
        )
        .unwrap();
        assert_eq!(
            resolve_custom_prompt(Some(&bot), dir.path()).as_deref(),
            Some("FROM STRING")
        );

        let bot: BotConfig = toml::from_str(r#"system_prompt_file = "persona.md""#).unwrap();
        assert_eq!(
            resolve_custom_prompt(Some(&bot), dir.path()).as_deref(),
            Some("FROM FILE")
        );

        let bot: BotConfig = toml::from_str(r#"system_prompt_file = "missing.md""#).unwrap();
        assert_eq!(resolve_custom_prompt(Some(&bot), dir.path()), None);

        assert_eq!(resolve_custom_prompt(None, dir.path()), None);
    }

    fn config_with_instance(instance_id: &str) -> RobitConfig {
        toml::from_str(&format!(
            r#"
            default_model = "test/text"
            [providers.test]
            base_url = "http://127.0.0.1:1"
            api_key = "sk-test"
            [[providers.test.models]]
            id = "text"
            [app.bot]
            instance_id = "{instance_id}"
            "#
        ))
        .unwrap()
    }

    /// H4: two same-platform instances sharing one working dir must not
    /// hijack each other's sessions on chat_id collision.
    #[tokio::test]
    async fn two_instances_share_db_without_hijacking_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let manager_a = make_manager(dir.path().to_path_buf(), config_with_instance("inst-a"));
        let manager_b = make_manager(dir.path().to_path_buf(), config_with_instance("inst-b"));

        manager_a
            .inject_message("group:dup", "from A", "scheduler")
            .await
            .unwrap();
        manager_b
            .inject_message("group:dup", "from B", "scheduler")
            .await
            .unwrap();

        let db = manager_a.db.lock().await;
        let sa = storage::find_session_by_chat_id(&db, "group:dup", "mock", "inst-a")
            .unwrap()
            .expect("instance A session");
        let sb = storage::find_session_by_chat_id(&db, "group:dup", "mock", "inst-b")
            .unwrap()
            .expect("instance B session");
        assert_ne!(sa.id, sb.id, "each instance must own its session");

        // Both remain active; each archive holds only its own message.
        let ma = storage::get_messages(&db, &sa.id).unwrap();
        let mb = storage::get_messages(&db, &sb.id).unwrap();
        assert_eq!(ma.len(), 1);
        assert_eq!(ma[0].content, "from A");
        assert_eq!(mb.len(), 1);
        assert_eq!(mb[0].content, "from B");
    }

    #[tokio::test]
    async fn manager_passes_custom_prompt_to_agent() {
        let dir = tempfile::tempdir().unwrap();
        let config: RobitConfig = toml::from_str(
            r#"
            default_model = "test/text"
            [providers.test]
            base_url = "http://127.0.0.1:1"
            api_key = "sk-test"
            [[providers.test.models]]
            id = "text"
            [app.bot]
            system_prompt = "HOST PERSONA MARKER"
            "#,
        )
        .unwrap();
        let manager = make_manager(dir.path().to_path_buf(), config);
        assert_eq!(
            manager.custom_prompt.as_deref(),
            Some("HOST PERSONA MARKER")
        );

        // Spawn a session and verify the system prompt carries the persona.
        let (_tx, _frontend) = manager
            .get_or_create_session("group:9", "hi")
            .await
            .unwrap();
        // The Agent task owns the prompt; verify via the config plumbing that
        // spawn_session_agent received it (custom_prompt field above) — the
        // prompt content itself is covered by robit-agent prompt tests.
    }
}
