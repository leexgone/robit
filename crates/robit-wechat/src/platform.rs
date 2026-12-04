//! WeChat iLink Bot platform adapter.
//!
//! Implements [`robit_chatbot::PlatformAdapter`] for the official WeChat bot
//! channel (iLink AI Bot, `ilinkai.weixin.qq.com`) on top of the
//! protocol-only `weixin-agent` SDK:
//!
//! - **Credential**: a long-lived `bot_token` obtained by the one-time
//!   `robit-wechat login` QR scan (persisted in `wechat-state.json`).
//! - **Inbound**: the SDK runs a long-poll `getUpdates` loop (no public
//!   webhook needed); the [`MessageHandler`] bridge converts each message
//!   into [`PlatformEvent::Message`] over an mpsc channel.
//! - **Outbound**: `send_text` / `send_media` HTTP calls, correlated to the
//!   peer's last inbound `context_token` when available.
//! - **Media**: WeChat CDN payloads are AES-encrypted, so inbound media is
//!   downloaded and decrypted by the SDK here and handed to the manager with
//!   `local_path` already set (the manager skips its generic URL download).
//!
//! `chat_id` encoding: `"private:{ilink_user_id}"` — the channel is 1:1 only.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use robit_agent::error::{AgentError, Result};
use robit_ai::config::{RateLimitSection, RobitConfig};
use robit_chatbot::adapter::{
    ChatMessage, ChatType, HintPolicy, MediaAttachment, PlatformAdapter, PlatformCaps,
    PlatformEvent, SendResult, SenderInfo, UploadResult,
};
use robit_chatbot::outbound::prepare_outbound;
use robit_chatbot::throttle::{SendLimiter, ThrottleConfig, ThrottleError, WaitMode};
use tokio::sync::{mpsc, Mutex};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use crate::weixin_agent::{
    MediaInfo, MediaType, MessageContext, MessageHandler, TokenStaleInfo, WeixinClient,
    WeixinConfig,
};

use crate::state::WechatState;
use crate::typing::{SdkTyping, TypingController};

/// Server-side anti-flood code: `{"ret":-2,"errmsg":"prepare failed"}`.
///
/// Per the protocol SDK's production notes, a burst of sends makes *every*
/// outbound call fail with this code, independently of `context_token`.
///
/// **What is NOT known**: the server's counting key. An integrator's production
/// data shows rejection blocks lasting hours after traffic far below the
/// documented burst thresholds (34s/18 sends triggered, 170s/10 was safe), which
/// fits a budget shared across processes using one credential — but per-peer
/// accounting is not ruled out either. Do not word operator-facing messages as
/// "account level" until the probe lands
/// (`docs/robit-rfc-log-visibility-and-outbound-diagnostics.md` §L3.3); likewise
/// "self-heals within minutes" is not supported by the data.
const ERRCODE_ANTI_FLOOD: i32 = -2;

/// Server-side "credential replaced" code, surfaced by the SDK as
/// [`MessageHandler::on_token_stale`] rather than as a send error.
///
/// Kept next to [`ERRCODE_ANTI_FLOOD`] because the two are constantly confused
/// in the field and their remedies are **opposite**:
///
/// | code | meaning | action |
/// |---|---|---|
/// | `-2` | transient anti-flood refusal (local cooldown starts) | **wait**; do not re-scan, do not restart |
/// | `-14` | this `bot_token` was replaced (typically a QR scan elsewhere) | **re-login** + restart; waiting never recovers |
///
/// Both survive a restart, so "it came back after a reboot" identifies neither.
const ERRCODE_TOKEN_STALE: i32 = -14;

/// WeChat adapter configuration resolved from `[channels.wechat_bot]` and the
/// login state file.
#[derive(Debug, Clone)]
pub struct WechatConfig {
    /// Long-lived bot token (config override or login state).
    pub bot_token: String,
    /// Optional iLink API base URL override (config or login response).
    pub base_url: Option<String>,
    /// Optional CDN base URL override.
    pub cdn_base_url: Option<String>,
    /// Bot working directory (state file + media dir live here).
    pub working_dir: PathBuf,
    /// Account-level outbound send budget (conservative defaults, enabled).
    pub rate_limit: ThrottleConfig,
    /// Progress-hint policy override from config; `None` = platform default.
    pub progress_hint: Option<HintPolicy>,
    /// Native typing indicator switch (default `true` — real-device probe
    /// confirmed the client renders it, design §11; set `false` to opt out).
    pub typing: bool,
    /// Typing refresh cadence (`Duration::ZERO` = send once, no refresh).
    pub typing_refresh: Duration,
}

impl WechatConfig {
    /// Extract WeChat config from the loaded `RobitConfig` plus the login
    /// state file. Token priority: `[channels.wechat_bot].bot_token` (env
    /// vars already resolved) → `wechat-state.json`.
    pub fn from_config(config: &RobitConfig, working_dir: &Path) -> std::result::Result<Self, String> {
        let section = config
            .channels
            .as_ref()
            .and_then(|c| c.wechat_bot.as_ref());
        let state = WechatState::load(working_dir);

        let bot_token = section
            .and_then(|s| s.bot_token.clone())
            .filter(|t| !t.trim().is_empty())
            .or_else(|| state.as_ref().and_then(|s| s.bot_token.clone()))
            .filter(|t| !t.trim().is_empty())
            .ok_or_else(|| {
                "WeChat bot token not found. Run `robit-wechat login` first, or set \
                 [channels.wechat_bot] bot_token in config.toml"
                    .to_string()
            })?;

        let empty_limit = RateLimitSection::default();
        Ok(Self {
            bot_token,
            base_url: section
                .and_then(|s| s.base_url.clone())
                .or_else(|| state.as_ref().and_then(|s| s.base_url.clone())),
            cdn_base_url: section.and_then(|s| s.cdn_base_url.clone()),
            working_dir: working_dir.to_path_buf(),
            rate_limit: ThrottleConfig::from_section(
                section.map(|s| &s.rate_limit).unwrap_or(&empty_limit),
            ),
            progress_hint: section
                .and_then(|s| s.progress_hint.as_deref())
                .and_then(parse_hint_policy),
            typing: section.and_then(|s| s.typing).unwrap_or(true),
            typing_refresh: Duration::from_secs(
                section.and_then(|s| s.typing_refresh_secs).unwrap_or(10),
            ),
        })
    }

