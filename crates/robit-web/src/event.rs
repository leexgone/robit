//! Official JSON wire projection of [`AgentEvent`].

use robit_agent::event::AgentEvent;
use serde::Serialize;

/// A browser-facing projection of an `AgentEvent`, plus the bridge-generated
/// `confirm_request` frame. Serialized with an internal `type` tag in
/// snake_case, e.g. `{"type":"text_delta","text":"hi"}`.
///
/// This is the stable contract between a robit web frontend (this crate) and
/// a web client (JS/TS). Host-specific frames — e.g. a `connected` hello with
/// model/tool metadata the endpoint knows — are the host's own to serialize;
/// merge them into the stream before serving.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WebEvent {
    /// Streaming text delta from the LLM response.
    TextDelta { text: String },

    /// Streaming thinking/reasoning delta from thinking models
    /// (`delta.reasoning_content`). Display-only and additive: JSON consumers
    /// that only recognize known types can safely ignore this frame. There is
    /// no explicit end marker — close any open thinking segment on
    /// `turn_complete`.
    ThinkingDelta { text: String },

    /// The LLM requested a tool call. Clients may display name/arguments.
    ToolCall {
        tool_call_id: String,
        name: String,
        arguments: String,
    },

    /// A tool finished. `content` is the tool's text output fed back to the LLM.
    ToolResult {
        tool_call_id: String,
        is_error: bool,
        content: String,
    },

    /// A skill was triggered (display as a system notice).
    SkillTriggered { name: String, description: String },

    /// An async background task finished (success, failure or cancellation).
    AsyncToolCompleted {
        task_id: String,
        tool_call_id: String,
        is_error: bool,
    },

    /// A scheduled task fired; its wrapped prompt is being delivered as a user
    /// turn (计划任务 RFC). Additive frame — clients that only recognize known
    /// types can safely ignore it; the turn streams via the usual frames.
    ScheduledTaskFired { task_id: String, title: String },

    /// `/context` 只读自省报告。Additive frame：不认识该 `type` 的客户端直接
    /// 忽略即可。`report` 是 `ContextReport` 的原样 JSON（agent 侧
    /// `#[non_exhaustive]`，加字段不改本 schema 声明），`mode` 为
    /// `summary` / `detail` / `json`。宿主也可直接用 `report` 自绘仪表盘。
    ContextInfo {
        mode: String,
        report: serde_json::Value,
    },

    /// A tool call needs user confirmation. The agent task is suspended until
    /// the host calls `WebBridge::resolve_confirm` with this `tool_call_id`.
    ConfirmRequest {
        tool_call_id: String,
        name: String,
        arguments: String,
    },

    /// Current turn is complete.
    TurnComplete,

    /// An error occurred during agent execution (message is display-safe).
    Error { message: String },
}

impl WebEvent {
    /// Project an agent event into its wire form.
    pub fn from_agent(event: &AgentEvent) -> Self {
        match event {
            AgentEvent::TextDelta(text) => WebEvent::TextDelta { text: text.clone() },
            AgentEvent::ThinkingDelta(text) => WebEvent::ThinkingDelta { text: text.clone() },
            AgentEvent::ToolCallRequested {
                tool_call_id,
                name,
                arguments,
            } => WebEvent::ToolCall {
                tool_call_id: tool_call_id.clone(),
                name: name.clone(),
                arguments: arguments.clone(),
            },
            AgentEvent::ToolCallResult { tool_call_id, result } => WebEvent::ToolResult {
                tool_call_id: tool_call_id.clone(),
                is_error: result.is_error,
                content: result.content.clone(),
            },
            AgentEvent::SkillTriggered { name, description } => WebEvent::SkillTriggered {
                name: name.clone(),
                description: description.clone(),
            },
            AgentEvent::AsyncToolCompleted {
                task_id,
                tool_call_id,
                result,
            } => WebEvent::AsyncToolCompleted {
                task_id: task_id.clone(),
                tool_call_id: tool_call_id.clone(),
                is_error: result.is_error,
            },
            AgentEvent::ScheduledTaskFired { task_id, title } => WebEvent::ScheduledTaskFired {
                task_id: task_id.clone(),
                title: title.clone(),
            },
            AgentEvent::ContextInfo { report, mode } => WebEvent::ContextInfo {
                mode: mode.as_str().to_string(),
                report: serde_json::to_value(&**report).unwrap_or(serde_json::Value::Null),
            },
            AgentEvent::TurnComplete => WebEvent::TurnComplete,
            AgentEvent::Error(e) => WebEvent::Error {
                message: e.to_string(),
            },
        }
    }

