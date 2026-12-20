//! Configuration loading for config.toml.
//!
//! Loads a single unified config file from:
//!   1. `cwd/.robit/config.toml` (project-local, highest priority)
//!   2. `~/.robit/config.toml`   (global fallback)
//!
//! Configuration format uses a providers + models structure:
//! ```toml
//! default_model = "deepseek/deepseek-chat"
//!
//! [providers.deepseek]
//! name = "DeepSeek"
//! base_url = "https://api.deepseek.com/v1"
//! api_key = "${DEEPSEEK_API_KEY}"
//!
//! [[providers.deepseek.models]]
//! id = "deepseek-chat"
//! context_window = 65536
//! ```
//!
//! Environment variable substitution is supported in `api_key` fields via `${ENV_VAR}` syntax.

use serde::Deserialize;
use std::collections::HashMap;
use std::path::PathBuf;

use crate::error::LlmError;

// ============================================================================
// config.toml structures
// ============================================================================

/// Top-level config.toml configuration.
#[derive(Debug, Deserialize)]
pub struct RobitConfig {
    /// Default model in "provider/model" format (e.g. "deepseek/deepseek-chat").
    pub default_model: Option<String>,
    /// Provider definitions keyed by provider name.
    pub providers: HashMap<String, ProviderConfig>,
    /// Application settings.
    pub app: Option<AppConfig>,
    /// Communication channel configurations (QQ Bot, Feishu, etc.).
    #[serde(default)]
    pub channels: Option<ChannelsConfig>,
    /// Default image generation model in "provider/model" format
    /// (e.g. "wanxiang/wan2.7-image-pro"). Only effective when
    /// `image_providers` is also configured.
    pub default_image_model: Option<String>,
    /// Image generation provider definitions, keyed by provider name.
    #[serde(default)]
    pub image_providers: HashMap<String, ImageProviderConfig>,
    /// Default vision model in "provider/model" format (e.g. "qwen/qwen-vl-max"),
    /// used by the `read_image` tool when the main model cannot process images.
    /// The model must be defined in the regular `providers` section.
    pub default_vision_model: Option<String>,
}

/// A single LLM provider (one API endpoint with multiple models).
#[derive(Debug, Deserialize)]
pub struct ProviderConfig {
    /// Display name for the provider (optional).
    pub name: Option<String>,
    /// API base URL (must be OpenAI-compatible).
    pub base_url: String,
    /// API key (supports `${ENV_VAR}` substitution).
    pub api_key: String,
    /// Available models under this provider.
    pub models: Vec<ModelConfig>,
}

/// A single model definition within a provider.
#[derive(Debug, Deserialize)]
pub struct ModelConfig {
    /// Model ID used in API calls (e.g. "deepseek-chat").
    pub id: String,
    /// Display name (optional).
    pub name: Option<String>,
    /// Context window size in tokens (optional).
    pub context_window: Option<u64>,
    /// Maximum output tokens (optional).
    pub max_output_tokens: Option<u64>,
    /// Sampling temperature (optional, runtime parameter).
    pub temperature: Option<f32>,
    /// Maximum completion tokens (optional, runtime parameter).
    pub max_tokens: Option<u32>,
    /// Whether this model supports image inputs (optional, default false).
    pub supports_images: Option<bool>,
    /// Whether this model supports tool calling (optional, default true).
    /// Set to `false` for models that reject the OpenAI function-calling
    /// `tools` parameter (e.g. reasoning-only models).
    pub supports_tools: Option<bool>,
    /// Thinking/reasoning output control (optional, default `auto`).
    /// `on`/`off` inject the `enable_thinking` body field (DashScope-compatible
    /// surfaces, e.g. QWen); `auto` sends nothing extra and keeps behavior
    /// byte-identical to pre-thinking releases. Providers that reject unknown
    /// body fields (e.g. DeepSeek) must stay on `auto`.
    pub thinking: Option<ThinkingMode>,
}

/// Thinking/reasoning output control for a model (config `thinking` field).
///
/// Response-side capture of `delta.reasoning_content` is provider-agnostic and
/// always on (see `crate::stream`); this enum only controls the *request-side*
/// `enable_thinking` field. Some providers (e.g. QWen on DashScope compatible
/// mode) emit thinking increments by default; `on`/`off` make it explicit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingMode {
    /// Do not send `enable_thinking`; keep the request body unchanged.
    #[default]
    Auto,
    /// Send `"enable_thinking": true` to opt into thinking output.
    On,
    /// Send `"enable_thinking": false` to opt out of thinking output.
    Off,
}

// ============================================================================
// Image generation provider config
// ============================================================================

/// Protocol used by an image generation provider.
#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
#[derive(Default)]
pub enum ImageProtocol {
    /// OpenAI-compatible Images API (`POST /images/generations`).
    #[default]
    Openai,
    /// DashScope native protocol (Wanxiang, supports sync/async modes).
    Dashscope,
}


/// Call mode for DashScope image generation.
#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
#[derive(Default)]
pub enum ImageCallMode {
    /// Synchronous call: one request returns the result directly.
    #[default]
    Sync,
    /// Asynchronous call: submit a task, then poll until completion.
    Async,
}


/// A single image generation model definition.
#[derive(Debug, Deserialize, Clone)]
pub struct ImageModelConfig {
    /// Model ID used in API calls (e.g. "wan2.7-image-pro").
    pub id: String,
    /// Display name (optional).
    pub name: Option<String>,
}

/// An image generation provider (one API endpoint with multiple models).
#[derive(Debug, Deserialize, Clone)]
pub struct ImageProviderConfig {
    /// Display name for the provider (optional).
    pub name: Option<String>,
    /// API base URL. For DashScope this includes the `/api/v1` prefix
    /// (e.g. `https://dashscope.aliyuncs.com/api/v1`). For OpenAI-compatible
    /// providers, include the `/v1` prefix (e.g. `https://api.openai.com/v1`).
    /// This mirrors how chat `providers` configure `base_url` - the client
    /// only appends the endpoint path, not a version prefix.
    pub base_url: String,
    /// API key (supports `${ENV_VAR}` substitution).
    pub api_key: String,
    /// Protocol used by this provider (default: openai).
    #[serde(default)]
    pub protocol: ImageProtocol,
    /// Call mode, only effective for `Dashscope` protocol (default: sync).
    #[serde(default)]
    pub mode: ImageCallMode,
    /// Available models under this provider.
    pub models: Vec<ImageModelConfig>,
    /// Polling interval in seconds for async mode (default: 3).
    #[serde(default = "default_poll_interval")]
    pub poll_interval_secs: u64,
    /// Total polling timeout in seconds for async mode (default: 300).
    #[serde(default = "default_poll_timeout")]
    pub poll_timeout_secs: u64,
}

fn default_poll_interval() -> u64 {
    3
}

fn default_poll_timeout() -> u64 {
    300
}

// ============================================================================
// Application config (unchanged from previous version)
// ============================================================================

#[derive(Debug, Deserialize, Default)]
pub struct AppConfig {
    pub log_level: Option<String>,
    /// Whether to log to file (default: false).
    pub log_file: Option<bool>,
    /// Days of daily log files to keep. On startup, `robit-YYYY-MM-DD.log`
    /// files older than this are deleted. `None` = default 14 days; `Some(0)`
    /// disables cleanup (keep all). Only `robit-*.log` files are touched.
    pub log_retention_days: Option<u32>,
    /// 单个回合内的 LLM 调用步数上限（默认 20，见 `robit-agent` 的
    /// `DEFAULT_MAX_LOOP_ITERATIONS`）。一步 = 一次 LLM 调用 + 执行它要的那批工具。
    ///
    /// 与 `ContextConfig::max_tool_calls_per_turn`（回合内**工具调用总数**，默认 30）
    /// 是两套独立闸门：每步只调一个工具时先撞这里，每步并行调多个工具时才可能先撞那边。
    /// `0` 视为未配置（0 步等于不许调用 LLM，几乎肯定是笔误）。
    ///
    /// 历史注脚：本字段自 Phase 2 起就被解析、被 README 推荐，却**没有任何读取点**，
    /// 改它不产生任何效果；现已由 `Agent::with_max_steps` 接线（见 CHANGELOG）。
    pub max_steps: Option<usize>,
    pub enabled_tools: Option<Vec<String>>,
    pub enabled_skills: Option<Vec<String>>,
    pub context: Option<ContextConfig>,
    pub retry: Option<RetryConfig>,
    pub auto_approve: Option<bool>,
    pub global_storage: Option<bool>,
    /// Long-term memory mechanism (default: file).
    pub memory_mode: Option<MemoryMode>,
    /// Bot platform settings (shared across Bot frontends).
    pub bot: Option<BotConfig>,
    /// Scheduled-task settings (`[app.schedule]`). Absent = disabled:
    /// no schedule tools registered, no scheduler loop started.
    pub schedule: Option<ScheduleConfig>,
    /// Subagent settings (`[app.subagent]`).
    ///
    /// **Absent = ENABLED** — unlike every other opt-in section here. That is a
    /// deliberate break with the repo's "new capability defaults off, unconfigured
    /// behavior is byte-for-byte unchanged" discipline, made per the user's call
    /// (subagent RFC decision D4). Consequences that were accepted with it: every
    /// existing deployment's system prompt gains four tool schemas plus a
    /// delegation-discipline section, and the model gains a new way to misbehave.
    /// The escape hatch is `enabled = false`, which registers nothing and appends
    /// nothing. See CHANGELOG for the user-facing note.
    pub subagent: Option<SubAgentConfig>,
}

