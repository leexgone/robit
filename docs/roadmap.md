# 构建路线图

## 阶段 1：LLM API 层（`robit-ai`） ✅ 已完成

**目标**：能够与 LLM 完成一次流式对话。

- [x] 定义 `Message`、`ToolCall` 等核心数据结构（使用 `async-openai` 类型）
- [x] 实现 OpenAI 兼容协议的统一 HTTP 客户端（`LlmClient` 封装）
- [x] 适配提供商（QWen、DeepSeek 等 OpenAI 兼容协议）
- [x] 流式响应（SSE）解析与回调（`chat_stream` 方法）
- [x] 配置加载（统一 `robit.toml`，支持 `${ENV_VAR}` 替换）
- [x] 配置格式重构（`providers` + `models` 嵌套结构，`default_model` 使用 `provider/model` 格式）

**验证**：曾以 `cargo run -p robit-chat`（`examples/robit-chat`，该验证工程已移除）启动 REPL 交互式对话测试。✅ 已通过

## 阶段 2：Agent 运行时（`robit-agent`） ✅ 已完成

**目标**：Agent 能够调用工具完成一个简单编程任务。

- [x] Agent 事件驱动循环（`agent.rs` — 流式 LLM 调用 + tool call 组装 + 多轮循环）
- [x] `Frontend` trait 定义（`frontend.rs` — `on_event` + `request_tool_confirmation`）
- [x] 工具注册与执行框架（`tool/mod.rs` — `Tool` trait + `ToolRegistry` + `ToolContext`）
- [x] 实现核心工具：`read`（带行号 + 截断）、`bash`（跨平台 shell）、`edit`、`write`、`load_skill`
- [x] 会话管理（单会话 + `SessionId`，上下文截断两层策略）
- [x] 提示词系统（`prompt.rs` — 动态组装系统提示词）
- [x] 上下文管理（`context.rs` — 输出截断 + 历史按轮次截断 + token 估算 + 压缩策略）
- [x] 技能系统（目录式技能，`SKILL.md` frontmatter，系统提示词注入，斜杠命令触发）

**验证**：曾以 `cargo run -p robit-agent-cli`（`examples/robit-agent`，该验证工程已移除）启动命令行 Agent，使用 `read`/`bash` 工具完成任务；现由 `robit`（TUI）与 GUI 覆盖。

## 阶段 3：TUI 前端（`robit`） ✅ 已完成

**目标**：完整的终端交互体验，可用于日常编程。

- [x] 实现 `Frontend` trait 的 TUI 前端（`TuiFrontend` — channel-based，事件循环驱动）
- [x] 流式文本显示（Markdown 渲染 — `pulldown-cmark` 解析，代码块边框 + 粗体/斜体）
- [x] 工具调用状态展示与用户确认交互（工具卡片 + Y/N 确认弹窗）
- [x] 对话历史管理（`Vec<ConversationEntry>` 模型 + 滚动 + 自动滚到底部）
- [x] 跨平台终端适配（`ratatui` + `crossterm` — Windows / Linux / macOS）
- [x] 斜杠命令（`/exit`、`/clear`、`/model`、`/tools`、`/skills`、`/scroll`）
- [x] 输入编辑器（历史记录、多行切换、光标移动）
- [x] 鼠标支持（滚轮滚动 + 点击选择）

**验证**：`cargo run -p robit` 启动 TUI，用 `robit` 命令进行对话。

## 阶段 4：扩展

**目标**：扩展工具、技能和多平台接入。

### 工具补齐

- [x] `grep` — 搜索文件内容
- [x] `find` — 按模式查找文件
- [x] `ls` — 列出目录内容

### 工具系统增强