    /// Build the protocol SDK config. `token` may be empty for the QR login
    /// flow (login endpoints are unauthenticated; an empty token omits the
    /// Authorization header).
    pub fn sdk_config(&self, token: &str) -> std::result::Result<WeixinConfig, String> {
        let mut builder = WeixinConfig::builder()
            .token(token)
            .bot_agent(format!("robit-wechat/{}", env!("CARGO_PKG_VERSION")));
        if let Some(url) = &self.base_url {
            builder = builder.base_url(url.clone());
        }
        if let Some(url) = &self.cdn_base_url {
            builder = builder.cdn_base_url(url.clone());
        }
        builder.build().map_err(|e| format!("SDK config error: {}", e))
    }
}

/// Host-facing outbound budget state, from
/// [`WechatPlatformAdapter::outbound_state`].
///
/// All fields are counts/durations — never credential or context-token material.
/// `enabled == false` means the operator switched the limiter off, so the window
/// figures are informational only and the platform can still refuse a send.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OutboundState {
    /// Whether `[channels.wechat_bot.rate_limit].enabled` is on.
    pub enabled: bool,
    /// Unix ms at which the local cooldown ends; `0` = not cooling down.
    /// Mirrors the persisted `wechat-state.json` field of the same name.
    pub cooldown_until_ms: u64,
    /// Same fact as a duration; `None` when `cooldown_until_ms` is in the past.
    pub cooldown_remaining: Option<Duration>,
    /// Sends counted inside the current sliding window (stale entries excluded).
    pub sends_in_window: usize,
    /// Configured window capacity.
    pub window_sends: u32,
    /// Configured window length.
    pub window_len: Duration,
}

/// WeChat iLink Bot platform adapter.
pub struct WechatPlatformAdapter {
    /// Protocol client (shared with the poll supervisor task).
    client: Arc<WeixinClient>,
    /// Inbound event channel: the handler bridge pushes, recv_event pops.
    event_rx: Mutex<mpsc::Receiver<PlatformEvent>>,
    /// Cancels the SDK poll loop on shutdown (held so the adapter outlives
    /// the supervisor task's copy; the supervisor triggers it).
    #[allow(dead_code)]
    poll_cancel: CancellationToken,
    /// Shared login/transport state (sync_buf + context tokens persistence).
    state: Arc<Mutex<WechatState>>,
    /// Account-level outbound send budget. Shared by every outbound path
    /// (text, media, hints) so one quota domain is enforced per bot account.
    throttle: Arc<SendLimiter>,
    /// Cancels throttled waits during shutdown (Ctrl+C must never hang on a
    /// queued send).
    shutdown: CancellationToken,
    /// Where `wechat-state.json` lives; the send budget is persisted there.
    working_dir: PathBuf,
    /// Progress-hint policy override from config (`None` = platform default).
    progress_hint: Option<HintPolicy>,
    /// Native typing lifecycle (`None` = disabled by config). Policy only —
    /// protocol calls delegate to the SDK (see `crate::typing`).
    typing: Option<TypingController>,
}

/// Parse `[channels.wechat_bot].progress_hint`. Unrecognized values warn once
/// and fall back to the platform default (WeChat: `off`).
fn parse_hint_policy(raw: &str) -> Option<HintPolicy> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" | "none" | "never" => Some(HintPolicy::Off),
        "best_effort" | "best-effort" | "auto" => Some(HintPolicy::BestEffort),
        "always" | "on" => Some(HintPolicy::Always),
        other => {
            warn!(
                "Unknown [channels.wechat_bot].progress_hint '{}'; using the platform default",
                other
            );
            None
        }
    }
}

/// Whether a failed send is the platform's transient anti-flood rejection.
///
/// Deliberately narrow: only the explicit `-2` code counts. Other `Error::Api`
/// values include HTTP status codes synthesized by the SDK's `api_post` /
/// `api_get` paths (so a 502 is *not* a rate limit).
fn is_anti_flood(error: &crate::weixin_agent::Error) -> bool {
    matches!(
        error,
        crate::weixin_agent::Error::Api { errcode, .. } if *errcode == ERRCODE_ANTI_FLOOD
    )
}

/// Map our own throttling refusal to an agent-level error. Waiters that ran
/// out of budget or hit a cooldown are transient, so they surface as
/// [`AgentError::RateLimited`] for the host to decide about.
fn throttle_to_agent_error(error: ThrottleError) -> AgentError {
    match error {
        ThrottleError::Cancelled => {
            AgentError::InternalError("WeChat send cancelled during shutdown".to_string())
        }
        ThrottleError::Cooldown { retry_after } | ThrottleError::Saturated { retry_after } => {
            AgentError::RateLimited {
                retry_after_secs: Some(retry_after.as_secs().max(1)),
                message: format!("outbound send budget: {}", error),
            }
        }
    }
}

