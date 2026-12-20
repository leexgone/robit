# 通信协议

## LLM 消息层（`robit-ai`）

统一消息格式，兼容 OpenAI 协议，适配各提供商：

```rust
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

pub struct Message {
    pub role: Role,
    pub content: Option<String>,
    pub tool_calls: Vec<ToolCall>,      // assistant 发出的工具调用
    pub tool_call_id: Option<String>,   // tool 结果回填时使用
}

pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,  // JSON string，各工具自行解析
}
```

> **说明**：`arguments` 使用 JSON string 而非强类型，保持协议层的通用性。工具层负责解析各自的参数结构。

## Agent 事件层（`robit-agent` ↔ Frontend）

### Agent → 前端（`AgentEvent`）

| 事件 | 说明 |
|------|------|
| `TextDelta(String)` | 流式文本片段，前端逐段渲染。空串增量不会发射（provider 思考阶段的 `content:""` 外壳帧在发射端收口） |
| `ThinkingDelta(String)` | 流式思考增量（思考型模型的 `delta.reasoning_content`）。展示性单向输出：不写回会话历史、不计入响应文本；可能先于或与 `TextDelta` 交错到达，无显式结束标记——消费方在 `TurnComplete` 收口未闭思考段即可；不渲染思考的前端可安全忽略 |
| `ToolCallRequested { tool_call_id, name, arguments }` | LLM 请求调用工具，等待前端确认 |
| `ToolCallResult { tool_call_id, result }` | 工具执行结果，回填到对话历史。`result.is_pending=true` 时为异步任务占位，实际结果后续由 `AsyncToolCompleted` 送达 |
| `TurnComplete` | 本轮对话结束，Agent 等待新输入 |
| `Error(AgentError)` | Agent 运行错误 |
| `SkillTriggered { name, description }` | 技能被触发（前端可选展示） |
| `AsyncToolCompleted { task_id, tool_call_id, result }` | 异步后台任务完成（成功/失败/取消）。结果已回灌对话历史并唤醒 LLM，前端可用于更新任务面板 |
| `ScheduledTaskFired { task_id, title }` | 计划任务触发，包装后的提示词正作为用户回合投递；回合本身仍走常规 TextDelta/ToolCall 帧。不支持调度的前端可忽略 |
| `SubagentUpdate { parent_tool_call_id, subagent_id, label, phase, summary }` | 子智能体进展（见 [`robit-rfc-subagent.md`](robit-rfc-subagent.md)）。`phase` ∈ `Started`/`Activity`/`Completed`/`Failed`/`Cancelled`/`Timeout`；`summary` 是一行文本（发送侧已截 200 字符），每个子最多 `MAX_ACTIVITY_EVENTS`(20) 条，超出静默丢弃。**`parent_tool_call_id` 是唯一归属键**——`AgentEvent` 本身不带会话字段，前端靠它把子的活动挂到对应 `subagent` 工具卡片下。子 Agent 自己的 `TextDelta`/`TurnComplete` **从不**出现在本流上（否则会被当成父正文拼接、并把父会话状态打成已空闲）；不渲染子过程的前端可安全忽略 |
| `ContextInfo { report, mode }` | `/context` 只读自省报告（`Box<ContextReport>`）。**不是模型输出、不写回 history、不占 LLM 往返**，随后必跟一个 `TurnComplete`。不渲染上下文信息的前端可安全忽略 |

**内建命令的处理范式**（详见 [`robit-rfc-context-command.md`](robit-rfc-context-command.md) §5.4）：斜杠命令分三类——**P1 宿主本地处理**（读 agent crate 交出的共享句柄，如 `/model` `/tools` `/skills` `/context`）、**P2 发信号即回**（`/stop` `/cancel`）、**P3 Agent 循环内兜底拦截**（`/exit` `/clear`，以及 `/context` 在宿主原样转发时的兜底）。`message_rx` 只在 `run()` 顶层 `select!` 读取、`run_turn().await` 期间完全不读，因此**不要设计成「发给 Agent 再等回执」**：`/context` 之所以能从 `ContextWatcher` 读，正是为了让它在 Agent 正忙时也即时响应。

### 前端 → Agent（`FrontendMessage`）

