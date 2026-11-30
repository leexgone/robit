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
