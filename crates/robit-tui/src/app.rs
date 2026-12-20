//! App state — conversation model and event handling.

use std::collections::HashSet;
use std::sync::Arc;
use tokio::sync::mpsc;

use robit_agent::{
    AgentEvent, ContextMode, ContextWatcher, FrontendMessage, SkillRegistry, ToolRegistry,
};

use crate::input::InputEditor;

// ============================================================================
// Conversation model
// ============================================================================

/// A single entry in the conversation display.
#[derive(Debug)]
pub enum ConversationEntry {
    UserMessage(String),
    AssistantText(String),
    ToolCard {
        tool_call_id: String,
        name: String,
        arguments: String,
        status: ToolStatus,
    },
    Error(String),
    SystemNotice(String),
}

/// Tool call display status.
#[derive(Debug)]
#[allow(dead_code)]
pub enum ToolStatus {
    Pending,
    Running,
    Success(String),
    Failed(String),
    Rejected,
    AwaitingConfirmation,
}

// ============================================================================
// Input mode
// ============================================================================

/// The current input mode of the TUI.
pub enum InputMode {
    /// Normal text input.
    Normal,
    /// Waiting for Y/N confirmation.
    Confirmation {
        tool_call_id: String,
        responder: Option<tokio::sync::oneshot::Sender<bool>>,
    },
}

// ============================================================================
// Status info
// ============================================================================

/// Information displayed in the status bar.
pub struct StatusInfo {
    pub model: String,
    /// Image generation model (model_id), if configured. Displayed alongside
    /// the chat model as "chat / image".
    pub image_model: Option<String>,
    pub tools_enabled: usize,
    pub tools_total: usize,
    pub skills_total: usize,
}

// ============================================================================
// App
// ============================================================================

/// Main application state.
pub struct App {
    pub conversation: Vec<ConversationEntry>,
    pub current_assistant_text: String,
    pub input: InputEditor,
    pub input_mode: InputMode,
    /// 排队等待用户答复的确认请求（子智能体 RFC §7.1 / §13-18）。
    ///
    /// `input_mode` 表示**当前展示**的那一条，本队列装后到的。之前只有单格：父 Agent
    /// 正卡在 `request_tool_confirmation` 等 Y/N 时，后台子智能体冒泡上来的确认会直接
    /// 覆盖 `input_mode`，于是**前一个 `oneshot::Sender` 被 drop** ——
    /// `TuiFrontend::request_tool_confirmation` 把"发送端消失"翻译成 `Ok(false)`，
    /// 父那次工具调用就在用户从未看见、从未按键的情况下被静默判为"拒绝"。
    /// 子智能体之前不可能有两条并发确认（单 Agent + 工具串行），所以这是本特性引入的缺陷。
    pub pending_confirms: std::collections::VecDeque<crate::tui_frontend::ConfirmRequest>,
    /// Distance from the bottom of the conversation, in visual (wrapped)
    /// lines. `0` means pinned to the latest content.
    pub scroll_offset: usize,
    /// Whether the view follows the bottom of the conversation. New content
    /// never forces this on — it is controlled by user actions only.
    pub auto_scroll: bool,
    pub scroll_mode: bool,
    pub status: StatusInfo,
    pub is_agent_busy: bool,
    pub should_quit: bool,
    pub skills: Arc<SkillRegistry>,
    /// Tool call IDs the user rejected; used to show [`ToolStatus::Rejected`]
    /// when the agent reports the (error) result back.
    pub rejected_tool_ids: HashSet<String>,
    /// Rendered-line cache for committed conversation entries.
    pub render_cache: crate::ui::RenderCache,
    /// 上下文自省快照句柄（Agent 每步写入）。`/context` 与状态栏迷你指示器
    /// 都从这里读——**不经 message_rx**，所以 Agent 正忙时照样即时响应
    /// （设计依据见 docs/robit-rfc-context-command.md §5.4 范式 P1）。
    pub context: ContextWatcher,
    /// 回合取消句柄。`Ctrl+D` 走它而非 `FrontendMessage::Cancel`：
    /// 后者在 `run_turn().await` 期间根本不读，取消信号要排到整个回合结束，
    /// 且它真正管的只有 async 后台任务——`Ctrl+D` 此前对普通回合是空操作。
    pub turn_cancel: robit_agent::TurnCancel,
}