- [x] 工具异步执行机制（首版：核心机制 + `generate_image` 异步化 + 取消 + `query_task` 查询）
  - **动机**：长耗时工具（`generate_image`、视频生成、语音合成）当前同步阻塞 Agent 主循环（`agent.rs` 的 `tools.execute().await`），前端在等待期间无进度反馈。万相生图通常耗时 30-60 秒，视频生成可达分钟级
  - **核心设计**：工具可返回"延迟结果"（pending），框架 `tokio::spawn` 后台 task 执行实际工作；主 Agent 拿到占位结果（如"图片生成中，task_id=xxx"）后可继续响应用户
  - 后台任务完成后通过 `AgentEvent` 异步通知前端 / 主 Agent，并支持查询任务状态与结果
  - 需扩展 `Tool` trait（或新增 `AsyncTool` trait）+ 后台任务调度 + 状态跟踪 + 结果回灌对话历史
  - **演进价值**：此机制是未来子智能体（subagent）编排的基础。子智能体可复用异步执行独立运行，处理需要多步推理的复合任务（如"分析需求 -> 生图 -> 评估 -> 迭代"）。先用异步工具执行解决长耗时体验，再在其上构建子智能体
  - **参考**：[`docs/wan.md`](wan.md)（万相 API）、[`crates/robit-agent/src/image_gen.rs`](../crates/robit-agent/src/image_gen.rs)（当前同步实现，含 sync/async 两种 DashScope 调用模式）

### 上下文管理增强

- [x] 基础压缩策略（token 阈值触发 + 截断提示）
- [x] 摘要压缩（调用 LLM 生成对话摘要，替换占位符）
- [x] 渐进式压缩（分段摘要 + 合并 + 丢弃上限，详见 [实现计划](plans/progressive-context-compression.md)）
- [ ] 远期结构化提取（摘要 → 关键要点，长期记忆增强）

### LLM 提供商扩展

- [x] OpenAI 兼容协议适配（DeepSeek、QWen、Moonshot 等）
- [ ] 非 OpenAI 协议适配（Anthropic Claude、Google Gemini）

### 体验优化

- [ ] 代码高亮（引入 `syntect`）
- [x] Token 校准计数（API `usage.prompt_tokens` 回填 + 增量估算，零新依赖）
- [ ] `/model` 指令完善（支持 `provider/model` 和 `model_id` 切换）
- [ ] `/context` 上下文自省指令（用量 / 窗口占比 / 结构分解 / Top-N 归因 / 压缩状态）——设计见 [`robit-rfc-context-command.md`](robit-rfc-context-command.md)
- [x] **`Ctrl+D` / `/stop` / GUI 取消失效修复**（2026-11-30，随 `/context` P1 一并落地）：此前三个前端的"停止"全部无效——`FrontendMessage::Cancel` 经 `message_rx` 投递，而该通道只在 `run()` 顶层 `select!` 读取，`run_turn().await` 期间完全不读（`agent.rs:456`/`:576`），取消信号排在队尾，最长等整个回合（`max_iterations = 20` 步）。且 Agent 内没有回合级 `CancellationToken`（唯一 token 属于 per-async-task），流式收集循环也无中断检查点，即普通流式回合**根本没有可取消的对象**。
  - 修法：新增 `robit_agent::TurnCancel`（`Arc<Mutex<CancellationToken>>` + `active` 标记，取消即装填新 token，可反复使用），走**共享句柄**而非消息通道——与 `ContextWatcher` 同范式。检查点：step 边界 + 逐 chunk（只读标志位后主动 `break`，不对 `stream.next()` 做 select，避免 reqwest SSE 非 cancel-safe 丢帧）。
  - 取消归档语义：保留已流出正文入 history（界面与模型看到的一致），**丢弃未执行的 tool_calls**（悬空 tool_calls 会让服务商判后续请求非法，会话直接卡死）。
  - 接线：TUI `Ctrl+D`、GUI 新增停止按钮（`cancel` 命令此前**在 React 里零调用点**，是彻底的死代码）、Bot `/stop`；三处回显改为如实区分"已停止回合"与"当前没有进行中的回合"。
  - **仍未解决（诚实边界）**：不杀正在执行的同步工具进程。`ToolContext::cancel_token` 无任何工具轮询、`bash` 无 kill 路径，故取消发生在一批工具执行中时该批会跑完才停。进程级工具中断需另做 → 见下条待办。
