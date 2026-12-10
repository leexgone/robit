//! `tenant_access_token` cache: fetch once, keep in memory, refresh before it
//! expires, and let N concurrent callers cost one HTTP request.
//!
//! Endpoint — `POST {domain}/open-apis/auth/v3/tenant_access_token/internal`
//! with body `{app_id, app_secret}` — answers **flat**, with no `data` envelope:
//! `{code, msg, tenant_access_token, expire}` (`expire` in seconds, Feishu caps
//! it at 7200). The parser requires those top-level fields, so a `data`-wrapped
//! body errors instead of yielding a silent empty token.
//!
//! **Migration point** (design §6.4): Feishu now labels this endpoint "历史版本 /
//! not recommended". The replacement is
//! `POST https://accounts.feishu.cn/oauth/v3/token` with fields
//! `access_token` / `expires_in` / `token_type`, and it returns a **JWT —
//! officially ≥ 4 KB, so anything that stores or transports the token must
//! reserve that length**. This task keeps the legacy endpoint (still functional,
//! no announced shutdown); when the migration lands, [`TokenCache::bearer`] is
//! the only seam callers touch.
//!
//! Out of scope here, deliberately: the failure-code families
//! (`99991661`/`99991663`/`99991665`, 429, …) belong to
//! `protocol::classify_reject` (Task 5); this module only reports a non-zero
//! `code` with its `code`/`msg` attached. The token is never persisted — a
//! restart re-fetches (design §6.4).
//!
//! Time comes from [`tokio::time::Instant`] rather than `SystemTime` so the
//! refresh window is testable with `start_paused` / `tokio::time::advance`
//! instead of real sleeps.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use robit_agent::error::{AgentError, Result};
use serde::Deserialize;
use tokio::time::Instant;
use tracing::debug;

/// Legacy token endpoint, appended to the configured domain.
const TOKEN_PATH: &str = "/open-apis/auth/v3/tenant_access_token/internal";

/// Refresh this many seconds before the cached token dies.
const REFRESH_LEAD_SECS: u64 = 300;

/// At or below this `expire`, take `expire / 3` as the lead time instead: a
/// fixed 300 s lead would eat the whole validity window and re-fetch on every
/// call.
const SHORT_LIVED_EXPIRE_SECS: u64 = 600;

/// How long a token fetched with `expire` seconds stays readable from the cache.
fn cache_lifetime(expire: u64) -> Duration {
    let lead = if expire > SHORT_LIVED_EXPIRE_SECS {
        REFRESH_LEAD_SECS
    } else {
        expire / 3
    };
    Duration::from_secs(expire.saturating_sub(lead))
}

/// Flat Feishu response. Every field is required: a `data`-wrapped or partial
/// body must surface as an error, never as an empty cached token.
#[derive(Deserialize)]
struct TokenResponse {
    code: i64,
    msg: String,
    tenant_access_token: String,
    expire: u64,
}

/// A token plus the epoch it was fetched under and when it stops being served.
struct Cached {
    token: String,
    expires_at: Instant,
    epoch: u64,
}

/// In-memory `tenant_access_token` cache for one app credential.
pub(crate) struct TokenCache {
    http: reqwest::Client,
    url: String,
    app_id: String,
    app_secret: String,
    /// Bumped by [`TokenCache::invalidate`]; entries stamped with an older epoch
    /// are stale. Keeps `invalidate` synchronous without racing an in-flight fetch.
    epoch: AtomicU64,
    cached: tokio::sync::Mutex<Option<Cached>>,
}

impl TokenCache {
    pub(crate) fn new(
        http: reqwest::Client,
        domain: String,
        app_id: String,
        app_secret: String,
    ) -> Self {
        Self {
            http,
            url: format!("{}{TOKEN_PATH}", domain.trim_end_matches('/')),
            app_id,
            app_secret,
            epoch: AtomicU64::new(0),
            cached: tokio::sync::Mutex::new(None),
        }
    }