impl App {
    pub fn new(
        model: String,
        image_model: Option<String>,
        tools: &ToolRegistry,
        skills: Arc<SkillRegistry>,
        context: ContextWatcher,
        turn_cancel: robit_agent::TurnCancel,
    ) -> Self {
        let tool_names = tools.tool_names();
        Self {
            conversation: Vec::new(),
            current_assistant_text: String::new(),
            input: InputEditor::new(),
            input_mode: InputMode::Normal,
            pending_confirms: std::collections::VecDeque::new(),
            scroll_offset: 0,
            auto_scroll: true,
            scroll_mode: false,
            status: StatusInfo {
                model,
                image_model,
                tools_enabled: tool_names.len(),
                tools_total: tool_names.len(),
                skills_total: skills.count(),
            },
            is_agent_busy: false,
            should_quit: false,
            skills,
            rejected_tool_ids: HashSet::new(),
            render_cache: crate::ui::RenderCache::default(),
            context,
            turn_cancel,
        }
    }

    /// Flush the streaming assistant text into a conversation entry.
    pub fn commit_assistant_text(&mut self) {
        if !self.current_assistant_text.is_empty() {
            let text = std::mem::take(&mut self.current_assistant_text);
            self.conversation.push(ConversationEntry::AssistantText(text));
        }
    }

