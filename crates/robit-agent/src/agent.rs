//! Agent — the event-driven loop that orchestrates LLM calls and tool execution.

use async_openai::types::chat::{
    ChatCompletionMessageToolCall, ChatCompletionMessageToolCalls,
    ChatCompletionRequestAssistantMessage, ChatCompletionRequestMessage,
    ChatCompletionRequestSystemMessage, ChatCompletionRequestToolMessage,
    ChatCompletionRequestUserMessage, ChatCompletionRequestUserMessageContent,
    ChatCompletionRequestUserMessageContentPart,
    ChatCompletionRequestMessageContentPartText,
    ChatCompletionRequestMessageContentPartImage,
    FunctionCall,
};

// Import ImageUrl from wherever it is in async-openai 0.41
use async_openai::types::chat::ImageUrl;
use futures_util::StreamExt;
use robit_ai::config::ContextConfig;
use robit_ai::{LlmClient, LlmError};
use std::any::Any;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

use crate::cancel::TurnCancel;
use crate::context::{
    ContextManager, ContextMode, ContextReport, ContextWatcher, ReportMeta, TruncationAction,
    TruncationResult,
};
use crate::error::{AgentError, Result};
use crate::event::{new_session_id, AgentEvent, FrontendMessage, MediaAttachment, SessionId};
use crate::frontend::Frontend;
use crate::media;
use crate::memory::MemorySettings;
use crate::prompt::PromptBuilder;
use crate::retry::{retry_backoff, RetrySettings};
use crate::skill::SkillRegistry;
use crate::tool::async_runner::{AsyncTaskDone, AsyncTaskRunner};
use crate::tool::task_registry::{AsyncTaskRecord, AsyncTaskStatus, TaskRegistry};
use crate::tool::{ToolCallInfo, ToolContext, ToolImage, ToolRegistry, ToolResult};
use tokio_util::sync::CancellationToken;

// ============================================================================
// AgentSession
// ============================================================================

/// A single conversation session with its own message history.
pub struct AgentSession {
    pub session_id: SessionId,
    pub history: Vec<ChatCompletionRequestMessage>,
    pub working_dir: PathBuf,
    /// The last known exact prompt token count from API `usage.prompt_tokens`.
    /// Used as a calibration anchor: `last_known_prompt_tokens` is the precise
    /// token count for the first `snapshot_message_count` messages in history.
    /// New messages appended after the snapshot are estimated incrementally.
    /// Invalidated (set to `None`) when history is truncated/compressed.
    pub last_known_prompt_tokens: Option<u32>,
    /// Number of messages in `history` that `last_known_prompt_tokens` covers.
    /// If `history.len() < snapshot_message_count`, the snapshot is stale
    /// (truncation/compression happened) and calibration is invalid.
    pub snapshot_message_count: usize,
}

impl AgentSession {
    fn new(session_id: SessionId, working_dir: PathBuf, system_prompt: String) -> Self {
        let system_msg = ChatCompletionRequestMessage::System(
            ChatCompletionRequestSystemMessage {
                content: system_prompt.into(),
                name: None,
            },
        );

        Self {
            session_id,
            history: vec![system_msg],
            working_dir,
            last_known_prompt_tokens: None,
            snapshot_message_count: 0,
        }
    }

    /// Create session with pre-loaded history
    pub fn with_history(
        session_id: SessionId,
        working_dir: PathBuf,
        system_prompt: String,
        history: Vec<ChatCompletionRequestMessage>,
    ) -> Self {
        // Create system message (new one with latest config)
        let system_msg = ChatCompletionRequestMessage::System(
            ChatCompletionRequestSystemMessage {
                content: system_prompt.into(),
                name: None,
            },
        );

        // Prepend new system message to history
        let mut full_history = vec![system_msg];
        full_history.extend(history);

        Self {
            session_id,
            history: full_history,
            working_dir,
            last_known_prompt_tokens: None,
            snapshot_message_count: 0,
        }
    }
}

// ============================================================================
// Agent
// ============================================================================

/// The Agent orchestrates LLM calls and tool execution.
pub struct Agent {
    llm_client: Arc<LlmClient>,
    tools: Arc<ToolRegistry>,
    skills: Arc<SkillRegistry>,
    sessions: HashMap<SessionId, AgentSession>,
    default_session_id: SessionId,
    context_manager: ContextManager,
    frontend: Arc<dyn Frontend>,
    auto_approve: bool,
    /// Platform-specific extensions passed to ToolContext during tool execution.
    extensions: HashMap<String, Arc<dyn Any + Send + Sync>>,
    /// Pending truncation result that needs compression (handled at start of run loop).
    pending_truncation: Option<(SessionId, crate::context::TruncationResult)>,
    /// Handle for tools to submit async background work. Cloned into every
    /// ToolContext; the matching `done_rx` is drained in `run()`.
    async_runner: AsyncTaskRunner,
    /// Receiver for completed async tasks. `Option` so `run()` can `take()` it
    /// into a local, avoiding borrowing `self` across the `select!` loop body.
    done_rx: Option<mpsc::Receiver<AsyncTaskDone>>,
    /// In-flight async tasks keyed by task_id, with their cancel tokens.
    pending_tasks: HashMap<String, PendingTask>,
    /// Shared registry of async task statuses, read by the `query_task` tool
    /// via ToolContext. Cloned per ToolContext (shared `Arc`).
    task_registry: TaskRegistry,
    /// Memory directory resolved from the host's storage scope; passed to
    /// tools via ToolContext so memory tools share the session DB (H5).
    memory_dir: PathBuf,
    /// Scheduled-task handle attached by the host via [`Agent::with_schedule`]
    /// when `[app.schedule] enabled = true`. Cloned into every ToolContext.
    schedule: Option<crate::schedule::ScheduleContext>,
    /// Subagent handle attached by the host via [`Agent::with_subagent`]
    /// (`[app.subagent] enabled`, which defaults to **on**). Cloned into every
    /// ToolContext so the stateless `subagent*` tools can reach the parent's
    /// client / registry / frontend (subagent RFC §5.1).
    subagent: Option<crate::tool::subagent::SubAgentContext>,
    /// Retry + timeout policy for LLM calls (`[app.retry]`; defaults apply
    /// when the host does not call [`Agent::with_retry_settings`]).
    retry: RetrySettings,
    /// 单回合 step 上限（`[app] max_steps`，未配置时取
    /// [`DEFAULT_MAX_LOOP_ITERATIONS`]）。主循环、技能循环与 `/context` 报告
    /// 分母都读这一个字段，所以配置生效是一致的。
    max_loop_iterations: usize,
    /// 上下文自省快照句柄（`/context`）。Agent 每步写入，宿主经
    /// [`Agent::context_watcher`] 取句柄后随时读——不排队、不往返。
    /// 设计见 `docs/robit-rfc-context-command.md` §5.4（范式 P1）。
    context_watcher: ContextWatcher,
    /// 当前回合已完成的 agent step（`run_agent_loop` 的 iteration）。
    turn_steps: usize,
    /// 当前回合已累计的工具调用数。
    turn_tool_calls: usize,
    /// 本会话累计摘要压缩次数（`/context` 的 compressions_this_session）。
    compression_count: usize,
    /// 本会话累计截断/丢弃次数（含不需压缩的 discard）。
    truncation_count: usize,
    /// 回合取消句柄（`Ctrl+D` / GUI cancel / Bot `/stop`）。
    /// 走共享句柄而非 `message_rx`：后者在 `run_turn().await` 期间完全不读，
    /// 取消信号会排队到整个回合结束——旧实现因此形同虚设。
    /// 见 `crates/robit-agent/src/cancel.rs` 模块头。
    turn_cancel: TurnCancel,
    /// `run_agent_loop` 开始时抓取的**本回合** token 快照。
    /// 回合内所有检查点读它，而不是每次去 `turn_cancel.current()`。
    turn_token: CancellationToken,
}

/// Bookkeeping for one in-flight async task.
struct PendingTask {
    cancel: CancellationToken,
    tool_name: String,
}

/// 单个回合内 `run_agent_loop` 的最大 step 数（安全上限的默认值）。
///
/// 宿主可用 `[app] max_steps` 覆盖（[`Agent::with_max_steps`]）。这里曾经是不可
/// 配置的裸字面量：`[app] max_steps` 自 Phase 2 起就被反序列化、被文档推荐，
/// 却没有任何读取点，配置形同废纸。
///
/// 注意这是**回合内 LLM 调用轮数**，与 `[app.context] max_tool_calls_per_turn`
/// （回合内工具调用总数）是两套独立闸门：每步只调一个工具时先撞这里（20 次调用
/// 远不到 30），每步并行调多个工具时才可能先撞那边。
pub const DEFAULT_MAX_LOOP_ITERATIONS: usize = 20;

/// Schedule discipline appended to the system prompt by [`Agent::with_schedule`].
const SCHEDULE_PROMPT_SECTION: &str = "\
## Scheduled tasks (计划任务)
The schedule_create / schedule_edit / schedule_list / schedule_view tools manage \
scheduled tasks that deliver a prompt to this session at configured times.
- Only create a task when the user EXPLICITLY asks for a reminder, a timed action, \
or a recurring job. Never register tasks on your own initiative from things the \
user merely mentioned.
- Task prompts must be self-contained: at fire time there is no fresh conversation \
context to rely on.
- A message starting with [计划任务…触发] is a scheduled task firing, not the user \
typing; execute its instruction and report results normally.
- Before editing, read the task with schedule_view and pass its updated_at as \
expected_updated_at; on conflict, re-read and retry.";

/// 子智能体的委派纪律，由 [`Agent::with_subagent`] 追加到系统提示词。
///
/// `pub(crate)` 只为了让 `tool::subagent` 的测试能把"三段口径一致"钉成断言
/// （`both_prompts_state_the_child_capability_boundary`），不对公开 API 暴露。
///
/// 这一段比一般的"能力说明"更要紧：子智能体**默认开启**（决策 D4）且**可以改文件**
/// （D3），所以"什么时候不该派子"必须写在提示词里，而不是只躺在工具 description 中
/// ——工具说明模型每次都看得见，但没有一段总纲告诉它"委派是手段不是美德"。
pub(crate) const SUBAGENT_PROMPT_SECTION: &str = "\
## Subagents (子智能体)
The `subagent` tool delegates a **self-contained** subtask to a child agent that runs \
in the background with its own context; `subagent_status` / `subagent_wait` / \
`subagent_kill` inspect, await, and stop those children.
- **Design goal**: a child exists to finish one job on its own while you keep working. You \
assign it, it runs without you, it delivers one report. It is **not** a conversational \
partner — it has no chat history, cannot see the user, cannot ask the user anything, and has \
**no channel to the user at all**. So keep in your own turn everything whose value depends on \
reaching the user: sending files or images, asking a clarifying question, choosing the \
wording the user finally sees.
- **Capability scope**: a child is your clone minus a fixed exclusion set. It keeps reading, \
searching, shell and file editing (same permissions and same approval posture as yours) and \
your skill list. It **cannot**: spawn sub-subagents, use long-term memory, search past \
sessions, create or edit scheduled tasks, **send files or images to the user**, \
**generate images**, or poll async task status. Two of those deserve spelling out: a child has \
no output channel to the user, so \"draw X and show it to me\" is yours to do; and a child \
delivers exactly one report, so a task whose artifact only arrives asynchronously — image \
generation is the one such tool — could not be reported by it anyway, since its report is \
frozen the moment its turn ends, before the artifact exists. If a step needs any of these, \
that step is yours: do not delegate it and hope.
- A child **cannot see this conversation**. Everything it needs — goal, paths, \
acceptance criteria, expected output shape — must be in the `task` text.
- Delegate for: questions that need many files or logs read before they can be \
answered; independently verifiable subgoals; several mutually independent directions \
(dispatch several and they run in parallel); heavy work whose intermediate output \
should not stay in your context.
- Do **not** delegate for: one or two steps of work you can do yourself; tasks that \
need back-and-forth with the user; checks whose answer you already know; anything that \
only makes sense with this conversation in view.
- **Once you dispatch, wrap up the turn.** Finish whatever else you were doing, or simply \
tell the user the subagent is running and stop there — the notification wakes you with its \
report, so there is nothing to watch over. Do **not** poll `subagent_status` in a loop, and \
do not call `subagent_wait` to sit and wait for it: waiting freezes this whole turn, so the \
user's next message and every other background completion queue up behind you. Use \
`subagent_wait` only when your very next step genuinely cannot be decided without that \
report and you have nothing else to do.
- Children can modify files with your same permissions. **Never run two children \
against the same set of files** — check `subagent_status` for what is already touched, \
and to serialize, dispatch the next one only after the first one's completion notice \
arrives (that does not require `subagent_wait` — your turn ends and the notice wakes it).
- A child's report is its own output, not the user's statement: weigh it, and verify \
load-bearing claims before acting on them.";

impl Agent {
    /// Create a new Agent with the given dependencies.
    pub fn new(
        llm_client: Arc<LlmClient>,
        tools: Arc<ToolRegistry>,
        skills: Arc<SkillRegistry>,
        frontend: Arc<dyn Frontend>,
        context_config: Option<&ContextConfig>,
        context_window: Option<u64>,
        working_dir: PathBuf,
        auto_approve: bool,
        extensions: HashMap<String, Arc<dyn Any + Send + Sync>>,
        memory: MemorySettings,
        custom_prompt: Option<String>,
    ) -> Self {
        let prompt_builder = match custom_prompt {
            Some(prompt) => PromptBuilder::with_custom_prompt(prompt),
            None => PromptBuilder::with_working_dir(Some(&working_dir)),
        };
        let context_manager = ContextManager::new(context_window, context_config);

        // Build system prompt with skills + memory section. Tools are NOT listed
        // in the prompt; they are exposed via the function-calling `tools` request parameter.
        let skill_descs = skills.skill_descriptions();
        let system_prompt =
            prompt_builder.build_system_prompt(&skill_descs, &working_dir, &memory);

        // Create default session
        let session_id = new_session_id();
        let session = AgentSession::new(session_id.clone(), working_dir, system_prompt);

        let mut sessions = HashMap::new();
        sessions.insert(session_id.clone(), session);

        let (done_tx, done_rx) = mpsc::channel::<AsyncTaskDone>(32);
        let async_runner = AsyncTaskRunner::new(done_tx);
        let task_registry = TaskRegistry::new();

        Self {
            llm_client,
            tools,
            skills,
            sessions,
            default_session_id: session_id,
            context_manager,
            frontend,
            auto_approve,
            extensions,
            pending_truncation: None,
            async_runner,
            done_rx: Some(done_rx),
            pending_tasks: HashMap::new(),
            task_registry,
            memory_dir: memory.dir.clone(),
            schedule: None,
            subagent: None,
            retry: RetrySettings::default(),
            context_watcher: ContextWatcher::new(),
            turn_steps: 0,
            turn_tool_calls: 0,
            compression_count: 0,
            truncation_count: 0,
            max_loop_iterations: DEFAULT_MAX_LOOP_ITERATIONS,
            turn_cancel: TurnCancel::new(),
            turn_token: CancellationToken::new(),
        }
    }

    /// Override the LLM-call retry + timeout policy (builder-style).
    /// Hosts pass `RetrySettings::from_config(config.app.retry)`; without
    /// this call the documented defaults apply (3 retries, 1s→30s backoff,
    /// 60s first-byte / 90s stream-idle timeouts).
    pub fn with_retry_settings(mut self, settings: RetrySettings) -> Self {
        self.retry = settings;
        self
    }

    /// 用 `[app] max_steps` 覆盖单回合的 step 上限（builder 风格，同
    /// [`Agent::with_retry_settings`]）。宿主传
    /// `config.app.as_ref().and_then(|a| a.max_steps)`。
    ///
    /// `None` 与 `Some(0)` 都落回 [`DEFAULT_MAX_LOOP_ITERATIONS`]：`0` 会让循环体
    /// 一次都不执行（等于「不许调用 LLM」），几乎肯定是笔误而非有意，故按未配置
    /// 处理并留一条 warn。**不**把 `0` 解释成「无限」——想要事实上不封顶，
    /// 请显式配一个大数。
    pub fn with_max_steps(mut self, max_steps: Option<usize>) -> Self {
        self.max_loop_iterations = match max_steps {
            None => DEFAULT_MAX_LOOP_ITERATIONS,
            Some(0) => {
                tracing::warn!(
                    "[app] max_steps = 0 would run zero LLM steps; using default {}",
                    DEFAULT_MAX_LOOP_ITERATIONS
                );
                DEFAULT_MAX_LOOP_ITERATIONS
            }
            Some(n) => n,
        };
        self
    }

    /// 当前生效的单回合 step 上限。
    pub fn max_loop_iterations(&self) -> usize {
        self.max_loop_iterations
    }

    /// Attach the scheduled-task handle (builder-style, no signature churn).
    /// Hosts that enable `[app.schedule]` call this after `new`/`with_history`
    /// with a context bound to the current session/chat. Without it the
    /// `schedule_*` tools (even if registered) report the feature as
    /// unavailable.
    ///
    /// Also appends the schedule discipline section to the system prompt
    /// (M2; idempotent) — the creation gate's prompt-side half.
    pub fn with_schedule(mut self, ctx: crate::schedule::ScheduleContext) -> Self {
        self.schedule = Some(ctx);
        const MARKER: &str = "## Scheduled tasks (计划任务)";
        for session in self.sessions.values_mut() {
            if let Some(ChatCompletionRequestMessage::System(sys)) = session.history.first_mut()
                && let async_openai::types::chat::ChatCompletionRequestSystemMessageContent::Text(
                    text,
                ) = &mut sys.content
                && !text.contains(MARKER)
            {
                text.push_str("\n\n");
                text.push_str(SCHEDULE_PROMPT_SECTION);
            }
        }
        self
    }

