# CLAUDE.md

此文档为编程工具在此代码仓库中工作使用。

## 项目概述

**robit** 是一个基于 Rust 的单体仓库，构建 AI 编程代理框架。它提供可扩展的自动化代理，包含终端 UI (TUI)、桌面 GUI (React + Tauri)、统一多提供商 LLM API 和代理运行时，支持 Windows、Linux 和 macOS 系统，兼容常用终端。

## 仓库结构

### 核心包（`crates/`）

| 包 | 说明 |
| --- | --- |
| `crates/robit-ai` | 多提供商 LLM API，支持 OpenAI 协议，适配 DeepSeek、QWen 等模型 |
| `crates/robit-agent` | 代理运行时（Agent 循环、工具执行、会话管理）。定义 `Frontend` trait 供前端实现。依赖 `robit-ai` |
| `crates/robit-tui` | 终端前端（`ratatui` + `crossterm`），crate 和二进制名均为 `robit`。实现 `Frontend` trait，依赖 `robit-agent` |
| `crates/robit-gui` | 桌面 GUI 前端（React + Tauri v2），实现 `Frontend` trait。SQLite 持久化会话。依赖 `robit-agent` |
| `crates/robit-chatbot` | 多会话 Bot 基础设施，提供 `PlatformAdapter` trait 和 `ChatbotManager`。QQ 和飞书等平台接入的共享基座。依赖 `robit-agent`、`robit-ai` |
| `crates/robit-feishu` | 飞书前端，实现 `PlatformAdapter` trait（飞书开放平台企业自建应用，长连接收事件 + 卡片 JSON 2.0 interactive 卡片发消息 + `PATCH` 原地编辑 + HTTP 媒体上传下载 + 回合回执表情），二进制名 `robit-feishu`。长连接协议层 vendored（`src/feishu_ws/`，feishu-ws 0.1.0，MIT OR Apache-2.0，见 VENDOR.md）；飞书**没有原生 typing 接口**，`set_typing` 在这一端渲染成给触发消息贴一枚表情回复（`src/ack.rs`，见 `docs/robit-rfc-bot-typing-design.md` §15）；无需公网地址，但**同一 app_id 只能跑一个实例**（长连接集群模式不广播）。依赖 `robit-chatbot` |
| `crates/robit-qq` | QQ 前端，实现 `PlatformAdapter` trait（QQ 官方 Bot WebSocket 网关 + HTTP 发消息），二进制名 `robit-qq`。依赖 `robit-chatbot` |
| `crates/robit-wechat` | 微信前端，实现 `PlatformAdapter` trait（微信官方 iLink Bot 渠道，长轮询收消息 + HTTP 发消息 + CDN 媒体 AES 解密），二进制名 `robit-wechat`。协议层 vendored（`src/weixin_agent/`，weixin-agent 0.3.0+typing，MIT，见 VENDOR.md）；`robit-wechat login` 扫码换取长期 `bot_token`（存 `.robit/wechat-state.json`）。依赖 `robit-chatbot` |
| `crates/robit-web` | Web 前端桥基座：`AgentEvent` 官方 JSON 序列化 schema（`WebEvent`）、broadcast 扇出 + 工具确认槽位的通用 `Frontend` 实现（`WebFrontend`）、消息注入与接线约定（`WebBridge`）。SSE/WS 编码留给宿主，无 HTTP 框架依赖。依赖 `robit-agent` |

### 验证工程（已移除）

阶段 1/2 的验证工程 `examples/robit-chat`（REPL 对话）与 `examples/robit-agent`（stdin/stdout Agent 前端）已随正式前端（`robit-tui` / `robit-gui` / Bot 平台）成熟而删除，仓库不再保留 `examples/` 目录。新增能力请直接接入 `crates/` 下的对应 crate 与前端。

## 技术选型