/// Selector for `[app.subagent]` — deliberately tiny.
///
/// Quotas (parallel cap, timeout, report size) are **compile-time constants** in
/// `robit_agent::tool::subagent`, not config keys: the user asked for a subagent
/// that is "just a clone of the main agent's capabilities" with no role/config
/// surface (RFC decisions D5 + §5.6). Adding knobs here would be the first step
/// back toward the role system that was rejected.
#[derive(Debug, Deserialize, Default, Clone)]
pub struct SubAgentConfig {
    /// Master switch. `None` (i.e. the section is absent, or the key is unset)
    /// means **on**. `Some(false)` disables: no `subagent*` tools registered,
    /// no prompt section appended, host does not attach the context.
    pub enabled: Option<bool>,
    /// In-flight subagent cap. Default 4; `0` is treated as unset (a cap of 0
    /// would make the tool useless, almost certainly a typo). Clamped to a
    /// ceiling by the implementation, not here.
    ///
    /// **Scope is per Agent instance** — i.e. per TUI session, per GUI session,
    /// per Bot chat. With N live sessions the process-wide ceiling is
    /// `N × max_parallel`, which is why this is not a global budget by default.
    /// The reason a ceiling exists at all: every finished child sends one
    /// message over `done_tx` (capacity 32) whose `send().await` blocks the
    /// producer, and the Agent's exit drain only waits 5s before results are
    /// logged as permanently lost. See `robit_agent::tool::subagent`.
    pub max_parallel: Option<usize>,
    /// Wall-clock limit for one subagent, seconds. Default 900.
    ///
    /// **`0` = no timeout** (not "unset"), matching the convention of the other
    /// limit-style keys in this file (`max_output_bytes`, `typing_hold_secs`,
    /// `max_media_bytes`). An unlimited subagent is still bounded by two things:
    /// the parent's `/stop` and the parent Agent being dropped (bot session
    /// expiry), which cascades into the child. What `0` gives up is the guarantee
    /// that a wedged child stops burning tokens on its own.
    pub timeout_secs: Option<u64>,
    /// Write each finished subagent's full process to a JSONL transcript under
    /// `<working_dir>/.robit/subagents/<yyyymmdd>/<id>.jsonl`. **Default false** —
    /// unlike `enabled`, this follows the repo's normal "new capability is off until
    /// asked for" rule, because it writes files into the user's workspace.
    ///
    /// Why the flag exists at all: a child's live view is only milestone lines
    /// (capped at `MAX_ACTIVITY_EVENTS`), so a report that looks wrong is otherwise
    /// unexplainable after the fact. Old date directories are pruned on write.
    pub dump_transcripts: Option<bool>,
}

/// Resolve the subagent switch with the D4 default applied.
///
/// Single source of truth so no host re-derives "absent means on" and gets it
/// backwards (the schedule section inverts this, and that inversion is the trap).
pub fn resolve_subagent_enabled(config: &RobitConfig) -> bool {
    config
        .app
        .as_ref()
        .and_then(|a| a.subagent.as_ref())
        .and_then(|s| s.enabled)
        .unwrap_or(true)
}

/// Raw `[app.subagent] max_parallel` value, **without defaulting or clamping**.
///
/// Deliberately returns `Option`: per the repo's split (see `RateLimitSection`'s
/// doc — "the resolving/validating code lives with the implementation"), the
/// default, the `0`-means-unset rule and the ceiling all belong to
/// `robit_agent::tool::subagent::SubAgentGroup`, which owns the semaphore and can
/// WARN at the point of use. Keeping a second copy of those numbers here is how
/// two sources of truth get born.
pub fn resolve_subagent_max_parallel(config: &RobitConfig) -> Option<usize> {
    config
        .app
        .as_ref()
        .and_then(|a| a.subagent.as_ref())
        .and_then(|s| s.max_parallel)
}

/// Raw `[app.subagent] timeout_secs`, **without defaulting**.
///
/// Same split as [`resolve_subagent_max_parallel`]: the default (900s) and the
/// "`0` = unlimited" interpretation live with the implementation
/// (`robit_agent::tool::subagent`), which owns the timer and can WARN there.
pub fn resolve_subagent_timeout_secs(config: &RobitConfig) -> Option<u64> {
    config
        .app
        .as_ref()
        .and_then(|a| a.subagent.as_ref())
        .and_then(|s| s.timeout_secs)
}

/// `[app.subagent] dump_transcripts` — 是否把每个子智能体的完整过程落成 JSONL。
///
/// 缺省 **false**：这条走的是仓库「新能力缺省 off、不配置行为逐字节不变」的常规口径，
/// **不是** `enabled` 那种有意破例。开启后每次子任务会往
/// `<working_dir>/.robit/subagents/<yyyymmdd>/<id>.jsonl` 写一份过程记录，用于远程部署
/// 事后诊断（子过程默认只有里程碑行，看不到全量）。
pub fn resolve_subagent_dump(config: &RobitConfig) -> bool {
    config
        .app
        .as_ref()
        .and_then(|a| a.subagent.as_ref())
        .and_then(|s| s.dump_transcripts)
        .unwrap_or(false)
}

/// Selector for the `[app] memory_mode` long-term memory mechanism.
///
/// - `tools`: register SQLite memory tools (memorize/recall/forget/list_memories).
/// - `file`: file-based memory mechanism — `memory.md` and daily files
///   `memory-YYYY-MM-DD.md` under the memory directory; the main memory
///   content is injected into the system prompt.
/// - `off`: no memory mechanism is enabled.
///
/// Defaults to `file` (memory tools disabled by default).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemoryMode {
    Tools,
    File,
    Off,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ContextConfig {
    pub max_output_lines: Option<usize>,
    pub max_output_bytes: Option<usize>,
    pub reserve_ratio: Option<f32>,
    /// Fraction of max_tokens at which truncation triggers (default 0.7).
    /// Lower = earlier truncation, more headroom for estimation errors.
    pub truncation_ratio: Option<f32>,
    /// Minimum conversation rounds to keep after truncation (default 3).
    /// Prevents losing all recent context when truncation is aggressive.
    pub min_keep_rounds: Option<usize>,
    /// Safety multiplier applied to token estimates (default 1.3).
    /// Compensates for heuristic underestimation vs actual tokenizer counts.
    pub token_safety_margin: Option<f32>,
    /// Token threshold for triggering compression (default 5000).
    /// Only compress when removed messages exceed this token count.
    pub compression_token_threshold: Option<usize>,
    /// Enable/disable context compression (default true).
    pub compression_enabled: Option<bool>,
    /// Maximum tool calls allowed per turn before forcing early termination (default 30).
    /// Prevents a single user turn from exploding the context with excessive tool calls.
    pub max_tool_calls_per_turn: Option<usize>,
    /// Enable progressive segmented compression (default true).
    /// When false, falls back to the old single-shot truncation + one summary behavior.
    pub progressive_compression: Option<bool>,
    /// Number of full conversation rounds per summary segment (default 3).
    /// Each compression converts the oldest N full rounds into one summary segment.
    pub rounds_per_summary: Option<usize>,
    /// Maximum number of summary segments to keep (default 5).
    /// When exceeded, the oldest segments are merged (or discarded if merge limit reached).
    pub max_summary_segments: Option<usize>,
    /// Number of segments to merge each time (default 2).
    pub merge_count: Option<usize>,
    /// Maximum times a single summary segment may be merged before being discarded (default 2).
    /// Controls information distortion — each merge loses detail; discard when limit is hit.
    pub max_merges_per_segment: Option<usize>,
    /// Max dimension (longest side, in pixels) for images before they are
    /// base64-encoded into the context. Larger images are proportionally
    /// downscaled and re-encoded as JPEG to keep request bodies small.
    /// Default 1024; 0 disables compression (send original bytes).
    pub max_image_dimension: Option<u32>,
    /// Maximum bytes for a single media download (attachment save-to-disk and
    /// vision URL fallback encoding share this cap). Default 20MB; 0 disables
    /// the limit. Downloads exceeding the cap are rejected before the body is
    /// buffered (Content-Length pre-check + streaming accumulation).
    pub max_media_bytes: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct RetryConfig {
    pub max_retries: Option<u32>,
    pub initial_backoff_ms: Option<u64>,
    pub max_backoff_ms: Option<u64>,
}

/// Scheduled-task settings (`[app.schedule]`).
///
/// Every field is optional; missing ones fall back to the defaults documented
/// per field (resolved in `robit_agent::schedule::ScheduleSettings`). The
/// section being absent — or `enabled` unset/false — keeps the feature fully
/// off: no tools, no scheduler loop, behavior byte-identical to older builds.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct ScheduleConfig {
    /// Master switch (default `false`).
    #[serde(default)]
    pub enabled: Option<bool>,
    /// Downtime catch-up policy: `latest` (default, fire only the most recent
    /// missed occurrence) or `skip` (advance to the next future occurrence).
    #[serde(default)]
    pub missed_policy: Option<String>,
    /// Minimum interval between fires, seconds (default 60). Gates both
    /// `interval.every_secs` and the effective gap of cron expressions.
    #[serde(default)]
    pub min_interval_secs: Option<u64>,
    /// Max active+paused tasks per owner (per chat / per session, default 50).
    #[serde(default)]
    pub max_active_tasks: Option<usize>,
    /// Delivery failure retries (default 3; backoff 5s/30s/120s).
    #[serde(default)]
    pub delivery_retries: Option<u32>,
}

// ============================================================================
// Communication channels config (QQ Bot, Feishu, etc.)
// ============================================================================

/// Communication channel configurations, separate from LLM `providers`.
#[derive(Debug, Deserialize, Default)]
pub struct ChannelsConfig {
    /// QQ Official Bot channel.
    pub qq_bot: Option<QqBotConfig>,
    /// WeChat iLink Bot channel.
    pub wechat_bot: Option<WechatBotConfig>,
    /// Feishu/Lark Bot channel.
    pub feishu_bot: Option<FeishuBotConfig>,
}

/// QQ Official Bot credentials (from `[channels.qq_bot]`).
#[derive(Debug, Deserialize, Clone)]
pub struct QqBotConfig {
    pub app_id: String,
    pub app_secret: String,
}