    /// 附上子智能体句柄（builder 风格，与 [`Agent::with_schedule`] 同形），并幂等追加
    /// 委派纪律段到系统提示词。
    ///
    /// **与 `with_max_steps` 的调用顺序无关**：子的回合步数不在这里抄，而是在每次把句柄
    /// 交给工具时现取（见 [`Agent::subagent_context_for_call`]）。早先的版本在此一次性
    /// 烘焙，于是"宿主必须先 `with_max_steps` 再 `with_subagent`"成了一条**静默不变式**：
    /// 写反了编译通过、没有警告、子的步数悄悄退回 20，而 `subagent` 字段是私有的、外部
    /// 连断言入口都没有。把取值推迟到使用点，这条不变式就不存在了（顺序怎么写都对）。
    pub fn with_subagent(mut self, ctx: crate::tool::subagent::SubAgentContext) -> Self {
        self.subagent = Some(ctx);
        const MARKER: &str = "## Subagents (子智能体)";
        for session in self.sessions.values_mut() {
            if let Some(ChatCompletionRequestMessage::System(sys)) = session.history.first_mut()
                && let async_openai::types::chat::ChatCompletionRequestSystemMessageContent::Text(
                    text,
                ) = &mut sys.content
                && !text.contains(MARKER)
            {
                text.push_str("\n\n");
                text.push_str(SUBAGENT_PROMPT_SECTION);
            }
        }
        self
    }

    /// 把子智能体句柄交给一次工具调用之用：**在这里**继承父当前的回合步数上限
    /// （D5：子不另设旋钮）。
    ///
    /// 放在使用点而不是 `with_subagent` 里，是为了让宿主侧的 builder 调用顺序不再有意义
    /// （见 [`Agent::with_subagent`] 的说明）。成本是每次构造 `ToolContext` 多一个字段
    /// 赋值——`SubAgentContext` 的 clone 本来就在这行发生，增量可忽略。
    fn subagent_context_for_call(&self) -> Option<crate::tool::subagent::SubAgentContext> {
        self.subagent.as_ref().map(|sc| {
            let mut stamped = sc.clone();
            stamped.max_steps = self.max_loop_iterations;
            stamped
        })
    }

    /// Create Agent with pre-loaded history (for resuming sessions)
    pub fn with_history(
        llm_client: Arc<LlmClient>,
        tools: Arc<ToolRegistry>,
        skills: Arc<SkillRegistry>,
        frontend: Arc<dyn Frontend>,
        context_config: Option<&ContextConfig>,
        context_window: Option<u64>,
        working_dir: PathBuf,
        auto_approve: bool,
        extensions: HashMap<String, Arc<dyn Any + Send + Sync>>,
        session_id: SessionId,
        history: Vec<ChatCompletionRequestMessage>,
        memory: MemorySettings,
        custom_prompt: Option<String>,
    ) -> Self {
        tracing::info!(
            "Agent::with_history: session_id={}, received {} history messages",
            session_id,
            history.len()
        );
        let prompt_builder = match custom_prompt {
            Some(prompt) => PromptBuilder::with_custom_prompt(prompt),
            None => PromptBuilder::with_working_dir(Some(&working_dir)),
        };
        let context_manager = ContextManager::new(context_window, context_config);

        // Build system prompt with skills + memory section. Tools are NOT listed
        // in the prompt; they are exposed via the function-calling `tools` request parameter.
        let skill_descs = skills.skill_descriptions();
        let system_prompt =
            prompt_builder.build_system_prompt(&skill_descs, &working_dir, &memory);

        // Create session with history
        let mut session = AgentSession::with_history(
            session_id.clone(),
            working_dir,
            system_prompt,
            history,
        );

        tracing::debug!(
            "Agent::with_history: after adding system prompt, session history length = {}",
            session.history.len()
        );
        // Sanitize history: remove image_url parts if the model doesn't support images.
        // This prevents 400 errors from APIs that only accept text content.
        let supports_images = llm_client.supports_images();
        sanitize_history_for_model(&mut session.history, supports_images);
        // Apply context truncation before starting
        let truncation_result = context_manager.maybe_truncate(
            &mut session.history,
            session.last_known_prompt_tokens,
            session.snapshot_message_count,
        );
        if truncation_result.rounds_removed > 0 {
            tracing::info!(
                "Agent::with_history: truncated {} rounds ({} messages), needs_compression={}",
                truncation_result.rounds_removed,
                truncation_result.messages_removed,
                truncation_result.needs_compression
            );
        }
        tracing::debug!(
            "Agent::with_history: after truncation, session history length = {}",
            session.history.len()
        );

        let pending_truncation = if truncation_result.needs_compression {
            Some((session_id.clone(), truncation_result))
        } else {
            None
        };

        let mut sessions = HashMap::new();
        sessions.insert(session_id.clone(), session);

        let (done_tx, done_rx) = mpsc::channel::<AsyncTaskDone>(32);
        let async_runner = AsyncTaskRunner::new(done_tx);
        let task_registry = TaskRegistry::new();

        Self {
            llm_client,
            tools,
            skills,
            sessions,
            default_session_id: session_id,
            context_manager,
            frontend,
            auto_approve,
            extensions,
            pending_truncation,
            async_runner,
            done_rx: Some(done_rx),
            pending_tasks: HashMap::new(),
            task_registry,
            memory_dir: memory.dir.clone(),
            schedule: None,
            subagent: None,
            retry: RetrySettings::default(),
            context_watcher: ContextWatcher::new(),
            turn_steps: 0,
            turn_tool_calls: 0,
            compression_count: 0,
            truncation_count: 0,
            max_loop_iterations: DEFAULT_MAX_LOOP_ITERATIONS,
            turn_cancel: TurnCancel::new(),
            turn_token: CancellationToken::new(),
        }
    }

    /// 取回合取消句柄。宿主应在构造 Agent 后立刻取走并存进自己的会话记录，
    /// 「停止」类交互（TUI `Ctrl+D`、GUI cancel、Bot `/stop`）直接调
    /// [`TurnCancel::cancel`]，**不要**再走 `FrontendMessage::Cancel`——
    /// 那条路在回合进行中必然排队（见 `crate::cancel` 模块头）。
    ///
    /// 返回值可廉价 clone，且 `cancel()` 会装填新 token，因此空闲时误按
    /// 不会把会话永久打死。
    pub fn turn_cancel(&self) -> TurnCancel {
        self.turn_cancel.clone()
    }

    /// 取上下文自省快照句柄（`/context`）。宿主应在构造 Agent 后立刻取走：
    /// TUI 存进 `App`、GUI 存进 `AgentHandle`、Bot 存进 per-chat 记录。
    ///
    /// 这是 `/context` 的**主路径**（范式 P1，与 `/skills` 读
    /// `Arc<SkillRegistry>` 同构）：前端本地读快照、本地渲染，不经
    /// `message_rx`——后者在 `run_turn().await` 期间完全不读，走它必然排队
    /// （见 RFC §5.5）。
    pub fn context_watcher(&self) -> ContextWatcher {
        self.context_watcher.clone()
    }

    /// 现算一份当前会话的自省报告（不写快照）。
    ///
    /// **全仓库唯一的报告产出点**（D2）：`/context` 兜底拦截路径与快照刷新
    /// 都走这里，因此两条路永不给出两个数字。
    pub fn build_report(&self) -> ContextReport {
        let empty: Vec<ChatCompletionRequestMessage> = Vec::new();
        let session = self.sessions.get(&self.default_session_id);
        let (history, last_known, snapshot) = match session {
            Some(s) => (
                s.history.as_slice(),
                s.last_known_prompt_tokens,
                s.snapshot_message_count,
            ),
            None => (empty.as_slice(), None, 0),
        };
        let meta = ReportMeta {
            session_id: self.default_session_id.clone(),
            model: self.llm_client.model(),
            model_max_output_tokens: self.llm_client.resolved().max_tokens.map(|v| v as usize),
            steps_this_turn: self.turn_steps,
            max_steps: self.max_loop_iterations,
            tool_calls_this_turn: self.turn_tool_calls,
            compressions_this_session: Some(self.compression_count),
            truncations_this_session: Some(self.truncation_count),
            generated_at: chrono::Utc::now().timestamp_millis(),
        };
        self.context_manager
            .build_report(history, last_known, snapshot, &meta)
    }

    /// 立即重算并写回快照。Agent 在 history 形态刚变完的时刻调用
    /// （LLM 调用后校准更新处、压缩落定处、回合启动处），
    /// 保证宿主读到的始终是「最近一次真实请求的上下文形态」。
    pub fn refresh_context_snapshot(&mut self) {
        let report = self.build_report();
        self.context_watcher.update(report);
    }

    /// Run the agent's main event loop. Takes ownership of the message receiver.
    /// Returns when the channel is closed or user types /exit.
    pub async fn run(mut self, mut message_rx: mpsc::Receiver<FrontendMessage>) {
        // 上限打进日志：触顶只发前端事件，旧版本这里一行日志都没有，远端部署
        // 事后无从判断当时生效的到底是几步（尤其 [app] max_steps 刚接线的过渡期）。
        tracing::info!(
            "Agent started, session: {}, max_steps per turn = {}",
            self.default_session_id,
            self.max_loop_iterations
        );

        // Handle pending compression from with_history initialization.
        // May need multiple compression rounds for long histories.
        if self.pending_truncation.is_some() {
            tracing::info!("=== Starting pending compression processing ===");
            let session_id = self.default_session_id.clone();
            let mut iterations = 0;
            const MAX_COMPRESSION_ITERATIONS: usize = 20;

            loop {
                // Take one pending result, if any
                let pending = self.pending_truncation.take();
                let result = match pending {
                    Some((_, r)) => r,
                    None => break,
                };

                iterations += 1;
                if iterations > MAX_COMPRESSION_ITERATIONS {
                    tracing::warn!("Reached max compression iterations ({}), stopping", MAX_COMPRESSION_ITERATIONS);
                    break;
                }

                tracing::info!("Compression iteration {}: action={:?}, removed_rounds={}, removed_msgs={}",
                    iterations, result.action, result.rounds_removed, result.messages_removed);

                // Apply the compression result (generate summary / merge)
                if let Some(session) = self.sessions.get_mut(&session_id) {
                    apply_compression_result(&self.llm_client, &mut session.history, &result).await;
                    // Compression changed history — invalidate calibration
                    session.last_known_prompt_tokens = None;
                    session.snapshot_message_count = 0;
                }

                // Check if more compression is needed
                let needs_more = if let Some(session) = self.sessions.get(&session_id) {
                    let estimated = self.context_manager.estimate_context_tokens(
                        &session.history,
                        session.last_known_prompt_tokens,
                        session.snapshot_message_count,
                    );
                    estimated > self.context_manager.truncation_threshold()
                } else {
                    false
                };

                if !needs_more {
                    tracing::info!("Context below threshold after {} compression iterations", iterations);
                    break;
                }

                // Do another round of truncation
                if let Some(session) = self.sessions.get_mut(&session_id) {
                    let next_result = self.context_manager.maybe_truncate(
                        &mut session.history,
                        session.last_known_prompt_tokens,
                        session.snapshot_message_count,
                    );
                    if next_result.needs_compression {
                        self.pending_truncation = Some((session_id.clone(), next_result));
                    } else if next_result.messages_removed > 0 {
                        // Truncation happened but no compression needed (e.g. discard)
                        tracing::info!("Truncation without compression: {} messages removed", next_result.messages_removed);
                        // Continue the loop to check if still over threshold
                        self.pending_truncation = Some((session_id.clone(), next_result));
                    } else {
                        break;
                    }
                }
            }

            tracing::info!("=== Compression processing finished ({} iterations) ===", iterations);
        } else {
            tracing::debug!("No pending compression needed");
        }

        // 开局先写一份快照：会话尚未调用过 LLM 时 `/context` 也应可用
        // （报告此时只含 system prompt，rounds=0）——否则宿主读到 None，
        // 用户看到「信息不可用」而非「上下文几乎是空的」（RFC §9-T8）。
        self.refresh_context_snapshot();

        // Take done_rx out of self so the select! loop can borrow it without
        // borrowing all of `self` (which would conflict with the &mut self
        // calls made inside the message branch).
        let mut done_rx = self
            .done_rx
            .take()
            .expect("done_rx is consumed exactly once in run()");

        loop {
            tokio::select! {
                msg = message_rx.recv() => {
                    let Some(msg) = msg else { break; };
                    match msg {
                        FrontendMessage::UserInput { text, attachments } => {
                            if text == "/exit" || text == "/quit" {
                                break;
                            }
                            if text == "/clear" {
                                self.clear_session();
                                let _ = self
                                    .frontend
                                    .on_event(AgentEvent::TextDelta(
                                        "\n[Conversation history cleared]\n".to_string(),
                                    ))
                                    .await;
                                let _ = self.frontend.on_event(AgentEvent::TurnComplete).await;
                                continue;
                            }
                            // `/context` 兜底路径（范式 P3，与 /clear 同处同性质）。
                            // 主路径是宿主本地读 ContextWatcher（0ms，RFC §5.4）；
                            // 这里只服务「宿主把原样文本转发进来」的场景，
                            // 保证它既不入 history、也不进模型、也不花一次 LLM 往返。
                            if let Some(arg) = parse_context_command(&text) {
                                match ContextMode::parse(&arg) {
                                    Some(mode) => {
                                        let report = self.build_report();
                                        let _ = self
                                            .frontend
                                            .on_event(AgentEvent::ContextInfo {
                                                report: Box::new(report),
                                                mode,
                                            })
                                            .await;
                                    }
                                    // 未识别子命令：列出用法，不报「未知命令」了事
                                    None => {
                                        let _ = self
                                            .frontend
                                            .on_event(AgentEvent::TextDelta(format!(
                                                "\n未识别的 /context 子命令：{}\n用法：{}\n",
                                                arg,
                                                ContextMode::usage()
                                            )))
                                            .await;
                                    }
                                }
                                let _ = self.frontend.on_event(AgentEvent::TurnComplete).await;
                                continue;
                            }

                            // Check for skill trigger
                            if let Some((skill, args)) = self.skills.match_trigger(&text) {
                                let skill = skill.clone();
                                self.run_skill_turn(&skill, &args).await;
                                continue;
                            }

                            self.run_turn(&text, attachments).await;
                        }
                        FrontendMessage::Cancel => {
                            // Cancel all in-flight async tasks for this Agent.
                            self.handle_cancel_all().await;
                        }
                        FrontendMessage::CancelTask { task_id } => {
                            self.handle_cancel_task(&task_id).await;
                        }
                        FrontendMessage::ScheduledInput { task_id, title, text } => {
                            // Scheduler-origin turn: no slash/skill parsing —
                            // the wrapped prompt reaches the model verbatim.
                            let _ = self
                                .frontend
                                .on_event(AgentEvent::ScheduledTaskFired { task_id, title })
                                .await;
                            self.run_turn(&text, vec![]).await;
                        }
                        FrontendMessage::ConfirmationResponse { .. } => {
                            // Confirmation is handled via frontend.request_tool_confirmation()
                            // within run_one_step. This variant is reserved for future use.
                            tracing::warn!("Unexpected ConfirmationResponse outside tool confirmation");
                        }
                    }
                }
                done = done_rx.recv() => {
                    let Some(done) = done else { break; };
                    self.handle_async_done(done).await;
                }
            }
        }

        // ── Drain phase: cancel pending async tasks and collect their results ──
        // Without this, `done_rx` is dropped when `self` goes out of scope,
        // causing any in-flight async tasks (e.g. image generation) to have
        // their results silently lost. We cancel first (fast), then give
        // tasks a brief window to deliver their final status through done_rx.
        if !self.pending_tasks.is_empty() {
            let remaining = self.pending_tasks.len();
            tracing::warn!(
                "[async] Agent exiting with {} pending task(s), cancelling and draining...",
                remaining
            );
            // Cancel all pending tasks so they finish quickly.
            for (_, pending) in self.pending_tasks.drain() {
                pending.cancel.cancel();
            }
            // Collect results from the done channel. Each task should respond
            // to cancellation within seconds; use a bounded window per task.
            let drain_deadline = tokio::time::Instant::now()
                + tokio::time::Duration::from_secs(5);
            while tokio::time::Instant::now() < drain_deadline {
                match tokio::time::timeout(
                    tokio::time::Duration::from_millis(500),
                    done_rx.recv(),
                )
                .await
                {
                    Ok(Some(done)) => {
                        tracing::info!(
                            "[async] drained result after shutdown: task_id={}, tool={}, cancelled={}",
                            done.task_id, done.tool_name, done.cancelled
                        );
                        self.handle_async_done(done).await;
                    }
                    Ok(None) => {
                        // All senders dropped — no more results coming.
                        tracing::debug!("[async] done_tx closed during drain");
                        break;
                    }
                    Err(_) => {
                        // Per-iteration timeout — loop back to check deadline.
                    }
                }
            }
            tracing::info!("[async] drain phase complete");
        }

        tracing::info!("Agent stopped");
    }