| 领域 | 选择 | 说明 |
| ------ | ------ | ------ |
| 异步运行时 | `tokio` | 生态成熟，流式 HTTP 支持好 |
| HTTP 客户端 | `reqwest` | 支持 SSE 流式响应 |
| 序列化 | `serde` + `serde_json` | JSON 处理 |
| 配置解析 | `toml` | TOML 配置文件解析 |
| YAML 解析 | `serde_yaml` | 技能文件 frontmatter 解析 |
| Markdown 解析 | `pulldown-cmark` | TUI Markdown 渲染（MVP 极简版） |
| TUI 框架 | `ratatui` + `crossterm` | 跨平台，社区活跃 |
| GUI 框架 | Tauri v2 + React | 跨平台桌面应用，轻量级 |
| GUI UI 组件 | shadcn/ui + Tailwind CSS | 现代化、可定制 |
| GUI 状态管理 | Zustand | React 状态管理 |
| GUI Markdown | react-markdown | 前端 Markdown 渲染 |
| GUI 代码高亮 | react-syntax-highlighter | 代码块高亮 |
| 数据库 | SQLite + rusqlite | robit-gui 会话持久化 |
| 错误处理 | `thiserror`（库）+ `anyhow`（应用） | — |
| 日志 | `tracing` + `tracing-subscriber` | 结构化日志，异步友好 |
| CLI 参数 | `clap` (derive) | — |
| 异步 trait | `async-trait` | Tool trait 和 Frontend trait |
| 环境变量 | `dotenvy` | 加载 `~/.robit/.env` |
| 主目录 | `dirs` | 跨平台获取 `~` 路径 |
| 正则搜索 | `regex` | `grep` 工具实现 |
| 文件查找 | `globset` | `find` 工具实现 |
| 字符编码 | `encoding_rs` | 处理非 UTF-8 文件 |
| WebSocket | `tokio-tungstenite` | QQ Bot 网关连接（robit-qq） |
| HTTP 客户端（Bot） | `reqwest` | QQ Bot HTTP 发消息 + access token 获取 |
| SSE 分帧 | `eventsource-stream` | robit-ai 流式旁路（`thinking = on/off` 时自收 SSE，捕获 async-openai typed 结构装不下的 `reasoning_content` 等厂商扩展字段） |
| 微信协议 SDK | `weixin-agent` | robit-wechat 的 iLink Bot 协议层（长轮询/CDN/AES/扫码登录），不耦合 OpenClaw。**已 vendored**：源码内嵌于 `crates/robit-wechat/src/weixin_agent/`（MIT，基线 0.3.0+typing delta，见其 VENDOR.md 与 `docs/robit-rfc-weixin-agent-vendoring.md`）；上游改进先提 PR、经 `tools/revendor.ps1` 同步，上游 ≥0.4 发布后按 §9.2 回退 registry 依赖 |
| 二维码渲染 | `qrcode` | robit-wechat 终端扫码登录 |
| 飞书协议 SDK | `feishu-ws`（vendored） | robit-feishu 的长连接协议层（收事件/ACK/分片重组/重连），不耦合飞书全家桶。**已 vendored**：源码内嵌于 `crates/robit-feishu/src/feishu_ws/`（基线 crates.io 0.1.0 + delta 5 条，MIT OR Apache-2.0，是 OR 不是 AND，见其 VENDOR.md 与 `docs/robit-rfc-feishu-bot-design.md` §6.10）；信任库用 `webpki-roots`，与 robit-qq 的 `rustls-tls-native-roots` 故意不一致（vendored 层自包含）；revendor 走 `tools/revendor.ps1 -Package feishu-ws -Repo <上游解包目录>`（基线无 git ref，源与步骤见其 VENDOR.md runbook 第 1 步），门禁 `tools/tests/revendor-package-table.ps1` |

**后续版本待引入**：

- `syntect` — 代码高亮（MVP 先不做）
- `tiktoken-rs` — Token 精确计数（MVP 用字符估算 + API 返回的 `usage.total_tokens`）

## 工具系统

| 工具 | 说明 | 默认启用 | 需用户确认 |
| ------ | ------ | ---------- | ------------ |
| `read` | 读取文件内容，支持图片（图片按 `max_image_dimension` 压缩后注入上下文） | 是 | 否 |
| `read_image` | 识图工具：主模型不支持图片输入时，调用 `default_vision_model` 指定的多模态模型识别图片并返回文本描述（支持自定义识别指令 `prompt`） | 否（需配置 `default_vision_model` 且主模型 `supports_images = false`） | 否 |
| `bash` | 执行 Shell 命令，流式输出 | 是 | 是 |
| `edit` | 精确查找替换，支持多处并行编辑 | 是 | 是 |
| `write` | 创建/覆盖文件，自动创建父目录 | 是 | 是 |
| `grep` | 搜索文件内容 | 否 | 否 |
| `find` | 按模式查找文件 | 否 | 否 |
| `ls` | 列出目录内容 | 否 | 否 |
| `memorize` / `recall` / `forget` / `list_memories` | SQLite 长期记忆工具，仅在 `memory_mode = "tools"` 时注册 | 否（默认关闭） | 仅 `forget` 需确认 |
| `generate_image` | 文生图（异步执行），使用配置的 `default_image_model` 指定的模型（万相/OpenAI 兼容） | 否（需显式配置 `image_providers`） | 是 |
| `query_task` | 查询异步后台任务状态（如生图进度/结果） | 是 | 否 |
| `schedule_create` / `schedule_edit` / `schedule_list` / `schedule_view` | 计划任务：登记/管理定时或周期触发的提示词任务，到点注入所属会话（`robit-agent::schedule`，设计见 `docs/robit-rfc-scheduled-tasks.md`） | 否（需 `[app.schedule] enabled = true`） | create/edit 需确认 |
| `subagent` | 派发自智能体：把一个**自包含**子任务交给独立运行的内层 Agent，后台执行、立即返回 id（`ToolResult::pending`）；完成后经既有异步机制以通知回灌。子继承父的模型/技能/工具面（镜像后裁剪），但**历史、记忆、人格、取消令牌全独立**。裁剪掉 16 件（决策 D7 之后）：`subagent*`×4、四件记忆工具、`search_history`、`schedule_*`×4、`send_file`、`generate_image`、`query_task`——前三组是身份与隔离，后三组是因为**子不面向用户**且**子只有一个可交付回合**（异步产物在它的回合内拿不到）。子实际可用：`read` / `ls` / `find` / `grep` / `bash` / `write` / `edit` / `load_skill`。设计见 `docs/robit-rfc-subagent.md` | 是（`[app.subagent] enabled` **缺省为真**） | 否（派发不改任何东西，闸在子里的写操作确认） |
| `subagent_status` / `subagent_wait` / `subagent_kill` | 查询子智能体状态（含**已触碰文件**，供判断并行写冲突）/ 等待并直接取回完整报告 / 终止在途子并回收并发额度 | 同上 | 否 |