    /// Handle an incoming agent event, updating the UI state.
    ///
    /// Note: events intentionally do **not** touch `auto_scroll` (sticky
    /// bottom). The view only follows the bottom when the user is already at
    /// the bottom; scrolling away to read history is never undone by new
    /// content arriving.
    pub fn handle_agent_event(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::TextDelta(text) => {
                self.is_agent_busy = true;
                self.current_assistant_text.push_str(&text);
            }
            // 思考增量暂不渲染（本版 GUI 为唯一渲染启用面），静默忽略。
            // 后续如启用，建议以弱样式（灰字/斜体）与正文区分。
            AgentEvent::ThinkingDelta(_) => {}
            AgentEvent::ToolCallRequested {
                tool_call_id,
                name,
                arguments,
            } => {
                self.is_agent_busy = true;
                self.commit_assistant_text();
                self.conversation.push(ConversationEntry::ToolCard {
                    tool_call_id,
                    name,
                    arguments,
                    status: ToolStatus::Pending,
                });
            }
            AgentEvent::ToolCallResult {
                tool_call_id,
                result,
            } => {
                self.update_tool_status(&tool_call_id, result);
            }
            AgentEvent::TurnComplete => {
                self.commit_assistant_text();
                self.is_agent_busy = false;
            }
            AgentEvent::Error(e) => {
                self.commit_assistant_text();
                self.conversation
                    .push(ConversationEntry::Error(format!("{}", e)));
                self.is_agent_busy = false;
            }
            AgentEvent::SkillTriggered { name, description } => {
                self.conversation.push(ConversationEntry::SystemNotice(
                    format!("Skill: {} — {}", name, description),
                ));
            }
            AgentEvent::AsyncToolCompleted {
                task_id,
                tool_call_id,
                result,
            } => {
                // Minimal TUI handling: the agent wakes the LLM, whose reply
                // arrives via TextDelta as usual. A dedicated task-progress
                // panel is future work; for now the fields are just dropped.
                let _ = (task_id, tool_call_id, result);
            }
            // TUI 不运行调度器（RFC §11 决策），此事件不会到达；静默忽略。
            AgentEvent::ScheduledTaskFired { .. } => {}
            // 子智能体里程碑（子智能体 RFC §9 M1）。
            //
            // 渲染成缩进的 SystemNotice 行：`ConversationEntry` 没有 parent/children
            // 字段，`ui.rs` 也没有任何折叠能力（全 crate 零命中 expand/collapse），所以
            // 真正的"卡片内嵌递归渲染"是 M2 的活。这里走最小改法——事件天然晚于对应
            // `subagent` 卡片入列，视觉上就挂在那张卡下面。
            // 量已被上游封顶：每子 ≤ MAX_ACTIVITY_EVENTS 条、每条 ≤200 字符。
            AgentEvent::SubagentUpdate {
                subagent_id,
                label,
                phase,
                summary,
                ..
            } => {
                self.commit_assistant_text();
                let mark = match phase {
                    robit_agent::SubAgentPhase::Started => "◆",
                    robit_agent::SubAgentPhase::Activity => "·",
                    robit_agent::SubAgentPhase::Completed => "✓",
                    robit_agent::SubAgentPhase::Failed => "✗",
                    robit_agent::SubAgentPhase::Cancelled => "⏹",
                    robit_agent::SubAgentPhase::Timeout => "⏱",
                };
                self.conversation
                    .push(ConversationEntry::SystemNotice(format!(
                        "  {} [子 {}] {} — {}",
                        mark, subagent_id, label, summary
                    )));
            }
            // 兜底路径回执：只有当 `/context` 是被转发进 Agent 时才会到这里
            // （主路径是下面 handle_slash_command 的本地分支，0ms）。
            AgentEvent::ContextInfo { report, mode } => {
                self.conversation
                    .push(ConversationEntry::SystemNotice(report.render(mode)));
            }
        }
    }

    /// 收到一条确认请求：入队，并在当前没有展示项时立刻上屏。
    ///
    /// 返回 `true` = 这条立刻成为待答复项；`false` = 前面已有人在等，排队。
    /// 两条都要走到这里，**绝不能覆盖已在等待的那条**（覆盖即 drop 掉它的 responder，
    /// 即静默拒绝，见 `pending_confirms` 字段注释）。
    pub fn enqueue_confirmation(&mut self, req: crate::tui_frontend::ConfirmRequest) -> bool {
        self.pending_confirms.push_back(req);
        let was_free = !matches!(self.input_mode, InputMode::Confirmation { .. });
        self.pump_confirmation();
        was_free
    }

    /// 当前没有展示中的确认时，把队首提上来。
    fn pump_confirmation(&mut self) {
        if matches!(self.input_mode, InputMode::Confirmation { .. }) {
            return;
        }
        if let Some(req) = self.pending_confirms.pop_front() {
            self.input_mode = InputMode::Confirmation {
                tool_call_id: req.tool_info.id,
                responder: Some(req.responder),
            };
        }
    }

    /// 当前这条已得到答复（或被用户取消）：撤下它并提上队首。
    ///
    /// 关键是不残留 responder——`InputMode::Confirmation` 里那个 `Option` 必须已被
    /// `take()` 走，否则丢弃 App 时会把未答复的 sender 再 drop 一次。
    pub fn close_current_confirmation(&mut self) {
        self.input_mode = InputMode::Normal;
        self.pump_confirmation();
    }

    /// 排在后面的确认条数（状态行提示用）。
    pub fn pending_confirmation_count(&self) -> usize {
        self.pending_confirms.len()
    }

    fn update_tool_status(&mut self, tool_call_id: &str, result: robit_agent::ToolResult) {
        let rejected = self.rejected_tool_ids.remove(tool_call_id);
        let idx = self.conversation.iter().position(|entry| match entry {
            ConversationEntry::ToolCard { tool_call_id: id, .. } => id == tool_call_id,
            _ => false,
        });
        if let Some(idx) = idx {
            let new_status = if rejected {
                ToolStatus::Rejected
            } else if result.is_error {
                ToolStatus::Failed(result.content)
            } else {
                ToolStatus::Success(result.content)
            };
            if let ConversationEntry::ToolCard { status, .. } = &mut self.conversation[idx] {
                *status = new_status;
            }
            self.render_cache.invalidate(idx);
        }
    }

    /// Toggle scroll mode on/off. Leaving scroll mode returns to the latest
    /// position.
    pub fn toggle_scroll_mode(&mut self) {
        self.scroll_mode = !self.scroll_mode;
        if self.scroll_mode {
            self.auto_scroll = false;
        } else {
            self.scroll_offset = 0;
            self.auto_scroll = true;
        }
    }

    /// Process user input text (slash commands or send to agent).
    pub async fn handle_user_input(
        &mut self,
        text: String,
        message_tx: &mpsc::Sender<FrontendMessage>,
    ) {
        // 裸 `exit` / `quit` 在本地退出，不当作消息发给 Agent。
        //
        // 终端里的肌肉记忆就是敲 `exit`，而旧行为会把它当普通输入送进模型：一次
        // LLM 往返、模型回一句"请用 /exit"，程序照旧不退，用户只能 Ctrl+C。
        // 只认**整行恰好等于**这两个词（大小写与首尾空白不敏感），不做前缀或包含
        // 匹配——否则"怎么在 bash 里 exit 一个循环"这类真话会被吃掉。
        // 代价：想真的把单词 exit 发给模型时得带上别的字（多行输入即可）。
        let word = text.trim();
        if word.eq_ignore_ascii_case("exit") || word.eq_ignore_ascii_case("quit") {
            self.should_quit = true;
            return;
        }

        if text.starts_with('/') {
            self.handle_slash_command(&text, message_tx).await;
        } else {
            self.conversation
                .push(ConversationEntry::UserMessage(text.clone()));
            // The user's own message always re-pins the view to the bottom.
            self.scroll_offset = 0;
            self.auto_scroll = true;
            let _ = message_tx
                .send(FrontendMessage::UserInput {
                    text,
                    attachments: vec![],
                })
                .await;
        }
    }

    async fn handle_slash_command(
        &mut self,
        cmd: &str,
        message_tx: &mpsc::Sender<FrontendMessage>,
    ) {
        let parts: Vec<&str> = cmd.splitn(2, ' ').collect();
        match parts[0] {
            "/exit" | "/quit" => {
                self.should_quit = true;
            }
            "/clear" => {
                self.conversation.clear();
                self.current_assistant_text.clear();
                self.rejected_tool_ids.clear();
                self.scroll_offset = 0;
                self.auto_scroll = true;
                let _ = message_tx
                    .send(FrontendMessage::UserInput {
                        text: "/clear".to_string(),
                        attachments: vec![],
                    })
                    .await;
                self.conversation
                    .push(ConversationEntry::SystemNotice("Conversation history cleared".to_string()));
            }
            "/model" => {
                let msg = match &self.status.image_model {
                    Some(img) => format!(
                        "Current model: {} / {} (chat / image)",
                        self.status.model, img
                    ),
                    None => format!("Current model: {}", self.status.model),
                };
                self.conversation
                    .push(ConversationEntry::SystemNotice(msg));
            }
            "/tools" => {
                let msg = format!(
                    "Enabled tools: {}",
                    self.status.tools_enabled
                );
                self.conversation
                    .push(ConversationEntry::SystemNotice(msg));
            }
            "/scroll" => {
                self.toggle_scroll_mode();
                let msg = if self.scroll_mode {
                    "Scroll mode enabled — use ↑↓ keys to browse history".to_string()
                } else {
                    "Scroll mode disabled — returned to latest position".to_string()
                };
                self.conversation
                    .push(ConversationEntry::SystemNotice(msg));
            }
            "/skills" => {
                let skills = self.skills.skills();
                if skills.is_empty() {
                    self.conversation.push(ConversationEntry::SystemNotice(
                        "No available skills. Add .md files to ~/.robit/skills/ or .robit/skills/."
                            .to_string(),
                    ));
                } else {
                    let mut msg = format!("Available skills ({}):\n", skills.len());
                    for skill in skills {
                        msg.push_str(&format!(
                            "- {} ({}) — {}\n",
                            skill.frontmatter.name,
                            skill.frontmatter.version,
                            skill.frontmatter.description
                        ));
                        if !skill.frontmatter.triggers.is_empty() {
                            msg.push_str(&format!(
                                "  Trigger commands: {}\n",
                                skill.frontmatter.triggers.join(", ")
                            ));
                        }
                    }
                    self.conversation
                        .push(ConversationEntry::SystemNotice(msg));
                }
            }
            "/context" => {
                // 主路径（范式 P1）：本地读 Agent 每步写好的快照，不占用
                // message 通道、不等当前回合结束——这正是 `/skills` 读
                // Arc<SkillRegistry> 的同构做法。
                let arg = parts.get(1).copied().unwrap_or("");
                let report = self.context.snapshot();
                match ContextMode::parse(arg) {
                    None => {
                        self.conversation.push(ConversationEntry::Error(format!(
                            "未识别的 /context 子命令：{}\n用法：{}",
                            arg,
                            ContextMode::usage()
                        )));
                    }
                    Some(mode) => match report {
                        None => self.conversation.push(ConversationEntry::SystemNotice(
                            "上下文信息尚未就绪（发送第一条消息后自动可用）".to_string(),
                        )),
                        Some(r) => {
                            let text = match mode {
                                ContextMode::Json => r.to_json_string(),
                                other => r.render(other),
                            };
                            self.conversation
                                .push(ConversationEntry::SystemNotice(text));
                        }
                    },
                }
            }
            _ => {
                // Check if this is a skill trigger — forward to Agent
                if let Some((skill, _)) = self.skills.match_trigger(cmd) {
                    self.conversation.push(ConversationEntry::SystemNotice(
                        format!("Triggered skill: {} — {}", skill.frontmatter.name, skill.frontmatter.description),
                    ));
                    let _ = message_tx
                        .send(FrontendMessage::UserInput {
                            text: cmd.to_string(),
                            attachments: vec![],
                        })
                        .await;
                } else {
                    self.conversation.push(ConversationEntry::Error(format!(
                        "Unknown command: {}",
                        parts[0]
                    )));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui_frontend::ConfirmRequest;
    use robit_agent::{ContextWatcher, SkillRegistry, ToolCallInfo, ToolRegistry, TurnCancel};

    fn app() -> App {
        App::new(
            "test/model".to_string(),
            None,
            &ToolRegistry::new(),
            std::sync::Arc::new(SkillRegistry::new(vec![], &[])),
            ContextWatcher::new(),
            TurnCancel::new(),
        )
    }

    fn req(id: &str) -> (ConfirmRequest, tokio::sync::oneshot::Receiver<bool>) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        (
            ConfirmRequest {
                tool_info: ToolCallInfo {
                    id: id.to_string(),
                    name: "write".to_string(),
                    arguments: "{}".to_string(),
                    origin: None,
                },
                responder: tx,
            },
            rx,
        )
    }

    fn displayed(app: &App) -> Option<String> {
        match &app.input_mode {
            InputMode::Confirmation { tool_call_id, .. } => Some(tool_call_id.clone()),
            _ => None,
        }
    }

    /// responder 是否仍活着且未答复。
    ///
    /// `Empty` = 发送端还活着、没发过值；`Closed` = 发送端被 drop 而没发 —— 那正是
    /// 旧实现里"静默拒绝"的物理表现：`TuiFrontend` 的 `rx.await` 收到 Err 后返回
    /// `Ok(false)`，用户从没按过键却被当成拒绝。用这个断言而不是直接 await，是为了
    /// 不把测试变成异步等待（`tokio::sync::oneshot::Receiver` 也没有 `is_finished`）。
    fn unanswered(rx: &mut tokio::sync::oneshot::Receiver<bool>) -> bool {
        matches!(
            rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        )
    }

    /// 缺陷本体：**后到的确认不得顶掉正在等待的那条**。
    ///
    /// 旧实现直接给 `input_mode` 赋值 ⇒ 前一条的 `oneshot::Sender` 被 drop ⇒
    /// `TuiFrontend::request_tool_confirmation` 里 `rx.await` 得到 Err ⇒ 返回
    /// `Ok(false)`，于是父 Agent 的工具调用在用户从未看见、从未按键的情况下被
    /// **静默判成"拒绝"**。子智能体之前不可能有并发确认（单 Agent + 工具串行），
    /// 所以这是本特性引入的缺陷，见 RFC §13-18。
    #[test]
    fn second_confirmation_queues_instead_of_evicting_the_first() {
        let mut app = app();
        let (parent, mut parent_rx) = req("call_parent");
        let (child, mut child_rx) = req("call_child");

        assert!(app.enqueue_confirmation(parent), "第一条应直接上屏");
        assert!(!app.enqueue_confirmation(child), "第二条应排队");

        assert_eq!(displayed(&app).as_deref(), Some("call_parent"));
        assert_eq!(app.pending_confirmation_count(), 1);

        // 核心断言：两条的 responder 都还活着且都没被答复。旧实现到这里父的已被 drop。
        assert!(
            unanswered(&mut parent_rx),
            "父的确认不该被顶掉——responder 被 drop 就等于静默拒绝"
        );
        assert!(
            unanswered(&mut child_rx),
            "子的确认还在队列里，responder 不该被 drop"
        );

        // 模拟用户按 Y 答复当前这条。
        if let InputMode::Confirmation { responder, .. } = &mut app.input_mode {
            responder.take().unwrap().send(true).unwrap();
        }
        app.close_current_confirmation();

        // 队首必须立刻提上来：否则界面"平静"地回到常态，第二条被永久晾着。
        assert_eq!(displayed(&app).as_deref(), Some("call_child"));
        assert_eq!(app.pending_confirmation_count(), 0);
        assert_eq!(
            parent_rx.try_recv(),
            Ok(true),
            "父那条应拿到用户的批准"
        );
        assert!(
            unanswered(&mut child_rx),
            "还没轮到子，不该有任何答复"
        );
    }

    /// 队列按到达顺序 FIFO 消费；答复完最后一条回到正常输入态。
    #[test]
    fn confirmations_drain_in_arrival_order() {
        let mut app = app();
        let mut receivers = Vec::new();
        for i in 0..3 {
            let (r, rx) = req(&format!("c{}", i));
            app.enqueue_confirmation(r);
            receivers.push(rx);
        }
        assert_eq!(displayed(&app).as_deref(), Some("c0"));
        assert_eq!(app.pending_confirmation_count(), 2);

        for i in 0..3 {
            assert_eq!(
                displayed(&app).as_deref(),
                Some(&*format!("c{}", i)),
                "第 {} 轮应展示 c{}",
                i,
                i
            );
            // 还没轮到的那些，responder 必须都活着（已答复的 c0..c{i-1} 此时已有值，
            // 不在本断言范围内）。
            for rx in &mut receivers[i + 1..] {
                assert!(
                    unanswered(rx),
                    "轮到 c{} 时，后面某条未答复确认的 responder 已被 drop",
                    i
                );
            }
            if let InputMode::Confirmation { responder, .. } = &mut app.input_mode {
                responder.take().unwrap().send(false).unwrap();
            }
            app.close_current_confirmation();
        }

        assert!(matches!(app.input_mode, InputMode::Normal));
        assert_eq!(app.pending_confirmation_count(), 0);
    }

    /// 没有并发时行为不变：一条上屏、无排队、答复后回 Normal。
    #[test]
    fn single_confirmation_leaves_no_queue() {
        let mut app = app();
        let (r, mut rx) = req("only");
        assert!(app.enqueue_confirmation(r));
        assert_eq!(app.pending_confirmation_count(), 0);
        assert!(unanswered(&mut rx));
        app.close_current_confirmation();
        assert!(matches!(app.input_mode, InputMode::Normal));
    }

    /// 裸 `exit` / `quit` 必须**本地退出**，而不是当消息发给 Agent。
    ///
    /// 旧行为的实测代价：一次 LLM 往返（qwen4-max，3.9k tokens）换来一句
    /// "你可以用 /exit 退出"，而程序照旧不退，用户只能 Ctrl+C。
    #[tokio::test]
    async fn bare_exit_and_quit_quit_locally_without_reaching_the_agent() {
        let (tx, mut rx) = mpsc::channel::<FrontendMessage>(4);

        for word in ["exit", "Exit", "EXIT", "  quit ", "Quit"] {
            let mut app = app();
            app.handle_user_input(word.to_string(), &tx).await;

            assert!(app.should_quit, "整行 {:?} 应触发本地退出", word);
            assert!(
                app.conversation.is_empty(),
                "不该把退出词当成用户消息上屏：{:?}",
                word
            );
            assert!(
                rx.try_recv().is_err(),
                "不该发给 Agent——那是白烧一次 LLM 往返：{:?}",
                word
            );
        }
    }

    /// 只认**整行恰好**是这两个词：句子里的 exit 是真话，必须照常发给模型。
    ///
    /// 这条守的是上一条的边界。前缀/包含匹配会把"怎么在 bash 里 exit 一个循环"
    /// 这类正常提问吃掉，那是比"退不出去"更糟的失败模式。
    #[tokio::test]
    async fn exit_inside_a_sentence_is_still_a_message() {
        let (tx, mut rx) = mpsc::channel::<FrontendMessage>(4);
        let mut app = app();

        app.handle_user_input("怎么在 bash 里 exit 一个循环".to_string(), &tx)
            .await;

        assert!(!app.should_quit, "句子里的 exit 不该被当成退出命令");
        assert_eq!(app.conversation.len(), 1, "应作为用户消息上屏");
        match rx.try_recv() {
            Ok(FrontendMessage::UserInput { text, .. }) => {
                assert!(text.contains("exit"), "原话应完整送达 Agent：{}", text);
            }
            other => panic!("应把原话发给 Agent，实际 {:?}", other),
        }
    }
}