impl WechatPlatformAdapter {
    /// Build the adapter and start the long-poll loop behind a supervisor.
    ///
    /// The SDK poll loop already retries transport/API failures with its own
    /// backoff, so this supervisor only handles an unexpected loop exit
    /// (restart with backoff) and Ctrl+C (graceful stop via `shutdown`). A
    /// stale token is terminal: the bridge emits `Disconnected` so the manager
    /// exits and the user is told to re-run `robit-wechat login`.
    pub async fn connect(
        config: WechatConfig,
        shutdown: CancellationToken,
    ) -> Result<Arc<Self>> {
        let sdk_config = config
            .sdk_config(&config.bot_token)
            .map_err(AgentError::InternalError)?;

        let state = WechatState::load(&config.working_dir).unwrap_or_default();
        let media_dir = config.working_dir.join("media");
        let (event_tx, event_rx) = mpsc::channel::<PlatformEvent>(256);

        let poll_cancel = CancellationToken::new();
        let token_stale = Arc::new(AtomicBool::new(false));
        let shared_state = Arc::new(Mutex::new(state.clone()));

        let handler = WechatHandlerBridge {
            event_tx,
            state: Arc::clone(&shared_state),
            working_dir: config.working_dir.clone(),
            media_dir: media_dir.clone(),
            poll_cancel: poll_cancel.clone(),
            token_stale: Arc::clone(&token_stale),
        };

        let client = WeixinClient::builder(sdk_config)
            .on_message(handler)
            .with_cancel_token(poll_cancel.clone())
            .build()
            .map_err(|e| AgentError::InternalError(format!("WeChat client build failed: {}", e)))?;
        let client = Arc::new(client);
        // Restore outbound context tokens from the persisted state.
        client.context_tokens().import(state.context_tokens.clone());

        // Restore the send budget: the server's anti-flood penalty outlives the
        // process (unlike our local window, which starts empty), so an
        // in-memory-only budget would be blank exactly when a
        // restart-triggered burst could hit the wall again.
        let throttle = Arc::new(SendLimiter::new(config.rate_limit.clone()));
        throttle.restore(&state.outbound).await;
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        if state.outbound.cooldown_until_ms > now_ms {
            warn!(
                cooldown_remaining_secs = (state.outbound.cooldown_until_ms - now_ms) / 1000,
                "Restored WeChat outbound cooldown: ~{}s remaining. The server-side \
                 penalty survives restarts, so this is NOT a clean state — but the \
                 remaining time is only our LOCAL suggestion, not proof the server is \
                 accepting sends again",
                (state.outbound.cooldown_until_ms - now_ms) / 1000
            );
        }

        let adapter = Arc::new(Self {
            client: Arc::clone(&client),
            event_rx: Mutex::new(event_rx),
            poll_cancel: poll_cancel.clone(),
            state: shared_state,
            throttle,
            shutdown: shutdown.clone(),
            working_dir: config.working_dir.clone(),
            progress_hint: config.progress_hint,
            typing: config.typing.then(|| {
                TypingController::new(
                    Arc::new(SdkTyping(Arc::clone(&client))),
                    config.typing_refresh,
                    shutdown.clone(),
                )
            }),
        });

        info!(
            "Starting WeChat iLink Bot long-poll loop (state: {})",
            crate::state::WechatState::path(&config.working_dir).display()
        );

        let supervisor_state = Arc::clone(&adapter.state);
        tokio::spawn(async move {
            poll_supervisor(client, supervisor_state, poll_cancel, token_stale, shutdown).await;
        });

        Ok(adapter)
    }

    /// The outbound context token for a peer, if any (client store first —
    /// refreshed by the poll loop — then the persisted state map).
    async fn outbound_context_token(&self, peer: &str) -> Option<String> {
        if let Some(token) = self.client.context_tokens().get(peer) {
            return Some(token);
        }
        self.state
            .lock()
            .await
            .context_tokens
            .get(peer)
            .cloned()
    }

    /// Persist the send budget so a restart cannot replay a burst.
    ///
    /// Called once per send (≈ a handful of small file writes per minute) and
    /// on every anti-flood cooldown. Shares the state mutex with the inbound
    /// bridge, so writes are naturally serialized.
    async fn persist_throttle(&self) {
        let snapshot = self.throttle.snapshot().await;
        let mut state = self.state.lock().await;
        state.outbound = snapshot;
        if let Err(e) = state.save(&self.working_dir) {
            warn!("Failed to persist WeChat send budget: {}", e);
        }
    }

    /// Send text through the account-level budget.
    ///
    /// `WaitMode::Final` queues for a slot; `WaitMode::BestEffort` returns
    /// `Ok(None)` when the platform cannot take it right now.
    ///
    /// **Length guard**: text is transparently split into bounded segments
    /// via [`prepare_outbound`] before sending.  Each segment passes through
    /// the throttle independently.  On partial failure the remaining segments
    /// are abandoned and the last successfully sent `msg_id` is returned.
    async fn send_text_inner(
        &self,
        chat_id: &str,
        text: &str,
        mode: WaitMode,
    ) -> Result<Option<SendResult>> {
        let peer = peer_from_chat_id(chat_id)?.to_string();
        let caps = Self::capabilities();
        let outbound = prepare_outbound(text, &caps);

        let mut last_result: Option<SendResult> = None;

        for (i, segment) in outbound.segments.iter().enumerate() {
            if let Err(e) = self.throttle.reserve(mode, &self.shutdown).await {
                return match mode {
                    WaitMode::Final => {
                        if i > 0 {
                            // Some segments already sent; log and return what we have.
                            warn!(
                                "WeChat multi-segment send throttled after {}/{} segments for {}",
                                i, outbound.segments.len(), chat_id
                            );
                            Ok(last_result)
                        } else {
                            Err(throttle_to_agent_error(e))
                        }
                    }
                    WaitMode::BestEffort => {
                        debug!("WeChat send skipped for {} ({}): {}", chat_id, mode_label(mode), e);
                        Ok(last_result) // None if nothing sent yet
                    }
                };
            }
            self.persist_throttle().await;

            let token = self.outbound_context_token(&peer).await;
            match self.client.send_text(&peer, segment, token.as_deref()).await {
                Ok(result) => {
                    debug!(
                        "WeChat message sent to {} (id={}, segment={}/{})",
                        chat_id, result.message_id, i + 1, outbound.segments.len()
                    );
                    last_result = Some(SendResult {
                        msg_id: result.message_id,
                    });
                }
                Err(e) => {
                    let ctx = SendCtx {
                        chat_id,
                        segments_sent: i,
                        segments_total: outbound.segments.len(),
                        context_token_present: token.is_some(),
                    };
                    let mapped = self.map_send_error(e, ctx).await;
                    if i > 0 {
                        // Partial failure: abandon remaining segments, return what we have.
                        warn!(
                            "WeChat multi-segment send failed at segment {}/{} for {}: {}; \
                             abandoning remaining segments",
                            i + 1, outbound.segments.len(), chat_id, mapped
                        );
                        return Ok(last_result);
                    }
                    return Err(mapped);
                }
            }
        }

        Ok(last_result)
    }

