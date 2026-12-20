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
