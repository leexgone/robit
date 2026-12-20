# 架构设计

## Agent 运行时

Agent 采用**事件驱动的消息循环**：

```text
用户输入
  ↓
Agent Loop
  ├── 组装上下文（历史消息 + 工具定义 + 系统提示词）
  ├── 调用 LLM（流式）
  ├── 解析响应
  │     ├── 纯文本 → 发射 TextDelta 事件，回到等待输入
  │     └── 工具调用 → 发射 ToolCallRequested 事件
  │           ├── 等待前端确认（可通过 auto_approve 配置跳过）
  │           ├── 确认后执行工具
  │           ├── 发射 ToolCallResult 事件
  │           ├── 结果回填到消息历史
  │           └── 回到「调用 LLM」（继续循环）
  └── 上下文管理
        ├── Token 计数（防止溢出）
        └── 历史压缩策略（摘要 / 截断）
```

**关键设计决策：**

- **循环控制权**：LLM 决定下一步（继续调工具还是结束），Agent 只负责执行，不做决策
- **工具执行策略**：默认写操作需用户确认，读操作自动执行，可通过配置覆盖
- **上下文窗口**：三层策略——工具输出截断 → 历史消息轮次截断（提前触发 + 保留最近轮次）→ 摘要压缩（LLM 生成真实摘要）
- **并发**：Agent 循环在 tokio 异步任务中运行，前端通过 channel 订阅事件

## Frontend Trait

`robit-agent` 定义 `Frontend` trait 作为前端抽象接口。Agent 不知道前端是 TUI、飞书还是 QQ，只通过 trait 交互。

```rust
#[async_trait]
pub trait Frontend: Send + Sync {
    /// Agent 推送事件给前端（文本、工具调用、错误等）
    async fn on_event(&self, event: AgentEvent) -> Result<()>;

    /// 请求用户确认工具调用（阻塞等待），返回是否批准
    async fn request_tool_confirmation(&self, info: &ToolCallInfo) -> Result<bool>;
}
```

前端通过独立 channel 向 Agent 推送 `FrontendMessage`（`UserInput` / `Cancel` / `CancelTask`；`ConfirmationResponse` 为保留变体——现行实现的工具确认走 `request_tool_confirmation` 的返回值，Agent 收到该消息只 warn），由 `Agent::run(message_rx)` 消费。

**各前端实现：**

| 前端 | 输入方式 | 输出方式 | 确认方式 |
| --- | --- | --- | --- |
| `robit` | 键盘直接输入 | 终端实时渲染（流式） | Y/N 键盘快捷键 |
| `robit-gui` | Tauri IPC 命令 | Tauri 事件推送 → React 渲染（流式） | UI 按钮点击 |
| `robit-chatbot` | 平台消息推送 | 平台 API 发送消息（智能分段） | 内联关键字回复 |
| `robit-qq` | QQ WebSocket 推送 | QQ API 发送消息 | 内联关键字回复 |
| `robit-wechat` | 微信 iLink Bot 长轮询（`getUpdates`，vendored 协议层） | 微信 API 发送消息（CDN 媒体 AES） | 内联关键字回复（原生 typing 状态） |
| `robit-web` | 宿主注入（`WebBridge::send_user_text` / `send_message`，如 HTTP POST） | `WebEvent` JSON broadcast 扇出（SSE/WS 编码由宿主做） | 宿主回填 `WebBridge::resolve_confirm(tool_call_id, approved)` |
| `robit-feishu` | 飞书长连接事件推送（vendored feishu-ws，无需公网地址） | 飞书 API 发送消息（交互卡片 + `PATCH` 原地编辑） | 内联关键字回复（卡片按钮回调为后续，见 [`robit-rfc-feishu-bot-design.md`](robit-rfc-feishu-bot-design.md) §2） |

**TUI 与消息平台的差异处理：**

- 流式输出：TUI/GUI 逐字显示；Bot 平台采用智能分段 + 消息编辑实现近似流式体验；Web 宿主逐帧收 `text_delta`（缓冲策略归前端）
- 思考增量（v0.1.28 起）：模型配置 `thinking = "on"/"off"` 时，robit-ai 走自建 SSE 旁路捕获 `delta.reasoning_content`（async-openai typed 结构装不下该厂商扩展字段，上游政策性拒收，见 `docs/robit-design-thinking-output.md`），以 `ThinkingDelta` / `thinking_delta` 帧送达前端。GUI 渲染为可折叠「思考过程」面板（唯一渲染启用面）；TUI/Bot 忽略。`thinking = "auto"`（默认）走 async-openai 传统路径，行为与旧版一致。思考文本展示性单向：不写回历史、不持久化
- 会话模型：TUI 单进程单会话；GUI 多会话；Bot 平台天然多用户多会话；`robit-web` 单会话一桥，多会话由宿主按会话建桥
- 工具确认：TUI/GUI 同步弹窗；Bot 平台异步内联消息 + 超时机制；Web 走推送/回填握手（`confirm_request` 事件按 `tool_call_id` 登记 responder，responder 被 drop 按拒绝）
  - **并发待批（v0.17 起）**：一个会话可以同时挂多条待批——主智能体自己的一批，加上它在后台跑的子智能体冒泡上来的。四处前端原本都隐含"一个会话 = 一条串行确认流"，因此各自都要改：Web 侧从「单槽」改成按 `tool_call_id` 索引的 map（重复同 id 才顶替旧的）；Bot 侧确认文案带 `[N/M]` 序号与来源（`ToolCallInfo.origin`），裸「确认」保持答复最早一条的旧语义，`确认 2` / `确认 <id前缀>` 可精确寻址；GUI 侧确认加了 60s 超时（此前 responder 失效即永久挂起）并把 `requires_confirm` 改读同一份 `ToolRegistry`；**TUI 侧 `InputMode::Confirmation` 是单格**，第二条到达时会 drop 掉前一条的 `oneshot::Sender`，而该前端把"发送端消失"翻译成拒绝——用户从未看见、从未按键，那次工具调用却被静默判成 `User rejected`。现改为 FIFO 队列（`App::pending_confirms`）并在状态行显示排队条数。四处的判定都必须与 `ToolRegistry::requires_confirmation` 同源，不能各写一份工具名清单。详见 `robit-rfc-subagent.md` §7.1 / §13-18
  - 子智能体的确认冒泡给同一个真人（用户只看到一条确认流），来源标注在 `origin` 上；**`name` 字段不得携带来源信息**——前端按 `name` 查 registry 决定要不要按钮，改名会让确认卡片失效

**Bot 平台分层架构（`robit-chatbot` + `robit-qq` / `robit-wechat` / `robit-feishu`）：**

```txt
robit-qq (平台实现)
  └── 实现 PlatformAdapter trait
        ├── QQ WebSocket 连接
        ├── QQ 消息协议解析
        └── QQ Token 鉴权

robit-wechat (平台实现)
  └── 实现 PlatformAdapter trait
        ├── iLink 长轮询收消息（src/weixin_agent/ 为 vendored weixin-agent）
        ├── HTTP 发消息 + CDN 媒体 AES 解密
        └── 扫码登录 bot_token（.robit/wechat-state.json）

robit-feishu (平台实现)
  └── 实现 PlatformAdapter trait
        ├── 长连接收事件（src/feishu_ws/ 为 vendored feishu-ws 0.1.0，
        │     protobuf 分帧 / 每事件 ACK / 分片重组 / 重连；delta 见其 VENDOR.md，
        │     robit 业务逻辑一律落在 vendored 目录之外）
        ├── 卡片 JSON 2.0 出站（发消息 + PATCH 原地编辑 + 字节双闸门）
        └── tenant_access_token 鉴权（token.rs，内存缓存 + 提前刷新）

robit-chatbot (共享基座)
  └── ChatbotManager<T: PlatformAdapter>
        ├── 多会话管理（chat_id → Agent 映射）
        ├── 会话持久化（SQLite，复用 robit-agent::storage）
        ├── ChatbotFrontend（实现 Frontend trait）
        │     ├── 流式输出缓冲 + 智能分段
        │     └── 进度提示（自动批准模式）
        ├── Confirmer（工具确认协调器）
        │     ├── 内联确认消息
        │     └── 关键字匹配 + 超时
        └── Markdown 处理（pulldown-cmark 解析）
```

详见 [`docs/superpowers/specs/2026-06-18-robit-chatbot-qq-design.md`](docs/superpowers/specs/2026-06-18-robit-chatbot-qq-design.md)。

