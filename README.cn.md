# robit

robit（robo it）是一个基于 LLM 的 AI 自动化代理框架。它提供可扩展的 Agent 运行时、终端交互界面、桌面 GUI、统一的多提供商 LLM API，以及可配置的工具和技能系统。

当前仓库是 Rust monorepo，主要面向个人自动化、编程辅助和多前端 Agent 实验。

## 功能特性

- **统一 LLM 配置**：通过 OpenAI 兼容接口接入 DeepSeek、QWen 等模型提供商。
- **Agent 运行时**：事件驱动循环，支持流式输出、工具调用、用户确认和渐进式上下文管理（输出截断 → 分段历史压缩（含合并与丢弃上限）→ LLM 摘要生成）。
- **终端前端**：`robit` TUI 基于 `ratatui` + `crossterm`，支持 Windows、Linux 和 macOS。
- **桌面 GUI**：`robit-gui` 基于 Tauri v2 + React，提供桌面应用体验。
- **多会话 Bot 框架**：`robit-chatbot` 提供平台无关的 Bot 基础设施，支持每个对话独立的 Agent 会话。
- **QQ Bot 前端**：`robit-qq` 实现 QQ 官方 Bot 接入（WebSocket 网关 + HTTP 发消息），支持群聊和私聊。
- **飞书/Lark Bot 前端**：`robit-feishu` 实现飞书开放平台接入（WebSocket 长连接收事件，无需公网回调地址；卡片回复渲染完整 Markdown，并通过 `PATCH` 原地编辑实现"一条消息在增长"；媒体上传/下载）。**每个 app_id 只能跑一个实例**（飞书长连接为集群模式，不广播事件）。
- **Web 前端桥**：`robit-web` 提供 `AgentEvent` 的官方 JSON 序列化 schema、broadcast 扇出 + 工具确认槽位的通用 `Frontend` 实现，以及供 Web 宿主（axum/actix 等）接入的消息注入约定。
- **工具系统**：内置 `read`、`bash`、`write`、`edit`、`grep`、`find`、`ls` 等工具，可通过配置启用/禁用。
- **技能系统**：支持将预定义提示词模板作为 Markdown/YAML 技能加载，并通过斜杠命令触发。
- **项目/全局配置**：支持项目本地 `.robit/config.toml` 覆盖全局 `~/.robit/config.toml`。

## 仓库结构

```text
crates/
  robit-ai       # 多提供商 LLM API 与配置加载
  robit-agent    # Agent 运行时、工具系统、技能系统、Frontend trait
  robit-tui      # 终端前端；crate/package 名称和二进制命令均为 robit
  robit-gui      # 桌面 GUI 前端（Tauri v2 + React）
  robit-chatbot  # 多会话 Bot 基础设施（PlatformAdapter trait、ChatbotManager）
  robit-qq       # QQ 官方 Bot 前端（WebSocket + HTTP API），二进制命令 robit-qq
  robit-feishu   # 飞书/Lark Bot 前端（长连接收事件 + 卡片 PATCH 编辑），二进制命令 robit-feishu
  robit-web      # Web 前端桥（AgentEvent JSON schema、SSE/WS 可用的 Frontend、确认槽位）
docs/            # 架构、协议、路线图和实现计划
```

## 安装与运行

### 前置要求

- Rust stable toolchain
- 对于 `robit-gui`：Node.js、npm，以及 Tauri 对应平台依赖
- 一个 OpenAI 兼容的模型服务 API Key，例如 DeepSeek 或 QWen

### 克隆并构建

```bash
git clone https://github.com/leexgone/robit.git
cd robit
cargo check --workspace
```

### 运行终端版

```bash
cargo run -p robit
```

指定工作目录：

```bash
cargo run -p robit -- --workdir /path/to/project
```

自动批准工具调用：

```bash
cargo run -p robit -- --auto-approve
```

安装到本机后运行：

```bash
cargo install --path crates/robit-tui
robit
```

> 后续发布到 crates.io 后，目标安装方式是 `cargo install robit`。

### 运行桌面 GUI

```bash
cargo run -p robit-gui
```

GUI 会话历史默认存储在 `<workdir>/.robit/memory/robit.db`。如果希望所有项目共享同一个会话数据库，可以启用全局存储：

```bash
cargo run -p robit-gui -- --global-storage
```

启用全局存储后，GUI 使用 `~/.robit/memory/robit.db`。

GUI 前端会根据 [crates/robit-gui/tauri.conf.json](crates/robit-gui/tauri.conf.json) 构建并加载 React 前端。

### 运行 QQ Bot

```bash
cargo run -p robit-qq
```

指定工作目录：

```bash
cargo run -p robit-qq -- --workdir /path/to/project
```

启用全局存储：

```bash
cargo run -p robit-qq -- --global-storage
```

