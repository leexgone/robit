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
    /// platform-side limit (rate limiting / anti-flood), **not** because the
    /// content or credentials were wrong.
    ///
    /// `retry_after_secs` is an advisory hint for the host, not a contract.
    /// Hosts decide whether to retry: retrying blindly can deepen the limit,
    /// so the convention is "surface it, retry later if your policy allows".
    ///
    /// It is specifically **the local pacing suggestion, not the moment the
    /// server will accept sends again**. Observed rejection runs range from
    /// minutes to hours (one integrator saw two independent WeChat `ret=-2`
    /// refusals 22 minutes apart with a 120s cooldown), so "sleep
    /// `retry_after_secs` then retry" is not a recovery strategy — treat it as
    /// a minimum backoff and keep your own retry budget. A permanent failure of
    /// the same family (WeChat `errcode=-14`, credential replaced) is **not**
    /// mapped here on purpose: waiting cannot fix it, re-login does.
    #[error(
        "platform rate limited (retry after ~{}s): {}",
        retry_after_secs.unwrap_or(0),
        message
    )]
    RateLimited {
        retry_after_secs: Option<u64>,
        message: String,
    },
}

impl AgentError {
    /// Whether this is a transient platform-side limit rather than a
    /// permanent failure (see [`AgentError::RateLimited`]).
    pub fn is_rate_limited(&self) -> bool {
        matches!(self, Self::RateLimited { .. })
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
}
