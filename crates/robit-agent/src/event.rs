//! Agent event and message types for Frontend <-> Agent communication.

use crate::tool::ToolResult;

/// Unique session identifier (UUID v4).
pub type SessionId = String;

/// Create a new random session ID.
pub fn new_session_id() -> SessionId {
    uuid::Uuid::new_v4().to_string()
}

/// A media attachment (image, file, etc.) included in a user message.
#[derive(Debug, Clone)]
pub struct MediaAttachment {
    /// MIME type (e.g. "image/jpeg", "application/pdf").
    pub content_type: String,
    /// URL to access the media.
    pub url: String,
    /// Original filename if available.
    pub filename: Option<String>,
    /// File size in bytes if available.
    pub size: Option<u64>,
    /// Image width in pixels if available.
    pub width: Option<u32>,
    /// Image height in pixels if available.
    pub height: Option<u32>,
    /// Local copy saved by the host (e.g. the bot manager's media directory).
    /// `None` when no local copy exists (GUI/TUI paths, or download failed).
    /// Encoding prefers this over `url` so CDN expiry cannot break vision.
    pub local_path: Option<std::path::PathBuf>,
}

impl MediaAttachment {
    /// Whether this attachment is an image.
    pub fn is_image(&self) -> bool {
        self.content_type.starts_with("image/")
    }

    /// A human-readable description for the LLM (no local path).
    ///
    /// Single source of truth for attachment annotation: the agent appends it
    /// to model-bound text exactly once (`build_user_message`); the bot manager
    /// reuses it for archive text and session titles.
    pub fn describe(&self) -> String {
        self.describe_inner(None)
    }

    /// Like [`describe`](Self::describe), but appends the saved local copy as
    /// `本地路径: <path>` when `local_path` is set — the hook that lets the
    /// model point host domain tools at the file (M1 completion). The path is
    /// rendered relative to `base` (the working directory) when it lives under
    /// it, falling back to the absolute form otherwise.
    pub fn describe_with_local(&self, base: Option<&std::path::Path>) -> String {
        self.describe_inner(base)
    }

    fn describe_inner(&self, base: Option<&std::path::Path>) -> String {
        let filename = self
            .filename
            .as_deref()
            .unwrap_or_else(|| if self.is_image() { "image" } else { "file" });
        let type_desc = if self.is_image() { "图片" } else { "文件" };
        let size_str = self
            .size
            .map(|s| format!(" ({:.1}KB)", s as f64 / 1024.0))
            .unwrap_or_default();
        let local_str = match &self.local_path {
            Some(path) => {
                let display = base
                    .and_then(|b| path.strip_prefix(b).ok())
                    .unwrap_or(path.as_path());
                format!(", 本地路径: {}", display.display())
            }
            None => String::new(),
        };
        format!("[用户发送了{}: {}{}{}]", type_desc, filename, size_str, local_str)
    }
}

/// Events pushed from Agent to Frontend.
#[derive(Debug)]
pub enum AgentEvent {
    /// Streaming text delta from LLM response.
    TextDelta(String),

    /// Streaming thinking/reasoning delta (`delta.reasoning_content` from
    /// thinking models). Display-only: never written back to session history
    /// and never counted into response text. May arrive before or interleaved
    /// with `TextDelta` in the same assistant segment; there is no explicit
    /// end marker — consumers close any open thinking segment on
    /// `TurnComplete` (rendering layers may additionally close on the first
    /// `TextDelta`/`ToolCallRequested`). Frontends that do not render
    /// thinking may safely ignore this event.
    ThinkingDelta(String),

    /// LLM requested a tool call. Frontend should display and optionally wait for confirmation.
    ToolCallRequested {
        tool_call_id: String,
        name: String,
        arguments: String,
    },

    /// Tool execution completed with result.
    ToolCallResult {
        tool_call_id: String,
        result: ToolResult,
    },

    /// Current turn is complete (LLM finished responding, no more tool calls).
    TurnComplete,

    /// An error occurred during agent execution.
    Error(crate::error::AgentError),

    /// A skill was triggered. Frontend can display this as a system notice.
    SkillTriggered { name: String, description: String },

    /// An async background task finished (success, failure, or cancellation).
    /// `result` is the final outcome, already reinjected into the conversation
    /// as a system-notification message, and the LLM is being woken to act on
    /// it. Frontends use this to update task-progress UI; no further action is
    /// required for the conversation itself.
    ///
    /// Task *start* is signalled by the regular `ToolCallResult` event whose
    /// `result.is_pending` is `true` (with `result.pending_task_id` set).
    AsyncToolCompleted {
        task_id: String,
        tool_call_id: String,
        result: ToolResult,
    },

    /// A scheduled task fired and its wrapped prompt is being delivered as a
    /// user turn (计划任务 RFC). Frontends may render a system notice; the
    /// turn itself streams via the usual TextDelta/ToolCall events. Frontends
    /// without schedule support may safely ignore this event.
    ScheduledTaskFired { task_id: String, title: String },