    /// Classify a failed outbound call.
    ///
    /// `-2` is the platform's transient anti-flood rejection: it starts a local
    /// cooldown, is logged once per incident with the variables that make the
    /// cause self-evident, and surfaces as [`AgentError::RateLimited`] so hosts
    /// can tell it apart from permanent failures. Everything else stays a generic
    /// internal error.
    async fn map_send_error(&self, error: crate::weixin_agent::Error, ctx: SendCtx<'_>) -> AgentError {
        if is_anti_flood(&error) {
            let cooldown = self.throttle.config().cooldown;
            let fresh = self.throttle.note_throttled(cooldown);
            self.persist_throttle().await;
            if fresh {
                // `reserve()` already consumed a slot for this attempt, so the
                // count includes the send that was just refused — that is the
                // number an operator wants to compare against the cap.
                let fields = anti_flood_fields(
                    &ctx,
                    self.throttle.window_usage().await,
                    self.throttle.config(),
                );
                warn_anti_flood(&fields, cooldown);
            }
            return AgentError::RateLimited {
                // Local pacing suggestion, NOT the server's recovery time: two
                // independent -2 incidents 22 minutes apart in one production
                // day. See `AgentError::RateLimited`.
                retry_after_secs: Some(cooldown.as_secs()),
                message: format!("{}", error),
            };
        }
        AgentError::InternalError(format!("WeChat send failed: {}", error))
    }

    /// Host-readable view of the outbound send budget.
    ///
    /// Answers "can I push right now, and how long until I can?" without making
    /// the host re-implement the window math or read `wechat-state.json`.
    /// `snapshot()`-style raw timestamps are deliberately not returned: they are
    /// only pruned on `reserve`/`restore`, so a host counting them over-reports
    /// after an idle period.
    pub async fn outbound_state(&self) -> OutboundState {
        let config = self.throttle.config();
        OutboundState {
            enabled: config.enabled,
            cooldown_until_ms: self.throttle.snapshot().await.cooldown_until_ms,
            cooldown_remaining: self.throttle.cooldown_remaining(),
            sends_in_window: self.throttle.window_usage().await,
            window_sends: config.window_sends,
            window_len: config.window_len,
        }
    }
}

/// One outbound attempt, for diagnostics only.
///
/// Carries no message text and no context token value: `context_token_present`
/// is a boolean on purpose, so the "is this the stale-context failure mode?"
/// question is answerable from one log line while a token can never reach disk.
#[derive(Debug, Clone, Copy)]
struct SendCtx<'a> {
    chat_id: &'a str,
    /// Segments fully delivered before this attempt (0-based index of the
    /// segment that failed).
    segments_sent: usize,
    /// Total segments this message was projected into (1 for a short message).
    segments_total: usize,
    /// Whether an outbound context token was available for the peer.
    context_token_present: bool,
}

/// The variable set of one anti-flood incident, computed apart from the
/// `warn!` call so it is testable without mocking the protocol client
/// (`WeixinClient` is a concrete SDK type, and building a trait seam for it
/// would cost more than every other L3 item together).
#[derive(Debug, Clone, PartialEq, Eq)]
struct AntiFloodFields {
    chat_id: String,
    segments_total: usize,
    segments_sent: usize,
    cooldown_secs_set: u64,
    recent_sends_in_window: usize,
    window_sends: u32,
    context_token_present: bool,
}

fn anti_flood_fields(
    ctx: &SendCtx<'_>,
    recent_sends_in_window: usize,
    config: &ThrottleConfig,
) -> AntiFloodFields {
    AntiFloodFields {
        chat_id: ctx.chat_id.to_string(),
        segments_total: ctx.segments_total,
        segments_sent: ctx.segments_sent,
        cooldown_secs_set: config.cooldown.as_secs(),
        recent_sends_in_window,
        window_sends: config.window_sends,
        context_token_present: ctx.context_token_present,
    }
}

/// Emit the incident warning.
///
/// The prose keeps its original leading shape so hosts grepping this line keep
/// matching; the structured fields carry the variables a host would otherwise
/// have to infer from millisecond gaps between unrelated lines.
fn warn_anti_flood(fields: &AntiFloodFields, cooldown: Duration) {
    warn!(
        chat_id = %fields.chat_id,
        segments_total = fields.segments_total,
        segments_sent = fields.segments_sent,
        cooldown_secs_set = fields.cooldown_secs_set,
        recent_sends_in_window = fields.recent_sends_in_window,
        window_sends = fields.window_sends,
        context_token_present = fields.context_token_present,
        "WeChat outbound rejected by the server's anti-flood limit (ret=-2, \
         'prepare failed'): dense retries make it worse and restarting the bot does \
         NOT clear it. Observed duration ranges from minutes to HOURS and the \
         server's counting key is not established; if rejections persist past one \
         local cooldown, check whether another process shares this bot credential \
         (each instance keeps its OWN local budget, so local throttling cannot bind \
         a shared limit) before tuning [channels.wechat_bot.rate_limit]. \
         Cooling down locally for {}s",
        cooldown.as_secs()
    );
}

/// Field names the anti-flood warning may carry. Anything outside this allowlist
/// is a leak risk; `context_token_present` is the only token-shaped entry and it
/// is a boolean.
#[cfg(test)]
const ANTI_FLOOD_FIELDS: &[&str] = &[
    "chat_id",
    "segments_total",
    "segments_sent",
    "cooldown_secs_set",
    "recent_sends_in_window",
    "window_sends",
    "context_token_present",
];

/// Short label for a wait mode (logs only).
fn mode_label(mode: WaitMode) -> &'static str {
    match mode {
        WaitMode::Final => "final",
        WaitMode::BestEffort => "best-effort",
    }
}