    /// Serialize to a JSON string (never fails for this type).
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|e| {
            format!(r#"{{"type":"error","message":"WebEvent serialization failed: {e}"}}"#)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use robit_agent::tool::ToolResult;
    use serde_json::json;

    #[test]
    fn text_delta_wire_shape() {
        let e = WebEvent::from_agent(&AgentEvent::TextDelta("你好".into()));
        assert_eq!(
            serde_json::to_value(&e).unwrap(),
            json!({"type": "text_delta", "text": "你好"})
        );
    }

    #[test]
    fn thinking_delta_wire_shape() {
        // Golden value for the wire schema (docs/protocol.md).
        let e = WebEvent::from_agent(&AgentEvent::ThinkingDelta("思考甲".into()));
        assert_eq!(
            serde_json::to_value(&e).unwrap(),
            json!({"type": "thinking_delta", "text": "思考甲"})
        );
    }

    #[test]
    fn every_agent_event_variant_projects() {
        let cases = [
            (
                AgentEvent::ThinkingDelta("reasoning".into()),
                json!({"type": "thinking_delta", "text": "reasoning"}),
            ),
            (
                AgentEvent::ToolCallRequested {
                    tool_call_id: "tc1".into(),
                    name: "bash".into(),
                    arguments: "{}".into(),
                },
                json!({"type": "tool_call", "tool_call_id": "tc1", "name": "bash", "arguments": "{}"}),
            ),
            (
                AgentEvent::ToolCallResult {
                    tool_call_id: "tc1".into(),
                    result: ToolResult::success("done"),
                },
                json!({"type": "tool_result", "tool_call_id": "tc1", "is_error": false, "content": "done"}),
            ),
            (
                AgentEvent::SkillTriggered {
                    name: "review".into(),
                    description: "d".into(),
                },
                json!({"type": "skill_triggered", "name": "review", "description": "d"}),
            ),
            (
                AgentEvent::AsyncToolCompleted {
                    task_id: "t1".into(),
                    tool_call_id: "tc1".into(),
                    result: ToolResult::error("boom"),
                },
                json!({"type": "async_tool_completed", "task_id": "t1", "tool_call_id": "tc1", "is_error": true}),
            ),
            (
                AgentEvent::ScheduledTaskFired {
                    task_id: "st1".into(),
                    title: "每日日报".into(),
                },
                json!({"type": "scheduled_task_fired", "task_id": "st1", "title": "每日日报"}),
            ),
            (
                AgentEvent::TurnComplete,
                json!({"type": "turn_complete"}),
            ),
        ];
        for (event, expected) in cases {
            let e = WebEvent::from_agent(&event);
            assert_eq!(serde_json::to_value(&e).unwrap(), expected);
        }
    }

    #[test]
    fn context_info_wire_shape() {
        // Golden value for the wire schema (docs/protocol.md)：报告原样透传，
        // mode 是稳定的小写标签。
        //
        // 本 crate 只依赖 robit-agent（无 async-openai / robit-ai），所以这里
        // 不自己构造消息：传空切片，元素类型由 `build_report` 签名推断即可。
        // 宿主在真实链路里拿到的报告由 Agent 产出，不需要手动构造。
        use robit_agent::context::ContextManager;
        use robit_agent::{ContextMode, ReportMeta};

        let mgr = ContextManager::new(Some(65536), None);
        let meta = ReportMeta {
            session_id: "s1".to_string(),
            model: "deepseek/deepseek-chat",
            model_max_output_tokens: Some(8192),
            steps_this_turn: 0,
            max_steps: 20,
            tool_calls_this_turn: 0,
            compressions_this_session: Some(0),
            truncations_this_session: Some(0),
            generated_at: 1_700_000_000_000,
        };
        let report = mgr.build_report(&[], None, 0, &meta);

        let e = WebEvent::from_agent(&AgentEvent::ContextInfo {
            report: Box::new(report),
            mode: ContextMode::Detail,
        });
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(v["type"], "context_info");
        assert_eq!(v["mode"], "detail");
        assert_eq!(v["report"]["model"], "deepseek/deepseek-chat");
        assert_eq!(v["report"]["usage"]["context_window"], 65536);
        assert_eq!(v["report"]["window_source"], "configured");
        assert!(v["report"]["top_messages"].is_array());
        // 字段名全英文 snake_case（RFC D11）
        assert!(v["report"].get("上下文").is_none());
    }

    #[test]
    fn error_variant_carries_display_message() {
        let e = WebEvent::from_agent(&AgentEvent::Error(robit_agent::AgentError::ToolError(
            "boom".into(),
        )));
        assert_eq!(
            serde_json::to_value(&e).unwrap(),
            json!({"type": "error", "message": "Tool execution error: boom"})
        );
    }
}
