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

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use robit_agent::error::{AgentError, NotReadyReason, Result};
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

use crate::state::{now_ms, WechatState};
use crate::typing::{SdkTyping, TypingController};

/// Server-side generic rejection code: `{"ret":-2,"errmsg":"…"}`.
///
/// **`-2` is not a rate-limit code.** The iLink protocol reference lists it as
/// *参数错误 / 检查请求体* and documents no throttling code at all
/// (<https://www.wechatbot.dev/zh/protocol>), and the server distinguishes the
/// actual causes through `errmsg` — see [`classify_reject`]. robit called this
/// `ERRCODE_ANTI_FLOOD` and armed a cooldown on every hit, which mislabeled days
/// of per-conversation-token expiry as send flooding
/// (`docs/robit-rfc-outbound-error-families.md`).
///
/// A genuine burst does exist and also answers `prepare failed` (the protocol
/// SDK's own 34s/18-sends note), so `errmsg` alone cannot separate the two
/// families — the local window occupancy in the same WARN line is the other
/// half of the judgement.
const ERRCODE_REJECTED: i32 = -2;

/// Server-side "credential replaced" code, surfaced by the SDK as
/// [`MessageHandler::on_token_stale`] rather than as a send error.
///
/// Kept next to [`ERRCODE_REJECTED`] because they are constantly confused in the
/// field, and the three remedies are mutually exclusive — an operator who picks
/// the wrong one waits forever:
///
/// | code / errmsg | cause | action |
/// |---|---|---|
/// | `-2` / `prepare failed` | our per-conversation `context_token` was rejected | **the peer must send us a message first**; waiting, restarting and retrying all fail |
/// | `-2` / `prepare failed` *with the local window full* | genuine send burst | **wait**; the limit clears itself |
/// | `-2` / `unknown error` | conversation/session expired | peer re-activates the bot |
/// | `-2` / `invalid arguments` | request body rejected | our bug or an upstream contract change — no user action helps |
/// | `-14` | this `bot_token` was replaced (typically a QR scan elsewhere) | **re-login** + restart; waiting never recovers |
///
/// All of them survive a restart, so "it came back after a reboot" identifies
/// none of them.
const ERRCODE_TOKEN_STALE: i32 = -14;

/// `errmsg` value: the outbound call's `context_token` was missing or rejected.
const ERRMSG_PREPARE_FAILED: &str = "prepare failed";
/// `errmsg` value: the conversation/session itself is gone.
const ERRMSG_UNKNOWN_ERROR: &str = "unknown error";
/// `errmsg` value: the request body itself was rejected.
const ERRMSG_INVALID_ARGUMENTS: &str = "invalid arguments";

/// Which family a server rejection belongs to.
///
/// Derived from `errcode` + `errmsg` (both already on the SDK's `Error::Api`, so
/// this costs no plumbing) plus, where needed, one piece of local evidence:
/// whether our own send window was full at the time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RejectFamily {
    /// `prepare failed` with a token we believed was live: the peer has to send
    /// something before we can write to the conversation again.
    TokenRejected,
    /// `unknown error`: the conversation/session expired.
    SessionExpired,
    /// `invalid arguments`: the request body was rejected outright.
    BadRequest,
    /// A `-2` whose `errmsg` we do not recognize. Reported as rate limiting
    /// (the historical behavior) **with a warning that the classification is a
    /// guess**, so an unfamiliar server string surfaces instead of silently
    /// inheriting a label.
    Unrecognized,
    /// Not a rejection we classify: some other code / transport error.
    Other,
}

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
    /// Per-process outbound send budget (conservative defaults, enabled).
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

/// Writability of **one** conversation, from
/// [`WechatPlatformAdapter::conversation_state`].
///
/// The budget (`OutboundState`) answers "am I allowed to send yet"; this answers
/// "would this peer accept one at all" — the question behind `ret=-2`. All
/// fields are booleans, integers and an enum: no token material is reachable
/// through this type by construction.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConversationState {
    /// Whether we hold any context token for this peer.
    pub token_present: bool,
    /// How long ago that token arrived inbound. `None` = never observed, or
    /// inherited from a pre-age state file — deliberately not reported as fresh.
    pub token_age: Option<Duration>,
    /// Set while the server refuses writes to this peer; cleared by its next
    /// inbound message. The host's "tell the user to say something first" cue.
    pub not_ready: Option<NotReadyReason>,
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
    /// Per-process outbound send budget. Shared by every outbound path
    /// (text, media, hints) so one quota domain is enforced per adapter
    /// instance — note this is *not* the server's own scope: two processes
    /// sharing one bot credential each keep a separate budget.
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
    /// Peers the server refuses writes for until they message us (the
    /// `context_token` / session families). In-memory only on purpose: the
    /// durable truth is the persisted token **age**, and a latch restored from a
    /// previous process could suppress a conversation that a restart-time
    /// inbound already made writable again.
    not_ready: Arc<Mutex<NotReadyLatch>>,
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