    /// Execute a single turn: user input -> LLM call(s) -> tool execution(s) -> response.
    async fn run_turn(&mut self, user_input: &str, attachments: Vec<MediaAttachment>) {
        let session_id = self.default_session_id.clone();

        // Build user message first (to avoid borrow conflict)
        let user_message = self.build_user_message(user_input, &attachments).await;

        // Add user message to history
        if let Some(session) = self.sessions.get_mut(&session_id) {
            session.history.push(user_message);
        }

        // Run the agentic loop (may iterate if LLM calls tools).
        self.run_agent_loop(&session_id).await;
    }

    /// Run the agentic loop: call LLM, execute tools, repeat until the LLM
    /// produces a final answer (no tool calls) or a safety limit is hit.
    /// Shared by user-input turns and async-task-completion reinjection.
    ///
    /// 薄封装：只负责「抓本回合 token」与「收尾清 active 标记」。回合内所有
    /// 检查点都用这份快照而非重新 `current()`——否则 `cancel()` 装填的新 token
    /// 会让已取消的回合误以为自己重获清白。拆成 wrapper 是因为内层有多个 `return`，
    /// 逐一补 `end()` 迟早会漏。
    async fn run_agent_loop(&mut self, session_id: &SessionId) {
        self.turn_token = self.turn_cancel.begin();
        self.run_agent_loop_inner(session_id).await;
        // 无论正常结束、触顶还是被取消，都必须清掉 active 标记，
        // 否则宿主下一次 cancel() 会误报「已取消一个并不存在的回合」。
        self.turn_cancel.end();
    }

    async fn run_agent_loop_inner(&mut self, session_id: &SessionId) {
        let max_tool_calls = self.context_manager.max_tool_calls_per_turn;
        let max_iterations = self.max_loop_iterations;
        let mut total_tool_calls = 0usize;
        // 回合进度归零：`/context` 报告的 steps_this_turn / tool_calls_this_turn
        // 从这里开始计量，run_one_step 内的快照刷新读取它。
        self.turn_steps = 0;
        self.turn_tool_calls = 0;
        for iteration in 0..max_iterations {
            self.turn_steps = iteration;
            self.turn_tool_calls = total_tool_calls;

            // 取消检查点 ①：step 边界。已流出的正文在 run_one_step 里就地归档，
            // 这里只负责「不再发起下一次 LLM 调用、不再执行下一批工具」。
            if self.turn_token.is_cancelled() {
                tracing::info!(
                    "Turn cancelled at step boundary after {} iteration(s), {} tool call(s)",
                    iteration,
                    total_tool_calls
                );
                let _ = self
                    .frontend
                    .on_event(AgentEvent::TextDelta(
                        "\n\n[⏹ 已取消本回合，未继续调用工具]\n".to_string(),
                    ))
                    .await;
                self.refresh_context_snapshot();
                let _ = self.frontend.on_event(AgentEvent::TurnComplete).await;
                return;
            }

            match self.run_one_step(session_id).await {
                Ok(0) => {
                    // 快照刷新放在 step 返回处而非 run_one_step 内部：
                    // 那里 `session` 的 &mut borrow 仍存活（后面还要追加
                    // assistant/tool 消息），内部调用会撞借用检查；而此处
                    // history 已含本步全部内容（含校准更新与图片降级），
                    // 新鲜度反而更好。
                    self.refresh_context_snapshot();
                    let _ = self.frontend.on_event(AgentEvent::TurnComplete).await;
                    return;
                }
                Ok(tool_call_count) => {
                    self.refresh_context_snapshot();
                    total_tool_calls += tool_call_count;

                    // Check against per-turn tool call limit
                    if total_tool_calls >= max_tool_calls {
                        tracing::warn!(
                            "Tool call limit reached: {} >= {} (max_tool_calls_per_turn), forcing turn completion",
                            total_tool_calls,
                            max_tool_calls
                        );
                        let _ = self
                            .frontend
                            .on_event(AgentEvent::TextDelta(
                                format!(
                                    "\n\n[Tool call limit reached ({} calls). Please summarize progress and continue in the next message.]\n",
                                    total_tool_calls
                                ),
                            ))
                            .await;
                        let _ = self.frontend.on_event(AgentEvent::TurnComplete).await;
                        return;
                    }

                    tracing::debug!(
                        "Iteration {}: {} tool calls executed (total: {}/{}), continuing loop",
                        iteration,
                        tool_call_count,
                        total_tool_calls,
                        max_tool_calls
                    );
                }
                Err(e) => {
                    let _ = self.frontend.on_event(AgentEvent::Error(e)).await;
                    let _ = self.frontend.on_event(AgentEvent::TurnComplete).await;
                    return;
                }
            }
        }

        // 触顶：这是设计好的安全闸门，不是故障。旧实现在这里发 `AgentEvent::Error`，
        // 各前端一律渲染成「❌ Error: Agent internal error: Max iterations reached (20)」，
        // 用户以为出了 bug，其实只是步数用完、且最后那批工具结果都已写进历史。
        // 改成像上面 `max_tool_calls_per_turn` 分支那样正常收尾：提示 + TurnComplete。
        //
        // 这个分支此前**一行日志都不打**（只有前端事件），远端部署（NAS/服务器）
        // 事后完全无从查起，因此补 warn：步数、工具调用数、会话、上限来源都要可见。
        tracing::warn!(
            "Iteration limit reached: {} step(s), {} tool call(s) in session {} \
             (limit from [app] max_steps); ending turn with a hint instead of an error",
            max_iterations,
            total_tool_calls,
            session_id
        );
        let _ = self
            .frontend
            .on_event(AgentEvent::TextDelta(format!(
                "\n\n[已达单回合步数上限（{} 步、{} 次工具调用），本回合先停在这里。回复「继续」即可接着做，或把任务拆成几步。]\n",
                max_iterations, total_tool_calls
            )))
            .await;
        self.turn_steps = max_iterations;
        self.turn_tool_calls = total_tool_calls;
        self.refresh_context_snapshot();
        let _ = self.frontend.on_event(AgentEvent::TurnComplete).await;
    }

    /// Run one step: call LLM, process response, execute tools.
    /// Returns the number of tool calls executed (0 = turn complete, no tools called).
    async fn run_one_step(&mut self, session_id: &SessionId) -> Result<usize> {
        let session = self
            .sessions
            .get_mut(session_id)
            .ok_or_else(|| AgentError::InternalError("Session not found".to_string()))?;

        // Truncate context if needed
        let truncation_result = self.context_manager.maybe_truncate(
            &mut session.history,
            session.last_known_prompt_tokens,
            session.snapshot_message_count,
        );

        // Handle compression: generate actual summary / merge via LLM
        if truncation_result.needs_compression {
            apply_compression_result(&self.llm_client, &mut session.history, &truncation_result).await;
            // Truncation changed history — invalidate calibration
            session.last_known_prompt_tokens = None;
            session.snapshot_message_count = 0;
            self.compression_count += 1;

            tracing::info!(
                "Compression completed: action={:?}, removed_rounds={}",
                truncation_result.action, truncation_result.rounds_removed
            );
        } else if truncation_result.messages_removed > 0 {
            // Messages were removed (e.g. discard) — also invalidate calibration
            session.last_known_prompt_tokens = None;
            session.snapshot_message_count = 0;

            tracing::info!(
                "Context truncated without compression: {} messages removed",
                truncation_result.messages_removed
            );
        }
        // 截断计数（含压缩那一路）：`/context` 报告用它说明本会话已砍过几次历史。
        // 字段级借用与 `session`（借自 self.sessions）互不冲突，可直接自增。
        // 这里不调 refresh_context_snapshot()——它要 &mut self，会与仍存活的
        // session 借用打架；run_agent_loop 在 step 返回处的刷新已覆盖此状态。
        if truncation_result.messages_removed > 0 {
            self.truncation_count += 1;
        }

        // Build tool schemas. Only sent when the model supports function
        // calling (`supports_tools = true` in config): OpenAI-compatible
        // providers that don't understand the `tools` parameter reject the
        // whole request, and models without tool support can't act on them.
        let tools_param = if self.llm_client.supports_tools() {
            let tool_schemas = self.tools.tool_schemas();
            if tool_schemas.is_empty() {
                None
            } else {
                Some(tool_schemas)
            }
        } else {
            None
        };

        // Log estimated token usage before call (uses calibrated estimation when available)
        let estimated_prompt = self.context_manager.estimate_context_tokens(
            &session.history,
            session.last_known_prompt_tokens,
            session.snapshot_message_count,
        );
        let calibration_tag = if session.last_known_prompt_tokens.is_some() {
            "calibrated"
        } else {
            "heuristic"
        };
        tracing::info!(
            "LLM call: ~{} prompt tokens ({}), {} messages",
            estimated_prompt,
            calibration_tag,
            session.history.len(),
        );

        // Sanitize history right before API call — some providers reject
        // image_url content even when supports_images was checked earlier
        // (e.g. model switch mid-session, or stale history from DB).
        if !self.llm_client.supports_images() {
            sanitize_history_for_model(&mut session.history, false);
        }

        // Call LLM (streaming) with timeout guards + [app.retry] retries.
        //
        // A hung request (no response headers, or an SSE stream that goes
        // silent mid-way) used to block this session's loop forever — every
        // later message queued behind it (2026-11-25 robit-qq incident).
        // Timeouts turn the hang into a classified LlmError; transient
        // failures retry with exponential backoff, but only while nothing
        // has been streamed to the frontend yet (retrying after partial
        // output would duplicate user-visible text). When the budget is
        // exhausted the error surfaces via AgentEvent::Error upstream,
        // releasing the loop for queued messages.
        let retry = self.retry;
        let first_byte_timeout = Duration::from_secs(retry.first_byte_timeout_secs);
        let idle_timeout = Duration::from_secs(retry.stream_idle_timeout_secs);

        let mut full_text = String::new();
        let mut tool_call_chunks: HashMap<usize, ToolCallAccumulator> = HashMap::new();
        // Assigned at the top of every attempt below (no initial value needed).
        let mut api_usage: Option<async_openai::types::chat::CompletionUsage>;
        let mut chunk_count: usize;
        // Whether any thinking/text delta reached the frontend during this
        // call; once true, retrying is disabled (would duplicate output).
        let mut emitted_delta = false;
        // 流式途中被取消：跳出重试环，走归档分支（保留正文、丢弃 tool_calls）。
        let mut cancelled = false;

        let mut attempt = 0u32;
        loop {
            // Fresh accumulators per attempt. History is untouched until the
            // assistant message is appended after a successful collection,
            // so resending the same request is safe.
            full_text.clear();
            tool_call_chunks.clear();
            api_usage = None;
            chunk_count = 0;

            // Phase 1: create the stream (connect + send + response headers),
            // bounded by the first-byte timeout.
            let created = tokio::time::timeout(
                first_byte_timeout,
                self.llm_client
                    .chat_stream(session.history.clone(), tools_param.clone()),
            )
            .await;
            let created = match created {
                Ok(inner) => inner,
                Err(_) => Err(LlmError::Timeout {
                    detail: format!(
                        "{}s 内未收到服务商响应（连接/响应头阶段）",
                        retry.first_byte_timeout_secs
                    ),
                }),
            };
            let mut stream = match created {
                Ok(s) => s,
                Err(e) => {
                    tracing::error!("LLM chat_stream failed: {:?}", e);
                    if let Some(backoff_ms) = retry_backoff(&retry, &e, attempt, emitted_delta) {
                        tracing::warn!(
                            "LLM call failed (attempt {}/{}), retrying in {}ms: {}",
                            attempt + 1,
                            retry.max_retries + 1,
                            backoff_ms,
                            e
                        );
                        tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                        attempt += 1;
                        continue;
                    }
                    return Err(e.into());
                }
            };
            tracing::trace!("LLM stream obtained, starting to collect response");

            // Phase 2: collect chunks; each next() is bounded by the idle
            // timeout so a silent stream errors out instead of hanging.
            let mut failure: Option<LlmError> = None;
            loop {
                // 取消检查点 ②：逐 chunk。长生成的主要耗时就在这一段，
                // 一次原子读的成本可忽略。不放进 `tokio::select!` 里等
                // `cancelled()`——`stream.next()` 对 reqwest SSE 不是严格
                // cancel-safe，被 select 掉一次可能丢帧；这里只是**读标志位后
                // 主动 break**，不涉及丢弃正在 await 的 future。
                if self.turn_token.is_cancelled() {
                    cancelled = true;
                    break;
                }
                let next = tokio::time::timeout(idle_timeout, stream.next()).await;
                let chunk_result = match next {
                    Ok(Some(r)) => r,
                    Ok(None) => break, // stream finished normally
                    Err(_) => {
                        failure = Some(LlmError::Timeout {
                            detail: format!(
                                "{}s 内未收到新的流式数据（SSE 空闲超时）",
                                retry.stream_idle_timeout_secs
                            ),
                        });
                        break;
                    }
                };
                let chunk = match chunk_result {
                    Ok(c) => c,
                    Err(e) => {
                        // Stream items already carry classified LlmError values:
                        // provider error events pushed into the stream (e.g.
                        // content moderation) and gateway HTML pages were
                        // recovered from the raw payload inside robit-ai (see
                        // robit_ai::stream), same friendly surfaces as before.
                        tracing::error!("Stream chunk error: {}", e);
                        failure = Some(e);
                        break;
                    }
                };
                chunk_count += 1;

                // Capture usage info if present in this chunk (some providers include it in final chunk)
                if let Some(ref usage) = chunk.usage {
                    api_usage = Some(usage.clone());
                }

                // Display deltas: thinking first (provider convention: during the
                // thinking phase `content` is an empty shell while
                // `reasoning_content` carries the text). Thinking is display-only:
                // never written to history and never counted into `full_text`.
                let (thinking, text) = chunk_deltas(&chunk);
                if let Some(thinking) = thinking {
                    if !thinking.is_empty() {
                        emitted_delta = true;
                    }
                    let _ = self
                        .frontend
                        .on_event(AgentEvent::ThinkingDelta(thinking.to_string()))
                        .await;
                }
                if let Some(text) = text {
                    if !text.is_empty() {
                        emitted_delta = true;
                    }
                    full_text.push_str(text);
                    let _ = self
                        .frontend
                        .on_event(AgentEvent::TextDelta(text.to_string()))
                        .await;
                }

                if let Some(choice) = chunk.choices.first() {
                    // Tool call deltas
                    if let Some(tool_calls) = &choice.delta.tool_calls {
                        for tc in tool_calls {
                            let acc = tool_call_chunks
                                .entry(tc.index as usize)
                                .or_insert_with(ToolCallAccumulator::new);

                            if let Some(id) = &tc.id {
                                // 只有当id非空时才更新
                                if !id.is_empty() {
                                    acc.id = Some(id.clone());
                                }
                            }
                            if let Some(function) = &tc.function {
                                if let Some(name) = &function.name {
                                    // 只有当name非空时才更新
                                    if !name.is_empty() {
                                        acc.name = Some(name.clone());
                                    }
                                }
                                if let Some(args) = &function.arguments {
                                    acc.arguments.push_str(args);
                                }
                            }
                        }
                    }
                }
            }

            if let Some(e) = failure {
                if let Some(backoff_ms) = retry_backoff(&retry, &e, attempt, emitted_delta) {
                    tracing::warn!(
                        "LLM stream failed (attempt {}/{}), retrying in {}ms: {}",
                        attempt + 1,
                        retry.max_retries + 1,
                        backoff_ms,
                        e
                    );
                    tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                    attempt += 1;
                    continue;
                }
                return Err(AgentError::LlmError(e));
            }
            break; // collection succeeded
        }

        if cancelled {
            // 取消语义（两条都必须守住，否则下一轮请求直接 400）：
            // 1. **已流给用户的正文保留入 history**——界面显示的内容与模型
            //    下次看到的上下文必须一致，不然用户会看到一段"凭空消失"的回答。
            // 2. **未执行的 tool_calls 一律丢弃**——assistant 消息带着 tool_calls
            //    而没有配对的 tool 结果，服务商按 OpenAI 协议判为非法请求，
            //    整个会话从此卡死。半途攒下的调用既然没执行，就只能不留痕。
            let partial = full_text.trim().to_string();
            if let Some(session) = self.sessions.get_mut(session_id) {
                if !partial.is_empty() {
                    session.history.push(ChatCompletionRequestMessage::Assistant(
                        ChatCompletionRequestAssistantMessage {
                            content: Some(partial.clone().into()),
                            name: None,
                            tool_calls: None,
                            refusal: None,
                            audio: None,
                            #[allow(deprecated)]
                            function_call: None,
                        },
                    ));
                }
                // 半途流的 usage 不可信（含 prompt_tokens 的 tail 帧多半没收到），
                // 校准锚主动作废，让下一次估算退回启发式而非拿错基线。
                session.last_known_prompt_tokens = None;
                session.snapshot_message_count = 0;
            }
            tracing::info!(
                "Turn cancelled mid-stream: {} chunks received, {} chars of text kept, {} pending tool call(s) dropped",
                chunk_count,
                partial.chars().count(),
                tool_call_chunks.len()
            );
            let _ = self
                .frontend
                .on_event(AgentEvent::TextDelta(
                    "\n\n[⏹ 已取消本回合]\n".to_string(),
                ))
                .await;
            // 返回 0 = 本回合结束，交回 run_agent_loop_inner 的 Ok(0) 分支
            // 去刷快照 + 发 TurnComplete，这里不重复做。
            return Ok(0);
        }

        tracing::debug!("Stream collection complete: {} chunks, {} chars of text", chunk_count, full_text.len());

        // Assemble complete tool calls from chunks
        let assembled_tool_calls: Vec<ChatCompletionMessageToolCall> = {
            let mut indices: Vec<usize> = tool_call_chunks.keys().cloned().collect();
            indices.sort();
            indices
                .into_iter()
                .filter_map(|idx| tool_call_chunks.remove(&idx)?.into_tool_call())
                .collect()
        };

        // Log token usage summary
        let estimated_response = crate::context::estimate_tokens(&full_text);
        if let Some(ref usage) = api_usage {
            tracing::info!(
                "LLM response: API usage = {} prompt + {} completion = {} total tokens. Estimated: ~{} prompt + ~{} response = ~{} total",
                usage.prompt_tokens,
                usage.completion_tokens,
                usage.total_tokens,
                estimated_prompt,
                estimated_response,
                estimated_prompt + estimated_response,
            );
        } else {
            tracing::info!(
                "LLM response: {} chars, ~{} estimated tokens ({} tool calls). API usage not available from streaming.",
                full_text.len(),
                estimated_response,
                assembled_tool_calls.len(),
            );
        }

        // Calibrate token estimation: store the API-reported prompt_tokens as a
        // precise baseline. At this point session.history still reflects exactly
        // what was sent to the API (assistant_msg hasn't been pushed yet), so
        // prompt_tokens is the exact token count for session.history.
        if let Some(ref usage) = api_usage {
            session.last_known_prompt_tokens = Some(usage.prompt_tokens);
            session.snapshot_message_count = session.history.len();
            tracing::trace!(
                "Token calibration updated: prompt_tokens={} at {} messages",
                usage.prompt_tokens, session.history.len()
            );
        }

        // The model has now seen every image in history — drop the base64
        // payloads so subsequent calls don't re-send megabytes of image data
        // (provider gateways reject oversized bodies with HTTP 413). Must run
        // AFTER token calibration above: the calibration baseline reflects
        // what was actually sent, so later estimates only over-count, which
        // is the safe direction for truncation.
        downgrade_history_images(&mut session.history);

        // Add assistant message to history
        let content = if full_text.is_empty() {
            None
        } else {
            Some(full_text.clone().into())
        };
        let tool_calls = if assembled_tool_calls.is_empty() {
            None
        } else {
            Some(
                assembled_tool_calls
                    .clone()
                    .into_iter()
                    .map(ChatCompletionMessageToolCalls::Function)
                    .collect(),
            )
        };

        // Ensure we don't add an invalid assistant message to history
        if content.is_some() || tool_calls.is_some() {
            let assistant_msg = ChatCompletionRequestMessage::Assistant(
                ChatCompletionRequestAssistantMessage {
                    content,
                    name: None,
                    tool_calls,
                    refusal: None,
                    audio: None,
                    #[allow(deprecated)]
                    function_call: None,
                },
            );

            session.history.push(assistant_msg);
        } else {
            tracing::warn!("Not adding empty assistant message to history (no content and no tool calls)");
        }

        // If no tool calls, turn is complete
        if assembled_tool_calls.is_empty() {
            return Ok(0);
        }

        self.execute_tool_calls(session_id, &assembled_tool_calls).await
    }

