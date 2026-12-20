use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;

use robit_agent::agent::Agent;
use robit_agent::event::{FrontendMessage, SessionId};
use robit_agent::skill::SkillRegistry;
use robit_agent::storage::{resolve_db_path, load_chat_messages};
use robit_agent::tool::ToolRegistry;
use robit_agent::{bootstrap, log_skill_errors};
use robit_ai::config::RobitConfig;
use robit_ai::LlmClient;
use rusqlite::Connection;
use tauri::Emitter;
use tokio::sync::mpsc;
use crate::db;
use crate::events::{ConfigInfo, SessionInfo};
use crate::frontend::GuiFrontend;

/// Shared scheduled-task handle (store + wake + resolved settings), present
/// only when `[app.schedule] enabled = true`. Cloned into every session's
/// `ScheduleContext` and into the host-level scheduler loop.
#[derive(Clone)]
pub struct ScheduleShared {
    pub store: robit_agent::schedule::ScheduleStore,
    pub wake: Arc<tokio::sync::Notify>,
    pub settings: robit_agent::schedule::ScheduleSettings,
}

fn resolve_working_dir(working_dir: Option<PathBuf>) -> Result<PathBuf, String> {
    match working_dir {
        Some(path) => {
            if !path.exists() {
                return Err(format!(
                    "Working directory does not exist: {}",
                    path.display()
                ));
            }
            if !path.is_dir() {
                return Err(format!("Path is not a directory: {}", path.display()));
            }
            // Canonicalize to get absolute path (resolves symlinks, etc.)
            std::fs::canonicalize(path)
                .map_err(|e| format!("Failed to resolve working directory path: {}", e))
        }
        None => {
            std::env::current_dir().map_err(|e| format!("Failed to get current directory: {}", e))
        }
    }
}

fn should_use_global_storage(config: &RobitConfig, cli_global_storage: bool) -> bool {
    cli_global_storage
        || config
            .app
            .as_ref()
            .and_then(|a| a.global_storage)
            .unwrap_or(false)
}

/// Agent run status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentStatus {
    Idle,
    Ready,
    Running,
}

/// Handle to a running Agent instance for one session.
pub struct AgentHandle {
    /// Send messages to the Agent loop.
    pub message_tx: mpsc::Sender<FrontendMessage>,
    /// Current status.
    pub status: AgentStatus,
    /// 回合取消句柄。取代原先的 `CancellationToken` 字段——那个 token 每会话
    /// 只创建一次、`cancelled()` 触发一次后 watcher 任务即退出，导致**取消
    /// 在一个会话的生命周期里只能用第二次即失效**。`TurnCancel::cancel()` 会
    /// 自动装填新 token，可反复使用。
    pub turn_cancel: robit_agent::TurnCancel,
    /// 上下文自省快照（`/context` 主路径：前端读它，不经 message 队列）。
    pub context: robit_agent::ContextWatcher,
}

/// Application state managed by Tauri.
pub struct AppState {
    /// SQLite connection (Mutex-protected, single connection).
    pub db: Arc<Mutex<Connection>>,

    /// Shared LLM client (reused across all sessions).
    pub llm_client: Arc<LlmClient>,

    /// Shared tool registry (reused across all sessions).
    pub tool_registry: Arc<ToolRegistry>,

    /// Shared skill registry.
    pub skill_registry: Arc<SkillRegistry>,

    /// Total skills loaded (including disabled ones).
    pub total_skills: usize,

    /// Active Agent handles, keyed by session ID.
    pub agents: Mutex<HashMap<SessionId, AgentHandle>>,

    /// Currently active session ID.
    pub active_session: Mutex<Option<SessionId>>,

    /// Loaded configuration.
    pub config: RobitConfig,

    /// Working directory.
    pub working_dir: PathBuf,

    /// Auto-approve all tool calls.
    pub auto_approve: bool,

    /// Context config.
    pub context_config: Option<robit_ai::config::ContextConfig>,