## 技能系统

技能是**预定义的提示词模板**，以 Markdown/YAML 文件形式存储，注入到系统提示词中指导 Agent 行为。技能与工具的区别：

| 维度 | 工具（Tool） | 技能（Skill） |
| ------ | ------------- | -------------- |
| 本质 | 代码能力 | 行为模板 |
| 实现 | Rust 代码 | Markdown/YAML 文件 |
| 触发 | LLM 主动调用 | 用户命令 / 系统提示词注入 |

技能文件格式及注册机制详见 `docs/architecture.md`。

## 配置

### 配置文件

统一配置文件 `config.toml`，加载顺序：`cwd/.robit/config.toml`（项目本地） → `~/.robit/config.toml`（全局）。

`api_key` 支持 `${ENV_VAR}` 环境变量替换，需配合 `.env` 文件或系统环境变量使用。

```txt
配置目录结构
    |--项目本地：.robit/config.toml   # 项目配置（最高优先级）
    |--项目本地：.robit/memory/robit.db # 默认 GUI 会话数据库；memory_mode = "file" 时同目录存放记忆文件（memory.md、memory-YYYY-MM-DD.md，由 Agent 维护）
    |--全局：~/.robit/
    |   |-- .env                      # 环境变量（API keys 等）
    |   |-- config.toml               # 全局配置（fallback）
    |   |-- memory/robit.db           # 启用 global_storage 后的 GUI 会话数据库；同上，memory_mode = "file" 时存放记忆文件
    |   |-- skills/                   # 全局技能目录
    |   |-- prompts/                  # 自定义提示词目录
    |       |-- AGENTS.md             # 自定义 Agent 提示词（可选；项目本地 .robit/prompts/AGENTS.md 优先，旧名 agent.md 仍兼容）
```

### config.toml 结构

