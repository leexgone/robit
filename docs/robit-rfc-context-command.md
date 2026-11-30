# robit RFC · `/context` 上下文自省指令

- **日期**：2026-11-30
- **影响面**：`robit-agent`（新增 report 数据模型 + 命令拦截 + 快照通道）→ `robit-tui` / `robit-gui` / `robit-chatbot`（QQ、微信）/ `robit-web`（wire schema）
- **性质**：框架侧能力补齐，纯只读自省，不改变上下文管理行为
- **状态**：**已定稿，进入实施**——Q1 目录化 / Q2→Q2′=C（宿主本地读快照 + agent 唯一产出 + agent 兜底拦截）/ Q3=a / Q4=a / Q5=a / Q6=a 全部拍板（2026-11-30）。Ctrl+D 回合取消缺陷独立记入 roadmap backlog，本 RFC 不修

---

## 0. 决策摘要

| # | 决策 | 结论 | 理由 |
|---|---|---|---|
| D1 | 在哪算 | **`robit-agent` 侧**，新增 `ContextReport` | 只有 Agent 同时握有 `session.history` + 校准锚 + `ContextManager` + 模型窗口；前端各自估算必然与截断逻辑口径不一致 |
| D2 | 怎么送到前端 | **已拍板 (C)**：沿用既有范式 P1——命令在**宿主层本地处理**，`ContextReport` 由 `robit-agent` 的 `build_report()` **唯一产出**、`render_text()` **唯一渲染实现**，前端只是"拿句柄、读快照、打印"。Agent 循环保留 `/context` 兜底拦截（范式 P3，与 `/clear` 同处同性质） | §5.4 盘查 14 条既有命令：10 条走 P1，`/skills` 与本场景逐字同构；**全仓库无一条命令是"发给 Agent 等回执"**（`message_rx` 回合内不读，等待即无期限挂起，见 §5.5）。C = 0ms、零新机制、零宿主 API 破坏 |
| D3 | 数字口径 | 报告主数**必须复用** `estimate_context_tokens()`，不引入第二套估算 | 用户看到 64%、截断逻辑以为 92% 是最坏的结果——报告失去意义 |
| D4 | 分母 | **三个都给**：`window` / `available(1-reserve)` / `threshold(truncation_ratio)` | 进度条按 `window`（用户直觉），告警按 `threshold`（工程真相）；只给一个必然被误读 |
| D5 | 轮次口径 | `rounds` = 非摘要段、非丢弃提示的 user 消息数（对齐 `try_new_segment`） | 与压缩逻辑眼里的"轮"是同一个东西；顺带暴露 `legacy_truncate` 的口径不一致（§9-T3） |
| D6 | 内建命令优先级 | 内建命令 > 技能 `triggers` | 沿用现状（`agent.rs:463` 的 `/clear` 检查在 `match_trigger` 之前），零行为变更 |
| D7 | `/context` 是否进历史 | **绝不进** `session.history`，也不触发 LLM 调用 | 与 `/clear` 同级处理；自省指令不该消耗上下文，也不该花一次往返 |
| D8 | 分阶段 | **P0** = agent 内核 + TUI；**P1** = GUI / Bot / web wire；**P2** = 累计用量、成本、手动压缩 | P0 单独可用且可验证，不阻塞在多前端渲染上 |
| D9 | 进度条主口径（Q3） | **`usage.prompt_tokens`**（= `estimate_context_tokens()` 返回值，与截断逻辑同源）；与分桶之和的差值显式渲染为"快照后新增 ≈N"，不静默调和 | 报告第一职责是复刻截断视角，不是会计平衡 |
| D10 | `legacy_truncate` 轮次口径 bug（Q4） | **随本 RFC 一起修**：`round_starts` 加 `is_summary_segment` / `is_discard_notice` 排除 + 回归测试 | 一行 filter；不修则 `/context` 报告的轮次数与实际砍历史行为对不上 |
| D11 | 渲染语言（Q6） | `render_text()` / `render_compact()` **中文为主**（对齐 Bot/IM 现状）；`/context json` 字段名全英文 snake_case | TUI 既有英文 notice 属仓库双语现状，不因此改动 |
| D12 | Ctrl+D / `/stop` 回合取消失效 | ~~本 RFC 不修，记 backlog~~ → **已提升实现**（2026-11-30 同日第二批，见 §10.6）：根因与本文 §5.1 同源，修法是同一套共享句柄范式 | 三个前端全中，GUI 那条更是「token 只能用一次 + React 零调用点」的死代码 |

---

## 1. 目标与非目标

### 1.1 目标

1. 任意前端里输入 `/context`，**即时**（<5ms，不等 LLM 往返、不等当前回合结束）看到当前上下文全貌：用量、占比、剩余空间、结构分解、轮次统计、压缩状态。
2. 回答"谁把上下文吃了"：给出 **Top-N 最大消息归因**（含工具名、内容预览、token 数）——这是运维场景里 80% 的真实诉求。
3. 回答"还能撑多久"：给出距截断触发阈值的余量，以及按平均轮次体积折算的预计剩余轮数。
4. 数字**自洽可解释**：分解桶相加等于估算总量；校准态（API 精确锚 vs 启发式 + 安全系数）显式标注，不把估算值伪装成账单值。
5. 结构化数据可被宿主直接消费（`Serialize` + `json` 子命令），为后续"上下文仪表盘 / 成本统计 / 自动压缩策略"铺路。

### 1.2 非目标

- **不做手动压缩**（`/context compact`）：会改写历史、需 LLM 调用、需确认流，是独立能力，另提 RFC。本文只预留扩展点（§6.3）。
- **不做模型切换、不改配置**：`/context` 只读。
- **不在本轮做精确 tokenizer**：仍用现有字符类型启发式 + API `usage.prompt_tokens` 校准锚。`tiktoken-rs` 属 CLAUDE.md 里已登记的后续项，接入后 `ContextReport` 字段语义不变（只是 `calibration` 多一种 source）。
- **不做 TUI/GUI 的历史恢复视图**：报告只描述"下一次 LLM 调用将发送的内容"，不描述 DB 里的全量档案。

---

## 2. 现状盘点：数据在哪，命令怎么走

### 2.1 唯一的真相来源已经齐备

