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
- **演进价值**：此机制是未来子智能体（subagent）编排的基础。子智能体可复用异步执行独立运行，处理需要多步推理的复合任务（如"分析需求 -> 生图 -> 评估 -> 迭代"）。先用异步工具执行解决长耗时体验，再在其上构建子智能体。**已兑现**：子智能体（`docs/robit-rfc-subagent.md`）的 background 形态就是走 `async_runner.submit` + `ToolResult::pending` + 回合边界 `handle_async_done` 回灌，一行新机制都没加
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
- [ ] **子智能体的异步能力缺口**（2026-12-20，D7 落地时记下）。当前把 `generate_image` / `query_task` 从子的工具面排除，是因为子在它唯一的可交付回合内**拿不到任何异步结果**：`TaskRegistry` 只在 `handle_async_done` 里写终态（`agent.rs`:1941），而它只在 `run()` 顶层 select 被调用、`done_rx` 进回合前已被 move 出 `self`（`agent.rs`:672-675）；子的报告又在 `TurnComplete` 被 `finalized` CAS 冻结（`subagent.rs`:973-985）。**要让子会用异步工具，前置条件是改终局判定**：子在途异步任务未清时 `TurnComplete` 不算收口，等它自己的 done 回灌再跑一轮才冻结报告（与父语义一致）。注意这是"子能交付生图产物"的必要条件，不是充分条件——产物仍是文件路径，真要送到用户眼前还得由父出站（D7：子没有面向用户的通道）。
- [ ] **宿主工具入库时按两条判据过一遍子面**：①能不能把东西直接推到用户眼前；②结果要不要跨回合才拿得到。任一为是就该进 `SUBAGENT_EXCLUDED_TOOLS`。这次 `send_file` 就是漏在判据①上——它是宿主在 `main.rs` 直接注册的，不在任何中央清单里，**排除表是手抄的名字列表，新工具不会自动进来**。闸门仍是表 + `excluded_set_is_exactly_the_documented_sixteen`，判据只降低漏项概率。
- [x] **子智能体 M2（GUI + 诊断部分，2026-12-20）**：GUI 内嵌可折叠过程区（`SubagentProcessPanel`，默认收起）、`types.ts` 补上 `AsyncToolCompleted` 既有缺口、`dump_transcripts` 落 JSONL（缺省关、按目录名保留 14 天）。顺带修掉"异步工具卡片被过早显示成已完成"——根因是 `UiEvent::ToolCallResult` 丢了 `is_pending`，Rust 帧/落库/前端三处已补齐。
- [ ] **子智能体 M2 剩余 + M3**：`robit-web` 的 `subagent_update` 帧与渲染分支；**同型缺口**：`WebEvent::ToolResult` 也不带 `is_pending`（`docs/protocol.md`:69 的三键），补它属帧契约变更、需同步协议并通知下游宿主；Bot 侧里程碑合并进进度行；子会话落库（v9 迁移，需连带处理 `load_chat_messages` 不按 source 过滤的污染问题）。见 RFC §9 与 §14-7
- [ ] **`update_tool_message` 的 WHERE 少一个 `role` 条件，导致 GUI 回档历史被交叉污染**（2026-12-20 集成子智能体时核实，非本次引入）。`storage.rs:791` 是 `UPDATE messages SET content=?, tool_info=? WHERE session_id=? AND tool_call_id=?`，而 GUI 在 `state.rs:514-533` 给**同一个** `tool_call_id` 写了两行——`assistant` 行（content 空、tool_info 是 `{"tool_calls":[…]}`）与 `tool` 行（content 是参数、tool_info 是卡片状态）。于是 ToolCallResult 时两条一起被覆盖：assistant 行的 content 从空变成工具输出（回档历史里 assistant 带上工具文本），tool 行丢掉 `name`/`arguments`/`requires_confirm`（回档卡片把 output 显示在 Arguments 位置）。修它要么给 UPDATE 加 `AND role='tool'`、要么让调用方分两次写；因为要动 agent 侧函数签名或落库键，没有混进子智能体这次改动里。相邻后果：GUI 的 `ConfirmationExpired` 刻意**不写库**——唯一可用的写库函数会误伤两行，为一条瞬时状态去动它风险更大