```toml
# 默认模型（provider/model 格式）
default_model = "deepseek/deepseek-chat"
# 默认生图模型（可选，格式 "provider/model"，用于 generate_image 工具）
default_image_model = "wanxiang/wan2.7-image-pro"
# 默认识图模型（可选，格式 "provider/model"，模型定义于 providers 中且 supports_images = true；
# 仅当主模型 supports_images = false 时启用 read_image 工具，主模型支持图片时忽略）
default_vision_model = "qwen/qwen-vl-max"

# 提供商定义
[providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
api_key = "${DEEPSEEK_API_KEY}"        # 支持 ${ENV_VAR} 替换

[[providers.deepseek.models]]          # 每个提供商可有多个模型
id = "deepseek-chat"
name = "DeepSeek Chat"
context_window = 65536
max_output_tokens = 8192
temperature = 0.0
max_tokens = 4096
supports_images = false
supports_tools = true

[[providers.deepseek.models]]
id = "deepseek-reasoner"
name = "DeepSeek Reasoner"
context_window = 65536
temperature = 0.6
max_tokens = 8192
supports_tools = false                 # 不支持 function calling 的模型需显式关闭（默认 true）

[providers.qwen]                       # 另一个提供商
name = "通义千问"
base_url = "https://dashscope.aliyuncs.com/compatible-mode/v1"
api_key = "${DASHSCOPE_API_KEY}"

[[providers.qwen.models]]
id = "qwen-max"
name = "Qwen Max"
context_window = 32768
temperature = 0.7
supports_images = true
supports_tools = true
thinking = "auto"                    # 可选，思考过程输出：auto（默认，不发 enable_thinking，走 async-openai 传统流式路径）/ on / off（注入 enable_thinking，走自建 SSE 旁路捕获 delta.reasoning_content，以 ThinkingDelta 事件送达前端；GUI 渲染折叠面板，TUI/Bot 暂不渲染）

# 图片生成提供商配置（可选，用于 generate_image 工具）
[image_providers.wanxiang]              # 万相（DashScope 协议）
name = "通义万相"
base_url = "https://dashscope.aliyuncs.com/api/v1"  # 含 /api/v1 前缀，与对话模型 base_url 配置风格一致
api_key = "${DASHSCOPE_API_KEY}"
protocol = "dashscope"                  # dashscope | openai
mode = "async"                          # sync | async（仅 dashscope 有效，默认 sync）
poll_interval_secs = 3                  # 异步轮询间隔（秒，默认 3）
poll_timeout_secs = 300                 # 异步轮询总超时（秒，默认 300）

[[image_providers.wanxiang.models]]
id = "wan2.7-image-pro"
name = "万相2.7 Pro"

[[image_providers.wanxiang.models]]
id = "wan2.7-image"
name = "万相2.7"

[image_providers.dalle]                 # OpenAI 兼容生图提供商示例
name = "OpenAI DALL-E"
base_url = "https://api.openai.com/v1"
api_key = "${OPENAI_API_KEY}"
protocol = "openai"

[[image_providers.dalle.models]]
id = "dall-e-3"
name = "DALL-E 3"

# 应用配置
[app]
log_level = "DEBUG"
log_file = true                        # 可选，是否写入日志文件（默认 false）。启用后写入 .robit/logs/robit-YYYY-MM-DD.log（按本地日期轮转，时间戳为本地时间）
log_retention_days = 14                # 可选，历史日志保留天数（默认 14）。启动时与每次跨日轮转时删除超过 N 天的 robit-*.log；0 表示禁用清理（保留全部）
max_steps = 20                         # 可选，单回合 LLM 调用步数上限（默认 20；0 视为未配置）。一步 = 一次调用 + 它那批工具。与 [app.context] max_tool_calls_per_turn（回合内工具调用总数，默认 30）是两套独立闸门：每步只调 1 个工具时先撞步数。触顶不是错误——回合以「回复继续」提示收尾并记 warn 日志，不再显示 ❌ Error: Agent internal error: Max iterations reached (20)
enabled_tools = ["read", "bash", "edit", "write", "grep", "find", "ls"]  # 可选，工具白名单。不配置时启用所有工具；只控制通用工具（bash/write/edit/ls/find/grep/generate_image/read_image），系统工具（read/load_skill/search_history/query_task、记忆工具、schedule_* 及 subagent* 工具）始终注册，不受白名单影响；记忆工具另受 memory_mode 约束，schedule_* 另受 [app.schedule] enabled 约束，subagent* 另受 [app.subagent] enabled 约束（缺省为真）
auto_approve = false                   # 可选，是否自动批准所有工具调用（默认 false）
global_storage = false                 # 可选，是否使用全局会话存储 ~/.robit/memory/robit.db（默认 false，使用 cwd/.robit/memory/robit.db）
memory_mode = "file"                   # 可选，记忆机制：tools（SQLite 记忆工具）/ file（文件记忆：memory.md + 每日文件，主记忆注入系统提示词）/ off，默认 file

[app.context]                          # 上下文管理配置（可选，以下为默认值）
max_output_lines = 500                 # 单次工具输出最大行数
max_output_bytes = 51200              # 单次工具输出最大字节数 (50KB)
reserve_ratio = 0.2                    # 为 LLM 响应预留的上下文比例 (20%)
truncation_ratio = 0.7                 # 截断触发阈值，占 max_tokens 的比例 (70%)
min_keep_rounds = 3                    # 截断后最少保留的最近轮数
token_safety_margin = 1.3              # Token 估算安全系数
compression_enabled = true             # 是否启用摘要压缩
compression_token_threshold = 5000     # 触发压缩的 token 阈值
max_tool_calls_per_turn = 30           # 单轮最大工具调用数
progressive_compression = true         # 是否启用渐进式分段压缩（false 退化为单层单次压缩）
rounds_per_summary = 3                 # 每个摘要段覆盖的完整轮数
max_summary_segments = 5               # 最多保留的摘要段数量（超过则合并/丢弃最旧的）
merge_count = 2                        # 每次合并的摘要段数量
max_merges_per_segment = 2             # 单条摘要最多被合并次数，超过则丢弃
max_image_dimension = 1024              # 图片进入上下文前的最大边长（像素），超过则等比缩放并重编码为 JPEG（默认 1024；0 禁用压缩，保持原始字节）
max_media_bytes = 20971520              # 单次媒体下载上限（字节），附件落盘与 vision url 兜底编码共用（默认 20MB；0 不限）。Content-Length 预检 + 流式累加，超限拒收

[app.retry]                            # 重试策略配置（可选，以下为默认值）。作用于 Agent 的 LLM 调用：瞬时错误（超时/连接失败/5xx/408/429）指数退避重试；已有内容流式输出后不重试（防重复文本）；重试耗尽显式报错并释放会话循环。另有固定传输层超时（connect 10s / 读空闲 90s）与调用层超时（首包 60s / SSE 空闲 90s，见 robit_agent::retry::RetrySettings），防止请求挂起卡死会话
max_retries = 3
initial_backoff_ms = 1000
max_backoff_ms = 30000

[app.schedule]                         # 计划任务（可选，缺省全 off：不注册工具、不启动调度器，行为与旧版一致）
enabled = false                        # 总开关；true 时注册 schedule_* 系统工具（不受 enabled_tools 白名单影响），宿主启动 Scheduler
missed_policy = "latest"               # 停机补触发：latest（只补最近一次，默认）/ skip（全部跳过）
min_interval_secs = 60                 # interval 下限与 cron 最小有效间隔（秒）
max_active_tasks = 50                  # 每归属（每 chat/每会话）active+paused 任务上限
delivery_retries = 3                   # 投递失败重试次数（退避 5s/30s/120s）

[app.subagent]                         # 子智能体（**缺省方向与上面所有 section 相反**：不写这段 = 开启）
enabled = true                         # 总开关；true 时注册 subagent / subagent_status / subagent_wait /
                                       # subagent_kill 四个系统工具（不受 enabled_tools 白名单影响）。
                                       # 关掉时四件全不注册、提示词段也不追加
max_parallel = 4                       # 在途子智能体上限，缺省 4；0 视为未配置，超过 16 钳到 16 并 WARN。
                                       # 语义是**每 Agent 实例**（每 TUI/GUI 会话、每 chat）一份，
                                       # 不是全局额度（N 个活跃会话的进程内上界是 N × max_parallel）。
                                       # 封顶的理由：done_tx 容量 32 且 send().await 会阻塞生产方，
                                       # 而 Agent 退出时的 drain 只有 5s 窗口，超配会静默丢结果。
                                       # 除 enabled / max_parallel / timeout_secs / dump_transcripts 外无可配项：报告上限、
                                       # 里程碑条数仍是编译期常量；无角色、无模型覆盖、无 mode 旋钮
                                       # （决策 D5，见 docs/robit-rfc-subagent.md §5.6）。宿主侧另需
                                       # Agent::with_subagent 附上运行期句柄，否则工具可见但必失败
timeout_secs = 900                    # 单个子智能体的墙钟上限，缺省 900。**0 = 不限时**（不是"未配置"）——
                                       # 与上面 max_parallel 的 0 相反，是刻意跟随仓库对限制类键的既有口径
                                       # （max_output_bytes / max_media_bytes / typing_hold_secs 皆 0 = 不限）。
                                       # 不限时仍受两道约束：父的 /stop 与父 Agent 被 drop 的级联；放弃的是
                                       # "卡住的子自己会停"这条保证
dump_transcripts = false              # 是否把每个子的完整过程落成 JSONL，缺省**关**。
                                       # 开启后写 <working_dir>/.robit/subagents/<yyyymmdd>/<子id>.jsonl，
                                       # 行序即事件序：meta（终态/归属/字节数）→ dispatch（父给的原文）→
                                       # text / thinking / tool_call / tool_result → turn_complete。
                                       # 存在的理由：子的实时视图只有里程碑行且封顶 20 条，一份看着不对的报告
                                       # 否则无从解释。缺省关是有意的——它往用户工作区写文件，走仓库常规的
                                       # 「不配置行为逐字节不变」，**不适用** enabled 那次 D4 破例。
                                       # 过期日期目录在每次写入时按目录名（非 mtime）清理，保留 14 天。

# 通信渠道配置（可选，QQ/飞书等 Bot 平台接入）
[channels.qq_bot]                      # QQ 官方 Bot 渠道
app_id = "123456789"
app_secret = "${QQ_BOT_SECRET}"        # 支持 ${ENV_VAR} 替换

[channels.wechat_bot]                  # 微信 iLink Bot 渠道（全部可选）
# bot_token = "${WECHAT_BOT_TOKEN}"    # 缺省时从 .robit/wechat-state.json 读取（`robit-wechat login` 扫码产生）
# base_url = "https://ilinkai.weixin.qq.com"   # iLink API 覆盖（一般无需配置）
# cdn_base_url = "https://novac2c.cdn.weixin.qq.com/c2c"  # CDN 覆盖（一般无需配置）
# progress_hint = "off"                # 进度提示策略：off（缺省）/ best_effort / always；微信无原地编辑，每条提示都是独立消息并占用发送配额
# typing = true                        # 原生输入状态开关（缺省开：真机探针已确认客户端渲染，见 docs/robit-rfc-bot-typing-design.md §11.1；配 false 关闭）
# typing_refresh_secs = 10             # 输入状态刷新间隔（秒，默认 10；0 = 只发一次不刷新）

[channels.wechat_bot.rate_limit]       # 出站反刷限流（缺省即启用，全部可选）
# enabled = true                       # 总开关；false 完全退回旧行为（只保留 -2 类型化与日志）
# min_interval_ms = 2000               # 相邻两条最小间隔（0 = 不限间隔，仅靠窗口）
# window_sends = 10                    # 滑动窗口内允许的条数（对齐 SDK 实测安全点 170s/10 条）
# window_secs = 180                    # 滑动窗口长度（秒）
# cooldown_secs = 120                  # **仅真突发族**才起的本进程冷却建议值（非服务端恢复时刻）。ret=-2 不再是单一限流码：见下方"出站拒绝分族"
# max_wait_ms = 180000                 # 必达消息最长排队时间（= 一个窗口；超过则返回 RateLimited）
# 注意：预算是**每进程**一份（持久化在各自 working_dir 的 wechat-state.json）。同一 bot 凭据被多个实例共用时（如生产 + 调试），各自的本地节流互不知晓，且第二实例会抢走 `getupdates` 入站流、令对端手里的 context_token 变成被取代的旧值。

# 出站拒绝分族（宿主必读，处置互斥）：`AgentError::RateLimited` = 真瞬态上限，等就行；
# `AgentError::ConversationNotReady { reason }` = 该会话现在写不进去，等/重启/重试同样无效，
#   `is_rate_limited()` 对它返回 **false**。reason: NeedsInbound（该 peer 须先发消息）/
#   SessionExpired（需重新激活或重登）/ MalformedRequest（请求体问题，我们的 bug）。
# 微信 iLink 的 ret=-2 按 errmsg 分族（robit_wechat::classify_reject）：prepare failed =
# context_token 失效（**主因**，不是限流）、unknown error = 会话过期、invalid arguments =
# 请求体被拒、其余 = 未识别（按限流上报但 WARN 明说是猜）。prepare failed 与真突发共用同一
# errmsg，故用本地窗口占用做仲裁：窗口满 ⇒ 按突发（起冷却），窗口空 ⇒ 按会话不可写（挂闸门、
# 不起冷却、不动 token）。errcode=-14 是 bot_token 被取代，唯一处置是重新 login。
# 读接口：adapter.outbound_state()（预算面）/ adapter.conversation_state(chat_id)（会话面：
# token 有无、token 年龄、是否被闸门挡）。主动推送补投应挂该 peer 下次入站，纯时间退避无效。

[channels.feishu_bot]                  # 飞书/Lark Bot 渠道（长连接收事件，无需公网地址；仅企业自建应用）
app_id = "cli_xxxxxxxxx"
app_secret = "${FEISHU_APP_SECRET}"    # 支持 ${ENV_VAR} 替换（robit-ai 侧逐字段接线，非递归）
# domain = "https://open.larksuite.com"  # 缺省取 vendored 层常量 feishu_ws::FEISHU_DOMAIN（勿另写第二处常量）
# edit_min_interval_ms = 250           # per-message 编辑节拍器，对齐"单条卡片更新 5 QPS"（**顶层键**，不在 rate_limit 子段里；**下限 50**，低于它一律钳到 50 并 WARN——配 0 等于关掉节拍器，每帧 flush 都打一发 PATCH 撞穿 5 QPS，而编辑失败不回落 send，症状是卡片冻住而不是报错）
# typing = true                        # 回合"正在处理"状态开关（**顶层键**）。飞书**没有原生 typing 接口**，这个钩子在这一端渲染成给触发消息贴一枚表情回复：回合开始加、回合结束撤。权限零新增（`im:message` 已覆盖），且不占 per-chat 发送额度（reactions 是第四个配额域）
# typing_emoji = "Typing"              # emoji_type 键名。官方表**大小写混排**（`Typing`/`OnIt`/`THUMBSUP` 是真值，`TYPING` 不在表内 ⇒ 撞 231001 后本进程熔断）。空白或未解析占位符回落缺省并 WARN，不为它挡启动
# typing_hold_secs = 600               # 徽章悬挂上限（秒）。表情**不会自己过期**（与微信 sendtyping 相反），收尾信号丢了就永久挂着，所以靠这条兜底扫描 + 优雅下线清扫；`0` = 不过期。硬 kill / 断电仍会留残留，见 docs/robit-rfc-bot-typing-design.md §15.5

[channels.feishu_bot.rate_limit]       # 出站反刷限流（缺省即启用，全部可选；键名复用 RateLimitSection 原生名）
# enabled = true                       # 总开关
# min_interval_ms = 250                # per-chat：相邻两条最小间隔（对齐"同一用户/群组 5 QPS"）
# window_sends = 20                    # per-chat 滑动窗口内允许的条数
# window_secs = 30                     # per-chat 滑动窗口长度（秒）
# cooldown_secs = 15                   # 真机报频控时的本地冷却建议值（撞 429/99991400/11232/230020 时另读 x-ogw-ratelimit-reset 退避）
# max_wait_ms = 5000                   # 必达出站最长排队时间（超过则返回 RateLimited）
# 注意①：键名必须逐字照抄——`RateLimitSection` 不加 `deny_unknown_fields`（仓库惯例），写错的键被**静默忽略**，
#   拿到的是死配置（设计 §6.7 r6）。
# 注意②：`window_sends = 0` / `window_secs = 0` 会被基座防死锁回落到**微信口径常量**并 WARN 点名键名——
#   "未配置走飞书默认、显式 0 走微信回落"，飞书默认值只对未配置字段成立。
# 注意③：同一 app_id **不得并行跑两个实例**——飞书长连接是集群模式不广播，多实例只有其一收到事件（设计 C1），
#   `DirectoryLock` 只锁同 workdir，锁不住跨目录并行部署；robit-feishu 启动时会 WARN 提醒。

# 注意④：`domain` 同样支持 `${ENV_VAR}` 替换（与 app_id/app_secret 同口径）。变量没设时
#   占位符**不会**被当成主机名用——`FeishuConfig::from_config` 直接报错点名该键，
#   否则失败点会跑到 TLS 里（invalid peer certificate 一类），看不出是配置没填。

[app.bot]                              # Bot 平台共享设置（可选，以下为默认值）
auto_approve = false                   # 自动批准工具调用（覆盖 app.auto_approve）
confirm_timeout_secs = 60              # 工具确认超时（秒）
session_timeout_minutes = 30           # 空闲会话过期（分钟）
instance_id = ""                       # 会话实例命名空间：同平台多实例共享同一 working_dir/库时各配不同值，避免 chat_id 撞名劫持会话（默认 "" 单实例）
system_prompt = ""                     # 宿主人格提示词字符串（优先级最高，覆盖 system_prompt_file 与 AGENTS.md 查找；不配置行为不变）
system_prompt_file = ""                # 宿主人格提示词文件路径（相对 working_dir 或绝对），system_prompt 未配置时生效

[app.bot.media]                        # 入站 media/ 目录保留策略（可选，缺省全 off 维持现行为）
retention_days = 0                     # 按 mtime 删除超过 N 天的文件；0 = 不清理
max_files = 0                          # 按 mtime 保留最新 N 个文件；0 = 不限

[app.bot.confirm_keywords]             # 确认/取消关键词（可选）
approve = ["确认", "同意", "yes", "y", "approve", "ok", "允许"]
reject = ["取消", "拒绝", "no", "n", "reject", "cancel", "deny"]
```

