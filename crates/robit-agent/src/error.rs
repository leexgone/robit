//! Error types for the robit-agent crate.

use thiserror::Error;

/// Unified error type for Agent operations.
///
/// `#[non_exhaustive]`: new variants are expected as platforms and providers
/// are added, so downstream matches should keep a wildcard arm.
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum AgentError {
    #[error(transparent)]
    LlmError(#[from] robit_ai::LlmError),

    #[error(transparent)]
    DbError(#[from] rusqlite::Error),

    #[error("Configuration error: {0}")]
    ConfigError(String),

    #[error("Tool execution error: {0}")]
    ToolError(String),

    /// Host-domain error propagated out of a host tool's `execute` via `?`.
    ///
    /// robit provides `From<anyhow::Error>` so hosts can use `?` on their
    /// `anyhow`-based fallible calls without a local conversion macro (they
    /// can't `impl From` themselves — `AgentError` belongs to robit). The
    /// `ToolRegistry` turns this into an error `ToolResult` the LLM can read.
    #[error(transparent)]
    External(#[from] anyhow::Error),

    #[error("Context overflow: current {current} tokens, max {max} tokens")]
    ContextOverflow { current: usize, max: usize },

    #[error("Agent internal error: {0}")]
    InternalError(String),

    /// The platform refused the outbound call because of a transient,
    /// **platform-side limit** (rate limiting / anti-flood), not because the
    /// request was wrong and not because the conversation is unaddressable.
    ///
    /// The distinction that matters to a host: this family heals by itself, so
    /// "surface it, and retry later if your policy allows" is a sane default.
    /// A refusal whose remedy is "wait for the user to send something first" or
    /// "re-authenticate" is [`AgentError::ConversationNotReady`], **not** this
    /// variant — retrying those never succeeds, and burning a retry budget on
    /// them is the exact failure this split exists to prevent.
    ///
    /// `retry_after_secs` is an advisory hint, not a contract: it is
    /// **this process's pacing suggestion, not the moment the server will
    /// accept sends again**. Blind retrying can deepen the limit, so treat it as
    /// a minimum backoff and keep your own retry budget.
    #[error(
        "platform rate limited (retry after ~{}s): {}",
        retry_after_secs.unwrap_or(0),
        message
    )]
    RateLimited {
        retry_after_secs: Option<u64>,
        message: String,
    },

    /// The platform refused the outbound call because **this conversation
    /// cannot be written right now** — waiting, restarting and retrying all
    /// fail identically; only the action named by `reason` clears it.
    ///
    /// Why this is not folded into [`AgentError::RateLimited`]: `RateLimited`
    /// promises a transient limit that self-heals, and hosts act on that promise
    /// (`is_rate_limited()` → "retryable"). WeChat iLink answers the *same*
    /// `ret=-2` for at least two unrelated causes — an expired per-conversation
    /// token and a genuine send burst — so the retry decision cannot be made
    /// from the code alone; it needs the family. Mis-bucketing it produced days
    /// of undiagnosable push failures in the field before it could be named
    /// (see `docs/robit-rfc-outbound-error-families.md`).
    ///
    /// Note the `#[non_exhaustive]` lives on the *enum* only. Putting it on this
    /// variant would also forbid other crates from constructing it — which
    /// platform adapters must do — while the enum attribute already keeps their
    /// matches wildcard-safe.
    #[error("platform conversation not ready ({}): {}", reason.as_str(), message)]
    ConversationNotReady {
        reason: NotReadyReason,
        message: String,
    },
}

/// Which action clears an [`AgentError::ConversationNotReady`] refusal.
///
/// `#[non_exhaustive]`: platforms are added over time and their vocabularies
/// are coarser than their causes.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NotReadyReason {
    /// The platform requires a fresh per-conversation token and ours was
    /// rejected. **Only a new inbound message from this peer refreshes it.**
    /// This is the common WeChat iLink case (`ret=-2` / `errmsg=prepare failed`).
    NeedsInbound,
    /// The conversation or session itself expired: the peer has to re-activate
    /// the bot, or the operator has to re-authenticate. Distinct from
    /// [`Self::NeedsInbound`] because an inbound message will not fix it.
    SessionExpired,
    /// The request body was rejected as malformed (iLink `invalid arguments`).
    /// That is our bug or an upstream contract change — waiting and re-sending
    /// unchanged both fail, and no user action helps.
    MalformedRequest,
}