/// WeChat iLink Bot channel settings (from `[channels.wechat_bot]`).
///
/// The credential model differs from QQ: a one-time QR scan (`robit-wechat
/// login`) exchanges for a long-lived `bot_token` persisted in
/// `wechat-state.json`. The optional `bot_token` here (supports `${ENV_VAR}`)
/// overrides the state file — useful for CI or multi-instance setups.
#[derive(Debug, Deserialize, Clone, Default)]
pub struct WechatBotConfig {
    /// Bot token (optional; falls back to the login state file).
    #[serde(default)]
    pub bot_token: Option<String>,
    /// iLink API base URL override (optional).
    #[serde(default)]
    pub base_url: Option<String>,
    /// CDN base URL override (optional).
    #[serde(default)]
    pub cdn_base_url: Option<String>,
    /// Progress-hint policy override: `off` | `best_effort` | `always`.
    /// Unset (or unrecognized) follows the platform default (WeChat: `off`).
    #[serde(default)]
    pub progress_hint: Option<String>,
    /// Native typing indicator switch (default `true`). The protocol layer is
    /// vendored in-crate with client-level typing built in, so no external SDK
    /// version dependency. Verified against the real client
    /// (docs/robit-rfc-bot-typing-design.md §11). Set `false` to opt out.
    #[serde(default)]
    pub typing: Option<bool>,
    /// Typing refresh interval in seconds (default 10; 0 = send once, no
    /// refresh). Both the 5s and 10s cadences verified on the real client
    /// (zero ret=-2); 10s halves the request volume per turn.
    #[serde(default)]
    pub typing_refresh_secs: Option<u64>,
    /// Outbound rate limiting. The section being absent means "defaults",
    /// which keep the limiter enabled.
    #[serde(default)]
    pub rate_limit: RateLimitSection,
}

/// Feishu/Lark Bot channel settings (from `[channels.feishu_bot]`).
///
/// Credentials are the **enterprise self-built app's** `app_id` / `app_secret`
/// (both support `${ENV_VAR}` substitution, resolved by [`load_config`]). Long
/// connections are only offered to self-built apps, and one `app_id` pushes
/// events to a single client, so two `robit-feishu` instances must not share a
/// credential (design §3 C1).
///
/// Only the configuration surface lives here; turning these values into a
/// runtime send budget is the platform crate's job
/// (`robit_feishu::FeishuConfig::from_config`), because Feishu paces differently
/// than WeChat — see `crates/robit-feishu/src/config.rs`.
#[derive(Debug, Deserialize, Clone, Default)]
pub struct FeishuBotConfig {
    /// App ID of the self-built application (required, e.g. `cli_a1b2c3d4`).
    pub app_id: String,
    /// App Secret (required; supports `${ENV_VAR}` substitution).
    pub app_secret: String,
    /// Open-platform base URL (optional). Absent/blank falls back to the vendored
    /// layer's `FEISHU_DOMAIN` constant (international Lark: its `LARK_DOMAIN`);
    /// `robit_feishu::FeishuConfig` resolves it and trims any trailing `/`.
    /// 这里不写 URL 字面量，避免与 vendored 层形成第三处真值源。
    #[serde(default)]
    pub domain: Option<String>,
    /// Outbound send budget (`[channels.feishu_bot.rate_limit]`). Absent means
    /// **Feishu's own** defaults (250ms spacing, 20 sends / 30s window, 15s
    /// cooldown, 5s max wait) — not the WeChat-shaped
    /// `ThrottleConfig::default()`; the values are filled in and merged
    /// per-field inside `robit-feishu`, matching Feishu's documented
    /// 5 QPS per user/group limit (design §3 C8).
    #[serde(default)]
    pub rate_limit: RateLimitSection,
    /// Minimum spacing between two edits of the **same** card, milliseconds
    /// (default 250, aligning with the "单卡片更新 5 QPS" limit; 0 = no pacing).
    /// Independent from `rate_limit.min_interval_ms`, which paces sends per chat.
    #[serde(default)]
    pub edit_min_interval_ms: Option<u64>,
    /// Busy-state switch (default `true`). Feishu has **no native typing API**
    /// (the documented `im/v1` method list has no such endpoint), so on this
    /// platform the base's `set_typing` hook is rendered as an emoji reaction on
    /// the inbound message that triggered the turn — added when a turn starts,
    /// removed when it ends. It needs no extra scope (`im:message` already
    /// covers it) and consumes no send quota, but unlike WeChat's typing it is
    /// a visible, persistent decoration until removed. Set `false` to opt out.
    #[serde(default)]
    pub typing: Option<bool>,
    /// Which reaction to add (`reaction_type.emoji_type`, default `Typing`).
    /// Feishu's official emoji table is mixed-case — `Typing`, `OnIt`,
    /// `OneSecond`, `THUMBSUP`, `DONE` are valid keys, `TYPING` is not (a wrong
    /// key answers code 231001 and the adapter then disables the indicator).
    #[serde(default)]
    pub typing_emoji: Option<String>,
    /// Safety fuse for a leaked badge, seconds (default 600; 0 = never expire).
    /// A reaction does not expire on its own: if the process is killed mid-turn
    /// the badge would stay on the user's message forever, so a lit badge is
    /// removed after this hold even if no turn-end signal ever arrives.
    #[serde(default)]
    pub typing_hold_secs: Option<u64>,
}

/// Outbound rate-limit settings (`[channels.<x>_bot.rate_limit]`).
///
/// Every field is optional: missing ones fall back to the platform crate's
/// defaults. The resolving/validating code lives with the implementation
/// (`robit_chatbot::throttle::ThrottleConfig::from_section`), so this struct
/// stays a pure configuration surface.
#[derive(Debug, Deserialize, Clone, Default)]
pub struct RateLimitSection {
    /// Master switch (default `true`).
    #[serde(default)]
    pub enabled: Option<bool>,
    /// Minimum spacing between two sends (milliseconds; default 2000).
    #[serde(default)]
    pub min_interval_ms: Option<u64>,
    /// Sends allowed per window (default 10).
    #[serde(default)]
    pub window_sends: Option<u32>,
    /// Window length in seconds (default 180).
    #[serde(default)]
    pub window_secs: Option<u64>,
    /// Cooldown applied after the platform reports throttling (seconds;
    /// default 120).
    #[serde(default)]
    pub cooldown_secs: Option<u64>,
    /// Longest a must-deliver send may queue (milliseconds; default 180000).
    #[serde(default)]
    pub max_wait_ms: Option<u64>,
}

// ============================================================================
// Bot platform app config
// ============================================================================

/// Shared Bot platform settings under `[app.bot]`.
#[derive(Debug, Deserialize, Default)]
pub struct BotConfig {
    /// Timeout (seconds) for waiting on a tool confirmation reply.
    pub confirm_timeout_secs: Option<u64>,
    /// Idle session expiry (minutes) before cleanup.
    pub session_timeout_minutes: Option<u64>,
    /// Custom confirm/reject keywords.
    pub confirm_keywords: Option<ConfirmKeywordsConfig>,
    /// Host-provided persona prompt string (highest priority; overrides both
    /// `system_prompt_file` and the `AGENTS.md` file lookup).
    pub system_prompt: Option<String>,
    /// Path to a host-provided persona prompt file, relative to the working
    /// directory or absolute. Used when `system_prompt` is not set.
    pub system_prompt_file: Option<String>,
    /// Retention policy for the inbound `media/` directory (default: off).
    pub media: Option<MediaRetentionConfig>,
    /// Instance namespace for session identity (H4). When several bot
    /// instances of the SAME platform share one working dir / database, give
    /// each a distinct `instance_id` so their chat sessions cannot hijack
    /// each other. Default `""` (single instance, pre-existing behavior).
    pub instance_id: Option<String>,
}

/// Retention policy for the bot's inbound `media/` directory (`[app.bot.media]`).
/// Both knobs default to 0 = disabled, preserving the pre-existing behavior.
#[derive(Debug, Deserialize, Default, Clone)]
pub struct MediaRetentionConfig {
    /// Delete files older than N days (by mtime). 0 = no age-based cleanup.
    pub retention_days: Option<u64>,
    /// Keep at most N files (newest by mtime). 0 = no count-based cleanup.
    pub max_files: Option<usize>,
}

/// Confirm/reject keyword lists for inline tool confirmation.
#[derive(Debug, Deserialize, Clone, Default)]
pub struct ConfirmKeywordsConfig {
    pub approve: Option<Vec<String>>,
    pub reject: Option<Vec<String>>,
}

// ============================================================================
// Resolved model reference
// ============================================================================

/// A fully resolved model ready for client construction.
///
/// Merges provider-level settings (base_url, api_key) with model-level
/// settings (context_window, temperature, etc).
#[derive(Debug, Clone)]
pub struct ResolvedModel {
    pub profile_name: String,
    pub model_id: String,
    pub base_url: String,
    pub api_key: String,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub context_window: Option<u64>,
    /// Whether this model supports image inputs.
    pub supports_images: bool,
    /// Whether this model supports tool calling.
    pub supports_tools: bool,
    /// Thinking/reasoning request-side control (`enable_thinking` injection).
    pub thinking: ThinkingMode,
}

// ============================================================================
// Loader
// ============================================================================

/// Returns the ~/.robit/ directory path.
fn robit_home() -> Result<PathBuf, LlmError> {
    let home = dirs::home_dir()
        .ok_or_else(|| LlmError::ConfigError("Cannot determine home directory".to_string()))?;
    Ok(home.join(".robit"))
}

/// Replace `${ENV_VAR}` patterns with actual environment variable values.
fn resolve_env_var(value: &str) -> String {
    if let Some(var_name) = value.strip_prefix("${").and_then(|s| s.strip_suffix('}')) {
        std::env::var(var_name).unwrap_or_else(|_| value.to_string())
    } else {
        value.to_string()
    }
}

/// Load and parse the config.toml config file.
///
/// Automatically loads .env files before resolving `${ENV_VAR}` patterns:
///   1. `~/.robit/.env` (global, lower priority)
///   2. `workdir/.robit/.env` (project-local, higher priority)
///
/// Search order for config.toml:
///   1. `workdir/.robit/config.toml` (project-local, if workdir provided)
///   2. `cwd/.robit/config.toml` (project-local, if workdir not provided)
///   3. `~/.robit/config.toml`   (global fallback)
pub fn load_config(workdir: Option<&std::path::Path>) -> Result<RobitConfig, LlmError> {
    // Load .env first so ${ENV_VAR} substitutions work
    load_env_from(workdir);

    let path = find_config_path(workdir)?;

    let content = std::fs::read_to_string(&path)
        .map_err(|e| LlmError::ConfigError(format!("Failed to read {}: {}", path.display(), e)))?;

    let mut config: RobitConfig = toml::from_str(&content)
        .map_err(|e| LlmError::ConfigError(format!("Failed to parse config.toml: {}", e)))?;

    // Resolve environment variables in api_key fields
    for provider in config.providers.values_mut() {
        provider.api_key = resolve_env_var(&provider.api_key);
    }

    // Resolve env vars in image provider configs
    for provider in config.image_providers.values_mut() {
        provider.api_key = resolve_env_var(&provider.api_key);
    }

    // Also resolve env vars in channel configs
    if let Some(ref mut channels) = config.channels {
        resolve_channel_env_vars(channels);
    }

    Ok(config)
}