/// Which family a failed outbound call belongs to, read off `errcode` + `errmsg`.
///
/// Both fields are already on the SDK's `Error::Api`, so this is pure string
/// inspection — no new plumbing, no new state. Unknown codes are `Other`, which
/// keeps the old behavior: other `Error::Api` values include HTTP status codes
/// synthesized by the SDK's `api_post` / `api_get` paths (a 502 is *not* a
/// rate limit and must not arm a cooldown either).
fn classify_reject(error: &crate::weixin_agent::Error) -> RejectFamily {
    let crate::weixin_agent::Error::Api { errcode, errmsg } = error else {
        return RejectFamily::Other;
    };
    if *errcode != ERRCODE_REJECTED {
        return RejectFamily::Other;
    }
    // iLink's `errmsg` is a fixed server string; compare case-insensitively and
    // tolerate surrounding whitespace, but do not fuzzy-match: an unrelated
    // string must land in `Unrecognized` and say so, not inherit a label.
    let msg = errmsg.trim().to_ascii_lowercase();
    if msg == ERRMSG_PREPARE_FAILED {
        RejectFamily::TokenRejected
    } else if msg == ERRMSG_UNKNOWN_ERROR {
        RejectFamily::SessionExpired
    } else if msg.contains(ERRMSG_INVALID_ARGUMENTS) {
        RejectFamily::BadRequest
    } else {
        RejectFamily::Unrecognized
    }
}

/// What the adapter does about a classified rejection, decided apart from the
/// I/O so it can be tested without a protocol client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RejectAction {
    /// Arm the local send-budget cooldown (affects every later send).
    arm_cooldown: bool,
    /// Refuse further sends to this peer until it messages us.
    latch_peer: bool,
    /// Surface as [`AgentError::RateLimited`] instead of
    /// [`AgentError::ConversationNotReady`].
    as_rate_limited: bool,
    /// Say out loud that the classification is a guess.
    uncertain: bool,
}

/// Decide the action.
///
/// `window_saturated` is the burst cross-check: `prepare failed` is what the
/// server answers for **both** a dead `context_token` and a real send flood (the
/// protocol SDK's own burst notes say so), so `errmsg` cannot separate them and
/// the local window is the tie-breaker. A full window makes flooding the better
/// guess, which is why that combination still arms a cooldown instead of latching
/// the peer — the reverse mistake (latching a peer after a genuine flood) would
/// suppress a conversation that is actually writable.
fn reject_action(family: RejectFamily, window_saturated: bool) -> RejectAction {
    match family {
        RejectFamily::TokenRejected if window_saturated => RejectAction {
            arm_cooldown: true,
            latch_peer: false,
            as_rate_limited: true,
            uncertain: false,
        },
        RejectFamily::TokenRejected | RejectFamily::SessionExpired => RejectAction {
            arm_cooldown: false,
            latch_peer: true,
            as_rate_limited: false,
            uncertain: false,
        },
        RejectFamily::BadRequest => RejectAction {
            arm_cooldown: false,
            latch_peer: false,
            as_rate_limited: false,
            uncertain: false,
        },
        RejectFamily::Unrecognized => RejectAction {
            arm_cooldown: true,
            latch_peer: false,
            as_rate_limited: true,
            uncertain: true,
        },
        RejectFamily::Other => RejectAction {
            arm_cooldown: false,
            latch_peer: false,
            as_rate_limited: false,
            uncertain: false,
        },
    }
}

/// Hosts that destroy or re-request a token on a rejection make it worse, not
/// better: iLink refuses a tokenless send unconditionally, so the reply can
/// never land (documented in the wild as `hermes-agent#147821`, and the reason
/// robit does not copy the "delete the token and retry without one" recovery
/// some other SDKs use). The reject path therefore **only reads** tokens — it
/// latches a read-side gate and never writes `context_tokens`; the sole writer
/// is the inbound path, and `remove_context_token` exists for re-login/reset.
/// See `only_burst_shapes_arm_the_send_budget` for the budget half of the rule.
#[derive(Debug, Default)]
struct NotReadyLatch {
    peers: HashMap<String, NotReadyReason>,
}

impl NotReadyLatch {
    fn reason(&self, peer: &str) -> Option<NotReadyReason> {
        self.peers.get(peer).copied()
    }

    /// Returns `true` when this is a *new* latch, i.e. the first refusal of the
    /// incident. Everything after it fails fast and stays quiet.
    fn latch(&mut self, peer: &str, reason: NotReadyReason) -> bool {
        match self.peers.get(peer) {
            Some(existing) if *existing == reason => false,
            _ => {
                self.peers.insert(peer.to_string(), reason);
                true
            }
        }
    }

    fn clear(&mut self, peer: &str) {
        self.peers.remove(peer);
    }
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
        let not_ready = Arc::new(Mutex::new(NotReadyLatch::default()));