    /// 子智能体进展（子智能体 RFC §6.5）。
    ///
    /// **唯一**合法的父子可见性通道。存在理由是 `AgentEvent` 不带会话归属字段
    /// （RFC C1）：子 Agent 自己的 `TextDelta` / `TurnComplete` 若原样进父事件流，
    /// 父的正文会被拼上子的话、父的会话状态更会被打成"已空闲"。所以子的原始事件
    /// 在 `SubAgentFrontend` 里就地消化，只有**转译后的里程碑**以本变体外发，
    /// 且自带 `parent_tool_call_id` 作归属键——前端据此把子的活动挂到对应的
    /// `subagent` 工具卡片下。
    ///
    /// 契约：`summary` 是一行可直接显示的文本（≤200 字符，发送侧已截）；每个子最多
    /// `MAX_ACTIVITY_EVENTS` 条，超出的被静默丢弃。不渲染子过程的端可安全忽略本事件
    /// （与 `ScheduledTaskFired` 同纪律）。
    SubagentUpdate {
        parent_tool_call_id: String,
        subagent_id: String,
        label: String,
        phase: crate::tool::subagent::SubAgentPhase,
        summary: String,
    },

    /// `/context` 的只读回执（自省报告）。
    ///
    /// 由 `Agent::build_report` 产出——全仓库唯一的报告生成点；`mode` 是命令
    /// 携带的展示粒度，前端可直接用 `report.render(mode)`，也可取字段自绘。
    ///
    /// 注意这是**兜底路径**：主路径是宿主本地读 `ContextWatcher` 快照
    /// （0ms、不经 `message_rx`，见 RFC §5.4）。本事件只服务「宿主把
    /// `/context` 原样文本转发进来」的场景（GUI 现状、旧客户端）。
    ///
    /// 契约：报告不是模型输出，**不会写回 `session.history`**，也不占用
    /// 一次 LLM 往返；随后必定跟一个 `TurnComplete`。前端不渲染上下文信息
    /// 时可安全忽略本事件。
    ContextInfo {
        report: Box<crate::context::ContextReport>,
        mode: crate::context::ContextMode,
    },
}

/// Messages sent from Frontend to Agent.
#[derive(Debug)]
pub enum FrontendMessage {
    /// User typed a new message with optional media attachments.
    UserInput {
        text: String,
        attachments: Vec<MediaAttachment>,
    },

    /// User wants to cancel the current operation.
    Cancel,

    /// User responded to a tool confirmation request.
    ConfirmationResponse {
        tool_call_id: String,
        approved: bool,
    },

    /// User requested cancellation of a specific async background task.
    CancelTask { task_id: String },

    /// A scheduled task fired: deliver `text` (already wrapped with the
    /// scheduler-origin header by the delivery side) as a user turn. Unlike
    /// `UserInput` this bypasses slash-command and skill-trigger parsing —
    /// the text reaches the model verbatim (same discipline as the Bot
    /// `inject_message` path). Archive rows should carry source="scheduler".
    ScheduledInput {
        task_id: String,
        title: String,
        text: String,
    },
}

// Keep backward compatibility: from String to UserInput with no attachments.
impl From<String> for FrontendMessage {
    fn from(text: String) -> Self {
        Self::UserInput {
            text,
            attachments: vec![],
        }
    }
}

// Also support &str for convenience.
impl From<&str> for FrontendMessage {
    fn from(text: &str) -> Self {
        Self::UserInput {
            text: text.to_string(),
            attachments: vec![],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn att(content_type: &str, filename: Option<&str>, size: Option<u64>) -> MediaAttachment {
        MediaAttachment {
            content_type: content_type.to_string(),
            url: "http://example.invalid/f".to_string(),
            filename: filename.map(|s| s.to_string()),
            size,
            width: None,
            height: None,
            local_path: None,
        }
    }

    #[test]
    fn describe_formats_name_and_size() {
        let a = att("text/csv", Some("对账单.csv"), Some(51_200));
        assert_eq!(a.describe(), "[用户发送了文件: 对账单.csv (50.0KB)]");
    }

    #[test]
    fn describe_unnamed_defaults_by_kind() {
        assert_eq!(
            att("image/png", None, None).describe(),
            "[用户发送了图片: image]"
        );
        assert_eq!(
            att("application/pdf", None, None).describe(),
            "[用户发送了文件: file]"
        );
    }

    #[test]
    fn describe_with_local_appends_path_relative_to_base() {
        let mut a = att("text/csv", Some("对账单.csv"), Some(51_200));
        a.local_path = Some(std::path::PathBuf::from("/srv/bot/media/对账单.csv"));
        assert_eq!(
            a.describe_with_local(Some(std::path::Path::new("/srv/bot"))),
            "[用户发送了文件: 对账单.csv (50.0KB), 本地路径: media/对账单.csv]"
        );

        // Outside the base (or without one) → absolute form.
        a.local_path = Some(std::path::PathBuf::from("/elsewhere/x.csv"));
        assert!(a
            .describe_with_local(Some(std::path::Path::new("/srv/bot")))
            .contains("本地路径: /elsewhere/x.csv"));
        assert!(a
            .describe_with_local(None)
            .contains("本地路径: /elsewhere/x.csv"));

        // No local copy → identical to describe().
        a.local_path = None;
        assert_eq!(
            a.describe_with_local(Some(std::path::Path::new("/srv/bot"))),
            a.describe()
        );
    }
}