/// `[channels.*]` 里的 `${ENV_VAR}` 替换。从 `load_config` 里抽出来是为了可测——
/// 之前 `feishu_bot.domain` 就是在这里漏接的（评审 M-5），而漏接的失败点远在 TLS 层。
fn resolve_channel_env_vars(channels: &mut ChannelsConfig) {
    if let Some(ref mut qq_bot) = channels.qq_bot {
        qq_bot.app_id = resolve_env_var(&qq_bot.app_id);
        qq_bot.app_secret = resolve_env_var(&qq_bot.app_secret);
    }
    if let Some(ref mut wechat_bot) = channels.wechat_bot
        && let Some(token) = wechat_bot.bot_token.as_mut()
    {
        *token = resolve_env_var(token);
    }
    if let Some(ref mut feishu_bot) = channels.feishu_bot {
        feishu_bot.app_id = resolve_env_var(&feishu_bot.app_id);
        feishu_bot.app_secret = resolve_env_var(&feishu_bot.app_secret);
        // `domain` 以前漏接：配了 `domain = "${FEISHU_DOMAIN}"` 会被**原样**当成主机名，
        // 失败点于是跑到 TLS/URL 解析里，报的是 `invalid peer certificate` 一类完全
        // 看不出"是没解析的占位符"的错。平台层另外会把残留占位符直接报错
        // （`robit-feishu::config::from_config`）。
        if let Some(domain) = feishu_bot.domain.as_mut() {
            *domain = resolve_env_var(domain);
        }
    }
}

/// Load .env files in order: workdir first (higher priority), then global (lower priority).
/// Workdir vars will override global vars.
pub fn load_env_from(workdir: Option<&std::path::Path>) {
    // Collect all env paths, workdir first (higher priority)
    let mut env_paths = Vec::new();

    // Workdir-specific .env (highest priority)
    if let Some(workdir) = workdir {
        let local_env = workdir.join(".robit").join(".env");
        if local_env.exists() {
            env_paths.push(local_env);
        }
    } else if let Ok(cwd) = std::env::current_dir() {
        let local_env = cwd.join(".robit").join(".env");
        if local_env.exists() {
            env_paths.push(local_env);
        }
    }

    // Global .env (lowest priority)
    if let Ok(robit_dir) = robit_home() {
        let env_path = robit_dir.join(".env");
        if env_path.exists() {
            env_paths.push(env_path);
        }
    }

    // Load in reverse order (global first, then workdir) so workdir overrides global
    // Use dotenvy::from_path_iter to load and manually set vars to enable overriding
    for path in env_paths.iter().rev() {
        if let Ok(iter) = dotenvy::from_path_iter(path) {
            for (key, value) in iter.flatten() {
                // SAFETY: Edition 2024 起 `set_var` 是 unsafe fn——环境变量是进程级全局
                // 状态，与其它线程的并发读（尤其 C 侧 getenv / FFI）构成数据竞争。本函数
                // 只在各宿主启动最早期被调用（`load_config` 第一步，见 :582），此时只有
                // tokio 运行时骨架，尚无第三方库读环境。运行期热重载 .env 需另行保证无并发读。
                unsafe { std::env::set_var(key, value) };
            }
        }
    }
}

/// Load .env from ~/.robit/.env if it exists (deprecated, use load_env_from).
pub fn load_env() {
    if let Ok(robit_dir) = robit_home() {
        let env_path = robit_dir.join(".env");
        if env_path.exists() {
            let _ = dotenvy::from_path(&env_path);
        }
    }
}

/// Find the config file path following the search order.
fn find_config_path(workdir: Option<&std::path::Path>) -> Result<PathBuf, LlmError> {
    // 1. Project-local: workdir/.robit/config.toml (if workdir provided)
    if let Some(workdir) = workdir {
        let local_path = workdir.join(".robit").join("config.toml");
        if local_path.exists() {
            return Ok(local_path);
        }
    }

    // 2. Project-local: cwd/.robit/config.toml (if workdir not provided or no config there)
    if let Ok(cwd) = std::env::current_dir() {
        let local_path = cwd.join(".robit").join("config.toml");
        if local_path.exists() {
            return Ok(local_path);
        }
    }

    // 3. Global: ~/.robit/config.toml
    let global_path = robit_home()?.join("config.toml");
    if global_path.exists() {
        return Ok(global_path);
    }

    Err(LlmError::ConfigError(format!(
        "Configuration file config.toml not found.\n\
         Please create one of the following:\n\
         - Project-local: .robit/config.toml\n\
         - Global: {}",
        global_path.display()
    )))
}

/// Resolve which model to use.
///
/// `default_model` uses "provider/model" format.
/// Priority: explicit `provider_name` argument > `default_model` field > first available.
///
/// When `provider_name` is None, parses `default_model` (e.g. "deepseek/deepseek-chat")
/// into provider key and model ID.
pub fn resolve_profile(
    config: &RobitConfig,
    provider_name: Option<&str>,
) -> Result<ResolvedModel, LlmError> {
    let (provider_key, model_id) = if let Some(name) = provider_name {
        // Explicit provider override — use its first model
        let provider = config.providers.get(name).ok_or_else(|| {
            LlmError::ConfigError(format!(
                "Provider '{}' is not defined in config.toml. Available providers: {:?}",
                name,
                config.providers.keys().collect::<Vec<_>>()
            ))
        })?;
        let first_model = provider.models.first().ok_or_else(|| {
            LlmError::ConfigError(format!("Provider '{}' has no models defined", name))
        })?;
        (name.to_string(), first_model.id.clone())
    } else if let Some(ref default_model) = config.default_model {
        parse_default_model(default_model)?
    } else {
        // Fall back to first available provider + first model
        let (key, provider) = config.providers.iter().next().ok_or_else(|| {
            LlmError::ConfigError("No providers defined in config.toml".to_string())
        })?;
        let first_model = provider.models.first().ok_or_else(|| {
            LlmError::ConfigError(format!("Provider '{}' has no models defined", key))
        })?;
        (key.clone(), first_model.id.clone())
    };

    resolve_provider_model(config, &provider_key, &model_id)
}

/// Look up a specific provider/model pair in `config.providers` and validate it.
///
/// Shared by `resolve_profile` (via `default_model` or explicit provider) and
/// `resolve_vision_model` (via `default_vision_model`).
fn resolve_provider_model(
    config: &RobitConfig,
    provider_key: &str,
    model_id: &str,
) -> Result<ResolvedModel, LlmError> {
    let provider = config.providers.get(provider_key).ok_or_else(|| {
        LlmError::ConfigError(format!(
            "Provider '{}' is not defined in config.toml. Available providers: {:?}",
            provider_key,
            config.providers.keys().collect::<Vec<_>>()
        ))
    })?;

    // Find the matching model
    let model = provider
        .models
        .iter()
        .find(|m| m.id == model_id)
        .ok_or_else(|| {
            let available: Vec<&str> = provider.models.iter().map(|m| m.id.as_str()).collect();
            LlmError::ConfigError(format!(
                "Model '{}' not found in provider '{}'. Available models: {:?}",
                model_id, provider_key, available
            ))
        })?;

    // Validate API key
    if provider.api_key.is_empty() || provider.api_key.starts_with("${") {
        return Err(LlmError::ConfigError(format!(
            "Provider '{}' API key is not configured or the environment variable is not set",
            provider_key
        )));
    }

    Ok(ResolvedModel {
        profile_name: provider_key.to_string(),
        model_id: model.id.clone(),
        base_url: provider.base_url.clone(),
        api_key: provider.api_key.clone(),
        max_tokens: model.max_tokens,
        temperature: model.temperature,
        context_window: model.context_window,
        supports_images: model.supports_images.unwrap_or(false),
        // Default true: the agent depends on tool calling, and providers that
        // accept the `tools` parameter must keep working even when the config
        // omits this field. Models that reject it must opt out explicitly.
        supports_tools: model.supports_tools.unwrap_or(true),
        // Default Auto: never send `enable_thinking` unless the model opts in
        // explicitly — gateways that reject unknown body fields must keep
        // working with an unconfigured `thinking`.
        thinking: model.thinking.unwrap_or_default(),
    })
}

/// Parse "provider/model" format (e.g. from `default_model` or
/// `default_vision_model`).
///
/// Returns (provider_key, model_id).
fn parse_default_model(default_model: &str) -> Result<(String, String), LlmError> {
    let parts: Vec<&str> = default_model.splitn(2, '/').collect();
    if parts.len() != 2 || parts[0].is_empty() || parts[1].is_empty() {
        return Err(LlmError::ConfigError(format!(
            "Invalid 'provider/model' reference '{}', expected 'provider/model' (e.g. 'deepseek/deepseek-chat')",
            default_model
        )));
    }
    Ok((parts[0].to_string(), parts[1].to_string()))
}

/// Resolve the vision model to use for the `read_image` tool.
///
/// Requires `default_vision_model` ("provider/model" format) to be configured
/// and pointing at a model defined in the regular `providers` section. Without
/// it, the `read_image` tool is not registered.
///
/// Unlike `resolve_profile` with an explicit provider name (which falls back to
/// that provider's first model), this resolves the exact "provider/model" pair.
pub fn resolve_vision_model(config: &RobitConfig) -> Result<ResolvedModel, LlmError> {
    let default = config.default_vision_model.as_ref().ok_or_else(|| {
        LlmError::ConfigError(
            "default_vision_model is not configured. Set it to \"provider/model\" \
             (e.g. \"qwen/qwen-vl-max\") to enable the read_image tool."
                .to_string(),
        )
    })?;

    let (provider_key, model_id) = parse_default_model(default)?;
    resolve_provider_model(config, &provider_key, &model_id)
}

// ============================================================================
// Image provider resolution
// ============================================================================

