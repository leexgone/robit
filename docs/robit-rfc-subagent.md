# RFC：子智能体（Subagent）

- 状态：**M0 + M1 已实现，M2 部分完成**（子智能体核心 + 四前端加臂 + TUI/GUI/Bot 三处宿主接线；M2 已落 GUI 内嵌过程区、`AsyncToolCompleted` 接全、`dump_transcripts`，剩 `robit-web` 帧与渲染）；M3（Bot 进度行、`Bubble`、子会话落库 v9）未开工。差异与落地时发现的相邻缺陷见 §13 / §14
- 日期：2026-12-20（v4：并入实施注记。v3 加 D6；v2 按用户拍板重写，废掉 v1 的 role 体系、`mode` 参数、只读默认、v9 落库方案）
- 基线：`v0.16.0`（`6b209c8`）
- 涉及 crate：`robit-agent`（核心）、`robit-ai`（配置位）、`robit-tui` / `robit-gui` / `robit-web` / `robit-chatbot`（接线）
- 前置阅读：[`docs/roadmap.md`:63](roadmap.md#L63)（本能力的预告）、[`docs/robit-rfc-scheduled-tasks.md`](robit-rfc-scheduled-tasks.md)（共享句柄注入 `ToolContext` 的范式先例）

## 1. 决策记录与目标

### 1.0 用户拍板（2026-12-20，六条，本 RFC 全文以此为纲）

| # | 决策 | 落地方式 |
| --- | --- | --- |
| D1 | **只有 background 一种形态，系统固化，不可配置**。主智能体启动子智能体后继续自己的工作；子完成后通知主智能体；主可查询状态；并提供"等待完成"和"终止执行"的工具 | 派发即 `ToolResult::pending` 返回（复用 `async_runner`），无 `mode` 参数、无 `default_mode` 配置。工具面四个：`subagent` / `subagent_status` / `subagent_wait` / `subagent_kill`（§6） |
| D2 | **不继承主记忆，彻底隔离** | 子的 `MemorySettings.mode = MemoryMode::Off` → `build_memory_section` 返回空串（`memory.rs`:80 已验证），`memory.md` 一字不注入；记忆工具与 `search_history` 从子的工具面剔除（§5.4） |
| D3 | **子智能体必须有写能力，不是只读** | 子的工具面 = 父工具面镜像 − 排除集（§5.3），`write`/`edit`/`bash` 全在子里可用 |
| D4 | **能力默认开启** | `enabled` 缺省 `true`。⚠ 这是对仓库"不配置行为逐字节不变"惯例的**有意破例**，影响与补偿见 §1.0 注 + §8 |
| D5 | **不要角色、不要配置，子就是主能力的一个分身** | 删除 v1 的 `[app.subagent.roles]` 全套。子复用父的 `Arc<LlmClient>`（同模型）、父的 `Arc<SkillRegistry>`（同技能）、父的工具面镜像（同能力）。唯一的差异是**人格提示词**换成子专用模板（§5.5）、**记忆归零**（D2）、**调度不可见**（D6） |
| D6 | **子不能碰 `schedule_*`，调度任务仅主智能体可用**（2026-12-20 拍板，覆盖 v2 草案里"保留"的推荐） | 四个 `schedule_*` 进 `SUBAGENT_EXCLUDED_TOOLS`（§5.3），且**在 registry 层剔除**而非靠 `ctx.schedule = None`（否则子"看得见但必失败"，`schedule.rs`:30-34）。子想定期复查只能写进报告的建议后续，由主智能体自己登记 |
| D7 | **子只完成父分派的后台工作，不与用户交互**（2026-12-20 真机首跑后追加）。推论：凡是"把东西直接推到用户眼前"或"需要跨回合才能拿到结果"的能力，都不属于子 | 排除集新增三件（§5.3 第 ⑤⑥ 组）：`send_file`（Bot 宿主的出站通道）、`generate_image` + `query_task`（子的报告在 `TurnComplete` 即冻结，异步产物收不进报告）。父侧提示词补 **Design goal** / **Capability scope** 两条、子侧提示词重写能力边界，三段口径由 `both_prompts_state_the_child_capability_boundary` 钉住（§13-23） |

> **D3 + D4 合起来的必然后果**（必须先对齐再开工）：在 `auto_approve = true` 的宿主（Bot 无人值守是常态）里，一个由提示词驱动的后台子智能体可以**不经任何人工确认直接改文件**——这与父 Agent 现有权限一致，但**并发**且**在用户看不见的时候**发生。v1 靠"只读默认"回避，D3 取消了这个回避。因此本 RFC 把两条措施提到 M1 硬要求：① 确认冒泡（§7，手动模式宿主的子确认要能问到人）；② 并行写的冲突面在工具 description 与 `subagent_status` 里显式暴露（§5.6），把"一个文件集只交给一个写手"作为编排纪律交给主智能体。**不做静默的写锁**（会引入跨 Agent 的文件系统协调，成本远超收益，且假安全）。
>
> D4 的另一项代价：所有现存部署的系统提示词都会多出四个工具 schema（约数百 token）与一个新的失败面。可接受，但要在 CHANGELOG 里明写。

### 1.1 问题

Agent 只有一个上下文窗口，而**理解任务**与**执行细节**在窗口里互斥。后者产生大量一次性废文本——读 20 个文件找一处调用点、跑三轮测试看一个失败原因、跨 crate 清点依赖。这些文本进了主上下文就出不去，只能等压缩摘要把它（连同它证明的结论一起）压掉。

子智能体买的东西，按 D1-D5 之后的实际排序：

1. **上下文隔离**：中间过程不进父窗口，父只收到最终报告。
2. **不阻塞**：派发后父继续做别的事（D1），长耗时调研不再冻结对话。
3. **并行**：一次派多个互不依赖的方向，父自己收敛。
4. **分身执行**：把"能自包含验收的一坨活"整包交出去，含写操作（D3）。

**不买**：人格多样性、多智能体对话、DAG 编排。

### 1.2 非目标（本期不做）

- **子→父的正文流式回灌**：子的中间 `TextDelta` 进父 LLM。时序上做不到（C4/C5），且 D1 已让父不等子，价值主要靠报告满足。
- **角色 / 配置化**：D5 明确不要。除 `enabled` 与（2026-12-20 追加的）`max_parallel` 外，配额仍是编译期常量（§5.6），不是配置项。
- **子会话落库与 GUI 回放**：需 v9 迁移（C9），推到后续。本期审计只到日志 + 可选 JSONL。
- **孙智能体**：子的工具面不含 `subagent*`，**结构上** depth 固定为 1，无旋钮（§5.3）。
- **子智能体互相通信 / 结果共享**：无黑板、无管道。
- **把 `FrontendMessage::ConfirmationResponse` 死变体启用为主路径**（`agent.rs`:683 注明 reserved）：确认走 Frontend trait（§7），不复活它。

## 2. 硬约束（代码事实，逐条可复核）

设计地基。`v0.16.0` 行号。

| # | 事实 | 锚点 | 推论 |
| --- | --- | --- | --- |
| C1 | `AgentEvent` 十个变体**没有一个携带 session / depth / parent 归属字段**，唯一跨事件关联键是 `tool_call_id` | `event.rs`:83-155 | 子的 `TextDelta` 混进父事件流，GUI 会当父正文拼接；**子的 `TurnComplete` 更会把父会话状态打成 ready**（`gui/ui/src/App.tsx`:131 → store 收口）。⇒ 子必须挂独立 `Frontend`，父侧只见**自带归属键的转译事件** |
| C2 | `Agent::run(mut self, message_rx)` **按值吃 self**、返回 `()`；`run_turn` / `run_agent_loop` / `run_one_step` 全私有，`lib.rs`:25 只导出 `Agent` | `agent.rs`:509 / :747 / :770 / :889 | 没有"驱动一轮"的公开 API。⇒ 子 = 在工具内构造 `Agent::new`（11 参数，:210-222）后把 `run()` **当作一个 future 来 await**，投一条 `UserInput` 开回合；`turn_cancel()`（:454）必须在 `run` 吃掉 self **之前**取走 |
| C3 | `ToolContext` 构造点全仓库唯一，且不含 `Arc<LlmClient>` / `Arc<RobitConfig>` / `context_config` / `MemorySettings` / `auto_approve` / `turn_cancel` | `agent.rs`:1414-1426；字段表 `tool/mod.rs`:182-222 | 工具手上凑不齐 `Agent::new` 的参数。⇒ 新增运行期共享句柄字段，走 `ToolContext::schedule`（:221，注释已写明"绑定随 context 走、工具保持无状态单例"）确立的范式 |
| C4 | 一批 tool_calls **串行执行**；父回合执行期间 `run()` 顶层 `select!` **完全不读** `message_rx` / `done_rx` | `agent.rs`:1330 / :1428 / :607-694 | D1 的 background 形态正是为绕开这条而选：派发是**秒返回**的 pending，父不冻结。但 `subagent_wait` 会把父重新按在原地（等待期间用户消息与别的完成通知一律排队）——这是既有缺陷（`docs/roadmap.md`:84 同源），文档必须如实标注 |
| C5 | `AsyncTaskWork = BoxFuture<'static, ToolResult>`；`done_tx` 容量 **32** 且 `send().await` 会**阻塞生产方**；完成结果只在回合边界经 `handle_async_done` 以 **user 角色**追加通知并唤醒循环 | `async_runner.rs`:32 / :126 / :97-99，`agent.rs`:242 / :1875-1885 / :1897 | 派发路径几乎白送：`ToolResult::pending`（`tool/mod.rs`:135）+ `pending_tasks` 登记 + `query_task` + 回合边界唤醒，**零 Agent 语义改动**。⚠ 子的产出的最终归宿只能是一个 `ToolResult`（文本 + 可选图），别的都要另想办法 |
| C6 | 每次调用新建的 `cancel_token` 只对**已登记进 `pending_tasks`** 的任务有效（`handle_cancel_all` / `handle_cancel_task` 只 drain 那张表）；同步工具的 token **无人触发**，`tool/*.rs` 里**零处轮询** | `agent.rs`:1412 / :1442-1456 / :1902-1929，`docs/roadmap.md`:90 | background 派发走 pending 路径 ⇒ 子在 `pending_tasks` 里，**这条取消路是通的**。`subagent_kill` 不需要它（工具自己持有句柄，§6.4），但 `subagent_wait` 需要**回合级**令牌才能被 `/stop` 掐断 ⇒ C6 升级为 M1 前置项（§9 M0） |
| C7 | 确认通道**隐含"一个会话 = 一个 Agent = 一条串行确认流"**：Web 是**单槽**（新请求顶掉旧 responder ⇒ 旧等待者判为拒绝）；Bot 的回复寻址是"该 chat 第一个前缀匹配"，且关键词命中即 `return`（消息根本进不了 Agent）；GUI 等待**无超时** | `bridge.rs`:28 / :210-213，`confirmer.rs`:191-194，`manager.rs`:438-444，`gui/frontend.rs`:127 | **D3 + D1 让这条从"可延后"变成 M1 阻塞**：子可写 ⇒ 子会触发确认；子与父并发 ⇒ 同一会话可能同时挂 2 条以上待批。三处都撞：Web 顶掉父的、Bot 答错对象、GUI 无限等。⇒ §7 三处必修 |
| C8 | GUI 的 `requires_confirm` 是**硬编码工具名白名单** `matches!(name, "bash"\|"write"\|"edit")`，与 `ToolRegistry` 不同源 | `gui/frontend.rs`:51-54 | 子转发 `bash`/`write`/`edit` 时**恰好命中**该名单，按钮能渲染 ⇒ C8 **不再阻塞**子智能体 M1（v1 里它阻塞，因为 `subagent` 自身要确认）。但它仍是既有 bug：`generate_image`（`generate_image.rs`:167）、`forget`（`memory.rs`:370）、`schedule_create` / `schedule_edit`（`schedule.rs`:120 / :282）都返 `true` 而不在名单里 ⇒ GUI 死等。列为"顺带修"（§9 M0） |
| C9 | `sessions` 表无 parent 列，`CURRENT_SCHEMA_VERSION = 8`，活跃唯一索引 `(chat_id, source, namespace)`；`load_chat_messages` 按 session 全量取回、**不按 source 过滤** | `storage.rs`:85 / :272-282 / :301-303 / :1001 | 子轨迹一旦写进父 `session_id` 就会永久重放进父上下文并污染 `/context` 计量与 FTS。⇒ 本期**不落库**，日志 + 可选 JSONL 代审计 |
| C10 | `ToolRegistry` 存的是 `HashMap<String, Box<dyn Tool>>`，只有 `register` / `register_boxed` / `tool_names` / `contains` / `execute` / `requires_confirmation`，**没有移除或子集方法**；`Box<dyn Tool>` 不可 Clone | `tool/mod.rs`:241-243 / :253-273 | D5 要"镜像父能力再减几项"，`create_tools_from_config_with` 重建那条路**会丢宿主自己追加的领域工具**（`BootstrapOptions.extra_tools` 在宿主手里，重建方无从得知）。⇒ 唯一干净解：`Box<dyn Tool>` 改 `Arc<dyn Tool>`（对 API 无破坏：`register_boxed(Box)` 内部 `Arc::from`），再加 `mirror_excluding(&self, &[&str])`。这就是 §5.2 |
| C11 | `Arc<dyn Frontend>` 隐式 `+ 'static`；`Tool: Send + Sync`；`Arc<ToolRegistry>` **跨会话共享**，工具实例是全局单例 | `agent.rs`:124 / :212，`gui/state.rs`:284（`Arc::clone(&self.tool_registry)` 喂每个会话），`chatbot/manager.rs`:1268 | 子的一次性状态（累积正文、步数、收口通道）**绝不能存在工具 `&self` 上**，必须全在 `execute` 内构造的局部结构 + 共享注册表里。标识用 `ctx.tool_call_id`（每调用唯一） |

## 3. 总体架构

一句话：**子智能体 = 一个被当作 async 工具任务来跑的完整 `Agent` 实例**，它是父能力的分身（同模型、同技能、同工具面 − 排除集），但历史、记忆、人格、取消令牌全独立。

```txt
用户 ─▶ 父 Agent.run()  ◀─ select!{ message_rx | done_rx }   ← 回合边界才轮询（C4）
          │ 第 k 步：LLM 调 subagent(task="…", label="…")
          ▼
   execute_tool_calls（agent.rs:1330 串行）
          │ ToolContext{ subagent: Some(SubAgentContext), turn_token: <回合令牌> }   ← C3 新增
          ▼
 ┌──────────────────── SubAgentTool.execute（必须 <50ms 返回）────────────────────┐
 │ 1 闸：Semaphore::try_acquire_owned(max_parallel=4)  失败→ 立即错误回 LLM        │
 │ 2 建子：Agent::new(                                                             │
 │     llm_client = Arc::clone(父)          ← D5 同模型                            │
 │     tools      = 父 registry.mirror_excluding(EXCLUDED)  ← D3+D5+C10            │
 │     skills     = Arc::clone(父)          ← D5 同技能                            │
 │     frontend   = Arc<SubAgentFrontend>   ← C1/C7 独立出口                       │
 │     auto_approve = 父的 auto_approve     ← §7 确认策略即继承                     │
 │     memory     = MemorySettings{ mode: Off }   ← D2 彻底隔离                    │
 │     custom_prompt = SUBAGENT_PROMPT      ← D5 唯一差异                          │
 │   )                                                                             │
 │ 3 取 child.turn_cancel()（C2：必须在 run 吃 self 前）                           │
 │ 4 async_runner.submit(work = 驱动子的整段 future, cancel = ctx.cancel_token)    │
 │   → ToolResult::pending("已启动 subagent <id>…")  ← D1 派发即返回               │
 └─────────────────────────────────────────────────────────────────────────────────┘
          │                                       ┌──── 同一个 work future 内 ────┐
          ▼                                       │ run_fut = child.run(rx)  ← 不  │
   父 LLM 继续输出 / 派更多子 / 结束回合            │   spawn：丢弃 run_fut 即触发    │
          │                                       │   Agent::Drop 的级联取消        │
          ▼                                       │ select!{ 完成 | kill | 超时 }   │
   ┌── SubAgentFrontend（子的唯一出口）──┐          └───────────────────────────────┘
   │ TextDelta    → 累积，不外发（C1）    │                 ▲ 子的终局 ToolResult
   │ ToolCall*    → 里程碑转译            │                 │
   │ TurnComplete → 定稿报告 + 通知 waiter │                 ▼
   │ 确认         → 冒泡父前端（§7）      │   handle_async_done：以 user 角色追加
   └─────────────────────────────────────┘   "[后台任务完成通知]" + 唤醒父 LLM
             │ 转译后：                        （subagent 家族的结果在此**改写措辞**
             ▼   父前端渲染                       为子智能体口径，见 §6.1 注）
   AgentEvent::SubagentUpdate{ parent_tool_call_id, subagent_id, … }
```

## 4. 方案选择的根据（为什么是这个形状）

**子智能体是一个 `Agent`，不是一个会话类型，也不是一个新的前端。** D5 说"分身"——分身在代码上只能是"再开一个同样配置的 Agent 实例"。而 C2 把"另写一份回合循环"和"借用父 Agent 驱动一轮"两条路都堵死了：`run()` 吃 self 且不返回、`run_turn` 私有。

剩下的做法里，**把 `child.run(rx)` 当作 select 的一个分支来 await** 是最优的：

- 复用整条主循环 ⇒ 子的压缩、重试、`max_steps`、取消检查点、`Drop for Agent` 级联**全部自动生效**，一行不用重写。
- 不 `tokio::spawn` ⇒ **取消即 drop**，没有孤儿任务。这点很关键：`async_runner.submit` 的 `biased; select!`（`async_runner.rs`:97-99）在取消时是**直接 drop 掉 work future** 的，若我们把子 spawn 出去了，drop 只发生在外层，子的任务会在后台继续跑并且没人再读它的 `message_rx`。留在同一个 future 里，drop 就落到 `Agent` 身上，`Drop for Agent`（`agent.rs`:1932）会自己收拾。
- 不制造第三份回合循环。反面教材就在同一个文件里：`run_skill_turn`（`agent.rs`:1716）自己另写了一份 `for` 循环，于是**绕过了** `run_agent_loop` 的 `turn_cancel.begin()/end()` 配对（:771/:775），导致技能回合既停不下、回显还骗人——`docs/roadmap.md`:95-99 已为此记过账。

被否决的两条：

| 路线 | 内容 | 为什么否 |
| --- | --- | --- |
| B 宿主会话树 | 宿主 spawn 一个兄弟会话，`subagent` 工具只投任务、宿主把结果当新回合注回 | 与"chat ↔ Agent 一对一"正面冲突（Bot 的确认、typing、限流、落库全绑 `chat_id`），要改的是各前端的会话身份层而不是加个工具；结果回收退化成回合注入，`subagent_wait` 拿不到返回值。**成本 ≫ 收益** |
| C 重建子的 ToolRegistry | 用 `create_tools_from_config_with(config, …)` 现造子的面 | 会**丢掉宿主经 `BootstrapOptions.extra_tools` 追加的领域工具**（那份清单在宿主手里，重建方无从得知），"分身"就不完整。C10 的 `Arc` 化 + `mirror_excluding` 才是真镜像 |

## 5. 详细设计

### 5.1 `SubAgentContext`：运行期共享句柄

```rust
/// 由 Agent 在构造 `ToolContext` 时注入（`agent.rs`:1414 加一行）。
/// 字段全为廉价 clone（内部 Arc / 原子量），一次构造随父 Agent 存活。
#[derive(Clone)]
pub struct SubAgentContext {
    /// 子的 LLM：D5 分身 = 与父同一个 Arc<LlmClient>。
    pub parent_llm: Arc<LlmClient>,
    /// 父的工具注册表句柄，用于 mirror_excluding（C10）。
    pub parent_tools: Arc<ToolRegistry>,
    pub skills: Arc<SkillRegistry>,               // D5：同一份技能面
    pub frontend: Arc<dyn Frontend>,              // 只用于转译进展 + 冒泡确认（§7）
    pub working_dir: PathBuf,
    pub memory_dir: PathBuf,
    pub context_config: Option<ContextConfig>,    // 父的 [app.context] 原样透传
    pub context_window: Option<u64>,
    pub supports_images: bool,
    /// **确认与自动批准的总闸**：直接继承父 Agent 的 auto_approve（§7）。
    pub auto_approve: bool,
    pub group: Arc<SubAgentGroup>,                // 配额 + 注册表 + 深度常量
    // 注意：**没有** schedule 字段——子的 Agent 一律不接 with_schedule（D6 的第二层兜底，§5.3）。
}
```

`ToolContext` 新增两字段（构造点 `agent.rs`:1414 各加一行）：

```rust
pub subagent: Option<SubAgentContext>,   // None = 宿主未启用，四个工具不注册
pub turn_token: CancellationToken,       // 本回合取消令牌（C6，解 subagent_wait 的停不住）
```

`Agent` 侧只需一个 `pub fn with_subagent(mut self, ctx: SubAgentContext) -> Self`（与 `Agent::with_schedule`（`agent.rs`:320）同形），并幂等追加系统提示词 subagent 段（复用 `SCHEDULE_PROMPT_SECTION`（:194-206）的写法）。

> **构造入口有两处**：`Agent::new`（`agent.rs`:210，TUI `main.rs`:139 / GUI `state.rs` 走这条）与 `Agent::with_history`（:338，Bot `manager.rs`:1266 走这条）——两处各自建 `done_rx` 与 `TaskRegistry`（:242 / :414）。把子句柄做成**链式 builder**（而非再加一个构造参数）正是为了不在这两处各写一遍：`docs/roadmap.md`:98 已经为"两份实现各自漂移"付过学费（`max_steps` 裸字面量在第二份里独立存在了很久）。

> 不用现成的 `extensions: HashMap<String, Arc<dyn Any>>`（C3 的另一条既有路子）：那要求每个宿主各写一份注入（GUI/TUI 传的是空 map），消费端还要 `downcast`；而 `schedule_*` 已确立"专用字段 + `Option` 门控"的先例。同一件事在仓库里有两种做法时按先例走。

`SubAgentGroup` 是 `status` / `wait` / `kill` 三个工具与派发路径**共用的唯一状态源**（否则三者会各看一份真相，正是本仓库反复踩过的"两份实现各自漂移"）：

```rust
/// 与 TaskRegistry 同构（task_registry.rs:10-13 的纪律：std::sync::Mutex，
/// 只做纯 HashMap 读写，**持锁绝不跨 .await**）。随父 Agent 存活，跨会话无关。
pub struct SubAgentGroup {
    children: Mutex<HashMap<String, RunningChild>>,
    slots: Semaphore,                       // MAX_PARALLEL_SUBAGENTS（§5.6）
}
struct RunningChild {
    label: String,
    turn_cancel: TurnCancel,                // C2 在 run 吃 self 前取的——kill 就靠它（§6.4）
    state: watch::Receiver<SubAgentState>,  // wait 订阅它（§6.3）
    claimed: Arc<AtomicBool>,               // 与 handle_async_done 的去重 CAS
}
/// watch 里流转的状态：running(步数/当前工具/touched_paths) | completed(report)
/// | failed | cancelled | timeout。已完成记录保留到父 Agent 结束（上限 20 条，
/// 满了淘汰最旧的已完成项，**在途项永不淘汰**——口径同 feishu 的 prune_by_age）。
pub struct SubAgentState { … }
```

### 5.2 `ToolRegistry`：`Arc` 化 + 镜像子集（C10）

```rust
/// Box<dyn Tool> → Arc<dyn Tool>：对调用方零破坏——`register` / `register_boxed`
/// 签名不变（内部 `Arc::from(box)`），`BootstrapOptions.extra_tools: Vec<Box<dyn Tool>>`
/// 也不变。换类型的唯一目的就是让"镜像父的工具面"这件事可行（C10）。
pub struct ToolRegistry {
    tools: HashMap<String, Arc<dyn Tool>>,
}

impl ToolRegistry {
    /// 浅拷贝除 `excluding` 外的全部工具句柄。**共享同一批工具实例**——
    /// 工具本就无状态（C11），共享是对的，省掉整套克隆协议。
    pub fn mirror_excluding(&self, excluding: &[&str]) -> ToolRegistry
    pub fn requires_confirmation(&self, name: &str) -> bool   // 既有方法，不改
}
```

配套回归测试：`mirror_excluding` 后 `tool_schemas()` 的名字集合 = 父集合 − 排除集，且**宿主 extra_tools 在里面**（这是 C10 否掉路线 C 的直接证据）。

### 5.3 排除集：子拿不到什么（D2/D5/D6 + 防递归）

```rust
/// 子的工具面 = 父 registry 镜像 − 本表。16 件，分六组：
pub const SUBAGENT_EXCLUDED_TOOLS: &[&str] = &[
    // ① 分身边界：结构上无孙（§1.2）
    "subagent", "subagent_status", "subagent_wait", "subagent_kill",
    // ② D2 记忆隔离：不许读写长期记忆
    "memorize", "recall", "forget", "list_memories",
    // ③ 跨会话泄漏：读的是共享 SQLite
    "search_history",
    // ④ D6 调度专属主智能体：持久副作用不得由一次性分身埋下
    "schedule_create", "schedule_edit", "schedule_list", "schedule_view",
    // ⑤ D7 子不面向用户：Bot 宿主的出站通道
    "send_file",
    // ⑥ D7 子只有一个可交付回合：异步产物进不了报告
    "generate_image", "query_task",
];
```

- **深度是结构性的，不是提示词**：子里没有 `subagent`，所以"别再派子"这条纪律压根不需要写——LLM 撞不到墙。这是唯一可靠的防失控闸（提示词约束挡不住一个想解决问题的模型）。
- `write` / `edit` / `bash` **保留**（D3）。`read_image` 保留——它是同步工具（调用即返回文字描述），子的一个回合内就能拿到结果。
- **D7 第 ⑤ 组 `send_file`**：Bot 宿主（`robit-qq`/`robit-feishu`/`robit-wechat` 各自 `main.rs` 注册）会把文件/图片**直接推给真人**，绕过父对时机与措辞的判断。它在子里其实也执行不了——`build_child` 给子的 `Agent::new` 传的是空 `extensions`（`subagent.rs`:1260），而 `send_file` 唯一的句柄来源就是 `ctx.extensions["chatbot.platform_ext"]`（`send_file.rs`:95-106，全仓 `PLATFORM_EXT` 只有它一个消费者）。但"看得见、必失败"正是本节开头要避免的形态，所以照样进表。
- **D7 第 ⑥ 组 `generate_image` + `query_task`**（草案原本写的是"两者保留"，**核对实现后推翻**，见 §13-23）：子在一个回合内**拿不到任何异步结果**，机制上有三处叠加：
  1. 全仓只有 `handle_async_done` 会把 `TaskRegistry` 改成终态（`agent.rs`:1941-1942），而它只在 `run()` 的顶层 select 里被调用；`done_rx` 在进回合前就被 move 出 `self`（`agent.rs`:672-675），`run_turn` 根本摸不到它。**所以子在回合内 `query_task` 查自己刚提交的任务，永远返回 Pending。**
  2. 子的报告在 `TurnComplete` 那一刻就冻结了（`SubAgentFrontend::on_event` 的 `finalized` CAS，`subagent.rs`:973-985），之后即便 drain 阶段收到回灌也无法改写。
  3. 于是 `generate_image` 在子里只有两种结局：图先完成 → 落盘但**路径永远不会出现在报告里**，产物成孤儿；图没完成 → 子收口时 drain 取消任务，**图根本没生成**。两种都白烧额度。
  4. 因此这两件不是"限制能力"，是**去掉两个必然空转、且会诱导子误判"失败了"的死工具**。排掉 `generate_image` 后子里已无任何异步工具（全仓 `supports_async()` 为真者仅 `subagent` 与 `generate_image`），`query_task` 遂成纯死重。
  5. ⚠ **若日后要让子会生图**，前置条件是修终局判定：子有在途异步任务时 `TurnComplete` 不算终局，等它自己的 done 回灌再跑一轮后收口（与父语义对齐）。那是 M2+ 的活，本次按 A 方案只做排除。
- **通用纪律（由 ⑤⑥ 归纳）**：判一个工具该不该给子，问两句——**它能不能把东西直接推到用户眼前**；**它的结果需不需要跨回合才拿得到**。任一为是，就进排除表。别只靠"少注入运行期句柄"来禁用。
- **`schedule_*` 全部剔除（D6）**：调度任务只有主智能体能建、能改、能看。这不是"分身不配"，而是**语义与归属两处错位**：
  - **语义**：`schedule_create` 登记的是一个会**活过本次子任务**的定时器，而子是一次性的、且其 prompt 在触发时没有任何对话上下文可依赖（计划任务 RFC §7.1 明确要求"自包含"，正是为常驻会话设计的约束，套到一个随时可被 kill 的分身上不成立）。
  - **归属**：`ScheduleBinding` 的文档写得很直白——它在创建时"**fills … the `this_session` delivery target**"并"scopes every CRUD query"（`schedule/mod.rs`:109-111，字段见 :113-122）。也就是说子若拿到父的绑定，建出来的任务**会投递进父会话**：一个调研子能在用户毫不知情的情况下，往那条对话里预定未来的输入。这是 D1 的"完成后通知"之外的一条**回注通道**，必须堵掉。
  - 读侧（`list` / `view`）一并剔除：子没有理由知道本会话有哪些定时器，而"顺手看一眼再决定"正是模型会做的事。
  - ⚠ **必须在 registry 层剔除，不能靠不注入句柄**（这条最容易实现错）：子的 `Agent` 若不调 `with_schedule`，`ctx.schedule` 自然是 `None`——但工具实例仍在镜像来的 registry 里，schema 照旧发给模型，调用时才被 `sched_ctx()` 挡下并返回 `"Scheduled tasks are not available in this session…"`（`schedule.rs`:30-34）。那是**看得见、必失败**的最坏形态：白占 schema token、模型以为配错而重试、错误文案还会误导它去"换个会话"。所以真正的闸门是 `mirror_excluding`；不注入 `with_schedule` 只是**第二层兜底**（万一日后有人往排除表里手滑删了条目，子仍然动不了父的定时器）。两层都在，但职责不同，实现时别只做后者。
  - 由此得一条通用纪律：**凡不该让子拥有的能力，进 `SUBAGENT_EXCLUDED_TOOLS`；不要指望"少注一个句柄"等于禁用**。§5.4 的记忆工具隔离同理。
  - 连带影响：子若判断"这事该定期复查"，只能写进报告的**建议后续**，由主智能体决定并自己登记（§5.5）。

### 5.4 记忆隔离的具体口径（D2）

三处同时归零，缺一处都不算"彻底隔离"：

1. **注入面**：`MemorySettings { mode: MemoryMode::Off, dir: 子的私有目录 }` → `build_memory_section` 对 `Off` 返回 `String::new()`（`memory.rs`:80 已验证），`memory.md` 与日期文件**一个字都不进**子的 system prompt。
2. **写工具面**：`SUBAGENT_EXCLUDED_TOOLS` 含四件记忆工具（§5.3）——注意这是**必须**的：D4 之后 `memory_mode = "tools"` 的部署里，父有这四个工具，镜像会原样带过去。
3. **人格面**：`custom_prompt` 用子模板 ⇒ `PromptBuilder::with_custom_prompt`（`prompt.rs`:47）**绕过 `AGENTS.md` 查找**，父的项目约定不再进子（这是刻意的：那些约定是写给"和用户对话的那个助手"的）。连带后果是**子也拿不到宿主经 `system_prompt` / `system_prompt_file` 注入的人格**（H6），对纯工具型分身是对的，若某天要"分身的分身仍带人格"，那是新需求，另拍。

> 仍**保留** `Arc<SkillRegistry>`（D5 同技能面）：技能是提示词模板，不是会话状态，不构成记忆泄漏。但 `build_system_prompt`（`prompt.rs`:118-149）会把技能清单追加进子 prompt，而清单是按**父**的工具面校验的——子可能"看见一个自己调不动的技能"。M1 的处置：在子模板里显式声明其被裁剪的工具面（§5.5），并留 §11 待拍。

### 5.5 子的 system prompt（`prompts/subagent.md`，不可配）

正文在 **`crates/robit-agent/prompts/subagent.md`**，经 `include_str!` 编译期内嵌为
`SUBAGENT_SYSTEM_PROMPT`。**本节故意不再抄原文**——抄一份就有第二个信源，改文件时这里必定过期
（本节此前正是如此：它列的是三条纪律，实际已是四条，D7 的出站/生图/异步边界全缺）。要读现文看文件。

承载的四条，按 D2/D3/D6/D7 对齐：

- **身份与目标**：被主智能体派来独立完成一项任务，目标由上级给定、过程自主、产出是一份报告。
- **无用户面**（D7）：没有对话历史、看不到用户、用户不会回答；也**没有任何直达用户的出口**——被拒的授权操作写进"需授权清单"交上级决定。
- **交付契约**：最后一条消息就是交付物，写给只能看见这段输出的同事——结论、依据（精确到 `文件:行`）、未完成部分、需授权项。
- **能力边界**（D2/D6/D7）：保留读/搜/shell/改文件/技能；没有孙智能体、长期记忆、历史查询、计划任务、向用户发文件、**生图**、**查异步任务进度**。判断"该定期复查"就写进"建议后续"，由主智能体登记。

同一份边界在**父侧**由 `prompts/subagent-delegation.md` 的 Capability scope 一节承载，两处加上排除表由 `both_prompts_state_the_child_capability_boundary` 钉成一次断言（见 §13-23、§13-24）。

### 5.6 配额：常量为主，`max_parallel` 唯一可配（D5 + 2026-12-20 追加）

| 项 | 值 | 依据 |
| --- | --- | --- |
| `max_parallel`（**可配**） | 缺省 4，硬上限 16 | 与 `done_tx` 容量 32（`agent.rs`:242）相关：每个子终局发一条，留出余量给别的异步工具与多轮派发。真堆满了生产方 `send().await` 会**阻塞**（`async_runner.rs`:126），drain 只有 5 秒窗口（`agent.rs`:714-715），后果是结果按"永久丢失"记 error（:131-136）。**封顶而非照办**正是因为"配一个会静默丢结果的数"不如钳住并 WARN。`0` 视为未配置（0 = 注册了四个工具却一个都不能用，几乎肯定是笔误；要停用请用 `enabled = false`）。语义是**每 Agent 实例**（每会话/每 chat），进程内上界 = 活跃会话数 × 该值 |
| `timeout_secs`（**可配**） | 缺省 900s，`0` = 不限时 | 单子墙钟上限；到点取消子并产超时报告。⚠ **`0` 的语义与 `max_parallel` 的 `0` 相反**（那里 0 = 未配置，这里 0 = 不限），刻意跟随仓库对限制类键的既有口径（`max_output_bytes` / `max_media_bytes` / `typing_hold_secs` 皆 0 = 不限）——把 0 当未配置会让用户以为自己关掉了上限、实际拿到 900s。不限时仍受两道约束：父的 `/stop`（走 `turn_token`）与父 Agent 被 drop 的级联取消；放弃的只是"卡住的子自己会停"。解释收在 `resolve_timeout`，robit-ai 只回原值 |
| `MAX_REPORT_BYTES` | 16 KiB（常量） | 报告自截上限，**先于**父的 `max_output_bytes`（默认 50 KiB，`bootstrap.rs`:311-313）生效——子报告是结论，被通用截断从中间削掉是最坏结局 |
| `MAX_ACTIVITY_EVENTS` | 20（常量） | 每子里程碑条数上限，超出静默丢，末条写"…还有 N 步" |
| `MAX_STEPS` | 继承父 `[app] max_steps` | 不另设：分身语义优先 |

> **配套硬规则**：所有面向模型的文案（配额拒绝原因、`subagent_status` 的"并发上限 N"）必须读 `SubAgentGroup::capacity()`（生效值），**不许**读常量。理由很直白：把额度配成 2 之后还告诉模型"已达上限（4）"，等于用一个假数字指导它的下一步决策。这条有变异验证兜着（§13-15）。

> **不引入并行写文件锁**。D3 的多子并写同一文件是真实风险，但真解需要跨 Agent 的文件级协调（且会给"假安全"）。M1 的做法是把冲突面**暴露**出来：子的 `write`/`edit` 目标路径记进子状态（§6.2），`subagent_status` 显示每个在途子"已触碰：a.rs, b.rs"，工具 description 明写「同一批文件只交给一个子智能体；需要串就等」。把编排责任交回主智能体，而不是 harness 里藏一个会死锁的锁。

## 6. 工具契约（四个，全部免确认，全部系统工具）

注册纪律：`[app.subagent] enabled` 为真（**缺省真**，D4）时注册四个工具，**不受 `enabled_tools` 白名单影响**（`bootstrap.rs`:334-372 的既有系统工具口径）。`enabled = false` 时四个都不注册，LLM 完全看不见。

### 6.1 `subagent`（派发）

| 参数 | 类型 | 必填 | 说明 |
| --- | --- | --- | --- |
| `task` | string | 是 | **自包含**任务描述。子看不见当前对话，一切背景、涉及路径、判定标准、期望返回形式都要写进来 |
| `label` | string | 否 | 一句话说明，用于事件、状态表与日志；缺省取 `task` 首行（截 60 字符） |

- 无 `mode`（D1 固化 background）、无 `role`、无 `model`（D5）。
- `requires_confirmation()` = **`false`**：派发本身不改任何东西，真正的闸是子里那些需要确认的写操作（§7）。给派发再叠一层弹窗，与 D4「默认开启」的意图相反。
- `supports_async()` = `true`（`tool/mod.rs`:66 的 UI 提示位）。
- 返回 `ToolResult::pending("已启动子智能体 <id>（label）。完成后我会收到通知。", task_id)`。
- **终局通知的措辞**：子的结果沿 `handle_async_done` 回灌，那里的通知模板是 `"[后台任务完成通知] task_id=… (工具: …)"`（`agent.rs`:1875-1878）。M1 要让它对 LLM 更好读：在该模板前加一臂——`tool_name == "subagent"` 时改渲染 `"[子智能体 <id> 完成]"` + 报告，**这是 `handle_async_done` 唯一的改动**，一处、两个 match 臂，不动其它语义（仍 user 角色、仍唤醒循环）。不做也不会错，做了主智能体的可读性明显更好。
- 配额耗尽：返回**错误**（不是排队），文案直接给下一步指令：「4 个子智能体在途，上限 4。先 `subagent_wait` 等其一完成，或 `subagent_status` 看进度。」——排队会让父误以为派发成功了。

### 6.2 `subagent_status`（查询，D1 明要）

| 参数 | 类型 | 说明 |
| --- | --- | --- |
| `subagent_id` | string? | 省略 = 列出本会话全部子（在途优先，已完成按完成时序，最多 20 条） |

输出每行：`id · label · 状态(running/completed/failed/cancelled/timeout) · 已用时 · 步数/工具数 · 当前工具 · 已触碰文件(前 5 个) · 报告摘要或错误首行`。

数据来自 §5.1 的 `SubAgentGroup`（唯一状态源）。`subagent_status` 比现成的 `query_task` 多给的是：label、当前工具、步数进度、**已触碰文件**。父 LLM 靠"已触碰文件"判断两个子会不会撞车（§5.6 末注）。

### 6.3 `subagent_wait`（等待完成，D1 明要）

| 参数 | 类型 | 说明 |
| --- | --- | --- |
| `subagent_id` | string? | 等一个 |
| `all` | bool | 等全部在途子（与 id 互斥；都给 = 参数错误） |
| `timeout_secs` | int? | 缺省 **60 秒**（`WAIT_DEFAULT_SECS`）；生效值 = `min(本参数, 子墙钟上限)` |

> **草案这里写错了，实现后再次纠正**（2026-12-20 真机首跑）。草案写"缺省 = 子的墙钟剩余量，上限同"，落地时先取成 300 秒。两者都不行：那等于允许一次 `wait` 合法占掉父整个回合（墙钟缺省 900 秒），而 `wait` 的语义只是"我现在就要答案"的便利通道，不该有资格把回合钉住几分钟——实测模型确实这么用了（103.7 秒冻结，见 §13-20）。现取 60 秒，理由见 §13-21。

- 返回：完成子智能体的**完整报告**（等价于它回灌进历史的那份），多 id 时逐份拼接。
- **实现要点（C4）**：`wait` 必须自己 await `SubAgentGroup` 里的 per-task `watch::Receiver<SubAgentState>`，**不能**等 `done_rx`——`done_rx` 只在父 `run()` 顶层 select 被读，而此刻父正卡在工具里，永远不会读。等 `watch` 才是对的。
- **重复交付的去向**（必须定死，否则同一份报告进历史两次）：`RunningChild.claimed: Arc<AtomicBool>`。~~`subagent_wait` 取到报告时 `swap(true)`~~　**实现改为"先占后等"**（§13-7）：`wait` 在**进入等待循环之前**就 `claim(id)`；若退出循环时该子仍未落定（超时或被 `/stop` 掐断），则 `release_claim(id)` 把预约还回去——**否则这份报告日后到达时会被当成"已交付"而永久静默丢弃**，两头都不报错。work future 结束时若 `claimed` 仍为真，返回短占位而不是整份报告。CAS 依旧保证**恰好一条路径**携带全文；两个退出分支各有一条用例钉住：`stop_interrupts_a_blocking_wait_and_returns_the_claim`（取消）与 `wait_timeout_hands_control_back_instead_of_inviting_another_wait`（超时）。
- **代价要写进 description**：等待期间父回合停住，用户的新消息、`/stop` 之外的交互、其他后台任务的完成通知全部排队（C4）。`/stop` 本身能生效，靠的是 `turn_token`（C6→M0）。

### 6.4 `subagent_kill`（终止，D1 明要）

| 参数 | 类型 | 说明 |
| --- | --- | --- |
| `subagent_id` | string | 单个 |
| `all` | bool | 终止全部在途子 |

- **不走 `FrontendMessage::CancelTask`**——那条路只在 `run()` 顶层 select 被读（`agent.rs`:671），而 `subagent_kill` 正是在 select 分支**内部**执行，消息只会排队到回合结束，杀不动。正确做法：`SubAgentGroup` 里存着每个在途子的 `TurnCancel` 句柄（C2 取的），工具**直接** `.cancel()` 它。
- 子的主循环在检查点（`agent.rs`:792 step 边界 / :1055 逐 chunk）退出 ⇒ **不会留悬空 `tool_calls`**（既有归档纪律：已流出正文保留、未执行 tool_calls 丢弃，`docs/roadmap.md`:87）。
- 终局：work future 产出 `ToolResult::error("子智能体 <id> 已被终止")` + 已获得的部分文本；状态置 `cancelled`；`subagent_wait` 若正在等它，立刻返回该终局。
- 配额位（`Semaphore` permit）随 work future 结束释放，`kill` 不泄漏额度。

### 6.5 事件：`AgentEvent::SubagentUpdate`

```rust
/// 子智能体进展。**唯一**合法的父子可见性通道——`AgentEvent` 不带会话归属（C1），
/// 故本变体自带 `parent_tool_call_id` + `subagent_id` 作关联键，前端据此把子的
/// 活动挂到对应的 `subagent` 工具卡片下。不渲染子过程的端可安全忽略本事件
/// （与 `ScheduledTaskFired` 同纪律，`event.rs`:133-137）。
SubagentUpdate {
    parent_tool_call_id: String,
    subagent_id: String,
    label: String,
    phase: SubagentPhase,   // Started | Activity | Completed | Failed | Cancelled | Timeout
    summary: String,        // 一行，可直接显示；构造期截 200 字符
},
```

```rust
/// 子的唯一出口。**每个子任务一个实例**（在 execute 内现造，C11：工具实例是跨会话
/// 全局单例，任何 per-run 状态都不能挂在工具 `&self` 上）。
struct SubAgentFrontend {
    parent_frontend: Arc<dyn Frontend>,
    parent_tool_call_id: String,   // 归属键（C1）：父那次 subagent 调用的 id
    subagent_id: String,
    label: String,
    auto_approve: bool,            // §7 冒泡策略 + §6.5 是否转发 ToolCallRequested
    text: Mutex<String>,           // 子的 TextDelta 累积 → 报告正文
    thinking: Mutex<String>,       // 仅 dump_transcripts 用
    steps: AtomicUsize,
    tool_calls: AtomicUsize,
    touched_paths: Mutex<Vec<String>>,  // §6.2 冲突可见性
    activity_tx: mpsc::Sender<String>,  // 里程碑，try_send 满即丢
    state_tx: watch::Sender<SubAgentState>,  // §6.3 wait / §6.4 kill / §6.2 status 都读它
    claimed: Arc<AtomicBool>,            // §6.3 与 handle_async_done 的去重 CAS
}
```

`SubAgentFrontend::on_event` 的逐臂处置（把"子会发什么"钉成定义，不留未定义行为）：

| 子事件 | 处置 |
| --- | --- |
| `TextDelta` | 累积进 `text`；**不转发父**（C1） |
| `ThinkingDelta` | 累积进 `thinking`，默认丢弃，仅 `dump_transcripts` 落盘；它本身 display-only（`event.rs`:87-94），无结束标记，靠 `TurnComplete` 收口 |
| `ToolCallRequested` | 步数计数 + 里程碑一条（工具名 + 参数首行摘要）+ 记 `touched_paths`（`write`/`edit`/`bash` 的路径参数）→ 供 §6.2 冲突可见。**手动模式额外原样转发**，见下条 |
| `ToolCallResult` | 里程碑一条（带 `is_error`）；`result.images` **不跨层搬运**（只记数量与标签）——子的工具图混进父的多模态消息是未定义语义 |
| `TurnComplete` | **收口**：定稿报告 → `watch::send(Completed)` → 若未 `claim` 则由 `handle_async_done` 交付；**绝不转发父**（C1，否则 GUI 把父会话打成 ready） |
| `Error` | `watch::send(Failed)`；错误文本进报告 |
| `SkillTriggered` / `AsyncToolCompleted` / `ScheduledTaskFired` / `ContextInfo` | 里程碑一行，不转发 |

**确认卡片的前置（一处不得想当然）**：`GuiFrontend::request_tool_confirmation`（`gui/frontend.rs`:113-137）只往 map 里塞一个 `oneshot`，**自己不发任何事件**——React 的 Allow/Deny 按钮条靠的是先到的 `ToolCallRequested` 卡片（`App.tsx`:86-88 按 `requires_confirm` 把卡片置为 `awaiting_confirmation`，`ToolCard.tsx`:172 才渲染按钮）。所以子的 `ToolCallRequested` 若一律不外发，手动模式下子的写操作会**弹不出可点的卡**。规则：**`auto_approve = false` 时原样转发子的 `ToolCallRequested`**（`tool_call_id` 是 UUID，与父的不撞；GUI 的卡片键是 `session_id:tool_call_id`，天然分桶）；`auto_approve = true` 时只转里程碑，不给会话列表灌噪声。代价：手动模式下父的消息流里会出现属于子的工具卡片——**这是有意的**，用户要能看见"谁在要求改我的文件"，紧邻的 `SubagentUpdate{label}` 提供归属。TUI 的 Y/N 提示不依赖卡片存在（`tui/main.rs`:301-304 直接设 `input_mode`），转发只为观感一致。

**转译纪律**：只转里程碑不转正文；每子 ≤ `MAX_ACTIVITY_EVENTS` 条；`activity_tx` 用 `try_send` **满即丢**——UI 落后绝不得反压子（子可能跑十几分钟，父的 event channel 满时会挂住整条链，见 `tui_frontend.rs`:23 的 `send(event).await` 与 `tui/main.rs`:130 的容量 64）。

新变体要加臂的 exhaustive match（编译会逐个报，这是好事）：`tui/app.rs`:159、`gui/frontend.rs`:36、`chatbot/frontend.rs`:738、`robit-web/event.rs`:82、`agent.rs` 测试桩。

## 7. 确认：D3 让这节变成 M1 阻塞

子可写 ⇒ 子会触发 `requires_confirmation`（`write`/`edit`/`bash` 全是）。D1 让父子并发 ⇒ 同一会话可同时挂多条待批。C7 的三处隐含假设全部撞上。

**总策略（一个都不新增配置）**：子的确认姿态 = **继承父 Agent 的 `auto_approve`**（`SubAgentContext.auto_approve`，§5.1）。

- 父 `auto_approve = true`（Bot 无人值守常态）⇒ 子也 `auto_approve = true`，`agent.rs`:1369 直接短路，不问、不卡。**与父同权限同风险**，这正是 D3「分身」的语义。
- 父 `auto_approve = false` ⇒ 子的确认**冒泡给同一个真人**。技术上成立：Agent 是在 `agent.rs`:1375 直接 `await` `self.frontend.request_tool_confirmation()`，**不经过 `message_rx`**，而子的 `SubAgentFrontend` 转手调父前端，所以卡住的是子自己，父的循环不受影响（父此刻在 `run()` 顶层 select 里正常读消息，D1 的 background 正是这点救回来的）。
- 冒泡时**必须带上来源**，否则用户看到一条"bash 需要确认"却不知道是谁在问。做法：`ToolCallInfo`（`tool/mod.rs`:230-234）加 `pub origin: Option<String>`（值如 `"subagent a1b2"`），**不要改 `name` 字段**——GUI 的 `matches!(name, …)`（C8）与工具卡片图标都依赖它。

### 7.1 三处必修（M0，逐条对 C7）

| 端 | 现状 | 必修 |
| --- | --- | --- |
| `robit-web` | `ConfirmSlot = Arc<Mutex<Option<PendingConfirm>>>`（`bridge.rs`:28），注释 :24-27 明写"单槽，替换即把旧 responder drop 掉 ⇒ 旧等待者判为 deny" | 改成 `HashMap<tool_call_id, PendingConfirm>`；`resolve_confirm(id, approved)`（:208-218）**已经按 id 匹配**，改动面很小。**不改的后果**：子的确认把父的顶掉，父那一批工具被静默拒绝 |
| `robit-chatbot` | `check_confirmation_response` 取"该 chat **第一个**前缀匹配"（`confirmer.rs`:191-194），且 `handle_message` 关键词命中即 `return`（`manager.rs`:438-444） | 确认文案加短序号（`format_confirmation_prompt`，`confirmer.rs`:241-244 现只印"工具/参数/N 秒内有效"）：`⚠️ 需要确认 [3/4] · 子智能体 a1b2 · bash`；回复寻址扩为 `确认` = 最早一条（FIFO，兼容旧行为）、`确认 3` = 按序号、`确认 <id前缀>` = 按 id。**不改的后果**：父子同时待批时答错对象，且答"确认"的人以为在答父的 |
| `robit-gui` | 等待**无超时**（`frontend.rs`:127 `rx.await.unwrap_or(false)`）；`requires_confirm` 硬编码名单（C8） | ① 加超时（对齐 Bot 的 `confirm_timeout_secs`，缺省 60s 判拒绝），否则一个断线的 WebView 能把子永久挂住；② C8 的名单改成读 `ToolRegistry::requires_confirmation`——子的 `bash`/`write`/`edit` 恰好在名单里所以**不阻塞 M1**，但 `generate_image`/`forget`/`schedule_*` 的既有死等要一并收掉 |
| `robit-tui` | `request_tool_confirmation` 走 `confirm_tx` + `oneshot`（`tui_frontend.rs`:27-43）；主循环收到请求时**直接给 `input_mode` 赋值**，而 `InputMode::Confirmation` 是单格（`tool_call_id` + `Option<responder>`） | ⚠️ **草案在这里判断错了**（原文写"无需改动、只是观感、M1 接受"）。实情：第二次赋值会 drop 掉前一条的 `oneshot::Sender`，而 `tui_frontend.rs`:39-42 把"发送端消失"翻译成 `Ok(false)` ⇒ **用户从未看见、从未按键，父那次工具调用就被静默判成"拒绝"**。不是观感问题，是静默改写用户决策；而"父卡在确认上 + 子在后台也要确认"恰是 D1+D3 的典型形态。**必修**，见 §13-18 |

## 8. 配置（四个键，D4/D5）

```toml
[app.subagent]
enabled = true   # D4：缺省即开。显式 false 可整体关闭——四个工具不注册、提示词段不追加、
                 # 已登记的在途子随宿主关停
max_parallel = 4      # 在途上限；0 = 未配置，>16 钳到 16 并 WARN。语义是每 Agent 实例一份
timeout_secs = 900    # 单子墙钟；0 = 不限时（与 max_parallel 的 0 相反，刻意跟限制类键口径一致）
dump_transcripts = false  # 过程转写落盘；缺省关（写盘有副作用，不适用 D4 破例）
```

- **四个键，且都是"追加"而非原设计**：`enabled` 是唯一原定的开关；`max_parallel`（§13-15）、
  `timeout_secs`（§13-16）、`dump_transcripts`（§13-27）都是落地后按真机需要逐个放开的。
  D5 的原口径"配额全不做配置"仍然成立在**报告 16KiB、里程碑 20 条、无角色、无模型覆盖、无 mode 旋钮**上——
  放开的三个键有一个共同特征：**都是用户在自己机器上才会知道的量**（并发按钱包、超时按任务形状、
  转写按是否需要远程诊断），而不是模型行为参数。
  分工照仓库既有原则（`RateLimitSection` 的注释）：**robit-ai 只解析原值**（`resolve_subagent_max_parallel`
  返回 `Option<usize>`，不兜缺省不钳位），**策略在实现侧**（`SubAgentGroup::with_capacity` 一次性收口并 WARN）。
  两处各写一份数字就是"两个真相"的起点。
  ⚠ 唯一例外是 `dump_transcripts`：它的 resolver `resolve_subagent_dump` **返回 bool 而非 Option**，
  因为"缺省 false"就是行为本身、没有第二层收口可言；这也让它与 `enabled` 的缺省方向相反，别抄错。
- ⚠ **D4 是对仓库惯例的有意破例**。既有纪律是"新能力缺省 off，不配置行为逐字节不变"（`[app.schedule]` 即如此，其 RFC §8）。默认开启意味着：所有现存部署的系统提示词多四个工具 schema、多一段 subagent 纪律、多一个新失败面（模型可能过度派发）。补偿三条：① 一个 `enabled = false` 的干净回退；② CHANGELOG 在 `## [Unreleased]` 里明写"默认开启"并给出关闭方法；③ 工具 description 写清"不该用"清单（下面这段直接进 schema）。
- **description 里必须写的"不该用"**：一两步就能做完的事；需要用户来回确认的交互式任务；你已经知道答案的核对；需要看这段对话才懂的活儿（改成你自己做）；**需要同时写同一批文件的多个子**。"该用"：要读大量文件/日志才能回答的问题；可独立验收的子目标；多个互不依赖的方向（并行派）；只需要结论、过程不该留在当前上下文的重活。

## 9. 里程碑

### M0：前置修复（已全部落地）

D3/D1 把确认改造从 M3 提到 M1 门槛，所以 M0 变长。落地情况：

- [x] **C7-Web**：`ConfirmSlot` 改成按 `tool_call_id` 索引的 `HashMap`。`resolve_confirm` / `reject_pending_confirms` **签名未变**，宿主无需改代码。原"替换即拒旧"用例改写成 `concurrent_confirms_do_not_interfere`，并补 `duplicate_id_denies_the_previous_waiter`（同 id 重复仍拒旧，不挂死）与 `reject_pending_confirms_drains_the_whole_map`。有效性实证：临时插回 `pending.clear()` 模拟旧单槽，两条新用例各自命中自己的断言变红。
- [x] **C7-Bot**：待批加单调 `seq`，FIFO 只按 seq 排；文案带 `[N/M]` 与来源；答复支持裸关键词（=最早一条，逐字兼容）、`确认 N`、`确认 <id前缀>`（唯一匹配，歧义则不批准并提示）。**顺带修掉两个既有缺陷**：`chat_id` 含 `:` 时的跨会话串答复、以及极端情形下"删条目却返回 None"。实证：同形状 key 跑三次独立进程，`HashMap` 顺序各不相同、三次都没答最早那条 ⇒ 新用例在旧实现下约 1/8! 概率通过。
- [x] **C7-GUI**：确认加 60s 超时（具名常量，对齐 Bot 缺省）+ 三条路径统一摘 key；`requires_confirm` 改读同一份 `Arc<ToolRegistry>`。**C8 那个硬编码名单是用户今天就能踩的死锁**（`generate_image`/`forget`/`schedule_create`/`schedule_edit` 都返 true 而不在名单里），独立价值，已一并记进 CHANGELOG 的 Fixed。新增 `UiEvent::ConfirmationExpired` 收口卡片，见 §13-10。
- [x] **C6**：`ToolContext::turn_token` 接线（父回合令牌的快照）+ 端到端用例 `sync_tool_observes_turn_cancellation_mid_batch`。**变异验证**：把它改成 `CancellationToken::new()`（最自然的接错法）后该用例 4 秒变红——其余取消测试全都照绿，说明这条钉子买到了别处买不到的覆盖。`docs/roadmap.md`:89-94 的"进程级工具中断"由此只剩"轮询 + kill 进程树"两件事，本 RFC 未顺手改 bash。
- [x] **C10**：`Box<dyn Tool>` → `Arc<dyn Tool>` + `mirror_excluding` + `get`；公开 API 零破坏。回归含 `mirror_shares_the_same_tool_instance`（`Arc::ptr_eq` 证共享）与"extra_tools 被镜像到"那条。
- [x] **C1**：`ToolCallInfo.origin: Option<String>`，doc 里写明**不得把来源塞进 `name`**（C8 依赖 name 查 registry）。
- [x] **记忆隔离**：`MemoryMode::Off` 下 `build_memory_section` 返空（`memory.rs`:80 已核）；子的 `SubAgentContext` 由 `build_child` 硬编码 `mode: Off`，`oversized_report...` 与 `subagent_tools_absent...` 两组用例覆盖不可见性。

### M1：核心 + TUI（可独立发版）

- [x] `robit-agent::tool::subagent`：`SubAgentContext` / `SubAgentGroup` / `SubAgentState` / `SubAgentStatus` + `SubAgentPhase`（拆成两个，见 §13-5）/ `SubAgentFrontend` / 四个工具 / `SUBAGENT_EXCLUDED_TOOLS` / 常量表。两段提示词正文已从 Rust 字面量搬进 `crates/robit-agent/prompts/subagent.md` 与 `subagent-delegation.md`，代码侧只剩 `include_str!`（见 §13-24）。
- [x] `ToolContext.subagent` + `Agent::with_subagent`（**幂等**追加 `SUBAGENT_PROMPT_SECTION`；去重锚点从常量首行推导）。子的步数继承**不在这里**发生——原设计在此烘焙父的 `max_loop_iterations` 会造出一条静默的 builder 顺序不变式，已改到使用点现取（见 §13-17）。**接线范围比原计划大**：TUI / GUI / Bot 三处宿主全接了，理由见 §13-9。
- [x] **排除集生效（D2 + D6 + D7）**：`mirror_excluding(SUBAGENT_EXCLUDED_TOOLS)` 剔除 16 件，且子 `Agent` 一律不接 `with_schedule`（第二层兜底）。测试 `excluded_set_is_exactly_the_documented_sixteen` 把"16 件、六组、`write`/`edit`/`bash` 不得在内、`load_skill` 不得在内"钉成断言——有人往表里手滑加/删一项就会红。
- [x] 四个工具：派发走 `async_runner.submit`（返回 pending）；`status` / `wait` / `kill` 走 `SubAgentGroup`。`wait` 等的是自己的 `watch`，**不是** `done_rx`（C4 的时序决定了只能如此）。
- [ ] **未做**：`handle_async_done` 对 `tool_name == "subagent"` 的通知措辞（§6.1 的"一处两臂"）。现状是父收到 `[后台任务完成通知] task_id=… (工具: subagent)` + 子报告全文（报告首行已自带 `[子智能体 <id> · …]` 头，语义够用）。收益是纯可读性，推迟到 M2——**记在这里是为了别让它悄悄消失**。
- [x] `AgentEvent::SubagentUpdate` + 五处 exhaustive match 加臂（`tui/app.rs`、`gui/frontend.rs`、`chatbot/frontend.rs`、`robit-web/event.rs`、agent 测试桩）。
- [x] TUI：里程碑渲染成缩进的 `SystemNotice` 行（**不是**草案说的"往 `ToolStatus` 追加预览行"——`ToolStatus::Running` 没有 payload 字段，塞进去要动枚举；而事件天然晚于卡片入列，视觉上就挂在卡下。差异见 §13-12，递归渲染仍留 M2）。
- [x] 配置 `enabled` 缺省 `true`（`robit_ai::config::SubAgentConfig` + **唯一的**读取入口 `resolve_subagent_enabled`，禁手抄 `unwrap_or`）+ `docs/protocol.md`（`SubagentUpdate` 事件行、`subagent_update` 帧、`confirm_request.origin`）+ `docs/architecture.md`（并发待批一节，并订正了过时的"oneshot 单槽"表述）+ `CLAUDE.md`（工具表两行 + `[app.subagent]` 段 + `enabled_tools` 注释）+ CHANGELOG（Added/Changed/Fixed 三段，明写默认开启与回退方法）。
- [x] TUI 确认槽由单格改为 FIFO 队列（`App::pending_confirms` + `enqueue_confirmation` / `close_current_confirmation`），状态行显示 `[Y/N·还有 N 条待确认]`。**修掉的是本特性引入的一个静默缺陷**，见 §13-18。
- [~] 测试（§10）：**15 条里落了 13 条**。`robit-agent` 新增 38 条（`tool::subagent` 32、`tool::tests` 镜像与共享 3、`agent::tests` 同步工具取消端到端 + 提示词幂等各 1 共 2、`bootstrap::tests` 开关双向 1），另改写 1 条既有用例（`whitelist_gates_general_tools_but_not_system_tools` 的精确名单要含 `subagent*`）；`robit-ai` 配置解析用例扩展（新增 `dump_transcripts` 的缺省方向与键名拼错共 5 条断言）；**`robit-tui` 的 `app.rs` 此前无任何用例，本次新增 5 条**（3 条确认队列 + 2 条退出词，见 §13-22）；`robit-chatbot` confirmer 现 19 条、`robit-web` 17 条、`robit-gui` lib 4 条。全工作区 **1050 passed / 0 failed / 3 ignored**（基线 983，净 +67）。

  **已覆盖**：§10-1 镜像正确性、-3 无孙、-4 收口不串台（**已做变异验证**：把子的 `TextDelta` 改成转发给父前端，用例立刻以 `子事件泄漏进父通道：["TextDelta"]` 变红）、-5 去重降级、-6 kill 真能杀、-7 **经 `async_runner` 的取消**（补测过程发现并修掉一个真实缺陷，见 §13-14）、-9 配额不排队、-12 报告自截、-15 默认开启/关闭双向；另加一条**全链路 e2e**（真实父 Agent 携 `with_subagent` 跑完"派发 → pending 占位 → 子后台完成 → `handle_async_done` 回灌 → 父被唤醒答第二次"，四断言齐备）。

  - §10-8 **`/stop` 掐断阻塞中的 `subagent_wait`** 已覆盖（`stop_interrupts_a_blocking_wait_and_returns_the_claim`），并做**双向变异验证**：拔掉 `select!` 里的 `turn_token` 分支 → 用例等满 **30.11 秒**（正是子响应落地的时刻）后以 elapsed 断言变红；拔掉 `release_claim` → 以"要归还预约"变红。这条是 §12-3 那句"`/stop` 能生效"从**断言**变成**证据**的唯一途径。

  - §10-10 超时路径已覆盖（`timeout_secs` 配置化之后才写得出来，见 §13-16）。

  - §10-11 确认冒泡已覆盖（3 条用例 + 变异验证），且顺着它查出一个真缺陷并修掉，见 §13-18。

  - §10-14 原计划的"源码形状 grep 钉子"针对的是错的问题（编译器本来就拦得住）；真正会静默失效的 builder 顺序不变式已被**消灭**并由行为测试双向钉住，见 §13-17。

  **仍未覆盖，别当成已完成**（按风险排序）：
  - §10-2 记忆隔离：靠 `build_child` 硬编码 `MemoryMode::Off` + 排除集断言保证，**没有**直接断言"子的 system prompt 里没有 `memory.md` 内容"。
  - §10-13 事件限流。**核对时发现草案这条描述的是一个没被实现的机制**：它写"`activity_tx` 满时 `try_send` 丢弃且不阻塞子"，而本文件里 `try_send` **零命中**——实际落地是 `SubAgentFrontend::emitted: AtomicU64` 计数封顶（`subagent.rs`:753，超 `MAX_ACTIVITY_EVENTS = 20` 直接 return）。两条后果值得记下来：其一，反压靠的是"最多只发 20 次"而非"发送本身不阻塞"，每次 `on_event` 仍是 `.await`，所以**父前端若拖住，子会等它**（最多 20 次），"UI 落后绝不反压子"这句注释只在条数意义上成立；其二，剩下要测的前半句（条数 ≤ 20）其实是**便宜**的——`emit` 是同文件私有方法，直接拿 `Recorder` 当前端连发 25 条、数收到的 `SubagentUpdate` 即可，不需要造"事件比读得快"的泵。本次未写（超出 §10-8 范围），留在此处以免按草案原文去测一个不存在的东西。

### M2：GUI / Web 可见性 + 诊断

- [x] GUI：Rust 侧 `UiEvent::SubagentUpdate` / `AsyncToolCompleted` 早在 M1 就已在发，本批补的是前端——`types.ts` 补 `AsyncToolCompleted` 变体与 `ToolCallInfo.subagents` 轨迹、`store.ts` 新增 `appendSubagentUpdate`（按 `parent_tool_call_id` 挂卡）、`App.tsx` 补两个 case、新建 `SubagentProcessPanel.tsx` 复用 `ThinkingPanel` 的折叠范式（默认收起）。**顺带修掉一处错误前提**：异步工具的卡片不是"停在 running"，而是 `UiEvent::ToolCallResult` 不带 `is_pending`，提交那一刻就被盖成 success；已补齐 Rust 帧、落库、前端三处（见 §13-27）。
- [ ] `robit-web`：`WebEvent::SubagentUpdate` + 协议文档补 `subagent_update` 帧（C1 的归属键写进协议说明；下游 zimu-server 需同批升级，与 §7.1 的 map 改造一起发）。**本批未做**；另发现 `WebEvent::ToolResult` 同样丢 `is_pending`（`docs/protocol.md`:69 的三键），补它属帧契约变更，记在 §14-7。
- [x] `dump_transcripts`：子的过程写 `<working_dir>/.robit/subagents/<yyyymmdd>/<子id>.jsonl`，**缺省关闭**（有写盘副作用，不适用 D4 那次破例）；过期日期目录按**目录名**清理、保留 14 天——没复用 `[app.bot.media]` 的 `prune_by_age`，因为那套按 mtime 判龄，而跨盘/容器下 mtime 不可靠，日期目录名本身才是权威。两个被测试逼出来的实现要点见 §13-27。

### M3（按需，非承诺）

- [ ] 子会话落库（v9 `parent_session_id` + 子会话 `chat_id = NULL`；连带 `load_chat_messages` 的 source 过滤，C9）。
- [ ] GUI 子会话回看与并行时间线。
- [ ] 批量派发糖（`tasks: [...]`）与结果结构化。

### 连带文件清单（M0 + M1 一次看全）

| 文件 | 改动 | 里程碑 |
| --- | --- | --- |
| `crates/robit-web/src/bridge.rs` | `ConfirmSlot` 单槽 → `HashMap<String, PendingConfirm>`（:28/:79-100/:208-218）；回归测试 `replaced_request_denies_the_old_waiter`（:315-333）改写为"并存互不影响" | M0 |
| `crates/robit-chatbot/src/confirmer.rs` | 文案带序号与来源（:218-245）；回复按序号/id 寻址、裸"确认"仍 FIFO（:181-199） | M0 |
| `crates/robit-chatbot/src/manager.rs` | 若文案需知在途条数，`handle_message`（:438-444）的拦截点随之调整 | M0 |
| `crates/robit-gui/src/frontend.rs` | 确认加超时（:127）；`requires_confirm` 改读 registry（:51-54） | M0 |
| `crates/robit-agent/src/agent.rs` | `ToolContext` 构造点（:1414）补 `subagent` + `turn_token` 两行；`Agent` 加 `subagent` 字段 + `with_subagent`；`handle_async_done` 通知措辞（:1875）；subagent 提示词段 | M0/M1 |
| `crates/robit-agent/src/tool/mod.rs` | `ToolRegistry` 的 `Box`→`Arc` + `mirror_excluding`（:241-243/:253-273）；`ToolCallInfo.origin`（:230-234）；`pub mod subagent;` | M0/M1 |
| `crates/robit-agent/src/tool/subagent.rs` | 新增：四个工具 + `SubAgentContext` / `SubAgentGroup` / `SubAgentState` / `SubAgentFrontend` + 常量表 | M1 |
| `crates/robit-agent/src/event.rs` | `SubagentUpdate` + `SubagentPhase`（:83-155） | M1 |
| `crates/robit-agent/src/bootstrap.rs` | `enabled`（缺省 true）门控注册四个工具（系统工具区 :334-372）；构造 `SubAgentContext` 的 helper | M1 |
| `crates/robit-agent/src/lib.rs` | 导出 `subagent` 公开类型（:25-63 那一片） | M1 |
| `crates/robit-ai/src/config.rs` | `AppConfig.subagent: Option<SubAgentConfig>`（:199-230，仅 `enabled`，缺省 true） | M1 |
| `crates/robit-tui/src/{app.rs,ui.rs}` | `SubagentUpdate` 臂 + 卡片预览行（:159/:80） | M1 |
| `crates/robit-gui/src/{frontend.rs,events.rs,state.rs}` + `ui/src/{App.tsx,lib/types.ts,components/ToolCard.tsx}` | M2 渲染新臂 + 折叠过程区 + 补 `AsyncToolCompleted` 既有缺口 | M2 |
| `crates/robit-web/src/event.rs` + `docs/protocol.md`:59-71 的帧表 | `subagent_update` 帧（含归属键说明） | M2 |
| `CLAUDE.md` / `docs/architecture.md` / `docs/roadmap.md`:63 / `CHANGELOG.md` | 工具表新增四件 + "默认开启"明写与回退方式；roadmap 那条待办改"已落地（M1）"；CHANGELOG `[Unreleased]` 条目 + 发版时的 compare link 纪律 | M1 |

## 10. 测试计划

纯函数 / 单元级，不引 mock 框架（仓库惯例）。

1. **镜像正确性（C10/D3）**：父 registry 含 `extra_tools` 的领域工具 + `bash`/`write`；`mirror_excluding(SUBAGENT_EXCLUDED_TOOLS)` 后 `tool_names()` = 父集 − 排除集，**领域工具仍在**、`subagent*` 与四件记忆工具与 `search_history` 与**四个 `schedule_*`**（D6）全**不在**。拔掉 `Arc` 化就写不出这条——它是路线 C 被否的钉子。
1b. **D6 的排除是注册层的、不是句柄层的（§5.3 的坑）**：构造子的 registry 时**不调** `with_schedule`，断言子的 `tool_schemas()` 里**根本没有** `schedule_create`（而不是"有但调用返回 not available"）。这条用例是防回归的关键——若日后有人把 `schedule_*` 从排除表里删掉而以为"子没句柄所以安全"，此测试立刻变红；同时也证明第二层兜底存在（真的调到了仍会失败）。
2. **记忆彻底隔离（D2）**：`memory_mode = "tools"` 的 config 下，子的 system prompt 不含 `memory.md` 内容、不含记忆工具名；`build_system_prompt` 的 `{memory_section}` 处为空串。
3. **无孙（结构性）**：子的 `tool_schemas()` 里没有 `subagent`——不是运行时报错，是 LLM 看不见。
4. **收口不串台（C1）**：子跑完一整轮 → 父的 `event_rx` 里**绝不出现**子的 `TextDelta` 与子的 `TurnComplete`（这两条会污染父正文并把父会话打成 ready）。`auto_approve = true` 时子的事件**只有** `SubagentUpdate`；`auto_approve = false` 时**允许**子的 `ToolCallRequested` 原样出现（§6.5「确认卡片的前置」），断言其 `tool_call_id` 与父的不撞。这条最容易被"顺手全文转发一下"破坏，是核心回归钉子。
5. **`wait` 不经 `done_rx`（C4）**：父卡在 `subagent_wait` 期间子完成 → `wait` 返回完整报告，**且**随后 `handle_async_done` 不重复注入全文（`claimed` 已置位，只更新 `TaskRegistry` 与发 `AsyncToolCompleted`）。反向用例：`wait` 超时 → 通知照常回灌一次。两条合起来证明"CAS 恰好一条携带全文"。
6. **`kill` 真能杀（C7/C2）**：`subagent_kill` 后子的 tokio 任务在有限时间内消失（`run_fut` 被 drop ⇒ `Agent::Drop` 级联），断言父历史里**没有悬空 `tool_calls`**、终局是 `cancelled`、Semaphore permit 已还。
7. **取消不泄漏（C2 的关键陷阱）**：把 `subagent` 提交成 pending 后触发 `ctx.cancel_token.cancel()` → `async_runner` 的 `biased select` 直接 **drop work future**（`async_runner.rs`:97-99）→ 断言子 Agent 也随 drop 结束、不出现"父已判取消而子仍在后台写文件"。这条最阴，必须钉。
8. **`subagent_wait` 可被 `/stop` 掐断（C6）**：等待中触发 `turn_token.cancel()` → 工具即时返回、不拖到子自然结束。
9. **配额**：第 5 个并发派发 → 返回可读错误（不是排队）+ `INFO` 日志。
10. **超时**：`SUBAGENT_TIMEOUT` 触顶 → 报告含"超时于第 N 步"、子被收、状态 `timeout`。
11. **确认冒泡（§7）**：子调 `write` 且父 `auto_approve = false` → 断言父前端收到**一条** `request_tool_confirmation`、`ToolCallInfo.origin` 非空、`name` 仍是 `"write"`（**不能被改名**：GUI 的 registry 查询与卡片按钮依赖它，C8/§6.5）；**且确认之前已有一条子的 `ToolCallRequested` 到达父前端**（GUI 靠它渲染可点的卡）；父 `auto_approve = true` → 确认一条都不发、子的 `ToolCallRequested` 也不外发。
12. **报告自截**：超 `MAX_REPORT_BYTES` 的报告在进父截断**之前**已自截，且尾部结构没被削掉。
13. **事件限流**：子跑 50 步 → `SubagentUpdate` 条数 ≤ `MAX_ACTIVITY_EVENTS`；~~`activity_tx` 满时 `try_send` 丢弃且不阻塞子~~（**草案写的是没被实现的机制**：实现里没有 `activity_tx`、`try_send` 全文件零命中，限流是 `SubAgentFrontend::emitted` 计数器封顶。别照后半句去测，核对结果见 §10 末"仍未覆盖"）。
14. ~~源码形状钉子：断言 `turn_cancel()` 早于 `child.run(..)` 被 move。~~ **草案写错了，实现时纠正**——那个顺序违反是 use-of-moved-value，编译器本来就拦得住，不需要测试。真正会静默失效的是 `with_subagent` 与 `with_max_steps` 的先后（写反了不报错、不警告，子的步数悄悄退回 20，且 `subagent` 字段私有、外部无从断言）。落地做法不是加 grep，而是把取值推迟到使用点，让顺序彻底无含义，再用行为测试双向钉住（§13-17）。
15. **默认开启（D4）**：`[app]` 完全缺省的 config ⇒ 四个工具**在** registry 里；`enabled = false` ⇒ 四个都**不在**且提示词无 subagent 段。

## 11. 待拍板

| # | 问题 | 推荐 | 备选 |
| --- | --- | --- | --- |
| A | ~~子能否碰 `schedule_*`~~ | **已拍板（2026-12-20，D6）：不能**，四个 `schedule_*` 全进排除集，仅主智能体可用。落地要点见 §5.3（必须 registry 层剔除，不能只靠 `ctx.schedule = None`） | v2 草案曾推荐"能"（分身语义 + 手动模式仍问得到人），被否：`ScheduleBinding` 会把新任务**投递进父会话**（`schedule/mod.rs`:109-111），等于给子开了一条 D1 之外的回注通道 |
| B | 子的 `max_steps` | 继承父 `[app] max_steps`（20） | 单独设更小值（如 12）。倾向先继承、真机看到失控长流再收 |
| C | 并行派发是否要求**显式** `subagent_wait` 才能读结果 | 不要求：`handle_async_done` 的回灌通知就是结果送达 | 要求（更可控，但违背 D1"完成后通知主智能体"） |
| D | GUI 的确认超时缺省值 | 60s（对齐 Bot `confirm_timeout_secs`） | 120s；永不过期（否：一个断线 WebView 会把子永久挂住，正是 §7.1 要修的） |
| E | 子的技能清单 | 沿用父的 `Arc<SkillRegistry>`（D5） | 按子的裁剪面重建一份 registry（更诚实，但"分身"面又少一层）。留 M2 看真机误用率再定 |

## 12. 风险与已知不足（诚实边界）

1. **多子并写同一文件**：D3 + D4 的直接后果，**不靠锁解决**。缓解 = `subagent_status` 暴露 `touched_paths` + description 明写纪律（§5.6 末注）。根治需要文件级协调，不在本期。
2. **幻觉性完成**：子说"已检查 12 个文件无问题"，实际读了 3 个。报告里的执行痕迹与 `touched_paths` 是缓解，不是根治。
3. **`subagent_wait` 期间父回合冻结**（C4）：用户消息、其他后台完成通知全排队。`/stop` 能生效（靠 C6 的 `turn_token`），其余不能。这是 D1 之外的既有缺陷，本 RFC 不修。
   （**已验证，不再是断言**：`stop_interrupts_a_blocking_wait_and_returns_the_claim` + 双向变异，见 §13-19。这条之所以必须验——整条"父冻结可接受"的论证就挂在这半句上，如果 `/stop` 也掐不断，那 M1 交付的就不是"有代价的便利"而是"无法中断的死等"。）
   **但真机首跑暴露了这条被忽略的一半**：冻结不只是"用户选了 wait 才有"的代价——模型会**自己主动**去调 `subagent_wait`，把一个本可 3 秒收尾的回合钉成 103 秒的死等，于是 D1 承诺的"完成时主动通知"永远不会出场（见 §13-20）。这条从"可接受的代价"升级成"必须靠文案劝退的行为"，已按纯文案修正。
4. **子随父死**：父 Agent 被 drop（Bot 空闲过期 `session_timeout_minutes`，`manager.rs`:212）⇒ `Drop for Agent` 取消在途子（`agent.rs`:1932），报告永久丢失，与现有异步工具同语义（`async_runner.rs`:131-136 记 error）。不做重放：重放要持久化子任务状态，正是 §9 M3 的东西。
5. **成本翻倍是结构性的**：子的调用**不计入**父的 `max_steps` / `max_tool_calls_per_turn`（每 Agent 实例独立计数，`docs/roadmap.md` 已写明两套闸门的独立性）。一个用户回合的 LLM 调用上界从 20 变成 `20 × (1 + 4×20)` 量级，实际由 `MAX_PARALLEL_SUBAGENTS` + `SUBAGENT_TIMEOUT` 双重压住。真机按钱包调常量。
6. **子过程不可回看**（M1/M2）：TUI/GUI 只有里程碑行，`dump_transcripts` 才有全量。诊断远程部署够用，追问细节不够。
7. **确认冒泡的 UX**：M1 之后，Bot 群里可能出现"父的一条 + 子的一条"确认并排。§7.1 的序号寻址解决了正确性，没解决观感。若真机反馈吵，正解是给子**单独一条消息线**（不是合并进度行），属 M3。
8. **`Frontend` 的隐含假设仍未被类型表达**：C7 后半那句——"一个会话 = 一个 Agent = 一条串行确认流"。本设计靠"子用独立 Frontend + 冒泡时带 origin + 前端按 id 建映射"绕开，但它是**约定**而非**类型约束**。下次谁再往嵌套方向走（比如子会话树），得先把 `origin` 显式化到 trait 层。

## 13. M0 + M1 实施注记（与草案的差异）

落地于 v0.17 批次的 M0 + M1（`cargo test --workspace` 1041 passed / 0 failed / 3 ignored，基线 983）。逐条记实现与本文不一致处，**并注明理由**——将来读代码的人需要知道哪个是刻意的。其中 §13-14 / -17 / -18 三条是**实现推翻草案**的情形（草案给的方案要么多余、要么判断错误），保留原判断是为了让后来者知道错在哪。

1. **`retain_names` 换成 `mirror_excluding`（§4.3 → 落地 §5.2）**。草案里 `retain_names` 是配合 v1 角色体系的"allow 列表最终仲裁"；D5 取消角色后，子的面变成"父的镜像 − 排除集"，语义是**减法**。`ToolRegistry` 内部因此从 `Box<dyn Tool>` 改为 `Arc<dyn Tool>`（`register` / `register_boxed` 签名不变，公开 API 零破坏），并加 `get(name) -> Option<Arc<dyn Tool>>`。回归测试 `mirror_keeps_domain_and_write_tools_and_drops_the_excluded` 就是这条改动的存在理由：**重建**注册表会丢掉宿主 `extra_tools` 的领域工具，镜像不会。
2. **§5.1 的"只减不增"构造期校验取消了**。草案要求 `role.tools ⊆ parent_tool_names` 并 WARN 点名被剔除项——那是给"allow 列表由用户手写"设计的。改成镜像后，子的面在定义上就是父的子集，**不可能放大权限**，校验成了空话。少一份代码、少一个可能写歪的分支。
3. **`resolve_model_ref`（§4.7）整项作废**。M0 原要在 `robit-ai` 开一个按 `provider/model` 精确解析的公开入口，那是给"角色可换弱模型"用的。D5 之后子直接复用父的 `Arc<LlmClient>`，没有第二个模型要解析。`C10` 约束仍在表里（它是事实），但不再有消费方。
4. **`SubAgentContext` 去掉了 `config` / `supports_images` / `parent_tool_names` 三个字段**。`supports_images` 由 `Agent::new` 从自己的 `llm_client` 现取（`agent.rs`:1430）；另两个见上条。`SubAgentContext::new` 最终 9 个参数。
5. **状态枚举拆成两个**：`SubAgentStatus`（`Running|Completed|Failed|Cancelled|Timeout`，状态机唯一真相）与 `SubAgentPhase`（多一个 `Started`、把 `Activity` 与 `Running` 分开，只用于事件）。草案里两者混用一个 `SubagentPhase`，落地时发现这会诱导写出 `if phase == Activity` 这种把"可见性"当"状态"的判断。`SubAgentPhase::from_status` 是唯一转换点。
6. **`SubAgentFrontend` 没有草案里的 `activity_tx` 通道**。多一条内部 channel 就多一个消费者任务，而里程碑条数已被 `MAX_ACTIVITY_EVENTS` + 200 字符双重封顶，直接 `parent_frontend.on_event().await` 就够，"满即丢"的保护由计数承担。**残留风险**（未变）：父前端若阻塞，子会跟着等——这是 `Frontend::on_event` 的固有契约，TUI 的 64 容量通道（`tui/main.rs`:130）是设计上更该被质疑的那一环。
7. **`subagent_wait` 的去重从"交付时 CAS"改成"预约时 CAS"（§6.3 强化）**。草案写"取到报告时 `swap(true)`"，实现时发现这与驱动协程的完成路径是**平手竞争**：谁先读到终态全看调度，报告可能进历史两次、或一次都没有。改成 wait **在开始等待前**就占位，竞态消成确定序；配套 `release_claim` 只在子仍未落定时归还，否则那份报告会因"所有人以为已交付"而静默丢失。测试 `claimed_report_is_delivered_as_a_short_placeholder` 钉住降级路径。
8. **`kill` 用一个专属 `CancellationToken`，不只是子的 `TurnCancel`**。`TurnCancel::cancel()` 取消当前 token 后**立刻装填一个新的**（`cancel.rs`:100-110），若此刻子恰在两次回合之间，那一刀砍在空处。所以 `ChildEntry` 同时存 `kill`（驱动协程等它，与子的内部状态无关）和 `turn_cancel`（打断子当前回合），两者一起发。测试 `kill_short_circuits_the_child_and_reports_partial` 用一段"发半句就静默"的流验证 kill 不需要等到超时。
9. **三个宿主全接了线，不只 TUI（§9 M1 扩了范围）**。原定 K 拍板"TUI 先行"，但 D4「默认开启」让这条变成硬要求：工具由 `bootstrap` 按 config 无条件注册进共享 registry，宿主不附句柄就是**"模型看得见四个工具、每次调用必失败"**。所以 `tui/main.rs`、`gui/state.rs`、`chatbot/manager.rs` 三处都调了 `with_subagent`，并且都排在 `with_max_steps` **之后**——`with_subagent` 读父此刻的 `max_loop_iterations` 烘焙成子的步数上限，顺序反了子就沿用默认 20 而非配置值。**配额语义明确为每会话/每 chat 一份 `SubAgentGroup`**（`MAX_PARALLEL_SUBAGENTS=4` 不是全局），三处注释都写了"不要优化成跨会话共享"。
10. **C7-GUI 的超时收口新增了一帧 `UiEvent::ConfirmationExpired`（草案没有）**。实现时发现草案对 GUI 缺陷的严重性判断**偏重了**：Agent 在确认返回 false 后到发出 `ToolCallResult` 之间没有 await 点（`agent.rs`:1482→1514），所以卡片今天其实会被那条结果盖成 `error`、不会永远显示按钮。新帧买的是三样不依赖上游不变式的东西：结构保证、正确的终态语义（expired ≠ tool error）、以及 responder 被摘走那条**不会有** `ToolCallResult` 的路径。同时它刻意**不写库**——`update_tool_message` 有个既有的双行污染缺陷（见 §14-1），为一条瞬时状态去碰它风险更大。
11. **C7-Bot 的序号是"渲染时快照"，会移位**。`[N/M]` 里的 N 在早期条目被答复后会前移，用户照旧截图回 `确认 3` 可能指到别的条目。因此文案同时印 id 前缀（不受移位影响）。彻底消除要永久编号（`确认 #7` 全局单调），语义更硬但对现存用户更陌生——留作 §12 的 UX 开放项。**兼容性**：裸关键词"确认/取消"仍是"答最早一条"，逐字不变。
12. **TUI 的里程碑渲染成缩进 `SystemNotice` 行，不是卡片内嵌**。`ConversationEntry`（`tui/app.rs`:80）没有 parent/children 字段、全 crate 无折叠能力，递归渲染是 M2 的活。事件天然晚于对应 `subagent` 卡片入列，视觉上就挂在那张卡下面，够 M1 用。
13. **`SubagentUpdate` 在 Bot 端只 trace、不发消息**（`chatbot/frontend.rs`）。IM 每多一条消息都占出站配额、编辑还受 5 QPS 约束；子的直播在 IM 上没有便宜的落点。`auto_approve=false` 时子的 `ToolCallRequested` 会原样转发（GUI 的确认按钮挂在先到的卡片上，不转发就弹不出可点的卡），这是 §6.5 那条"确认卡片的前置"的实现。
14. **落地时发现的真实缺陷：取消经 `async_runner` 时会留下一个"假在途"的子，且守卫的第一版写法本身是错的**。
    - **症状**：`subagent_kill` 之外的另一条取消路径——父被 `/stop`、或父 Agent 被 drop（Bot 会话过期）——走的是 `AsyncTaskRunner::submit` 里的 `biased; select!`，它**直接 drop 掉 work future**（`async_runner.rs`:97-99）并自己合成一条"已取消"结果。于是 `run_child` 末尾的落定代码一行都不执行：并发额度会随 `permit` 自动归还（Semaphore 语义），但子任务状态永远停在 `Running`，`subagent_status` 于是**对主智能体撒谎**——它会以为还占着一个位置而不敢再派。
    - **修法**：加 `FinalizeOnDrop` 守卫，drop 时若仍未终态就落定为 `Cancelled`（正常路径已是终态，`finish` 返回 false 变 no-op，不会把 `Completed` 改判）。
    - **踩坑记录（值得留着）**：守卫第一版写在 `run_child` **函数体内部**，测试在全量并行下稳定翻车。原因是 `biased select!` 会**先**轮询取消分支，而令牌可能在 spawn 与首次 poll 之间就已触发（`execute` 里 `submit` 前后没有 yield 点）——此时 work future 是在**从未被 poll 的状态下**被 drop 的，函数体的局部变量压根不存在，守卫形同虚设。改成**参数传入**（它是 future 的字段，无论是否被 poll 都会 drop）才正确。这类"未 poll 的 future 也会 drop 其字段"的细节，注释里写清了。
    - **验证**：`cancel_via_async_runner_does_not_leave_a_phantom_running_child`；把守卫的 `finish` 调用注释掉后该用例以 `取消后子的状态必须落定，实际仍是 Running` 变红。同一条测试的第一版还有第二个坑：mock 用空 body 让子的请求瞬间失败、走完了正常路径，导致单跑绿、全量红——最终改成 `set_delay(30s)` 让子真的拖住。
15. **`max_parallel` 由常量改为配置项**（2026-12-20 用户追加，是 D5"配额不配置"的唯一开口）。连带三处不只是"加个键"：
    - **缺省方向分裂要防**：`enabled` 缺省**真**、`max_parallel` 缺省 4，而 `[app.schedule]` 的 `enabled` 缺省**假**。robit-ai 因此只留两个 resolver 作唯一读取点，宿主一律走它们——手抄 `unwrap_or(false)` 是必然的翻车方式（已写进 `resolve_subagent_enabled` 的 doc 与三处宿主注释）。
    - **策略不放解析面**：`resolve_subagent_max_parallel` 只回 `Option<usize>` 原值；缺省、`0` 视为未配置、超界钳位全在 `SubAgentGroup::with_capacity` 收口并 WARN。依据是仓库既有分工（`RateLimitSection` 注释："the resolving/validating code lives with the implementation"）。
    - **配置化把"文案读常量"变成了缺陷**：拒绝原因与 `subagent_status` 的"并发上限 N"原先直接插常量，现在必须读 `group.capacity()`。变异验证：改回读常量后，配成 2 的用例以"拒绝文案要报生效值 2，不是缺省 4"变红——这正是配置化最容易留下的那种静默谎言。
    - **键名要有用例钉**：`SubAgentConfig` 依惯例不加 `deny_unknown_fields`，写错的键会被静默忽略成死配置（`[channels.*.rate_limit]` 踩过）。新增 `test_parse_subagent_config_and_default_direction` 覆盖全字段 / 部分 / 缺省 / typo 四态，并显式断言"缺省 = 开启"的方向。
    - 配额语义仍是**每 Agent 实例**（每会话 / 每 chat），没改成全局——一个群跑满就饿死另一个群是更糟的失败模式。进程内总上界 = 活跃会话数 × `max_parallel`，已写进配置文档与 CHANGELOG。
16. **`timeout_secs` 也改为配置项**（2026-12-20 用户批准），带来两点超出"多个旋钮"的东西：
    - **`0` 的语义与 `max_parallel` 相反**（这里 0 = 不限时，那里 0 = 未配置）。这是刻意选择而非疏漏：仓库里所有限制类键（`max_output_bytes` / `max_media_bytes` / `typing_hold_secs`）都是 0 = 不限，若这里把 0 当未配置，用户写 `timeout_secs = 0` 会以为自己关掉了上限、实际拿到 900 秒——**最坏的静默误解**。`resolve_timeout_maps_unset_zero_and_explicit` 专门钉住这个相反方向，防止日后有人"统一"掉。
    - **它把一条原本无法测试的路径变成了可测的**。§10-10（子卡住 → 超时收手 → 状态 `timeout` → 报告点名超时）在超时是 900 秒常量时进不了单测，只能记进"仍未覆盖"。现在 `timeout_terminates_the_child_and_reports_it` 用 1 秒超时配 30 秒 `set_delay` 的 mock 覆盖，并做了变异验证（定时分支改成永不就绪 → 以"应在 1 秒超时附近收手，实际用了 30.03s"变红）。§10-8 / -13 两条仍未覆盖。
    - 实现落点：`SubAgentContext.timeout: Option<Duration>`（`None` = 不限）；`run_child` 的定时分支走 `sleep_until_deadline(Option<Instant>)`，`None` 时 `pending()` 永不就绪，其它 select 分支照常工作。`subagent_wait` 的上限也随之挂钩子的超时（等一个不限时的子到天荒地老没有意义），配 `timeout_secs = 0` 时回落到 `WAIT_DEFAULT_SECS`。
17. **§10-14 的原方案是错的，已换掉**——这条值得留着，因为它示范了"给静默不变式加测试"和"消灭不变式"的差别。
    - **草案说的风险不存在**：`child.turn_cancel()` 写在 `child` 被 move 之后 → E0382，编译器拦。为它写源码 grep 钉子是给不存在的问题开药。
    - **真正的静默不变式**在 `Agent::with_subagent` 里：`ctx.max_steps = self.max_loop_iterations` 于是一次次调用时读父的值，于是宿主必须"先 `with_max_steps` 后 `with_subagent`"。三处宿主当时都靠注释警告——注释挡不住重构，写反了无警告无报错，子的步数悄悄退回 20，而 `subagent` 字段私有、外部没有断言入口。
    - **做法**：把继承从 builder 移到使用点。`Agent::subagent_context_for_call()` 在每次构造 `ToolContext`（全仓唯一构造点）时现取父当前的 `max_loop_iterations`，`with_subagent` 不再赋值。于是**不变式被消灭，而不是被守住**，宿主怎么写都对；成本是每次构造 ToolContext 多一个字段赋值（本来就要 clone，可忽略）。
    - **测试不需要新增公开 API**：`agent.rs` 的 `mod tests` 就在同一文件，可直接读私有的 `agent.subagent`。`subagent_child_step_cap_is_independent_of_builder_order` 断言正序 / 反序 / 未覆盖 `max_steps` 三种排法都得到同一个值。**变异验证**：把使用点的继承去掉，该用例在第一条断言就红（"子的步数应继承父的 [app] max_steps"）。
    - 顺带订正三处宿主注释与两处 `SubAgentContext` 文档——它们原本写着"顺序是硬要求"，改动后就变成假的。**过时的注释比没有注释更坏**，所以这一步不是可选的收尾。
    - 仍然没测的一处（也决定不测）：若有人给 `group.register()` 传一个新建的 `TurnCancel::new()` 而不是子的那份，编译能过。追了后果：`kill` 令牌仍在 `run_child` 的 select 里被观察，所以 `subagent_kill` 依然能停住子；退化的是"优雅停止"变成"硬 drop"（跳过子 `run()` 的 drain 与回合检查点，少几行归档文本）。功能没坏，只是变粗糙，为它写测试收益不划算。

18. **TUI 的确认槽是单格的：父子并发确认时，前一条会被静默判成"拒绝"。草案把它判成"观感问题、M1 可接受"是错的**。
    - **链路**：主循环收到 `ConfirmRequest` 时直接 `app.input_mode = InputMode::Confirmation { .. }`。第二次赋值会 drop 掉前一条的 `Option<oneshot::Sender<bool>>`；而 `TuiFrontend::request_tool_confirmation` 把 `rx.await` 的错误分支写成 `Ok(false)`（`tui_frontend.rs`:39-42）。于是不报错、不警告、屏幕上从未出现过那个提示，父 Agent 的历史里却留下一句 `User rejected this tool call`——模型于是以为用户不同意。
    - **为什么是本特性引入的**：之前一个 TUI 进程只有一个 Agent，工具串行执行（`agent.rs`:1330），结构上不可能有两条并发确认。D1（后台）+ D3（子可写）第一次让它成为常态。我当时写的"父在 idle 时子的确认是唯一常见情形"恰好说反了。
    - **修法**：`App` 加 `pending_confirms: VecDeque<ConfirmRequest>`；`enqueue_confirmation` 入队并在当前无展示项时上屏；`close_current_confirmation` 答复后提队首；`ui.rs` 状态行显示 `[Y/N·还有 N 条待确认]`——否则用户答完当前条会以为处理完了，而下一条其实还堵着。
    - **为什么不在子一侧排队**：碰撞的另一方是**父自己的**待批，`SubAgentFrontend` 根本看不见它，锁放不到正确的位置。正确位置是前端按到达顺序排队——这与 Web 的 map 化、Bot 的 `seq` 化同一个方向：三处前端原本都隐含"一个会话 = 一条串行确认流"，现在都显式支持多条。
    - **测试**：`robit-tui` 的 `app.rs` 此前一条用例都没有，本次 3 条。核心断言不是"哪条上屏"，而是**还没轮到的那些 responder 必须都活着**（`unanswered()` 用 `try_recv() == Err(Empty)` 判——旧行为的全部症状就是它被提前 drop）。**变异验证**：把 `enqueue_confirmation` 退回旧的直接赋值，两条用例同时变红。
    - 顺带修掉的相邻问题：`is_finished()` 在 `tokio::sync::oneshot::Receiver` 上不存在（mpsc 才有），测试改用 `try_recv`。这是写测试时撞出来的，不是先验知识。

19. **§10-8 补测时顺手查出两条"看着像在测"的死语句**。
    - **补的测试**：`stop_interrupts_a_blocking_wait_and_returns_the_claim`。数值间距是刻意的——子的 mock 延迟 30 秒、子的墙钟显式设成 `None`（不限时）、`wait` 自己的上限给到 60 秒，断言却要求 3 秒内返回。这样"提前返回"只可能有一个来源。取消延时 300ms 发出，**必须大于 `WAIT_POLL` 的 100ms**：否则测的是"开局就揣着已取消令牌"那条平凡路径，掐不断阻塞中的等待也照样绿。
    - **顺带钉住的第二条不变式**（写用例时才想到，比第一条更要紧）：中断**必须归还预约**。`wait` 是"先占后等"，若在 `/stop` 这条退出路径上漏掉 `release_claim`，这个子的报告日后完成时会被当成"已交付"而永久静默丢弃——父被打断、子写完的东西再也不见，**两头都不报错**。这比"卡住三十秒"难查一个量级，且只有把 `/stop` 与预约机制放在一起看才会想到。变异验证：拔掉 `release_claim` 后用例以"要归还预约"变红。
    - **查出的问题**：`tools_report_unavailable_without_context_handle` 与 `status_tool_surfaces_touched_paths_for_conflict_checks` 两条用例的**末尾**各有一句 `ctx.turn_token.cancel();`，后面没有任何断言。它们是我在早期草稿里试探取消路径留下的，后来改了写法却忘了删。危害不在于多跑一行，而在于**后来人 grep `turn_token` 会命中这两处、误以为取消行为已有覆盖**——而当时全仓确实没有任何一条用例测过"`/stop` 掐断阻塞中的 `wait`"。已删。无断言的语句比没有语句更坏：它在搜索里长得像覆盖，实际是零。
    - **一处做法上的自我纠正**：本次没有再用脚本原地重写源文件做变异，改用定点 `edit` 逐条替换 + 事后 `git diff` 核对改动面（确认生产代码 0 改动）。原因是 CHANGELOG 里记的那两条未归因偶发都紧随原地重写之后（见该节"一处未归因的观察"）；换成定点替换后，本次收尾的一轮全量（1042 passed）与一次 `--all-targets` 检查（0 warning）皆绿。**样本量是 1，这不构成排除了那个怀疑**，只是把可疑变量从这次操作里摘掉了。

20. **真机首跑：机制全对，行为全错——父模型自己把回合钉了 103 秒，D1 的"主动反馈"根本没机会出场**。
    - **现象**（用户报"没有主动反馈结果，问了才返回"，日志 `.robit/logs/robit-2026-12-20.log`，父 session `91154e5b` / 子 `3b045508`）：18:00:17.580 派发（386µs 返回，不阻塞 ✅）→ **18:00:20.98 `subagent_status`** → **18:00:23.72 `subagent_status` 又一遍** → **18:00:26.65 `subagent_wait`，阻塞 103.702 秒** → 18:02:10 拿到 7131 字报告 → 18:02:26 答 1199 字 → 18:02:26.08 `[async] task done` **无用户输入自动起新回合**（125 字 + status + 333 字）。
    - **先排除三个"其实没坏"**：① 中间 60 秒空档不是卡死，是子在生成 6453 字 / 3686 completion tokens 的长报告；② 回灌路径是通的，`handle_async_done`（`agent.rs`:1976）注入通知后直接 `run_agent_loop`，日志末尾那个回合就是它自己起的；③ TUI 主循环常驻读事件流（`main.rs`:314 的 `event_rx.recv()` 在顶层 select 里，不按回合状态设闸），里程碑行会渲染。**所以坏的不是链路，是模型的选择不**。
    - **根因在文案，三处**：派发返回的 pending 占位符写着"你可以继续别的工作；它完成时你会收到通知，**也可以随时用 subagent_status / subagent_wait 查它**"——前半句是弱建议，后半句立刻把轮询和等待并列成同等可选项；`SUBAGENT_PROMPT_SECTION`（`agent.rs` 里 `with_subagent` 追加的那段）五条讲完"该派什么/不该派什么/别撞文件/报告不是结论"，**独独没有一条讲派发之后该干什么**，反而两处正向提到 `subagent_wait`（"要串行就先 subagent_wait"）；`subagent` 与 `subagent_status` 的 description 又各自推了一遍。模型照着做，完全在预期之内。
    - **修法（纯文案，零机制变更）**：占位符改成命令式默认动作"**现在请收尾本回合**"+ 明写代价（"等待期间整个回合是停住的，用户的新消息和其它后台完成通知全排在后面"）+ 点名"别轮询 status（它只会反复回答'还在跑'）"；提示词加一条 **Once you dispatch, wrap up the turn**；`subagent_status` description 补"**用途是撞车检查，不是进度轮询**"；把"要串行就先 subagent_wait"（两处）改成"等完成通知到了再派下一个"——原句把 wait 写成串行化的**唯一**手段，而通知路径本来就能串行，这是把副作用当成了工具。
    - **为什么 27 条用例 + 十道变异一个都没抓到**：这不是代码不变式，是**模型面对的激励结构**。测试能证明"`wait` 会阻塞且能被 `/stop` 掐断"，永远证不了"模型不该去调它"。**教训：凡是把选择权交给模型的机制，文案就是它的一半实现**，而这一半此前只被当作说明书写。真机跑一次顶十道变异。
    - 与本 RFC 决策无冲突：D1（派发即返回 + 完成回灌）恰恰要求父不该守着；本次是把实现偏离决策的地方掰回来，不是改决策。

21. **`subagent_wait` 的缺省等待从 300 秒降到 60 秒；行为指导全部收回提示词，工具返回值只报事实**（2026-12-20，用户批准默认值 + 用户纠正分层）。
    - **为什么单靠文案不够**：`subagent_wait` 的 description **原本就写着**"通常不需要它 / 只在下一步决策依赖报告时才等 / 代价是本回合停住"（`subagent.rs`:1529-1538），机制、劝退、代价三样齐全，模型还是连着查两次 status 再 wait 满 103.7 秒。所以**不能归因为"模型不知道"**——那条劝退在 schema 里属于冷读，而派发返回的占位符是热读（刚拿到 tool result、正要决定下一步），后者一句"也可以随时用 subagent_status / subagent_wait 查它"就压过了几十行之外的说明。位置与时机，不是内容。
    - **还有一层不是文案能解释的**：那次是单目标任务，派发之后父**确实无事可做**。对它而言"结束回合让用户干等"像半途而废，"当场等完再答"更像负责——日志支持这个读法：两次 status 之间各输出了 74 / 65 字（在播报进展），到 wait 那步是 **0 字直接调工具**。行为形态是"我在替你盯着"，不是"我以为没人会通知我"。所以新加的那条 `Once you dispatch, wrap up the turn` 不是在补知识，是在**指定动作优先级**。
    - **分层被用户纠正（本条的实现口径）**：第一版我把纠正指令写进了 `subagent_wait` 的超时返回值（"**现在请结束本回合**、别再调 wait 或轮询 status"），还为此写了断言。用户指出这是错的分层——**行为指导属于提示词，返回值只报事实**。已改：占位符、超时/返回值、以及 `subagent_status` / `subagent_wait` 两处 description 里与提示词逐字重复的策略句（"通常不需要它 / 只在…才等"、"不必靠它探进度"）全部删除，现在 description 只讲"这个工具是什么 + 什么代价"。理由是结构性的：策略有两个信源就一定会分头演化，改一处漏一处，而且没有单一真相源可审。**这条纠正同时废掉了下面"纠正时机"那套论证**——它建立在错误的分层上，本 RFC 不再主张。
      残留的同类重复（**已知、本次未动**）：`subagent` 自己的 description 里那两段"该用 / 不该用"与提示词的 `Delegate for / Do not delegate for` 基本同义。它属于"工具的适用面"而非"调用后该做什么"，且是本次特性之前就定稿的文案，动它等于重写工具文档——留作 M2 一并审，别在半改状态下留着两套口径。
    - **短默认值仍然保留，但理由换了**：60 秒不再解释成"制造纠正时机"，而是**冻结时长的上界**——即使模型仍选择当场等，回合最坏也只停 60 秒而非 300 秒。到点返回的是事实（"等待结束，仍在途：X。子完成时你会收到通知。"），下一步该怎么做由提示词决定。两种"没等到"由前缀区分（`等待结束，` vs `本回合被取消，`）。
    - **真机验证（18:34–18:36，session `177046f6`，模型 qwen4-max）**：派发结果 `content_len=653` 证明新占位符生效。18:35:25.940 派发（529.7µs）→ 18:35:27.248 父回合结束（**130 字、0 个工具调用**）→ 子 `ls` + `read`×2 → 18:35:40.220 子 `Agent stopped`（1330 字）→ 18:35:40.221 `[async] task done` → **无用户输入自动起回合**，18:35:43.544 送达 817 字报告。全程 **`subagent_status` 0 次、`subagent_wait` 0 次**——这就是 D1 承诺的形状。
      ✅ **"仅靠提示词是否足够"已在真机闭环**（2026-12-20 19:14–19:20，宿主是 **`robit-qq`**，不是 TUI——别记错取证面）。祈使句删除后的三轮会话共 **3 次派发、`subagent_status` / `subagent_wait` / `subagent_kill` 合计 0 次**：19:17:02 派 `ab4d13ac`；19:18:15 **同一批连派两个**（`41ebb876` + `8542b314`，"Iteration 0: 2 tool calls executed"）后父 261 字收尾、**距派发仅 2 秒**；两个子分别在 19:18:25 / 19:18:31 完成，各自触发一个**无用户输入的通知回合**，产出 2157 字与 1049 字的汇报。这正是 D1 承诺的形状，而且是并行派发 + 双通知，比单次用例更有说服力。
      附带在真机确认了 §2-C10/D3 的镜像机制（**注意这是 D7 之前的观测**）：bot 会话里 `child_tools` = `[bash, edit, find, generate_image, grep, load_skill, ls, query_task, read, send_file, write]`——`send_file` 是宿主自己 `main.rs` 注册的，能出现在子的清单里，证明镜像读的是**该会话的父 registry**而非全局表（同一条日志在 18:35 的 TUI 会话里没有它）。而 13 件排除项（`subagent*` / 记忆×4 / `search_history` / `schedule_*`）一个都没漏进去。
      D7 之后这份清单会缩成 `[bash, edit, find, grep, load_skill, ls, read, write]`（8 件）——**这是从排除表推导的，尚未再跑一轮真机确认**；下次在 Bot 上跑子时值得核一眼日志里那行 `child_tools`，它是最便宜的面审计。
      TUI 侧的 subagent 行为未在这轮重跑（18:36 之后本仓库日志里没有任何 TUI 会话，18:36→19:14 之间零行），但提示词与占位符是宿主无关的同一份文本。
    - **文案与常量不许分头演化**：`timeout_secs` 的参数说明用 `format!` 插 `WAIT_DEFAULT_SECS`；`description()` 返回 `&str` 插不了值，留字面量并由 `wait_wording_states_the_effective_default` 守着。**变异验证**：把常量改成 90 → 插值那处自动跟上、字面量那处以"description 要写出生效缺省 90 秒"变红。这与 §13-15"配额文案要读生效值"是同一类静默谎言。
    - **测试**：`wait_timeout_reports_still_running_and_returns_the_claim`（上限生效 + 超时分支也 `release_claim` + **只断言事实句、不断言任何指令**）；`stop_interrupts_a_blocking_wait_and_returns_the_claim`（取消分支）。两者的"卡住的子"夹具共用 `spawn_stalled_child`——`MockServer` 必须随返回值存活，否则子瞬间拿到连接错误落终态，两条用例会双双退化成"测了个已完成的子"。**变异验证**：把超时返回里的纠正指令换回中性文案时 `wait_timeout_...` 曾以"到点必须给出动作指令"变红——那次验证是在分层被纠正**之前**做的；指令现已删除，该断言随之删除，改由"只断言事实句"守住返回值不掺策略。
    - **仍然存在的缺口（诚实记录）**：模型可以显式传 `timeout_secs: 600`，此时只受子墙钟（缺省 900）约束，照样能钉住十分钟。本次只调**缺省值**（批准范围内），没加显式上限。若真机看到模型学会传大数，再收一道 `WAIT_MAX_SECS` 钳位。
    - 无法证实的部分说清楚：**始终没看到模型的自述理由**。TUI 那两轮 thinking 命中 0 条；bot 那轮其实**收到了** thinking 增量（`robit_chatbot::frontend` 打了 4 次 "thinking deltas received (not rendered)"），但前端不渲染、内容不落盘，所以能记的仍然只有"到达过"这一事实。因此"模型为什么这么选"是从时序与行为形态**推**的，不是它自述的；而"改文案是否有效"这一条**已经**有真机对照（18:00 有 status→wait，19:14 之后 0 次），不靠推断。要再收紧因果，做的是 A/B（同一句任务、新旧文案各跑一遍，比 status/wait 次数），不是继续在返回值里加祈使句。

22. **TUI：裸 `exit` / `quit` 不退出程序**（与子智能体无关，同一次真机测试撞出来的）。旧行为把它当普通输入发给模型——实测换来一次 LLM 往返（qwen4-max，3.9k tokens、87 字回答教用户"请用 /exit"），程序照旧不退，只能 Ctrl+C（日志 18:20:13 发消息 → 18:20:17 回答 → 18:20:22 才释放目录锁）。`/exit` `/quit` 一直都在（`app.rs`:365），缺的只是不带斜杠的形态。现于 `handle_user_input` 入口拦截，**只认整行恰好等于**这两个词（大小写与首尾空白不敏感）：前缀或包含匹配会把"怎么在 bash 里 exit 一个循环"这类真话吃掉，那是比"退不出去"更糟的失败模式，故 `exit_inside_a_sentence_is_still_a_message` 专门守这条边界。**变异验证**：把拦截条件短路掉，`bare_exit_and_quit_quit_locally_without_reaching_the_agent` 以「整行 "exit" 应触发本地退出」变红，而边界用例照绿——两条各守一半。代价说清楚：想真把单词 `exit` 发给模型时得带上别的字（多行输入即可）。**验证口径**：这条只有单元测试（双向 + 变异），19:14 那轮真机跑的是 `robit-qq`，日志里 18:36 之后没有任何 TUI 会话，所以**未在终端里手工复验过**——`/exit`、`/quit`、Ctrl+C 三条旧路径不受影响（改动只在非斜杠分支之前拦截），风险面很小，但记清楚比事后补认强。

23. **D7 的由来：草案断言"`query_task` 保留，子只能看见自己的任务"——那句话描述的是一个不存在的隔离属性，实际属性是"子在回合内拿不到任何异步结果"**。
    - **触发点**：用户在真机日志里看到子的 `child_tools` 含 `send_file`，指出"子不需要和用户交流，不该有它"，并要求把能力范围写进两侧提示词。核对时顺带查了 `query_task`，才发现 §5.3 原来那句"保留 `query_task`，但要写清子只看得见自己的后台任务——这是隔离不是泄漏"**方向就错了**：真正的结论是它在子里**永远查不到结果**，而不是"查到的范围小"。
    - **机制（三处叠加，逐行核实）**：① `TaskRegistry` 全仓只有 `handle_async_done` 会写终态（`agent.rs`:1941-1942），而它只在 `run()` 顶层 select 里被调；`done_rx` 进回合前就被 move 出 `self`（`agent.rs`:672-675），`run_turn` 摸不到 ⇒ 子回合内 `query_task` 恒为 `Pending`。② 子的报告在 `TurnComplete` 即被 `finalized` CAS 冻结（`subagent.rs`:973-985），之后 drain 收到回灌也改不了。③ 于是 `generate_image` 在子里两种收场都亏：图先完成 → 落盘但路径进不了报告，产物成孤儿；图没完成 → 子收口时 drain 取消任务，图压根没生成。
    - **为什么"可见但必错"比"没有"更坏**：这不是理论洁癖。`send_file` 在子里已经因空 `extensions` 必然返回"只在聊天平台可用"——一个跑在 QQ 上的子收到"这工具只在聊天平台可用"，是纯粹的误导；`query_task` 更糟，它每次都返回格式正确的 `Pending`，模型很可能据此判定"生图卡住了/失败了"并写进报告。**死工具不是无害的，它会喂给模型假信号。**
    - **落地**：排除集 13 → 16，新增第 ⑤⑥ 组（`send_file` / `generate_image` / `query_task`），理由与 D6 同构（registry 层剔除，句柄缺席只作第二层兜底）。父侧提示词补 **Design goal** 与 **Capability scope** 两条（明确"不能向用户出站、不能生图、不能查异步进度"，并解释为什么生图连"等一会儿"都不成立）；子侧提示词重写能力边界，删掉那句已经错的"异步任务结果会自己回来唤醒你"。
    - **三段口径钉成一条测试**：`both_prompts_state_the_child_capability_boundary` 同时断言排除表、`SUBAGENT_PROMPT_SECTION`、`SUBAGENT_SYSTEM_PROMPT` 三处说的是同一批能力，防止"改了表忘了提示词"这种最典型的漂移。**变异验证**：从父提示词删掉 "generate images" 一项，该用例即以「父侧提示词缺了能力边界的一项：generate images」变红。`SUBAGENT_PROMPT_SECTION` 为此从私有改为 `pub(crate)`（仅测试可见，不动公开 API）。
    - **镜像测试补的是落地断言而非名字断言**：`mirror_keeps_domain_and_write_tools_and_drops_the_excluded` 现在把 `send_file`/`query_task`/`generate_image` 塞进父 registry，断言镜像后三者全无、且名字集合精确等于 `["bash","get_quote","read","write"]`——名字表对了不代表 registry 真的没漏。
    - **归纳出一条可复用的判据**（写进 §5.3 末尾）：宿主以后再加工具，问两句——**它能不能把东西直接推到用户眼前**、**它的结果要不要跨回合才拿得到**。任一为是就不给子。这条比"手抄一张名字表"更耐改，但闸门仍然必须是排除表：判据靠人执行，表由测试守。
    - **遗留（记 roadmap，本次未做）**：若将来要让子会用异步工具，前置条件是改终局判定——子有在途任务时 `TurnComplete` 不算终局，等它自己的 done 回灌再跑一轮才冻结报告（与父语义一致）。用户当场否掉了这条更大的改动（选 A 方案），所以现在是"生图不进子"而非"子能等生图"。

24. **两段提示词从 Rust 字面量搬进 `crates/robit-agent/prompts/`（用户要求），并顺带补上搬移带来的三个新失败面**。
    - **落点**：`prompts/subagent.md`（子的 system prompt）与 `prompts/subagent-delegation.md`（父侧纪律段），代码侧只剩 `include_str!`，与 `default.md` / `system.md` / `memory.md` 同目录同惯例（编译期内嵌、随 crate 发布、不读文件系统、用户不可覆盖）。crate 无 `[package] include`，整目录天然发布。
    - **搬移必须行为中性，所以不手抄**：先按 Rust 的字面量规则（`\<LF>` 吃掉换行与其后前导空白、`\"` 还原为 `"`）**程序化求值**出运行时的真实文本，再写文件；手打的那份也与之做了逐字节 `-ceq` 比对（相同）。唯一差异是文件末尾多一个换行——`with_subagent` 在段前加 `"\n\n"`，多出的 `\n` 落在段尾不影响分节。
    - **搬移引入的三个新失败面，各配一条断言**（`both_prompts_state_the_child_capability_boundary` 内）：① 有人把 Rust 字面量**原样**贴进 .md，模型会看见 `\n` 与 `\"` → 断言两段正文里不含反斜杠；② `subagent-delegation.md` 首行被改动 → 去重锚点失配，断言首行仍以 `## ` 开头且含 `Subagents`；③ 文件被清空时 `include_str!` 静默返回 `""`，整段纪律消失而编译照过 → 断言长度下限（子 >200 字节、父 >1000 字节）。
    - **锚点不再另写副本**：`with_subagent` 原先硬编码 `const MARKER: &str = "## Subagents (子智能体)"`，与正文是两份字面量；正文搬去别的文件后，改标题忘改这里会**静默**失效（重复追加或一次都不追加）。现改为从常量首行推导。顺带说明边界：首行若被改成空行，`text.contains("")` 恒真 ⇒ 该段**永远不再追加**——这条由上面第 ② 项挡住。`with_schedule` 那边仍是硬编码锚点，但它的正文还在同文件字面量里，不构成跨文件漂移，本次未动。
    - **补了一条此前就缺的用例**：`with_schedule_appends_prompt_section_idempotently` 早就存在，`with_subagent` 却没有同形测试——也就是说改锚点前，幂等性**没有任何测试覆盖**。补上后做了变异验证：把去重条件短路掉，该用例以 `left: 2 / right: 1` 变红。
    - **顺带纠正两处文档陈旧**（都是"第二份副本过期"的实例，正是本次搬移要根治的毛病）：§5.5 原本把子提示词**又抄了一遍**，且抄的是三条、实际已是四条（D7 的边界全缺）→ 改为指向文件 + 只写摘要；M1 清单里写着 `with_subagent`"在这里烘焙父的 `max_loop_iterations`"，那是 `341975e` 就废掉的说法 → 改为指向 §13-17。
    - **未决，交给用户**：`prompts/` 现有文件一律**英文**（memory 重构方案明文要求"模板与注入系统提示词的运行时文本一律用英文"），而 `subagent.md` 是中文（它此前活在 Rust 字面量里，没撞上这条惯例）。翻译成英文是模型可见文本的实质变更、需要重跑真机，本次搬移刻意保持行为中性，没有顺手做。

25. **提示词与工具说明统一为英文**（2026-12-20 用户拍板）。`prompts/` 目录的既有惯例是英文（`default.md` / `system.md` / `memory.md` 皆然，memory 重构方案里还明文要求"模板与注入系统提示词的运行时文本一律用英文"），而子智能体这两段是中文——因为它们最初活在 Rust 字面量里，没撞上这条惯例。本次拉平：
    - `prompts/subagent.md` 全文重写为英文，**四条纪律的语义逐条对齐**（身份与目标 / 无用户面 / 交付契约 / 能力边界含 D7 三件），没有借翻译顺手增删内容。
    - `prompts/subagent-delegation.md` 首行由 `## Subagents (子智能体)` 改为 `## Subagents`。**这条改动的安全性正是 §13-24 那个推导换来的**：去重锚点从常量首行取，改标题不会让 `with_subagent` 的幂等判定静默失效。
    - 四个工具的 `description()` 与 `parameters_schema()` 全部译成英文（`subagent` / `subagent_status` / `subagent_wait` / `subagent_kill`），`generate_image` 的 `negative_prompt` 示例从 `'低分辨率，肢体畸形'` 换成 `'low resolution, deformed limbs'`（整句说明本就是英文，夹一个中文示例反而不一致；负面提示词中英文都有效）。
    - **核对口径**：扫描脚本要先剔除 `//` 注释再数 CJK，否则会把仓库惯例的中文代码注释算进来（我第一次扫就误报了 90/43，实为注释）。剔注释后**全仓所有 `description()` / `parameters_schema()` 的中文为 0**。
    - **测试同步**：`both_prompts_state_the_child_capability_boundary` 的子侧 5 个 needle 换成英文对应串（其中 `"dispatched by the main agent"` 刻意避开 `**subagent**` 的加粗标记，否则断言会因星号插在中间而假失败）。`wait_wording_states_the_effective_default` 只断言数字，不受影响。
    - **(a) 批已做**（见 §13-26）：运行时喂给模型的中文已统一为英文；(b) 类纯 UI 文本按分类**刻意保持中文**。分类判据始终是同一条——**这串文本会不会进 history/请求体**。

26. **(a) 批翻译：先按"是否进模型"分类，再动手**（2026-12-20，用户拍板）。粗估的"约 48 处"经逐条定性后收敛为 **13 处真该翻 + 一大批不该翻**，这个差值本身就是这条的价值：
    - **定性方法**：不是看字符串长得像不像提示词，而是看它**是否被写进 `session.history` 或请求体**。按这个判据，`agent.rs` 原列的 11 处里只有 3 处进模型（`[Async task completed]`、`[Images returned by tool]`、历史图片降级占位）；其余 8 处是 `TextDelta` / `AgentError` 直达前端，属于 (b)，**保持中文**——包括 `[⏹ 已取消本回合]`、步数上限提示、`/context` 未识别、超时文案。要是按最初那份清单一把梭，中文界面会凭空冒出一堆英文。
    - **子的里程碑文本不翻**（`emit(...)` 的 `已启动：` / `完成` / `失败：` / `技能 {}` / `计划任务 {}` 与 `status_label`）：它们走 `SubagentUpdate` → 前端显示，**不进父的 history**（C1 决定了子事件绝不原样入父流）。所以是 (b)。判定依据是读 `SubAgentFrontend::emit` 的去向，不是猜。
    - **翻了的 13 处**：`subagent.rs` 的报告模板（状态行 / `touched` / 截断标记）、四个工具的全部 `ToolResult` 文本、`async_runner.rs` 的取消与 panic 文案、`generate_image` 的 pending 占位、`agent.rs` 那 3 处注入、`schedule/mod.rs` 的触发前缀。
    - **`schedule` 前缀是唯一的跨 crate 契约**：`wrap_prompt` 生成的 `[Scheduled task "…" (id=…)]` 被 `agent.rs` 的调度纪律段引用、被 `robit-web` 与 `robit-chatbot` 各一处断言匹配、被 `robit-rfc-scheduled-tasks.md` 记为格式示例。四处同一提交改完；四处都已在源码/文档里互相点名，改任一处漏另一处的症状是"模型把计划任务触发当成用户发言"。
    - **顺手修掉一个真 bug**：历史图片降级那句此前在 `agent.rs` 里**重写了一遍字面量**，而 `report.rs` 的计数是按 `DOWNGRADED_IMAGE_MARKER` 常量 `find` 的——改常量忘改句子，统计就静默归零。现统一走新增的 `downgraded_image_note()`，构造与解析同源，测试也改为用该构造器造样本。
    - **测试口径同步**：12 处 needle 由中文改英文（含 `上限（2）`→`limit (2)`、`已由 subagent_wait 交付`→`already delivered by subagent_wait` 等）。另修掉一处我自己引入的错：翻译 `generate_image` 占位时把"完成后**我**会收到通知并告知你"改成第二人称——原文视角是错的（读它的是模型）。
    - **一个刻意保留的英文例外**：`generate_image` 的 `negative_prompt` 示例改成 `'low resolution, deformed limbs'`。负面提示词中英文对服务商都有效，但整段说明本就是英文，夹一个中文短语属于不一致，不是本地化。

27. **M2 落地：GUI 过程可见性 + 转写落盘**。
    - **`dump_transcripts`（本 RFC 的 `[app.subagent]` 第四个键）**：`SubAgentFrontend` 在开启时按事件顺序累积 `TraceBuf`，收口时写 `<working_dir>/.robit/subagents/<yyyymmdd>/<子id>.jsonl`，行序 = 事件真实顺序。缺省 **false**，走仓库常规「不配置行为不变」，**不适用** D4 那次破例——它有写盘副作用。过期日期目录按**目录名**（不是 mtime，跨盘/容器不可靠）清理，保留 14 天。
      两个实现要点：① 收口点放在 `run_child` 末端**一处**，而不是 completed/failed/timeout/cancelled 四条路径各写一次——分散写必漏，而最可能漏的恰是最需要看过程的 timeout；② **正文必须在 `build_report` 之前记**，因为 `build_report` 会 `take_text()` 把缓冲搬空。这一条不是想出来的，是测试先红过一次才发现的（`dump_transcripts_writes_jsonl_in_event_order` 断言"子的正文要落进去"），并做了变异验证：删掉那次记录 → 该断言变红。
      记录点放在 `run_child` 而不是 `SubAgentTool::execute`，同样是被测试逼出来的：`drive_child` 绕过 `execute` 直接进 `run_child`，放上面就漏。
    - **GUI 侧（`robit-gui/ui`）**：`types.ts` 补 `AsyncToolCompleted` 变体、`ToolCallInfo.subagents` 轨迹；`store.ts` 新增 `appendSubagentUpdate`（按 `parent_tool_call_id` 挂卡，**单写 `pendingConfirms` 不双写 `messages`**——实时里程碑每轮都来，双写等于每帧整表 map）；`App.tsx` 补两个 case；新建 `SubagentProcessPanel.tsx` 复用 `ThinkingPanel` 的折叠范式，默认收起。
      **`subagents` 只存在于实时流、不回档**：`state.rs` 落库时 `SubagentUpdate` 与 `AsyncToolCompleted` 都命中末尾的兜底臂（只转发不写库），所以重载后卡片没有子过程。这一点写进了类型注释，没假装能复原。
    - **顺手纠正一处我给出的错误前提**：我说"异步工具的卡片此前一直停在 running"。实读是 `agent.rs` 在工具返回后**无条件**发 `ToolCallResult`（那处没有 `is_pending` 门），卡片在**提交那一刻就被盖成 success**——真正的问题是"已提交显示成已完成"。顺着这条把根因修了：`UiEvent::ToolCallResult` 之前**不带 `is_pending`**，前端无从判断。现在 Rust 侧带上、`state.rs` 落库时对 pending 写 `running`（否则实时是 running、切回来变 success，比不修更糟）、前端由 `resultStatus()` 单点推导状态，两处消费点不再各写三元。
    - **同型缺口未修（记 §14-7）**：`robit-web` 的 `WebEvent::ToolResult` 同样只有 `tool_call_id / is_error / content` 三键，即任何基于它的宿主都有同一个假终态问题。补它要动 `docs/protocol.md` 的帧契约（加可选键）并通知宿主，属独立一批，本次没顺手做。
    - 验证：`npx tsc --noEmit` 退出 0、`npm run build` 成功（2957 modules）、`cargo check -p robit-gui --all-targets` 零告警；新增 2 条 dump 用例 + 4 条配置解析断言；全仓 `cargo test --workspace` 1050 passed / 0 failed / 3 ignored。

## 14. 落地时发现的相邻缺陷（已核实，未在本次修）

1. **`update_tool_message` 的 WHERE 少 `role` 条件，GUI 回档历史被交叉污染**。`storage.rs`:791 按 `(session_id, tool_call_id)` UPDATE，而 `gui/state.rs`:514-533 给同一个 `tool_call_id` 写了 `assistant` 行与 `tool` 行两行 → ToolCallResult 时两行一起被覆盖：assistant 行 content 从空变成工具输出，tool 行丢掉 `name`/`arguments`/`requires_confirm`。修它要动 agent 侧函数签名或 GUI 的落库键，与子智能体无关，已单独记进 [`docs/roadmap.md`](roadmap.md)。
2. **`docs/protocol.md` 的 `FrontendMessage` 表**把 `UserInput` 写成 `UserInput(String)`，实际定义是 `{ text, attachments }`（`event.rs`:161-164）。文档陈旧，本次只加了 `SubagentUpdate` 行，没顺手重写那一节。
3. **GUI 的 `delete_session` 不清 `confirmations` 里属于该会话的 key**（`commands.rs`:200-238）。有了 60s 超时后最多挂 60 秒自愈（此前是永久泄漏），但显式清理仍缺。
4. **`store.ts` 的 `pendingConfirms` 只按 `tool_call_id` 键、不分会话**，且 `removeToolCard` 全仓无调用点 ⇒ 长会话里只增不减。Rust 侧键是 `session_id:tool_call_id`，两边口径不一致。
5. **`run_skill_turn` 仍无取消检查点**（§9 M0 未含，`docs/roadmap.md`:95-99 已记）。子智能体这次**没有**踩这个坑（子走 `run_turn` ⇒ 完整 `begin/end`），但那份漂移还在那儿，且 §4.6 新加的 `turn_token` 让它更容易被顺手修掉——技能循环只需在迭代头读一次令牌。
6. **运行时中文字面量的 (a)/(b) 分类——已按此完成 (a) 批**（原记于 §13-25，实施见 §13-26）。这条分类本身仍是后续改动的判据，保留：
   - 判据只有一个：**这串文本会不会进 `session.history` / 请求体**。会 = (a) 属模型面；只是 `on_event(TextDelta/Error)` 到前端 = (b) 属界面面。
   - 粗估曾把 (a) 说成"约 48 处"，逐条定性后**真该翻的只有 13 处**。差值主要来自两处误判：① `agent.rs` 那 11 处里其实只有 3 处进模型，`[⏹ 已取消本回合]`、步数上限提示、`/context` 未识别、超时文案都只是 `TextDelta`/`AgentError` 直达前端，属 (b)；② 子的**里程碑文本**（`emit(...)`、`status_label`）走 `SubagentUpdate` 给 UI 显示、**不进父的 history**（正是 C1 的要求），所以也是 (b)。若按最初那份粗估一把梭，中文界面会凭空冒出一堆英文。
   - (b) 类保持中文是有意的：`/context` 报告 50 处、`/schedule` 帮助、GUI 面板标题等是产品界面语言，不是提示词。

7. **`robit-web` 的 `tool_result` 帧不带 `is_pending`，所以任何基于它的宿主都会把"已提交"显示成"已完成"**（`docs/protocol.md`:69 的 `tool_result` 三键 = `tool_call_id / is_error / content`，`bridge.rs` 的构造同样丢弃该字段）。GUI 侧本批已修（`UiEvent::ToolCallResult` 带上 `is_pending`、落库对 pending 写 `running`、前端单点推导状态），Web 侧没动，因为补它是**帧契约变更**：要同步 `docs/protocol.md` 并通知所有下游宿主，属独立一批。修法与 GUI 完全同构，判据也相同——凡是"异步工具 + 卡片终态"的前端都必须能区分 submitted 与 done。

## 15. 参考

- 异步执行机制（本设计的地基）：[`docs/roadmap.md`:58-64](roadmap.md#L58-L64)、`crates/robit-agent/src/tool/async_runner.rs`、`task_registry.rs`、`query_task.rs`
- 共享句柄注入 `ToolContext` 的先例：[`docs/robit-rfc-scheduled-tasks.md` §7](robit-rfc-scheduled-tasks.md)、`crates/robit-agent/src/tool/schedule.rs`
- 取消链路与已知边界：`crates/robit-agent/src/cancel.rs`、[`docs/roadmap.md`:84-99](roadmap.md#L84-L99)
- 确认流程三处现状：`crates/robit-chatbot/src/confirmer.rs`、`crates/robit-web/src/bridge.rs`、`crates/robit-gui/src/frontend.rs`、`crates/robit-tui/src/tui_frontend.rs`
- 第二份回合循环的反面教材：`agent.rs`:1716 `run_skill_turn` 与 [`docs/roadmap.md`:95-99](roadmap.md#L95-L99)