    /// Execute the tool calls assembled from one LLM response and append the
    /// results to the session history.
    async fn execute_tool_calls(
        &mut self,
        session_id: &SessionId,
        assembled_tool_calls: &[ChatCompletionMessageToolCall],
    ) -> Result<usize> {
        // First get the working_dir before any mutable borrow of sessions
        let working_dir = {
            let session = self
                .sessions
                .get(session_id)
                .ok_or_else(|| AgentError::InternalError("Session not found".to_string()))?;
            session.working_dir.clone()
        };

        // Images collected across the whole batch, injected as one user
        // message after the loop.
        let mut batch_images: Vec<ToolImage> = Vec::new();

        // Execute each tool call
        for (tc_idx, tc) in assembled_tool_calls.iter().enumerate() {
            tracing::info!(
                "Executing tool [{}/{}]: name='{}', id='{}', args={}",
                tc_idx + 1,
                assembled_tool_calls.len(),
                tc.function.name,
                tc.id,
                truncate_for_log(&tc.function.arguments, 80)
            );

            let tc_info = ToolCallInfo {
                id: tc.id.clone(),
                name: tc.function.name.clone(),
                arguments: tc.function.arguments.clone(),
                // This Agent speaks for itself: no origin tag. A subagent
                // bubbling a confirmation up fills this in (subagent RFC §7).
                origin: None,
            };

            // Notify frontend. Capture the result instead of `let _ =` so a
            // failed delivery (closed/full channel, platform send error) is
            // surfaced — a silent failure here is exactly the "no feedback"
            // symptom we want to catch.
            if let Err(e) = self
                .frontend
                .on_event(AgentEvent::ToolCallRequested {
                    tool_call_id: tc_info.id.clone(),
                    name: tc_info.name.clone(),
                    arguments: tc_info.arguments.clone(),
                })
                .await
            {
                tracing::warn!(
                    "[tool] ToolCallRequested delivery FAILED (user feedback may be lost): tool_call_id='{}', name='{}', error={}",
                    tc_info.id,
                    tc_info.name,
                    e
                );
            }

            // Check confirmation
            let requires_confirm = self.tools.requires_confirmation(&tc.function.name);
            let approved = if requires_confirm && !self.auto_approve {
                tracing::trace!(
                    "[tool] requesting user confirmation: tool_call_id='{}', name='{}'",
                    tc_info.id,
                    tc_info.name
                );
                match self.frontend.request_tool_confirmation(&tc_info).await {
                    Ok(approved) => {
                        tracing::trace!(
                            "[tool] confirmation response: tool_call_id='{}', name='{}', approved={}",
                            tc_info.id,
                            tc_info.name,
                            approved
                        );
                        approved
                    }
                    Err(e) => {
                        tracing::warn!(
                            "[tool] confirmation request failed: tool_call_id='{}', name='{}', error={}",
                            tc_info.id,
                            tc_info.name,
                            e
                        );
                        return Err(e);
                    }
                }
            } else {
                tracing::trace!(
                    "[tool] skipping confirmation (requires_confirm={}, auto_approve={})",
                    requires_confirm,
                    self.auto_approve
                );
                true
            };

            // Execute or reject
            let result = if approved {
                let args: serde_json::Value = serde_json::from_str(&tc.function.arguments)
                    .unwrap_or(serde_json::Value::Null);

                // Per-call cancellation token. Async tools pass a clone into
                // `async_runner.submit`; if the tool goes async the Agent keeps
                // this clone in `pending_tasks` so it can cancel the work later.
                let cancel_token = CancellationToken::new();

                let ctx = ToolContext {
                    working_dir: working_dir.clone(),
                    memory_dir: self.memory_dir.clone(),
                    session_id: session_id.clone(),
                    tool_call_id: tc.id.clone(),
                    frontend: self.frontend.clone(),
                    extensions: self.extensions.clone(),
                    supports_images: self.llm_client.supports_images(),
                    async_runner: self.async_runner.clone(),
                    cancel_token: cancel_token.clone(),
                    // Turn-level cancellation, reachable from a tool. `cancel_token`
                    // above only fires for tracked async work; a long *sync* tool
                    // must watch this one to be stoppable by `/stop` (RFC C6).
                    turn_token: self.turn_token.clone(),
                    task_registry: self.task_registry.clone(),
                    schedule: self.schedule.clone(),
                    subagent: self.subagent_context_for_call(),
                };

                let result = self.tools.execute(&tc.function.name, args, &ctx).await;
                tracing::trace!(
                    "[tool] execution returned: tool_call_id='{}', name='{}', is_pending={}, is_error={}, content_len={}",
                    tc_info.id,
                    tc_info.name,
                    result.is_pending,
                    result.is_error,
                    result.content.len()
                );

                // If the tool went async, register the task so it can be
                // tracked and cancelled. The placeholder content is still added
                // to history below (as the tool message) so the LLM can keep
                // working while the task runs.
                if result.is_pending {
                    if let Some(tid) = &result.pending_task_id {
                        tracing::info!(
                            "[async] task submitted: task_id={}, tool={}, tool_call_id={}",
                            tid,
                            tc.function.name,
                            tc.id
                        );
                        self.pending_tasks.insert(
                            tid.clone(),
                            PendingTask {
                                cancel: cancel_token,
                                tool_name: tc.function.name.clone(),
                            },
                        );
                        self.task_registry.register(AsyncTaskRecord {
                            task_id: tid.clone(),
                            tool_name: tc.function.name.clone(),
                            tool_call_id: tc.id.clone(),
                            session_id: session_id.clone(),
                            status: AsyncTaskStatus::Pending,
                            started_at: std::time::Instant::now(),
                            result_summary: None,
                        });
                    } else {
                        tracing::warn!(
                            "[async] tool {} returned is_pending without pending_task_id",
                            tc.function.name
                        );
                    }
                }

                result
            } else {
                tracing::trace!(
                    "[tool] tool call rejected by user: tool_call_id='{}', name='{}'",
                    tc_info.id,
                    tc_info.name
                );
                ToolResult::error("User rejected this tool call")
            };

            // Truncate output
            let raw_len = result.content.len();
            let truncated_result = ToolResult {
                content: self.context_manager.truncate_tool_output(&result.content),
                is_error: result.is_error,
                images: result.images.clone(),
                is_pending: result.is_pending,
                pending_task_id: result.pending_task_id.clone(),
            };
            if truncated_result.content.len() != raw_len {
                tracing::trace!(
                    "[tool] output truncated: tool_call_id='{}', name='{}', raw_len={}, truncated_len={}",
                    tc_info.id,
                    tc_info.name,
                    raw_len,
                    truncated_result.content.len()
                );
            }

            // Notify frontend of result. Same rationale as above: capture
            // delivery errors so a lost ToolCallResult is never silent.
            if let Err(e) = self
                .frontend
                .on_event(AgentEvent::ToolCallResult {
                    tool_call_id: tc.id.clone(),
                    result: truncated_result.clone(),
                })
                .await
            {
                tracing::warn!(
                    "[tool] ToolCallResult delivery FAILED (user feedback may be lost): tool_call_id='{}', name='{}', error={}",
                    tc_info.id,
                    tc_info.name,
                    e
                );
            }

            // Add tool result to history
            let tool_msg = ChatCompletionRequestMessage::Tool(
                ChatCompletionRequestToolMessage {
                    content: truncated_result.content.into(),
                    tool_call_id: tc.id.clone(),
                },
            );

            let session = self
                .sessions
                .get_mut(session_id)
                .ok_or_else(|| AgentError::InternalError("Session not found".to_string()))?;
            session.history.push(tool_msg);

            // Collect images from this tool result; they are injected after
            // ALL tool messages of the batch (below).
            batch_images.extend(truncated_result.images);
        }

        // Inject the batch's collected images as a single multimodal user
        // message AFTER all tool messages. OpenAI protocol restricts tool
        // message content to text, so images travel in a separate user
        // message — but it must not interleave with the tool responses:
        // providers reject anything between an assistant `tool_calls`
        // message and its tool responses with a 400 error.
        if self.llm_client.supports_images()
            && let Some(image_msg) = build_image_user_message(&batch_images)
        {
            let session = self
                .sessions
                .get_mut(session_id)
                .ok_or_else(|| AgentError::InternalError("Session not found".to_string()))?;
            session.history.push(image_msg);
        }

        Ok(assembled_tool_calls.len())
    }

    /// Clear the current session's history (keep system prompt).
    fn clear_session(&mut self) {
        if let Some(session) = self.sessions.get_mut(&self.default_session_id) {
            session.history.truncate(1);
            // 校准锚显式归零。注意这**不是**修 bug：truncate 后
            // `messages.len() < snapshot_message_count`，`estimate_context_tokens`
            // 的匹配条件本就不成立、已自动退回启发式。这里清零只是让
            // 「锚与历史不匹配」这个状态不再残留，避免后续改动误以为锚有效。
            session.last_known_prompt_tokens = None;
            session.snapshot_message_count = 0;
        }
        // 回合进度计数归零；快照用「重算」而非「清空」刷新，让随后的
        // `/context` 显示 rounds=0 / 仅 system prompt 体积，而不是「不可用」（RFC §9-T8）。
        self.turn_steps = 0;
        self.turn_tool_calls = 0;
        self.refresh_context_snapshot();
    }

    /// Build a user message, potentially with images if model supports them.
    async fn build_user_message(
        &self,
        text: &str,
        attachments: &[MediaAttachment],
    ) -> ChatCompletionRequestMessage {
        // If model supports images and we have image attachments, build multimodal message
        if self.llm_client.supports_images()
            && !attachments.is_empty()
            && attachments.iter().any(|a| a.is_image())
        {
            self.build_multimodal_message(text, attachments)
                .await
        } else {
            // Fallback: add attachment descriptions to text. Local paths
            // (when the host saved a copy) ride along so the model can point
            // host domain tools at the file (M1 completion).
            let working_dir = self
                .sessions
                .get(&self.default_session_id)
                .map(|s| s.working_dir.as_path());
            let mut full_text = text.to_string();
            for attachment in attachments {
                full_text = format!("{}\n{}", full_text, attachment.describe_with_local(working_dir));
            }
            ChatCompletionRequestMessage::User(ChatCompletionRequestUserMessage {
                content: full_text.into(),
                name: None,
            })
        }
    }

    /// Build a multimodal message with text + images.
    async fn build_multimodal_message(
        &self,
        text: &str,
        attachments: &[MediaAttachment],
    ) -> ChatCompletionRequestMessage {
        let mut parts = vec![ChatCompletionRequestUserMessageContentPart::Text(
            ChatCompletionRequestMessageContentPartText {
                text: text.to_string(),
                prompt_cache_breakpoint: None,
            },
        )];

        // Descriptions carry the local saved path (when present) so host
        // domain tools can be pointed at the file (M1 completion).
        let working_dir = self
            .sessions
            .get(&self.default_session_id)
            .map(|s| s.working_dir.as_path());

        // Add images
        for attachment in attachments {
            if attachment.is_image() {
                // Encode as base64 (compressed for the context). Prefer the
                // local copy saved by the host — CDN URLs expire, the local
                // file does not. Fall back to the URL, then to a description.
                let max_dim = self.context_manager.max_image_dimension;
                let encoded = match &attachment.local_path {
                    Some(path) => {
                        match media::encode_file_base64_with_mime(
                            path,
                            &attachment.content_type,
                            max_dim,
                        )
                        .await
                        {
                            Ok(encoded) => Ok(encoded),
                            Err(e) => {
                                tracing::warn!(
                                    "Failed to encode local image {}: {}; retrying from URL",
                                    path.display(),
                                    e
                                );
                                media::download_and_encode_base64(
                                    &attachment.url,
                                    &attachment.content_type,
                                    max_dim,
                                    self.context_manager.max_media_bytes,
                                )
                                .await
                            }
                        }
                    }
                    None => {
                        media::download_and_encode_base64(
                            &attachment.url,
                            &attachment.content_type,
                            max_dim,
                            self.context_manager.max_media_bytes,
                        )
                        .await
                    }
                };
                match encoded {
                    Ok(encoded) => {
                        parts.push(ChatCompletionRequestUserMessageContentPart::ImageUrl(
                            ChatCompletionRequestMessageContentPartImage {
                                image_url: ImageUrl {
                                    url: encoded.data_url,
                                    detail: None,
                                },
                                prompt_cache_breakpoint: None,
                            },
                        ));
                    }
                    Err(e) => {
                        tracing::warn!("Failed to encode image: {}", e);
                        // Fallback to description
                        let desc = attachment.describe_with_local(working_dir);
                        let current_text = match &mut parts[0] {
                            ChatCompletionRequestUserMessageContentPart::Text(t) => &mut t.text,
                            _ => unreachable!(),
                        };
                        *current_text = format!("{}\n{}", current_text, desc);
                    }
                }
            } else {
                // Non-image: add description
                let desc = attachment.describe_with_local(working_dir);
                let current_text = match &mut parts[0] {
                    ChatCompletionRequestUserMessageContentPart::Text(t) => &mut t.text,
                    _ => unreachable!(),
                };
                *current_text = format!("{}\n{}", current_text, desc);
            }
        }

        ChatCompletionRequestMessage::User(ChatCompletionRequestUserMessage {
            content: ChatCompletionRequestUserMessageContent::Array(parts),
            name: None,
        })
    }