### robit-feishu 退出码（评审 M-3）

| 码 | 含义 | 重启有用吗 |
| --- | --- | --- |
| `0` | 正常停止（Ctrl+C / SIGTERM） | 不适用 |
| `1` | 第二次 Ctrl+C 强退 | 无用——这是有人主动要求的 |
| `111` | 工作目录被另一实例锁住 | 无用——另一实例还在跑 |
| `112` | 缺配置 / 配置非法 / 首次连接失败 / manager 构造失败 | 无用——要改 config.toml |
| `203` | 长连接被永久拒绝，supervisor 已放弃重连 | **可能有用**——换凭据或平台恢复之后 |

`1` 由 `robit-chatbot::spawn_shutdown_watch` 固定占用，**平台宿主不得复用**（人为强退不该看起来像崩溃）；`111`/`112` 用 1xx 表示"操作者要动手"，`203` 用 2xx 表示"环境/平台侧"。因此 systemd **不要**无脑配 `Restart=on-failure`——它连 `111`/`112` 一起拉起，配置没填对时就是一场纯重启风暴；推荐 `Restart=always` + `RestartSec`，或在 `ExecStopPost` 里按码分诊。qq / wechat 宿主暂未分流（仍共用 1），改它们属于 roadmap。

## 发版流程

发布通过推送 `v*` 标签触发 `.github/workflows/release.yml`，自动完成两件事：