**Web 桥（`robit-web`，v0.1.26 起）：**

```txt
宿主（axum / actix / … 任意 HTTP 框架）
  ├── WebBridge（宿主接线端子，单会话一桥）
  │     ├── send_user_text / send_message → Agent::run 消息注入
  │     │     （Agent 循环退出后返回 FrontendGone）
  │     ├── subscribe() → broadcast<WebEvent>（SSE/WS 编码由宿主做）
  │     └── resolve_confirm / reject_pending_confirms → 确认回填
  └── WebFrontend（Frontend trait 实现）
        ├── on_event：AgentEvent → WebEvent（官方 JSON schema）→ broadcast 扇出
        └── request_tool_confirmation：推 confirm_request 事件，
              挂起在单槽位 oneshot 上等宿主回填；drop 一律按拒绝
```

crate 零 HTTP 框架依赖；`connected` 等宿主元数据帧由宿主自行序列化后并入流。wire 格式见 [`docs/protocol.md`](protocol.md) 的「Web JSON 协议」。首个消费者：子木 StockAgent 的 `zimu-server`（两工程共同演进产物）。

## 会话管理

会话由 `SessionId`（UUID v4）唯一标识。不同前端采用不同的会话模型：

- **TUI**：单进程单会话
- **GUI**：多会话，每个会话一个 `Agent` 实例（`Arc` 共享 `LlmClient`/`ToolRegistry`/`SkillRegistry`）
- **Bot 平台**（`robit-chatbot`）：每个聊天（群/私聊）一个 `Agent` 实例，由 `ChatbotManager` 按 `chat_id` 路由
- **Web 宿主**（`robit-web`）：每个会话一个 `WebBridge` + 独立 `Agent` 任务，路由（会话 id → 桥）由宿主负责

```rust
pub struct AgentSession {
    pub session_id: SessionId,
    pub history: Vec<ChatCompletionRequestMessage>,
    pub working_dir: PathBuf,
}

pub struct Agent {
    llm_client: Arc<LlmClient>,
    tools: Arc<ToolRegistry>,
    skills: Arc<SkillRegistry>,
    sessions: HashMap<SessionId, AgentSession>,
    default_session_id: SessionId,
    // ...
}
```

> 注：`AgentSession` 与 `Agent::sessions` 为 crate 私有，`Agent::run()` 消费 `self` 并运行单一会话循环。
> 因此多会话前端（GUI、Bot）通过为每个会话 spawn 一个独立 `Agent` 实现隔离（见 `robit-gui`、`robit-chatbot`）。

### 会话持久化（SQLite）

所有前端共用 `robit-agent::storage` 的统一 schema（含版本化迁移）。`sessions` 表新增 `chat_id`（平台聊天标识，GUI/TUI 为 NULL）和 `source`（创建前端：`gui`/`tui`/`qq`/`feishu`）两列，详见 QQ 设计规格 §8。Bot 平台通过 `find_session_by_chat_id()` 恢复会话记录。

## 工具系统

### Tool Trait

每个工具需要向 LLM 描述自己的能力，同时能被 Agent 调用执行：

```rust
#[async_trait]
pub trait Tool: Send + Sync {
    /// 工具名称，LLM 通过这个名字调用
    fn name(&self) -> &str;

    /// 工具描述，随 function calling 的 `tools` 请求参数传给 LLM
    fn description(&self) -> &str;

    /// 工具的参数 JSON Schema，LLM 根据这个生成参数
    fn parameters_schema(&self) -> serde_json::Value;

    /// 是否需要用户确认才执行
    fn requires_confirmation(&self) -> bool;

    /// 执行工具，返回结果给 LLM
    async fn execute(&self, args: serde_json::Value, ctx: &ToolContext) -> Result<ToolResult>;
}
```

### ToolContext

工具运行时所需的环境：

```rust
pub struct ToolContext {
    pub working_dir: PathBuf,       // 当前工作目录
    pub session_id: SessionId,      // 当前会话
    pub frontend: Arc<dyn Frontend>, // 用于需要和用户交互的工具
}
```

### ToolResult

返回给 LLM 的结果：

```rust
pub struct ToolResult {
    pub content: String,            // 文本结果，LLM 会读取
    pub is_error: bool,             // 是否是错误（LLM 可以看到错误并重试）
    pub metadata: Option<serde_json::Value>, // 附加信息（如图片 base64）
}
```

### ToolRegistry

工具注册表，Agent 通过它查找和管理工具：

```rust
pub struct ToolRegistry {
    tools: HashMap<String, Box<dyn Tool>>,
}

impl ToolRegistry {
    pub fn register(&mut self, tool: impl Tool + 'static) { ... }

    /// 注册已装箱的工具（宿主装配持有的 Box<dyn Tool> 用这个；
    /// bootstrap_with 的 extra_tools 内部即走此入口）
    pub fn register_boxed(&mut self, tool: Box<dyn Tool>) { ... }

    /// 生成所有工具的 schema，注入到 LLM 请求中
    pub fn tool_schemas(&self) -> Vec<serde_json::Value> { ... }

    /// 根据名称查找并执行工具
    pub async fn execute(
        &self,
        name: &str,
        args: serde_json::Value,
        ctx: &ToolContext,
    ) -> Result<ToolResult> { ... }
}
```

### 宿主工具错误处理（与 anyhow 互操作）

宿主（外部 crate）实现 `Tool::execute` 时，内部调用常用 `anyhow::Result`；但 `execute` 的错误类型是 robit 的 `AgentError`，宿主既不该也无法为它实现 `From`（孤儿规则）。robit 侧提供了官方转换，宿主不再需要自写 `store_try!` 之类的宏：

- **`impl From<anyhow::Error> for AgentError`**（`AgentError::External` 变体）：宿主工具内可直接 `?`——错误经 `ToolRegistry::execute` 兜底转换为 `ToolResult::error("Tool execution error: …")`，模型可见完整错误链；
- **`impl From<anyhow::Error> for ToolResult`**：把 `anyhow` 错误（含 `{:#}` 展开的整条 cause 链）直接转为错误 `ToolResult`，适合 `map_err` 后手动构造结果的场景。

```rust
async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolResult> {
    // 直接 ? ：anyhow 错误自动转 AgentError::External
    let holdings = self.store.portfolio().await?;
    Ok(ToolResult::success(serde_json::to_string(&holdings)?))
}
```

**推荐模式**：错误信息对模型有转发价值（如"行情 sidecar 不可达，请稍后重试"）时用 `?` 直接传播；错误细节不该喂给模型（如 SQL 报错原文，避免泄露内部结构）时，宿主应自行 `tracing::error!` 记录细节并返回脱敏文案的 `ToolResult::error(…)`——`?` 与手工构造可以按调用点混用。

### 工具参数定义

#### `read` — 读取文件

```json5
// 参数
{
  "file_path": "src/main.rs",  // 必填，相对或绝对路径
  "offset": 0,                 // 可选，起始行号
  "limit": 200                 // 可选，读取行数上限
}
// 结果：文件内容（带行号），图片返回 base64
```

#### `read_image` — 识图工具

仅当主模型不支持图片输入（`supports_images = false`）且配置了顶层 `default_vision_model` 时注册。

```json5
// 参数
{
  "file_path": "screenshot.png",       // 必填，图片路径（PNG/JPEG/GIF/WebP）
  "prompt": "提取图中所有文字"           // 可选，识别指令；缺省为"详细描述图片内容"
}
// 结果：视觉模型生成的文本描述（图片经 max_image_dimension 压缩后发送）
```

#### `bash` — 执行命令

```json5
// 参数
{
  "command": "cargo build",    // 必填
  "timeout": 120000,           // 可选，超时（ms），默认 120s
  "working_dir": null          // 可选，覆盖工作目录（默认为项目根目录）
}
// 结果：stdout + stderr，退出码
```

#### `edit` — 精确编辑

```json5
// 参数
{
  "file_path": "src/lib.rs",   // 必填
  "edits": [                   // 必填，支持多处并行编辑
    {
      "old_string": "fn old()",
      "new_string": "fn new()"
    }
  ]
}
// 结果：成功/失败，修改的行数
```

**匹配策略**：`old_string` 必须在文件中**唯一匹配**，否则报错。MVP 阶段不支持 `replace_all`。

#### `write` — 写入文件

