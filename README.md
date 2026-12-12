# robit

robit (robo it) is an LLM-powered AI automation agent framework. It provides an extensible agent runtime, terminal UI, desktop GUI, unified multi-provider LLM API, and configurable tool and skill systems.

This repository is a Rust monorepo focused on personal automation, programming assistance, and multi-frontend agent experiments.

## Features

- **Unified LLM configuration**: Connect to OpenAI-compatible providers such as DeepSeek and QWen.
- **Agent runtime**: Event-driven loop with streaming output, tool calls, user confirmation, and progressive context management (output truncation → segmented history compression with merge and bounded discard → LLM summary generation).
- **Terminal frontend**: The `robit` TUI is built with `ratatui` and `crossterm`, and supports Windows, Linux, and macOS.
- **Desktop GUI**: `robit-gui` is built with Tauri v2 and React for a native desktop experience.
- **Multi-session Bot framework**: `robit-chatbot` provides platform-agnostic Bot infrastructure with independent Agent sessions per chat.
- **QQ Bot frontend**: `robit-qq` implements QQ Official Bot integration (WebSocket gateway + HTTP messaging), supporting both group and private chats.
- **WeChat Bot frontend**: `robit-wechat` implements the official WeChat iLink Bot channel (long-poll messaging, QR-code login, encrypted CDN media) for 1:1 chats.
- **Feishu/Lark Bot frontend**: `robit-feishu` implements the official Feishu Open Platform channel (events over a WebSocket long connection — no public webhook needed; interactive-card replies with full Markdown that grow **in place** via card `PATCH` edits; media upload/download). Run only **one instance per `app_id`** (Feishu long connections are cluster mode and do not broadcast).
- **Web frontend bridge**: `robit-web` provides an official JSON wire schema for `AgentEvent`, a broadcast fan-out `Frontend` with tool-confirmation slots, and a message-injection contract for web hosts (axum/actix/…).
- **Tool system**: Built-in tools include `read`, `bash`, `write`, `edit`, `grep`, `find`, and `ls`; tools can be enabled or disabled through configuration.
- **Skill system**: Load predefined prompt templates from Markdown/YAML files and trigger them with slash commands.
- **Project/global configuration**: Project-local `.robit/config.toml` can override the global `~/.robit/config.toml`.

## Repository Layout

```text
crates/
  robit-ai       # Multi-provider LLM API and configuration loading
  robit-agent    # Agent runtime, tool system, skill system, Frontend trait
  robit-tui      # Terminal frontend; crate/package name and binary command are robit
  robit-gui      # Desktop GUI frontend (Tauri v2 + React)
  robit-chatbot  # Multi-session Bot infrastructure (PlatformAdapter trait, ChatbotManager)
  robit-qq       # QQ Official Bot frontend (WebSocket + HTTP API), binary command robit-qq
  robit-wechat   # WeChat iLink Bot frontend (long-poll + HTTP API), binary command robit-wechat
  robit-feishu   # Feishu/Lark Bot frontend (long-connection events + card PATCH edits), binary command robit-feishu
  robit-web      # Web frontend bridge (AgentEvent JSON schema, SSE/WS-ready Frontend, confirmation slots)
docs/            # Architecture, protocol, roadmap, and implementation plans
```

## Installation and Usage

### Prerequisites

- Rust stable toolchain
- For `robit-gui`: Node.js, npm, and the Tauri platform prerequisites
- An API key for an OpenAI-compatible model provider, such as DeepSeek or QWen

### Clone and Build

```bash
git clone https://github.com/leexgone/robit.git
cd robit
cargo check --workspace
```

### Run the Terminal App

```bash
cargo run -p robit
```

Specify a working directory:

```bash
cargo run -p robit -- --workdir /path/to/project
```

Auto-approve tool calls:

```bash
cargo run -p robit -- --auto-approve
```

Install locally from this checkout:

```bash
cargo install --path crates/robit-tui
robit
```

> After publishing to crates.io, the intended installation command is `cargo install robit`.

### Run the Desktop GUI

```bash
cargo run -p robit-gui
```

By default, GUI session history is stored at `<workdir>/.robit/memory/robit.db`. Use global storage when you want all projects to share one session database:

```bash
cargo run -p robit-gui -- --global-storage
```

With global storage enabled, the GUI uses `~/.robit/memory/robit.db`.

The GUI frontend builds and loads the React app according to [crates/robit-gui/tauri.conf.json](crates/robit-gui/tauri.conf.json).

### Run the QQ Bot

```bash
cargo run -p robit-qq
```

Specify a working directory:

```bash
cargo run -p robit-qq -- --workdir /path/to/project
```

Enable global storage:

```bash
cargo run -p robit-qq -- --global-storage
```