    /// Context window from resolved model.
    pub context_window: Option<u64>,

    /// Pending tool confirmation responders, keyed by "session_id:tool_call_id".
    pub confirmations: Arc<Mutex<HashMap<String, tokio::sync::oneshot::Sender<bool>>>>,

    /// Scheduled-task handle (`[app.schedule]`); `None` = feature off.
    pub schedule: Option<ScheduleShared>,
}

impl AppState {
    /// Create a new AppState, initializing the database.
    pub fn new(
        llm_client: Arc<LlmClient>,
        config: RobitConfig,
        working_dir: Option<PathBuf>,
        cli_global_storage: bool,
    ) -> Result<Self, String> {
        // Resolve and validate working directory
        let working_dir = resolve_working_dir(working_dir)?;
        let global_storage = should_use_global_storage(&config, cli_global_storage);
        let db_path = resolve_db_path(&working_dir, global_storage)
            .map_err(|e| e.to_string())?;

        // Ensure parent directory exists
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create DB dir: {}", e))?;
        }

        tracing::info!(
            db_path = %db_path.display(),
            global_storage,
            "Using session database"
        );

        let conn =
            Connection::open(&db_path).map_err(|e| format!("Failed to open database: {}", e))?;

        db::init_db(&conn).map_err(|e| format!("Failed to init database: {}", e))?;

        let db = Arc::new(Mutex::new(conn));

        let auto_approve = config
            .app
            .as_ref()
            .and_then(|a| a.auto_approve)
            .unwrap_or(false);

        // Extract context config from app config
        let context_config: Option<robit_ai::config::ContextConfig> = config
            .app
            .as_ref()
            .and_then(|a| a.context.as_ref())
            .cloned();

        let context_window = llm_client.resolved().context_window;

        // Bootstrap skills and tools
        let base_tool_names = ["read", "bash", "write", "edit"];
        let bootstrap_result = bootstrap(&config, &working_dir, &base_tool_names);
        log_skill_errors(&bootstrap_result.skill_load_errors);

        let skill_registry = bootstrap_result.skill_registry;
        let tool_registry = bootstrap_result.tool_registry;
        let total_skills = bootstrap_result.total_skills_loaded;

        // Scheduled tasks: second connection to the same DB (memory-tool
        // pattern), only when the feature is enabled.
        let schedule_settings = robit_agent::schedule::ScheduleSettings::from_config(&config);
        let schedule = if schedule_settings.enabled {
            let store = robit_agent::schedule::ScheduleStore::open(&db_path)
                .map_err(|e| format!("Failed to open schedule store: {}", e))?;
            Some(ScheduleShared {
                store,
                wake: Arc::new(tokio::sync::Notify::new()),
                settings: schedule_settings,
            })
        } else {
            None
        };