/// A fully resolved image generation provider, ready for client construction.
///
/// Resolved from `default_image_model` (in "provider/model" format) together
/// with the matching `ImageProviderConfig`.
#[derive(Debug, Clone)]
pub struct ResolvedImageProvider {
    /// Provider key in config (e.g. "wanxiang").
    pub provider_name: String,
    /// Model ID parsed from `default_image_model` (e.g. "wan2.7-image-pro").
    pub model_id: String,
    /// API base URL.
    pub base_url: String,
    /// API key (env vars already resolved).
    pub api_key: String,
    /// Protocol used by this provider.
    pub protocol: ImageProtocol,
    /// Call mode (only effective for DashScope).
    pub mode: ImageCallMode,
    /// Polling interval in seconds for async mode.
    pub poll_interval_secs: u64,
    /// Total polling timeout in seconds for async mode.
    pub poll_timeout_secs: u64,
}

/// Resolve the image generation provider to use.
///
/// Requires `default_image_model` ("provider/model" format) to be configured.
/// Without it, image generation is considered disabled and the tool is not
/// registered.
///
/// Returns an error if no image providers are configured, `default_image_model`
/// is absent, the referenced provider/model is not found, or the API key is
/// empty.
pub fn resolve_image_provider(config: &RobitConfig) -> Result<ResolvedImageProvider, LlmError> {
    if config.image_providers.is_empty() {
        return Err(LlmError::ConfigError(
            "No image providers defined in config.toml".to_string(),
        ));
    }

    // default_image_model is required - without it we don't know which
    // provider/model to use, so image generation is considered disabled.
    let default = config.default_image_model.as_ref().ok_or_else(|| {
        LlmError::ConfigError(
            "default_image_model is not configured. Set it to \"provider/model\" \
             (e.g. \"wanxiang/wan2.7-image-pro\") to enable image generation."
                .to_string(),
        )
    })?;

    let (provider_key, model_id) = parse_default_model(default)?;

    let provider = config.image_providers.get(&provider_key).ok_or_else(|| {
        let available: Vec<&str> = config.image_providers.keys().map(|s| s.as_str()).collect();
        LlmError::ConfigError(format!(
            "Image provider '{}' is not defined in config.toml. Available image providers: {:?}",
            provider_key, available
        ))
    })?;

    // Validate that the model exists in this provider
    let model_exists = provider.models.iter().any(|m| m.id == model_id);
    if !model_exists {
        let available: Vec<&str> = provider.models.iter().map(|m| m.id.as_str()).collect();
        return Err(LlmError::ConfigError(format!(
            "Image model '{}' not found in provider '{}'. Available models: {:?}",
            model_id, provider_key, available
        )));
    }

    // Validate API key
    if provider.api_key.is_empty() || provider.api_key.starts_with("${") {
        return Err(LlmError::ConfigError(format!(
            "Image provider '{}' API key is not configured or the environment variable is not set",
            provider_key
        )));
    }

    Ok(ResolvedImageProvider {
        provider_name: provider_key,
        model_id,
        base_url: provider.base_url.clone(),
        api_key: provider.api_key.clone(),
        protocol: provider.protocol.clone(),
        mode: provider.mode.clone(),
        poll_interval_secs: provider.poll_interval_secs,
        poll_timeout_secs: provider.poll_timeout_secs,
    })
}