| 消息 | 说明 |
|------|------|
| `UserInput(String)` | 用户新消息 |
| `Cancel` | 取消当前操作（取消所有进行中的异步后台任务） |
| `ConfirmationResponse { id, approved }` | 工具调用确认回复（**保留变体**：现行实现的确认走 `Frontend::request_tool_confirmation` 的返回值，Agent 收到此消息只 warn） |
| `CancelTask { task_id }` | 取消指定的异步后台任务 |

## Web JSON 协议（`robit-web`）

`robit-web` 为 `AgentEvent` 提供官方 JSON 序列化 schema（`WebEvent`），是 Web 客户端（JS/TS）与 robit 之间的稳定 wire 契约。每个事件一个 JSON 对象，内部 `type` 标签、snake_case 命名：

| wire 事件（`type`） | 字段 | 来源 |
|---|---|---|
| `text_delta` | `text` | `AgentEvent::TextDelta` |
| `thinking_delta` | `text` | `AgentEvent::ThinkingDelta`（additive：只认已知 type 的 JSON 消费方向后兼容） |
| `tool_call` | `tool_call_id` `name` `arguments` | `AgentEvent::ToolCallRequested` |
| `tool_result` | `tool_call_id` `is_error` `content` | `AgentEvent::ToolCallResult` |
| `skill_triggered` | `name` `description` | `AgentEvent::SkillTriggered` |
| `async_tool_completed` | `task_id` `tool_call_id` `is_error` | `AgentEvent::AsyncToolCompleted` |
| `scheduled_task_fired` | `task_id` `title` | `AgentEvent::ScheduledTaskFired`（additive：计划任务触发提示，回合本身走常规帧；见 [`robit-rfc-scheduled-tasks.md`](robit-rfc-scheduled-tasks.md)） |
| `subagent_update` | `parent_tool_call_id` `subagent_id` `label` `phase` `summary` | `AgentEvent::SubagentUpdate`（additive：子智能体里程碑，不渲染子过程的客户端忽略即可）。`phase` ∈ `started`\|`activity`\|`completed`\|`failed`\|`cancelled`\|`timeout`——snake_case 标签由 `robit-web` 侧映射（`event.rs` 的 `subagent_phase_label`），不是 Rust `Debug` 名，故 agent 侧重命名不会改 wire。`parent_tool_call_id` 是**归属键**：子的活动挂在对应 `tool_call` 卡下，子自己的 `text_delta`/`turn_complete` 从不出现在本流上（见 [`robit-rfc-subagent.md`](robit-rfc-subagent.md) §6.5） |
| `context_info` | `mode` `report` | `AgentEvent::ContextInfo`（additive：`/context` 只读自省报告。`mode` ∈ `summary`\|`detail`\|`json`；`report` 为 `ContextReport` 原样 JSON——`usage`（三分母 + 占比）、`conversation`（轮次/角色/图片计数）、`breakdown`（九桶，恒等 `usage.estimated_raw_tokens`）、`top_messages`、`compression`、`limits`、`calibration`、`warnings`。宿主也可直接吃 `report` 自绘仪表盘；见 [`robit-rfc-context-command.md`](robit-rfc-context-command.md)） |
| `confirm_request` | `tool_call_id` `name` `arguments` `origin`（可选） | 桥内 `request_tool_confirmation` 被调用时推送（非 AgentEvent 投影）。`origin` 标注**是谁**在要求确认（子智能体 RFC §7）：父 Agent 自己的调用不带该字段（`skip_serializing_if`，帧逐字节不变），子冒泡上来时是 `"subagent a1b2"` 一类标签，客户端据此区分"父在问"与"子在问"——**不得**把来源塞进 `name`（RFC C8）。同一会话可**同时挂多条** `confirm_request`（父批次未完、子的写操作已冒泡，RFC §2 C7），故 UI 与答复一律以 `tool_call_id` 为键 |
| `turn_complete` | — | `AgentEvent::TurnComplete` |
| `error` | `message` | `AgentEvent::Error`（Display 文案） |

**确认握手**：客户端收到 `confirm_request` 后经宿主自己的 HTTP 端点把答复送回；宿主调用 `WebBridge::resolve_confirm(tool_call_id, approved)` 唤醒挂起的 `request_tool_confirmation`（Web 路径不使用 `FrontendMessage::ConfirmationResponse`）。responder 被 drop（同一 `tool_call_id` 的重复请求顶替、`reject_pending_confirms`、桥销毁）一律按**拒绝**处理。

