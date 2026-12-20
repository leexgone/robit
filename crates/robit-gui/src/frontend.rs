use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

use async_trait::async_trait;
use tokio::sync::{mpsc, oneshot};

use robit_agent::error::Result;
use robit_agent::event::AgentEvent;
use robit_agent::frontend::Frontend;
use robit_agent::tool::{ToolCallInfo, ToolRegistry};

use crate::events::UiEvent;

/// 等待用户点 Allow/Deny 的上限。到点没有任何响应 ⇒ 按**拒绝**处理。
///
/// 为什么必须有超时（子智能体 RFC C7 / §7.1「robit-gui」行）：`rx` 的另一端是
/// WebView 里的一次点击，而 Agent 是在 `robit-agent/src/agent.rs:1378` 原地
/// `await` 这条 Future 的。WebView 断线 / 崩溃 / 用户直接关窗口 ⇒ 永远没人
/// `send`，整个会话回合就此挂死。今天只是"用户点了个不会回来的确认"，一旦子智能体
/// 在后台独立请求确认（父不等待），挂死的就是一个没人看得见自己在等的进程。
///
/// 为什么是 60 秒、为什么是个常量而不是配置项：GUI 目前没有对应配置位
/// （`[app] auto_approve` 是这条路上唯一的开关），所以取 Bot 侧
/// `confirm_timeout_secs` 的缺省口径 60s（`robit-chatbot/src/manager.rs:210-211`），
/// 让两个宿主对"多久没回答算当地拒绝"的判断保持一致。
/// **要可配时请新增 `[app]` 键并接到这里，不要在这里静默改成无限。**
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(60);

/// Frontend trait implementation for the Tauri GUI.
///
/// Each session has its own GuiFrontend instance. Events are pushed via
/// a channel to a background task that emits Tauri events to the WebView.
/// Tool confirmations use oneshot channels stored in a shared AppState map.
pub struct GuiFrontend {
    /// Send UiEvents to the Tauri event bridge task.
    pub event_tx: mpsc::Sender<UiEvent>,

    /// Shared confirmations map from AppState (keyed by "session_id:tool_call_id").
    pub confirmations: Arc<Mutex<HashMap<String, oneshot::Sender<bool>>>>,

    /// The session this frontend belongs to.
    pub session_id: String,

    /// Auto-approve all tool calls.
    pub auto_approve: bool,

    /// 跨会话共享的工具注册表，与喂给同一个 Agent 的是**同一份 `Arc`**
    /// （`state.rs:284` 的 `Arc::clone(&self.tool_registry)`）。
    ///
    /// 存在的唯一理由：`requires_confirm` 必须与 Agent 的判定同源。Agent 在
    /// `agent.rs:1371` 用 `self.tools.requires_confirmation(name)` 决定要不要阻塞
    /// 等确认；此前这里硬编码 `bash|write|edit` 名单（RFC C8），于是注册表里
    /// `requires_confirmation() == true` 却不在名单中的工具——`generate_image`
    /// （`tool/generate_image.rs:167`）、`forget`（`tool/memory.rs:370`）、
    /// `schedule_create` / `schedule_edit`（`tool/schedule.rs:120 / :282`）——
    /// Agent 阻塞等待，React 却因 `requires_confirm == false` 把卡片直接置成
    /// `"running"`（`ui/src/App.tsx:86-89`），Allow/Deny 按钮条不渲染
    /// （`ui/src/components/ToolCard.tsx:172`）⇒ 用户没有按钮可点，回合永久卡死。
    /// 改成读注册表，两边同源，这条根因连同名单腐化（新增加需确认的工具忘了同步
    /// 硬编码名单）一起消掉。
    pub tool_registry: Arc<ToolRegistry>,
}