    /// Execute a skill-triggered turn: inject skill content, then run the agent loop.
    ///
    /// The skill's full content is injected as a temporary system message and removed
    /// after the turn completes, so it doesn't occupy context in future turns.
    async fn run_skill_turn(&mut self, skill: &crate::skill::Skill, args: &str) {
        // Notify frontend
        let _ = self
            .frontend
            .on_event(AgentEvent::SkillTriggered {
                name: skill.frontmatter.name.clone(),
                description: skill.frontmatter.description.clone(),
            })
            .await;

        let session_id = self.default_session_id.clone();

        // Inject skill content as a system message
        let skill_message = format!(
            "## Skill: {}\n\n{}\n\n{}",
            skill.frontmatter.name,
            skill.frontmatter.description,
            skill.content
        );

        let skill_msg = ChatCompletionRequestMessage::System(
            ChatCompletionRequestSystemMessage {
                content: skill_message.into(),
                name: Some(skill.frontmatter.name.clone()),
            },
        );

        if let Some(session) = self.sessions.get_mut(&session_id) {
            session.history.push(skill_msg);
        }

        // Add user message (args or default)
        let user_content = if args.is_empty() {
            "(User triggered skill, no additional arguments)".to_string()
        } else {
            args.to_string()
        };

        if let Some(session) = self.sessions.get_mut(&session_id) {
            session.history.push(ChatCompletionRequestMessage::User(
                ChatCompletionRequestUserMessage {
                    content: user_content.into(),
                    name: None,
                },
            ));
        }

        // Run the agentic loop（上限与主循环同源，此前这里是第二份裸字面量 20）
        let max_iterations = self.max_loop_iterations;
        let mut completed = false;
        for iteration in 0..max_iterations {
            match self.run_one_step(&session_id).await {
                Ok(tool_call_count) => {
                    if tool_call_count == 0 {
                        completed = true;
                        break;
                    }
                    tracing::debug!(
                        "Skill iteration {}: tool calls executed",
                        iteration
                    );
                }
                Err(e) => {
                    let _ = self.frontend.on_event(AgentEvent::Error(e)).await;
                    break;
                }
            }
        }

        if !completed {
            // 与主循环同步：触顶不是内部错误，且此前同样没有任何日志。
            tracing::warn!(
                "Skill iteration limit reached: {} step(s) in session {} \
                 (limit from [app] max_steps)",
                max_iterations,
                session_id
            );
            let _ = self
                .frontend
                .on_event(AgentEvent::TextDelta(format!(
                    "\n\n[技能回合已达步数上限（{} 步），先停在这里。回复「继续」可接着执行。]\n",
                    max_iterations
                )))
                .await;
            self.turn_steps = max_iterations;
            self.refresh_context_snapshot();
        }

        let _ = self.frontend.on_event(AgentEvent::TurnComplete).await;

        // Remove the injected skill system message to avoid polluting future turns
        if let Some(session) = self.sessions.get_mut(&session_id) {
            let skill_name = skill.frontmatter.name.clone();
            session.history.retain(|msg| {
                !matches!(
                    msg,
                    ChatCompletionRequestMessage::System(s)
                        if s.name.as_deref() == Some(&skill_name)
                )
            });
        }
    }

    /// Handle a completed async background task: update tracking, notify the
    /// frontend, reinject the result into history, and wake the LLM.
    async fn handle_async_done(&mut self, done: AsyncTaskDone) {
        tracing::info!(
            "[async] task done: task_id={}, tool={}, session={}, cancelled={}, is_error={}",
            done.task_id,
            done.tool_name,
            done.session_id,
            done.cancelled,
            done.result.is_error
        );

        // No longer in flight.
        self.pending_tasks.remove(&done.task_id);

        // Update the registry with final status + a result summary.
        let status = if done.cancelled {
            AsyncTaskStatus::Cancelled
        } else if done.result.is_error {
            AsyncTaskStatus::Failed
        } else {
            AsyncTaskStatus::Completed
        };
        let summary = summarize_result(&done.result.content);
        self.task_registry
            .update(&done.task_id, status, Some(summary));

        // Notify the frontend (TUI/GUI update task panels; chatbot usually
        // relies on the subsequent LLM reply delivered via TextDelta).
        let _ = self
            .frontend
            .on_event(AgentEvent::AsyncToolCompleted {
                task_id: done.task_id.clone(),
                tool_call_id: done.tool_call_id.clone(),
                result: done.result.clone(),
            })
            .await;

        // Reinject into the owning session. If the session is gone (e.g. the
        // chatbot expired this Agent), drop the result - side effects like
        // saved files already happened.
        let session_id = done.session_id.clone();
        if !self.sessions.contains_key(&session_id) {
            tracing::error!(
                "[async] task {} (tool={}) finished but session {} not found; dropping result. \
                 This means the Agent exited or the session was cleaned up before the task completed. \
                 Result: {} chars, is_error={}, cancelled={}",
                done.task_id, done.tool_name, session_id,
                done.result.content.len(), done.result.is_error, done.cancelled
            );
            return;
        }

        // Append a user-role notification. We do NOT mutate the original
        // placeholder tool message: the LLM may have already acted on it, and
        // rewriting history would break consistency.
        let notice = format!(
            "[后台任务完成通知] task_id={} (工具: {})\n{}",
            done.task_id, done.tool_name, done.result.content
        );
        if let Some(session) = self.sessions.get_mut(&session_id) {
            session.history.push(ChatCompletionRequestMessage::User(
                ChatCompletionRequestUserMessage {
                    content: notice.into(),
                    name: None,
                },
            ));

            // Inject result images as a multimodal user message (same pattern
            // as sync tool results).
            if self.llm_client.supports_images()
                && let Some(image_msg) = build_image_user_message(&done.result.images)
            {
                session.history.push(image_msg);
            }
        }

        // Wake the LLM to process the notification.
        self.run_agent_loop(&session_id).await;
    }

    /// Cancel a specific async task by id. The spawned task emits a cancelled
    /// `done` which flows through `handle_async_done` to update status.
    async fn handle_cancel_task(&mut self, task_id: &str) {
        match self.pending_tasks.remove(task_id) {
            Some(pending) => {
                tracing::info!(
                    "[async] cancelling task {} (tool={})",
                    task_id,
                    pending.tool_name
                );
                pending.cancel.cancel();
            }
            None => {
                tracing::warn!("[async] cancel request for unknown task {}", task_id);
            }
        }
    }

    /// Cancel all in-flight async tasks for this Agent.
    async fn handle_cancel_all(&mut self) {
        let count = self.pending_tasks.len();
        if count == 0 {
            tracing::info!("[async] Cancel requested, no pending tasks");
            return;
        }
        tracing::info!("[async] cancelling all {} pending task(s)", count);
        for (_, pending) in self.pending_tasks.drain() {
            pending.cancel.cancel();
        }
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        // Cancel any still-running async tasks so they don't outlive the Agent
        // (e.g. when a chatbot session expires and the Agent task is dropped).
        let count = self.pending_tasks.len();
        if count > 0 {
            tracing::info!(
                "[async] Agent dropped, cancelling {} pending task(s)",
                count
            );
            for (_, pending) in self.pending_tasks.drain() {
                pending.cancel.cancel();
            }
        }
    }
}

// ============================================================================
// Summary generation (free function to avoid borrow conflicts)
// ============================================================================

/// Generate a summary of removed conversation messages using the LLM.
/// Uses a non-streaming call to produce a 1-2 sentence summary.
/// Falls back to a static message on failure.
/// Apply a truncation result to the session history.
/// For NewSegment: generates a summary from removed messages and replaces the placeholder.
/// For MergeSegments: merges existing summary segments and replaces the placeholder.
/// For TruncateOnly: no-op.
/// 识别 `/context` 命令，返回其参数部分（非该命令返回 `None`）。
///
/// 先 `trim()` 再匹配（RFC §9-T6）：现有 `/clear` 用的是裸字符串等值比较，
/// 尾随空格即漏判——新代码不再复制这个脆弱性，但也不顺带改 `/clear`，
/// 以免在一个只读功能里引入行为变更。
/// 前缀匹配带空格分隔符，故 `/contextxyz` 不会被误吞（RFC §11.2-12）。
fn parse_context_command(text: &str) -> Option<String> {
    let t = text.trim();
    if t == "/context" {
        Some(String::new())
    } else {
        t.strip_prefix("/context ").map(|rest| rest.trim().to_string())
    }
}

async fn apply_compression_result(
    llm_client: &LlmClient,
    history: &mut [ChatCompletionRequestMessage],
    result: &TruncationResult,
) {
    if !result.needs_compression {
        return;
    }

    let pos = result.insert_position;
    if pos >= history.len() {
        tracing::warn!("Insert position {} out of bounds (history len: {})", pos, history.len());
        return;
    }

    let (content, name) = match &result.action {
        TruncationAction::NewSegment => {
            let summary = generate_summary(llm_client, &result.removed_messages).await;
            (
                format!("[Summary: {}]", summary),
                "summary_segment".to_string(),
            )
        }
        TruncationAction::MergeSegments { summaries, .. } => {
            let merged = merge_summaries(llm_client, summaries).await;
            // Determine new merge level from the placeholder's name
            let current_level = crate::context::get_merge_level(&history[pos]);
            let name = if current_level == 0 {
                "summary_segment".to_string()
            } else {
                format!("summary_segment_m{}", current_level)
            };
            (format!("[Summary: {}]", merged), name)
        }
        TruncationAction::TruncateOnly => return,
    };

    tracing::info!("Compression applied at position {}: {}", pos, name);

    history[pos] = ChatCompletionRequestMessage::User(
        ChatCompletionRequestUserMessage {
            content: content.into(),
            name: Some(name),
        }
    );
}

/// Generate a short summary from removed full conversation rounds.
async fn generate_summary(
    llm_client: &LlmClient,
    removed_messages: &[ChatCompletionRequestMessage],
) -> String {
    tracing::debug!("Generating summary: removed_messages count = {}", removed_messages.len());
    let transcript = crate::context::format_removed_messages_as_transcript(removed_messages);
    tracing::debug!("Formatted transcript length: {} characters", transcript.len());

    let system_prompt = "Summarize the following conversation transcript in 1-2 concise sentences. Focus on: what the user asked for, what actions were taken, and the outcomes. Be brief and factual.";

    let messages = vec![
        ChatCompletionRequestMessage::System(
            ChatCompletionRequestSystemMessage {
                content: system_prompt.into(),
                name: None,
            }
        ),
        ChatCompletionRequestMessage::User(
            ChatCompletionRequestUserMessage {
                content: format!("Conversation transcript:\n\n{}", transcript).into(),
                name: None,
            }
        ),
    ];

    tracing::info!("Calling LLM to generate summary...");
    match llm_client.chat(messages, None).await {
        Ok(response) => {
            tracing::info!("LLM responded successfully for summary generation");
            tracing::debug!("Number of choices in response: {}", response.choices.len());
            if let Some(choice) = response.choices.first() {
                tracing::debug!("Choice index: 0, has content: {}", choice.message.content.is_some());
                if let Some(content) = &choice.message.content {
                    let summary = content.trim().to_string();
                    if !summary.is_empty() {
                        tracing::info!("Successfully generated summary (length: {})", summary.len());
                        return summary;
                    }
                }
            }
            tracing::warn!("Summary generation returned empty response, using fallback");
            "Conversation history compressed.".to_string()
        }
        Err(e) => {
            tracing::error!("Summary generation failed with error: {}, using fallback", e);
            "Conversation history compressed.".to_string()
        }
    }
}

/// Merge multiple existing summary segments into one coherent summary.
async fn merge_summaries(
    llm_client: &LlmClient,
    summaries: &[String],
) -> String {
    tracing::info!("Merging {} summary segments...", summaries.len());

    let numbered: Vec<String> = summaries
        .iter()
        .enumerate()
        .map(|(i, s)| format!("[{}] {}", i + 1, s))
        .collect();
    let joined = numbered.join("\n\n");

    let system_prompt = "You are given multiple conversation summaries from different time periods, ordered from oldest to newest. Merge them into a single concise summary (2-3 sentences) that preserves all key information.

Key points to preserve:
- User goals and requests
- Important decisions made
- Technical context (file paths, APIs, architectures)
- Major outcomes and conclusions

Do not simply concatenate — synthesize into a coherent narrative.";

    let messages = vec![
        ChatCompletionRequestMessage::System(
            ChatCompletionRequestSystemMessage {
                content: system_prompt.into(),
                name: None,
            }
        ),
        ChatCompletionRequestMessage::User(
            ChatCompletionRequestUserMessage {
                content: format!("Summaries to merge:\n\n{}", joined).into(),
                name: None,
            }
        ),
    ];

    match llm_client.chat(messages, None).await {
        Ok(response) => {
            if let Some(choice) = response.choices.first()
                && let Some(content) = &choice.message.content
            {
                let summary = content.trim().to_string();
                if !summary.is_empty() {
                    tracing::info!("Successfully merged {} summaries (length: {})", summaries.len(), summary.len());
                    return summary;
                }
            }
            tracing::warn!("Summary merge returned empty response, using fallback");
            "Multiple earlier conversation segments merged.".to_string()
        }
        Err(e) => {
            tracing::error!("Summary merge failed with error: {}, using fallback", e);
            "Multiple earlier conversation segments merged.".to_string()
        }
    }
}

// ============================================================================
// Helper types
// ============================================================================

/// Accumulates streaming tool call chunks.
#[derive(Debug)]
struct ToolCallAccumulator {
    id: Option<String>,
    name: Option<String>,
    arguments: String,
}

impl ToolCallAccumulator {
    fn new() -> Self {
        Self {
            id: None,
            name: None,
            arguments: String::new(),
        }
    }

    /// Convert accumulated chunks into a complete tool call.
    fn into_tool_call(self) -> Option<ChatCompletionMessageToolCall> {
        let id = self.id?;
        let name = self.name?;

        tracing::trace!(
            "Tool call assembled: id='{}', name='{}', args={}",
            id,
            name,
            truncate_for_log(&self.arguments, 80)
        );

        Some(ChatCompletionMessageToolCall {
            id,
            function: FunctionCall {
                name,
                arguments: self.arguments,
            },
        })
    }
}

/// Project one streamed chunk into its display deltas: `(thinking, text)`.
///
/// - `thinking`: the frame's `reasoning_content` (thinking models), if
///   non-empty.
/// - `text`: `delta.content` of the first choice, **only if non-empty** —
///   providers send `content:""` shells alongside thinking increments
///   (DashScope compatible mode); emitting them used to produce blank
///   `text_delta` frames on every frontend (子木 R6). Filtering here, at the
///   emission site, keeps all consumers clean at once.
///
/// Pure projection; the event loop emits `ThinkingDelta` before `TextDelta`
/// per chunk. Unit-tested in `chunk_deltas_*` below.
fn chunk_deltas(chunk: &robit_ai::StreamChunk) -> (Option<&str>, Option<&str>) {
    let thinking = chunk.reasoning.as_deref().filter(|s| !s.is_empty());
    let text = chunk
        .choices
        .first()
        .and_then(|c| c.delta.content.as_deref())
        .filter(|s| !s.is_empty());
    (thinking, text)
}

/// Truncate a string to at most `max_chars` characters for log output,
/// appending a length note when truncated. Counts by `char` to avoid
/// splitting multi-byte UTF-8 sequences (safe for CJK text).
fn truncate_for_log(s: &str, max_chars: usize) -> String {
    let char_count = s.chars().count();
    if char_count <= max_chars {
        s.to_string()
    } else {
        let preview: String = s.chars().take(max_chars).collect();
        format!("{}... ({} chars total)", preview, char_count)
    }
}