        let handler = WechatHandlerBridge {
            event_tx,
            state: Arc::clone(&shared_state),
            working_dir: config.working_dir.clone(),
            media_dir: media_dir.clone(),
            poll_cancel: poll_cancel.clone(),
            token_stale: Arc::clone(&token_stale),
            not_ready: Arc::clone(&not_ready),
        };

        let client = WeixinClient::builder(sdk_config)
            .on_message(handler)
            .with_cancel_token(poll_cancel.clone())
            .build()
            .map_err(|e| AgentError::InternalError(format!("WeChat client build failed: {}", e)))?;
        let client = Arc::new(client);
        // Restore outbound context tokens from the persisted state.
        client.context_tokens().import(state.context_tokens.clone());

        // Restore the send budget: a server-side burst limit outlives the process
        // (unlike our local window, which starts empty), so an in-memory-only
        // budget would be blank exactly when a restart-triggered burst could hit
        // the wall again.
        let throttle = Arc::new(SendLimiter::new(config.rate_limit.clone()));
        throttle.restore(&state.outbound).await;
        let restored_at = now_ms();
        if state.outbound.cooldown_until_ms > restored_at {
            warn!(
                cooldown_remaining_secs = (state.outbound.cooldown_until_ms - restored_at) / 1000,
                "Restored WeChat outbound cooldown: ~{}s remaining. A server-side burst \
                 limit survives restarts, so this is NOT a clean state — but the remaining \
                 time is only our LOCAL suggestion, not proof the server is accepting \
                 sends again. Note most ret=-2 refusals are not this family at all \
                 (they need the peer to message us first, see classify_reject)",
                (state.outbound.cooldown_until_ms - restored_at) / 1000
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
            not_ready,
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
    /// on every burst-family cooldown. Shares the state mutex with the inbound
    /// bridge, so writes are naturally serialized.
    async fn persist_throttle(&self) {
        let snapshot = self.throttle.snapshot().await;
        let mut state = self.state.lock().await;
        state.outbound = snapshot;
        if let Err(e) = state.save(&self.working_dir) {
            warn!("Failed to persist WeChat send budget: {}", e);
        }
    }

    /// Send text through the per-process send budget.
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

        // A peer the server already refused for token/session reasons stays
        // unwritable until it speaks. Fail fast: no slot consumed, no HTTP call,
        // no repeat warning for the same incident.
        if let Some(reason) = self.not_ready.lock().await.reason(&peer) {
            debug!(
                "WeChat send skipped for {} (conversation not ready: {})",
                chat_id,
                reason.as_str()
            );
            return match mode {
                WaitMode::Final => Err(AgentError::ConversationNotReady {
                    reason,
                    message: format!(
                        "WeChat refuses sends to {} until it sends us a message",
                        chat_id
                    ),
                }),
                WaitMode::BestEffort => Ok(None),
            };
        }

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
                        context_token_age: self.context_token_age(&peer).await,
                    };
                    let mapped = self.map_send_error(e, ctx).await;
                    if i > 0 {
                        // Partial failure: abandon remaining segments, return what we have.
                        // Structured so a host can tell "delivered" from "only the
                        // first segment landed" without diffing log timestamps.
                        warn!(
                            chat_id = chat_id,
                            segments_total = outbound.segments.len(),
                            segments_sent = i,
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

    /// Classify a failed outbound call into the family a host can act on.
    ///
    /// `-2` is **not one thing**. `errmsg` splits it into a dead
    /// `context_token` (the peer must message us), an expired session (needs
    /// re-activation), and a rejected request body (our bug) — none of which a
    /// cooldown or a retry can fix — apart from the genuine send burst, which is
    /// the only shape that may consume budget state. Before this split every
    /// `-2` armed a 120s local cooldown, so a parameter error on one peer
    /// silently held back replies to conversations that were perfectly writable.
    ///
    /// No family deletes or re-requests a token: iLink rejects a tokenless send
    /// outright, so destroying one turns a recoverable failure into a lost
    /// message.
    async fn map_send_error(&self, error: crate::weixin_agent::Error, ctx: SendCtx<'_>) -> AgentError {
        let family = classify_reject(&error);
        if family == RejectFamily::Other {
            return AgentError::InternalError(format!("WeChat send failed: {}", error));
        }

        let config = self.throttle.config();
        // `reserve()` already took a slot for this attempt, so this count includes
        // the refused send — the number an operator compares against the cap.
        let in_window = self.throttle.window_usage().await;
        let window_saturated = config.enabled && in_window >= config.window_sends as usize;
        let action = reject_action(family, window_saturated);
        let fields = reject_fields(&ctx, family, errmsg_of(&error), in_window, config);

        if action.arm_cooldown {
            let fresh = self.throttle.note_throttled(config.cooldown);
            self.persist_throttle().await;
            if fresh {
                warn_flood(&fields, config.cooldown, action.uncertain);
            }
            return AgentError::RateLimited {
                // Local pacing suggestion, not the server's recovery time.
                retry_after_secs: Some(config.cooldown.as_secs()),
                message: format!("{}", error),
            };
        }

        let reason = match family {
            RejectFamily::SessionExpired => NotReadyReason::SessionExpired,
            RejectFamily::BadRequest => NotReadyReason::MalformedRequest,
            // TokenRejected, and the only remaining interpretation of a
            // non-burst `-2`: we cannot write until the peer speaks.
            _ => NotReadyReason::NeedsInbound,
        };

        let announce = if action.latch_peer {
            // Latch, and warn only on the transition: the point of the gate is
            // that later sends fail fast and quietly instead of re-earning the
            // same refusal.
            self.not_ready.lock().await.latch(ctx.peer(), reason)
        } else {
            // `BadRequest` is our own defect, not a state of the conversation:
            // no gate, and every occurrence is worth showing.
            true
        };
        if announce {
            warn_not_ready(&fields, reason);
        }

        AgentError::ConversationNotReady {
            reason,
            message: format!("{}", error),
        }
    }

    /// Host-readable view of the outbound send budget.
    ///
    /// Answers "can I push right now, and how long until I can?" without making
    /// the host re-implement the window math or read `wechat-state.json`.
    /// `snapshot()`-style raw timestamps are deliberately not returned: they are
    /// only pruned on `reserve`/`restore`, so a host counting them over-reports
    /// after an idle period.
    ///
    /// Budget only — per-conversation writability is a different question, see
    /// [`Self::conversation_state`].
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

    /// Host-readable writability of **one** conversation.
    ///
    /// This is the question `ret=-2` actually asks: not "may I send" (budget) but
    /// "will this peer accept a message at all". `token_age` is `None` when we
    /// have no observed token or inherited one from a pre-age state file —
    /// unknown is reported as unknown, never as "fresh".
    pub async fn conversation_state(&self, chat_id: &str) -> ConversationState {
        let Ok(peer) = peer_from_chat_id(chat_id) else {
            return ConversationState::default();
        };
        let now = now_ms();
        let token_present = self.client.context_tokens().get(peer).is_some()
            || self.state.lock().await.context_tokens.contains_key(peer);
        let age_ms = self
            .state
            .lock()
            .await
            .context_token_age(peer, now)
            .map(|ms| Duration::from_millis(ms));
        let not_ready = self.not_ready.lock().await.reason(peer);
        ConversationState {
            token_present,
            token_age: age_ms,
            not_ready,
        }
    }

    /// Age of the peer's observed `context_token`, used for the WARN fields.
    ///
    /// Read from the persisted stamp, not the SDK's in-memory store: the stamp is
    /// written in the same critical section as the token itself, so the pair
    /// cannot disagree, and it is the only view that survives a restart.
    async fn context_token_age(&self, peer: &str) -> Option<Duration> {
        let age_ms = self.state.lock().await.context_token_age(peer, now_ms());
        age_ms.map(Duration::from_millis)
    }
}

/// One outbound attempt, for diagnostics only.
///
/// Carries no message text and no context token value: `context_token_present`
/// is a boolean and `context_token_age` is an integer, so the
/// "cold-context vs flooding" question is answerable from one log line while a
/// token can never reach disk.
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
    /// How long ago that token was seen inbound (`None` = never observed).
    context_token_age: Option<Duration>,
}

impl SendCtx<'_> {
    /// The peer part of `chat_id` (`"private:{id}"`); falls back to the whole
    /// string for a malformed id so a log line never loses its subject.
    fn peer(&self) -> &str {
        self.chat_id.strip_prefix("private:").unwrap_or(self.chat_id)
    }
}

/// The variable set of one rejection, computed apart from the `warn!` call so it
/// is testable without mocking the protocol client (`WeixinClient` is a concrete
/// SDK type, and building a trait seam for it would cost more than every other
/// item here together).
#[derive(Debug, Clone, PartialEq, Eq)]
struct RejectFields {
    chat_id: String,
    family: &'static str,
    errmsg: String,
    segments_total: usize,
    segments_sent: usize,
    cooldown_secs_set: u64,
    recent_sends_in_window: usize,
    window_sends: u32,
    context_token_present: bool,
    context_token_age_secs: Option<u64>,
}

fn reject_fields(
    ctx: &SendCtx<'_>,
    family: RejectFamily,
    errmsg: &str,
    recent_sends_in_window: usize,
    config: &ThrottleConfig,
) -> RejectFields {
    RejectFields {
        chat_id: ctx.chat_id.to_string(),
        family: family.label(),
        // Rejections never carry user content; `errmsg` is a fixed server string.
        errmsg: errmsg.to_string(),
        segments_total: ctx.segments_total,
        segments_sent: ctx.segments_sent,
        cooldown_secs_set: config.cooldown.as_secs(),
        recent_sends_in_window,
        window_sends: config.window_sends,
        context_token_present: ctx.context_token_present,
        context_token_age_secs: ctx.context_token_age.map(|d| d.as_secs()),
    }
}

/// Stable lowercase label for logs (`family=` field).
impl RejectFamily {
    fn label(self) -> &'static str {
        match self {
            Self::TokenRejected => "token_rejected",
            Self::SessionExpired => "session_expired",
            Self::BadRequest => "bad_request",
            Self::Unrecognized => "unrecognized",
            Self::Other => "other",
        }
    }
}