`robit-qq` creates an independent Agent session for each QQ group or private chat, and supports inline tool confirmation (reply "确认"/"同意"/"y"/"yes" or "取消"/"拒绝"/"n"/"no").

### Run the WeChat Bot

First, log in once with a QR scan (the long-lived `bot_token` is saved to `{workdir}/.robit/wechat-state.json`):

```bash
cargo run -p robit-wechat -- login
```

Then start the bot:

```bash
cargo run -p robit-wechat -- --workdir /path/to/project
```

`robit-wechat` speaks the official WeChat iLink Bot channel (long-poll `getUpdates`; no public webhook needed, so intranet deployments work) and creates an independent Agent session per WeChat peer. Tool confirmation works the same as QQ. Media (images/videos/files/voice) is downloaded and decrypted from the encrypted WeChat CDN automatically; run `robit-wechat login` again if the token ever goes stale (errcode -14).

### Run the Feishu Bot

Real-machine prerequisites on the [Feishu Open Platform](https://open.feishu.cn) (enterprise self-built app only):

1. Create a **企业自建应用** (self-built application) and note its `App ID` / `App Secret`.
2. Under **应用能力 / App Features**, **add the 「机器人」(Bot) capability** and save. **Without it, `im.message.receive_v1` is never pushed at all** — the event subscription can be perfectly configured and still deliver nothing, the console shows no error, and the symptom is "the bot clearly got my message but never replies".
3. In the app's **事件与回调 / Events & Callbacks** settings, choose **使用长连接接收事件** ("receive events over the WebSocket long connection" — no public callback URL needed, works behind NAT) and subscribe to the IM message event (e.g. `im.message.receive_v1`). (This page is also labelled **事件订阅 / Event Subscriptions** in some console versions; go by the page you actually see — to be confirmed on a real tenant.)
4. Grant the bot the **`im:message`** (send/receive messages) and **`im:resource`** (download message resources such as images and files) permissions, then publish a released version of the app.
   > The per-turn "processing" state (a reaction badge on the message that triggered the turn, on by default) needs **no extra permission** — `im:message` already covers adding and removing reactions (confirmed against a real tenant). Feishu exposes no typing-status endpoint at all, which is why this platform renders the busy signal as a reaction; set `typing = false` to opt out.

Keep the secret out of the config file — `app_secret` supports `${ENV_VAR}` substitution, so put it in `.robit/.env` (or the environment):

```toml
# .robit/config.toml
[channels.feishu_bot]
app_id = "cli_xxxxxxxxx"
app_secret = "${FEISHU_APP_SECRET}"   # resolved from the environment
```

```bash
# .robit/.env
FEISHU_APP_SECRET=your-app-secret
```

Then start the bot:

```bash
cargo run -p robit-feishu -- --workdir /path/to/project
```

`robit-feishu` receives events over the long connection (no public URL, intranet-friendly) and creates an independent Agent session per Feishu chat (1:1 or group). Replies are Feishu interactive cards that render full Markdown — tables included — and **grow in place** via card edits (`PATCH`), so a multi-tool turn stays one message; tool confirmation works the same as QQ (inline keywords). In group chats the reply is prefixed with an @mention of the asking user. Media: inbound images/files are downloaded to `media/` for the Agent, outbound images/files upload via the bot's own app — locally pre-checked (images ≤ 10 MB, files ≤ 30 MB; over the limit the upload is rejected **without sending any request**).

**An answer longer than one card holds (~7,400 characters) is not truncated**: the remainder is automatically delivered as continuation cards, each headed with "（接上条）" ("continued"), up to 3 cards per turn. Later flushes of the same turn update that chain in place instead of posting a fresh stack. A long answer may therefore be 1–3 messages, but the content is always complete.

> **One instance per app_id.** Feishu long-connection delivery is cluster mode, **not** broadcast: when several processes share one `app_id`, exactly one connection receives each event (design constraint C1). `robit-feishu` warns about this at startup — its directory lock only guards two instances inside the same workdir, not cross-machine duplicates. Do not point a second deployment (e.g. staging) at the same app credentials.

**Inbound media is written to disk and never cleaned up by default.** Every inbound image/file the bot receives is downloaded under `<workdir>/.robit/media/`, and `[app.bot.media]` ships with retention switched off (`retention_days = 0`, `max_files = 0` = keep forever), so a busy group chat grows that directory without bound. Set a policy on any long-lived deployment:

```toml
[app.bot.media]
retention_days = 14   # delete media older than N days by mtime (0 = never clean)
max_files = 2000      # keep only the newest N files (0 = unlimited)
```

**Exit codes.** Each terminal outcome has its own code, so an orchestrator can triage without grepping logs:

| Code | Meaning | Does restarting help? |
| --- | --- | --- |
| `0` | Clean stop (Ctrl+C / SIGTERM) | n/a |
| `1` | Second Ctrl+C forced quit | No — someone asked for it |
| `111` | Working directory is locked by another instance | No — the other instance is running |
| `112` | Missing/invalid `config.toml`, or the first connection attempt failed | No — fix the configuration |
| `203` | Long connection permanently refused; supervisor gave up reconnecting | **Maybe** — after credentials or a platform outage are fixed |

Because of this split, **do not** use `Restart=on-failure` blindly: it also relaunches on `111` and `112`, which is a pure restart storm while the config is still wrong. Prefer `Restart=always` with a sane `RestartSec`; if you want restarts only for the case where a restart can actually help, keep `Restart=no` and triage on the code yourself (e.g. an `ExecStopPost` script that relaunches only on `203`). (`1` is deliberately reserved for the forced quit, so a deliberate stop never looks like a crash.)

## Configuration

robit uses a unified `config.toml` file. The lookup order is:

1. `workdir/.robit/config.toml` or `.robit/config.toml` in the current directory
2. `~/.robit/config.toml`

API keys support `${ENV_VAR}` substitution. robit also attempts to load `~/.robit/.env` automatically.

> **toml note**: top-level keys such as `default_model`, `default_image_model` and `default_vision_model` must appear **before** any `[section]` (e.g. `[providers.*]`, `[app]`). Placing a top-level key after a `[[providers.*.models]]` array entry silently attaches it to that model instead of the root, and it will be ignored.

Minimal configuration example:

```toml
default_model = "deepseek/deepseek-chat"
# default_image_model = "wanxiang/wan2.7-image"  # optional, top-level, enables generate_image
# default_vision_model = "qwen/qwen-vl-max"      # optional, top-level, enables read_image
                                                 # when the main model cannot see images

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
max_steps = 10                        # per-turn LLM step cap (default 20; 0 = unset). Separate gate from [app.context] max_tool_calls_per_turn (tool calls per turn, default 30)
enabled_tools = ["read", "bash", "edit", "write", "grep", "find", "ls"]
auto_approve = false
global_storage = false  # true stores GUI sessions in ~/.robit/memory/robit.db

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

# Image generation providers (optional, used by the generate_image tool)
# [image_providers.wanxiang]
# name = "通义万相"
# base_url = "https://dashscope.aliyuncs.com/api/v1"
# api_key = "${DASHSCOPE_API_KEY}"
# protocol = "dashscope"   # dashscope | openai
# mode = "async"           # sync | async (dashscope only)
#
# [[image_providers.wanxiang.models]]
# id = "wan2.7-image"
# name = "万相2.7"

# QQ Bot configuration (required when using robit-qq)
[channels.qq_bot]
app_id = "your-app-id"
app_secret = "${QQ_BOT_SECRET}"

# WeChat Bot configuration (optional — `robit-wechat login` stores the token
# in .robit/wechat-state.json; set bot_token here only to override, e.g. CI)
# [channels.wechat_bot]
# bot_token = "${WECHAT_BOT_TOKEN}"

# Feishu Bot configuration (required when using robit-feishu). app_secret
# supports ${ENV_VAR}; see "Run the Feishu Bot" for the Open Platform setup.
# One instance per app_id — Feishu long connections do not broadcast events.
[channels.feishu_bot]
app_id = "cli_xxxxxxxxx"
app_secret = "${FEISHU_APP_SECRET}"
# edit_min_interval_ms = 250                    # top-level per-message edit beat (5 QPS per card)
# [channels.feishu_bot.rate_limit]              # outbound throttling (on by default, all optional)
# min_interval_ms = 250                         # per-chat send beat
# window_sends = 20                             # per-chat sliding window count
# window_secs = 30                              # per-chat sliding window seconds
# cooldown_secs = 15                            # local cooldown suggestion after a 429
# max_wait_ms = 5000                            # max queue time for must-deliver sends

# Bot platform shared configuration (optional)
[app.bot]
auto_approve = false
confirm_timeout_secs = 60
session_timeout_minutes = 30

[app.bot.confirm_keywords]
approve = ["确认", "同意", "yes", "y", "approve", "ok", "允许"]
reject = ["取消", "拒绝", "no", "n", "reject", "cancel", "deny"]
```

Store secrets in `~/.robit/.env`:

```bash
DEEPSEEK_API_KEY=your-api-key
```

## TUI Commands and Shortcuts

After starting `robit`, enter natural-language tasks directly or use slash commands:

| Command | Description |
| --- | --- |
| `/exit`, `/quit` | Exit the application |
| `/clear` | Clear the current conversation history |
| `/model` | Show the current model |
| `/tools` | Show the number of enabled tools |
| `/skills` | Show available skills |
| `/scroll` | Toggle scroll browsing mode |

Keyboard shortcuts:

- `Enter`: send message
- `Tab`: toggle single-line/multi-line input
- `Ctrl+J`: send message in multi-line mode
- `Ctrl+C`: cancel the current task while the agent is busy
- `Ctrl+D`: exit the application
- `F8`: toggle scroll mode
- `Y` / `N`: approve or reject a tool call that requires confirmation

## Tool System

Built-in tools:

| Tool | Description |
| --- | --- |
| `read` | Read file contents with output truncation |
| `read_image` | Describe an image via a vision model and return the text (requires `default_vision_model`; registered only when the main model lacks image support) |
| `bash` | Execute shell commands |
| `write` | Create or overwrite files |
| `edit` | Perform exact find-and-replace edits |
| `grep` | Search file contents |
| `find` | Find files by pattern |
| `ls` | List directory contents |
| `generate_image` | Generate images from text (async; requires `image_providers` + `default_image_model`) |
| `query_task` | Query async background task status; always enabled |
| `load_skill` | Load skill content; always enabled |

`read`, `load_skill`, `query_task`, and the memory/history tools are always registered. Other tools can be controlled through `[app].enabled_tools`. `generate_image` requires `image_providers` + `default_image_model` configuration. `read_image` requires `default_vision_model` (a `supports_images = true` model in the regular `providers` section) and is registered only when the main model does not support image inputs.

## Skill System

Skills are prompt templates stored as Markdown/YAML files. They can be placed in:

```text
~/.robit/skills/
.robit/skills/
```

Use `/skills` in the TUI to inspect loaded skills. See [docs/architecture.md](docs/architecture.md) for the skill file format and registration mechanism.

## Releases

Pre-built binaries are available on [GitHub Releases](https://github.com/leexgone/robit/releases). Each release includes CLI and GUI packages for Linux, macOS, and Windows.

### CLI (Terminal)

| Platform | Asset | Notes |
| --- | --- | --- |
| Linux x86_64 | `robit-linux-x86_64.tar.gz` | Extract and run `./robit` |
| macOS (Apple Silicon) | `robit-macos-aarch64.tar.gz` | Extract and run `./robit` |
| Windows x86_64 | `robit-windows-x86_64.zip` | Extract and run `robit.exe` |

### GUI (Desktop)

| Platform | Asset | Notes |
| --- | --- | --- |
| Linux | `Robit_*_amd64.AppImage` | Portable, no installation required |
| Linux (Debian/Ubuntu) | `Robit_*_amd64.deb` | `sudo dpkg -i Robit_*.deb` |
| Linux (Fedora/RHEL) | `Robit-*.x86_64.rpm` | `sudo rpm -i Robit-*.rpm` |
| macOS (Apple Silicon) | `Robit_*_aarch64.dmg` | Open and drag to Applications |
| Windows | `Robit_*_x64-setup.exe` | Run the installer |
| Windows (MSI) | `Robit_*_x64_en-US.msi` | Enterprise deployment |

### From Source

- `robit-ai` and `robit-agent`: suitable for crates.io as Rust library crates.
- `robit` (TUI): install with `cargo install robit`.
- `robit-gui`: better distributed through GitHub Releases, a website, Homebrew Cask, Winget, Scoop, AppImage, deb/rpm, dmg/msi, or similar desktop distribution channels.

## Documentation

- [docs/architecture.md](docs/architecture.md): agent runtime, Frontend trait, tool system, skill system, and context management
- [docs/protocol.md](docs/protocol.md): message structures and agent events
- [docs/roadmap.md](docs/roadmap.md): project roadmap
- [docs/plans/phase2-implementation.md](docs/plans/phase2-implementation.md): agent runtime implementation plan
- [docs/superpowers/specs/2026-06-18-robit-chatbot-qq-design.md](docs/superpowers/specs/2026-06-18-robit-chatbot-qq-design.md): robit-chatbot & robit-qq design specification
- [docs/superpowers/2026-06-11-robit-gui-progress.md](docs/superpowers/2026-06-11-robit-gui-progress.md): GUI development progress

## Project Status

robit is in early development. The core LLM API, agent runtime, and TUI frontend are already usable at a basic level; the GUI frontend is still being iterated on. APIs, configuration format, and release strategy may change before a stable release.

## License

This project is licensed under the [Apache License 2.0](LICENSE).

Apache-2.0 allows use, copy, modification, and distribution, including commercial use. When redistributing, preserve the copyright notice and license text, and comply with the patent grant, NOTICE, and other terms of the license.