待批集合是**按 `tool_call_id` 索引的 map**，不是单槽（子智能体 RFC §2 C7 / §7.1，`bridge.rs` 的 `ConfirmSlot` 别名）。单槽的前提"一个会话 = 一条串行确认流"在子智能体冒泡确认时不成立：子的请求会顶掉父的 responder，把父那一整批工具静默拒绝。现在的语义——`resolve_confirm` 只命中并移除匹配 id 的那一条，id 不存在返回 `false` 且不影响其它等待者（同一 id 因此只能被答复一次）；`reject_pending_confirms` 一次 drain 全部待批并返回"此前是否有待批"。单槽的前提"一个会话 = 一条串行确认流"在子智能体冒泡确认时不成立：子的请求会顶掉父的 responder，把父那一整批工具静默拒绝。现在的语义——`resolve_confirm` 只命中并移除匹配 id 的那一条，id 不存在返回 `false` 且不影响其它等待者（同一 id 因此只能被答复一次）；`reject_pending_confirms` 一次 drain 全部待批并返回"此前是否有待批"。

**消息注入**：用户输入由宿主经 `WebBridge::send_user_text` / `send_message` 注入（内部构造 `FrontendMessage`）；Agent 循环退出后注入返回 `FrontendGone`，宿主应据此降级（如 HTTP 503）。计划任务触发经 `WebBridge::send_scheduled_input`（或把 `WebBridge::schedule_delivery()` 交给宿主自持的 `robit_agent::schedule::Scheduler`）注入 `FrontendMessage::ScheduledInput`——包装后的提示词直达模型，绕过斜杠/技能解析；宿主负责档案落库时标记 `source="scheduler"`。

**宿主职责边界**：SSE/WS 编码、keep-alive、断线重连、`connected` 等元数据首帧都在宿主侧——`robit-web` 零 HTTP 框架依赖，只保证事件投影与通道语义。

## 消息流向

```
[前端]
  │
  │── UserInput ──────────────────────────────────────► [Agent]
  │                                                        │
  │                                                        ├─ 组装上下文
  │                                                        ├─ 调用 LLM
  │                                                        │
  │◄── TextDelta（多次）────────────────────────────────────┤
  │                                                        │
  │◄── ToolCallRequested ─────────────────────────────────┤
  │                                                        │
  │── ConfirmationResponse ──────────────────────────────►│
  │                                                        │
  │                                                        ├─ 执行工具
  │                                                        │
  │◄── ToolCallResult ────────────────────────────────────┤
  │                                                        │
  │                                                        └─ 继续循环...
  │                                                        │
  │◄── TurnComplete ──────────────────────────────────────┘
```

### 异步工具执行流程

长耗时工具（如 `generate_image`）走异步路径。工具在 `execute` 内部自行决定是否异步（运行时自适应，通常依据 provider 协议），调用 `ctx.async_runner.submit(..)` 提交后台 task 并返回 `ToolResult::pending(..)` 占位：

```
[Agent] run_one_step
  │── 工具 execute 返回 pending(task_id) + 后台 spawn work
  │── 占位 content 作为 tool message 入历史 → 发 ToolCallResult(is_pending=true)
  │── LLM 可继续其他工作或结束本轮
  │   ...（后台 task 运行；Agent 在 select! 上等待用户输入或任务完成）...
  │◄── AsyncTaskDone（后台完成）── from spawned task
  │── 追加 user 通知消息（任务结果）入历史
  │── 发 AsyncToolCompleted 给前端
  │── 唤醒 LLM（run_agent_loop）处理通知
  │◄── TextDelta / TurnComplete
```

**取消**：前端发 `Cancel`（取消全部）或 `CancelTask { task_id }`（取消指定），Agent 触发对应任务的 `CancellationToken`，后台 task 走取消分支后回灌"已取消"结果。Agent 退出（Drop）时也会取消所有未完成任务。

**查询**：`query_task` 工具可查询任务状态（pending/completed/failed/cancelled）与结果摘要。完成任务的结果本已通过通知送达，该工具用于查仍在进行的任务或复核状态。