- [ ] **进程级工具中断（取消能真正掐断正在跑的命令）**——上一条遗留的口子，2026-11-30 记账。
  - **现状**：`TurnCancel` 已能停 LLM 流与后续步骤，但**停不了已开跑的同步工具**。`ToolContext::cancel_token`（`tool/mod.rs:211`）在 `tool/*.rs` 里**零处轮询**（`is_cancelled` / `cancelled()` 均无命中），等于挂了个没人看的令牌。
  - **根因锚点**：`bash` 用的是 `timeout(..., cmd.output())`（`tool/bash.rs:98`）。`output()` 内部持有并消费 `Child`，**调用方拿不到子进程句柄**，因此即使想 kill 也无从下手——这是"没有 kill 路径"的结构性原因，不是漏写一行。
  - **要做的事**：① `bash` 改 `spawn()` 保留 `Child`，把 `child.wait()` 与 `ctx.cancel_token.cancelled()` 一起 select，取消时 `child.kill()` 并回收；② 其余长耗时工具（`read` 大文件、`grep`/`find` 大目录、`generate_image` 轮询）按需轮询 token；③ 取消后工具结果的归档语义要与回合取消对齐（已执行部分如何回填、避免悬空 `tool_calls`）。
  - **Windows 难点（设计时必须先定）**：`bash` 走 `cmd /c`（`bash.rs:178`），杀父进程**不会**连带杀孙子进程。需要 Job Object（`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`）或 `taskkill /T /F`，否则"取消"后编译/测试进程仍在后台跑。Unix 侧对应进程组 `killpg`。
  - **验收**：跑一条长命令（如 `cargo build`）期间触发取消，断言子进程树在有限时间内消失、且会话仍能正常接下一轮（不留悬空 `tool_calls`）。
- [ ] **技能回合（`run_skill_turn`）无取消检查点，`/stop` 在此期间如实但错误地回「没有进行中的回合」**——2026-11-30 记账，同日接线 `[app] max_steps` 时发现。
  - **现状**：`run_skill_turn` 由 `run()` 直接调用，绕过了 `run_agent_loop` 那层 `turn_cancel.begin()` / `end()` 封装。后果两条：① 循环内没有取消检查点，技能回合一旦开跑就停不下；② `active` 标记从未置位，此时用户发 `/stop`，Bot 回「ℹ️ 当前没有进行中的回合，已请求取消后台任务」而回合其实还在跑——回显不可信（该回显本身是诚实的，是它判定的依据缺了技能这条路）。
  - **另一处不对齐**：技能循环也不累计检查 `max_tool_calls_per_turn`（主循环每步都查），一步并行调多个工具时可远超 30。步数上限现已与主循环同源（读同一个 `self.max_loop_iterations`），余下两项待补。
  - **建议修法**：让技能回合**复用** `run_agent_loop`（注入技能系统消息后走同一条循环），而不是维护第二份循环——本次修 `max_steps` 已经暴露出「两份循环各自漂移」的成本：裸字面量 20 在第二份里独立存在了很久。
  - **验收**：技能回合执行中发 `/stop`，断言回显为「已停止」、服务商请求数不再增长、会话不留悬空 `tool_calls`。
- [ ] 对话历史持久化（保存到 `~/.robit/sessions/`）
- [ ] 多会话管理完善

### 多平台接入

- [ ] 飞书前端（`robit-feishu`）
- [x] QQ 前端设计（`robit-qq`）— 详见 [`docs/superpowers/specs/2026-06-18-robit-chatbot-qq-design.md`](docs/superpowers/specs/2026-06-18-robit-chatbot-qq-design.md)
- [x] QQ 前端实现（`robit-qq`）— QQ 官方 Bot WebSocket 网关 + HTTP 发消息，多会话管理
- [x] Bot 共享基座设计（`robit-chatbot`）— 提取 QQ/飞书的通用多会话 Bot 逻辑
- [x] Bot 共享基座实现（`robit-chatbot`）— `PlatformAdapter` trait + `ChatbotManager` + `ChatbotFrontend` + `Confirmer` + Markdown 清洗
- [x] Web 前端桥（`robit-web`）— `AgentEvent` 官方 JSON schema（`WebEvent`）+ `WebFrontend`（broadcast 扇出 / 工具确认槽位）+ `WebBridge`（消息注入）；SSE/WS 编码留给宿主（v0.1.26，源自子木 StockAgent 共同演进沉淀）

### 基础设施

- [ ] Workspace 依赖统一管理（已完成第三方包统一管理）
- [ ] CI/CD 流水线（自动测试 + 发布）
- [ ] 文档完善（API 文档 + 用户指南）