/// Supervisor for the SDK poll loop: restarts it with bounded backoff after an
/// unexpected exit, and stops on shutdown or a stale token (terminal — the
/// bridge has already emitted `Disconnected` so the manager is exiting).
async fn poll_supervisor(
    client: Arc<WeixinClient>,
    state: Arc<Mutex<WechatState>>,
    poll_cancel: CancellationToken,
    token_stale: Arc<AtomicBool>,
    shutdown: CancellationToken,
) {
    let mut failures: u32 = 0;
    loop {
        let sync_buf = state.lock().await.sync_buf.clone();
        let result = tokio::select! {
            res = client.start(sync_buf) => res,
            _ = shutdown.cancelled() => {
                debug!("WeChat poll supervisor received shutdown signal");
                poll_cancel.cancel();
                return;
            }
        };

        match result {
            Ok(()) => info!("WeChat poll loop ended"),
            Err(e) => warn!("WeChat poll loop exited with error: {}", e),
        }

        if token_stale.load(Ordering::SeqCst) {
            // The bridge already emitted Disconnected; the manager is exiting
            // and the user must re-run `robit-wechat login`.
            return;
        }

        failures = failures.saturating_add(1);
        let backoff = reconnect_backoff(failures);
        warn!(
            "Restarting WeChat poll loop (attempt #{} ) in {:?}",
            failures, backoff
        );
        if sleep_or_shutdown(backoff, &shutdown).await {
            poll_cancel.cancel();
            return;
        }
    }
}

/// Exponential backoff after `failures` consecutive loop exits:
/// 1s, 2s, 4s, 8s, 16s, 30s, 30s, ...
fn reconnect_backoff(failures: u32) -> Duration {
    let secs = 1u64 << failures.saturating_sub(1).min(5);
    Duration::from_secs(secs.min(30))
}

/// Sleep for `dur`, returning `true` if shutdown was cancelled meanwhile.
async fn sleep_or_shutdown(dur: Duration, shutdown: &CancellationToken) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(dur) => false,
        _ = shutdown.cancelled() => true,
    }
}

/// Bridge between the SDK's `MessageHandler` callbacks and the platform event
/// channel + persisted state.
struct WechatHandlerBridge {
    event_tx: mpsc::Sender<PlatformEvent>,
    state: Arc<Mutex<WechatState>>,
    working_dir: PathBuf,
    media_dir: PathBuf,
    poll_cancel: CancellationToken,
    token_stale: Arc<AtomicBool>,
}

#[async_trait]
impl MessageHandler for WechatHandlerBridge {
    async fn on_message(&self, ctx: &MessageContext) -> crate::weixin_agent::Result<()> {
        let peer = ctx.from.clone();
        if peer.is_empty() {
            return Ok(());
        }

        // Persist the peer's outbound context token (reply correlation).
        if let Some(token) = ctx.context_token.as_deref().filter(|t| !t.is_empty()) {
            let mut state = self.state.lock().await;
            state.set_context_token(&peer, token);
            if let Err(e) = state.save(&self.working_dir) {
                warn!("Failed to persist WeChat state: {}", e);
            }
        }

        let text = ctx.body.clone().unwrap_or_default();

        // WeChat CDN payloads are AES-encrypted: download + decrypt here (the
        // manager's generic URL download would fetch ciphertext) and hand over
        // `local_path` already set.
        let mut attachments: Vec<MediaAttachment> = Vec::new();
        if let Some(media) = ctx.media.as_ref() {
            match self.save_inbound_media(ctx, media).await {
                Ok(att) => attachments.push(att),
                Err(e) => {
                    warn!("Failed to download WeChat media from {}: {}", peer, e);
                }
            }
        }

        if text.is_empty() && attachments.is_empty() {
            return Ok(()); // nothing actionable (e.g. unsupported item type)
        }

        let chat_id = format!("private:{}", peer);
        let msg = ChatMessage {
            text,
            sender: SenderInfo {
                user_id: peer,
                chat_id,
                chat_type: ChatType::Private,
            },
            attachments,
        };

        let _ = self
            .event_tx
            .send(PlatformEvent::Message(msg))
            .await; // manager gone → drop silently
        Ok(())
    }

    async fn on_sync_buf_updated(&self, sync_buf: &str) -> crate::weixin_agent::Result<()> {
        let mut state = self.state.lock().await;
        state.update_sync_buf(sync_buf);
        if let Err(e) = state.save(&self.working_dir) {
            warn!("Failed to persist WeChat sync cursor: {}", e);
        }
        Ok(())
    }

    async fn on_token_stale(&self, _info: &TokenStaleInfo) -> crate::weixin_agent::Result<()> {
        // Terminal: polling can't recover without a fresh QR login.
        self.token_stale.store(true, Ordering::SeqCst);
        self.poll_cancel.cancel();
        let _ = self.event_tx.send(PlatformEvent::Disconnected).await;

        // Counts only — never token or cursor content. `-14` (credential
        // replaced by a new scan) and `-2` (anti-flood) demand opposite actions
        // (re-login vs wait), and the recorded counters are what let a host
        // rule out "re-scan wiped the context tokens ⇒ pushes can't work" on
        // the spot instead of over a day of inference.
        let (context_token_peers, sync_buf_len) = {
            let state = self.state.lock().await;
            (
                state.context_tokens.len(),
                state.sync_buf.as_ref().map_or(0, |s| s.len()),
            )
        };
        tracing::error!(
            context_token_peers = context_token_peers,
            sync_buf_len = sync_buf_len,
            "WeChat bot token is stale (errcode {}): the credential was replaced, \
             likely by a scan elsewhere — this is NOT the anti-flood code ({}), which \
             is transient and needs no re-login. Run `robit-wechat login` to \
             re-authenticate, then restart the bot.",
            ERRCODE_TOKEN_STALE,
            ERRCODE_ANTI_FLOOD,
        );
        Ok(())
    }
}

impl WechatHandlerBridge {
    /// Download + decrypt one inbound media item into the media directory.
    async fn save_inbound_media(
        &self,
        ctx: &MessageContext,
        media: &MediaInfo,
    ) -> std::result::Result<MediaAttachment, String> {
        tokio::fs::create_dir_all(&self.media_dir)
            .await
            .map_err(|e| format!("create media dir failed: {}", e))?;

        let filename = inbound_media_filename(media);
        let dest = self.media_dir.join(&filename);
        ctx.download_media(media, &dest)
            .await
            .map_err(|e| format!("CDN download failed: {}", e))?;
        debug!("Saved WeChat inbound media to {}", dest.display());

        Ok(MediaAttachment {
            content_type: mime_for_media(media.media_type),
            url: media.url.clone().unwrap_or_default(),
            filename: Some(filename),
            size: media.file_size,
            width: None,
            height: None,
            local_path: Some(dest),
        })
    }
}

