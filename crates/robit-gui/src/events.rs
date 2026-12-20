#[allow(unused_imports)]
pub use robit_agent::storage::{MessageData, SessionInfo, ToolCallInfoData};
use serde::Serialize;

// ============================================================================
// Schedule management DTOs (exposed to React via Tauri commands)
// ============================================================================

/// A scheduled task summary for the management panel.
#[derive(Debug, Clone, Serialize)]
pub struct ScheduleTaskDto {
    pub id: String,
    pub title: String,
    pub prompt: String,
    pub schedule: serde_json::Value,
    pub timezone: String,
    pub status: String,
    pub max_runs: Option<u32>,
    pub run_count: u32,
    pub next_run_at: Option<String>,
    pub last_run_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// A single run record for the management panel.
#[derive(Debug, Clone, Serialize)]
pub struct ScheduleRunDto {
    pub id: i64,
    pub scheduled_at: String,
    pub fired_at: String,
    pub catch_up: bool,
    pub status: String,
    pub error: Option<String>,
}

/// Events pushed from Rust backend to React frontend via Tauri events.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type")]
pub enum UiEvent {
    /// Streaming text delta from LLM response.
    TextDelta { session_id: String, delta: String },
    /// Streaming thinking/reasoning delta (display-only; not persisted to the
    /// session database — same lifecycle as the streaming buffer itself).
    ThinkingDelta { session_id: String, delta: String },
    /// LLM requested a tool call.
    ToolCallRequested {
        session_id: String,
        tool_call_id: String,
        name: String,
        arguments: String,
        requires_confirm: bool,
    },
    /// Tool execution completed.
    ToolCallResult {
        session_id: String,
        tool_call_id: String,
        content: String,
        is_error: bool,
        /// 工具只是**已提交**（异步任务的 pending 占位，如生图、派发子智能体），结果尚未产生。
        /// 不带这个字段时前端只能把它当终态渲染，卡片于是显示成"已完成"——这是假信息，
        /// 真正的终态由随后的 `AsyncToolCompleted` 送达。Rust 侧来源见
        /// `robit-agent` 的 `ToolResult::is_pending`。
        is_pending: bool,
    },
    /// 一次工具确认**不是**由用户点按钮结束的：等待超时，或 responder 被摘走
    /// （判据与时长见 `frontend.rs` 的 `CONFIRM_TIMEOUT`）。
    ///
    /// 为什么需要独立一帧而不是复用 `ToolCallResult`：Allow/Deny 按钮条的显示条件
    /// 是 `status === "awaiting_confirmation"`（`ui/src/components/ToolCard.tsx:172`），
    /// 而无人应答时 Rust 侧已经放弃等待了，前端却还挂着一组点了只会静默失败的按钮
    /// ——`confirm_tool` 找不到 key 就直接返回（`commands.rs:270-275`）。React 收到
    /// 本帧即把卡片收口为 `rejected` 并显示原因，并且不再让随后那条合成的
    /// `ToolCallResult` 把它盖回 `error`（见 `ui/src/App.tsx` 的 `isRejectedCard`）。
    ///
    /// 事件桥侧走 `state.rs` 的 `_` 兜底臂转发，**不写数据库**：`update_tool_message`
    /// 会把同一 `tool_call_id` 的 assistant 行与 tool 行一起覆盖（两行共用该键，见
    /// `state.rs` 的 ToolCallRequested 落库段），为一条瞬时状态去动它风险更大；紧随
    /// 其后的 `ToolCallResult` 会把终态写进去，所以档案不会停在可点按钮的形状。
    ConfirmationExpired {
        session_id: String,
        tool_call_id: String,
        message: String,
    },
    /// 子智能体里程碑（子智能体 RFC §6.5 的转译事件）。
    ///
    /// `session_id` 是**必带**的：`AgentEvent` 本身不带会话归属（RFC C1），
    /// `GuiFrontend` 每个分支都在补它（`frontend.rs` 的各 `session_id: self.session_id`），
    /// 它是事件层唯一能区分会话的字段——少了它，多会话并行时前端无法把这帧路由回
    /// 正确的会话。`parent_tool_call_id` 是父子归属键：React（M2）据此把子的活动挂到
    /// 对应那次 `subagent` 调用的卡片下。
    ///
    /// `phase` 是上游 `SubAgentPhase` 的小写名（`started` / `activity` / `completed` /
    /// `failed` / `cancelled` / `timeout`）。GUI 侧刻意不再镜像一个枚举：那会造出
    /// 第二份真相，与子智能体 RFC §5.1「唯一状态源」的纪律相反。
    ///
    /// **M1 只发不渲染**：`ui/src/App.tsx` 的 switch 里没有对应分支，本帧到前端即被
    /// 丢弃（无副作用）。渲染 + 卡片内折叠过程区属于 M2（RFC §9 M2 的 GUI 项）。
    SubagentUpdate {
        session_id: String,
        parent_tool_call_id: String,
        subagent_id: String,
        label: String,
        phase: String,
        summary: String,
    },
    /// Current turn is complete.
    TurnComplete { session_id: String },
    /// An error occurred.
    Error { session_id: String, message: String },
    /// A skill was triggered.
    SkillTriggered {
        session_id: String,
        name: String,
        description: String,
    },
    /// Session title was updated (auto-renamed or manual rename).
    SessionRenamed { session_id: String, title: String },
    /// An async background task completed. The agent has already reinjected
    /// the result and woken the LLM; the frontend may use this to update a
    /// task-progress panel (currently best-effort / future work on the UI side).
    AsyncToolCompleted {
        session_id: String,
        task_id: String,
        tool_call_id: String,
        is_error: bool,
    },
    /// A scheduled task fired; its wrapped prompt was archived as a user row
    /// (source="scheduler") and the turn is streaming. The UI refreshes the
    /// message list and shows a notice.
    ScheduledTaskFired {
        session_id: String,
        task_id: String,
        title: String,
    },
    /// `/context` 只读自省报告（Agent 侧兜底拦截的回执；主路径是前端直接调
    /// `get_context` command 读快照，见 commands.rs）。
    ///
    /// `report` 透传 `ContextReport` 的 JSON 原样，而非在 GUI 侧重抄一遍 DTO：
    /// agent 侧 `#[non_exhaustive]` + `Serialize` 加字段时这里无需跟改，
    /// React 只声明用到的字段（`ui/src/lib/types.ts`）。
    ContextInfo {
        session_id: String,
        mode: String,
        report: serde_json::Value,
    },
}

/// Non-sensitive configuration exposed to the frontend.
#[derive(Debug, Clone, Serialize)]
pub struct ConfigInfo {
    pub model: String,
    /// Image generation model ID (e.g. "wan2.7-image-pro"), if configured.
    pub image_model: Option<String>,
    pub version: String,
    pub tools_enabled: usize,
    pub tools_total: usize,
    pub skills_enabled: usize,
    pub skills_total: usize,
    pub auto_approve: bool,
    pub working_dir: String,
    pub tool_names: Vec<String>,
    pub skill_names: Vec<String>,
}