### 多平台接入

- [x] 飞书前端（`robit-feishu`）— 长连接收事件（vendored feishu-ws）+ 卡片 JSON 2.0 发消息 + `PATCH` 原地编辑 + 媒体收发，设计见 [`robit-rfc-feishu-bot-design.md`](robit-rfc-feishu-bot-design.md)
- [x] QQ 前端设计（`robit-qq`）— 详见 [`docs/superpowers/specs/2026-06-18-robit-chatbot-qq-design.md`](docs/superpowers/specs/2026-06-18-robit-chatbot-qq-design.md)
- [x] QQ 前端实现（`robit-qq`）— QQ 官方 Bot WebSocket 网关 + HTTP 发消息，多会话管理
- [x] Bot 共享基座设计（`robit-chatbot`）— 提取 QQ/飞书的通用多会话 Bot 逻辑
- [x] Bot 共享基座实现（`robit-chatbot`）— `PlatformAdapter` trait + `ChatbotManager` + `ChatbotFrontend` + `Confirmer` + Markdown 清洗
- [x] Web 前端桥（`robit-web`）— `AgentEvent` 官方 JSON schema（`WebEvent`）+ `WebFrontend`（broadcast 扇出 / 工具确认槽位）+ `WebBridge`（消息注入）；SSE/WS 编码留给宿主（v0.1.26，源自子木 StockAgent 共同演进沉淀）
- [ ] **卡片按钮式工具确认（长连接 `card.action.trigger`）**——本期按范围判断未做（官方明确支持长连接接收新版卡片回传交互，技术可行；`robit-chatbot` 的 Confirmer 是关键字语义，按钮要新增卡片按钮 schema、回调→Confirmer 桥接、3 秒内响应（超时用回调 `token` 延时更新，有效期 30 分钟/最多 2 次），属独立能力线）。动手前先真机确认卡片回传帧在 WS 上的 `type` 头取值（设计 §2、§8-7）
- [ ] **`prepare_outbound` 字节化口径（收编 feishu 的第二道闸门）**（本期裁定不做）——基座长度闸门按 `chars().count()` 判定，而飞书限额是**字节**且按"渲染后消息体"计（设计 C6/C10），字符口径与之永远对不齐；本期在 robit-feishu 侧以"保守常数 7400 + 序列化后字节复核"绕过（§6.3 r5 两道闸门），根治在基座（QQ/微信侧同样存在，只是限额宽松撞不到）
- [ ] **给 robit-qq 显式 `Connector::Rustls(Arc<ClientConfig>)`（native roots）**——使 workspace 的 `tokio-tungstenite` feature 列表对它不再有语义：robit-feishu vendored 层把 `rustls-tls-webpki-roots` 带进共享 feature 后，qq 的不带 Connector 调用（`crates/robit-qq/src/platform.rs:205`）走 tokio-tungstenite 自动装配，信任库从此是 native ∪ webpki 并集（实际无害，但这是对另一平台的行为变更；Task 2 I-1 的后端项，`crates/robit-feishu/src/feishu_ws/VENDOR.md` 信任库一节的指向以本条为准，根治后删根 `Cargo.toml` 的 shortcut 注释）
- [x] **`--global-storage` 回填**（2026-12-13，`ece7ed9`）——此前 `robit-qq`/`robit-wechat` 声明了该 flag 却从不读（inert flag），只有 `robit-feishu` 真生效。现在三处同口径：`load_config` 之后、把 config 交给 `ChatbotManager` 之前写回 `config.app.global_storage = Some(true)`。各自补了一条源码形状断言（`global_storage_flag_reaches_config_before_manager`，比较"声明 < 赋值 < ChatbotManager::new"三个字符偏移）；`robit-feishu/src/main.rs` 里"qq/wechat 没接"那句注释已随之收口。
- [ ] **投影丢 raw HTML**（本期裁定不做）——`robit-chatbot/src/markdown.rs` 的 `is_plain_text` 把 `<` 当 Markdown 触发字符，而 matcher **没有 `Event::Html`/`InlineHtml` 臂**（兜底 `_ => {}` 丢弃）⇒ 任何尖括号片段走投影都会被静默吃掉（本期靠"`<at>` 后于收缩拼接"绕开，见设计 §6.3 r15）
- [ ] **空正文口径统一**（本期裁定不做）——微信丢弃（`crates/robit-wechat/src/platform.rs:1097-1099`）、QQ 与基座 `handle_message` 无判断（空串原样进模型）、飞书起回合 + 中文提示（用户裁定 r7）⇒ 三平台三样，需定一个全局策略
- [x] **`token.rs` 的 `response.text()` 无界读收口**（2026-12-13，`305384f`）——`TokenCache::fetch` 是全 crate 最后一处无界 body 读；现改走同模块现成的 `read_capped_to(&mut response, OUTBOUND_BODY_READ_CAP)`（64 KiB 而非 512：成功响应必须整份解析得动，截断一枚能用的 token 会让 Bot 发不出消息）。回归钉子 `oversized_token_body_is_not_buffered_whole`：wiremock 回一份结构合法但体积两倍于上限的 body，断言 `bearer()` 返回 `Err` 而不是 `Ok`——接线前该用例为红（拿到 `Ok("t-big")`）。
- [x] **`outbound_msgs` / `send_limiters` 按会话无界增长收口**（2026-12-13，`f3da864`）——两处 `shortcut:` 换成真机制：新增 `prune_by_age`（`retain` 过窗条目 + 超容量逐个淘汰最旧，与 `dedup::SeenEvents::seen` 同一口径），`OutboundMsg` 加 `created_ms` 作淘汰判据（不能用 `last_edit_ms`：未编辑过的卡片恒为 0），窗口取飞书 14 天可编辑窗 + 容量 4096；`send_limiters` 表值换成 `LimiterSlot { limiter, last_used_ms }`，判据是"闲了多久"（1h 空窗 + 1024 上界）、命中即续命，避免挤掉活跃会话的桶等于清零它的滑动窗口。三条新用例断言的是表长与"留下的到底是哪一批键"；拔掉 `prune_by_age` 调用后三条全红。
- [ ] **剩下两张 per-chat 表仍未收口**——`last_inbound_msg`（`chat_id → InboundRef`）与 `failed_creates`（`chat_id → (指纹, uuid)`）随历史会话数增长；`failed_creates` 每 chat 只占一格（同会话后一次失败覆盖前一次），但**跨会话仍是一条一格、且没有淘汰路径**——该字段注释已在 `ca1536a` 按这个事实改写（原先误写"每 chat 只有一格，不增长"）。口径可直接复用上一条的 `prune_by_age`。
- [ ] **`build_text_content` 一族的删除收口**——裁定 3 砍掉了 text 兜底，该构造器（连同 `build_image_content` / `build_file_content` 同族用例 `build_text_image_file_content_are_single_key_json`）在 `robit-feishu/src/protocol.rs` 里靠 `#[allow(dead_code)]` 留口。真要永久放弃 text 形态，正确做法是**连该族用例一起**删，而不是让出站哪天悄悄长出第二种形态。
- [ ] **CI 补最小测试步骤 + 排查 robit-wechat 两条既有失败**——`release.yml` 不跑任何测试/clippy/fmt；且 `robit-wechat` 有 1 条既有确定性失败测试 `weixin_agent::api::client::tests::send_message_surfaces_server_ret_as_api_error`（`crates/robit-wechat/src/weixin_agent/api/client.rs:520`，早于 feishu 分支，`git diff main..HEAD` 对该文件为空）+ 1 条既有 doctest 失败（`crates/robit-wechat/src/weixin_agent/messaging/outbound_run.rs:46` `unresolved import weixin_agent`）⇒ 建议加最小 CI 测试步骤并单独排查这两条
- [ ] **`fix/wechat-tests` 合并后重跑 revendor 门禁**——那条分支（独立 worktree `robit-wechat-fix`）正在改 `crates/robit-wechat/src/weixin_agent/api/client.rs` 与 `VENDOR.md`；本分支刻意只动 `crates/robit-wechat/src/main.rs` 以免撞车。**合并落地后必须在含 `tools/` 的分支上重跑一次** `pwsh -File tools/tests/revendor-package-table.ps1`，确认 wechat 的 delta 5/6 仍过门禁（登记区域是按 `git diff -U0` 的行跨度钉死的，改了 `client.rs` 就可能让 `Cut-Lines` / 字节级孪生断言失配）。本分支已含 `tools/tests/revendor-package-table.ps1` 与 `tools/revendor.ps1`。
- [ ] **给 robit-qq 补真 in-place 编辑**——现在 `edit_message` 忽略 `msg_id` 退化成再发一条（`crates/robit-qq/src/platform.rs:397-403`），而 `PlatformCaps::qq()` 仍报 `supports_edit = true`；基座已为此新增能力位 `PlatformCaps::edits_in_place`（`crates/robit-chatbot/src/adapter.rs:53`），QQ 补真编辑后**只需把这个位翻成 true**，基座的回合内全量语义自动生效（设计 §6.6 r19；届时 `frontend.rs` 的 `qq_alias_edit_keeps_per_flush_increment` 应改写成"翻位之后变全量"）
- [ ] **`ChatbotFrontend` 回合收尾可能对同内容卡片多打一次 PATCH**——未加"载荷未变则跳过"去重位（YAGNI 本期不做）；真机若见 5 QPS / 20 次编辑额度吃紧，先查这里（加一个 `last_written` 记忆位即可）
- [ ] **飞书回执徽章的崩溃残留根治（需持久化）**——`set_typing` 在飞书端渲染成表情回复，而**表情不会自己过期**（`docs/robit-rfc-bot-typing-design.md` §15.5）。本期三道收口：收尾撤销、优雅下线清扫、`typing_hold_secs`（缺省 600s）TTL 扫描。**硬 `kill` / 断电 / OOM 仍会在用户消息上留一枚永久的 ⌨️**，因为 `(msg_id, reaction_id)` 只在内存里。根治是把这两列落进状态文件、启动时补撤——飞书没有"列出本 app 加过的全部表情"的接口，`GET .../reactions` 只能**逐条消息**去问且要 `im:message.reactions:read`，所以无法靠扫描回收。真机反馈残留观感差就把这条提前
- [ ] **飞书回执：会话级 `NotWritable` 的每回合 WARN 抑制**——用户屏蔽（231019）/ 不在可用范围（231022）这类**会话级**永久挂不上的情形，现在每回合撞一次并由共享层 WARN 一次。要分两种处置：消息级（231003 已撤回）不该抑制，会话级该记一张有界"已知挂不上"表（口径同 `prune_by_age`）再隔窗重试。本期不做是因为**得先真机确认哪些码属于会话级**（见冒烟清单回执一节）
- [ ] **飞书卡片流式打字机（CardKit `streaming_mode`）**——真正逐字上屏的答案效果：卡片 JSON 开 `config.streaming_mode = true` + `PUT /cardkit/v1/cards/{card_id}/elements/{element_id}/content` 传全量文本。代价：先建卡片实体拿 `card_id`/`element_id`、多一类权限、且飞书 7.20–7.22 **不支持**自定义流式参数（7.23+ 才支持）。与现在"每 250ms PATCH 整卡"的观感已接近，故排在回执之后（`docs/robit-rfc-bot-typing-design.md` §13-1 / §15.1）

### 基础设施

- [ ] Workspace 依赖统一管理（已完成第三方包统一管理）
- [ ] CI/CD 流水线（自动测试 + 发布）
- [ ] 文档完善（API 文档 + 用户指南）