/// MIME type for an inbound media item.
///
/// Exhaustive by design: the vendored `MediaType` lives in this crate, so its
/// `#[non_exhaustive]` no longer suppresses the compiler's exhaustiveness
/// check — a revendor that adds a variant fails here loudly instead of
/// silently falling through (VENDOR.md sync checklist).
fn mime_for_media(media_type: MediaType) -> String {
    match media_type {
        MediaType::Image => "image/jpeg",
        MediaType::Video => "video/mp4",
        MediaType::Voice => "audio/silk",
        MediaType::File => "application/octet-stream",
    }
    .to_string()
}

/// Sanitized local filename for an inbound media item. A timestamp prefix
/// avoids collisions; the original name is kept for generic files.
fn inbound_media_filename(media: &MediaInfo) -> String {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let base = match media.media_type {
        MediaType::File => media
            .file_name
            .as_deref()
            .map(sanitize_filename)
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "file.bin".to_string()),
        MediaType::Image => "image.jpg".to_string(),
        MediaType::Video => "video.mp4".to_string(),
        MediaType::Voice => "voice.silk".to_string(),
    };
    format!("wx-{}-{}", ts, base)
}

/// Strip path separators and control characters from a filename, and drop
/// leading non-alphanumeric filler (e.g. `..\evil\a.txt` → `evil_a.txt`).
fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ' | '(' | ')') {
                c
            } else {
                '_'
            }
        })
        .collect();
    cleaned
        .trim()
        .trim_start_matches(|c: char| !c.is_alphanumeric())
        .to_string()
}

/// Extract the peer user ID from a platform chat_id.
fn peer_from_chat_id(chat_id: &str) -> std::result::Result<&str, AgentError> {
    chat_id.strip_prefix("private:").ok_or_else(|| {
        AgentError::InternalError(format!(
            "Invalid chat_id '{}': expected 'private:{{id}}' (WeChat is 1:1 only)",
            chat_id
        ))
    })
}

#[async_trait]
impl PlatformAdapter for WechatPlatformAdapter {
    fn capabilities() -> PlatformCaps {
        PlatformCaps::wechat()
    }