```json5
// 参数
{
  "file_path": "src/new.rs",   // 必填
  "content": "..."             // 必填，完整文件内容
}
// 结果：成功/失败，写入字节数
```

#### `grep` / `find` / `ls` — 搜索与浏览

```json5
// grep 参数
{ "pattern": "fn execute", "path": "src/", "output_mode": "content" }

// find 参数
{ "pattern": "*.rs", "path": "src/" }

// ls 参数
{ "path": "src/" }
```

### 异步工具执行

长耗时工具（如 `generate_image`、未来的视频生成/语音合成）通过异步机制避免阻塞 Agent 主循环。设计要点是工具**运行时自适应**决定是否异步——同一工具不同 provider/参数可走不同路径。

**决策方**：工具在 `execute` 内部自行决定。例如 `generate_image` 依据 provider 协议：OpenAI 协议几秒返回可同步，DashScope async 模式耗时 30-60s 应异步。`Tool::supports_async()`（默认 `false`）仅作能力声明供前端 UI 提示，不改变运行时决策。

**核心组件**：

- `AsyncTaskRunner`（`ToolContext.async_runner`）：工具调 `submit(.., work, cancel_token)` 提交后台 task，立即返回 `task_id`，并返回 `ToolResult::pending(content, task_id)` 占位。后台完成/取消时经 `done` channel 通知 Agent。
- `TaskRegistry`（`ToolContext.task_registry`）：跟踪任务状态（pending/completed/failed/cancelled）+ 结果摘要，供 `query_task` 工具查询。`Arc` 克隆进每个 `ToolContext`，故 `ToolRegistry` 跨 Agent 共享时仍按 Agent 隔离。
- `CancellationToken`（`ToolContext.cancel_token`）：per-call 令牌。`submit` 内 `select!` 优先取消分支，drop work future（HTTP 请求取消安全）。

**Agent 主循环**：`run()` 用 `tokio::select!` 同时监听用户消息（`message_rx`）与任务完成（`done_rx`）。turn 进行中 `done` 入队、turn 间处理；空闲时任务完成可直接唤醒 Agent。

**结果回灌**：不修改原占位 tool message（LLM 可能已基于它回应），而是**追加一条 user 通知消息**到历史，随后 `run_agent_loop` 唤醒 LLM。图片结果以 multimodal user message 注入（与同步工具一致）。

**取消**：`FrontendMessage::Cancel`（全部）/ `CancelTask { task_id }`（指定）；Agent `Drop` 时取消所有未完成任务（防会话过期后僵尸任务）。

### 安全确认机制

确认机制和 Frontend trait 联动：

```txt
Agent 收到 LLM 的 tool_call
  ↓
检查 tool.requires_confirmation()
  ├── false → 直接执行，返回结果
  └── true  → 检查 auto_approve 配置
              ├── auto_approve = true → 直接执行，跳过确认
              └── auto_approve = false → 调用 frontend.request_tool_confirmation(tool_call)
                              ├── 用户同意 → 执行
                              └── 用户拒绝 → 返回 ToolResult { is_error: true, content: "用户拒绝执行" }
                                              （LLM 可以看到拒绝原因，调整策略）
```

**auto_approve 配置优先级**：

1. 命令行参数 `--auto-approve`（最高优先级）
2. `config.toml` 中的 `[app] auto_approve` 配置
3. 默认 `false`（需要确认）

### 工具启用策略

通过 `config.toml` 中的 `enabled_tools` 属性配置：

```toml
[app]
enabled_tools = ["read", "bash", "edit", "write", "grep", "find", "ls"]
```

**规则（工具分两类）：**

- **系统工具**：`read`、`load_skill`、`search_history`、`query_task`、记忆工具（`memorize` / `recall` / `forget` / `list_memories`）与计划任务工具（`schedule_create` / `schedule_edit` / `schedule_list` / `schedule_view`）。始终注册、不受 `enabled_tools` / 白名单控制——它们是 Agent 自身机制（文件读取、技能加载、会话历史检索、异步任务可见性）的一部分。记忆工具属系统工具但另受 `memory_mode = "tools"` 约束，非该模式时不注册；计划任务工具另受 `[app.schedule] enabled` 约束（默认关闭），设计见 [`robit-rfc-scheduled-tasks.md`](robit-rfc-scheduled-tasks.md)
- **通用工具**：`bash`、`write`、`edit`、`ls`、`find`、`grep`、`generate_image`、`read_image`。不配置 `enabled_tools` 时全部注册；配置后仅注册列表中列出的
- **`read_image`**：属通用工具，且仅当主模型 `supports_images = false` 且顶层 `default_vision_model`（指向普通 `providers` 中的多模态模型）已配置并解析成功时才可注册。主模型支持图片时 `read` 已直接注入图片，`read_image` 不注册（`default_vision_model` 被忽略并打 info 日志）