/// The server's `errmsg` string of an API rejection, empty for non-API errors.
fn errmsg_of(error: &crate::weixin_agent::Error) -> &str {
    match error {
        crate::weixin_agent::Error::Api { errmsg, .. } => errmsg,
        _ => "",
    }
}

/// Emit the burst-family warning.
///
/// The prose keeps its original leading shape (`ret=-2` / `prepare failed`) so
/// hosts grepping this line keep matching — that was an explicit compatibility
/// rule from 0.11.0. The first investigation step is now the token age, because
/// that is what the data said it was.
fn warn_flood(fields: &RejectFields, cooldown: Duration, uncertain: bool) {
    if uncertain {
        warn!(
            chat_id = %fields.chat_id,
            family = %fields.family,
            errmsg = %fields.errmsg,
            recent_sends_in_window = fields.recent_sends_in_window,
            window_sends = fields.window_sends,
            "WeChat outbound rejected with ret=-2 and an unrecognized errmsg \
             ('{}'): classifying it as rate limiting is a GUESS, not a diagnosis. \
             Check the iLink error table before acting on the cooldown. Cooling \
             down locally for {}s",
            fields.errmsg,
            cooldown.as_secs()
        );
        return;
    }
    warn!(
        chat_id = %fields.chat_id,
        family = %fields.family,
        errmsg = %fields.errmsg,
        segments_total = fields.segments_total,
        segments_sent = fields.segments_sent,
        cooldown_secs_set = fields.cooldown_secs_set,
        recent_sends_in_window = fields.recent_sends_in_window,
        window_sends = fields.window_sends,
        context_token_present = fields.context_token_present,
        context_token_age_secs = fields.context_token_age_secs,
        "WeChat outbound rejected (ret=-2, 'prepare failed') with the send window \
         full, so this is the genuine burst family: dense retries make it worse and \
         restarting the bot does NOT clear it. Check the local window first \
         (recent_sends_in_window vs window_sends); only then consider whether \
         another process shares this bot credential (each instance keeps its OWN \
         budget) or tune [channels.wechat_bot.rate_limit]. Cooling down locally for \
         {}s",
        cooldown.as_secs()
    );
}