`robit-qq` 会为每个 QQ 群聊或私聊创建独立的 Agent 会话，并通过内联消息进行工具确认（回复"确认"/"同意"/"y"/"yes"或"取消"/"拒绝"/"n"/"no"）。

### 运行飞书 Bot

先在[飞书开放平台](https://open.feishu.cn)完成应用准备（仅支持**企业自建应用**）：

1. 创建企业自建应用，记下 `App ID` / `App Secret`。
2. 在「应用能力」里**添加「机器人」能力**并保存。**这一步漏掉的话 `im.message.receive_v1` 根本不会被推送**——事件订阅配得再对也没用，而且控制台不报错，表现就是"机器人收到了消息却完全不回"。
3. 在「事件与回调 / Events & Callbacks」的订阅方式中选择**使用长连接接收事件**（无需公网回调地址，内网部署可用），并订阅 IM 消息事件（如 `im.message.receive_v1`）。（控制台不同版本该页也叫「事件订阅」，以实际页名为准——真机核对。）
4. 为应用开通 **`im:message`**（接收/发送消息）与 **`im:resource`**（读取消息中的图片/文件资源）权限，然后发布版本使配置生效。
   > 回合"正在处理"状态（给触发消息贴一枚表情回复，缺省开）**不需要新增权限**——`im:message` 已覆盖表情回复的加与撤（已真机确认）。飞书没有原生 typing 接口，所以这一端用表情渲染；要关掉配 `typing = false`。

凭据写入 `.robit/config.toml`；`app_secret` 支持 `${ENV_VAR}` 替换，密钥建议放在 `.robit/.env`：

```toml
# .robit/config.toml
[channels.feishu_bot]
app_id = "cli_xxxxxxxxx"
app_secret = "${FEISHU_APP_SECRET}"   # 从环境变量解析
```

```bash
# .robit/.env
FEISHU_APP_SECRET=your-app-secret
```

然后启动：

```bash
cargo run -p robit-feishu -- --workdir /path/to/project
```

`robit-feishu` 会通过长连接收取事件，为每个飞书单聊/群聊创建独立的 Agent 会话。回复是飞书交互卡片：完整渲染 Markdown（含表格、代码块），多工具回合中**同一条卡片原地增长**（卡片 `PATCH` 编辑），不再刷屏多条消息；工具确认与 QQ 相同（内联关键字）。群聊回复带 @提问人 前缀。媒体：入站图片/文件自动下载到 `media/` 交给 Agent；出站上传前**本地预检**——图片 ≤10MB、文件 ≤30MB，超限直接报错、不发上传请求。

**回答超过一张卡片的容量（约 7400 字）时不会截断**：多余的尾巴会自动改发成后续卡片，每张首行标注「（接上条）」，最多 3 张；同一回合反复刷新会原地更新这批续卡，不会每次刷屏。也就是说一条长答案可能是 1～3 条消息，但**内容总是完整的**。

> **单实例告警**：飞书长连接推送是**集群模式、不广播**——同一 `app_id` 若并行跑多个实例，事件只会被其中一台收到（设计约束 C1）。进程内的目录锁只挡同 workdir 重复启动，挡不住跨目录/跨机器共用凭据；`robit-feishu` 启动时会 WARN 提醒。请勿用同一套凭据起第二个实例（如生产 + 调试）。

**入站媒体默认落盘且永不清理。** 收到的每一张图片/文件都会被下到 `<workdir>/.robit/media/`，而 `[app.bot.media]` 出厂是关闭状态（`retention_days = 0`、`max_files = 0` = 永久保留），所以一个活跃的群会把这个目录无限撑大。长期部署请配一条清理策略：

```toml
[app.bot.media]
retention_days = 14   # 按 mtime 删除超过 N 天的媒体（0 = 不清理）
max_files = 2000      # 只保留最新 N 个文件（0 = 不限）
```

**退出码**。每种终局各有自己的码，运维不必 grep 日志就能分诊：

| 码 | 含义 | 重启有用吗 |
| --- | --- | --- |
| `0` | 正常停止（Ctrl+C / SIGTERM） | 不适用 |
| `1` | 第二次 Ctrl+C 强退 | 无用——有人主动要的 |
| `111` | 工作目录被另一个实例锁住 | 无用——另一个实例还在跑 |
| `112` | 缺配置 / 配置非法 / 首次连接失败 | 无用——要改 config.toml |
| `203` | 长连接被永久拒绝，supervisor 已放弃重连 | **可能有用**——换凭据或平台恢复之后 |

正因为做了分流，**不要**无脑上 `Restart=on-failure`：它连 `111`/`112` 一起拉起，配置没填对时就是一场纯重启风暴。推荐 `Restart=always` 配合理的 `RestartSec`；若坚持 `on-failure`，请在 `ExecStopPost` 里按码分诊。（`1` 刻意留给强退，所以人为停止永远不会被误判成崩溃。）

## 配置

robit 使用统一配置文件 `config.toml`。加载顺序为：

1. `workdir/.robit/config.toml` 或当前目录 `.robit/config.toml`
2. `~/.robit/config.toml`

API Key 支持 `${ENV_VAR}` 环境变量替换。程序会自动尝试加载 `~/.robit/.env`。

> **toml 注意**：`default_model`、`default_image_model`、`default_vision_model` 等顶层键必须出现在任何 `[section]`（如 `[providers.*]`、`[app]`）**之前**。若把顶层键放在 `[[providers.*.models]]` 数组项之后，toml 会把它当作该 model 的字段，导致顶层读取不到而被忽略。

最小配置示例：

```toml
default_model = "deepseek/deepseek-chat"
# default_image_model = "wanxiang/wan2.7-image"  # 可选，顶层键，启用 generate_image 工具
# default_vision_model = "qwen/qwen-vl-max"      # 可选，顶层键，主模型不支持图片时启用 read_image 工具

[providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
api_key = "${DEEPSEEK_API_KEY}"

[[providers.deepseek.models]]
id = "deepseek-chat"
name = "DeepSeek Chat"
context_window = 65536
max_tokens = 4096
temperature = 0.0
supports_tools = true

[app]
log_level = "INFO"
max_steps = 10                        # 单回合 LLM 调用步数上限（默认 20；0 视为未配置）。与 [app.context] max_tool_calls_per_turn（回合内工具调用总数，默认 30）是两套独立闸门
enabled_tools = ["read", "bash", "edit", "write", "grep", "find", "ls"]
auto_approve = false
global_storage = false  # true 时 GUI 会话存储到 ~/.robit/memory/robit.db

[app.context]
max_output_lines = 500
max_output_bytes = 51200
reserve_ratio = 0.2
truncation_ratio = 0.7
min_keep_rounds = 3
token_safety_margin = 1.3
compression_enabled = true
compression_token_threshold = 5000
max_tool_calls_per_turn = 30

# 图片生成提供商配置（可选，用于 generate_image 工具）
# [image_providers.wanxiang]
# name = "通义万相"
# base_url = "https://dashscope.aliyuncs.com/api/v1"
# api_key = "${DASHSCOPE_API_KEY}"
# protocol = "dashscope"   # dashscope | openai
# mode = "async"           # sync | async（仅 dashscope 有效）
#
# [[image_providers.wanxiang.models]]
# id = "wan2.7-image"
# name = "万相2.7"

# QQ Bot 配置（使用 robit-qq 时需要）
[channels.qq_bot]
app_id = "your-app-id"
app_secret = "${QQ_BOT_SECRET}"

# 飞书 Bot 配置（使用 robit-feishu 时需要；见上文「运行飞书 Bot」的应用准备）
# app_secret 支持 ${ENV_VAR} 替换；同一 app_id 只能跑一个实例（长连接不广播）
[channels.feishu_bot]
app_id = "cli_xxxxxxxxx"
app_secret = "${FEISHU_APP_SECRET}"
# edit_min_interval_ms = 250                    # 顶层键：per-message 编辑节拍（对齐单卡 5 QPS）
# [channels.feishu_bot.rate_limit]              # 出站限流（缺省即启用，全部可选；键名写错会被静默忽略）
# min_interval_ms = 250                         # per-chat 相邻两条最小间隔
# window_sends = 20                             # per-chat 滑动窗口条数
# window_secs = 30                              # per-chat 滑动窗口秒数
# cooldown_secs = 15                            # 真机报频控后的本地冷却建议值
# max_wait_ms = 5000                            # 必达出站最长排队时间

# Bot 平台共享配置（可选）
[app.bot]
auto_approve = false
confirm_timeout_secs = 60
session_timeout_minutes = 30

[app.bot.confirm_keywords]
approve = ["确认", "同意", "yes", "y", "approve", "ok", "允许"]
reject = ["取消", "拒绝", "no", "n", "reject", "cancel", "deny"]
```

可在 `~/.robit/.env` 中保存密钥：

```bash
DEEPSEEK_API_KEY=your-api-key
```

## TUI 快捷操作

启动 `robit` 后，可直接输入自然语言任务，也可以使用以下命令：

| 命令 | 说明 |
| --- | --- |
| `/exit`、`/quit` | 退出程序 |
| `/clear` | 清空当前对话历史 |
| `/model` | 显示当前模型 |
| `/tools` | 显示启用的工具数量 |
| `/skills` | 显示可用技能 |
| `/scroll` | 切换滚动浏览模式 |

键盘操作：

- `Enter`：发送消息
- `Tab`：切换单行/多行输入
- `Ctrl+J`：多行模式下发送消息
- `Ctrl+C`：Agent 忙碌时取消当前任务
- `Ctrl+D`：退出程序
- `F8`：切换滚动模式
- `Y` / `N`：确认或拒绝需要确认的工具调用

## 工具系统

内置工具包括：

| 工具 | 说明 |
| --- | --- |
| `read` | 读取文件内容，支持输出截断 |
| `read_image` | 调用视觉模型识别图片并返回文本描述（需配置 `default_vision_model`；仅当主模型不支持图片输入时注册） |
| `bash` | 执行 Shell 命令 |
| `write` | 创建或覆盖文件 |
| `edit` | 精确查找替换 |
| `grep` | 搜索文件内容 |
| `find` | 按模式查找文件 |
| `ls` | 列出目录内容 |
| `generate_image` | 文生图（异步执行；需配置 `image_providers` + `default_image_model`） |
| `query_task` | 查询异步后台任务状态，始终启用 |
| `load_skill` | 加载技能内容，始终启用 |

`read`、`load_skill`、`query_task` 以及 memory/history 工具会始终注册。其他工具可通过 `[app].enabled_tools` 控制。`generate_image` 需配置 `image_providers` + `default_image_model`。`read_image` 需配置 `default_vision_model`（指向普通 `providers` 中 `supports_images = true` 的模型），且仅当主模型不支持图片输入时注册。

## 技能系统

技能是 Markdown/YAML 文件形式的提示词模板，可放在：

```text
~/.robit/skills/
.robit/skills/
```

TUI 中可以通过 `/skills` 查看已加载技能。技能文件格式和注册机制详见 [docs/architecture.md](docs/architecture.md)。

## 发布版本

预编译二进制包可在 [GitHub Releases](https://github.com/leexgone/robit/releases) 下载。每个发布版本包含适用于 Linux、macOS 和 Windows 的 CLI 和 GUI 包。

### CLI（终端版）

| 平台 | 资产 | 说明 |
| --- | --- | --- |
| Linux x86_64 | `robit-linux-x86_64.tar.gz` | 解压后运行 `./robit` |
| macOS (Apple Silicon) | `robit-macos-aarch64.tar.gz` | 解压后运行 `./robit` |
| Windows x86_64 | `robit-windows-x86_64.zip` | 解压后运行 `robit.exe` |

### GUI（桌面版）

| 平台 | 资产 | 说明 |
| --- | --- | --- |
| Linux | `Robit_*_amd64.AppImage` | 便携版，无需安装 |
| Linux (Debian/Ubuntu) | `Robit_*_amd64.deb` | `sudo dpkg -i Robit_*.deb` |
| Linux (Fedora/RHEL) | `Robit-*.x86_64.rpm` | `sudo rpm -i Robit-*.rpm` |
| macOS (Apple Silicon) | `Robit_*_aarch64.dmg` | 打开后拖入 Applications |
| Windows | `Robit_*_x64-setup.exe` | 运行安装程序 |
| Windows (MSI) | `Robit_*_x64_en-US.msi` | 企业部署 |

### 从源码安装

- `robit-ai`、`robit-agent`：适合发布到 crates.io，供 Rust 项目依赖。
- `robit`：终端程序，适合发布到 crates.io，用户可通过 `cargo install robit` 安装。
- `robit-gui`：桌面 GUI 更适合通过 GitHub Releases、官网、Homebrew Cask、Winget、Scoop、AppImage、deb/rpm、dmg/msi 等渠道分发。

## 文档

- [docs/architecture.md](docs/architecture.md)：Agent 运行时、Frontend trait、工具系统、技能系统和上下文管理
- [docs/protocol.md](docs/protocol.md)：消息结构与 Agent 事件定义
- [docs/roadmap.md](docs/roadmap.md)：阶段路线图
- [docs/plans/phase2-implementation.md](docs/plans/phase2-implementation.md)：Agent 运行时实现计划
- [docs/superpowers/specs/2026-06-18-robit-chatbot-qq-design.md](docs/superpowers/specs/2026-06-18-robit-chatbot-qq-design.md)：robit-chatbot & robit-qq 设计规格
- [docs/superpowers/2026-06-11-robit-gui-progress.md](docs/superpowers/2026-06-11-robit-gui-progress.md)：GUI 开发进度

## 当前状态

robit 目前处于早期开发阶段。核心 LLM API、Agent 运行时和 TUI 前端已具备基本可用能力；GUI 前端正在迭代中。接口、配置格式和发布方式在正式版本前仍可能调整。

## License

本项目采用 [Apache License 2.0](LICENSE) 授权。

Apache-2.0 允许使用、复制、修改和分发本项目代码，也允许用于商业用途；分发时需保留版权声明和许可证文本，并遵守许可证中的专利授权、NOTICE 等相关条款。