#[async_trait]
impl Frontend for GuiFrontend {
    async fn on_event(&self, event: AgentEvent) -> Result<()> {
        let ui_event = match event {
            AgentEvent::TextDelta(delta) => UiEvent::TextDelta {
                session_id: self.session_id.clone(),
                delta,
            },
            AgentEvent::ThinkingDelta(delta) => UiEvent::ThinkingDelta {
                session_id: self.session_id.clone(),
                delta,
            },
            AgentEvent::ToolCallRequested {
                tool_call_id,
                name,
                arguments,
            } => {
                // 单一事实来源：注册表说要不要确认，前端就渲染不渲染按钮
                // （为什么不能用硬编码名单，见 `GuiFrontend::tool_registry`）。
                let requires_confirm = self.tool_registry.requires_confirmation(&name);
                UiEvent::ToolCallRequested {
                    session_id: self.session_id.clone(),
                    tool_call_id,
                    name,
                    arguments,
                    requires_confirm,
                }
            }
            AgentEvent::ToolCallResult {
                tool_call_id,
                result,
            } => UiEvent::ToolCallResult {
                session_id: self.session_id.clone(),
                tool_call_id,
                content: result.content,
                is_error: result.is_error,
                is_pending: result.is_pending,
            },
            AgentEvent::TurnComplete => UiEvent::TurnComplete {
                session_id: self.session_id.clone(),
            },
            AgentEvent::Error(e) => UiEvent::Error {
                session_id: self.session_id.clone(),
                message: e.to_string(),
            },
            AgentEvent::SkillTriggered { name, description } => UiEvent::SkillTriggered {
                session_id: self.session_id.clone(),
                name,
                description,
            },
            AgentEvent::AsyncToolCompleted {
                task_id,
                tool_call_id,
                result,
            } => UiEvent::AsyncToolCompleted {
                session_id: self.session_id.clone(),
                task_id,
                tool_call_id,
                is_error: result.is_error,
            },
            AgentEvent::ScheduledTaskFired { task_id, title } => UiEvent::ScheduledTaskFired {
                session_id: self.session_id.clone(),
                task_id,
                title,
            },
            // 子智能体里程碑：**M1 只接线、不渲染**。转成 UiEvent 时必须补上
            // `session_id`——`AgentEvent` 自身不带会话归属（子智能体 RFC C1），这一层
            // 是唯一能补的地方（详见 events.rs 的 `SubagentUpdate` 注释）。
            // 这条臂本身是硬性要求：`on_event` 的 match 穷尽，漏了整 crate 编译不过。
            // 卡片内折叠过程区 + App.tsx 渲染属于 M2，本批不做（前端暂无对应分支，
            // 帧到即被丢弃，无副作用）。
            AgentEvent::SubagentUpdate {
                parent_tool_call_id,
                subagent_id,
                label,
                phase,
                summary,
            } => UiEvent::SubagentUpdate {
                session_id: self.session_id.clone(),
                parent_tool_call_id,
                subagent_id,
                label,
                // 上游没有公开的 `as_str`（`tool/subagent.rs`:159 的 `SubAgentPhase`
                // 只 derive 了 Debug），故取小写变体名。GUI 侧刻意不再镜像一份枚举：
                // 那是第二份真相，上游加阶段会静默漏渲染，而这里加会破坏穷尽匹配。
                phase: format!("{phase:?}").to_lowercase(),
                summary,
            },
            // 兜底路径：GUI 主路径是 `get_context` command 读 ContextWatcher。
            // 报告透传为 JSON（不重抄 DTO，见 events.rs 注释）。
            AgentEvent::ContextInfo { report, mode } => UiEvent::ContextInfo {
                session_id: self.session_id.clone(),
                mode: mode.as_str().to_string(),
                report: serde_json::to_value(&*report)
                    .unwrap_or(serde_json::Value::Null),
            },
        };

        let _ = self.event_tx.send(ui_event).await;
        Ok(())
    }