/// Emit the "this conversation cannot be written" warning (once per peer per
/// incident — later attempts fail fast at the gate and stay quiet).
fn warn_not_ready(fields: &RejectFields, reason: NotReadyReason) {
    warn!(
        chat_id = %fields.chat_id,
        family = %fields.family,
        errmsg = %fields.errmsg,
        reason = %reason.as_str(),
        segments_total = fields.segments_total,
        segments_sent = fields.segments_sent,
        recent_sends_in_window = fields.recent_sends_in_window,
        window_sends = fields.window_sends,
        context_token_present = fields.context_token_present,
        context_token_age_secs = fields.context_token_age_secs,
        "WeChat outbound rejected (ret=-2, '{}'): this is NOT rate limiting, so \
         waiting, restarting and retrying all fail identically. Investigate in this \
         order — (1) how old is the peer's context_token (context_token_age_secs; \
         null means we never observed one); (2) is a second process sharing this \
         bot credential, which steals the inbound stream and supersedes our token; \
         (3) was the local window actually full (recent_sends_in_window vs \
         window_sends), which is the burst family instead; (4) none of these: report \
         the unrecognized errmsg. Remedy: {}",
        fields.errmsg,
        reason.as_str(),
    );
}

/// Field names a rejection warning may carry. Anything outside this allowlist is
/// a leak risk; the two token-shaped entries are a boolean and an integer, so no
/// token value can be named by them.
#[cfg(test)]
const REJECT_FIELDS: &[&str] = &[
    "chat_id",
    "family",
    "errmsg",
    "reason",
    "segments_total",
    "segments_sent",
    "cooldown_secs_set",
    "recent_sends_in_window",
    "window_sends",
    "context_token_present",
    "context_token_age_secs",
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
    /// Cleared when this peer's fresh token arrives — an inbound message is both
    /// the proof and the cure for a `ret=-2` of the token family.
    not_ready: Arc<Mutex<NotReadyLatch>>,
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
            {
                let mut state = self.state.lock().await;
                state.set_context_token(&peer, token);
                if let Err(e) = state.save(&self.working_dir) {
                    warn!("Failed to persist WeChat state: {}", e);
                }
            }
            // Any inbound re-opens the conversation (see `NotReadyLatch`), so the
            // gate lifts and the next push is attempted for real again.
            let was_blocked = {
                let mut latch = self.not_ready.lock().await;
                let had = latch.reason(&peer).is_some();
                latch.clear(&peer);
                had
            };
            if was_blocked {
                info!(
                    "WeChat conversation reopened by inbound message: {} \
                     (context_token refreshed)",
                    peer
                );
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
        // replaced by a new scan) and `-2` (conversation refusal) demand
        // opposite actions (re-login vs the peer messaging us), and the recorded
        // counters are what let a host rule out "re-scan wiped the context
        // tokens ⇒ pushes can't work" on the spot instead of over a day.
        let (context_token_peers, sync_buf_len) = {
            let state = self.state.lock().await;
            (
                state.context_tokens.len(),
                state.sync_buf.as_ref().map_or(0, |s| s.len()),
            )
        };
        // A re-login supersedes every stored token, so the not-ready gate is
        // meaningless from here on — drop it rather than let a pre-inbound
        // fast-fail outlive the credential that caused it.
        self.not_ready.lock().await.peers.clear();
        tracing::error!(
            context_token_peers = context_token_peers,
            sync_buf_len = sync_buf_len,
            "WeChat bot token is stale (errcode {}): the credential was replaced, \
             likely by a scan elsewhere — this is NOT ret={} ('prepare failed'), which \
             is a per-conversation refusal cured by an inbound message, not a re-login. \
             Run `robit-wechat login` to re-authenticate, then restart the bot.",
            ERRCODE_TOKEN_STALE,
            ERRCODE_REJECTED,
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

        // Same gate as the text path: a conversation the server already refused
        // must not keep spending send slots on retries (a media send costs the
        // upload too).
        if let Some(reason) = self.not_ready.lock().await.reason(peer) {
            return Err(AgentError::ConversationNotReady {
                reason,
                message: format!(
                    "WeChat refuses media sends to {} until it sends us a message",
                    chat_id
                ),
            });
        }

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
                    context_token_age: self.context_token_age(peer).await,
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

    fn ctx<'a>(chat_id: &'a str, age: Option<Duration>) -> SendCtx<'a> {
        SendCtx {
            chat_id,
            segments_sent: 0,
            segments_total: 1,
            context_token_present: age.is_some(),
            context_token_age: age,
        }
    }

    /// Writable temp dir (see the same helper in `state.rs`): cargo's target
    /// tmpdir when available, else `<workspace>/target/test-tmp`. The system
    /// temp directory is not writable under a sandboxed test runner, which is
    /// why several of these config tests used to fail for an environmental
    /// reason rather than a real one.
    fn temp_dir(tag: &str) -> PathBuf {
        let root = std::env::var_os("CARGO_TARGET_TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp"));
        let dir = root.join(format!("robit-wechat-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn reject_fields_carry_the_decision_variables() {
        let config = ThrottleConfig::default();
        let c = ctx("private:ou_ab12", Some(Duration::from_secs(66 * 3600)));
        let fields = reject_fields(&c, RejectFamily::TokenRejected, "prepare failed", 7, &config);

        assert_eq!(fields.chat_id, "private:ou_ab12");
        assert_eq!(fields.family, "token_rejected");
        assert_eq!(fields.errmsg, "prepare failed");
        assert_eq!(fields.cooldown_secs_set, config.cooldown.as_secs());
        assert_eq!(fields.recent_sends_in_window, 7);
        assert_eq!(fields.window_sends, config.window_sends);
        // The number that decided this whole rewrite: 66 hours, in seconds.
        assert_eq!(fields.context_token_age_secs, Some(66 * 3600));
        // `peer()` helper feeds the latch key.
        assert_eq!(c.peer(), "ou_ab12");
        assert_eq!(ctx("garbage", None).peer(), "garbage");
    }

    /// **R22 验收 1**: the classification table. `-2` is one code with several
    /// unrelated causes; only `errmsg` separates them, and an unrecognized string
    /// must announce itself instead of inheriting the old "rate limit" label.
    #[test]
    fn classify_splits_errcode_minus_two_by_errmsg() {
        let api = |errmsg: &str| crate::weixin_agent::Error::Api {
            errcode: -2,
            errmsg: errmsg.to_string(),
        };
        assert_eq!(classify_reject(&api("prepare failed")), RejectFamily::TokenRejected);
        // Tolerates padding and casing; the server string is fixed, so anything
        // else stays Unrecognized rather than being fuzzy-matched away.
        assert_eq!(classify_reject(&api(" Prepare Failed ")), RejectFamily::TokenRejected);
        assert_eq!(classify_reject(&api("unknown error")), RejectFamily::SessionExpired);
        assert_eq!(
            classify_reject(&api("invalid arguments")),
            RejectFamily::BadRequest
        );
        assert_eq!(classify_reject(&api("something new")), RejectFamily::Unrecognized);

        // Other codes are not our business: -14 has its own terminal path, and
        // the SDK synthesizes HTTP statuses into this same variant (a 502 must
        // not arm a cooldown or latch a peer).
        for code in [-14, 0, 400, 429, 500] {
            let other = crate::weixin_agent::Error::Api {
                errcode: code,
                errmsg: "prepare failed".to_string(),
            };
            assert_eq!(
                classify_reject(&other),
                RejectFamily::Other,
                "errcode {code} must not be classified as a -2 family"
            );
        }
        // Non-API errors (transport, I/O) too.
        assert_eq!(
            classify_reject(&crate::weixin_agent::Error::Io(std::io::Error::other("x"))),
            RejectFamily::Other
        );
    }

    /// **R22 验收 1+2 (the actionable half)**: only the burst shape may touch
    /// the send budget. A parameter error arming a 120s cooldown is the bug this
    /// whole change exists to remove — it held back writable conversations.
    #[test]
    fn only_burst_shapes_arm_the_send_budget() {
        // prepare failed + an empty window ⇒ the conversation family.
        let a = reject_action(RejectFamily::TokenRejected, false);
        assert!(!a.arm_cooldown, "a token refusal must not throttle the sender");
        assert!(a.latch_peer);
        assert!(!a.as_rate_limited, "and must not be reported as retryable");

        // prepare failed + a full window ⇒ genuinely ambiguous, and the burst
        // reading is the safer one (latching a writable peer would lose sends).
        let b = reject_action(RejectFamily::TokenRejected, true);
        assert!(b.arm_cooldown);
        assert!(!b.latch_peer);
        assert!(b.as_rate_limited);

        // Session expiry needs the peer/operator to act, not a cooldown.
        let c = reject_action(RejectFamily::SessionExpired, true);
        assert!(!c.arm_cooldown);
        assert!(c.latch_peer);
        assert!(!c.as_rate_limited);

        // A rejected request body is our bug: no gate (the peer is fine), no
        // cooldown, no retryability.
        let d = reject_action(RejectFamily::BadRequest, false);
        assert!(!d.arm_cooldown);
        assert!(!d.latch_peer);
        assert!(!d.as_rate_limited);

        // Unknown errmsg keeps the historical RateLimited report but must say the
        // classification is a guess.
        let e = reject_action(RejectFamily::Unrecognized, false);
        assert!(e.arm_cooldown);
        assert!(e.as_rate_limited);
        assert!(e.uncertain);

        // Local throttling refusals stay rate-limited (0.11.0 behavior, bit for
        // bit): this is the one family where waiting genuinely helps.
        for err in [
            ThrottleError::Cooldown {
                retry_after: Duration::from_secs(5),
            },
            ThrottleError::Saturated {
                retry_after: Duration::from_secs(5),
            },
        ] {
            assert!(throttle_to_agent_error(err).is_rate_limited());
        }
    }

    #[test]
    fn latch_warns_once_and_clears_on_inbound() {
        let mut latch = NotReadyLatch::default();
        assert_eq!(latch.reason("p1"), None);
        assert!(latch.latch("p1", NotReadyReason::NeedsInbound), "first refusal");
        assert!(
            !latch.latch("p1", NotReadyReason::NeedsInbound),
            "repeat refusal of the same reason stays quiet"
        );
        assert_eq!(latch.reason("p1"), Some(NotReadyReason::NeedsInbound));
        // A different reason is a new incident and warns again.
        assert!(latch.latch("p1", NotReadyReason::SessionExpired));
        latch.clear("p1");
        assert_eq!(latch.reason("p1"), None);
        // Clearing is idempotent (the inbound path runs on every message).
        latch.clear("p1");
    }

    /// **R22 验收 4** + 0.11.0 的兼容约定: both rendered warnings carry their
    /// variables and leak no credential-shaped text; `ret=-2` /
    /// `prepare failed` stay greppable.
    #[test]
    fn both_warnings_render_fields_without_secrets() {
        let config = ThrottleConfig::default();
        let c = ctx("private:ou_ab12", Some(Duration::from_secs(40)));
        let fields = reject_fields(&c, RejectFamily::TokenRejected, "prepare failed", 1, &config);

        let buffer = SharedBuffer::default();
        let layer = tracing_subscriber::fmt::layer()
            .with_writer(buffer.clone())
            .with_ansi(false)
            .with_filter(tracing_subscriber::EnvFilter::new("robit_wechat=warn"));
        let subscriber = tracing_subscriber::registry().with(layer);

        tracing::subscriber::with_default(subscriber, || {
            warn_not_ready(&fields, NotReadyReason::NeedsInbound);
            warn_flood(&fields, Duration::from_secs(120), false);
            warn_flood(&fields, Duration::from_secs(120), true);
        });
        let text = buffer.text();
        let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(lines.len(), 3, "expected 3 rendered lines:\n{}", text);

        // The not-ready line answers the age question first, and never claims
        // waiting helps.
        assert!(lines[0].contains("context_token_age_secs=40"), "{}", lines[0]);
        assert!(lines[0].contains("NOT rate limiting"), "{}", lines[0]);
        assert!(lines[0].contains("ret=-2"), "{}", lines[0]);
        assert!(lines[0].contains("prepare failed"), "{}", lines[0]);
        assert!(lines[0].contains("family=token_rejected"), "{}", lines[0]);
        // The burst line keeps the cooldown framing and the grep anchors.
        assert!(lines[1].contains("recent_sends_in_window=1"), "{}", lines[1]);
        assert!(lines[1].contains("cooldown_secs_set=120"), "{}", lines[1]);
        // The uncertain line says so out loud.
        assert!(lines[2].contains("GUESS"), "{}", lines[2]);

        // Retired wording must not come back: 0.11.0 carried it, the field data
        // killed it.
        for forbidden in [
            "self-heals within minutes",
            "account-level rate limit",
            "anti-flood limit (ret=-2",
        ] {
            assert!(!text.contains(forbidden), "retired phrasing present: {forbidden}\n{text}");
        }

        // Leak canary: no credential-shaped run anywhere.
        assert!(
            text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
                .all(|chunk| chunk.len() < 24),
            "possible credential material in rendered warnings:\n{}",
            text
        );
    }

    /// Token material is unreachable by construction: the two token-shaped
    /// fields are a boolean and an integer seconds value.
    #[test]
    fn only_token_shaped_fields_are_number_and_bool() {
        let tokenish: Vec<&str> = REJECT_FIELDS
            .iter()
            .copied()
            .filter(|name| name.contains("token"))
            .collect();
        assert_eq!(tokenish, vec!["context_token_present", "context_token_age_secs"]);
    }

    /// **R22 验收 7 保持原意**: the two codes stay pinned to their values. The
    /// constant was renamed (it encoded a wrong diagnosis), the numbers did not
    /// move, and the family mapping is now pinned too.
    #[test]
    fn error_code_guidance_is_disjoint() {
        assert_eq!(ERRCODE_REJECTED, -2);
        assert_eq!(ERRCODE_TOKEN_STALE, -14);
        assert_ne!(ERRCODE_REJECTED, ERRCODE_TOKEN_STALE);
        assert_eq!(
            classify_reject(&crate::weixin_agent::Error::Api {
                errcode: ERRCODE_TOKEN_STALE,
                errmsg: "prepare failed".to_string(),
            }),
            RejectFamily::Other,
            "-14 never becomes a -2 family, whatever the errmsg says"
        );
    }

    /// `ConversationState` defaults to "nothing known" — and specifically not to
    /// "fresh", which would make an unobserved peer look sendable.
    #[test]
    fn conversation_state_defaults_to_unknown() {
        let state = ConversationState::default();
        assert!(!state.token_present);
        assert!(state.token_age.is_none());
        assert!(state.not_ready.is_none());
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

    /// Successor of 0.11.0's `anti_flood_is_only_errcode_minus_two`, same intent
    /// (nothing but an explicit `-2` is a rejection) widened to the family model:
    /// a `-2` whose `errmsg` we do not know must **not** be silently treated as a
    /// flood either — it is reported as a guess, which is what let a token
    /// expiry masquerade as rate limiting for weeks.
    #[test]
    fn rejection_is_only_errcode_minus_two() {
        let flood = crate::weixin_agent::Error::Api {
            errcode: -2,
            errmsg: "prepare failed".to_string(),
        };
        assert_eq!(classify_reject(&flood), RejectFamily::TokenRejected);

        for code in [-14, 0, 400, 429, 500] {
            let other = crate::weixin_agent::Error::Api {
                errcode: code,
                errmsg: "no".to_string(),
            };
            assert_eq!(
                classify_reject(&other),
                RejectFamily::Other,
                "errcode {code} must not be a rejection at all"
            );
        }

        // The 0.11.0 bug in one line: an unknown errmsg used to be a rate limit
        // because only the code was read.
        let unknown = crate::weixin_agent::Error::Api {
            errcode: -2,
            errmsg: "no".to_string(),
        };
        assert_eq!(classify_reject(&unknown), RejectFamily::Unrecognized);
        assert!(reject_action(RejectFamily::Unrecognized, false).uncertain);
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
        let dir = temp_dir("rate-limit");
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
        let dir = temp_dir("rate-limit-default");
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
        let dir = temp_dir("cfg");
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
        let dir = temp_dir("cfg2");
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
        let dir = temp_dir("typing-default");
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
        let dir = temp_dir("typing-override");
        let cfg = WechatConfig::from_config(&config, &dir).unwrap();
        assert!(!cfg.typing, "operator opt-out must be honored");
        assert_eq!(cfg.typing_refresh, Duration::ZERO, "0 = send once, no refresh");
    }
}