| 需要的信息 | 现在在哪 | 锚点 |
|---|---|---|
| 消息历史 | `AgentSession::history` | [agent.rs:47](crates/robit-agent/src/agent.rs#L47) |
| API 精确锚 | `last_known_prompt_tokens` + `snapshot_message_count` | [agent.rs:54-58](crates/robit-agent/src/agent.rs#L54-L58) |
| 窗口 / 各阈值 / 系数 | `ContextManager` 16 个 pub 字段 | [context.rs:232-270](crates/robit-agent/src/context.rs#L232-L270) |
| 混合估算（精确锚 + 增量） | `estimate_context_tokens()` | [context.rs:370-399](crates/robit-agent/src/context.rs#L370-L399) |
| 窗口生效值 | `llm_client.resolved().context_window`（缺省 65536） | [client.rs:493](crates/robit-ai/src/client.rs#L493)、[context.rs:277](crates/robit-agent/src/context.rs#L277) |
| 摘要段 / 丢弃提示识别 | `is_summary_segment` / `get_merge_level` | [context.rs:842-872](crates/robit-agent/src/context.rs#L842-L872) |
| 单条消息估算 | `estimate_message_content_tokens`（私有） | [context.rs:189-225](crates/robit-agent/src/context.rs#L189-L225) |

结论：**内核数据一个不缺，缺的只是一个聚合出口和一条送达链路**。这决定了本 RFC 的改动量主要在"渲染与接线"，不在"测量"。

### 2.2 四条命令链路各不相同（这是最大的实现风险）

| 前端 | 斜杠命令处理位置 | 现状 | `/context` 需要做什么 |
|---|---|---|---|
| TUI | 前端本地 `handle_slash_command`（`/exit` `/clear` `/model` `/tools` `/scroll` `/skills`），未识别则试技能 trigger，否则报 `Unknown command` | [app.rs:260-361](crates/robit-tui/src/app.rs#L260-L361) | 加 `/context` 分支，**本地读 watcher 直接渲染**（同 `/model` `/tools` 的纯本地语义，零往返） |
| Agent 循环 | `run()` 的 `select!` 里字符串等值拦截 `/exit` `/clear` | [agent.rs:460-473](crates/robit-agent/src/agent.rs#L460-L473) | 加 `/context` 拦截（**正确性兜底**：GUI/Bot 未拦截时绝不落到模型） |
| GUI | **无斜杠命令层**：`send_message` 无条件落库 + 转发给 Agent | [commands.rs:124-173](crates/robit-gui/src/commands.rs#L124-L173) | 新增 `get_context` Tauri command 读 watcher；`AgentHandle` 加字段 |
| Chatbot | Manager 层拦截链（`/clear` `/stop` `/cancel` `/new` `/list` `/switch` `/schedule` `/help`） | [manager.rs:417-458](crates/robit-chatbot/src/manager.rs#L417-L458) | 链上插 `/context`，渲染纯文本；帮助文本补一行（[manager.rs:830-847](crates/robit-chatbot/src/manager.rs#L830-L847)） |
| Web 宿主 | `WebBridge` 注入 + `WebEvent::from_agent` 投影 | [web/event.rs:73-113](crates/robit-web/src/event.rs#L73-L113) | 加 `WebEvent::ContextInfo` 投影臂 + golden 测试 |

### 2.3 已有先例：共享快照模式

`TaskRegistry` 用 `Arc<Mutex<..>>` 被 Agent 与 `query_task` 工具共享，锁内不 `.await`（[task_registry.rs:1-14](crates/robit-agent/src/tool/task_registry.rs#L1-L14)）。`ContextWatcher` 直接复用同一模式，不引入新并发原语。

---

## 3. 指标口径（本文档的核心，实现前必读）

> 口径不一致会让报告从"有用"变成"有害"。所有定义以"下一次 LLM 调用将要发送的字节"为唯一基准。

### 3.1 「上下文大小」= `prompt_tokens`

**定义**：本轮之后，下一次 `chat_stream` 请求体里 `messages` 数组的 token 总量——含 system prompt、含全部保留的历史、含摘要段占位、**不含**尚未生成的回复。

数值来源分两种，必须显式区分：

| 态 | 来源 | 精度 | 展示 |
|---|---|---|---|
| **calibrated** | `usage.prompt_tokens`（模型自己的 tokenizer）作为 `snapshot_message_count` 条消息的精确值 + 其后新增消息启发式增量 | 接近精确 | 直接显示数字 |
| **heuristic** | 全量 `estimate_messages_tokens × token_safety_margin`（默认 1.3） | **偏保守**（故意放大 30%，为截断安全性服务） | 前缀 `≈` + 标注 `含 1.3× 安全系数` |

⚠️ 关键提醒写进渲染层：heuristic 态下的数字是**安全上界**，不是账单。首次调用前、以及每次压缩/截断使校准失效后（[agent.rs:660-671](crates/robit-agent/src/agent.rs#L660-L671)），都会退回这个态。

### 3.2 三个分母（`D4`）

```
context_window        = 模型配置值（缺省 65536，来源标注 Configured/Defaulted）
available_tokens      = context_window × (1 - reserve_ratio)      // 现有 available_tokens()
truncation_threshold  = context_window × truncation_ratio         // 现有 truncation_threshold()
```

- **主进度条**用 `context_window`：与用户心智模型（"64K 窗口"）一致。
- **告警色与"还能撑多久"** 用 `truncation_threshold`：超过它，`maybe_truncate` 下一步就真的会砍历史了（[context.rs:412-474](crates/robit-agent/src/context.rs#L412-L474)）。
- `available_tokens` 作为辅助说明行（"输入硬上限"）。

三者同时出现在 `ContextUsage`，避免任何单一数字被误读。

### 3.3 「对话轮次」= `rounds`

**采用 `try_new_segment` 的口径**：一次 "轮" = 一条**既不是摘要段、也不是丢弃提示**的 user 消息及其后续 assistant/tool 消息（[context.rs:490-495](crates/robit-agent/src/context.rs#L490-L495)）。

同时报告 `messages` 总数与按 role 的计数，因为"轮"和"条"混用是日常沟通歧义之源。

### 3.4 分解必须互斥且可加

现有 `estimate_message_content_tokens` 对非多模态消息走**整条 JSON 序列化**估算（[context.rs:221](crates/robit-agent/src/context.rs#L221)），意味着 assistant 消息的 `tool_calls` 参数、role 字段、JSON 骨架全被算进"这条消息"。若报告简单按 role 分桶，会与"工具"桶重复计数。

**规定**：分桶时把每条消息拆成若干**分量**分别估算，并追加一个吸收残差的 `structure_overhead` 桶：

```
system_prompt + user_text + assistant_text + tool_arguments + tool_results
  + summary_segments + discard_notice + images + structure_overhead
  == estimated_tokens        （恒等，单测强制断言）
```

其中 `images` 按现有 flat 2000/张口径（[context.rs:205-209](crates/robit-agent/src/context.rs#L205-L209)），`structure_overhead` = `estimated_tokens - 其余桶之和`（吸收 4 tokens/条 + JSON 骨架）。这条恒等式是"报告可信"的唯一硬证明，必须进测试。

### 3.5 `estimated_tokens` 与 `prompt_tokens` 允许不相等

- `estimated_tokens`：分桶求和，永远可得，自洽，可归因。
- `prompt_tokens`（主口径）：`estimate_context_tokens()` 的返回值，校准态下 = API 精确值 + 快照后增量。
- 二者差值在报告里显式给出（`snapshot_delta`），**不做静默调和**。

---

## 4. 数据模型

放在新模块 `crates/robit-agent/src/context/report.rs`（`context.rs` 已 1583 行，建议顺手转目录模块，见 §10.2）。

```rust
/// `/context` 的机器可读快照。只读、可序列化、可跨 wire 演进。
#[derive(Debug, Clone, Serialize)]
#[non_exhaustive]
pub struct ContextReport {
    // ── 元信息 ────────────────────────────────────────────────
    pub session_id: SessionId,
    /// Unix 毫秒（UTC）。宿主据此判断快照新鲜度。
    pub generated_at: i64,
    pub model: String,
    pub context_window: usize,
    pub window_source: WindowSource,

    // ── 用量（headline）──────────────────────────────────────
    pub usage: ContextUsage,
    // ── 对话统计 ─────────────────────────────────────────────
    pub conversation: ConversationStats,
    // ── 结构分解（§3.4 恒等式）───────────────────────────────
    pub breakdown: ContextBreakdown,
    // ── 归因：最大的 N 条消息（默认 8）───────────────────────
    pub top_messages: Vec<MessageStat>,
    // ── 压缩/截断状态 ───────────────────────────────────────
    pub compression: CompressionState,
    // ── 生效配置（只列影响上下文体积的项）────────────────────
    pub limits: ContextLimits,
    // ── 估算可信度 ───────────────────────────────────────────
    pub calibration: Calibration,
    // ── 计算好的告警（渲染层不再自己判阈值）──────────────────
    pub warnings: Vec<ContextWarning>,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowSource { Configured, Defaulted }

#[derive(Debug, Clone, Serialize)]
#[non_exhaustive]
pub struct ContextUsage {
    /// 主口径：下一次调用的 prompt tokens（见 §3.1）
    pub prompt_tokens: usize,
    /// 分桶求和（自洽口径，见 §3.4）
    pub estimated_tokens: usize,
    pub context_window: usize,
    /// 三个分母 + 三个百分比
    pub window_pct: f32,
    pub available_tokens: usize,
    pub available_pct: f32,
    pub truncation_threshold: usize,
    pub threshold_pct: f32,
    /// 距截断触发还剩多少 tokens（已触发则为 0）
    pub headroom_to_threshold: usize,
    /// 为响应预留：window × reserve_ratio
    pub output_reserve_tokens: usize,
    pub model_max_output_tokens: Option<usize>,
    /// 按平均轮次体积折算的预计剩余轮数；**保守下取整**（余量不足一轮则为 0/1，
    /// 渲染层配 "≈1 轮" 而非 "≈2 轮"）；rounds == 0 等数据不足时为 None
    pub est_rounds_remaining: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
#[non_exhaustive]
pub struct ConversationStats {
    /// §3.3 口径
    pub rounds: usize,
    pub messages: usize,
    pub system_messages: usize,
    /// 注意：摘要段与丢弃提示也是 `ChatCompletionRequestMessage::User` 变体
    /// （见 context.rs:889-925 的占位构造），故 `user_messages ≥ rounds + summary_segments
    /// + has_discard_notice`；`rounds` 才是"真实对话轮数"。
    pub user_messages: usize,
    pub assistant_messages: usize,
    pub tool_messages: usize,
    pub tool_calls: usize,
    /// 当前仍以 image_url 形态存在的图片（会被真正发送）
    pub live_images: usize,
    /// 已被 downgrade_history_images 降级为文本占位的历史图片
    pub downgraded_images: usize,
    pub summary_segments: usize,
    pub has_discard_notice: bool,
    /// 本回合已消耗的 agent step（max_iterations 硬编码 20，agent.rs:584）
    pub steps_this_turn: usize,
    pub tool_calls_this_turn: usize,
}

#[derive(Debug, Clone, Serialize)]
#[non_exhaustive]
pub struct ContextBreakdown {
    pub system_prompt: usize,
    pub user_text: usize,
    pub assistant_text: usize,
    pub tool_arguments: usize,
    pub tool_results: usize,
    pub summary_segments: usize,
    pub discard_notice: usize,
    pub images: usize,
    /// 吸收 4 tokens/条 + JSON 骨架残差，保证 §3.4 恒等式成立
    pub structure_overhead: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct MessageStat {
    pub index: usize,
    pub role: MessageRoleKind,
    pub tokens: usize,
    /// 占 `usage.prompt_tokens` 的比例（0..1）
    pub share: f32,
    /// 首行内容，字符边界安全截断至 80 chars
    pub preview: String,
    pub tool_name: Option<String>,
    pub has_image: bool,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRoleKind { System, User, Assistant, Tool, SummarySegment, DiscardNotice }

#[derive(Debug, Clone, Serialize)]
#[non_exhaustive]
pub struct CompressionState {
    pub enabled: bool,
    pub progressive: bool,
    pub compression_token_threshold: usize,
    pub rounds_per_summary: usize,
    pub max_summary_segments: usize,
    pub merge_count: usize,
    pub max_merges_per_segment: usize,
    pub min_keep_rounds: usize,
    pub segments: Vec<SegmentStat>,
    /// P1 新增计数（见 §10.3）；P0 阶段恒为 None
    pub compressions_this_session: Option<usize>,
    pub truncations_this_session: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SegmentStat {
    pub index: usize,
    pub merge_level: usize,
    pub tokens: usize,
    pub preview: String,
}

#[derive(Debug, Clone, Serialize)]
#[non_exhaustive]
pub struct ContextLimits {
    pub reserve_ratio: f32,
    pub truncation_ratio: f32,
    pub token_safety_margin: f32,
    pub max_output_lines: usize,
    pub max_output_bytes: usize,
    pub max_tool_calls_per_turn: usize,
    pub max_image_dimension: u32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Calibration {
    /// API 精确锚有效
    ApiAnchor {
        prompt_tokens: u32,
        snapshot_messages: usize,
        /// 快照之后新增消息的估算增量
        delta_tokens: usize,
    },
    /// 全量启发式（首帧前 / 校准已失效）
    Heuristic { margin: f32 },
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextWarning {
    /// 已超过 truncation_threshold：下一步就会砍历史
    TruncationArmed,
    /// 达 threshold 的 85%–100%
    ApproachingTruncation,
    /// 校准失效，数字为启发式上界
    CalibrationStale,
    /// 摘要段数已达 max_summary_segments
    SummarySegmentsFull,
    /// 存在被丢弃的更早历史（discard notice 在场）
    HistoryDiscarded,
    /// system prompt 占比异常（> 15% of window），提示配置过重
    SystemPromptHeavy,
    /// live 图片较多
    ManyLiveImages,
}
```

`Display` / 文本渲染**也在 agent 侧**（Bot 与 web 宿主复用，避免每个前端各写一套格式化）：

```rust
impl ContextReport {
    /// IM 安全纯文本：无表格、无 ANSI、`- key: value` 列表
    pub fn render_text(&self) -> String;
    /// 单行紧凑摘要（状态栏 / 迷你指示器用）："ctx 64% 42.3k/65.5k ⚠"
    pub fn render_compact(&self) -> String;
    /// 20 格 Unicode 进度条（TUI 用；GUI 自绘则忽略）
    pub fn render_bar(&self, width: usize) -> String;
}
```

---

## 5. 送达链路：为什么必须双通道

### 5.1 单靠事件通道的致命体验问题

Agent 的 `select!` 在 `run_turn().await` 期间**不读 `message_rx`**（[agent.rs:454-512](crates/robit-agent/src/agent.rs#L454-L512)）。而用户最想知道"上下文还剩多少"的时刻，恰恰是 Agent 正在跑长链工具、不断往历史里灌工具结果的时刻。纯 push 设计下，`/context` 会排队到整个回合结束（可能几分钟）才回显——功能直接失效。

### 5.2 解法：pull 快照

```rust
/// Agent 每步刷新的上下文快照，宿主随时可读（不排队、不往返）。
/// 复用 TaskRegistry 的 Arc<Mutex> + 锁内不 .await 纪律。
#[derive(Clone, Default)]
pub struct ContextWatcher(Arc<Mutex<Option<Arc<ContextReport>>>>);

impl ContextWatcher {
    /// 宿主侧读取；None = 该会话尚未发生任何 LLM 调用
    pub fn snapshot(&self) -> Option<Arc<ContextReport>>;
    /// 仅 Agent 调用
    pub(crate) fn update(&self, report: ContextReport);
    pub(crate) fn clear(&self);          // /clear 之后作废
}
```

接线：`Agent::new(...)` / `Agent::with_history(...)` 内部创建；宿主经 **`Agent::context_watcher(&self) -> ContextWatcher`** 取句柄（与 `with_retry_settings` / `with_schedule` 同族的 builder 面）。GUI 存进 `AgentHandle`，chatbot 存进 per-chat 的 agent 记录，TUI 直接持有。

刷新点（三处，都是 history 形态刚变完的时刻）：

1. `run_one_step()` 里**校准更新之后**、`downgrade_history_images()` **之后**（[agent.rs:934-953](crates/robit-agent/src/agent.rs#L934-L953)）——主刷新点，每步一次，成本 O(消息数)。
2. 压缩/截断落定后（`maybe_truncate` + `apply_compression_result` 分支，[agent.rs:650-676](crates/robit-agent/src/agent.rs#L650-L676)）。
3. `run()` 启动时的 pending compression 循环结束处（[agent.rs:373-444](crates/robit-agent/src/agent.rs#L373-L444)），以及 `with_history` 初始化截断后。

### 5.3 push 事件通道保留的理由

- 会话**从未调用过 LLM** 时 watcher 是 `None`，此时 TUI 本地读不到东西——但报告其实**可以**算（system prompt + 空历史的估算）。故 `/context` 在无快照时须现算一次；最省事的做法是让 Agent 在 `run()` 启动时就推一份初始快照到 watcher（含 system prompt 体积），`/context` 永不为空。
- 部分宿主（web SSE、GUI 消息流内联卡片）希望报告作为回合的一部分出现在对话流里，而不是外挂面板。
- 因此仍加事件变体：

```rust
pub enum AgentEvent {
    // ... 现有 9 个变体
    /// `/context` 的回执：只读自省报告，不是模型输出，不写回 history。
    /// Box 包裹避免枚举膨胀（report 含多个 Vec）。
    ContextInfo(Box<ContextReport>),
}
```

`AgentEvent` 无 `Serialize`（GUI 有自己的 `UiEvent`、web 有 `WebEvent`），所以新增变体对下游是**编译期可见的 additive 变更**——与 thinking RFC 同样的兼容论证。

### 5.4 既有指令范式调研（2026-11-30，应「沿用既有模式」要求）

逐条盘查仓库现有 14 条斜杠命令的实际链路。表内"忙时表现"指 Agent 正在跑一个多步回合时用户输入该命令的结果。

| 命令 | 处理位置 | 数据来源 | 是否发给 Agent | 是否等 Agent 回执 | 忙时表现 |
|---|---|---|---|---|---|
| `/exit` `/quit` | TUI 本地 `should_quit`（[app.rs:267-269](crates/robit-tui/src/app.rs#L267-L269)） | UI 状态 | 否（agent 侧 [:460](crates/robit-agent/src/agent.rs#L460) 另有兜底） | 否 | 即时 |
| `/model` | TUI 本地（[:285-295](crates/robit-tui/src/app.rs#L285-L295)） | `self.status.model`——**启动时由 main 注入的宿主自持状态** | 否 | 否 | 即时 |
| `/tools` | TUI 本地（[:296-303](crates/robit-tui/src/app.rs#L296-L303)） | `self.status.tools_*`（启动时读 `&ToolRegistry`，[main.rs:196-198](crates/robit-tui/src/main.rs#L196-L198)） | 否 | 否 | 即时 |
| `/skills` | TUI 本地（[:314-340](crates/robit-tui/src/app.rs#L314-L340)） | **`Arc<SkillRegistry>` 共享句柄直接交给前端**（[main.rs:196](crates/robit-tui/src/main.rs#L196) `Arc::clone(&skill_registry)`） | 否 | 否 | 即时 |
| `/scroll` | TUI 本地（[:304-313](crates/robit-tui/src/app.rs#L304-L313)） | UI 状态 | 否 | 否 | 即时 |
| `/clear` | TUI 本地清对话区 **+ 转发文本**（[:270-284](crates/robit-tui/src/app.rs#L270-L284)）→ agent 兜底 `clear_session()` | 双侧 | **是** | 否（本地先回显） | 本地即时清空；agent 侧回执排队到回合结束 |
| `/help` `/list` `/switch` `/new` `/schedule` | Manager 层本地拦截（[manager.rs:437-458](crates/robit-chatbot/src/manager.rs#L437-L458)） | DB / `ScheduleStore` 共享句柄 | 否 | 否 | 即时 |
| `/stop` `/cancel` | Manager 层 → 发 `Cancel` / `CancelTask` → **本地立刻回"已发送停止信号"**（[:638-681](crates/robit-chatbot/src/manager.rs#L638-L681)） | 无 | 是（发信号） | **明确不等** | 即时回"已发送"，但信号本身排队（即 §5.5 的现网缺陷） |
| GUI 全部 | 无命令层，文本直发 `send_message` + 落库 | — | 是 | 否 | 依赖 agent 兜底拦截 |

#### 归纳：仓库只有三条既有范式

1. **范式 P1 — 宿主本地处理，数据来自 agent crate 交给前端的共享句柄**。`/model` `/tools` `/skills` `/scroll` `/exit` + Bot 的 5 条命令，共 **10/14**。关键先例是 `/skills`：TUI 直接 `Arc::clone(&skill_registry)` 持句柄、本地查询、本地渲染，全程不经 Agent 循环。
2. **范式 P2 — 发信号即回，绝不阻塞等 Agent 回执**。`/stop` `/cancel`（[manager.rs:647](crates/robit-chatbot/src/manager.rs#L647) "已发送停止信号"）。设计上刻意不等回执——正因为 `message_rx` 在回合中不读，等待就等于无期限挂起。
3. **范式 P3 — Agent 循环内兜底拦截，仅限"必须改会话状态"的命令**：只有 `/exit` `/clear` 两条（[agent.rs:460-473](crates/robit-agent/src/agent.rs#L460-L473)），且 TUI 转发 `/clear` 时**仍先本地回显**，不等 agent。

> **不存在第四种范式**：全仓库**没有任何一条命令是"发给 Agent、等 Agent 回执再渲染"的**。P2 与 P3 都刻意回避了这条路径，原因正是 §5.1/§5.5 查实的排队阻塞。

#### `/context` 落在哪一类

`/context` 的语义是**"读一份状态并渲染"**，与 `/skills`（读 `Arc<SkillRegistry>`）同类；它**不是** `/clear` 那种"改写会话状态"的命令。按既有范式归类，它应当走 **P1**。

与 `/skills` 的唯一差别：`SkillRegistry` 在 bootstrap 阶段就建好、运行期静态，而 `ContextReport` 是运行期动态值（history 每步在变）。所以需要一个"Agent 写、前端读"的运行期快照句柄——**这个先例仓库同样已有：`TaskRegistry`**（`Arc<Mutex<HashMap>>`，Agent 写入、`query_task` 工具读取，锁内不 `.await`，[task_registry.rs:1-14](crates/robit-agent/src/tool/task_registry.rs#L1-L14)）。`ContextWatcher` = P1 的句柄模式 + TaskRegistry 的快照模式，**没有任何新发明**。

#### 三种方案的延迟量化（决定性对比）

| 方案 | `/context` 回显延迟 | 与既有范式的关系 | 新增机制 |
|---|---|---|---|
| **C（前端读 watcher）** | **0ms** | 完全沿用 P1（`/skills` 同构）+ TaskRegistry 快照 | 无（`ContextWatcher` 是既有模式的直接套用） |
| **A1（新控制通道）** | ≤ 1 个 step（一次 LLM 调用 + 一个工具批次，实测常见数秒~数十秒） | 新范式：**回合内插队**，仓库无先例 | 第二条 channel + `create_channels` 扩展 + builder 接线，4 个前端都要改 |
| **A2（复用 message_rx + shelving）** | ≤ 1 个 step | 新范式 + 破坏"UserInput 永不插队"的现有隐含约定 | shelving 队列 + 保序不变量测试 |
| **B（只在顶层 `select!`）** | **最坏 = 整个回合**（`max_iterations = 20` 步，长链任务可达分钟级） | 与 `/stop` 同款缺陷（§5.5），且是用户可见的"命令没反应" | 无 |

**B 的实测含义要特别强调**：它不是"稍慢一点"，而是**复刻 `/stop` 现在正在失效的那条路径**——把一个只读自省命令做成"长回合里按下去毫无反应"。roadmap 已把该缺陷独立记账（[roadmap.md 体验优化节](roadmap.md)），不宜在新功能里再种一个。

#### 建议（对 Q2 拍板的重述）——**已采纳，定为 C**

Q2 拍板的"统一发给 Agent"有两种读法，已确认按第二种执行：

- 读法 ①「消息必须经 Agent 事件循环处理」→ 只能选 A1/A2/B，且要么新增无先例的插队通道，要么接受 B 的分钟级无响应。
- **读法 ②「报告的产出与渲染语义全仓库只有一个实现」**→ 选 **C**：`build_report()` 与 `render_text()` 唯一实现放在 `robit-agent`，前端只是"拿句柄、读快照、打印"，与 `/skills` 逐字同构。既消除了"三前端各写一套渲染"的分叉风险（这才是当初选"统一"的动机），又保持 0ms 响应、零新机制、零宿主 API 破坏。

保留 Agent 侧 `/context` 兜底拦截（与 `/clear` 同处、同性质）：任何宿主把 `/context` 原样转发时，它不入 history、不进模型，并回一份 `AgentEvent::ContextInfo`——这条链路服务的是"兜底"而非"主路径"，与 P3 的既有定位完全一致。



### 5.5 Q2 拍板后的必解问题：回合内无插队通道（证据与选项）

拍板"命令统一发给 Agent"= 全仓库只有**一条** `/context` 处理链路、只有**一处**产出报告，这是正确的收敛（避免 TUI/GUI/Bot 各写一套渲染分叉）。但它必然撞上 §5.1 的排队问题，复核代码后确认该问题比原先判断的更严重：

| 证据 | 事实 |
|---|---|
| [agent.rs:456](crates/robit-agent/src/agent.rs#L456) | `message_rx` 只在顶层 `select!` 读；`run_turn().await`（[:576](crates/robit-agent/src/agent.rs#L576)）期间**完全不读**。全文件 `grep try_recv` = 0 命中 |
| [agent.rs:150](crates/robit-agent/src/agent.rs#L150)、[:1103-1144](crates/robit-agent/src/agent.rs#L1103-L1144) | Agent 内唯一的 `CancellationToken` 属于 per-async-task（生图类），**没有回合级取消 token** |
| [agent.rs:743-900](crates/robit-agent/src/agent.rs#L743-L900) | 流式收集循环 `while let Some(chunk) = stream.next()` 无任何取消/中断检查点 |
| [main.rs:403-408](crates/robit-tui/src/main.rs#L403-L408) | TUI `Ctrl+D` 注释写 "cancel the in-flight operation"，实际发 `FrontendMessage::Cancel` → `handle_cancel_all()` → 只取消 async 后台任务，且自身同样排队到回合结束 |

**顺带结论（独立于本 RFC 的现网缺陷，已拍板 2026-11-30）**：TUI 的 `Ctrl+D` 与 Bot 的 `/stop` 在普通流式回合中双重失效——既无回合级取消对象，又排在队尾。**已记入 [`docs/roadmap.md`](roadmap.md) 体验优化节 backlog，本 RFC 不修**；若最终选 A1，`ControlMessage::Interrupt` 仅留骨架与文档注释，不与 `/context` 同 PR 实现（避免把只读功能 PR 扩成行为变更 PR）。

#### 落地方式（**已定 C**，其余为否决记录）

> 排序按 §5.4 调研结论：**C 完全沿用既有范式且 0ms**；A1/A2 需新造"回合内插队"这个仓库不存在的范式；B 会复刻刚记入 backlog 的 `/stop` 缺陷。

**C. ✅ 已选 · 前端读快照，Agent 侧唯一产出**——`/context` 在宿主层本地处理（范式 P1，与 `/skills` 同构），报告由 `robit-agent` 的 `build_report()` 产出、`render_text()` 渲染，前端只读不调度。Agent 循环内**保留** `/context` 兜底拦截（范式 P3，与 `/clear` 同处同性质），覆盖宿主原样转发的场景。零新机制、零 API 破坏、0ms 回显。

**A1. ❌ 否决 · 新增控制通道**——`/context` 走独立于 `message_rx` 的第二通道，在**每个 step 边界**插队处理：

```rust
/// 回合内允许插队的控制命令：只读或幂等，绝不影响对话状态。
/// 与 FrontendMessage 分开，是因为 UserInput 永远不得插队
/// （插队会打乱用户输入的 FIFO 顺序与确认流语义）。
pub enum ControlMessage {
    /// 立即现算并回一份报告（Agent 侧唯一产出点）
    QueryContext { mode: ContextMode },
    /// 取消当前回合（P1；覆盖 Ctrl+D 现网缺陷）
    Interrupt,
}
```

- 接线：`Agent::with_control_channel(rx: mpsc::Receiver<ControlMessage>)`（builder 面，与 `with_retry_settings` / `with_schedule` 同族）。**宿主不接线则自动退化为 B 方案的排队语义**——零破坏性，前端可逐个迁移。
- 检查点：`run_one_step()` 入口（LLM 调用前）与工具批次执行完毕后，各做一次 `try_recv()` 全量 drain。
- **为什么不在流式循环里 select**：`StreamExt::next()` 对 reqwest SSE 不是严格 cancel-safe，被 select 掉一次可能**丢帧 = 丢正文文本**。为 `/context` 冒丢文本的风险不值得。因此插队延迟上界 = 一次 LLM 调用 + 一个工具批次（数秒~数十秒），换来的是"长链任务里按 `/context` 不至于完全没反应"。
- 延迟仍不理想的部分，由 §5.2 的 `ContextWatcher` 兜住：**watcher 职责从"`/context` 数据源"降为"常驻指示器数据源"**（状态栏 `ctx 64%` 始终最新），明细块统一由 Agent 的 `ContextInfo` 事件产出。渲染链路依然只有一条。

**A2. 复用 `message_rx`（不新增通道）**——把 `&mut Receiver<FrontendMessage>` 沿 `run_turn → run_agent_loop → run_one_step` 传下去，在 step 边界 `try_recv()` drain；命中 `QueryContext` 立即处理，命中其它变体则**暂存**到本地 `shelved: VecDeque<FrontendMessage>`，回合结束后按 FIFO 顺序优先消费。

- 优点：`create_channels`（[frontend.rs:45-63](crates/robit-agent/src/frontend.rs#L45-L63)）与所有宿主的接线**零改动**，P0 diff 最小；`/context` 直接作为 `FrontendMessage` 新变体，与 `UserInput` 同通道。
- 代价：引入 shelving 队列，**保序成为需要测试的新不变量**——`UserInput` / `Cancel` / `CancelTask` / `ScheduledInput` 四种语义各自的暂存行为都要覆盖（`ConfirmationResponse` 现为保留变体、实际不走此通道，[agent.rs:500-504](crates/robit-agent/src/agent.rs#L500-L504)；`ScheduledInput` 已有"回合边界投递"的调度契约，[protocol.md:74](docs/protocol.md#L74)）。函数签名连带变长。

**B. 只在顶层 `select!` 处理（最简，接受排队）**——Agent 只在顶层 `select!` 处理 `/context`。改动最小（约 10 行），但长回合中按 `/context` 会等到回合结束才回显，与用户直觉相悖；且需另定 watcher 是否保留（若不保留，状态栏常驻指示器失去数据源）。

---

## 6. 指令面设计

### 6.1 语法

```
/context                  摘要视图（默认，≤10 行）
/context detail           完整视图：+ 分桶明细、+ 摘要段列表、+ 生效配置、Top-N 扩到 8
/context json             原始 ContextReport JSON（调试 / 宿主取数 / 贴给人排查）
```

无参等价 `summary`；未识别子命令 → 列出三个子命令（不报"未知命令"了事）。

### 6.2 解析位置矩阵

按 D2（已定 C）：**主路径 = 宿主本地读 `ContextWatcher` 快照**（范式 P1，与 `/skills` 同构）；**Agent 循环内的拦截是兜底路径**（范式 P3，与 `/clear` 同处同性质），只服务"宿主把原样文本转发进来"的场景（GUI 现状、旧客户端）。两条路都调同一个 `build_report()`，永不打架。

| 前端 | 主路径拦截位置 | 数据来源 | 说明 |
|---|---|---|---|
| TUI | `handle_slash_command` 新增 `"/context"` 臂（[app.rs:260-361](crates/robit-tui/src/app.rs#L260-L361)）→ 本地推 `ConversationEntry::SystemNotice(report.render_text(mode))` | `app.context_watcher.snapshot()` | 与 `/skills` 逐字同构；**0ms、不占 message 通道、不等回合结束** |
| Agent 循环 | `select!` 里 `/clear` 旁加 `if t == "/context" \|\| t.starts_with("/context ")` → `on_event(AgentEvent::ContextInfo(...))` + `TurnComplete` + `continue` | 现算 `build_report()` | **兜底**：任何宿主原样转发时，不入 history、不进模型 |
| GUI | 新增 `get_context(session_id, mode) -> Result<Option<ContextReportDto>, String>` Tauri command；`InputArea` 对 `/context*` 走该 command 并把卡片插进消息流，**不调 `send_message`** | `AgentHandle.context`（watcher） | Q5 已定不落库：绕开 [commands.rs:152-158](crates/robit-gui/src/commands.rs#L152-L158) 的无条件落库，顺带解决 `/clear` 同类瑕疵 |
| Chatbot | Manager 拦截链插一条（[manager.rs:417-458](crates/robit-chatbot/src/manager.rs#L417-L458)）→ `platform_sender.send(chat_id, report.render_text())` | per-chat watcher | 与 `/help` `/list` 同批（纯本地回复）；顺带补 help 文本条目 |
| Web 宿主 | 宿主自取：endpoint 读 watcher，或收 `WebEvent::ContextInfo` 帧 | watcher / 事件 | wire 层 additive，不认识的 type 自动忽略 |

### 6.3 扩展点（不在本轮实现）

`/context` 作为**命名空间**预留动作型子命令，将来加 `compact` / `reset` / `limit`：

```rust
// 预留但不实现，只为避免将来改命令名
enum ContextAction { Summary, Detail, Json /* Compact, Reset (P3) */ }
```

动作型子命令需要确认流 + 回合内副作用，属另一个 RFC；本文只保证数据模型与命令解析位置不需要为它重构。

---

## 7. 渲染

### 7.1 TUI（P0）

状态栏常驻迷你指示器 + `/context` 展开明细块。

`draw_status_bar`（[ui.rs:110-165](crates/robit-tui/src/ui.rs#L110-L165)）在现有 `model │ tools │ skills │ …` 序列后追加：

```
ctx 64% ⚠
```

颜色随 `warnings` 分级（见 §8）。`StatusInfo` 加 `context_pct: Option<f32>` / `context_level: WarnLevel`（[app.rs:62-70](crates/robit-tui/src/app.rs#L62-L70)），在收到 `AgentEvent::ContextInfo` 或每次 `TurnComplete` 时从 watcher 刷新。

`/context` 输出样例（`render_text()`，宽度按终端折行）：

```
上下文 · deepseek/deepseek-chat   窗口 65,536（配置值）

  ██████████▌░░░░░░░░░░  42,318 / 65,536   64.6%     ≈ 校准值（API prompt_tokens）
  输入硬上限 52,428 (80%)  → 已用 80.7%
  截断阈值   45,875 (70%)  → 已达 92.2%   ⚠ 下一步即触发压缩

距截断余量  3,557 tokens  ≈ 1 轮（平均 2,190/轮，保守下取整）

分解  system 2,140 (5%)  user 6,420 (15%)  assistant 9,750 (23%)
      工具调用 3,260 + 工具结果 11,788 (36%)  摘要段 4,880 (12%)
      图片 2 张 4,000 (9%)  结构开销 80 (0%)
      ── 合计 42,318 ✓ 自洽

对话  18 轮 │ 99 条（system 1 / user 22 / assistant 40 / tool 36）│ 工具调用 36
      其中摘要段 3（m0×1, m1×2）+ 丢弃提示 1，均不计入轮次
      live 图片 2（另有 3 张已降级为文本占位）

压缩  渐进式 开 │ 触发 45,875 │ 每段 3 轮 │ 段上限 5（当前 3）│ 合并 2 次/段
      本会话已压缩 2 次 │ 截断 0 次

Top 占用  #41 tool grep       6,120  14.5%  crates/robit-agent/src → "fn maybe_tru…"
          #73 tool bash       4,880  11.5%  cargo test -p robit-agent → "test result:…"
          #12 user            2,310   5.5%  "帮我把 context.rs 拆成模块…"

⚠ 接近截断阈值：下一次工具结果可能触发历史压缩
提示：/context detail 看完整分解 · /context json 取原始数据
```

`summary` 模式省略「分解」明细行、「压缩」段、「Top 占用」，只留前 4 段（≤10 行，适配窄终端）。

### 7.2 GUI（P1）

两处，互补：

1. **StatusBar 常驻迷你表**（[StatusBar.tsx:49-83](crates/robit-gui/ui/src/components/StatusBar.tsx#L49-L83)）：`Skills` 之后插一段 40px 进度条 + `64%`，hover tooltip 给完整 `render_compact` 行。数据由 `TurnComplete` 事件后调 `get_context` 刷新，或新增 `UiEvent::ContextInfo` 直接带 DTO（推荐后者：省一次 IPC 往返）。
2. **消息流内联 `ContextCard`**：输入 `/context` 时前端本地插一条系统消息渲染卡片（分桶条形图 + Top-N 表格），不发 `send_message`。

`UiEvent` 加 `ContextInfo { session_id: String, report: serde_json::Value }`——用 `Value` 透传可避免 GUI 侧重复定义 30 个 DTO 字段，前端 `types.ts` 只声明用到的部分（[events.rs:40-90](crates/robit-gui/src/events.rs#L40-L90)）。这是 `#[non_exhaustive]` + `Serialize` 组合的红利：agent 加字段无需改 GUI。

### 7.3 Bot（P1）

纯文本，无表格（对齐 [robit-rfc-im-table-projection](docs/robit-rfc-im-table-projection.md) 的纪律：IM 侧一律 key-value 行）。`render_text()` 的表格段降级为缩进列表，微信/QQ 长文本受出站长度守卫约束（[robit-rfc-outbound-length-guard](docs/robit-rfc-outbound-length-guard.md)）——`summary` 模式控制在 ~1.2KB 内，`detail` 超长时由 Manager 截断并提示"发送 /context json 需 Web 端查看"。

### 7.4 分级配色

见 §8。

---

## 8. 阈值与告警语义（计算集中在 agent 侧）

渲染层**不自己比大小**，只消费 `warnings` + 一个 `WarnLevel`：

| 级别 | 条件 | 颜色 | 文案 |
|---|---|---|---|
| `Normal` | `threshold_pct < 0.60` | 绿 | — |
| `Notice` | `0.60 ≤ pct < 0.85` | 默认 | — |
| `Warning` | `0.85 ≤ pct < 1.00` | 黄 | ⚠ 接近截断阈值 |
| `Critical` | `pct ≥ 1.00` | 红 | ⚠ 下一步即触发压缩 |

其余警告独立追加（`CalibrationStale` 灰、`SummarySegmentsFull` 黄、`SystemPromptHeavy` 黄、`ManyLiveImages` 黄）。

`threshold_pct` 用 `prompt_tokens / truncation_threshold`，**不是** `prompt_tokens / context_window`——因为 `truncation_ratio` 默认 0.7 意味着用量到 70% 就开始动历史，用窗口做分母告警必然迟到。

---

## 9. 边界与陷阱（逐条给结论）

| # | 陷阱 | 结论 |
|---|---|---|
| T1 | **忙时排队** | 由 pull watcher 解决（§5.2）。事件路径仅作兜底，且兜底路径的回显天然是"回合结束后才到"，文档需说明 |
| T2 | **图片降级导致用量跳变** | `downgrade_history_images` 在模型看过图片后把 base64 换成文本占位（[agent.rs:1953-2000](crates/robit-agent/src/agent.rs#L1953-L2000)），历史体积会**突然下降**。报告必须区分 `live_images` 与 `downgraded_images`，否则用户看到"64%→41%"会以为丢了对话。另注：校准锚记录的是"实际发送值"，降级后估算只会偏高——安全方向（代码注释已说明），无需修正 |
| T3 | **`legacy_truncate` 轮次口径与 `try_new_segment` 不一致** | 现网问题（顺带修）：`legacy_truncate` 的 `round_starts` 收集**所有** user 消息，摘要段与丢弃提示也算"轮"（[context.rs:681-687](crates/robit-agent/src/context.rs#L681-L687)），而 `try_new_segment` 明确排除（[:493](crates/robit-agent/src/context.rs#L493)）。后果：legacy 路径可能把摘要段当一轮砍掉，且"保留最近 N 轮"名不符实。报告统一用 §3.3 口径；顺带在 legacy 路径补同样的两个 filter（1 行改动，独立 commit，带回归测试） |
| T4 | **`/context` 污染历史/档案** | agent 侧拦截即不入 history（`continue`，[agent.rs:473](crates/robit-agent/src/agent.rs#L473) 同 `/clear`）。GUI 现状会把任何输入落库为 user 行（[commands.rs:152-158](crates/robit-gui/src/commands.rs#L152-L158)），`/clear` 已有同样小瑕疵；本 RFC 让 GUI 本地处理命令，顺带解决。若不改 send_message，需加 `if content.starts_with('/')` 跳过落库 |
| T5 | **与技能 trigger 撞名** | 内建命令优先（D6）。文档写明：名为 `context` 的技能的 `/context` trigger 将永久不可达。建议 TUI 在 `/skills` 输出里对被遮蔽的 trigger 加标记（P2 可选） |
| T6 | **字符串等值匹配的脆弱性** | 现状 `text == "/clear"` 对尾随空格敏感（[agent.rs:463](crates/robit-agent/src/agent.rs#L463)）。新代码用 `text.trim()` 后再匹配前缀，不改 `/clear` 行为（避免顺带回归） |
| T7 | **多会话** | watcher 按 session 一份；`ContextReport.session_id` 必填。GUI/Bot 选错会话是最坏错误，渲染层第一行就显示会话标识（GUI 靠 command 参数、Bot 靠 per-chat 记录） |
| T8 | **首次调用前无快照** | `run()` 启动即推一份初始报告（含 system prompt 体积、`rounds=0`），`/context` 永不为空。TUI 若拿到 `None`（Agent 已退出等场景）显示"上下文信息不可用"，不 panic |
| T9 | **`refresh` 成本** | 每步一次 O(n) 估算，n 为历史消息数。`estimate_message_content_tokens` 对每条做 `serde_json::to_string` 是主要开销，千条级预期在毫秒量级——**P0 需实测确认**（用 `tracing::trace!` 计时或 criterion 粗测），超预算则按预案降级：快照只算 headline 三数 + 分桶（必须算，恒等式依赖它），Top-N 归因延迟到 `detail`/`json` 现算 |
| T10 | **报告里的配置值≠用户写的值** | 所有 `limits` 字段是**生效值**（含 unwrap_or 默认）。`window_source = Defaulted` 时必须显式标注"未配置 context_window，按 65,536 估算"——否则用户对 64% 的信任建立在假分母上 |
| T11 | **`max_iterations = 20` 硬编码** | `steps_this_turn` 要显示 `/20` 才有意义；顺手在报告里带 `max_iterations` 常量（P1 建议提升为 `ContextManager` 字段，与 `max_tool_calls_per_turn` 同族） |
| T12 | **TUI 不持久化、GUI/Bot 重启后历史不回填** | 架构文档已声明（[architecture.md:808](docs/architecture.md#L808)）。所以"上下文用量"是**进程内**语义，与 DB 档案条数无关。渲染文案避免"共 N 条消息"这种易与档案混淆的措辞，统一"上下文内 N 条" |

---

## 10. 实施计划

### 10.0 P0 实施记录（2026-11-30，分支 `feat/context-command`）

已落地，`cargo test --workspace` 全绿（271 + 80 + 135 + …，0 失败），新增文件零 clippy 告警。

与本文原计划的差异（均为实施中发现更优或必要）：

| 项 | 原定 | 实际 | 原因 |
|---|---|---|---|
| `ContextUsage` 字段 | 单一 `estimated_tokens` | 拆成 `prompt_tokens` / `estimated_raw_tokens` / `heuristic_upper_bound` | 恒等式只能锚在**原始估算**上：分桶求和 = `estimate_messages_tokens()`（不含 margin）。而主数在启发态是 ×1.3 的安全上界，若用它当锚，`structure_overhead` 会白吞 30% 残差、失去"漏算某桶"的侦测力 |
| `ContextMode` 传递 | 事件只带 report | `AgentEvent::ContextInfo { report, mode }` | 兜底路径里 Agent 自己解析了子命令，不把 mode 传出去前端就没法区分 `detail`/`json` |
| 快照刷新位置 | `run_one_step` 内、校准更新后 | `run_agent_loop` 每次 step 返回处 + 开局 + 截断落定处 + `/clear` 后 | `run_one_step` 内 `session` 的 `&mut` 借用贯穿全函数，调 `&mut self` 方法直接撞借用检查；step 返回处 history 已含本步全部内容（含 assistant/tool 追加），新鲜度反而更好 |
| `window_source` | 放在 `ReportMeta` 由宿主传 | 提为 `ContextManager` 字段 | 它是 `max_tokens` 的固有属性（怎么来的），放宿主侧传参等于给调用方一个传错的机会 |
| `render()` 签名 | `render_text()` 单一形态 | `render(ContextMode)` + `render_compact()` + `render_bar(width)` | TUI 状态栏需要单行；`json` 模式需要 `to_json_string()` |
| `Calibration` serde | 默认外部标签 | `#[serde(tag = "kind")]` 内部标签 | 宿主按字段名取数不必先判一层变体名 |

顺带修掉两个实施中暴露的问题（已记 CHANGELOG Fixed）：`system_messages` 计数遗漏（会出现"system 0 条"却有 258 tokens 的自相矛盾）；`legacy_truncate` 轮次口径（D10/Q4）。

新增的 `render_review` 测试标 `#[ignore]`，用 `cargo test -p robit-agent render_review -- --ignored --nocapture` 可打印真实版式供人工检视。

**P1 已全部完成**（2026-11-30 同日第二批，见 §10.5）：Bot 侧 Manager 拦截 + per-chat watcher（真正落实 Q5 不落库）、GUI `get_context` 命令 + StatusBar 迷你表 + ContextCard + 停止按钮。**Ctrl+D 回合取消缺陷也已一并修掉**（原计划只做 backlog，后改口径随本轮实现，见 §10.6）。

### 10.5 P1 实施记录（同日第二批）

P0 的 `/context` 只有 Agent 兜底拦截，兜底路径带着两个硬缺陷，正是 Q5 与 §5.4 要避免的：

1. **落库**：Bot 走 `route_user_input` 会把 `/context` 写成一条 user 档案行；GUI 走 `send_message` 同样无条件落库（[commands.rs:152-158](crates/robit-gui/src/commands.rs#L152-L158)）。
2. **排队**：兜底路径要等当前回合跑完才被处理。

落地：

| 前端 | 改动 |
|---|---|
| chatbot | `AgentHandle` 加 `context: ContextWatcher` + `turn_cancel`（`spawn_session_agent` 返回值扩到 5 元组）；Manager 拦截链插 `/context` → 读快照 → `platform_sender` 直接回复。测试断言**档案行数恒为 0** |
| GUI 后端 | `AgentHandle` 存 `ContextWatcher`；新增 `get_context(session_id) -> Option<Value>` 独立命令（绕开 `send_message` 的落库） |
| GUI 前端 | `ContextCard` 组件（进度条 / 三分母卡片 / 可撑轮数 / 八桶占比条 / Top-5 归因 / 告警色块）；`MessageData.context` 仅本地注入；`StatusBar` 常驻 `ContextMeter`（无快照时整段省略而非显示 0%）；回合进行中每 2s 拉快照 |

**注意 GUI 输入框在 busy 时是 `disabled` 的**，所以"忙时查上下文"在 GUI 里由状态栏常驻指示器承担，`/context` 命令路径服务的是空闲时的明细查看。这与 TUI（busy 时仍可输入、0ms 响应）不同，是既有 GUI 交互约定，本轮不改动。

### 10.6 顺带修掉的回合取消缺陷（原为 backlog，已提升实现）

调研本文档 §5.5 时查实的"取消信号同样排队"缺陷，经确认**三个前端全中**，且比预想更严重：

| 前端 | 实况 |
|---|---|
| TUI | `Ctrl+D` 发 `Cancel` → 只取消 async 后台任务，且排队；注释却写 "cancel the in-flight operation" |
| GUI | `AgentHandle.cancel_token` 每会话只创建一次、`cancelled()` 触发一次后 watcher 任务即退出 → **取消只能用一次**；且 `cancel` 命令在 React 侧**零调用点**（没有停止按钮），整条链路是死代码 |
| Bot | `/stop` 发 `Cancel` 后无条件回"已发送停止信号"，回显是假的 |

根因与本文 §5.1 完全同源：`message_rx` 在 `run_turn().await` 期间不读。修法沿用本文已经确立的范式 P1——**共享句柄**：新增 `robit_agent::TurnCancel`（`Arc<Mutex<CancellationToken>>` + `active` 标记），Agent 在 step 边界与逐 chunk 两处检查点轮询。

两个关键取舍：

- **不对 `stream.next()` 做 `select!`**：reqwest SSE 非严格 cancel-safe，被 select 掉一次可能丢帧丢正文。只读标志位后主动 `break`。
- **取消后丢弃未执行的 tool_calls、保留已流出正文**：assistant 带 tool_calls 而无配对 tool 结果会被服务商判非法请求，会话从此卡死——这条比"保留完整信息"优先级高。

`cancel()` 的实现顺序也差点踩坑：写成 `*guard = CancellationToken::new()` 直接覆盖，而 `CancellationToken` 被 drop **不会自我取消**，持有旧快照的回合永远读不到——整个机制会退化成本来要修的那个空操作。**必须先 `guard.cancel()` 再换新 token**，这条已写成回归测试（`cancel_when_idle_does_not_poison_next_turn` + `cancel_aborts_the_held_snapshot`）。

诚实边界：**不杀正在执行的同步工具进程**（`tool/*.rs` 无一处轮询 `cancel_token`、`bash` 无 kill 路径），取消落在一批工具执行中时该批会跑完才停。进程级工具中断另做。


### 10.1 P0 · agent 内核 + TUI（一个 PR，可独立发布）

| 步骤 | 文件 | 内容 |
|---|---|---|
| 1 | `crates/robit-agent/src/context/report.rs`（新） | `ContextReport` 及全部子结构；`build_report()`；`render_text/compact/bar`；单测 |
| 2 | `crates/robit-agent/src/context/mod.rs`（由 `context.rs` 改名） | `pub mod report; pub use report::*;` 保持 `crate::context::*` 路径不变 |
| 3 | `context/report.rs` | 把 `estimate_message_content_tokens` 提为 `pub(crate)`，新增分量级估算辅助（`assistant_text` vs `tool_arguments` 拆开） |
| 4 | `crates/robit-agent/src/context.rs` | `ContextManager::build_report(&messages, last_known, snapshot, meta) -> ContextReport`（复用 `estimate_context_tokens`，保证 D3）；`legacy_truncate` 的 T3 修复 |
| 5 | `crates/robit-agent/src/agent.rs` | `ContextWatcher`；`Agent::context_watcher()`；三个刷新点（§5.2）；`/context` 拦截（前缀匹配 + 子命令解析）；`clear_session()` 里 `watcher.clear()` |
| 6 | `crates/robit-agent/src/event.rs` | `AgentEvent::ContextInfo(Box<ContextReport>)` + 文档注释（只读、不入 history、前端可忽略） |
| 7 | `crates/robit-agent/src/lib.rs` | re-export `ContextReport`、`ContextWatcher` |
| 8 | `crates/robit-tui/src/main.rs` | `agent.context_watcher()` 传入 `App::new` |
| 9 | `crates/robit-tui/src/app.rs` | `App.context: ContextWatcher`；`StatusInfo.context_*`；`handle_slash_command` 加 `/context` 臂 |
| 10 | `crates/robit-tui/src/ui.rs` | 状态栏迷你指示器；`/context` 文本块渲染 |
| 11 | `docs/architecture.md` §斜杠命令表、`docs/roadmap.md`、`CHANGELOG.md` `[Unreleased]` | 文档同步 |

`build_report` 骨架（口径落地的关键，注意 D3 复用）：

```rust
impl ContextManager {
    pub fn build_report(
        &self,
        messages: &[ChatCompletionRequestMessage],
        last_known_prompt_tokens: Option<u32>,
        snapshot_message_count: usize,
        meta: &ReportMeta,           // model / window_source / session_id / steps
    ) -> ContextReport {
        // 1) 主口径：绝不另写估算（D3）
        let prompt_tokens = self.estimate_context_tokens(
            messages, last_known_prompt_tokens, snapshot_message_count);

        // 2) 分桶：逐条、逐分量估算（§3.4）
        let mut b = ContextBreakdown::default();
        let mut tops: Vec<MessageStat> = Vec::new();
        for (i, m) in messages.iter().enumerate() {
            // classify → 累加对应桶，同时收集 MessageStat
        }
        b.structure_overhead = b.residual(prompt_estimated_total);   // 恒等式闭合
        tops.sort_by_key(|t| Reverse(t.tokens)); tops.truncate(8);

        // 3) 三个分母 + 告警（§3.2 / §8）
        let threshold = self.truncation_threshold();
        let available = self.available_tokens();
        // ...
        ContextReport { /* §4 字段 */ }
    }
}
```

### 10.2 `context.rs` → `context/` 目录化（**Q1 已拍板：做**）

现文件 1583 行（其中约 540 行是 `#[cfg(test)]`，自 :1045 起），再加 ~600 行 report 与渲染会明显超载。

- `git mv crates/robit-agent/src/context.rs crates/robit-agent/src/context/mod.rs`——**rename 单独一个 commit**，后续 commit 才有可读的 diff
- 新增 `crates/robit-agent/src/context/report.rs`：`ContextReport` 全族 + `build_report` + 三个渲染函数 + 单测
- `mod.rs` 末尾 `pub mod report; pub use report::*;`

**外部路径零变化**：`robit_agent::context::{ContextManager, TruncationAction, TruncationResult, estimate_tokens, estimate_messages_tokens, estimate_messages_tokens_with_margin, is_summary_segment, get_merge_level, truncate_output, format_removed_messages_as_transcript, DEFAULT_MAX_MEDIA_BYTES}` 全部照旧，含 [manager.rs:470](crates/robit-chatbot/src/manager.rs#L470) 对 `robit_agent::context::DEFAULT_MAX_MEDIA_BYTES` 的跨 crate 引用。

唯一实际改动：`estimate_message_content_tokens`（[:189](crates/robit-agent/src/context.rs#L189)）与 `truncate_str`（[:1029](crates/robit-agent/src/context.rs#L1029)）现为私有，跨子模块使用需提为 `pub(crate)`。

### 10.3 P1 · 其他前端 + 累计用量

- `robit-gui`：`AgentHandle.context: ContextWatcher`（[state.rs:73-80](crates/robit-gui/src/state.rs#L73-L80)）；`spawn_agent` 里 `agent.context_watcher()`；`UiEvent::ContextInfo`；`get_context` command；`StatusBar` 迷你表 + `ContextCard`；`InputArea` 本地吞掉 `/context*`（[commands.ts](crates/robit-gui/ui/src/lib/commands.ts)）。
- `robit-chatbot`：Manager 拦截链 + `/help` 补条目；`render_text()` 长度守卫。
- `robit-web`：`WebEvent::ContextInfo { report: Value }` + `from_agent` 投影臂 + golden 测试 + `docs/protocol.md` schema 表。
- `AgentSession` 新增 `compression_count` / `truncation_count` / `cumulative_usage`（`prompt_tokens` + `completion_tokens` 累加，[agent.rs:938](crates/robit-agent/src/agent.rs#L938) 处顺手累计），填充 §4 里 P0 留 `None` 的字段。
- T3 的 legacy 轮次口径修复 + 回归测试。

### 10.4 P2 · 增值项

- `system_prompt` 子分解（base / skills 描述 / memory 注入）：需 `PromptBuilder::build_system_prompt` 返回分段结构（[prompt.rs](crates/robit-agent/src/prompt.rs)），改动面小但要保证分段之和 = 现字符串长度。
- 成本估算：需 `[providers.*.models]` 增加单价字段（配置面变更，另议）。
- `context_status` **工具**：让模型自己查上下文（复用 `ContextReport::render_text()`，与 `query_task` 同族）。注意它是模型侧视角，与用户侧 `/context` 共享数据模型但不互相替代。
- 压缩事件流：`CompressingContext { action }` 事件，让前端显示"正在压缩…"（现在压缩只在日志里，用户无感）。

---

## 11. 测试与验收

### 11.1 单元测试（`context/report.rs`）

1. **恒等式**（最重要）：构造 30 条混合消息（含 system / user 带图 / assistant 带 tool_calls / tool / 摘要段 m0+m1 / 丢弃提示），断言 `sum(breakdown) == estimated_tokens` 且 `estimated_tokens > 0`。
2. **口径一致（D3）**：同一 messages 下 `report.usage.prompt_tokens == manager.estimate_context_tokens(...)`，分别在"校准有效"与"校准失效"两态断言。
3. **轮次口径（D5）**：12 条 user 中 3 条是摘要段、1 条是丢弃提示 → `rounds == 8`，`user_messages == 12`。
4. **图片分类（T2）**：2 个 `image_url` part + 1 条已降级为文本占位的消息 → `live_images == 2`、`images` 桶 `== 4000`、`downgraded_images == 1`。
5. **Top-N**：断言按 tokens 降序、`len ≤ 8`、preview 不切半个汉字（复用 `is_char_boundary` 断言风格，参考 [commands.rs:33-37](crates/robit-gui/src/commands.rs#L33-L37) 测试）。
6. **告警分级**：`threshold_pct` = 0.59 / 0.85 / 1.00 三点边界 → `Normal / Warning / Critical`。
7. **三个分母**：`window=65536, reserve=0.2, trunc=0.7` → `available=52428, threshold=45875`（与现有 `test_truncation_threshold` 同源断言，[context.rs:1178-1183](crates/robit-agent/src/context.rs#L1178-L1183)）。
8. **`render_text()` 快照**：golden 文本断言包含 `65,536`、`64.6%`、`⚠`，且长度 < 2KB（Bot 长度守卫前置）。
9. **`WindowSource::Defaulted`** 在 `context_window = None` 时生效，文案含"未配置"。

### 11.2 Agent 集成测试（参考现有 FakeLlm 测试位）

10. 发 `/context` → 断言事件序列 `[ContextInfo, TurnComplete]`，且 `session.history.len()` **未变化**（D7：不入历史、不触模型）。
11. 发 `/context detail` / `/context json` → 三种模式分别命中对应渲染分支。
12. 发 `/contextxyz` → 不被误吞，落回技能 trigger / 正常回合（前缀匹配的负向测试）。
13. `run_turn` 中途调 `/context`（消息排队）→ watcher 在**当前回合内**已含最新 step 的快照（验证 pull 通道不被回合边界阻塞）。
14. `/clear` 后 `/context` → 报告 `rounds == 0`、`prompt_tokens` 仅 system prompt 体积。

### 11.3 Wire 兼容

15. `robit-web`：`WebEvent::from_agent(&AgentEvent::ContextInfo(...))` golden 值 `{"type":"context_info","report":{…}}`；补进 `every_agent_event_variant_projects` 用例数组（[web/event.rs:149-201](crates/robit-web/src/event.rs#L149-L201)）。
16. GUI `UiEvent::ContextInfo` 序列化冒烟（`serde_json::to_value` 不报错、`report` 为 object）。

### 11.4 端到端人工验收

17. TUI 跑一个 grep 密集的任务，在**执行中**按 `/context`，断言即时回显（无等待）且数字与 `robit-*.log` 里 `LLM call: ~N prompt tokens` 一致（日志已是同源，[agent.rs:704-709](crates/robit-agent/src/agent.rs#L704-L709)）。
18. 把 `context_window` 配成 4000 触发真实压缩链，验证 `/context` 显示的摘要段数、merge level、`compressions_this_session` 递增与实际行为吻合。

### 11.5 全量门槛

`cargo test --workspace` + `cargo clippy --workspace -- -D warnings`（若仓库现有基线如此）+ GUI `npm run build`（`tsc` 校验 `types.ts` 增量）。

---

## 12. 文档落点

- `docs/architecture.md` §斜杠命令表（[architecture.md:787-799](docs/architecture.md#L787-L799)）：加 `/context` 行 + 一句"命令由 Agent/Manager 层处理，不经 LLM、不计入上下文"。
- `docs/architecture.md` §上下文管理：加"自省出口 `ContextReport` / `ContextWatcher`"小节，把 §3 口径表搬过去当权威定义。
- `docs/protocol.md`：`context_info` 帧 schema。
- `CLAUDE.md` 配置/工具表：无新配置项则不动；若 P2 引入单价字段再补。
- `CHANGELOG.md` `[Unreleased]` → `### Added`：`/context 指令：即时上下文自省（用量、窗口占比、结构分解、Top-N 归因、压缩状态）`。

---

## 13. 开放问题（待拍板，均已给推荐）

| # | 问题 | 选项 | 推荐 |
|---|---|---|---|
| Q1 | `context.rs` 是否目录化 | (a) 转 `context/` + `report.rs`（外部路径不变） (b) 全塞进现文件 | ✅ **已拍板 (a)**，落地细节见 §10.2 |
| Q2 | `/context` 的处理位置 | (a) 纯前端本地读 watcher (b) **统一发给 Agent** | ✅ **已拍板 (b)**：全仓库一条链路、一处报告产出。由此引出的排队问题转入 Q2′ |
| **Q2′** | Q2 拍板后的落地子方式 | (C) 前端本地读 `ContextWatcher` + agent 侧唯一产出（+ agent 兜底拦截） (A1) 新增控制通道 (A2) 复用 `message_rx` + shelving (B) 只在顶层 `select!` 处理 | ✅ **已拍板 (C)**：调研 14 条既有命令后确认 P1 是仓库主流范式且无"等回执"先例。论证见 §5.4，否决记录见 §5.5 |
| Q3 | 分桶恒等式 vs 主口径谁当进度条 | (a) `prompt_tokens` (b) `estimated_tokens` (c) 并列 | ✅ **已拍板 (a)**：差值显式渲染为"快照后新增 ≈N"，不静默调和（D9） |
| Q4 | `legacy_truncate` 轮次口径 bug（T3）是否随本 RFC 修 | (a) 同 PR 修 + 回归测试 (b) 拆独立 issue (c) 先加字段暴露现状 | ✅ **已拍板 (a)**：随本 RFC 修，单独 commit（D10） |
| Q5 | GUI 命令是否落库（T4） | (a) 专用 command 路径、不落库 (b) 沿用 `send_message` 落库 | ✅ **已拍板 (a)**：故 GUI 必须新增 `query_context` Tauri command 而非复用 `send_message`（[commands.rs:152-158](crates/robit-gui/src/commands.rs#L152-L158) 的无条件落库正好被绕开），`/clear` 的同类瑕疵顺带一并解决 |
| Q6 | `render_text()` 语言 | (a) 中文 (b) 英文 (c) `Locale` 参数按前端分 | ✅ **已拍板 (a)**：中文为主，`json` 模式字段名全英文 snake_case（D11） |

---

## 附录 A · 参考锚点索引

| 位置 | 内容 |
|---|---|
| [agent.rs:45-59](crates/robit-agent/src/agent.rs#L45-L59) | `AgentSession`：history + 校准锚两字段 |
| [agent.rs:454-512](crates/robit-agent/src/agent.rs#L454-L512) | `run()` `select!`；`/exit` `/clear` 拦截位；忙时不读 message_rx |
| [agent.rs:583-638](crates/robit-agent/src/agent.rs#L583-L638) | `max_iterations = 20`、`max_tool_calls_per_turn` 触顶路径 |
| [agent.rs:643-709](crates/robit-agent/src/agent.rs#L643-L709) | 截断→压缩→校准失效→调用前估算（日志同源） |
| [agent.rs:934-953](crates/robit-agent/src/agent.rs#L934-L953) | 校准更新 + 图片降级（快照刷新主锚点） |
| [agent.rs:1251-1255](crates/robit-agent/src/agent.rs#L1251-L1255) | `clear_session()`：`history.truncate(1)` |
| [context.rs:120-225](crates/robit-agent/src/context.rs#L120-L225) | `estimate_tokens` / 消息级估算 / 图片 flat 2000 |
| [context.rs:232-399](crates/robit-agent/src/context.rs#L232-L399) | `ContextManager` 字段、三个阈值、混合估算 |
| [context.rs:412-474](crates/robit-agent/src/context.rs#L412-L474) | `maybe_truncate` 四级渐进策略 |
| [context.rs:490-495](crates/robit-agent/src/context.rs#L490-L495) | 轮次边界定义（`rounds` 口径来源） |
| [context.rs:681-687](crates/robit-agent/src/context.rs#L681-L687) | legacy 轮次边界（T3 不一致点） |
| [context.rs:842-925](crates/robit-agent/src/context.rs#L842-L925) | 摘要段/丢弃提示识别与占位构造 |
| [event.rs:83-138](crates/robit-agent/src/event.rs#L83-L138) | `AgentEvent` 现有 9 变体（新变体插入位） |
| [task_registry.rs:1-14](crates/robit-agent/src/tool/task_registry.rs#L1-L14) | `Arc<Mutex<..>>` 共享快照先例 |
| [tui/app.rs:260-361](crates/robit-tui/src/app.rs#L260-L361) | TUI 斜杠命令表与 `Unknown command` 兜底 |
| [tui/ui.rs:110-165](crates/robit-tui/src/ui.rs#L110-L165) | 状态栏 span 序列（迷你表插入位） |
| [gui/commands.rs:124-173](crates/robit-gui/src/commands.rs#L124-L173) | `send_message`：落库 + 转发（无命令层） |
| [gui/state.rs:73-104](crates/robit-gui/src/state.rs#L73-L104) | `AgentHandle`（加 `context` 字段） |
| [gui/events.rs:40-90](crates/robit-gui/src/events.rs#L40-L90) | `UiEvent` 枚举（加 `ContextInfo`） |
| [chatbot/manager.rs:417-458](crates/robit-chatbot/src/manager.rs#L417-L458) | Bot 命令拦截链 |
| [web/event.rs:16-113](crates/robit-web/src/event.rs#L16-L113) | `WebEvent` 投影与 `from_agent` |
| [client.rs:493](crates/robit-ai/src/client.rs#L493) | `LlmClient::resolved()` → `context_window` |