impl NotReadyReason {
    /// Short, stable, lowercase label for logs and host UI text.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::NeedsInbound => "needs a new inbound message from this peer",
            Self::SessionExpired => "session expired, re-activation required",
            Self::MalformedRequest => "malformed request",
        }
    }
}

impl AgentError {
    /// Whether this is a transient platform-side limit that waiting can outlive.
    ///
    /// Deliberately narrow: [`AgentError::ConversationNotReady`] returns
    /// `false` here even though the platform may also report it as `ret=-2`,
    /// because waiting does not clear it — a host that retries on `true` would
    /// loop forever against a peer that has not sent anything.
    pub fn is_rate_limited(&self) -> bool {
        matches!(self, Self::RateLimited { .. })
    }

    /// Whether the refusal needs a user/platform action rather than a retry
    /// (see [`AgentError::ConversationNotReady`] and [`NotReadyReason`]).
    pub fn is_conversation_not_ready(&self) -> bool {
        matches!(self, Self::ConversationNotReady { .. })
    }
}

pub type Result<T> = std::result::Result<T, AgentError>;

#[cfg(test)]
mod tests {
    use super::*;

    /// `From<anyhow::Error> for AgentError` — the enabler for `?` on
    /// anyhow-based calls inside a host tool's `execute`.
    #[test]
    fn agent_error_from_anyhow_enables_question_mark() {
        let err: AgentError = anyhow::anyhow!("boom").into();
        assert!(matches!(err, AgentError::External(_)));

        // The host pattern this unlocks:
        fn fallible() -> anyhow::Result<()> {
            Err(anyhow::anyhow!("boom"))
        }
        fn host_tool_body() -> Result<()> {
            fallible()?;
            Ok(())
        }
        assert!(host_tool_body().is_err());
    }

    /// **R22 验收 2**: the two refusal families must be mutually exclusive to a
    /// host's retry decision. `is_rate_limited()` driving "retryable" is what
    /// made a per-conversation token expiry look like a transient limit for
    /// days; a `ConversationNotReady` must never light that flag.
    #[test]
    fn not_ready_is_not_rate_limited() {
        for reason in [
            NotReadyReason::NeedsInbound,
            NotReadyReason::SessionExpired,
            NotReadyReason::MalformedRequest,
        ] {
            let err = AgentError::ConversationNotReady {
                reason,
                message: "API error: errcode=-2, errmsg=prepare failed".to_string(),
            };
            assert!(!err.is_rate_limited(), "{reason:?} must not be retryable");
            assert!(err.is_conversation_not_ready(), "{reason:?}");
            // Display names the remedy, so a host can show it verbatim.
            let text = err.to_string();
            assert!(text.contains("conversation not ready"), "in {}", text);
        }

        let limited = AgentError::RateLimited {
            retry_after_secs: Some(120),
            message: "burst".to_string(),
        };
        assert!(limited.is_rate_limited());
        assert!(!limited.is_conversation_not_ready());
    }

    /// The reason labels are distinct and each names its own remedy — the whole
    /// point of the split is that "wait" and "get the user to talk" and "re-login"
    /// are different instructions to an operator.
    #[test]
    fn reason_labels_are_distinct_and_actionable() {
        let labels: Vec<&str> = [
            NotReadyReason::NeedsInbound,
            NotReadyReason::SessionExpired,
            NotReadyReason::MalformedRequest,
        ]
        .iter()
        .map(|r| r.as_str())
        .collect();
        assert_eq!(labels.len(), 3);
        for pair in labels.windows(2) {
            assert_ne!(pair[0], pair[1], "{:?}", pair);
        }
        assert!(labels[0].contains("inbound"), "{}", labels[0]);
        assert!(labels[1].contains("re-activation"), "{}", labels[1]);
    }
}