        Ok(Self {
            db,
            llm_client,
            tool_registry,
            skill_registry,
            total_skills,
            agents: Mutex::new(HashMap::new()),
            active_session: Mutex::new(None),
            config,
            working_dir,
            auto_approve,
            context_config,
            context_window,
            confirmations: Arc::new(Mutex::new(HashMap::new())),
            schedule,
        })
    }

    /// Get the session list from the database, merging with in-memory Agent statuses.
    pub async fn session_list(&self) -> Result<Vec<SessionInfo>, String> {
        let db = self.db.lock().await;
        let mut sessions = db::list_sessions(&db, None).map_err(|e| format!("DB error: {}", e))?;

        let agents = self.agents.lock().await;
        for session in &mut sessions {
            if let Some(handle) = agents.get(&session.id) {
                session.status = match handle.status {
                    AgentStatus::Idle => "idle",
                    AgentStatus::Ready => "ready",
                    AgentStatus::Running => "running",
                }
                .to_string();
            }
        }

        Ok(sessions)
    }

    /// Build ConfigInfo for the frontend.
    pub fn config_info(&self) -> ConfigInfo {
        let tools = self.tool_registry.tool_names();
        let mut info = crate::config::build_config_info(&self.config, &self.working_dir);
        info.tools_enabled = tools.len();
        info.tools_total = tools.len();
        info.tool_names = tools.into_iter().map(str::to_string).collect();
        info.skills_enabled = self.skill_registry.count();
        info.skills_total = self.total_skills;
        info.skill_names = self
            .skill_registry
            .skill_names()
            .into_iter()
            .map(str::to_string)
            .collect();
        info
    }

    /// Create an Agent for a session and spawn its background task.
    pub async fn spawn_agent(
        &self,
        session_id: &str,
        app_handle: &tauri::AppHandle,
    ) -> Result<AgentHandle, String> {
        let (event_tx, mut event_rx) = mpsc::channel::<crate::events::UiEvent>(64);
        let (message_tx, message_rx) = mpsc::channel::<FrontendMessage>(16);

        let confirmations = Arc::clone(&self.confirmations);
        let auto_approve = self.auto_approve;
        // 与下面喂给 Agent 的 `tools` 是同一份 Arc：GuiFrontend 需要用它查
        // `requires_confirmation`，判定必须和 Agent 侧同源（见 frontend.rs
        // `GuiFrontend::tool_registry` / 子智能体 RFC C8）。
        let tool_registry = Arc::clone(&self.tool_registry);
        let gui_frontend = Arc::new(GuiFrontend {
            event_tx,
            confirmations,
            session_id: session_id.to_string(),
            auto_approve,
            tool_registry,
        });

        // Load history messages from database
        let db = self.db.lock().await;
        let history_messages = load_chat_messages(&db, session_id).unwrap_or_default();
        drop(db);

        let working_dir = self.working_dir.clone();
        let auto_approve = self.auto_approve;
        let llm_client = Arc::clone(&self.llm_client);
        let tools = Arc::clone(&self.tool_registry);
        let skills = Arc::clone(&self.skill_registry);
        let context_window = self.context_window;

        // Parse session_id string to SessionId
        let session_id_obj = SessionId::from(session_id.to_string());

        let context_config = self.context_config.as_ref();

        let memory = robit_agent::memory::resolve_memory_settings(&self.config, &self.working_dir)
            .map_err(|e| format!("Failed to resolve memory settings: {}", e))?;

        // 子智能体接线要用的几份克隆：`Agent::with_history` 会把 originals move 进去
        // （口径同 robit-tui/src/main.rs 的同名注释）。
        let sub_llm_client = Arc::clone(&llm_client);
        let sub_tools = Arc::clone(&tools);
        let sub_skills = Arc::clone(&skills);
        // **本会话的** GuiFrontend：子的确认冒泡与里程碑事件因此落在发起那次调用的
        // 会话 UI 上，而不是活跃会话或全局某处。
        let sub_frontend = Arc::clone(&gui_frontend) as Arc<dyn robit_agent::Frontend>;
        let sub_working_dir = working_dir.clone();
        // 与 ToolContext 用的 `memory.dir` 同源（同一个 resolve_memory_settings 结果）。
        let sub_memory_dir = memory.dir.clone();

        let agent = Agent::with_history(
            llm_client,
            tools,
            skills,
            gui_frontend,
            context_config,
            context_window,
            working_dir,
            auto_approve,
            std::collections::HashMap::new(),
            session_id_obj,
            history_messages,
            memory,
            None,
        );
        // LLM-call retry + timeout policy from [app.retry] (defaults when absent).
        let agent = agent.with_retry_settings(robit_agent::RetrySettings::from_config(
            self.config.app.as_ref().and_then(|a| a.retry.as_ref()),
        ));
        // Per-turn LLM step cap from [app] max_steps (default 20 when absent).
        let agent = agent.with_max_steps(self.config.app.as_ref().and_then(|a| a.max_steps));

        // 子智能体接线（子智能体 RFC §9 M1）。四个 `subagent*` 工具由 bootstrap 按
        // `[app.subagent] enabled` 注册进**共享** registry，运行期句柄得宿主在这里附上：
        // 只注册不附 ⇒ 模型看得见四个工具、每次调用都回 "not enabled in this session"
        // （即"看得见但必失败"那个最坏形态）。
        //
        // 与 `with_max_steps` 的先后**无关**：子的步数在每次交给工具时现取父当前的
        // `max_loop_iterations`（`Agent::subagent_context_for_call`）。原先要求"必须排在
        // 之后"，那是一条写反了就静默退回 20、又无从断言的不变式，已在使用点继承消灭。
        //
        // 开关一律走 `resolve_subagent_enabled`：它的缺省方向是**真**（D4），与
        // `[app.schedule]` 那类缺省假相反，手抄 `unwrap_or(...)` 早晚抄反。
        //
        // GUI 是多会话的：每个会话的 Agent 各拿一份 `SubAgentContext` ⇒ 各自一份
        // `SubAgentGroup` ⇒ `[app.subagent] max_parallel`（缺省 4）是**每会话**的额度，
        // 不是全局额度。这是 RFC §5.6 的有意语义（配额跟着回合走），
        // **不要"优化"成跨会话共享**——那样一个会话里的长任务会饿死其它会话。
        let agent = if robit_ai::config::resolve_subagent_enabled(&self.config) {
            agent.with_subagent(robit_agent::SubAgentContext::new(
                sub_llm_client,
                sub_tools,
                sub_skills,
                sub_frontend,
                sub_working_dir,
                sub_memory_dir,
                context_config.cloned(),
                context_window,
                auto_approve,
                // 原值交给 SubAgentGroup 收口（缺省/钳位在实现侧，见 RFC §5.6）。
                robit_ai::config::resolve_subagent_max_parallel(&self.config),
                // 同上：缺省 900s 与 `0 = 不限` 都在 `resolve_timeout` 里解释。
                robit_ai::config::resolve_subagent_timeout_secs(&self.config),
            ).with_dump_transcripts(robit_ai::config::resolve_subagent_dump(&self.config)))
        } else {
            agent
        };

        // Attach the scheduled-task handle bound to this session so the
        // schedule_* tools create tasks owned by (source="gui", session_id).
        let agent = match &self.schedule {
            Some(shared) => agent.with_schedule(robit_agent::schedule::ScheduleContext {
                store: shared.store.clone(),
                wake: Arc::clone(&shared.wake),
                settings: shared.settings.clone(),
                binding: robit_agent::schedule::ScheduleBinding {
                    source: "gui".to_string(),
                    namespace: String::new(),
                    session_id: session_id.to_string(),
                    chat_id: None,
                },
            }),
            None => agent,
        };

        // 宿主侧句柄必须在 agent 被 move 进后台任务之前取走。
        let turn_cancel = agent.turn_cancel();
        let context = agent.context_watcher();

        let sid = session_id.to_string();

        // Spawn the Agent loop in a background task
        tokio::spawn(async move {
            agent.run(message_rx).await;
            tracing::info!("Agent task ended for session {}", sid);
        });

        // Spawn event bridge: receives UiEvents and emits to Tauri frontend
        let app_handle_clone = app_handle.clone();
        let sid_clone = session_id.to_string();
        let db_clone = Arc::clone(&self.db);
        tokio::spawn(async move {
            let mut buffer = String::new();

            // Helper: save accumulated buffer as assistant message
            let save_buffer = |db: &tokio::sync::MutexGuard<'_, rusqlite::Connection>, buffer: &str, sid: &str| {
                if !buffer.is_empty() {
                    let _ = crate::db::insert_message(
                        db,
                        sid,
                        "assistant",
                        buffer,
                        None,
                        None,
                        None,
                        None,
                    );
                    let _ = crate::db::touch_session(db, sid);
                }
            };

            // TextDelta batching: accumulate deltas and send in batches
            let mut delta_buffer = String::new();
            // ThinkingDelta batching: same cadence, separate buffer. Thinking
            // text is display-only — it never joins `buffer` (the DB save
            // accumulator), so it is not persisted to the session database.
            let mut thinking_buffer = String::new();
            let mut last_delta_send = tokio::time::Instant::now();
            const DELTA_BATCH_MS: u64 = 50; // Batch deltas every 50ms

            // Flush both batched buffers (thinking first, matching the
            // emission order within a streamed chunk).
            macro_rules! flush_deltas {
                () => {{
                    if !thinking_buffer.is_empty() {
                        let ev = crate::events::UiEvent::ThinkingDelta {
                            session_id: sid_clone.clone(),
                            delta: std::mem::take(&mut thinking_buffer),
                        };
                        let _ = app_handle_clone.emit("agent-event", &ev);
                    }
                    if !delta_buffer.is_empty() {
                        let ev = crate::events::UiEvent::TextDelta {
                            session_id: sid_clone.clone(),
                            delta: std::mem::take(&mut delta_buffer),
                        };
                        let _ = app_handle_clone.emit("agent-event", &ev);
                    }
                    last_delta_send = tokio::time::Instant::now();
                }};
            }

            // The channel-closed branch flushes via the macro and then breaks,
            // leaving the macro's timestamp update unread — expected, silenced.
            #[allow(unused_assignments)]
            loop {
                tokio::select! {
                    // Receive next event
                    event = event_rx.recv() => {
                        match event {
                            Some(event) => {
                                match &event {
                                    crate::events::UiEvent::TextDelta { delta, .. } => {
                                        delta_buffer.push_str(delta);
                                        buffer.push_str(delta);
                                    }
                                    crate::events::UiEvent::ThinkingDelta { delta, .. } => {
                                        thinking_buffer.push_str(delta);
                                    }
                                    crate::events::UiEvent::ToolCallRequested {
                                        tool_call_id,
                                        name,
                                        arguments,
                                        requires_confirm,
                                        ..
                                    } => {
                                        // Flush any pending deltas first
                                        flush_deltas!();

                                        // Save accumulated text as assistant message BEFORE tool call
                                        if !buffer.is_empty() {
                                            let db = db_clone.lock().await;
                                            save_buffer(&db, &buffer, &sid_clone);
                                            buffer.clear();
                                        }

                                        // Save tool call request to database
                                        let tool_info = serde_json::json!({
                                            "tool_call_id": tool_call_id,
                                            "name": name,
                                            "arguments": arguments,
                                            "status": if *requires_confirm { "awaiting_confirmation" } else { "running" },
                                            "requires_confirm": requires_confirm,
                                        });
                                        let tool_info_str = serde_json::to_string(&tool_info).unwrap_or_default();
                                        // Persist an assistant message carrying the tool_calls so
                                        // restored history keeps the assistant/tool pairing required
                                        // by the OpenAI protocol (providers reject orphaned tool
                                        // messages with a 400 error). The shape of the "tool_calls"
                                        // array matches ChatCompletionMessageToolCall serialization,
                                        // which storage::message_to_chat_message parses back.
                                        let assistant_tool_info = serde_json::json!({
                                            "tool_calls": [
                                                {
                                                    "id": tool_call_id,
                                                    "function": {
                                                        "name": name,
                                                        "arguments": arguments,
                                                    }
                                                }
                                            ]
                                        });
                                        let assistant_tool_info_str =
                                            serde_json::to_string(&assistant_tool_info).unwrap_or_default();
                                        let db = db_clone.lock().await;
                                        let _ = crate::db::insert_message(
                                            &db,
                                            &sid_clone,
                                            "assistant",
                                            "",
                                            None,
                                            Some(tool_call_id),
                                            Some(&assistant_tool_info_str),
                                            None,
                                        );
                                        let _ = crate::db::insert_message(
                                            &db,
                                            &sid_clone,
                                            "tool",
                                            arguments,
                                            Some(name),
                                            Some(tool_call_id),
                                            Some(&tool_info_str),
                                            None,
                                        );
                                        let _ = crate::db::touch_session(&db, &sid_clone);
                                        drop(db);
                                        let _ = app_handle_clone.emit("agent-event", &event);
                                    }
                                    crate::events::UiEvent::ToolCallResult {
                                        tool_call_id,
                                        content,
                                        is_error,
                                        is_pending,
                                        ..
                                    } => {
                                        // Flush any pending deltas first
                                        flush_deltas!();

                                        // Update tool message with result - merge with existing data
                                        let db = db_clone.lock().await;
                                        // First try to get the existing message to preserve tool_name and arguments
                                        let messages = crate::db::get_messages(&db, &sid_clone).unwrap_or_default();
                                        let existing_tool_info = messages.iter()
                                            .find(|m| m.tool_call_id.as_deref() == Some(tool_call_id))
                                            .and_then(|m| m.tool_info.clone());

                                        let tool_info = if let Some(mut info) = existing_tool_info {
                                            // Merge with existing data
                                            if let serde_json::Value::Object(ref mut map) = info {
                                                // pending 时写 running：异步工具（生图 / 子智能体）这条
                                                // 只是"已提交"。写 success 会让切回会话时又看到假终态，
                                                // 与实时视图自相矛盾，比不修更糟。
                                                map.insert("status".to_string(), if *is_pending { "running".into() } else if *is_error { "error".into() } else { "success".into() });
                                                map.insert("output".to_string(), content.to_string().into());
                                            }
                                            info
                                        } else {
                                            // Fallback to minimal data if no existing info
                                            serde_json::json!({
                                                "tool_call_id": tool_call_id,
                                                "status": if *is_pending { "running" } else if *is_error { "error" } else { "success" },
                                                "output": content,
                                                "name": "",
                                                "arguments": "",
                                                "requires_confirm": false,
                                            })
                                        };
                                        let tool_info_str = serde_json::to_string(&tool_info).unwrap_or_default();
                                        // Also replace the message content with the actual output
                                        // (it was initially the call arguments) so restored history
                                        // carries real tool results.
                                        let _ = crate::db::update_tool_message(
                                            &db,
                                            &sid_clone,
                                            tool_call_id,
                                            content,
                                            &tool_info_str,
                                        );
                                        drop(db);
                                        let _ = app_handle_clone.emit("agent-event", &event);
                                    }
                                    crate::events::UiEvent::TurnComplete { .. } => {
                                        // Flush any pending deltas first
                                        flush_deltas!();

                                        // Save assistant message to database
                                        if !buffer.is_empty() {
                                            let db = db_clone.lock().await;
                                            save_buffer(&db, &buffer, &sid_clone);
                                            buffer.clear();
                                        }
                                        let _ = app_handle_clone.emit("agent-event", &event);
                                    }
                                    _ => {
                                        // Flush any pending deltas first
                                        flush_deltas!();
                                        let _ = app_handle_clone.emit("agent-event", &event);
                                    }
                                }
                            }
                            None => {
                                // Channel closed, flush any remaining deltas
                                flush_deltas!();
                                // Save any remaining buffer
                                if !buffer.is_empty() {
                                    let db = db_clone.lock().await;
                                    save_buffer(&db, &buffer, &sid_clone);
                                }
                                break;
                            }
                        }
                    }

                    // Periodic flush of deltas (both buffers, same cadence)
                    _ = tokio::time::sleep_until(last_delta_send + tokio::time::Duration::from_millis(DELTA_BATCH_MS)), if !delta_buffer.is_empty() || !thinking_buffer.is_empty() => {
                        flush_deltas!();
                    }
                }
            }
            tracing::info!("Event bridge ended for session {}", sid_clone);
        });

        Ok(AgentHandle {
            message_tx,
            status: AgentStatus::Ready,
            turn_cancel,
            context,
        })
    }
}