    /// Return a bare `tenant_access_token` (no `Bearer ` prefix — callers build
    /// the `Authorization` header), fetching a fresh one only when the cache is
    /// empty, invalidated, or inside the refresh lead time.
    pub(crate) async fn bearer(&self) -> Result<String> {
        // The lock is held across the endpoint call on purpose: that is the
        // single flight. Callers queued behind it re-check the cache once they
        // acquire it and take the token the winner just stored, so 10 concurrent
        // callers still cost exactly one request.
        let mut cached = self.cached.lock().await;
        let epoch = self.epoch.load(Ordering::Acquire);
        if let Some(hit) = cached.as_ref().filter(|entry| entry.epoch == epoch) {
            if hit.expires_at > Instant::now() {
                return Ok(hit.token.clone());
            }
        }

        let fresh = self.fetch(epoch).await?;
        let token = fresh.token.clone();
        *cached = Some(fresh);
        Ok(token)
    }

    /// Forget the cached token, so the next [`Self::bearer`] fetches a new one.
    pub(crate) fn invalidate(&self) {
        self.epoch.fetch_add(1, Ordering::Release);
    }

    async fn fetch(&self, epoch: u64) -> Result<Cached> {
        let response = self
            .http
            .post(&self.url)
            .json(&serde_json::json!({
                "app_id": self.app_id,
                "app_secret": self.app_secret,
            }))
            .send()
            .await
            .map_err(|e| {
                AgentError::InternalError(format!("feishu tenant_access_token request failed: {e}"))
            })?;

        let status = response.status();
        let body = response.text().await.map_err(|e| {
            AgentError::InternalError(format!("feishu tenant_access_token body read failed: {e}"))
        })?;
        if !status.is_success() {
            return Err(AgentError::InternalError(format!(
                "feishu tenant_access_token request failed: HTTP {status}: {body}"
            )));
        }

        let parsed: TokenResponse = serde_json::from_str(&body).map_err(|e| {
            AgentError::InternalError(format!(
                "feishu tenant_access_token response is not the documented flat shape ({e}): {body}"
            ))
        })?;
        // No error-code family here (Task 5 owns that): a rejection carries the
        // platform's own code and msg so the caller can log/classify it.
        if parsed.code != 0 {
            return Err(AgentError::InternalError(format!(
                "feishu tenant_access_token rejected: code={} msg={}",
                parsed.code, parsed.msg
            )));
        }

        let lifetime = cache_lifetime(parsed.expire);
        debug!(
            "feishu tenant_access_token refreshed (expire={}s, cached for {}s)",
            parsed.expire,
            lifetime.as_secs()
        );
        Ok(Cached {
            token: parsed.tenant_access_token,
            expires_at: Instant::now() + lifetime,
            epoch,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use wiremock::matchers::{body_partial_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// Literal on purpose: these tests pin the endpoint, they don't mirror the
    /// implementation's constant.
    const TOKEN_PATH: &str = "/open-apis/auth/v3/tenant_access_token/internal";

    /// Flat success body whose token rotates per request (`t-1`, `t-2`, …), so a
    /// refresh is observable in the returned value and in the request count.
    async fn rotating_server(expire: u64) -> MockServer {
        let server = MockServer::start().await;
        let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        Mock::given(method("POST"))
            .and(path(TOKEN_PATH))
            .respond_with(move |_: &wiremock::Request| {
                let n = seen.fetch_add(1, Ordering::SeqCst) + 1;
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "code": 0,
                    "msg": "ok",
                    "tenant_access_token": format!("t-{n}"),
                    "expire": expire,
                }))
            })
            .mount(&server)
            .await;
        server
    }

    async fn fixed_server(status: u16, body: serde_json::Value) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(TOKEN_PATH))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .mount(&server)
            .await;
        server
    }

    fn cache_for(server: &MockServer) -> TokenCache {
        TokenCache::new(
            reqwest::Client::new(),
            server.uri(),
            "cli_test".into(),
            "s3cr3t".into(),
        )
    }

    async fn hits(server: &MockServer) -> usize {
        server.received_requests().await.unwrap().len()
    }

    #[tokio::test(start_paused = true)]
    async fn bearer_fetches_once_and_caches() {
        let server = rotating_server(7200).await;
        let cache = cache_for(&server);

        assert_eq!(cache.bearer().await.unwrap(), "t-1");
        assert_eq!(cache.bearer().await.unwrap(), "t-1");

        assert_eq!(hits(&server).await, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn bearer_refreshes_before_expiry() {
        let server = rotating_server(1).await;
        let cache = cache_for(&server);

        assert_eq!(cache.bearer().await.unwrap(), "t-1");
        tokio::time::advance(Duration::from_millis(1200)).await;
        assert_eq!(cache.bearer().await.unwrap(), "t-2");

        assert_eq!(hits(&server).await, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn invalidate_forces_refetch() {
        let server = rotating_server(7200).await;
        let cache = cache_for(&server);

        assert_eq!(cache.bearer().await.unwrap(), "t-1");
        assert_eq!(cache.bearer().await.unwrap(), "t-1");
        cache.invalidate();
        assert_eq!(cache.bearer().await.unwrap(), "t-2");

        assert_eq!(hits(&server).await, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_bearers_single_flight() {
        let server = rotating_server(7200).await;
        let cache = cache_for(&server);

        let got: Vec<String> = futures_util::future::join_all((0..10).map(|_| cache.bearer()))
            .await
            .into_iter()
            .map(|t| t.expect("concurrent bearer() must not fail"))
            .collect();

        assert_eq!(
            got,
            vec!["t-1".to_string(); 10],
            "every concurrent caller must see the one fetched token"
        );
        assert_eq!(hits(&server).await, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn response_is_flat_not_data_wrapped() {
        // Feishu answers this endpoint FLAT. Feeding the `data` envelope used by
        // other Feishu APIs must fail loudly, not parse into an empty token.
        let server = fixed_server(
            200,
            serde_json::json!({
                "code": 0,
                "msg": "ok",
                "data": { "tenant_access_token": "t-1", "expire": 7200 }
            }),
        )
        .await;
        let cache = cache_for(&server);

        let err = cache.bearer().await.unwrap_err();

        assert!(
            err.to_string().contains("missing field"),
            "expected a strict parse failure, got: {err}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn missing_credentials_errors_at_call_not_hang() {
        let server = fixed_server(
            200,
            serde_json::json!({
                "code": 10003,
                "msg": "invalid app_id",
                "tenant_access_token": "",
                "expire": 0
            }),
        )
        .await;
        let cache = cache_for(&server);

        let err = cache.bearer().await.unwrap_err();

        assert!(matches!(err, AgentError::InternalError(_)), "got: {err:?}");
        let msg = err.to_string();
        assert!(
            msg.contains("invalid app_id"),
            "msg must be attached: {msg}"
        );
        assert!(msg.contains("10003"), "code must be attached: {msg}");
    }

    #[tokio::test(start_paused = true)]
    async fn request_is_post_json_with_credentials() {
        // Only a POST to the internal endpoint carrying a JSON body with both
        // credentials gets a token back; anything else leaves the mock unmatched
        // (404) and this test fails.
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(TOKEN_PATH))
            .and(header("content-type", "application/json"))
            .and(body_partial_json(serde_json::json!({
                "app_id": "cli_test",
                "app_secret": "s3cr3t"
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0, "msg": "ok", "tenant_access_token": "t-1", "expire": 7200
            })))
            .mount(&server)
            .await;
        let cache = cache_for(&server);

        assert_eq!(cache.bearer().await.unwrap(), "t-1");
    }

    #[tokio::test(start_paused = true)]
    async fn refresh_lead_time_follows_expire_rule() {
        // (expire, cache lifetime) = expire - lead, lead = 300s above 600 else expire/3.
        for (expire, lifetime) in [
            (7200u64, 6900u64), // 2h cap minus 300s
            (601, 301),         // just above the boundary: 300s lead still applies
            (600, 400),         // at the boundary: 600/3 = 200s lead
            (120, 80),          // short-lived: 120/3 = 40s lead
            (1, 1),             // 1/3 = 0s lead
        ] {
            let server = rotating_server(expire).await;
            let cache = cache_for(&server);

            assert_eq!(cache.bearer().await.unwrap(), "t-1", "expire={expire}");
            tokio::time::advance(Duration::from_secs(lifetime - 1)).await;
            assert_eq!(
                cache.bearer().await.unwrap(),
                "t-1",
                "expire={expire}: still valid at {}s",
                lifetime - 1
            );
            tokio::time::advance(Duration::from_secs(1)).await;
            assert_eq!(
                cache.bearer().await.unwrap(),
                "t-2",
                "expire={expire}: must refresh at {}s",
                lifetime
            );
            assert_eq!(hits(&server).await, 2, "expire={expire}");
        }
    }
}