    fn platform_name() -> &'static str {
        "wechat"
    }

    /// Per-channel override (config) of the platform default progress-hint
    /// policy; WeChat defaults to `off`.
    fn hint_policy(&self) -> HintPolicy {
        self.progress_hint
            .unwrap_or_else(|| Self::capabilities().progress_hints)
    }

    /// Per-channel typing policy: the config gate (default on since the
    /// real-device probe confirmed client rendering, design §11), not the raw
    /// capability — WeChat supports typing and lights it unless the operator
    /// opts out with `typing = false`.
    fn typing_enabled(&self) -> bool {
        self.typing.is_some()
    }

    /// Busy-state signal: resolve the peer's current context token and hand
    /// the transition to the typing controller, which spawns all HTTP work
    /// and returns promptly (trait contract). Typing bypasses the message
    /// send budget — sendtyping is a separate endpoint that produces no
    /// chat message; the controller paces itself (refresh cadence + breaker).
    async fn set_typing(&self, chat_id: &str, active: bool) -> Result<()> {
        let Some(controller) = &self.typing else {
            return Ok(());
        };
        let peer = peer_from_chat_id(chat_id)?;
        let token = self.outbound_context_token(peer).await;
        controller.set(peer, active, token).await;
        Ok(())
    }

    async fn send_message(&self, chat_id: &str, text: &str) -> Result<SendResult> {
        self.send_text_inner(chat_id, text, WaitMode::Final)
            .await?
            .ok_or_else(|| {
                AgentError::InternalError(
                    "WeChat send unexpectedly skipped under the final wait mode".to_string(),
                )
            })
    }

    async fn send_message_best_effort(
        &self,
        chat_id: &str,
        text: &str,
    ) -> Result<Option<SendResult>> {
        self.send_text_inner(chat_id, text, WaitMode::BestEffort)
            .await
    }

    async fn upload_file(
        &self,
        _chat_id: &str,
        file_path: &str,
        _media_type: &str,
    ) -> Result<UploadResult> {
        // The WeChat protocol SDK uploads and sends media in one call
        // (`send_media`), so there is no standalone upload step. Return the
        // local path as the "URL" and let `send_media_message` consume it.
        if !Path::new(file_path).is_file() {
            return Err(AgentError::InternalError(format!(
                "File not found: {}",
                file_path
            )));
        }
        Ok(UploadResult {
            file_id: file_path.to_string(),
            url: file_path.to_string(),
        })
    }

    async fn send_media_message(
        &self,
        chat_id: &str,
        file_url: &str,
        _file_name: &str,
        _media_type: &str,
    ) -> Result<SendResult> {
        let peer = peer_from_chat_id(chat_id)?;
        self.throttle
            .reserve(WaitMode::Final, &self.shutdown)
            .await
            .map_err(throttle_to_agent_error)?;
        self.persist_throttle().await;

        let token = self.outbound_context_token(peer).await;
        let path = Path::new(file_url);
        match self.client.send_media(peer, path, token.as_deref()).await {
            Ok(result) => {
                debug!("WeChat media sent to {} (id={})", chat_id, result.message_id);
                Ok(SendResult {
                    msg_id: result.message_id,
                })
            }
            Err(e) => {
                // A media send is one segment by construction.
                let ctx = SendCtx {
                    chat_id,
                    segments_sent: 0,
                    segments_total: 1,
                    context_token_present: token.is_some(),
                };
                Err(self.map_send_error(e, ctx).await)
            }
        }
    }

    async fn recv_event(&self) -> Result<PlatformEvent> {
        self.event_rx
            .lock()
            .await
            .recv()
            .await
            .ok_or_else(|| AgentError::InternalError("WeChat event channel closed".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::prelude::*;

    /// In-memory `MakeWriter`, so a test can assert on the bytes a layer renders
    /// (i.e. what really lands in a log file) instead of on internal structures.
    #[derive(Clone, Default)]
    struct SharedBuffer(Arc<std::sync::Mutex<Vec<u8>>>);

    struct BufferHandle<'a>(&'a Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for BufferHandle<'_> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SharedBuffer {
        type Writer = BufferHandle<'a>;
        fn make_writer(&'a self) -> Self::Writer {
            BufferHandle(&self.0)
        }
    }

    impl SharedBuffer {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap().clone()).into_owned()
        }
    }

    #[test]
    fn anti_flood_fields_carry_the_decision_variables() {
        let config = ThrottleConfig::default();
        let ctx = SendCtx {
            chat_id: "private:ou_ab12",
            segments_sent: 1,
            segments_total: 3,
            context_token_present: true,
        };
        let fields = anti_flood_fields(&ctx, 7, &config);

        assert_eq!(fields.chat_id, "private:ou_ab12");
        assert_eq!(fields.segments_total, 3);
        assert_eq!(fields.segments_sent, 1);
        assert_eq!(fields.cooldown_secs_set, config.cooldown.as_secs());
        assert_eq!(fields.recent_sends_in_window, 7);
        assert_eq!(fields.window_sends, config.window_sends);
        assert!(fields.context_token_present);
    }

    /// **L3.2**: the rendered warning must carry every variable a host needs to
    /// attribute a -2 on its own — previously that required inferring from
    /// millisecond gaps between unrelated lines. Captured through the real fmt
    /// layer so the assertion covers what actually lands in a log file.
    #[test]
    fn anti_flood_warning_renders_with_all_fields_and_no_secret() {
        let buffer = SharedBuffer::default();
        let layer = tracing_subscriber::fmt::layer()
            .with_writer(buffer.clone())
            .with_ansi(false)
            .with_filter(tracing_subscriber::EnvFilter::new("robit_wechat=warn"));
        let subscriber = tracing_subscriber::registry().with(layer);

        let config = ThrottleConfig::default();
        let ctx = SendCtx {
            chat_id: "private:ou_ab12",
            segments_sent: 0,
            segments_total: 1,
            context_token_present: false,
        };
        let fields = anti_flood_fields(&ctx, 3, &config);
        tracing::subscriber::with_default(subscriber, || {
            warn_anti_flood(&fields, Duration::from_secs(120));
        });

        let text = buffer.text();
        for key in ANTI_FLOOD_FIELDS {
            assert!(
                text.contains(&format!("{}=", key)),
                "missing field {} in rendered warn:\n{}",
                key,
                text
            );
        }
        // Prose shape preserved for hosts that grep this line.
        assert!(text.contains("ret=-2"), "in:\n{}", text);
        assert!(text.contains("prepare failed"), "in:\n{}", text);
        // Not "self-heals within minutes" any more: production data spans hours.
        assert!(!text.contains("self-heals within minutes"), "in:\n{}", text);
        assert!(!text.contains("account-level rate limit"), "in:\n{}", text);
        // Leak canary: a token/cursor-shaped run of characters must never appear.
        assert!(
            text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
                .all(|chunk| chunk.len() < 24),
            "possible credential material in rendered warn:\n{}",
            text
        );
    }

    /// The boolean is the only token-related field by construction: `SendCtx`
    /// cannot carry a token value, so "did we have context?" is answerable
    /// without ever writing one to disk.
    #[test]
    fn only_token_shaped_field_is_the_boolean() {
        let tokenish: Vec<&str> = ANTI_FLOOD_FIELDS
            .iter()
            .map(|name| *name)
            .filter(|name| name.contains("token"))
            .collect();
        assert_eq!(tokenish, vec!["context_token_present"]);
    }

    /// **L3.1**: `-14` and `-2` require opposite actions (re-login vs wait), so
    /// the stale-token line has to name the other code and say which is which.
    #[test]
    fn error_code_guidance_is_disjoint() {
        assert_eq!(ERRCODE_ANTI_FLOOD, -2);
        assert_eq!(ERRCODE_TOKEN_STALE, -14);
    }

    /// `OutboundState` defaults to "no budget information, not cooling".
    #[test]
    fn outbound_state_defaults_to_idle() {
        let state = OutboundState::default();
        assert!(!state.enabled);
        assert_eq!(state.cooldown_until_ms, 0);
        assert!(state.cooldown_remaining.is_none());
        assert_eq!(state.sends_in_window, 0);
    }

    /// **L1 self-guard**: this crate's diagnostics must stay enabled by robit's
    /// own default filter. An embedder that does not name `robit_wechat` would
    /// otherwise lose every line below `ERROR` silently — including the -2
    /// incident warning above — and had no way to notice. Asserting here (rather
    /// than only in `robit-ai`) means a future whitelist edit breaks *this*
    /// crate's test suite instead of a production incident six hours later.
    #[test]
    fn platform_crate_is_visible_in_default_log_filter() {
        if std::env::var_os("RUST_LOG").filter(|v| !v.is_empty()).is_some() {
            return; // RUST_LOG owns the filter entirely
        }
        let directives = robit_ai::build_log_filter(None, &["host_crate"], &[]).to_string();
        assert!(
            directives.contains("robit_wechat=info"),
            "robit-ai stopped enabling this crate by default; embedders would \
             silently lose all warn-level WeChat diagnostics: {}",
            directives
        );
    }

    #[test]
    fn backoff_grows_then_caps() {
        assert_eq!(reconnect_backoff(1), Duration::from_secs(1));
        assert_eq!(reconnect_backoff(3), Duration::from_secs(4));
        assert_eq!(reconnect_backoff(6), Duration::from_secs(30));
        assert_eq!(reconnect_backoff(100), Duration::from_secs(30));
    }

    #[test]
    fn peer_extraction() {
        assert_eq!(peer_from_chat_id("private:wxid_1").unwrap(), "wxid_1");
        assert!(peer_from_chat_id("group:g1").is_err());
        assert!(peer_from_chat_id("bogus").is_err());
    }

    #[test]
    fn mime_mapping() {
        assert_eq!(mime_for_media(MediaType::Image), "image/jpeg");
        assert_eq!(mime_for_media(MediaType::Voice), "audio/silk");
    }

    #[test]
    fn sanitize_strips_path_separators() {
        assert_eq!(sanitize_filename("..\\evil\\a.txt"), "evil_a.txt");
        assert_eq!(sanitize_filename("对账单 v1.csv"), "对账单 v1.csv");
        assert_eq!(sanitize_filename(""), "");
    }

    #[test]
    fn hint_policy_config_parsing() {
        assert_eq!(parse_hint_policy("off"), Some(HintPolicy::Off));
        assert_eq!(parse_hint_policy(" Off "), Some(HintPolicy::Off));
        assert_eq!(parse_hint_policy("best_effort"), Some(HintPolicy::BestEffort));
        assert_eq!(parse_hint_policy("best-effort"), Some(HintPolicy::BestEffort));
        assert_eq!(parse_hint_policy("always"), Some(HintPolicy::Always));
        // Unknown values fall back to the platform default instead of failing.
        assert_eq!(parse_hint_policy("sometimes"), None);
    }

    #[test]
    fn anti_flood_is_only_errcode_minus_two() {
        let flood = crate::weixin_agent::Error::Api {
            errcode: -2,
            errmsg: "prepare failed".to_string(),
        };
        assert!(is_anti_flood(&flood));

        // -14 (stale token), HTTP-status codes and zero must NOT be treated as
        // rate limiting: only the explicit anti-flood code is transient.
        for code in [-14, 0, 400, 429, 500] {
            let other = crate::weixin_agent::Error::Api {
                errcode: code,
                errmsg: "no".to_string(),
            };
            assert!(!is_anti_flood(&other), "errcode {code} must not be a rate limit");
        }
    }

    #[test]
    fn from_config_applies_rate_limit_and_hint_overrides() {
        let toml_str = r#"
            [providers.x]
            base_url = "https://x"
            api_key = "k"
            [[providers.x.models]]
            id = "m"

            [channels.wechat_bot]
            bot_token = "tok"
            progress_hint = "best_effort"

            [channels.wechat_bot.rate_limit]
            window_sends = 6
            cooldown_secs = 45
        "#;
        let config: RobitConfig = toml::from_str(toml_str).unwrap();
        let dir = std::env::temp_dir().join("robit-wechat-rate-limit-test");
        let cfg = WechatConfig::from_config(&config, &dir).unwrap();

        assert_eq!(cfg.rate_limit.window_sends, 6);
        assert_eq!(cfg.rate_limit.cooldown,
            Duration::from_secs(45));
        // Unspecified fields keep the documented defaults.
        assert!(cfg.rate_limit.enabled);
        assert_eq!(cfg.rate_limit.min_interval, Duration::from_millis(2_000));
        assert_eq!(cfg.rate_limit.window_len, Duration::from_secs(180));
        assert_eq!(cfg.progress_hint, Some(HintPolicy::BestEffort));
    }

    #[test]
    fn from_config_without_rate_limit_section_is_enabled_by_default() {
        let toml_str = r#"
            [providers.x]
            base_url = "https://x"
            api_key = "k"
            [[providers.x.models]]
            id = "m"

            [channels.wechat_bot]
            bot_token = "tok"
        "#;
        let config: RobitConfig = toml::from_str(toml_str).unwrap();
        let dir = std::env::temp_dir().join("robit-wechat-rate-limit-default-test");
        let cfg = WechatConfig::from_config(&config, &dir).unwrap();
        assert_eq!(cfg.rate_limit, ThrottleConfig::default());
        assert!(cfg.progress_hint.is_none(), "no override → platform default (off)");
    }

    #[test]
    fn from_config_requires_token() {
        let toml_str = r#"
            [providers.x]
            base_url = "https://x"
            api_key = "k"
            [[providers.x.models]]
            id = "m"
        "#;
        let config: RobitConfig = toml::from_str(toml_str).unwrap();
        let dir = std::env::temp_dir().join("robit-wechat-cfg-test");
        // No [channels.wechat_bot] and no state file → error.
        assert!(WechatConfig::from_config(&config, &dir).is_err());

        // With a state file present the token is picked up.
        let mut state = WechatState::default();
        state.bot_token = Some("tok-from-login".into());
        state.save(&dir).unwrap();
        let cfg = WechatConfig::from_config(&config, &dir).unwrap();
        assert_eq!(cfg.bot_token, "tok-from-login");
        std::fs::remove_file(WechatState::path(&dir)).ok();
    }

    #[test]
    fn from_config_prefers_config_token() {
        let toml_str = r#"
            [providers.x]
            base_url = "https://x"
            api_key = "k"
            [[providers.x.models]]
            id = "m"
            [channels.wechat_bot]
            bot_token = "tok-from-config"
        "#;
        let config: RobitConfig = toml::from_str(toml_str).unwrap();
        let dir = std::env::temp_dir().join("robit-wechat-cfg-test2");
        let mut state = WechatState::default();
        state.bot_token = Some("tok-from-login".into());
        state.save(&dir).unwrap();
        let cfg = WechatConfig::from_config(&config, &dir).unwrap();
        assert_eq!(cfg.bot_token, "tok-from-config");
        std::fs::remove_file(WechatState::path(&dir)).ok();
    }

    #[test]
    fn from_config_typing_defaults_on() {
        let toml_str = r#"
            [providers.x]
            base_url = "https://x"
            api_key = "k"
            [[providers.x.models]]
            id = "m"
            [channels.wechat_bot]
            bot_token = "tok"
        "#;
        let config: RobitConfig = toml::from_str(toml_str).unwrap();
        let dir = std::env::temp_dir().join("robit-wechat-typing-default-test");
        let cfg = WechatConfig::from_config(&config, &dir).unwrap();
        assert!(cfg.typing, "typing defaults on: real-device probe (2026-12-02) confirmed client rendering");
        assert_eq!(cfg.typing_refresh, Duration::from_secs(10));
    }

    #[test]
    fn from_config_typing_override() {
        let toml_str = r#"
            [providers.x]
            base_url = "https://x"
            api_key = "k"
            [[providers.x.models]]
            id = "m"
            [channels.wechat_bot]
            bot_token = "tok"
            typing = false
            typing_refresh_secs = 0
        "#;
        let config: RobitConfig = toml::from_str(toml_str).unwrap();
        let dir = std::env::temp_dir().join("robit-wechat-typing-override-test");
        let cfg = WechatConfig::from_config(&config, &dir).unwrap();
        assert!(!cfg.typing, "operator opt-out must be honored");
        assert_eq!(cfg.typing_refresh, Duration::ZERO, "0 = send once, no refresh");
    }
}