1. **crates.io 发布**：按依赖顺序将库 crate（`robit-ai` → `robit-agent` → `robit-chatbot` → `robit-web` → `robit` → `robit-qq` → `robit-wechat` → `robit-feishu`）发布到 crates.io，已存在的版本自动跳过。需要仓库设置 `CARGO_REGISTRY_TOKEN` secret。
2. **GitHub Release 产物**：构建 `robit`（TUI）、`robit-qq`、`robit-wechat`、`robit-feishu`、`robit-gui`（Tauri）三平台二进制产物并挂到 GitHub Release。

### 版本号

- 全仓库统一版本，所有 crate 用 `version.workspace = true`，遵循[语义化版本](https://semver.org/lang/zh-CN/)（bug 修复 patch、新功能 minor、不兼容 major）。
- bump 版本时**三处都要改**（第 2 处最易漏）：
  1. 根 `Cargo.toml` 中 `[workspace.package]` 的 `version`
  2. 根 `Cargo.toml` 中 `[workspace.dependencies]` 里 3 个内部 crate 的 `version`（`robit-ai` / `robit-agent` / `robit-chatbot`）。`robit-web` / `robit-wechat` / `robit-feishu` 暂无 workspace 内依赖方，不在此登记（登记会触发 cargo `unused_workspace_dependencies` 警告），版本经 `version.workspace = true` 自动跟随；将来有成员依赖它们时再加回并同步本清单
  3. 运行 `cargo check` 让 `Cargo.lock` 同步更新（各 workspace 成员的版本号）
- 各 crate 的 `Cargo.toml` 用 `robit-xxx.workspace = true` 引用内部依赖，不要硬编码版本。
- `crates/robit-gui/tauri.conf.json` **不要**写 `version` 字段：Tauri 会自动从 Cargo.toml 读版本（经 `CARGO_PKG_VERSION` 跟随 workspace），GUI 产物名（`Robit_X.Y.Z_*`）与运行时版本显示均由此而来。曾因硬编码 `0.1.1` 导致产物名长期停在 `Robit_0.1.1_*`，切勿加回。
- GUI 的 npm 侧 `@tauri-apps/*` 与 Rust 侧 tauri crate 版本必须 **major.minor 一致**（Tauri CLI 构建时强校验，不一致直接拒绝构建）。`crates/robit-gui/ui/package-lock.json` 锁定公共 npm 源版本，CI 用 `npm ci` 安装。升级 Tauri 依赖时，`cargo update -p tauri-plugin-shell` 与 `npm install @tauri-apps/plugin-shell@<同版本>` 必须在**同一提交**完成。

### 前置条件

- 仓库 Settings → Secrets and variables → Actions 中配置 `CARGO_REGISTRY_TOKEN`（crates.io API token，scope: `publish-update`）。首次发版前设置一次即可。

### 步骤

1. 改版本号（上述三处）+ `cargo check` 更新 `Cargo.lock`。
2. 更新 `CHANGELOG.md`：把 `[Unreleased]` 下积累的变更归入新版本条目（节名改成 `## [X.Y.Z] - YYYY-MM-DD`）。**然后补两件事，都容易漏**：
   - 在文件头重新加一个空的 `## [Unreleased]` 占位节，否则下一批变更无处落；
   - 在底部 compare link 引用块顶部加 `[X.Y.Z]: https://github.com/leexgone/robit/compare/v<上一版>...vX.Y.Z`，并把 `[Unreleased]` 那行的基线改到本版。漏了这条定义，该版本标题在 GitHub 上渲染成字面量 `[0.15.0]` 而不是链接——0.2.x ~ 0.15.x 共 25 个标题曾这样断掉（修复见 `bfb4db9`；链式基线取「文档里相邻的上一版」，最旧的 `[0.1.17]` 落到 `v0.1.16`）。
3. 提交：`chore(release): bump version to X.Y.Z`（版本号 + `Cargo.lock` + `CHANGELOG.md` 一起）。
4. `git push origin main`。
5. 打 annotated tag 并推送（触发 CI）：`git tag -a vX.Y.Z -m "Release vX.Y.Z"`，再 `git push origin vX.Y.Z`。
6. CI（`release.yml`）自动完成 crates.io 发布 + GitHub Release 产物构建。用 `gh release create/edit vX.Y.Z --notes-file <file>` 补充 release notes（内容取自 `CHANGELOG.md` 对应条目）。
7. 确认 CI 通过（publish-crates + 各 build job）、产物齐全后再通知部署。

### 产物命名

- `robit-{linux,windows,macos}-x86_64.{tar.gz,zip}` — TUI CLI
- `robit-qq-{linux,windows,macos}-x86_64.{tar.gz,zip}` — QQ Bot（Ubuntu 部署用 `robit-qq-linux-x86_64.tar.gz`）
- `robit-wechat-{linux,windows,macos}-x86_64.{tar.gz,zip}` — 微信 Bot（macOS 产物为 aarch64）
- `robit-feishu-{linux,windows,macos}-x86_64.{tar.gz,zip}` — 飞书 Bot（macOS 产物为 aarch64）
- GUI 安装包：`.AppImage` / `.deb` / `.rpm` / `.dmg` / `.msi` / `.exe`

## 文档存储

开发相关文档存储在`docs/`目录下