宿主也可以在代码侧传入白名单（语义同上、优先级高于 `enabled_tools` 配置），见 [Bootstrap 模块](#bootstrap-模块)的 `create_tools_from_config_with` / `BootstrapOptions`。

### 记忆机制（memory_mode）

`[app] memory_mode` 控制长期记忆机制，默认 `file`：

- `tools`：注册 SQLite 记忆工具（`memorize` / `recall` / `forget` / `list_memories`），数据存于 `robit.db` 的 `memories` 表。
- `file`（默认）：文件记忆机制。记忆文件存于记忆目录（`.robit/memory/`，`global_storage` 时 `~/.robit/memory/`）：主记忆文件 `memory.md` 与每日记忆文件 `memory-YYYY-MM-DD.md` 均由 Agent 通过 `write` / `edit` 工具按系统提示词指引维护；系统提示词中注入机制说明，`memory.md` 内容（上限 16KB，超限截断）自动拼入系统提示词。会话中途修改 `memory.md` 不热刷新，重启或新会话生效。
- `off`：不启用任何记忆机制。

Bot 平台（QQ 多会话）下所有聊天共享同一份 `memory.md`，不做按用户隔离。并发写入说明：Bot 平台多个聊天的 Agent 并发维护同一份 `memory.md`，`write` 为整文件覆盖（后写覆盖先写，存在丢失更新窗口），`edit` 在他人已修改时会因精确匹配失败而安全报错；MVP 不做文件锁。

## Bootstrap 模块

为避免各前端（`robit-tui`、`robit-gui`、`robit-chatbot`、外部宿主）重复实现技能和工具加载逻辑，`robit-agent` 提供 `bootstrap` 模块统一处理启动流程。

### 核心功能

`bootstrap` 模块提供以下功能：

| 函数 | 说明 |
| ---- | ---- |
| `bootstrap(config, working_dir, base_tool_names)` | 一站式启动：加载技能 → 过滤启用技能 → 创建 `SkillRegistry` → 创建 `ToolRegistry` → 返回 `BootstrapResult` |
| `bootstrap_with(config, working_dir, base_tool_names, options)` | `bootstrap` 的宿主组合形态：接受 `BootstrapOptions`（追加领域工具、标准工具白名单、额外技能目录），`BootstrapOptions::new()` 时与 `bootstrap` 等价 |
| `load_all_skills(working_dir)` | 从全局 `~/.robit/skills/` 和项目 `{working_dir}/.robit/skills/` 加载技能 |
| `load_all_skills_with(working_dir, extra_skill_dirs)` | 同上，额外接受宿主自定义技能目录（在标准目录之后加载、按名覆盖，优先级最高） |
| `load_skills_from_dirs(dirs)` | 按目录列表加载技能的通用形式（后者覆盖前者同名技能），`load_skills` 的推广 |
| `filter_skills_by_config(skills, config)` | 根据 `config.app.enabled_skills` 过滤技能列表 |
| `create_tools_from_config(config, skill_registry)` | 从配置创建完整 `ToolRegistry`，包含所有标准工具 |
| `create_tools_from_config_with(config, skill_registry, standard_tools)` | 同上，但可用显式白名单覆盖 `config.app.enabled_tools`（宿主选取部分标准工具的程序化入口） |
| `log_skill_errors(errors)` | 记录技能加载警告（非致命错误） |

### BootstrapOptions（宿主组合形态）

server 类宿主（如子木 StockAgent）常见诉求：保留 skill 加载与部分通用工具（如 `read`），排除危险工具（如 `bash`），再追加领域工具——过去只能在宿主侧复刻 bootstrap 编排。`BootstrapOptions` 让这类组合一步到位：

```rust
use robit_agent::{bootstrap_with, BootstrapOptions};

let result = bootstrap_with(
    &config,
    &working_dir,
    &["read", "load_skill", "get_quote"],
    BootstrapOptions::new()
        // 技能随仓库走：仓库根 skills/ 目录（按名覆盖全局/项目同名技能）
        .with_extra_skill_dirs([repo_root.join("skills")])
        // 通用工具白名单：server 宿主排除 bash 等通用工具（覆盖 config 的
        // enabled_tools；系统工具 read/load_skill/search_history/query_task
        // 及记忆工具不受白名单控制，始终按自身规则注册）
        .with_standard_tools(["read", "load_skill"])
        // 领域工具追加注册（注册在标准工具之后，可按名覆盖标准工具）
        .with_extra_tools(vec![Box::new(GetQuoteTool) as Box<dyn Tool>]),
);
```

要点：

- `extra_skill_dirs`：技能作为产品资产随仓库版本化的官方入口，宿主不再需要自写 loader；
- `standard_tools`：白名单语义与 `config.app.enabled_tools` 一致但优先级更高，只控制**通用工具**（`bash`/`write`/`edit`/`ls`/`find`/`grep`/`generate_image`/`read_image`）；**系统工具**（`read`/`load_skill`/`search_history`/`query_task`、记忆工具与 `schedule_*` 工具）始终注册，不受白名单影响，记忆工具仍由 `memory_mode = "tools"` 决定、`schedule_*` 仍由 `[app.schedule] enabled` 决定；
- `extra_tools`：领域工具名会自动并入 `SkillRegistry` 校验 `tools_required` 的可用工具清单（与 `base_tool_names` 合并），声明了领域工具依赖的技能不会误报 warning。

### BootstrapResult

`bootstrap()` 返回包含所有必要组件的结构：

```rust
pub struct BootstrapResult {
    pub skill_registry: Arc<SkillRegistry>,
    pub tool_registry: Arc<ToolRegistry>,
    pub total_skills_loaded: usize,
    pub skill_load_errors: Vec<SkillLoadError>,
}
```

### 前端使用示例

各前端不再需要手动加载技能和创建工具：

```rust
// 旧方式（约 40 行重复代码）
let global_skills_dir = dirs::home_dir().map(|h| h.join(".robit/skills"));
let project_skills_dir = Some(working_dir.join(".robit/skills"));
let (skills, errors) = load_skills(global_skills_dir, project_skills_dir);
log_skill_errors(&errors);
let enabled_skills = config.app.as_ref().and_then(|a| a.enabled_skills.as_ref());
let filtered_skills = filter_skills_by_config(skills, config);
let skill_registry = Arc::new(SkillRegistry::new(filtered_skills, &base_tools));
let mut tools = ToolRegistry::new();
tools.register(ReadTool::new(max_lines, max_bytes));
tools.register(BashTool::new(max_bytes));
// ... 更多工具注册

// 新方式（约 5 行）
use robit_agent::{bootstrap, log_skill_errors};
let base_tool_names = ["read", "bash", "write", "edit"];
let bootstrap_result = bootstrap(&config, &working_dir, &base_tool_names);
log_skill_errors(&bootstrap_result.skill_load_errors);
let skill_registry = bootstrap_result.skill_registry;
let tool_registry = bootstrap_result.tool_registry;
```

### 包含的标准工具

`create_tools_from_config()` 自动注册以下工具：

- `read` - 读取文件（带输出截断）
- `read_image` - 识图工具（主模型不支持图片时，经 `default_vision_model` 指定的多模态模型识别图片并返回文本描述）
- `bash` - 执行 Shell 命令
- `write` - 创建/覆盖文件
- `edit` - 精确编辑
- `load_skill` - 动态加载技能
- `ls` - 列出目录
- `find` - 查找文件
- `grep` - 搜索内容

所有工具参数从 `config.app.context` 配置读取。

## 技能系统

技能是**预定义的提示词模板**，以目录为单位组织，每个技能目录下包含一个 `SKILL.md` 文件（YAML frontmatter + Markdown body）。系统在启动时加载技能，按需注入到 Agent 的系统提示词中。

### 技能目录结构

每个技能是一个独立目录，内含 `SKILL.md` 作为主定义文件：

```text
~/.robit/skills/
  ├── code-review/
  │   └── SKILL.md
  ├── refactor/
  │   └── SKILL.md
  └── custom-skill/
      ├── SKILL.md
      └── reference.md   (可选，辅助文件)
```

`SKILL.md` 采用 YAML frontmatter + Markdown body 结构：

```markdown
---
name: code-review
description: 审查代码变更，关注正确性、性能和安全性
version: 1.0.0
triggers:
  - /review
  - /代码审查
tools_required:
  - bash
  - read
  - grep
enabled: true
---

# 代码审查技能

请按以下步骤审查代码变更：

## 步骤

1. 运行 `git diff` 查看当前变更
2. 逐文件分析变更内容
3. 对每个文件给出以下维度的评价：
   - **正确性**：逻辑是否正确，边界条件是否处理
   - **性能**：是否存在性能隐患
   - **安全性**：是否引入安全风险
   - **可维护性**：代码是否清晰易懂
4. 给出整体评价和改进建议

## 输出格式

使用结构化输出，每个文件单独评审，最后给出总结。
```

### Frontmatter 字段定义

| 字段 | 类型 | 必填 | 说明 |
| ---- | ------ | ---- | ---- |
| `name` | `string` | 是 | 技能唯一标识符，用于内部引用 |
| `description` | `string` | 是 | 技能描述，展示给用户和 Agent |
| `version` | `string` | 否 | 语义版本号 |
| `triggers` | `string[]` | 否 | 触发命令列表（如 `/review`），为空则仅通过系统提示词注入 |
| `tools_required` | `string[]` | 否 | 该技能依赖的工具列表，用于检查工具可用性 |
| `enabled` | `bool` | 否 | 是否启用，默认 `true` |

### 技能加载优先级

```txt
~/.robit/skills/          ← 全局技能（低优先级）
cwd/.robit/skills/        ← 项目技能（高优先级，同名覆盖全局）
```

每个子目录为一个技能，目录内必须有 `SKILL.md`。项目技能同名覆盖全局技能。

### 技能注入时机

- **Agent 启动时**：将所有 `enabled: true` 的技能描述注入系统提示词，让 LLM 知晓可用技能
- **用户触发时**：当用户输入匹配 `triggers` 中的命令时，将对应技能的完整 Markdown body 作为系统消息注入当前对话

## 提示词系统

### 提示词组成

系统提示词由多个模块动态组装：

```txt
┌─────────────────────────────────────┐
│  1. Agent 提示词（身份与工作方式）    │  ← AGENTS.md（用户可自定义）
├─────────────────────────────────────┤
│  2. 技能清单（Available Skills）     │  ← 根据启用的技能动态注入
├─────────────────────────────────────┤
│  3. 环境信息（Environment Info）     │  ← 运行时注入（OS、cwd、时间等）
└─────────────────────────────────────┘
```

工具清单**不写进系统提示词**，而是通过 OpenAI function calling 的 `tools` 请求参数
（含每个工具的 name/description/参数 JSON Schema）下发给 LLM，避免与 `tools`
参数重复、节省每轮上下文 Token。仅当模型配置 `supports_tools = true`（默认）
时才携带该参数；不支持 function calling 的模型需显式配置 `supports_tools = false`。

### 内置默认提示词（精简版）

```txt
你是 Robit，一个 AI 编程代理。

## 工作方式
- 直接执行任务，不要解释计划
- 不确定时先读取代码，再行动
- 修改文件优先用 edit，创建文件用 write
- 遵循项目现有代码风格

## 环境
- 操作系统：{os}
- 工作目录：{cwd}
- 当前日期：{date}
```

**动态替换**：`{os}`、`{cwd}`、`{date}` 在运行时注入实际值。

### 工具 Schema Description

每个工具的 `description` 字段传给 LLM API，保持简短：

| 工具 | Description |
| ---- | ----------- |
| `read` | 读取文件内容。支持文本和图片。大文件可用 offset/limit 分段读取。 |
| `bash` | 执行 Shell 命令。避免 cd，使用绝对路径。 |
| `edit` | 精确修改文件。old_string 必须唯一匹配。支持多处并行修改。 |
| `write` | 创建或完全覆盖文件。修改现有文件优先用 edit。 |
| `grep` | 搜索文件内容。返回匹配行或文件路径。 |
| `find` | 按文件名模式查找文件。 |
| `ls` | 列出目录内容。 |

### 自定义提示词

提示词分为两部分：
1. **Agent 提示词（用户可自定义）**：定义角色、工作方式等
2. **系统提示词（内置固定）**：包含 Skills、Environment 等，自动追加（工具清单不在其中，经 `tools` 请求参数下发）

用户可通过以下文件自定义 Agent 提示词：

```txt
# 优先级顺序（高→低）：
{cwd}/.robit/prompts/AGENTS.md    ← 项目本地（最高优先级）
{cwd}/.robit/prompts/agent.md     ← 项目本地旧名（兼容）
~/.robit/prompts/AGENTS.md        ← 全局配置
~/.robit/prompts/agent.md         ← 全局旧名（兼容）
```

- **存在**：读取用户自定义 AGENTS.md，自动追加系统内置提示词
- **不存在**：使用内置默认提示词（`crates/robit-agent/prompts/default.md`）+ 系统内置提示词

**内置提示词清单**（`crates/robit-agent/prompts/`，一律 `include_str!` 编译期内嵌，随 crate 发布，**不经文件系统读取**，因此工作目录缺这些文件不影响运行）：

| 文件 | 用途 | 可否被用户覆盖 |
| --- | --- | --- |
| `default.md` | 无 `AGENTS.md` 时的默认真人格 | 是（`AGENTS.md` / `system_prompt` / `system_prompt_file` 三级覆盖） |
| `system.md` | 系统内置段（技能清单等），始终追加 | **否** |
| `memory.md` | 文件记忆的机制说明模板（占位符 `{memory_dir}` / `{date}`） | **否** |
| `subagent.md` | **子智能体自己的 system prompt**（身份 + 能力边界） | **否**（D5：子的人格面固化，且绕过 `AGENTS.md` 与宿主人格） |
| `subagent-delegation.md` | 追加到**主智能体**系统提示词的 Subagents 纪律段 | **否** |

> 后两个文件的内容**逐字节**进入提示词，所以里面不许写注释或说明文字。`subagent-delegation.md` 的首行（`## Subagents (子智能体)`）兼作 `Agent::with_subagent` 的去重锚点——锚点由常量首行推导，不另写副本；改标题不会失配，但把首行改成空行会。

**命名迁移（兼容旧版）**：该文件原名 `agent.md`，现改名为 `AGENTS.md`。查找按**目录作用域**逐个尝试两个名字——
项目本地目录先于全局目录，同一目录内 `AGENTS.md` 先于 `agent.md`。因此只有旧名的安装行为完全不变，
且旧名不会因为新名出现在全局目录而被悄悄覆盖；读到旧名时记一条 `INFO` 日志提示改名。
大小写不敏感的文件系统（Windows、macOS 默认卷）上两个名字指向同一个文件，迁移只是重命名，无需改配置。

提示词结构：

```txt
[Agent 提示词]   ← 用户可自定义（AGENTS.md）
    ↓
[系统提示词]     ← 内置固定，自动追加（system.md）
  ├── Available Skills
  └── Environment

工具清单经 function calling 的 `tools` 请求参数下发，不占用系统提示词
```

### 技能注入格式

技能触发时，追加到系统提示词末尾：

```txt
## 技能：{skill.name}

{skill.description}

{skill.content}
```

## TUI 交互设计

### 整体布局

```txt
┌──────────────────────────────────────────────────┐
│  ● robit v0.1.0  │  deepseek/deepseek-chat       │  ← 状态栏（顶部）
├──────────────────────────────────────────────────┤
│                                                    │
│  用户：帮我看看 src/main.rs 有什么问题             │
│                                                    │
│  Robit：                                           │  ← 对话区域
│  让我先看一下这个文件。                             │     （可滚动）
│                                                    │
│  ┌─ 🔧 read ─────────────────────────────────┐    │
│  │ src/main.rs                                │    │  ← 工具调用卡片
│  └────────────────────────────────────────────┘    │
│                                                    │
│  这个文件有几个问题：                               │
│  1. 第 15 行的变量未使用                            │
│  2. 第 23 行缺少错误处理                            │
│                                                    │
│  ┌─ ✏️ edit ─────────────────────────────────┐    │
│  │ src/main.rs                                │    │
│  │ [Y] 允许 / [N] 拒绝                         │    │  ← 确认交互
│  └────────────────────────────────────────────┘    │
│                                                    │
├──────────────────────────────────────────────────┤
│  > 帮我修复这些问题                          [Tab] │  ← 输入区域
└──────────────────────────────────────────────────┘
```

### 状态栏（顶部）

一行，显示关键运行信息：

```txt
● robit v0.1.0  │  deepseek/deepseek-chat  │  工具: 4/7  │  tokens: 2048/65536
```

| 信息 | 说明 |
| ---- | ---- |
| 版本号 | `robit v0.1.0` |
| 当前模型 | `deepseek/deepseek-chat` |
| 工具启用数 | `4/7`（已启用/总数） |
| Token 使用量 | `2048/65536`（已用/上限） |

### 对话区域（主体）

- **流式显示**：LLM 响应逐字输出，光标跟随
- **可滚动**：历史对话可以上下滚动查看
- **Markdown 渲染**：MVP 极简版，仅处理代码块语法高亮和粗体/斜体，其余原样显示
- **工具调用卡片**：内嵌在对话流中，视觉区分

技术实现：`pulldown-cmark`（Markdown 解析）+ `syntect`（代码高亮）。

### 工具调用卡片

工具执行时，在对话流中插入卡片：

```txt
┌─ 🔧 bash ──────────────────────────────────────────┐
│ $ cargo build                                       │
│                                                     │
│ Compiling robit-ai v0.1.0                           │
│ Compiling robit-agent v0.1.0                        │
│ Finished `dev` profile [unoptimized] target(s)      │
│                                                     │
│ ✓ 完成 (3.2s)                                       │
└─────────────────────────────────────────────────────┘
```

卡片状态：

| 状态 | 显示 |
| ---- | ---- |
| 执行中 | `⏳ 执行中...` + 旋转动画 |
| 成功 | `✓ 完成 (耗时)` |
| 失败 | `✗ 失败 (错误信息)` |
| 等待确认 | `[Y] 允许 / [N] 拒绝` |

### 输入区域（底部）

```txt
> 输入内容                                    [Enter 发送 / Tab 多行]
```

| 特性 | 说明 |
| ---- | ---- |
| 单行模式 | 默认，Enter 直接发送 |
| 多行模式 | Tab 切换，支持换行输入 |
| 历史记录 | 上/下箭头浏览历史输入 |
| 取消操作 | `Ctrl+C` 取消当前 Agent 操作，不退出程序 |
| 退出 | `Ctrl+D` 或输入 `/exit` 退出 |

### 交互流程

```txt
用户输入 → Agent 接收
  ↓
Agent 调用 LLM（流式）
  ↓
逐字显示文本到对话区域
  ↓
LLM 返回工具调用
  ↓
显示工具调用卡片
  ├── 不需要确认 → 自动执行，卡片显示执行状态
  └── 需要确认 → 卡片显示 [Y/N]，等待用户按键
       ├── Y → 执行，更新卡片状态
       └── N → 卡片标记"已拒绝"，结果反馈给 LLM
  ↓
工具结果回填，LLM 继续循环
  ↓
LLM 返回最终文本 → 显示到对话区域
  ↓
TurnComplete → 输入区域恢复可用
```

### 斜杠命令

用户在输入区域输入 `/` 开头的命令，由前端直接处理，不经过 LLM：

| 命令 | 说明 |
| ---- | ---- |
| `/exit` | 退出程序 |
| `/clear` | 清空对话历史 |
| `/context [summary\|detail\|json]` | 显示当前上下文自省报告（用量、窗口占比、结构分解、Top-N 归因、压缩状态） |
| `/model <provider/model>` | 切换模型 |
| `/tools` | 显示已启用的工具列表 |
| `/skills` | 显示可用技能列表 |

技能定义的 `triggers` 也以斜杠命令触发，由 Agent 处理（注入技能内容后交给 LLM）。

### 命令的三条处理范式

内建命令优先于技能 `triggers`（`/context` 与同名 trigger 冲突时命令胜出）。仓库按「命令要不要改会话状态」分三条链路：

| 范式 | 适用 | 数据从哪来 | 例子 |
| ---- | ---- | ---------- | ---- |
| **P1 宿主本地处理** | 只读自省类 | agent crate 交给前端的共享句柄（`Arc<SkillRegistry>`、`ContextWatcher`） | `/model`、`/tools`、`/skills`、`/context`、Bot 的 `/help` `/list` `/schedule` |
| **P2 发信号即回** | 控制类，不等执行结果 | `TurnCancel` 共享句柄（回合取消）/ `message_rx`（后台任务取消） | Bot 的 `/stop`、`/cancel` |
| **P3 Agent 循环内兜底拦截** | 必须改会话状态，或宿主可能把原样文本转发进来 | Agent 内部 | `/exit`、`/clear`、`/context`（兜底） |

**不存在「发给 Agent 然后等回执」的范式**：`message_rx` 只在 `run()` 的顶层 `select!` 读取，`run_turn().await` 期间完全不读，等待回执等于无期限排队（详见 [`robit-rfc-context-command.md`](robit-rfc-context-command.md) §5.4–§5.5）。

### 回合取消

「停止当前执行」同样走**共享句柄**而非消息通道：`Agent::turn_cancel()` 返回 `TurnCancel`（`robit-agent::cancel`），宿主随时 `cancel()` 即可中断进行中的回合，不排队、不等回合跑完。

- **检查点**：① step 边界（不再发起下一次 LLM 调用、不再执行下一批工具）；② 逐 chunk（一次原子读）。不对 `stream.next()` 做 `select!`——reqwest SSE 非严格 cancel-safe，被 select 掉一次可能丢帧。
- **归档语义**：已流出正文保留入 `history`（界面与模型看到的一致）；**未执行的 tool_calls 一律丢弃**——assistant 带 tool_calls 而无配对 tool 结果会被服务商判为非法请求，会话从此卡死。
- **可反复使用**：`cancel()` 先取消旧 token 再装填新的，因此空闲时误按不会把会话永久打死（`CancellationToken` 被 drop 不会自我取消，顺序写反就退化成本来要修的空操作）。
- **边界**：不杀正在执行的同步工具进程。`ToolContext::cancel_token` 目前无工具轮询、`bash` 无 kill 路径，取消落在一批工具执行中时该批会跑完才停。
- 接线：TUI `Ctrl+D`、GUI 输入区停止按钮、Bot `/stop`。`FrontendMessage::Cancel` 的原有语义（取消 async 后台任务）保持不变，两者并行触发。

### Bot 终止请求（Ctrl+C / SIGTERM）

Bot 宿主不能用 `tokio::signal::ctrl_c()` 一条通道了事：它依赖 Windows 的 **console control event**，只在真实控制台里存在。在 ConPTY / xterm.js 类内嵌终端（VS Code 集成终端、各类 GUI 的终端面板）里，Ctrl+C 被终端编码成**字节 `0x03` (ETX)** 写进 pty 输入流，不产生 control event——而 bot 的 run 路径不读 stdin，于是那个字节无人消费，表现为「按 Ctrl+C 毫无反应、进程也还活着、日志里一条关闭痕迹都没有」。

统一入口：`robit_chatbot::spawn_shutdown_watch(token)`，同时监听

| 来源 | 适用场景 |
|---|---|
| console control event（`ctrl_c`） | 真实控制台：Windows Terminal、cmd、SSH 交互 |
| stdin 字节 `0x03` / `0x1c` | 伪终端：VS Code、GUI 内嵌面板、tmux |
| `SIGTERM`（仅 Unix） | systemd / `docker stop` / `kill` |

两级语义：第一次请求 `cancel()` token 走优雅收尾，第二次 `std::process::exit(1)` 强退。**EOF 不等于终止请求**——stdin 常被重定向到 `NUL` / `/dev/null`（服务化、CI），误判会让 bot 启动瞬间自杀。

**字节通道必须跑在独立 OS 线程上，不能用 `tokio::io::stdin()`**：后者把读派进 runtime 的 blocking 线程池，而阻塞在 `ReadFile` 上的线程无法被 `abort()` 取消。后果极隐蔽——优雅收尾全部跑完、日志打到最后一行、锁也释放了，async main 正常返回，然后 `Runtime::drop` 按文档「waits forever」无限等待，进程就是不退。改用 `std::thread`（detach）后它不是 runtime task，drop 不等它，进程返回时由 OS 终止。可复现判据：`crates/robit-chatbot/examples/shutdown_probe.rs` + `probe_harness.ps1` 的三模式对照（OS 线程 EXITED / 不起监听 EXITED / `--tokio-stdin` HUNG）。

**字节信号必须用 mpsc，不能用 `CancellationToken`**：后者电平触发且永不复位，第一次命中后监听循环下一轮会立刻再命中同一信号，被误判为「第二次请求」而直接强退——优雅收尾走不到。该缺陷只在伪终端字节通道上发作（真实控制台的 `ctrl_c()` 每轮重建 future、等新事件），所以独立 PowerShell 里测不出来。判据：`examples/intr_harness.ps1`（按一次应 exit 0，收尾期间按第二次应 exit 1）。

**来源可诊断**：日志里 `source=ctrl_c_event|stdin_byte|sigterm` 标明命中通道。排查「按了没反应」时先看这一项；也可在目标终端里跑 `cargo run -p robit-chatbot --example intr_probe` 按一次 Ctrl+C 直接看输出。若什么都不打印且进程不退，说明终端宿主没把按键转发进来（如 GUI 把 Ctrl+C 当「复制」），属宿主侧行为。

配套的退出保证（缺一不可，否则仍会退不掉）：

- 出站 HTTP 一律带超时（QQ API 总超时 30s；媒体下载用 `read_timeout` 而非总超时，避免误杀大文件慢速下载）。原因：`handle_message` 在主循环 `select!` 的**臂内部**被 await，卡住即整个循环不再轮询 `shutdown` 分支。
- `drain_agents` 三级升级：等宽限 → `turn_cancel.cancel()` 中止回合 → `JoinHandle::abort()` 硬停。**不能**在可被丢弃的 future 里 await JoinHandle——超时后 future 被 drop、Handle 随之被 drop，那只是脱钩，任务继续跑；而 tokio 文档明确 Runtime drop「blocks until all spawned work has been stopped … waits forever」。

### `/context` 自省报告

上下文数据（`session.history`、API 校准锚、`ContextManager` 阈值、模型窗口）只有 Agent 同时握有，因此报告的**唯一产出点是 `robit-agent` 的 `ContextManager::build_report()`**，**唯一渲染实现是 `ContextReport::render()`**，前端只读不调度——避免 TUI/GUI/Bot 三处各写一套算法与文案。

- **口径同源**：报告主数 `usage.prompt_tokens` 直接复用 `estimate_context_tokens()`，与 `maybe_truncate()` 的触发判断是同一个数；分桶之和恒等于 `estimate_messages_tokens()`（残差由 `structure_overhead` 吸收）。
- **三个分母同时给出**：`context_window`（直觉占比）/ `available_tokens`（输入硬上限）/ `truncation_threshold`（真正的告警线，默认窗口的 70%）。
- **新鲜度**：Agent 在每步 LLM 调用后（校准更新、图片降级之后）刷新快照，故 `/context` 显示的永远是最近一次真实请求的上下文形态。
- **估算可信度显式化**：有 API 锚时标注「校准值」，无锚时标注「≈ 估算值（含 1.3× 安全系数）」——启发式数字是**保守上界**而非账单值。

### 对话历史持久化

TUI 不持久化，每次启动是新对话。GUI 与 Bot 平台通过 SQLite 持久化会话元数据与消息（`robit-agent::storage`，schema 版本化，当前 v2）：

- DB 路径：`cwd/.robit/memory/robit.db`（默认）或 `~/.robit/memory/robit.db`（`global_storage = true`）
- 同目录（`.robit/memory/`）在 `memory_mode = "file"` 时存放记忆文件：`memory.md`（主记忆，注入系统提示词）与 `memory-YYYY-MM-DD.md`（每日记忆）
- GUI 重开会话时会重新读取 DB 消息用于显示；Bot 平台重启后按 `chat_id` 恢复会话记录
- 注：当前 MVP 不会把 DB 历史注入回 Agent 的内存 `history`（`AgentSession` 私有），重启后 Agent 从空历史开始；完整历史恢复是后续增强

## 上下文管理

当对话历史不断增长，总 Token 接近模型的 `contextWindow` 时，必须采取措施防止溢出。采用三层策略，由简单到复杂逐步实现。

### 第一层：工具输出截断

在工具返回结果时控制大小，防止单次输出过大：

```rust
pub struct ContextManager {
    pub max_output_lines: usize,   // 单次工具输出最大行数，默认 500
    pub max_output_bytes: usize,   // 单次工具输出最大字节数，默认 50KB (51200)
}
```

截断时附加提示，引导 LLM 分段读取：

```txt
... (Output truncated, 1200 lines total, showing first 500. Use offset/limit to read more)
```

可通过 `config.toml` 配置：

```toml
[app.context]
max_output_lines = 500
max_output_bytes = 51200
```

### 第二层：历史消息截断

当总 Token 达到阈值时，从最早的非系统消息开始按**轮次**整体移除（user + assistant + tool_calls + tool_results 一起移除，保持对话完整性）。

**关键参数：**

| 参数 | 默认值 | 说明 |
|------|--------|------|
| `truncation_ratio` | 0.7 | 截断触发阈值（占 max_tokens 的比例），提前触发以留出估算误差余量 |
| `min_keep_rounds` | 3 | 截断后最少保留的最近轮数，防止丢失关键上下文 |
| `token_safety_margin` | 1.3 | 估算安全系数，补偿启发式估算与真实 tokenizer 计数之间的误差 |
| `reserve_ratio` | 0.2 | 为 LLM 响应预留的上下文比例 |

**Token 估算**：按字符类型分类估算，而非简单的 `chars/N`：

| 字符类型 | 估算比率 | 说明 |
|----------|----------|------|
| ASCII 字母/数字 | ~3.5 chars/token | BPE tokenizer 平均 |
| CJK 字符 | ~1.5 chars/token | 大多数字符 1-2 token |
| 标点/符号/代码 | ~1 char/token | 通常每个字符独立成 token |
| 空白 | ~10 chars/token | 通常与相邻 token 合并 |

截断后插入通知，告知 LLM 上下文已被压缩：

```txt
[Context truncated: 5 earlier rounds (23 messages) removed to stay within token limit. 3 most recent rounds preserved.]
```

### 第三层：摘要压缩（已实现）

当被移除的消息 Token 数超过 `compression_token_threshold`（默认 5000）时，调用 LLM 生成 1-2 句摘要替代静态通知：

```txt
[Earlier conversation summary: User asked to refactor the auth module. Agent read auth.rs, identified 3 error handling issues, and applied fixes using edit tool. Tests passed after changes.]
```

摘要生成失败时降级为静态消息 `"Conversation history compressed."`，不阻断 Agent 循环。

可通过 `config.toml` 配置：

```toml
[app.context]
compression_enabled = true              # 是否启用摘要压缩（默认 true）
compression_token_threshold = 5000      # 触发压缩的 token 阈值（默认 5000）
```

### 单轮保护

单回合有**两套独立闸门**，作用对象不同，别混为一谈：

| 配置 | 位置 | 默认 | 限制的是 |
| --- | --- | --- | --- |
| `max_tool_calls_per_turn` | `[app.context]` | 30 | 回合内累计**工具调用次数**，防止单轮爆炸式增长 |
| `max_steps` | `[app]` | 20 | 回合内累计 **LLM 调用步数**（一步 = 一次调用 + 它那批工具） |

每步只调一个工具时先撞 `max_steps`（20 次调用远不到 30）；每步并行调多个工具时才可能先撞 `max_tool_calls_per_turn`。

两者触顶**都不是错误**：强制结束当前回合并给出提示文本（引导用户回复「继续」或拆任务），随后正常发 `TurnComplete`——前端不会显示 ❌。同时各记一条 `warn` 日志（步数、工具调用数、session），否则远端部署（NAS / 服务器）事后无从查起。上限经 `Agent::with_max_steps` 接线，未配置或配 `0` 取默认 20；`Agent started` 的 info 日志会带上当时生效的上限。

### 完整配置

```toml
[app.context]
max_output_lines = 500                  # 单次工具输出最大行数
max_output_bytes = 51200                # 单次工具输出最大字节数 (50KB)
reserve_ratio = 0.2                     # 为 LLM 响应预留的上下文比例 (20%)
truncation_ratio = 0.7                  # 截断触发阈值 (70% of max_tokens)
min_keep_rounds = 3                     # 截断后最少保留轮数
token_safety_margin = 1.3               # 估算安全系数
compression_enabled = true              # 是否启用摘要压缩
compression_token_threshold = 5000      # 触发压缩的 token 阈值
max_tool_calls_per_turn = 30            # 单轮最大工具调用数
```

### Token 使用量日志

每次 LLM 调用前后记录 `info` 级别日志，包括估计 prompt tokens、response tokens 和 API 返回的实际 usage（如果提供方在流式响应末尾包含 usage 信息）。

## 错误处理策略

错误分为四类：网络与 API 错误、工具执行错误、Agent 逻辑错误、配置错误。核心原则是**区分工具错误和系统错误**：工具错误返回给 LLM 让其自行调整，系统错误显示给用户需要人工介入。

### 错误分类

```txt
┌─────────────────────────────────────────────────┐
│  1. 网络与 API 错误（robit-ai 层）               │
│     - 连接超时 / 网络断开                        │
│     - 认证失败（API Key 无效/过期）              │
│     - 速率限制（429）                            │
│     - 模型不存在 / 参数错误（4xx）               │
│     - 服务端错误（5xx）                          │
├─────────────────────────────────────────────────┤
│  2. 工具执行错误（robit-agent 层）               │
│     - 文件不存在 / 权限不足                      │
│     - edit 匹配失败（old_string 未找到/不唯一）  │
│     - bash 命令执行失败（非零退出码）            │
│     - 命令超时                                   │
├─────────────────────────────────────────────────┤
│  3. Agent 逻辑错误（robit-agent 层）             │
│     - LLM 返回格式错误（JSON 解析失败）          │
│     - LLM 调用不存在的工具                       │
│     - 上下文溢出                                 │
├─────────────────────────────────────────────────┤
│  4. 配置错误（启动时）                           │
│     - llms.toml 格式错误 / 文件缺失              │
│     - API Key 未配置                             │
│     - 模型引用不存在（provider/model）            │
└─────────────────────────────────────────────────┘
```

### 网络与 API 错误

```rust
#[derive(Debug, thiserror::Error)]
pub enum LlmError {
    #[error("网络连接失败: {0}")]
    ConnectionError(String),

    #[error("认证失败，请检查 API Key 配置")]
    AuthenticationError,

    #[error("请求速率受限，请稍后重试")]
    RateLimitError { retry_after: Option<u64> },

    #[error("模型不可用: {model}")]
    ModelNotFound { model: String },

    #[error("服务端错误 ({status}): {message}")]
    ServerError { status: u16, message: String },

    #[error("响应格式错误: {0}")]
    ParseError(String),
}
```

**重试策略**：

| 错误类型 | 是否自动重试 | 说明 |
| -------- | ------------ | ---- |
| 连接超时 | 是（最多 3 次，指数退避） | 网络波动常见 |
| 认证失败 | 否 | 需要用户修复配置 |
| 速率限制 (429) | 是（尊重 `Retry-After`） | 等待后重试 |
| 4xx 客户端错误 | 否 | 请求本身有问题 |
| 5xx 服务端错误 | 是（最多 2 次） | 服务端临时故障 |
| 流式中断 | 是（1 次，从头重试） | 网络断开导致流中断 |

重试策略可通过 `settings.toml` 配置：

```toml
[retry]
max_retries = 3             # 最大重试次数，默认 3
initial_backoff_ms = 1000   # 初始退避时间，默认 1000ms
max_backoff_ms = 30000      # 最大退避时间，默认 30000ms
```

### 工具执行错误

工具错误**不抛异常**，而是包装成 `ToolResult { is_error: true }`，让 LLM 看到并调整策略：

```txt
// LLM 调用 edit，但 old_string 不匹配
→ ToolResult { content: "错误：old_string 在文件中未找到匹配", is_error: true }
→ LLM 看到错误，可能重新 read 文件后再次尝试 edit

// LLM 调用 bash 执行测试，测试失败
→ ToolResult { content: "退出码 1\n\ntest result: FAILED. 2 passed; 1 failed", is_error: true }
→ LLM 看到测试失败信息，分析原因并修复代码
```

**bash 非零退出码不算系统错误**——测试失败、编译错误这些都是正常的编程反馈，LLM 需要看到这些信息。

**超时策略**：仅 `bash` 工具有超时（默认 120s），其他工具为本地文件操作，不会长时间阻塞。

### Agent 逻辑错误

| 错误 | 处理方式 |
| ---- | -------- |
| LLM 返回格式错误 | 记录日志，通知前端，终止当前轮次 |
| LLM 调用不存在的工具 | 返回错误给 LLM：`"工具 xxx 不存在，可用工具: [...]"` |
| 上下文溢出 | 触发第二层截断策略后重试 |

### 配置错误

启动时检查，**快速失败**：

```txt
robit 启动
  ↓
检查 ~/.robit/llms.toml
  ├── 不存在 → 提示用户创建，给出示例
  ├── 格式错误 → 显示具体解析错误和行号
  └── API Key 未配置 → 提示设置环境变量
检查 settings.toml 中的 model 引用
  ├── provider 不存在 → 提示可用 provider 列表
  └── model 不存在 → 提示该 provider 下的可用模型
```

### 统一错误类型

在 `robit-agent` 中定义统一的错误类型：

```rust
#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error(transparent)]
    LlmError(#[from] LlmError),

    #[error("配置错误: {0}")]
    ConfigError(String),

    #[error("工具执行错误: {0}")]
    ToolError(String),

    /// 宿主领域错误：宿主工具 execute 里 `?` 传播的 anyhow 错误
    /// （robit 提供 From<anyhow::Error>，宿主无需自写转换）
    #[error(transparent)]
    External(#[from] anyhow::Error),

    #[error("上下文溢出: 当前 {current} tokens，上限 {max} tokens")]
    ContextOverflow { current: usize, max: usize },

    #[error("Agent 内部错误: {0}")]
    InternalError(String),
}
```

### 出站拒绝的分族（Bot 平台）

平台侧的"发送被拒"不是一类错误。`AgentError` 用两个变体分开，因为它们对宿主的指令**完全相反**：

| 变体 | 含义 | 宿主该做什么 |
| --- | --- | --- |
| `RateLimited { retry_after_secs }` | 平台侧瞬态上限（真突发反刷 / 429） | 等。`retry_after_secs` 是**本进程退避建议值**，不是服务端恢复时刻；自带重试预算，勿密集重试 |
| `ConversationNotReady { reason }` | 这个会话现在**写不进去** | `is_rate_limited()` 对它返回 `false`——等、重启、重试同样无效。按 `reason` 分：`NeedsInbound`（该 peer 须先发消息）/ `SessionExpired`（需重新激活或重登）/ `MalformedRequest`（请求体问题，我们的 bug） |

微信 iLink 的 `ret=-2` 历史上被一律当作限流，实际靠 `errmsg` 分族（`robit-wechat::classify_reject`）：`prepare failed` = `context_token` 失效（**主因**，非限流）、`unknown error` = 会话过期、`invalid arguments` = 请求体被拒、其余 = 未识别（仍按限流上报但 WARN 明说是猜）。`prepare failed` 与真突发**共用同一 errmsg**，故用本地窗口占用（`recent_sends_in_window` vs `window_sends`）做仲裁：窗口满 ⇒ 按突发处理，窗口空 ⇒ 按会话不可写处理。

三码并排（处置互斥，且都跨重启存续，"重启后自己好了"不能区分任何一个）：

| 码 / errmsg | 成因 | 处置 |
| --- | --- | --- |
| `ret=-2` / `prepare failed`（窗口未满） | 该 peer 的 `context_token` 已被拒 | **等该 peer 先发消息**；重登与重启无用 |
| `ret=-2` / `prepare failed`（窗口已满） | 真突发反刷 | **等**冷却；勿密集重试 |
| `errcode=-14` | `bot_token` 被取代（常在别处扫码顶号） | **重新 `robit-wechat login`** + 重启；等待永不恢复 |

配套可观测性：`WechatPlatformAdapter::outbound_state()`（预算面：能否发、还冷却多久、窗口占用）与 `conversation_state(chat_id)`（会话面：有没有 token、token 多老、是否被闸门挡住）。宿主主动推送的排队/补投应挂**该 peer 的下一次入站**，纯时间退避对本族无效。设计依据与真机证据见 [`robit-rfc-outbound-error-families.md`](robit-rfc-outbound-error-families.md) 与 [`robit-rfc-outbound-error-families-design.md`](robit-rfc-outbound-error-families-design.md)。

### 错误展示

| 错误来源 | 展示位置 | 展示方式 |
| -------- | -------- | -------- |
| 工具执行失败 | 对话区域工具卡片 | `✗ 失败` + 红色错误信息 |
| LLM API 错误 | 对话区域 | 系统消息，红色显示 |
| 配置错误 | 启动日志 | 终端输出 + 修复建议 |
| 重试中 | 状态栏 | `⟳ 重试中 (2/3)...` |

## 日志系统

`robit-ai` 提供 `init_logging` / `init_logging_silent` 便捷封装（robit 自家前端在用），以及三个可组合原语，供自建 subscriber 的宿主（server 形态）使用。

### 宿主自组合形态

`init_logging` 内部 `.init()` 独占全局 subscriber，宿主无法叠加自己的 fmt 层；其过滤器也只放行单一 target crate。宿主应改用以下三个原语组合出等价能力（格式、target 均自管）：

| API | 说明 |
| --- | --- |
| `build_log_filter(app_config, host_targets, additional_directives)` | 构造 `EnvFilter`：`host_targets` 中每个 crate 取 `app.log_level` 级别（缺省 `info`）；**robit 全部 crate 始终同级别放行**——核心三 crate（`robit_ai`/`robit_agent`/`robit_chatbot`）**加平台 crate（`robit_wechat`/`robit_qq`）**，外加一条 `robit` 前缀指令兜住后续新增平台 crate（宿主无需点名，嵌入方与独立运行看到同一组日志；与 host_targets 去重）；第三方嘈杂 crate（reqwest/hyper/tokio 等）钉到 `warn`（相对未点名 target 的 `ERROR` 地板这是**放宽**）；`RUST_LOG` 设为非空值时整体让位 |
| `log_file_layer(app_config, working_dir, filter)` | robit 文件日志层：`{working_dir}/.robit/logs/robit-YYYY-MM-DD.log`（**写入侧按本地日期滚动**：跨 00:00 自动开新文件，长跑进程不再把多日记录堆在启动日命名的文件里；无 ANSI、按 `log_retention_days` 清理——启动时与每次轮转各清一次）。`app.log_file != true` 或文件打开失败时返回 `None`（`Option<L>` 本身实现 `Layer`，直接 `.with(...)` 即可）。首次建层即把当前文件路径写进日志（宿主自建 registry 时 subscriber 尚未安装，`tracing::info!` 会被丢弃，故直接落盘） |
| `install_panic_hook()` | panic 钩子：panic 经 tracing 落入日志后再链回原钩子（stderr）。须在 `.init()` 之后调用 |

> **target 白名单语义**（排障时的第一问）：日志能否落盘取决于事件 target 的**首段 crate 名**是否被某条 directive 命中（全仓不覆写 target，故 target = `module_path!()`）。匹配是**前缀**匹配，多条命中时**最长 target 优先**，同 target 后加入者替换前者——因此宿主仍可用 `additional_directives=["robit_wechat=off"]` 单独静音或 `["robit_agent=trace"]` 单独提级。`RUST_LOG` 一旦被设为非空值，robit 不再追加任何自身指令，且 EnvFilter 的 `ERROR` 地板同时消失：**未被 RUST_LOG 点名的 crate 连 `error!` 都不会输出**。设成空字符串等同未设置。


```rust
use robit_ai::{build_log_filter, install_panic_hook, log_file_layer};
use tracing_subscriber::prelude::*;

// 单一初始化路径：自己的 fmt 格式 + robit 文件日志 + 全 workspace crate 可见
let filter = build_log_filter(
    config.app.as_ref(),
    &["zimu_server", "zimu_agent", "zimu_market"],  // 宿主 workspace crate 清单
    &["tower_http=debug"],
);
tracing_subscriber::registry()
    .with(tracing_subscriber::fmt::layer().with_filter(filter.clone()))
    .with(log_file_layer(config.app.as_ref(), &working_dir, filter))
    .init();
install_panic_hook();
```

不再需要：按「有无 robit 配置」二选一分支、手工拼 `"{crate}={level}"` 追加 directive、在宿主侧复刻文件日志轮转。