/// Resolve the effective memory mode. Returns `File` when unset
/// (memory tools disabled by default, file-based memory enabled by default).
pub fn resolve_memory_mode(config: &RobitConfig) -> MemoryMode {
    config
        .app
        .as_ref()
        .and_then(|a| a.memory_mode)
        .unwrap_or(MemoryMode::File)
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    // 本模块在若干用例里用 `unsafe { std::env::set_var / remove_var }` 造环境变量：
    // Edition 2024 起这两个函数是 unsafe fn（env 为进程级全局状态，与并发读构成数据竞争）。
    // 每条用例各自独占一个 ROBIT_* 变量名、断言完即清理，故竞争面为零（同名单一变量无两用例）。
    use super::*;

    #[test]
    fn test_resolve_env_var_with_env_set() {
        unsafe { std::env::set_var("ROBIT_TEST_KEY", "test-value-123") };
        assert_eq!(resolve_env_var("${ROBIT_TEST_KEY}"), "test-value-123");
        unsafe { std::env::remove_var("ROBIT_TEST_KEY") };
    }

    #[test]
    fn test_resolve_env_var_without_env() {
        assert_eq!(
            resolve_env_var("${ROBIT_NONEXISTENT_KEY}"),
            "${ROBIT_NONEXISTENT_KEY}"
        );
    }

    #[test]
    fn test_resolve_env_var_plain_string() {
        assert_eq!(resolve_env_var("plain-key"), "plain-key");
    }

    #[test]
    fn test_parse_robit_config() {
        let toml_str = r#"
            default_model = "deepseek/deepseek-chat"

            [providers.deepseek]
            name = "DeepSeek"
            base_url = "https://api.deepseek.com"
            api_key = "sk-test-key"

            [[providers.deepseek.models]]
            id = "deepseek-chat"
            name = "DeepSeek Chat"
            context_window = 65536
            max_output_tokens = 8192
            temperature = 0.0
            max_tokens = 4096

            [[providers.deepseek.models]]
            id = "deepseek-reasoner"
            name = "DeepSeek Reasoner"
            context_window = 65536
            temperature = 0.6

            [providers.qwen]
            name = "通义千问"
            base_url = "https://dashscope.aliyuncs.com/compatible-mode/v1"
            api_key = "sk-qwen-key"

            [[providers.qwen.models]]
            id = "qwen-max"
            name = "Qwen Max"
            context_window = 32768

            [app]
            log_level = "DEBUG"
            max_steps = 10
            global_storage = true

            [app.context]
            max_output_lines = 500
            reserve_ratio = 0.2

            [app.retry]
            max_retries = 3
        "#;

        let config: RobitConfig = toml::from_str(toml_str).unwrap();

        // Default model
        assert_eq!(
            config.default_model.as_deref(),
            Some("deepseek/deepseek-chat")
        );

        // Providers
        assert_eq!(config.providers.len(), 2);

        // DeepSeek provider
        let ds = &config.providers["deepseek"];
        assert_eq!(ds.name.as_deref(), Some("DeepSeek"));
        assert_eq!(ds.base_url, "https://api.deepseek.com");
        assert_eq!(ds.api_key, "sk-test-key");
        assert_eq!(ds.models.len(), 2);
        assert_eq!(ds.models[0].id, "deepseek-chat");
        assert_eq!(ds.models[0].context_window, Some(65536));
        assert_eq!(ds.models[0].temperature, Some(0.0));
        assert_eq!(ds.models[0].max_tokens, Some(4096));
        assert_eq!(ds.models[1].id, "deepseek-reasoner");
        assert_eq!(ds.models[1].temperature, Some(0.6));

        // Qwen provider
        let qw = &config.providers["qwen"];
        assert_eq!(qw.name.as_deref(), Some("通义千问"));
        assert_eq!(qw.models.len(), 1);
        assert_eq!(qw.models[0].id, "qwen-max");

        // App section
        let app = config.app.as_ref().unwrap();
        assert_eq!(app.log_level.as_deref(), Some("DEBUG"));
        assert_eq!(app.max_steps, Some(10));
        assert_eq!(app.global_storage, Some(true));
        assert!(app.context.is_some());
        assert_eq!(app.context.as_ref().unwrap().max_output_lines, Some(500));
        assert!(app.retry.is_some());
        assert_eq!(app.retry.as_ref().unwrap().max_retries, Some(3));
    }

    #[test]
    fn test_parse_config_minimal() {
        let toml_str = r#"
            [providers.default]
            base_url = "https://api.deepseek.com"
            api_key = "sk-test"

            [[providers.default.models]]
            id = "deepseek-chat"
        "#;

        let config: RobitConfig = toml::from_str(toml_str).unwrap();
        assert!(config.default_model.is_none());
        assert!(config.app.is_none());
        assert_eq!(config.providers.len(), 1);
    }

    /// 计划任务配置兼容性：`[app.schedule]` 全字段/部分字段/缺省都能解析，
    /// 保证任何前端（含不支持调度的 TUI）加载含该节的配置时启动不报错。
    #[test]
    fn test_parse_schedule_config_compat() {
        // Full section.
        let config: RobitConfig = toml::from_str(
            r#"
            [providers.default]
            base_url = "https://example.com/v1"
            api_key = "sk-test"
            [[providers.default.models]]
            id = "m"
            [app.schedule]
            enabled = true
            missed_policy = "skip"
            min_interval_secs = 30
            max_active_tasks = 10
            delivery_retries = 1
            "#,
        )
        .unwrap();
        let s = config.app.unwrap().schedule.unwrap();
        assert_eq!(s.enabled, Some(true));
        assert_eq!(s.missed_policy.as_deref(), Some("skip"));
        assert_eq!(s.min_interval_secs, Some(30));
        assert_eq!(s.max_active_tasks, Some(10));
        assert_eq!(s.delivery_retries, Some(1));

        // Partial section (only the switch) and absent section both parse.
        let partial: RobitConfig = toml::from_str(
            "[providers]\n[app.schedule]\nenabled = false\n",
        )
        .unwrap();
        assert_eq!(partial.app.unwrap().schedule.unwrap().enabled, Some(false));
        let absent: RobitConfig = toml::from_str("[providers]\n[app]\nmax_steps = 10\n").unwrap();
        assert!(absent.app.unwrap().schedule.is_none());
    }

    /// 子智能体配置：`[app.subagent]` 全字段/部分/缺省都要能解析，并且**缺省方向**
    /// 必须与 `[app.schedule]` 相反（enabled 缺省为真、max_parallel 缺省交由实现兜底）。
    /// 键名同时钉一条——`SubAgentConfig` 不加 `deny_unknown_fields`（仓库惯例），
    /// 写错的键会被**静默忽略**成死配置（`[channels.*.rate_limit]` 已踩过，见 CLAUDE.md）。
    #[test]
    fn test_parse_subagent_config_and_default_direction() {
        let full: RobitConfig = toml::from_str(
            r#"
            [providers.default]
            base_url = "https://example.com/v1"
            api_key = "sk-test"
            [[providers.default.models]]
            id = "m"
            [app.subagent]
            enabled = false
            max_parallel = 6
            "#,
        )
        .unwrap();
        let s = config_app(&full).subagent.clone().unwrap();
        assert_eq!(s.enabled, Some(false));
        assert_eq!(s.max_parallel, Some(6));
        assert!(!resolve_subagent_enabled(&full));
        assert_eq!(resolve_subagent_max_parallel(&full), Some(6));

        // 只写一个键：另一个是 None，不是"跟着一起关"。
        let partial: RobitConfig =
            toml::from_str("[providers]\n[app.subagent]\nmax_parallel = 3\n").unwrap();
        assert_eq!(resolve_subagent_max_parallel(&partial), Some(3));
        assert!(
            resolve_subagent_enabled(&partial),
            "写了 max_parallel 不该把开关顺带关掉"
        );

        // **缺省方向**：整段缺省 = 开启（决策 D4），与 `[app.schedule]` 的缺省假相反。
        let absent: RobitConfig = toml::from_str("[providers]\n[app]\nmax_steps = 10\n").unwrap();
        assert!(config_app(&absent).subagent.is_none());
        assert!(
            resolve_subagent_enabled(&absent),
            "缺省必须为真——这是有意的破例，改这里等于改默认行为"
        );
        assert_eq!(resolve_subagent_max_parallel(&absent), None);

        // 键名写错时是静默 None（本解析器不吃未知键），所以宿主只能经 resolver 读值。
        let typo: RobitConfig =
            toml::from_str("[providers]\n[app.subagent]\nmax_parallelism = 8\n").unwrap();
        assert_eq!(resolve_subagent_max_parallel(&typo), None);
        assert!(config_app(&typo).subagent.is_some(), "节本身要存在");

        // `dump_transcripts` 的缺省方向与 `enabled` **相反**：它有写盘副作用，走仓库常规的
        // 「不配置行为不变」。这两个方向相反是刻意的，别被上面那条 D4 破例带跑。
        assert!(
            !resolve_subagent_dump(&absent),
            "转写落盘必须缺省关闭——开启即往用户工作区写文件"
        );
        assert!(!resolve_subagent_dump(&full), "写了别的键不该顺带开转写");
        let dumping: RobitConfig =
            toml::from_str("[providers]\n[app.subagent]\ndump_transcripts = true\n").unwrap();
        assert!(resolve_subagent_dump(&dumping));
        assert!(
            resolve_subagent_enabled(&dumping),
            "开转写不该把总开关一起动掉"
        );
        let dump_typo: RobitConfig =
            toml::from_str("[providers]\n[app.subagent]\ndump_transcript = true\n").unwrap();
        assert!(
            !resolve_subagent_dump(&dump_typo),
            "键名写错时静默 false（本解析器不吃未知键），所以只能经 resolver 读"
        );
    }

    fn config_app(config: &RobitConfig) -> &AppConfig {
        config.app.as_ref().expect("test configs always carry [app]")
    }

    #[test]
    fn test_resolve_profile_from_default_model() {
        let config = make_test_config();
        let resolved = resolve_profile(&config, None).unwrap();
        assert_eq!(resolved.profile_name, "deepseek");
        assert_eq!(resolved.model_id, "deepseek-chat");
        assert_eq!(resolved.base_url, "https://api.deepseek.com");
        assert_eq!(resolved.api_key, "sk-test");
        assert_eq!(resolved.context_window, Some(65536));
        assert_eq!(resolved.temperature, Some(0.0));
        assert_eq!(resolved.max_tokens, Some(4096));
    }

    #[test]
    fn test_resolve_profile_explicit_provider() {
        let config = make_test_config();
        // Explicit provider — uses first model of that provider
        let resolved = resolve_profile(&config, Some("qwen")).unwrap();
        assert_eq!(resolved.profile_name, "qwen");
        assert_eq!(resolved.model_id, "qwen-max");
        assert_eq!(
            resolved.base_url,
            "https://dashscope.aliyuncs.com/compatible-mode/v1"
        );
    }

    #[test]
    fn test_resolve_profile_first_available() {
        // No default_model and no explicit provider — use first available
        let toml_str = r#"
            [providers.deepseek]
            base_url = "https://api.deepseek.com"
            api_key = "sk-test"

            [[providers.deepseek.models]]
            id = "deepseek-chat"
        "#;
        let config: RobitConfig = toml::from_str(toml_str).unwrap();
        let resolved = resolve_profile(&config, None).unwrap();
        assert_eq!(resolved.profile_name, "deepseek");
        assert_eq!(resolved.model_id, "deepseek-chat");
    }

    #[test]
    fn test_resolve_profile_not_found() {
        let config = make_test_config();
        let result = resolve_profile(&config, Some("nonexistent"));
        assert!(result.is_err());
    }

    #[test]
    fn test_resolve_profile_model_not_found() {
        let toml_str = r#"
            default_model = "deepseek/nonexistent-model"

            [providers.deepseek]
            base_url = "https://api.deepseek.com"
            api_key = "sk-test"

            [[providers.deepseek.models]]
            id = "deepseek-chat"
        "#;
        let config: RobitConfig = toml::from_str(toml_str).unwrap();
        let result = resolve_profile(&config, None);
        assert!(result.is_err());
    }

    #[test]
    fn test_resolve_profile_invalid_default_model_format() {
        let toml_str = r#"
            default_model = "invalid-no-slash"

            [providers.deepseek]
            base_url = "https://api.deepseek.com"
            api_key = "sk-test"

            [[providers.deepseek.models]]
            id = "deepseek-chat"
        "#;
        let config: RobitConfig = toml::from_str(toml_str).unwrap();
        let result = resolve_profile(&config, None);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Invalid 'provider/model' reference"));
    }

    #[test]
    fn test_resolve_profile_empty_api_key() {
        let toml_str = r#"
            [providers.deepseek]
            base_url = "https://api.deepseek.com"
            api_key = ""

            [[providers.deepseek.models]]
            id = "deepseek-chat"
        "#;
        let config: RobitConfig = toml::from_str(toml_str).unwrap();
        let result = resolve_profile(&config, None);
        assert!(result.is_err());
    }

    fn make_vision_test_config(default_vision_model: Option<&str>) -> RobitConfig {
        let toml_str = format!(
            r#"
            default_model = "deepseek/deepseek-chat"
            default_vision_model = "{}"

            [providers.deepseek]
            base_url = "https://api.deepseek.com"
            api_key = "sk-test"

            [[providers.deepseek.models]]
            id = "deepseek-chat"

            [providers.qwen]
            base_url = "https://dashscope.aliyuncs.com/compatible-mode/v1"
            api_key = "sk-qwen-test"

            [[providers.qwen.models]]
            id = "qwen-max"

            [[providers.qwen.models]]
            id = "qwen-vl-max"
            supports_images = true
        "#,
            default_vision_model.unwrap_or("")
        );
        let mut config: RobitConfig = toml::from_str(&toml_str).unwrap();
        if default_vision_model.is_none() {
            config.default_vision_model = None;
        }
        config
    }

    #[test]
    fn test_resolve_vision_model_exact_model() {
        // qwen's first model is qwen-max; resolve_vision_model must pick the
        // exact referenced model, not the first one.
        let config = make_vision_test_config(Some("qwen/qwen-vl-max"));
        let resolved = resolve_vision_model(&config).unwrap();
        assert_eq!(resolved.profile_name, "qwen");
        assert_eq!(resolved.model_id, "qwen-vl-max");
        assert_eq!(
            resolved.base_url,
            "https://dashscope.aliyuncs.com/compatible-mode/v1"
        );
        assert!(resolved.supports_images);
    }

    #[test]
    fn test_resolve_vision_model_not_configured() {
        let config = make_vision_test_config(None);
        let err = resolve_vision_model(&config).unwrap_err().to_string();
        assert!(err.contains("default_vision_model is not configured"));
    }

    #[test]
    fn test_resolve_vision_model_invalid_format() {
        let config = make_vision_test_config(Some("no-slash"));
        let err = resolve_vision_model(&config).unwrap_err().to_string();
        assert!(err.contains("Invalid 'provider/model' reference"));
    }

    #[test]
    fn test_resolve_vision_model_provider_not_found() {
        let config = make_vision_test_config(Some("nonexistent/qwen-vl-max"));
        assert!(resolve_vision_model(&config).is_err());
    }

    #[test]
    fn test_resolve_vision_model_model_not_found() {
        let config = make_vision_test_config(Some("qwen/nonexistent-model"));
        let err = resolve_vision_model(&config).unwrap_err().to_string();
        assert!(err.contains("not found in provider"));
    }

    #[test]
    fn test_resolve_vision_model_empty_api_key() {
        let toml_str = r#"
            default_vision_model = "qwen/qwen-vl-max"

            [providers.qwen]
            base_url = "https://dashscope.aliyuncs.com/compatible-mode/v1"
            api_key = ""

            [[providers.qwen.models]]
            id = "qwen-vl-max"
        "#;
        let config: RobitConfig = toml::from_str(toml_str).unwrap();
        assert!(resolve_vision_model(&config).is_err());
    }

    #[test]
    fn test_parse_enabled_skills() {
        let toml_str = r#"
            default_model = "deepseek/deepseek-chat"

            [providers.deepseek]
            base_url = "https://api.deepseek.com"
            api_key = "sk-test"

            [[providers.deepseek.models]]
            id = "deepseek-chat"

            [app]
            enabled_skills = ["code-review", "refactor"]
        "#;

        let config: RobitConfig = toml::from_str(toml_str).unwrap();
        let app = config.app.as_ref().unwrap();
        assert!(app.enabled_skills.is_some());
        let skills = app.enabled_skills.as_ref().unwrap();
        assert_eq!(skills.len(), 2);
        assert_eq!(skills[0], "code-review");
        assert_eq!(skills[1], "refactor");
    }

    #[test]
    fn test_parse_enabled_tools() {
        let toml_str = r#"
            default_model = "deepseek/deepseek-chat"

            [providers.deepseek]
            base_url = "https://api.deepseek.com"
            api_key = "sk-test"

            [[providers.deepseek.models]]
            id = "deepseek-chat"

            [app]
            enabled_tools = ["read", "bash", "edit", "write", "grep", "find", "ls"]
        "#;

        let config: RobitConfig = toml::from_str(toml_str).unwrap();
        let app = config.app.as_ref().unwrap();
        assert!(app.enabled_tools.is_some());
        let tools = app.enabled_tools.as_ref().unwrap();
        assert_eq!(tools.len(), 7);
        assert_eq!(tools[0], "read");
        assert_eq!(tools[1], "bash");
        assert_eq!(tools[2], "edit");
        assert_eq!(tools[3], "write");
        assert_eq!(tools[4], "grep");
        assert_eq!(tools[5], "find");
        assert_eq!(tools[6], "ls");
    }

    #[test]
    fn test_parse_auto_approve() {
        let toml_str = r#"
            default_model = "deepseek/deepseek-chat"

            [providers.deepseek]
            base_url = "https://api.deepseek.com"
            api_key = "sk-test"

            [[providers.deepseek.models]]
            id = "deepseek-chat"

            [app]
            auto_approve = true
        "#;

        let config: RobitConfig = toml::from_str(toml_str).unwrap();
        let app = config.app.as_ref().unwrap();
        assert_eq!(app.auto_approve, Some(true));
    }

    #[test]
    fn test_parse_auto_approve_default_none() {
        let toml_str = r#"
            default_model = "deepseek/deepseek-chat"

            [providers.deepseek]
            base_url = "https://api.deepseek.com"
            api_key = "sk-test"

            [[providers.deepseek.models]]
            id = "deepseek-chat"

            [app]
        "#;

        let config: RobitConfig = toml::from_str(toml_str).unwrap();
        let app = config.app.as_ref().unwrap();
        assert_eq!(app.auto_approve, None);
    }

    fn make_test_config() -> RobitConfig {
        let toml_str = r#"
            default_model = "deepseek/deepseek-chat"

            [providers.deepseek]
            base_url = "https://api.deepseek.com"
            api_key = "sk-test"

            [[providers.deepseek.models]]
            id = "deepseek-chat"
            context_window = 65536
            temperature = 0.0
            max_tokens = 4096

            [providers.qwen]
            base_url = "https://dashscope.aliyuncs.com/compatible-mode/v1"
            api_key = "sk-qwen-test"

            [[providers.qwen.models]]
            id = "qwen-max"
            context_window = 32768
        "#;

        toml::from_str(toml_str).unwrap()
    }

    #[test]
    fn test_parse_channels_and_bot_sections() {
        let toml_str = r#"
            default_model = "deepseek/deepseek-chat"

            [providers.deepseek]
            base_url = "https://api.deepseek.com"
            api_key = "sk-test"

            [[providers.deepseek.models]]
            id = "deepseek-chat"

            [channels.qq_bot]
            app_id = "123456789"
            app_secret = "secret-value"

            [app.bot]
            confirm_timeout_secs = 60
            session_timeout_minutes = 30

            [app.bot.confirm_keywords]
            approve = ["确认", "yes"]
            reject = ["取消", "no"]
        "#;

        let config: RobitConfig = toml::from_str(toml_str).unwrap();

        // channels.qq_bot
        let qq = config
            .channels
            .as_ref()
            .and_then(|c| c.qq_bot.as_ref())
            .expect("qq_bot config missing");
        assert_eq!(qq.app_id, "123456789");
        assert_eq!(qq.app_secret, "secret-value");

        // app.bot
        let bot = config.app.as_ref().unwrap().bot.as_ref().unwrap();
        assert_eq!(bot.confirm_timeout_secs, Some(60));
        assert_eq!(bot.session_timeout_minutes, Some(30));
        let kw = bot.confirm_keywords.as_ref().unwrap();
        assert_eq!(kw.approve.as_ref().unwrap(), &vec!["确认".to_string(), "yes".to_string()]);
        assert_eq!(kw.reject.as_ref().unwrap(), &vec!["取消".to_string(), "no".to_string()]);
    }

    #[test]
    fn test_config_without_channels_still_parses() {
        let toml_str = r#"
            [providers.deepseek]
            base_url = "https://api.deepseek.com"
            api_key = "sk-test"

            [[providers.deepseek.models]]
            id = "deepseek-chat"
        "#;

        let config: RobitConfig = toml::from_str(toml_str).unwrap();
        assert!(config.channels.is_none());
        assert!(config.app.is_none() || config.app.as_ref().unwrap().bot.is_none());
    }

    /// `[channels.feishu_bot]` 的 serde 面：必填凭据 + 可选 domain / edit 间隔 +
    /// `rate_limit` 子表逐项解析；缺段的老配置照常解析；只写半套凭据则报错。
    /// （运行期缺省值与 `${ENV_VAR}` 的接线分别由 `robit-feishu` 的
    /// `defaults_do_not_inherit_wechat_window` 与 `env_var_substitution_works_for_app_secret` 钉住。）
    #[test]
    fn test_parse_feishu_bot_config_section() {
        // domain 用哨兵值而非真实平台 URL：robit-ai 不能反向引用 vendored 层的
        // LARK_DOMAIN 常量（依赖方向是 robit-feishu → robit-ai），本用例只需证明
        // 这个字符串被原样解析下来；真值源留在 robit-feishu 的测试里。
        let toml_str = r#"
            [providers]

            [channels.feishu_bot]
            app_id = "cli_a1b2c3"
            app_secret = "${FEISHU_APP_SECRET}"
            domain = "https://domain-sentinel.invalid"
            edit_min_interval_ms = 300

            [channels.feishu_bot.rate_limit]
            enabled = false
            min_interval_ms = 250
            window_sends = 20
            window_secs = 30
            cooldown_secs = 15
            max_wait_ms = 5000
        "#;
        let config: RobitConfig = toml::from_str(toml_str).unwrap();
        let feishu = config
            .channels
            .as_ref()
            .and_then(|c| c.feishu_bot.as_ref())
            .expect("feishu_bot config missing");
        assert_eq!(feishu.app_id, "cli_a1b2c3");
        assert_eq!(feishu.app_secret, "${FEISHU_APP_SECRET}");
        assert_eq!(
            feishu.domain.as_deref(),
            Some("https://domain-sentinel.invalid")
        );
        assert_eq!(feishu.edit_min_interval_ms, Some(300));
        let rl = &feishu.rate_limit;
        assert_eq!(rl.enabled, Some(false));
        assert_eq!(rl.min_interval_ms, Some(250));
        assert_eq!(rl.window_sends, Some(20));
        assert_eq!(rl.window_secs, Some(30));
        assert_eq!(rl.cooldown_secs, Some(15));
        assert_eq!(rl.max_wait_ms, Some(5000));

        // 只写凭据：其余可选项全 None / 全默认段。
        let minimal: RobitConfig = toml::from_str(
            r#"
            [providers]

            [channels.feishu_bot]
            app_id = "cli_only_creds"
            app_secret = "s"
            "#,
        )
        .unwrap();
        let feishu = minimal
            .channels
            .as_ref()
            .unwrap()
            .feishu_bot
            .as_ref()
            .unwrap();
        assert!(feishu.domain.is_none());
        assert!(feishu.edit_min_interval_ms.is_none());
        // 缺省段 = 每个字段都 None（由平台 crate 填飞书默认，见 robit-feishu/config.rs）。
        assert!(feishu.rate_limit.enabled.is_none());
        assert!(feishu.rate_limit.min_interval_ms.is_none());
        assert!(feishu.rate_limit.window_sends.is_none());

        // 缺 app_secret 是解析期错误（必填字段），不能被静默吞成空串。
        let missing = toml::from_str::<RobitConfig>(
            "[providers]\n\n[channels.feishu_bot]\napp_id = \"cli_x\"\n",
        );
        let err = missing.unwrap_err();
        assert!(
            err.to_string().contains("app_secret"),
            "报错应点名字段: {err}"
        );
    }

    /// **M-5**：`${ENV_VAR}` 必须对 `feishu_bot.domain` 也生效。
    ///
    /// 改前只有 `app_id` / `app_secret` 接了替换，`domain` 漏接：配
    /// `domain = "${FEISHU_DOMAIN}"` 会被原样当成主机名，失败点跑到 TLS/URL 解析里
    /// （`invalid peer certificate` 一类），完全看不出根因是配置没填。
    ///
    /// 断言的比较对象是 `resolve_channel_env_vars` 之后的 `domain` 字段值本身。
    #[test]
    fn test_feishu_bot_domain_resolves_env_var() {
        unsafe { std::env::set_var("ROBIT_FEISHU_DOMAIN_TEST", "https://open.larksuite.com") };
        let mut config: RobitConfig = toml::from_str(
            r#"
            [providers]

            [channels.feishu_bot]
            app_id = "cli_x"
            app_secret = "s"
            domain = "${ROBIT_FEISHU_DOMAIN_TEST}"
            "#,
        )
        .unwrap();
        let mut channels = config.channels.take().expect("channels 段应在");
        resolve_channel_env_vars(&mut channels);
        let feishu = channels
            .feishu_bot
            .as_ref()
            .expect("feishu_bot config missing");
        assert_eq!(
            feishu.domain.as_deref(),
            Some("https://open.larksuite.com"),
            "domain 必须与 app_id/app_secret 同一口径做环境变量替换"
        );
        unsafe { std::env::remove_var("ROBIT_FEISHU_DOMAIN_TEST") };
    }

    /// 环境变量没设时替换函数原样返回占位符——拦住它的是平台层
    /// （`robit-feishu::config` 的 `from_config_rejects_unresolved_domain_placeholder`），
    /// 这里钉的是"两半各管一半"的分工没走偏。
    #[test]
    fn test_feishu_bot_domain_keeps_placeholder_when_env_missing() {
        unsafe { std::env::remove_var("ROBIT_FEISHU_DOMAIN_ABSENT") };
        let mut config: RobitConfig = toml::from_str(
            r#"
            [providers]

            [channels.feishu_bot]
            app_id = "cli_x"
            app_secret = "s"
            domain = "${ROBIT_FEISHU_DOMAIN_ABSENT}"
            "#,
        )
        .unwrap();
        let mut channels = config.channels.take().expect("channels 段应在");
        resolve_channel_env_vars(&mut channels);
        let feishu = channels.feishu_bot.as_ref().unwrap();
        assert_eq!(
            feishu.domain.as_deref(),
            Some("${ROBIT_FEISHU_DOMAIN_ABSENT}"),
            "未命中的占位符由平台层报错拦住，不在这里悄悄改成空串"
        );
    }

    // ------------------------------------------------------------------
    // Image provider config tests
    // ------------------------------------------------------------------

    fn make_image_test_config() -> RobitConfig {
        let toml_str = r#"
            default_image_model = "wanxiang/wan2.7-image-pro"

            [providers.test]
            base_url = "https://api.test.com"
            api_key = "sk-test"

            [[providers.test.models]]
            id = "test-model"

            [image_providers.wanxiang]
            name = "通义万相"
            base_url = "https://ws.cn-beijing.maas.aliyuncs.com"
            api_key = "sk-test"
            protocol = "dashscope"
            mode = "async"

            [[image_providers.wanxiang.models]]
            id = "wan2.7-image-pro"
            name = "万相2.7 Pro"

            [[image_providers.wanxiang.models]]
            id = "wan2.7-image"

            [image_providers.dalle]
            base_url = "https://api.openai.com/v1"
            api_key = "sk-openai"

            [[image_providers.dalle.models]]
            id = "dall-e-3"
        "#;
        toml::from_str(toml_str).unwrap()
    }

    #[test]
    fn test_parse_image_providers() {
        let config = make_image_test_config();

        assert_eq!(
            config.default_image_model.as_deref(),
            Some("wanxiang/wan2.7-image-pro")
        );
        assert_eq!(config.image_providers.len(), 2);

        let wx = &config.image_providers["wanxiang"];
        assert_eq!(wx.name.as_deref(), Some("通义万相"));
        assert_eq!(wx.base_url, "https://ws.cn-beijing.maas.aliyuncs.com");
        assert_eq!(wx.api_key, "sk-test");
        assert_eq!(wx.protocol, ImageProtocol::Dashscope);
        assert_eq!(wx.mode, ImageCallMode::Async);
        assert_eq!(wx.poll_interval_secs, 3);
        assert_eq!(wx.poll_timeout_secs, 300);
        assert_eq!(wx.models.len(), 2);
        assert_eq!(wx.models[0].id, "wan2.7-image-pro");

        // Defaults: openai protocol + sync mode
        let dalle = &config.image_providers["dalle"];
        assert_eq!(dalle.protocol, ImageProtocol::Openai);
        assert_eq!(dalle.mode, ImageCallMode::Sync);
    }

    #[test]
    fn test_resolve_image_provider_from_default() {
        let config = make_image_test_config();
        let resolved = resolve_image_provider(&config).unwrap();
        assert_eq!(resolved.provider_name, "wanxiang");
        assert_eq!(resolved.model_id, "wan2.7-image-pro");
        assert_eq!(resolved.base_url, "https://ws.cn-beijing.maas.aliyuncs.com");
        assert_eq!(resolved.protocol, ImageProtocol::Dashscope);
        assert_eq!(resolved.mode, ImageCallMode::Async);
    }

    #[test]
    fn test_resolve_image_provider_no_default_model() {
        // image_providers configured but default_image_model absent -> error
        // (image generation is considered disabled in this case)
        let toml_str = r#"
            [providers.test]
            base_url = "https://api.test.com"
            api_key = "sk-test"

            [[providers.test.models]]
            id = "test-model"

            [image_providers.wanxiang]
            base_url = "https://ws.cn-beijing.maas.aliyuncs.com"
            api_key = "sk-test"

            [[image_providers.wanxiang.models]]
            id = "wan2.7-image-pro"
        "#;
        let config: RobitConfig = toml::from_str(toml_str).unwrap();
        assert!(resolve_image_provider(&config).is_err());
    }

    #[test]
    fn test_resolve_image_provider_none_configured() {
        let toml_str = r#"
            [providers.deepseek]
            base_url = "https://api.deepseek.com"
            api_key = "sk-test"

            [[providers.deepseek.models]]
            id = "deepseek-chat"
        "#;
        let config: RobitConfig = toml::from_str(toml_str).unwrap();
        assert!(resolve_image_provider(&config).is_err());
    }

    #[test]
    fn test_resolve_image_provider_empty_api_key() {
        let toml_str = r#"
            default_image_model = "wanxiang/wan2.7-image-pro"

            [providers.test]
            base_url = "https://api.test.com"
            api_key = "sk-test"

            [[providers.test.models]]
            id = "test-model"

            [image_providers.wanxiang]
            base_url = "https://ws.cn-beijing.maas.aliyuncs.com"
            api_key = ""

            [[image_providers.wanxiang.models]]
            id = "wan2.7-image-pro"
        "#;
        let config: RobitConfig = toml::from_str(toml_str).unwrap();
        assert!(resolve_image_provider(&config).is_err());
    }

    #[test]
    fn test_resolve_image_provider_model_not_found() {
        let toml_str = r#"
            default_image_model = "wanxiang/nonexistent-model"

            [providers.test]
            base_url = "https://api.test.com"
            api_key = "sk-test"

            [[providers.test.models]]
            id = "test-model"

            [image_providers.wanxiang]
            base_url = "https://ws.cn-beijing.maas.aliyuncs.com"
            api_key = "sk-test"

            [[image_providers.wanxiang.models]]
            id = "wan2.7-image-pro"
        "#;
        let config: RobitConfig = toml::from_str(toml_str).unwrap();
        assert!(resolve_image_provider(&config).is_err());
    }

    #[test]
    fn test_resolve_image_provider_env_var_substitution() {
        unsafe { std::env::set_var("ROBIT_IMG_TEST_KEY", "sk-from-env") };
        let toml_str = r#"
            default_image_model = "wanxiang/wan2.7-image-pro"

            [providers.test]
            base_url = "https://api.test.com"
            api_key = "sk-test"

            [[providers.test.models]]
            id = "test-model"

            [image_providers.wanxiang]
            base_url = "https://ws.cn-beijing.maas.aliyuncs.com"
            api_key = "${ROBIT_IMG_TEST_KEY}"

            [[image_providers.wanxiang.models]]
            id = "wan2.7-image-pro"
        "#;
        // load_config resolves env vars; here we test resolve_image_provider
        // after manual substitution (load_config path is covered elsewhere).
        let mut config: RobitConfig = toml::from_str(toml_str).unwrap();
        for provider in config.image_providers.values_mut() {
            provider.api_key = resolve_env_var(&provider.api_key);
        }
        let resolved = resolve_image_provider(&config).unwrap();
        assert_eq!(resolved.api_key, "sk-from-env");
        unsafe { std::env::remove_var("ROBIT_IMG_TEST_KEY") };
    }

    #[test]
    fn test_parse_max_image_dimension() {
        let toml_str = r#"
            [providers.default]
            base_url = "https://api.deepseek.com"
            api_key = "sk-test"

            [[providers.default.models]]
            id = "deepseek-chat"

            [app.context]
            max_image_dimension = 2048
        "#;
        let config: RobitConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(
            config
                .app
                .as_ref()
                .and_then(|a| a.context.as_ref())
                .and_then(|c| c.max_image_dimension),
            Some(2048)
        );
    }

    #[test]
    fn test_parse_max_media_bytes() {
        let toml_str = r#"
            [providers.default]
            base_url = "https://api.deepseek.com"
            api_key = "sk-test"

            [[providers.default.models]]
            id = "deepseek-chat"

            [app.context]
            max_media_bytes = 1048576
        "#;
        let config: RobitConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(
            config
                .app
                .as_ref()
                .and_then(|a| a.context.as_ref())
                .and_then(|c| c.max_media_bytes),
            Some(1048576)
        );
    }

    #[test]
    fn test_parse_bot_prompt_and_media_retention() {
        let toml_str = r#"
            [providers.default]
            base_url = "https://api.deepseek.com"
            api_key = "sk-test"

            [[providers.default.models]]
            id = "deepseek-chat"

            [app.bot]
            system_prompt = "persona string"
            system_prompt_file = "prompts/agent.md"

            [app.bot.media]
            retention_days = 7
            max_files = 100
        "#;
        let config: RobitConfig = toml::from_str(toml_str).unwrap();
        let bot = config.app.as_ref().unwrap().bot.as_ref().unwrap();
        assert_eq!(bot.system_prompt.as_deref(), Some("persona string"));
        assert_eq!(bot.system_prompt_file.as_deref(), Some("prompts/agent.md"));
        let media = bot.media.as_ref().unwrap();
        assert_eq!(media.retention_days, Some(7));
        assert_eq!(media.max_files, Some(100));
    }

    #[test]
    fn test_memory_mode_all_values() {
        for (mode_str, expected) in [
            ("tools", MemoryMode::Tools),
            ("file", MemoryMode::File),
            ("off", MemoryMode::Off),
        ] {
            let toml_str = format!(
                "[providers.test]\nbase_url = \"https://example.com\"\napi_key = \"k\"\n\n\
                 [[providers.test.models]]\nid = \"m\"\n\n\
                 [app]\nmemory_mode = \"{}\"",
                mode_str
            );
            let config: RobitConfig = toml::from_str(&toml_str).unwrap();
            assert_eq!(resolve_memory_mode(&config), expected);
        }
    }

    #[test]
    fn test_memory_mode_defaults_to_file() {
        // 老用户配置：有 [app] 但没有 memory_mode → 默认 File（记忆工具关闭）
        let toml_str = r#"
            [providers.test]
            base_url = "https://example.com"
            api_key = "k"

            [[providers.test.models]]
            id = "m"

            [app]
            max_steps = 5
        "#;
        let config: RobitConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(resolve_memory_mode(&config), MemoryMode::File);
    }

    #[test]
    fn test_memory_mode_defaults_to_file_without_app_section() {
        // 完全没有 [app] 段 → 默认 File
        let toml_str = r#"
            [providers.test]
            base_url = "https://example.com"
            api_key = "k"

            [[providers.test.models]]
            id = "m"
        "#;
        let config: RobitConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(resolve_memory_mode(&config), MemoryMode::File);
    }

    #[test]
    fn test_memory_mode_invalid_rejected() {
        let toml_str = r#"
            [providers.test]
            base_url = "https://example.com"
            api_key = "k"

            [[providers.test.models]]
            id = "m"

            [app]
            memory_mode = "bogus"
        "#;
        assert!(toml::from_str::<RobitConfig>(toml_str).is_err());
    }
}