    async fn request_tool_confirmation(&self, info: &ToolCallInfo) -> Result<bool> {
        // Auto-approve if configured
        if self.auto_approve {
            return Ok(true);
        }

        let (tx, rx) = oneshot::channel();
        let key = format!("{}:{}", self.session_id, info.id);

        {
            let mut map = self.confirmations.lock().await;
            map.insert(key.clone(), tx);
        }

        // 超时 / responder 失效都要落地成一个**确定的答复**，绝不能继续等
        // （为什么必须包 timeout，见 `CONFIRM_TIMEOUT` 的注释）。
        let (approved, expired) = match tokio::time::timeout(CONFIRM_TIMEOUT, rx).await {
            // 用户真的点了 Allow / Deny —— 卡片由随后的 ToolCallResult 收口。
            Ok(Ok(approved)) => (approved, None),
            // sender 被人摘走并 drop（`confirm_tool` 之外的路径，例如会话收尾）：
            // 不会再有答复了。
            Ok(Err(_)) => (false, Some("确认请求已失效（等待通道被关闭）".to_string())),
            // 到点没人回答。
            Err(_) => (
                false,
                Some(format!(
                    "确认超时：{} 秒内未收到响应，已按拒绝处理",
                    CONFIRM_TIMEOUT.as_secs()
                )),
            ),
        };

        // Cleanup —— 三条路径都要摘 key，超时分支尤其不能漏：留着的话
        // `confirm_tool`（`commands.rs:264-276`）之后仍会命中这条僵尸 responder，
        // 把一次已经无效的点击当成有效答复消费掉（send 失败但按钮条就此消失），
        // 且 `confirmations` map 只增不减。
        {
            let mut map = self.confirmations.lock().await;
            map.remove(&key);
        }

        if let Some(message) = expired {
            // 通知前端收口卡片。Agent 稍后确实还会发一条 `ToolCallResult`
            // （拒绝 ⇒ `is_error = true`，`agent.rs:1488/:1514`），但那是"工具报错"
            // 的形状，说不清按钮为什么消失；而且若这一批工具在收口前就被中断，
            // 卡片会一直停在 `awaiting_confirmation`。这一帧是 GUI 侧自己对自己
            // 违约的交代，React 据此置 `rejected`（`ui/src/App.tsx`）。
            let _ = self
                .event_tx
                .send(UiEvent::ConfirmationExpired {
                    session_id: self.session_id.clone(),
                    tool_call_id: info.id.clone(),
                    message,
                })
                .await;
        }

        Ok(approved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use robit_agent::tool::{Tool, ToolContext, ToolResult};

    /// 只用来提供 `requires_confirmation` 的桩工具（不执行，故 `execute` 空转）。
    struct StubTool {
        name: &'static str,
        confirm: bool,
    }

    #[async_trait]
    impl Tool for StubTool {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "stub"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({ "type": "object" })
        }
        fn requires_confirmation(&self) -> bool {
            self.confirm
        }
        async fn execute(
            &self,
            _args: serde_json::Value,
            _ctx: &ToolContext,
        ) -> robit_agent::error::Result<ToolResult> {
            Ok(ToolResult::success("stub"))
        }
    }

    fn frontend_with(
        registry: ToolRegistry,
    ) -> (GuiFrontend, mpsc::Receiver<UiEvent>, Arc<Mutex<HashMap<String, oneshot::Sender<bool>>>>)
    {
        let (event_tx, event_rx) = mpsc::channel(8);
        let confirmations = Arc::new(Mutex::new(HashMap::new()));
        (
            GuiFrontend {
                event_tx,
                confirmations: Arc::clone(&confirmations),
                session_id: "s1".to_string(),
                auto_approve: false,
                tool_registry: Arc::new(registry),
            },
            event_rx,
            confirmations,
        )
    }

    /// C8 回归：`requires_confirm` 必须来自注册表，而不是过去那份
    /// `bash|write|edit` 硬编码名单。名单外的需确认工具（真实例子：
    /// `generate_image` / `forget` / `schedule_create` / `schedule_edit`）一旦被判成
    /// `false`，Agent 仍在 `agent.rs:1378` 阻塞等确认，而卡片不渲染按钮 ⇒ 回合死锁。
    #[tokio::test]
    async fn requires_confirm_follows_the_registry() {
        let mut registry = ToolRegistry::new();
        registry.register(StubTool { name: "needs_confirm", confirm: true });
        registry.register(StubTool { name: "silent", confirm: false });
        let (frontend, mut event_rx, _confirmations) = frontend_with(registry);

        for (name, expected) in [
            ("needs_confirm", true),
            ("silent", false),
            // 未注册的名字由注册表兜底成 false（与 Agent 侧同一函数 ⇒ 同一答案）
            ("not_registered", false),
        ] {
            frontend
                .on_event(AgentEvent::ToolCallRequested {
                    tool_call_id: format!("tc-{name}"),
                    name: name.to_string(),
                    arguments: "{}".to_string(),
                })
                .await
                .unwrap();

            match event_rx.recv().await {
                Some(UiEvent::ToolCallRequested { requires_confirm, .. }) => {
                    assert_eq!(requires_confirm, expected, "tool {name}");
                }
                other => panic!("expected ToolCallRequested, got {other:?}"),
            }
        }
    }

    /// C7 回归：等待方**绝不**无限挂住。responder 消失（真实场景是
    /// `CONFIRM_TIMEOUT` 到点，这里用可立即触发的等价路径）时必须：
    /// ① 按拒绝返回，② 摘掉 `confirmations` 里的 key，③ 发 `ConfirmationExpired`
    /// 让 React 把 Allow/Deny 收口。
    #[tokio::test]
    async fn unanswered_confirmation_denies_cleans_up_and_notifies_ui() {
        let (frontend, mut event_rx, confirmations) = frontend_with(ToolRegistry::new());
        let frontend = Arc::new(frontend);

        let waiter = {
            let frontend = Arc::clone(&frontend);
            tokio::spawn(async move {
                let info = ToolCallInfo {
                    id: "tc-1".to_string(),
                    name: "bash".to_string(),
                    arguments: "{}".to_string(),
                    origin: None,
                };
                frontend.request_tool_confirmation(&info).await
            })
        };

        // 等确认请求登记进来
        let key = "s1:tc-1".to_string();
        let mut registered = false;
        for _ in 0..200 {
            if confirmations.lock().await.contains_key(&key) {
                registered = true;
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(registered, "confirmation responder was never registered");

        // 把 responder 摘走并 drop ⇒ 等待方收到 RecvError（与超时同一处置）
        let orphaned = confirmations.lock().await.remove(&key);
        assert!(orphaned.is_some());
        drop(orphaned);

        assert!(
            !waiter.await.unwrap().unwrap(),
            "无人应答必须按拒绝处理，而不是继续等"
        );

        match event_rx.recv().await {
            Some(UiEvent::ConfirmationExpired { session_id, tool_call_id, message }) => {
                assert_eq!(session_id, "s1");
                assert_eq!(tool_call_id, "tc-1");
                assert!(!message.is_empty(), "必须带上可显示的原因");
            }
            other => panic!("expected ConfirmationExpired, got {other:?}"),
        }

        assert!(
            confirmations.lock().await.is_empty(),
            "确认后必须摘 key，否则 confirm_tool 会命中僵尸 responder"
        );
    }

    /// `auto_approve` 的短路必须保持"不问也不发帧"：它是 GUI 唯一的确认开关
    /// （`state.rs` 从 `[app] auto_approve` 读），加了超时也不能变成"超时前秒批"。
    #[tokio::test]
    async fn auto_approve_short_circuits_without_events() {
        let (mut frontend, mut event_rx, confirmations) = frontend_with(ToolRegistry::new());
        frontend.auto_approve = true;

        let info = ToolCallInfo {
            id: "tc-2".to_string(),
            name: "bash".to_string(),
            arguments: "{}".to_string(),
            origin: None,
        };
        assert!(frontend.request_tool_confirmation(&info).await.unwrap());

        assert!(confirmations.lock().await.is_empty());
        assert!(event_rx.try_recv().is_err(), "auto_approve 不该产生任何帧");
    }
}