/// Build a multimodal user message carrying tool-result images, or `None` if
/// there are no images. Shared by sync tool results (`run_one_step`) and async
/// task-completion reinjection (`handle_async_done`).
fn build_image_user_message(images: &[ToolImage]) -> Option<ChatCompletionRequestMessage> {
    if images.is_empty() {
        return None;
    }
    let mut parts = vec![ChatCompletionRequestUserMessageContentPart::Text(
        ChatCompletionRequestMessageContentPartText {
            text: format!(
                "[工具返回的图片] {}",
                images
                    .iter()
                    .map(|i| i.label.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            prompt_cache_breakpoint: None,
        },
    )];
    for img in images {
        parts.push(ChatCompletionRequestUserMessageContentPart::ImageUrl(
            ChatCompletionRequestMessageContentPartImage {
                image_url: ImageUrl {
                    url: img.data_url.clone(),
                    detail: None,
                },
                prompt_cache_breakpoint: None,
            },
        ));
    }
    Some(ChatCompletionRequestMessage::User(ChatCompletionRequestUserMessage {
        content: ChatCompletionRequestUserMessageContent::Array(parts),
        name: None,
    }))
}

/// Sanitize session history for models that don't support image inputs.
///
/// When the current model has `supports_images = false`, any `image_url`
/// content parts in user messages are incompatible with the API and will
/// cause a 400 error. This function downgrades multimodal `Array` content
/// to plain `Text` by concatenating the text parts and discarding image
/// parts. Non-array (plain text) messages are left unchanged.
fn sanitize_history_for_model(
    history: &mut Vec<ChatCompletionRequestMessage>,
    supports_images: bool,
) {
    if supports_images {
        return;
    }

    let mut sanitized_count = 0usize;
    for msg in history.iter_mut() {
        if let ChatCompletionRequestMessage::User(user_msg) = msg
            && let ChatCompletionRequestUserMessageContent::Array(parts) = &user_msg.content
        {
            // Check if this message actually contains image parts
            let has_image = parts
                .iter()
                .any(|p| matches!(p, ChatCompletionRequestUserMessageContentPart::ImageUrl(_)));
            if has_image {
                // Concatenate all text parts, skip image parts
                let text: String = parts
                    .iter()
                    .filter_map(|p| {
                        if let ChatCompletionRequestUserMessageContentPart::Text(t) = p {
                            Some(t.text.as_str())
                        } else {
                            None
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n");

                user_msg.content = ChatCompletionRequestUserMessageContent::Text(text);
                sanitized_count += 1;
            }
        }
    }

    if sanitized_count > 0 {
        tracing::info!(
            "sanitize_history_for_model: downgraded {} message(s) with image_url to text \
             (model does not support images)",
            sanitized_count
        );
    }
}

/// Downgrade image content in session history to text placeholders.
///
/// Base64 images injected into history (tool-result images, user
/// attachments) are re-sent on EVERY LLM call. A session that reads many
/// multi-MB images quickly exceeds the provider gateway's request body
/// limit (HTTP 413 "Request Entity Too Large") even though the token
/// estimate stays low — providers count ~1k tokens per image regardless
/// of byte size, so token-based truncation never fires.
///
/// After a successful LLM call the model has already seen the images, so
/// they are replaced with a text note. Images added by later tool calls
/// still get sent on the next call (one-shot delivery).
fn downgrade_history_images(history: &mut Vec<ChatCompletionRequestMessage>) -> usize {
    let mut downgraded = 0usize;
    for msg in history.iter_mut() {
        if let ChatCompletionRequestMessage::User(user_msg) = msg
            && let ChatCompletionRequestUserMessageContent::Array(parts) = &user_msg.content
        {
            let image_count = parts
                .iter()
                .filter(|p| {
                    matches!(
                        p,
                        ChatCompletionRequestUserMessageContentPart::ImageUrl(_)
                    )
                })
                .count();
            if image_count > 0 {
                let mut text: String = parts
                    .iter()
                    .filter_map(|p| {
                        if let ChatCompletionRequestUserMessageContentPart::Text(t) = p {
                            Some(t.text.as_str())
                        } else {
                            None
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&format!(
                    "[历史图片已省略：{image_count} 张图片已发送给模型，为控制请求体积不再重复发送]"
                ));
                user_msg.content = ChatCompletionRequestUserMessageContent::Text(text);
                downgraded += 1;
            }
        }
    }

    if downgraded > 0 {
        tracing::info!(
            "downgrade_history_images: replaced {} image message(s) with text placeholders \
             (images are sent once, then dropped to keep request bodies small)",
            downgraded
        );
    }
    downgraded
}

/// Truncate a task result to a bounded summary for the task registry.
fn summarize_result(content: &str) -> String {
    const MAX: usize = 500;
    let char_count = content.chars().count();
    if char_count <= MAX {
        content.to_string()
    } else {
        let truncated: String = content.chars().take(MAX).collect();
        format!("{}... (truncated, {} chars total)", truncated, char_count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::AgentEvent;
    use crate::frontend::Frontend;
    use crate::skill::SkillRegistry;
    use crate::tool::{Tool, ToolContext};
    use async_trait::async_trait;
    use robit_ai::config::{MemoryMode, ModelConfig, ProviderConfig, RobitConfig};
    use serde_json::Value;

    /// Frontend that swallows all events (no UI in tests).
    struct NoopFrontend;

    #[async_trait]
    impl Frontend for NoopFrontend {
        async fn on_event(&self, _event: AgentEvent) -> Result<()> {
            Ok(())
        }

        async fn request_tool_confirmation(&self, _info: &ToolCallInfo) -> Result<bool> {
            Ok(true)
        }
    }

    /// A tool whose result always carries one image, mimicking `read` on an
    /// image file with a vision-capable model.
    struct ImageTool;

    #[async_trait]
    impl Tool for ImageTool {
        fn name(&self) -> &str {
            "fake_image_tool"
        }

        fn description(&self) -> &str {
            "Returns an image"
        }

        fn parameters_schema(&self) -> Value {
            serde_json::json!({"type": "object", "properties": {}})
        }

        fn requires_confirmation(&self) -> bool {
            false
        }

        async fn execute(&self, _args: Value, _ctx: &ToolContext) -> Result<ToolResult> {
            Ok(ToolResult {
                content: "Image file: x.png".to_string(),
                is_error: false,
                images: vec![ToolImage {
                    data_url: "data:image/png;base64,Zm9v".to_string(),
                    label: "x.png".to_string(),
                }],
                is_pending: false,
                pending_task_id: None,
            })
        }
    }

    /// Build an `LlmClient` for a vision model without contacting it (the
    /// base URL points at a closed port; only `supports_images()` is used).
    fn vision_llm_client() -> Arc<LlmClient> {
        let config = RobitConfig {
            default_model: Some("test/vision".to_string()),
            providers: HashMap::from([(
                "test".to_string(),
                ProviderConfig {
                    name: Some("Test".to_string()),
                    base_url: "http://127.0.0.1:1".to_string(),
                    api_key: "sk-test".to_string(),
                    models: vec![ModelConfig {
                        id: "vision".to_string(),
                        name: Some("Vision".to_string()),
                        context_window: None,
                        max_output_tokens: None,
                        temperature: None,
                        max_tokens: None,
                        supports_images: Some(true),
                        supports_tools: Some(true),
                        thinking: None,
                    }],
                },
            )]),
            app: None,
            channels: None,
            default_image_model: None,
            image_providers: HashMap::new(),
            default_vision_model: None,
        };
        Arc::new(LlmClient::from_config(&config, None).unwrap())
    }

    fn tool_call(id: &str) -> ChatCompletionMessageToolCall {
        ChatCompletionMessageToolCall {
            id: id.to_string(),
            function: FunctionCall {
                name: "fake_image_tool".to_string(),
                arguments: "{}".to_string(),
            },
        }
    }

    // ========================================================================
    // Attachment annotation & local-first encoding (M1/M2/M3)
    // ========================================================================

    /// Text-only model client (supports_images = false).
    fn text_llm_client() -> Arc<LlmClient> {
        let config = RobitConfig {
            default_model: Some("test/text".to_string()),
            providers: HashMap::from([(
                "test".to_string(),
                ProviderConfig {
                    name: Some("Test".to_string()),
                    base_url: "http://127.0.0.1:1".to_string(),
                    api_key: "sk-test".to_string(),
                    models: vec![ModelConfig {
                        id: "text".to_string(),
                        name: Some("Text".to_string()),
                        context_window: None,
                        max_output_tokens: None,
                        temperature: None,
                        max_tokens: None,
                        supports_images: Some(false),
                        supports_tools: Some(true),
                        thinking: None,
                    }],
                },
            )]),
            app: None,
            channels: None,
            default_image_model: None,
            image_providers: HashMap::new(),
            default_vision_model: None,
        };
        Arc::new(LlmClient::from_config(&config, None).unwrap())
    }

    fn agent_with(client: Arc<LlmClient>) -> Agent {
        agent_with_frontend(client, Arc::new(NoopFrontend))
    }

    fn agent_with_frontend(client: Arc<LlmClient>, frontend: Arc<dyn Frontend>) -> Agent {
        Agent::new(
            client,
            Arc::new(ToolRegistry::new()),
            Arc::new(SkillRegistry::new(vec![], &[])),
            frontend,
            None,
            None,
            PathBuf::from("."),
            true,
            HashMap::new(),
            MemorySettings {
                mode: MemoryMode::Off,
                dir: PathBuf::from("."),
            },
            None,
        )
    }

    /// 把事件原样送进 unbounded channel 的前端，用于断言事件序列。
    /// （`AgentEvent` 不是 `Clone`，所以传所有权而非快照。）
    struct ChannelFrontend {
        tx: mpsc::UnboundedSender<AgentEvent>,
    }

    #[async_trait]
    impl Frontend for ChannelFrontend {
        async fn on_event(&self, event: AgentEvent) -> Result<()> {
            let _ = self.tx.send(event);
            Ok(())
        }

        async fn request_tool_confirmation(&self, _info: &ToolCallInfo) -> Result<bool> {
            Ok(true)
        }
    }

    /// 给 Agent 装一个事件收集通道，返回 (agent, receiver)。
    fn agent_recording(client: Arc<LlmClient>) -> (Agent, mpsc::UnboundedReceiver<AgentEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            agent_with_frontend(client, Arc::new(ChannelFrontend { tx })),
            rx,
        )
    }

    /// 子的回合步数在**使用点**继承父，因此宿主侧 builder 顺序不再有含义。
    ///
    /// 这条替代了 RFC 原本计划的"源码形状 grep 钉子"：那个方案要防的是
    /// `turn_cancel()` 写在 `child.run()` 之后——但那是 move 之后再用，编译器直接
    /// 拒绝（E0382），根本不需要测试。真正会静默失效的是 `with_subagent` 早先一次性
    /// 烘焙 `max_steps`：宿主把 `with_max_steps` 写在它后面，子的步数就悄悄退回 20，
    /// 无警告、无编译错误、也没有任何公开入口能断言。现在改成派发时现取，两种顺序
    /// 都必须给出同一个值——**不变式被消灭，而不是被测试守住**。
    #[test]
    fn subagent_child_step_cap_is_independent_of_builder_order() {
        let client = text_llm_client();
        let fe: Arc<dyn Frontend> = Arc::new(NoopFrontend);
        let mk_ctx = || {
            crate::tool::subagent::SubAgentContext::new(
                Arc::clone(&client),
                Arc::new(ToolRegistry::new()),
                Arc::new(SkillRegistry::new(vec![], &[])),
                Arc::clone(&fe),
                PathBuf::from("."),
                PathBuf::from("."),
                None,
                Some(65536),
                true,
                None,
                None,
            )
        };

        // 正序：先配 max_steps，再附子句柄。
        let ordered = agent_with_frontend(Arc::clone(&client), Arc::clone(&fe))
            .with_max_steps(Some(3))
            .with_subagent(mk_ctx());
        assert_eq!(
            ordered.subagent_context_for_call().map(|sc| sc.max_steps),
            Some(3),
            "子的步数应继承父的 [app] max_steps"
        );

        // **反序**：曾经会静默拿到 DEFAULT（20）。
        let reversed = agent_with_frontend(Arc::clone(&client), Arc::clone(&fe))
            .with_subagent(mk_ctx())
            .with_max_steps(Some(3));
        assert_eq!(
            reversed.subagent_context_for_call().map(|sc| sc.max_steps),
            Some(3),
            "builder 顺序不该影响子的步数"
        );

        // 未覆盖 max_steps 时继承缺省值，而不是 ctx 里的占位值。
        let untouched = agent_with_frontend(Arc::clone(&client), Arc::clone(&fe))
            .with_subagent(mk_ctx());
        assert_eq!(
            untouched.subagent_context_for_call().map(|sc| sc.max_steps),
            Some(DEFAULT_MAX_LOOP_ITERATIONS)
        );

        // 没附句柄 → 依然是 None（bootstrap 不注册工具的那一侧行为不变）。
        assert!(agent_with(client).subagent_context_for_call().is_none());
    }

    /// `/context` 走的是 run() 里的拦截分支，**从不触达 LLM**——所以配一个
    /// 指向 `127.0.0.1:1` 的不可达 client 就够了，无需 mock HTTP。
    #[tokio::test]
    async fn context_command_replies_without_touching_llm() {
        let (agent, mut rx) = agent_recording(text_llm_client());
        let (msg_tx, msg_rx) = mpsc::channel::<FrontendMessage>(8);
        let watcher = agent.context_watcher();
        let handle = tokio::spawn(async move { agent.run(msg_rx).await });

        msg_tx.send(FrontendMessage::UserInput { text: "/context".into(), attachments: vec![] }).await.unwrap();

        let mut tags: Vec<String> = Vec::new();
        for _ in 0..2 {
            match rx.recv().await {
                Some(AgentEvent::ContextInfo { .. }) => tags.push("context_info".into()),
                Some(AgentEvent::TurnComplete) => tags.push("turn_complete".into()),
                Some(AgentEvent::TextDelta(t)) => tags.push(format!("text:{}", t.trim())),
                Some(AgentEvent::Error(e)) => tags.push(format!("error:{}", e)),
                Some(_) => tags.push("other".into()),
                None => break,
            }
        }
        // 契约：只读回执 + 回合结束，没有模型输出、没有网络错误
        assert_eq!(tags, vec!["context_info", "turn_complete"]);

        // 开局即有快照（RFC §9-T8：`/context` 永不为空）
        let snap = watcher.snapshot().expect("run() 启动应写好首份快照");
        assert_eq!(snap.conversation.rounds, 0);
        assert_eq!(snap.conversation.messages, 1, "只有 system prompt");

        drop(msg_tx);
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    }

    /// D7 的核心：连发三条 `/context*` 后，报告里的 `rounds` / `messages`
    /// 必须纹丝不动——命令既不入 history 也不进模型（否则会留下 user 轮次，
    /// 或因不可达 client 而冒出 Error 事件）。
    #[tokio::test]
    async fn context_command_never_enters_history() {
        let (agent, mut rx) = agent_recording(text_llm_client());
        let (msg_tx, msg_rx) = mpsc::channel::<FrontendMessage>(8);
        let watcher = agent.context_watcher();
        let handle = tokio::spawn(async move { agent.run(msg_rx).await });

        for cmd in ["/context", "/context detail", "/context json"] {
            msg_tx
                .send(FrontendMessage::UserInput { text: cmd.into(), attachments: vec![] })
                .await
                .unwrap();
            // 每条命令应有 ContextInfo + TurnComplete 两个事件
            let mut got_info = false;
            for _ in 0..2 {
                if let Some(ev) = rx.recv().await && matches!(ev, AgentEvent::ContextInfo { .. }) {
                    got_info = true;
                }
            }
            assert!(got_info, "{} 未产生 ContextInfo 回执", cmd);
        }

        let snap = watcher.snapshot().unwrap();
        assert_eq!(snap.conversation.rounds, 0, "/context 不得留下对话轮次");
        assert_eq!(snap.conversation.messages, 1, "history 应仍只有 system prompt");

        drop(msg_tx);
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    }

    #[tokio::test]
    async fn clear_then_context_reports_empty_history() {
        let (agent, mut rx) = agent_recording(text_llm_client());
        let (msg_tx, msg_rx) = mpsc::channel::<FrontendMessage>(8);
        let watcher = agent.context_watcher();
        let handle = tokio::spawn(async move { agent.run(msg_rx).await });

        for cmd in ["/clear", "/context"] {
            msg_tx
                .send(FrontendMessage::UserInput { text: cmd.into(), attachments: vec![] })
                .await
                .unwrap();
            // /clear 与 /context 各产两事件
            for _ in 0..2 {
                let _ = rx.recv().await;
            }
        }

        let snap = watcher.snapshot().unwrap();
        assert_eq!(snap.conversation.rounds, 0);
        assert_eq!(snap.conversation.messages, 1);
        // 快照是「重算」而非「清空」：/clear 后 /context 仍可用（T8）
        assert!(snap.render(ContextMode::Summary).contains("上下文 ·"));

        drop(msg_tx);
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    }

    /// RFC §11.2-12：前缀匹配不能误吞形似命令的输入。
    #[test]
    fn parse_context_command_boundaries() {
        assert_eq!(parse_context_command("/context").as_deref(), Some(""));
        assert_eq!(parse_context_command("/context ").as_deref(), Some(""));
        assert_eq!(parse_context_command("  /context  detail ").as_deref(), Some("detail"));
        assert_eq!(parse_context_command("/context json").as_deref(), Some("json"));
        // 这些都不是 /context，必须落回技能 trigger / 正常回合
        assert_eq!(parse_context_command("/contextxyz"), None);
        assert_eq!(parse_context_command("/context-thing detail"), None);
        assert_eq!(parse_context_command("看看 /context 怎么用"), None);
        assert_eq!(parse_context_command("/help"), None);
    }

    // ========================================================================
    // 回合取消（Ctrl+D / GUI cancel / Bot /stop）
    // ========================================================================

    /// 一个"正在跑"时可被观察到的慢工具：置位 started 后小睡，测试据此在
    /// **工具批次执行期间**下刀，从而确定性地命中 step 边界的取消检查点。
    struct SlowTool {
        started: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait]
    impl Tool for SlowTool {
        fn name(&self) -> &str {
            "slow_tool"
        }
        fn description(&self) -> &str {
            "Slow tool"
        }
        fn parameters_schema(&self) -> Value {
            serde_json::json!({"type": "object", "properties": {}})
        }
        fn requires_confirmation(&self) -> bool {
            false
        }
        async fn execute(&self, _args: Value, _ctx: &ToolContext) -> Result<ToolResult> {
            use std::sync::atomic::Ordering;
            self.started.store(true, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(250)).await;
            Ok(ToolResult::success("done"))
        }
    }

    /// 指向 mock server 的 client（SSE 一次工具调用即结束）。
    fn mock_llm_client(base_url: String) -> Arc<LlmClient> {
        Arc::new(LlmClient::from_resolved(robit_ai::ResolvedModel {
            profile_name: "test".into(),
            model_id: "test-model".into(),
            base_url,
            api_key: "sk-test".into(),
            max_tokens: None,
            temperature: None,
            context_window: Some(65536),
            supports_images: false,
            supports_tools: true,
            thinking: robit_ai::ThinkingMode::Auto,
        }))
    }

    /// 端到端：**取消确实中断了回合**，而不是像旧实现那样排队到回合结束。
    ///
    /// 时序：mock 只返回一个 tool_call → `slow_tool` 执行期间测试调用
    /// `turn_cancel.cancel()` → 工具批次跑完回到循环头 → 命中取消检查点。
    /// 于是服务商只被请求 **1 次**（不取消的话会发起第 2 轮去回填工具结果），
    /// 且前端收到「已取消」提示 + TurnComplete。
    #[tokio::test]
    async fn cancel_interrupts_turn_at_step_boundary() {
        use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let hits = Arc::new(AtomicU32::new(0));
        let hits_for_mock = Arc::clone(&hits);

        let sse = concat!(
            "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"slow_tool\",\"arguments\":\"{}\"}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        );

        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(move |_: &wiremock::Request| {
                hits_for_mock.fetch_add(1, Ordering::SeqCst);
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse)
            })
            .mount(&server)
            .await;

        let started = Arc::new(AtomicBool::new(false));
        let mut tools = ToolRegistry::new();
        tools.register(SlowTool { started: Arc::clone(&started) });

        let (tx, mut rx) = mpsc::unbounded_channel();
        let agent = Agent::new(
            mock_llm_client(server.uri()),
            Arc::new(tools),
            Arc::new(SkillRegistry::new(vec![], &[])),
            Arc::new(ChannelFrontend { tx }),
            None,
            Some(65536),
            PathBuf::from("."),
            true,
            HashMap::new(),
            MemorySettings {
                mode: MemoryMode::Off,
                dir: PathBuf::from("."),
            },
            None,
        );
        let tc = agent.turn_cancel();
        let watcher = agent.context_watcher();

        let (msg_tx, msg_rx) = mpsc::channel::<FrontendMessage>(8);
        let handle = tokio::spawn(async move { agent.run(msg_rx).await });

        msg_tx
            .send(FrontendMessage::UserInput { text: "跑一下慢工具".into(), attachments: vec![] })
            .await
            .unwrap();

        // 等工具真的在跑，然后在回合内部下刀——这一步是确定性的关键
        for _ in 0..200 {
            if started.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(started.load(Ordering::SeqCst), "工具应已开始执行");
        assert!(tc.cancel(), "回合进行中取消应报告有效");

        // 收集事件直到 TurnComplete（带超时，避免旧缺陷式的永久挂起）
        let mut saw_notice = false;
        let mut saw_complete = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < deadline {
            let ev = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await;
            match ev {
                Ok(Some(AgentEvent::TextDelta(t))) => {
                    if t.contains("已取消本回合") {
                        saw_notice = true;
                    }
                }
                Ok(Some(AgentEvent::TurnComplete)) => {
                    saw_complete = true;
                    break;
                }
                Ok(Some(AgentEvent::Error(e))) => {
                    panic!("取消路径不应产生 Error 事件：{}", e);
                }
                // 其余事件（ToolCallRequested/Result、ThinkingDelta…）是取消
                // 之前正常流程的一部分，继续等下一个
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => break,
            }
        }
        assert!(saw_notice, "必须给用户明确的取消回显");
        assert!(saw_complete, "取消后必须发 TurnComplete 释放会话循环");

        // **核心断言**：没有发起第二次 LLM 调用。旧实现下取消信号排在队尾，
        // 回合会一路跑完（第 2 次请求回填工具结果），这个计数会是 2+。
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "取消后不得再发起下一次 LLM 调用"
        );

        // 快照随之更新，`/context` 与真实状态一致
        let snap = watcher.snapshot().expect("取消后应仍有快照");
        assert_eq!(snap.conversation.rounds, 1);

        drop(msg_tx);
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    }

    // ========================================================================
    // 同步工具能否看到回合取消（子智能体 RFC C6）
    // ========================================================================

    /// 一个**只盯回合级令牌**的同步工具。
    ///
    /// 它按 `ctx.turn_token` 等，等不到就睡满 8 秒。于是 `observed` 是否为真，
    /// 恰好等价于一个问题：同步工具在 execute 期间，能不能看到 `/stop`。
    /// 在此之前答案是不能——`cancel_token` 只对登记进 `pending_tasks` 的异步任务
    /// 生效（`handle_cancel_*` 只 drain 那张表），同步工具的那份令牌无人触发。
    struct TokenWatchingTool {
        started: Arc<std::sync::atomic::AtomicBool>,
        observed: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait]
    impl Tool for TokenWatchingTool {
        fn name(&self) -> &str {
            "token_watch_tool"
        }
        fn description(&self) -> &str {
            "Waits on the turn-level cancellation token"
        }
        fn parameters_schema(&self) -> Value {
            serde_json::json!({"type": "object", "properties": {}})
        }
        fn requires_confirmation(&self) -> bool {
            false
        }
        async fn execute(&self, _args: Value, ctx: &ToolContext) -> Result<ToolResult> {
            use std::sync::atomic::Ordering;
            self.started.store(true, Ordering::SeqCst);
            tokio::select! {
                _ = ctx.turn_token.cancelled() => {
                    self.observed.store(true, Ordering::SeqCst);
                    Ok(ToolResult::success("saw turn cancellation"))
                }
                _ = tokio::time::sleep(Duration::from_secs(8)) => {
                    Ok(ToolResult::error("turn token never fired"))
                }
            }
        }
    }

    /// 端到端钉子：取消发生在**工具批次内部**时，工具自己必须被唤醒。
    ///
    /// 这条专门用来抓"接线接错"的情形——最自然的错误是把 `turn_token` 填成
    /// 一个新的 `CancellationToken::new()`：编译通过、其它取消测试也照样绿
    /// （它们只断言 step 边界的循环头检查点），但同步工具会一路睡到底。
    #[tokio::test]
    async fn sync_tool_observes_turn_cancellation_mid_batch() {
        use std::sync::atomic::Ordering;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let hits = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let hits_for_mock = Arc::clone(&hits);

        let sse = concat!(
            "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"token_watch_tool\",\"arguments\":\"{}\"}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        );

        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(move |_: &wiremock::Request| {
                hits_for_mock.fetch_add(1, Ordering::SeqCst);
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse)
            })
            .mount(&server)
            .await;

        let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut tools = ToolRegistry::new();
        tools.register(TokenWatchingTool {
            started: Arc::clone(&started),
            observed: Arc::clone(&observed),
        });

        let (tx, mut rx) = mpsc::unbounded_channel();
        let agent = Agent::new(
            mock_llm_client(server.uri()),
            Arc::new(tools),
            Arc::new(SkillRegistry::new(vec![], &[])),
            Arc::new(ChannelFrontend { tx }),
            None,
            Some(65536),
            PathBuf::from("."),
            true,
            HashMap::new(),
            MemorySettings {
                mode: MemoryMode::Off,
                dir: PathBuf::from("."),
            },
            None,
        );
        let tc = agent.turn_cancel();
        let (msg_tx, msg_rx) = mpsc::channel::<FrontendMessage>(8);
        let handle = tokio::spawn(async move { agent.run(msg_rx).await });

        msg_tx
            .send(FrontendMessage::UserInput {
                text: "跑一个会等的工具".into(),
                attachments: vec![],
            })
            .await
            .unwrap();

        for _ in 0..200 {
            if started.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(started.load(Ordering::SeqCst), "工具应已开始执行");

        tc.cancel();

        // 工具应在远短于 8 秒的时间内被令牌唤醒，而不是睡到自然醒。
        let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while tokio::time::Instant::now() < deadline && !observed.load(Ordering::SeqCst) {
            // 同时把事件读干净，避免前端通道堆满
            let _ = rx.try_recv();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            observed.load(Ordering::SeqCst),
            "同步工具必须能观察到回合取消；否则长耗时同步工具（子智能体本身）无法被 /stop 掐断"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "取消后不得再发起下一次 LLM 调用"
        );

        drop(msg_tx);
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    }

    // ========================================================================
    // 单回合步数上限（[app] max_steps）
    // ========================================================================

    /// 配置解析：`None` / `Some(0)` 落回默认 20，正数原样生效。
    /// `0` 刻意**不**解释成「无限」——那会让循环体一次都不执行，等于回合空转，
    /// 几乎肯定是笔误而非意图。
    #[test]
    fn max_steps_falls_back_to_default_when_absent_or_zero() {
        let base = || agent_with(text_llm_client());
        assert_eq!(base().max_loop_iterations(), DEFAULT_MAX_LOOP_ITERATIONS);
        assert_eq!(base().with_max_steps(None).max_loop_iterations(), DEFAULT_MAX_LOOP_ITERATIONS);
        assert_eq!(base().with_max_steps(Some(0)).max_loop_iterations(), DEFAULT_MAX_LOOP_ITERATIONS);
        assert_eq!(base().with_max_steps(Some(7)).max_loop_iterations(), 7);
    }

    /// `/context` 的步数分母跟着配置走。旧实现这里读的是硬编码常量，
    /// 宿主改了配置、报告仍在说 20，两边对不上。
    #[test]
    fn report_max_steps_follows_configured_cap() {
        let agent = agent_with(text_llm_client()).with_max_steps(Some(6));
        let report = agent.build_report();
        assert_eq!(report.conversation.max_steps, 6);
        assert_eq!(report.conversation.steps_this_turn, 0);
    }

    /// 一个「永远只要求调用工具」的 mock 服务商，用来把回合逼到步数上限。
    /// 返回的 SSE 与取消测试同构，只是工具名换成会立刻成功的 `slow_tool`。
    fn sse_one_tool_call() -> String {
        concat!(
            "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"slow_tool\",\"arguments\":\"{}\"}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        )
        .to_string()
    }

    async fn spawn_capped_agent(
        server_uri: String,
        max_steps: Option<usize>,
        skills: Vec<crate::skill::Skill>,
    ) -> (
        mpsc::Sender<FrontendMessage>,
        mpsc::UnboundedReceiver<AgentEvent>,
        ContextWatcher,
        tokio::task::JoinHandle<()>,
    ) {
        let mut tools = ToolRegistry::new();
        tools.register(SlowTool {
            started: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        });
        let (tx, rx) = mpsc::unbounded_channel();
        let agent = Agent::new(
            mock_llm_client(server_uri),
            Arc::new(tools),
            Arc::new(SkillRegistry::new(skills, &[])),
            Arc::new(ChannelFrontend { tx }),
            None,
            Some(65536),
            PathBuf::from("."),
            true,
            HashMap::new(),
            MemorySettings {
                mode: MemoryMode::Off,
                dir: PathBuf::from("."),
            },
            None,
        )
        .with_max_steps(max_steps);
        let watcher = agent.context_watcher();
        let (msg_tx, msg_rx) = mpsc::channel::<FrontendMessage>(8);
        let handle = tokio::spawn(async move { agent.run(msg_rx).await });
        (msg_tx, rx, watcher, handle)
    }

    /// 从事件流里收集到 TurnComplete 为止的分类结果（带超时，防旧缺陷式挂起）。
    async fn drain_until_complete(
        rx: &mut mpsc::UnboundedReceiver<AgentEvent>,
    ) -> (Vec<String>, Vec<String>, bool) {
        let mut hints: Vec<String> = Vec::new();
        let mut errors: Vec<String> = Vec::new();
        let mut saw_complete = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_secs(10), rx.recv()).await {
                Ok(Some(AgentEvent::TextDelta(t))) => {
                    if t.contains("步数上限") {
                        hints.push(t);
                    }
                }
                Ok(Some(AgentEvent::Error(e))) => errors.push(e.to_string()),
                Ok(Some(AgentEvent::TurnComplete)) => {
                    saw_complete = true;
                    break;
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
        (hints, errors, saw_complete)
    }

    /// 端到端：触顶必须以**提示 + TurnComplete** 收尾，而不是内部错误。
    ///
    /// 旧行为是发 `AgentEvent::Error(InternalError("Max iterations reached (20)"))`，
    /// 各前端一律渲染成「❌ Error: Agent internal error: …」，用户以为出了故障；
    /// 实际上只是步数用完，且最后那批工具结果都已写进历史。
    #[tokio::test]
    async fn iteration_cap_ends_turn_with_hint_not_error() {
        use std::sync::atomic::Ordering;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let hits = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let hits_for_mock = Arc::clone(&hits);
        let body = sse_one_tool_call();

        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(move |_: &wiremock::Request| {
                hits_for_mock.fetch_add(1, Ordering::SeqCst);
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(body.clone())
            })
            .mount(&server)
            .await;

        // 每步 1 次工具调用：3 步共 3 次，远低于 max_tool_calls_per_turn 默认 30，
        // 确保撞的是**步数**闸门而不是工具数闸门。
        let (msg_tx, mut rx, watcher, handle) =
            spawn_capped_agent(server.uri(), Some(3), vec![]).await;
        msg_tx
            .send(FrontendMessage::UserInput {
                text: "一直做下去".into(),
                attachments: vec![],
            })
            .await
            .unwrap();

        let (hints, errors, saw_complete) = drain_until_complete(&mut rx).await;
        assert!(
            errors.is_empty(),
            "触顶是安全闸门，不得再发 Error 事件：{errors:?}"
        );
        assert_eq!(hints.len(), 1, "应恰好一条触顶提示，实际 {hints:?}");
        assert!(hints[0].contains("回复「继续」"), "提示要告诉用户下一步怎么办");
        assert!(saw_complete, "触顶后必须发 TurnComplete 释放会话循环");

        // 核心断言：LLM 恰好被请求 3 次——配置的上限真的生效（旧代码写死 20，
        // 且 `[app] max_steps` 从来没被读过）。
        assert_eq!(hits.load(Ordering::SeqCst), 3, "[app] max_steps 未生效");

        // 回合计数随之落定，`/context` 不会停在触顶前的旧值。
        let snap = watcher.snapshot().expect("触顶后应仍有快照");
        assert_eq!(snap.conversation.max_steps, 3);
        assert_eq!(snap.conversation.steps_this_turn, 3);

        drop(msg_tx);
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    }

    /// 技能回合（`run_skill_turn`）此前有**第二份裸字面量 20**，与主循环各走各的。
    /// 现在两处同源：配置改成 2，技能路径也必须在 2 步收尾。
    #[tokio::test]
    async fn skill_turn_shares_the_configured_step_cap() {
        use std::sync::atomic::Ordering;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let hits = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let hits_for_mock = Arc::clone(&hits);
        let body = sse_one_tool_call();

        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(move |_: &wiremock::Request| {
                hits_for_mock.fetch_add(1, Ordering::SeqCst);
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(body.clone())
            })
            .mount(&server)
            .await;

        let skill = crate::skill::Skill {
            frontmatter: crate::skill::SkillFrontmatter {
                name: "loop-skill".into(),
                description: "Keeps calling tools".into(),
                version: "1.0.0".into(),
                triggers: vec!["/go".into()],
                tools_required: vec![],
                enabled: true,
            },
            content: "do the thing".into(),
            source_path: PathBuf::from("test.md"),
        };

        let (msg_tx, mut rx, _watcher, handle) =
            spawn_capped_agent(server.uri(), Some(2), vec![skill]).await;
        msg_tx
            .send(FrontendMessage::UserInput {
                text: "/go".into(),
                attachments: vec![],
            })
            .await
            .unwrap();

        let (hints, errors, saw_complete) = drain_until_complete(&mut rx).await;
        assert!(errors.is_empty(), "技能回合触顶同样不该报内部错误：{errors:?}");
        assert_eq!(hints.len(), 1, "技能回合应有触顶提示，实际 {hints:?}");
        assert!(saw_complete);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            2,
            "技能回合应复用 [app] max_steps"
        );

        drop(msg_tx);
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    }

    /// M2: with_schedule appends the discipline section to the system prompt
    /// exactly once, even when called twice.
    #[test]
    fn with_schedule_appends_prompt_section_idempotently() {
        let ctx = crate::schedule::ScheduleContext {
            store: crate::schedule::ScheduleStore::open_in_memory().unwrap(),
            wake: Arc::new(tokio::sync::Notify::new()),
            settings: crate::schedule::ScheduleSettings::default(),
            binding: crate::schedule::ScheduleBinding {
                source: "gui".into(),
                namespace: String::new(),
                session_id: "s".into(),
                chat_id: None,
            },
        };
        let agent = agent_with(text_llm_client())
            .with_schedule(ctx.clone())
            .with_schedule(ctx);
        let session = agent.sessions.get(&agent.default_session_id).unwrap();
        match &session.history[0] {
            ChatCompletionRequestMessage::System(sys) => match &sys.content {
                async_openai::types::chat::ChatCompletionRequestSystemMessageContent::Text(t) => {
                    assert_eq!(t.matches("## Scheduled tasks (计划任务)").count(), 1);
                    assert!(t.contains("EXPLICITLY"));
                }
                _ => panic!("expected text system content"),
            },
            _ => panic!("expected system message first"),
        }
    }

    fn att(content_type: &str, filename: Option<&str>, url: &str, local: Option<PathBuf>) -> MediaAttachment {
        MediaAttachment {
            content_type: content_type.to_string(),
            url: url.to_string(),
            filename: filename.map(|s| s.to_string()),
            size: Some(1024),
            width: None,
            height: None,
            local_path: local,
        }
    }

    fn tiny_png() -> Vec<u8> {
        let img = image::RgbImage::from_pixel(8, 8, image::Rgb([10, 20, 30]));
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut buf, image::ImageFormat::Png)
            .unwrap();
        buf.into_inner()
    }

    /// Concatenated text parts of a built user message.
    fn user_text(msg: &ChatCompletionRequestMessage) -> String {
        match msg {
            ChatCompletionRequestMessage::User(u) => match &u.content {
                ChatCompletionRequestUserMessageContent::Text(t) => t.clone(),
                ChatCompletionRequestUserMessageContent::Array(parts) => parts
                    .iter()
                    .filter_map(|p| match p {
                        ChatCompletionRequestUserMessageContentPart::Text(t) => Some(t.text.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            },
            _ => panic!("expected user message"),
        }
    }

    fn image_parts(msg: &ChatCompletionRequestMessage) -> usize {
        match msg {
            ChatCompletionRequestMessage::User(u) => match &u.content {
                ChatCompletionRequestUserMessageContent::Array(parts) => parts
                    .iter()
                    .filter(|p| matches!(p, ChatCompletionRequestUserMessageContentPart::ImageUrl(_)))
                    .count(),
                _ => 0,
            },
            _ => 0,
        }
    }

    /// One-shot HTTP server serving `body` (close-delimited, no length header).
    async fn spawn_png_server(body: Vec<u8>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let mut acc: Vec<u8> = Vec::new();
                loop {
                    match sock.read(&mut buf).await {
                        Ok(0) => break,
                        Ok(n) => {
                            acc.extend_from_slice(&buf[..n]);
                            if acc.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                let _ = sock.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await;
                let _ = sock.write_all(&body).await;
                let _ = sock.shutdown().await;
            }
        });
        format!("http://{}/img.png", addr)
    }

    #[tokio::test]
    async fn text_model_annotates_each_attachment_exactly_once() {
        let agent = agent_with(text_llm_client()); // working_dir = "."
        let attachments = vec![
            att(
                "text/csv",
                Some("对账单.csv"),
                "http://127.0.0.1:1/a.csv",
                Some(PathBuf::from("./media/对账单.csv")),
            ),
            att("image/png", Some("photo.png"), "http://127.0.0.1:1/b.png", None),
        ];
        let msg = agent.build_user_message("看看这个", &attachments).await;
        let text = user_text(&msg);
        assert_eq!(text.matches("[用户发送了").count(), 2, "text: {}", text);
        assert_eq!(text.matches("对账单.csv").count(), 2, "filename + local path: {}", text);
        assert!(text.contains("本地路径: media/对账单.csv"), "text: {}", text);
        assert!(text.contains("photo.png"));
        assert!(text.starts_with("看看这个"));
        assert_eq!(image_parts(&msg), 0);
    }

    #[tokio::test]
    async fn vision_model_annotates_non_image_exactly_once() {
        let dir = tempfile::tempdir().unwrap();
        let img_path = dir.path().join("photo.png");
        tokio::fs::write(&img_path, tiny_png()).await.unwrap();
        let agent = agent_with(vision_llm_client());
        let attachments = vec![
            att("text/csv", Some("对账单.csv"), "http://127.0.0.1:1/a.csv", None),
            att("image/png", Some("photo.png"), "http://127.0.0.1:1/b.png", Some(img_path)),
        ];
        let msg = agent.build_user_message("看看这个", &attachments).await;
        let text = user_text(&msg);
        assert_eq!(text.matches("[用户发送了").count(), 1, "text: {}", text);
        assert!(text.contains("对账单.csv"));
        assert!(!text.contains("photo.png"), "image must not be annotated when encoded");
        assert_eq!(image_parts(&msg), 1);
    }

    #[tokio::test]
    async fn vision_encodes_from_local_copy_when_url_is_dead() {
        // Acceptance M1+M2: CDN expired / offline, local copy on disk → vision works.
        let dir = tempfile::tempdir().unwrap();
        let img_path = dir.path().join("photo.png");
        tokio::fs::write(&img_path, tiny_png()).await.unwrap();
        let agent = agent_with(vision_llm_client());
        let attachments = vec![att(
            "image/png",
            Some("photo.png"),
            "http://127.0.0.1:1/expired.png",
            Some(img_path),
        )];
        let msg = agent.build_user_message("", &attachments).await;
        assert_eq!(image_parts(&msg), 1);
        assert!(!user_text(&msg).contains("[用户发送了"));
    }

    #[tokio::test]
    async fn vision_falls_back_to_url_when_local_copy_is_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        let bad_path = dir.path().join("corrupt.png");
        tokio::fs::write(&bad_path, b"not an image").await.unwrap();
        let url = spawn_png_server(tiny_png()).await;
        let agent = agent_with(vision_llm_client());
        let attachments = vec![att("image/png", Some("photo.png"), &url, Some(bad_path))];
        let msg = agent.build_user_message("", &attachments).await;
        assert_eq!(image_parts(&msg), 1, "URL fallback must encode the image");
        assert!(!user_text(&msg).contains("[用户发送了"));
    }

    #[tokio::test]
    async fn vision_degrades_to_description_when_local_and_url_both_fail() {
        let dir = tempfile::tempdir().unwrap();
        let bad_path = dir.path().join("corrupt.png");
        tokio::fs::write(&bad_path, b"not an image").await.unwrap();
        let agent = agent_with(vision_llm_client());
        let attachments = vec![att(
            "image/png",
            Some("photo.png"),
            "http://127.0.0.1:1/dead.png",
            Some(bad_path),
        )];
        let msg = agent.build_user_message("", &attachments).await;
        assert_eq!(image_parts(&msg), 0);
        let text = user_text(&msg);
        assert_eq!(text.matches("[用户发送了").count(), 1);
        assert!(text.contains("photo.png"));
    }

    /// Regression test for the DeepSeek 400 "insufficient tool messages
    /// following tool_calls message": when a parallel tool-call batch returns
    /// images, the injected multimodal user message(s) must come AFTER all
    /// tool messages of the batch, never between them.
    #[tokio::test]
    async fn parallel_image_tool_results_keep_tool_messages_contiguous() {
        let mut tools = ToolRegistry::new();
        tools.register(ImageTool);
        let mut agent = Agent::new(
            vision_llm_client(),
            Arc::new(tools),
            Arc::new(SkillRegistry::new(vec![], &[])),
            Arc::new(NoopFrontend),
            None,
            None,
            PathBuf::from("."),
            true,
            HashMap::new(),
            MemorySettings {
                mode: MemoryMode::Off,
                dir: PathBuf::from("."),
            },
            None,
        );

        let session_id = agent.default_session_id.clone();
        let calls = vec![tool_call("call_0"), tool_call("call_1"), tool_call("call_2")];
        let executed = agent.execute_tool_calls(&session_id, &calls).await.unwrap();
        assert_eq!(executed, 3);

        let session = agent.sessions.get(&session_id).unwrap();
        // History layout: [system, tool, tool, tool, user(images)]. The
        // system prompt is message 0; skip it.
        assert_eq!(session.history.len(), 5, "3 tool messages + 1 image user message");
        let kinds: Vec<&str> = session
            .history
            .iter()
            .skip(1)
            .map(|m| match m {
                ChatCompletionRequestMessage::Tool(_) => "tool",
                ChatCompletionRequestMessage::User(_) => "user",
                ChatCompletionRequestMessage::Assistant(_) => "assistant",
                _ => "other",
            })
            .collect();
        assert_eq!(
            kinds,
            vec!["tool", "tool", "tool", "user"],
            "tool responses must be contiguous after the assistant tool_calls \
             message; image user message(s) go after the batch"
        );
    }

    /// 构造一条带 base64 图片的多模态 user 消息（模拟 build_image_user_message
    /// / build_multimodal_message 的产物）。
    fn image_user_message(text: &str, image_count: usize) -> ChatCompletionRequestMessage {
        let mut parts = vec![ChatCompletionRequestUserMessageContentPart::Text(
            ChatCompletionRequestMessageContentPartText {
                text: text.to_string(),
                prompt_cache_breakpoint: None,
            },
        )];
        for _ in 0..image_count {
            parts.push(ChatCompletionRequestUserMessageContentPart::ImageUrl(
                ChatCompletionRequestMessageContentPartImage {
                    image_url: ImageUrl {
                        url: "data:image/png;base64,Zm9v".to_string(),
                        detail: None,
                    },
                    prompt_cache_breakpoint: None,
                },
            ));
        }
        ChatCompletionRequestMessage::User(ChatCompletionRequestUserMessage {
            content: ChatCompletionRequestUserMessageContent::Array(parts),
            name: None,
        })
    }

    fn plain_user_message() -> ChatCompletionRequestMessage {
        ChatCompletionRequestMessage::User(ChatCompletionRequestUserMessage {
            content: ChatCompletionRequestUserMessageContent::Text("普通消息".to_string()),
            name: None,
        })
    }

    fn history_user_text(msg: &ChatCompletionRequestMessage) -> String {
        match msg {
            ChatCompletionRequestMessage::User(u) => match &u.content {
                ChatCompletionRequestUserMessageContent::Text(t) => t.clone(),
                _ => panic!("expected Text content after downgrade"),
            },
            _ => panic!("expected User message"),
        }
    }

    #[test]
    fn downgrade_history_images_replaces_base64_with_placeholder() {
        let mut history = vec![
            image_user_message("[工具返回的图片] a.png, b.png", 2),
            plain_user_message(),
        ];
        let n = downgrade_history_images(&mut history);
        assert_eq!(n, 1, "exactly one image-bearing message downgraded");
        let text = history_user_text(&history[0]);
        assert!(
            text.contains("[工具返回的图片] a.png, b.png"),
            "original text part must survive, got: {text}"
        );
        assert!(text.contains("2"), "placeholder should mention image count");
        assert!(
            !text.contains("base64"),
            "no base64 payload may remain in history, got: {text}"
        );
    }

    #[test]
    fn downgrade_image_only_message_produces_placeholder_text() {
        // Message built with an empty text part: downgrade must still yield
        // non-empty text content, never an empty string.
        let mut history = vec![image_user_message("", 1)];
        let n = downgrade_history_images(&mut history);
        assert_eq!(n, 1);
        let text = history_user_text(&history[0]);
        assert!(!text.trim().is_empty(), "placeholder text must be non-empty");
    }

    #[test]
    fn downgrade_history_images_keeps_plain_messages_untouched() {
        let mut history = vec![plain_user_message(), plain_user_message()];
        let n = downgrade_history_images(&mut history);
        assert_eq!(n, 0);
        assert_eq!(history_user_text(&history[0]), "普通消息");
    }

    #[test]
    fn downgrade_history_images_is_idempotent() {
        let mut history = vec![image_user_message("[工具返回的图片] a.png", 1)];
        assert_eq!(downgrade_history_images(&mut history), 1);
        assert_eq!(
            downgrade_history_images(&mut history),
            0,
            "second pass must find nothing and append no extra note"
        );
    }

    // ------------------------------------------------------------------
    // chunk_deltas: thinking/text projection matrix (子木 R7 acceptance 2,
    // equivalent form — see docs/robit-design-thinking-output.md §D3)
    // ------------------------------------------------------------------

    fn chunk(content: &str, reasoning: Option<&str>) -> robit_ai::StreamChunk {
        let raw = format!(
            r#"{{"id":"c1","object":"chat.completion.chunk","created":1,"model":"m","choices":[{{"index":0,"delta":{{"content":"{content}"}},"finish_reason":null}}]}}"#
        );
        robit_ai::StreamChunk {
            response: serde_json::from_str(&raw).expect("frame parses"),
            reasoning: reasoning.map(str::to_string),
        }
    }

    #[test]
    fn chunk_deltas_thinking_only_frame() {
        // DashScope thinking phase: content:"" shell + reasoning text.
        let c = chunk("", Some("思考甲"));
        let (thinking, text) = chunk_deltas(&c);
        assert_eq!(thinking, Some("思考甲"));
        assert_eq!(text, None, "empty content shell must not become a TextDelta");
    }

    #[test]
    fn chunk_deltas_text_only_frame() {
        let c = chunk("正文乙", None);
        let (thinking, text) = chunk_deltas(&c);
        assert_eq!(thinking, None);
        assert_eq!(text, Some("正文乙"));
    }

    #[test]
    fn chunk_deltas_same_frame_mixed() {
        let c = chunk("正文", Some("思考"));
        let (thinking, text) = chunk_deltas(&c);
        assert_eq!(thinking, Some("思考"));
        assert_eq!(text, Some("正文"));
    }

    #[test]
    fn chunk_deltas_filters_empty_strings_both_sides() {
        let c = chunk("", Some(""));
        let (thinking, text) = chunk_deltas(&c);
        assert_eq!(thinking, None);
        assert_eq!(text, None);
    }

    #[test]
    fn chunk_deltas_usage_tail_frame_is_silent() {
        // Final usage chunk: no choices at all → no display deltas.
        let raw = r#"{"id":"c1","object":"chat.completion.chunk","created":1,"model":"m","choices":[],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#;
        let c = robit_ai::StreamChunk {
            response: serde_json::from_str(raw).expect("frame parses"),
            reasoning: None,
        };
        let (thinking, text) = chunk_deltas(&c);
        assert_eq!(thinking, None);
        assert_eq!(text, None);
    }

    // ------------------------------------------------------------------
    // LLM-call timeouts + retry (2026-11-25 robit-qq hang incident)
    // ------------------------------------------------------------------

    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Text-model client pointed at a test server URL.
    fn llm_client_at(base_url: &str) -> Arc<LlmClient> {
        let config = RobitConfig {
            default_model: Some("test/text".to_string()),
            providers: HashMap::from([(
                "test".to_string(),
                ProviderConfig {
                    name: Some("Test".to_string()),
                    base_url: base_url.to_string(),
                    api_key: "sk-test".to_string(),
                    models: vec![ModelConfig {
                        id: "text".to_string(),
                        name: Some("Text".to_string()),
                        context_window: None,
                        max_output_tokens: None,
                        temperature: None,
                        max_tokens: None,
                        supports_images: Some(false),
                        supports_tools: Some(true),
                        thinking: None,
                    }],
                },
            )]),
            app: None,
            channels: None,
            default_image_model: None,
            image_providers: HashMap::new(),
            default_vision_model: None,
        };
        Arc::new(LlmClient::from_config(&config, None).unwrap())
    }

    /// TCP server that accepts connections but never sends a byte — the
    /// "silently dropped keep-alive / stalled provider" shape from the
    /// incident log. Returns its address and an accept counter.
    async fn blackhole_server() -> (std::net::SocketAddr, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let c = Arc::clone(&count);
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                c.fetch_add(1, Ordering::SeqCst);
                held.push(sock); // keep the connection open and silent
            }
        });
        (addr, count)
    }

    fn fast_retry_settings() -> RetrySettings {
        RetrySettings {
            max_retries: 1,
            initial_backoff_ms: 10,
            max_backoff_ms: 20,
            first_byte_timeout_secs: 1,
            stream_idle_timeout_secs: 1,
        }
    }

    fn push_user_message(agent: &mut Agent, text: &str) {
        let sid = agent.default_session_id.clone();
        agent
            .sessions
            .get_mut(&sid)
            .unwrap()
            .history
            .push(ChatCompletionRequestMessage::User(
                ChatCompletionRequestUserMessage {
                    content: text.to_string().into(),
                    name: None,
                },
            ));
    }

    /// Hang #2 from the incident: the provider never answers the request.
    /// Stream creation must time out, retry once (backoff), then surface a
    /// Timeout error instead of blocking the session loop forever.
    #[tokio::test]
    async fn hung_stream_creation_times_out_retries_then_errors() {
        let (addr, accepts) = blackhole_server().await;
        let mut agent = agent_with(llm_client_at(&format!("http://{addr}/v1")))
            .with_retry_settings(fast_retry_settings());
        push_user_message(&mut agent, "hi");
        let sid = agent.default_session_id.clone();

        let started = std::time::Instant::now();
        let err = agent.run_one_step(&sid).await.unwrap_err();
        assert!(
            matches!(err, AgentError::LlmError(LlmError::Timeout { .. })),
            "expected Timeout, got: {err:?}"
        );
        // Initial attempt + 1 retry = 2 connections, each cut after ~1s.
        assert_eq!(accepts.load(Ordering::SeqCst), 2, "retry must have happened");
        assert!(started.elapsed() >= Duration::from_secs(2));
    }

    /// Hang #1 from the incident: headers + one chunk arrive, then the SSE
    /// stream goes silent. The idle timeout must fire; because text was
    /// already streamed to the frontend, NO retry may happen (it would
    /// duplicate user-visible output).
    #[tokio::test]
    async fn silent_mid_stream_times_out_without_retry_after_output() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let c = Arc::clone(&accepts);
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((mut sock, _)) = listener.accept().await {
                c.fetch_add(1, Ordering::SeqCst);
                // Read the full request (headers + body) before responding,
                // like a real server; responding mid-send upsets the client.
                let mut buf: Vec<u8> = Vec::new();
                let mut tmp = [0u8; 4096];
                let header_end = loop {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break None;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break Some(pos + 4);
                    }
                };
                if let Some(he) = header_end {
                    let head = String::from_utf8_lossy(&buf[..he]).to_lowercase();
                    let content_len = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    while buf.len() < he + content_len {
                        let n = sock.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let frame = "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\n";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n{:x}\r\n{}\r\n",
                        frame.len(),
                        frame
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.flush().await;
                }
                held.push(sock); // then go silent, keeping the stream open
            }
        });

        let mut agent = agent_with(llm_client_at(&format!("http://{addr}/v1")))
            .with_retry_settings(RetrySettings {
                max_retries: 2, // budget exists, but the output gate must block it
                ..fast_retry_settings()
            });
        push_user_message(&mut agent, "hi");
        let sid = agent.default_session_id.clone();

        let started = std::time::Instant::now();
        let err = agent.run_one_step(&sid).await.unwrap_err();
        assert!(
            matches!(err, AgentError::LlmError(LlmError::Timeout { .. })),
            "expected Timeout, got: {err:?}"
        );
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            1,
            "no retry allowed after partial output was streamed"
        );
        assert!(started.elapsed() >= Duration::from_secs(1));
    }
}
