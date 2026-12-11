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
//! `protocol::classify_reject`; this module only reports a non-zero
//! `code` with its `code`/`msg` attached. The token is never persisted — a
//! restart re-fetches (design §6.4).
//!
//! Error hygiene (§6.4 "绝不把完整 access token 写进日志"): every remote string that
//! reaches an error message passes [`capped`] — the non-2xx body through
//! [`body_preview`] (secret-ish keys masked at any depth and any letter case,
//! non-JSON reduced to its length), the `code != 0` msg, and serde's own
//! complaint. So no body text reaches a message verbatim or unbounded. What that
//! does *not* claim: a server that deliberately mirrors the token into a
//! wrong-typed field could still surface up to `PREVIEW_CAP` bytes of it via
//! serde's `invalid type:` wording. `expire` is clamped to [`MAX_EXPIRE_SECS`]
//! because it is server-controlled.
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

/// Design §6.4: Feishu caps `expire` at 2 h. Trusting a larger server value
/// would cache a token the platform has already dropped — and put us close to
/// the `Instant + Duration` overflow limit.
const MAX_EXPIRE_SECS: u64 = 7200;

/// Longest response-body excerpt an error message may carry.
const PREVIEW_CAP: usize = 160;

/// 读错误 body 的字节上限：先钉死尺寸，远端不能用大 body 顶爆内存。
///
/// 从 `platform.rs` 上移到这里——它补的是早期版本留下的"读 body 前先设
/// 上限"的口子，和 [`PREVIEW_CAP`] 是同一套纪律的两半（一半管**读多少**，一半管
/// **说多少**），所以放在同一个模块里只留一份实现。
const BODY_READ_CAP: usize = 512;

/// 只读 body 的前 [`BODY_READ_CAP`] 字节：读多少由我们定，不由远端定。
///
/// `pub(crate)`：入站媒体下载与出站两层（请求被拒 / token 被拒）都要它，而任何一份
/// 本地复刻都会在下一次改动时漂掉。
///
/// **上限必须在 `extend_from_slice` 之前算，不是之后**（这里修的就是这点）：
/// 旧写法 `while bytes.len() < CAP { bytes.extend_from_slice(&chunk) }` 只约束了循环
/// 轮数，第一个 chunk 多大就吃多少——实测 8 KB 的错误正文会整块进内存（8118 字节），
/// "512 上限"形同不存在。远端控制的尺寸不能变成我们的分配量。
///
/// **截断的代价**：砍在 512 字节上可能正好把 JSON 的 `code` 字段切掉，于是
/// `serde_json::from_str` 失败、`code` 读成 0。这正是 [`crate::protocol::classify_reject`]
/// 里 `0 if matches!(http, 401 | 403)` 那条兜底臂存在的理由——网关用 HTTP 状态表达
/// token 过期而 body 又被我们截断时，仍然要判成 `TokenInvalid` 而不是 `Unknown`。
pub(crate) async fn read_capped(response: &mut reqwest::Response) -> String {
    read_capped_to(response, BODY_READ_CAP).await
}

/// 出站响应体的读取上限。
///
/// **出站不能用 512**：飞书 `POST /im/v1/messages` 的成功响应里 `data.body.content`
/// 会**原样回显整张卡片**（卡片本身上限 30000 字节），512 截断会让 JSON 解析失败、
/// `data.message_id` 拿不到——那条消息其实发出去了，却被我们判成失败，随后
/// `ChatbotFrontend` 的回落逻辑会**再发一条**。64 KiB 是"信封 + 一张满额卡片"的上界。
pub(crate) const OUTBOUND_BODY_READ_CAP: usize = 64 * 1024;

/// [`read_capped`] 的可调上限版本：**先定额度，再切块**，额度之外一个字节都不吃。
pub(crate) async fn read_capped_to(response: &mut reqwest::Response, cap: usize) -> String {
    let mut bytes: Vec<u8> = Vec::with_capacity(cap);
    while bytes.len() < cap {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                // 先按剩余额度切块，再落 buffer：这一步就是"分配前上限"。
                let take = (cap - bytes.len()).min(chunk.len());
                bytes.extend_from_slice(&chunk[..take]);
            }
            _ => break,
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// How long a token fetched with `expire` seconds stays readable from the cache.
fn cache_lifetime(expire: u64) -> Duration {
    let expire = expire.min(MAX_EXPIRE_SECS);
    let lead = if expire > SHORT_LIVED_EXPIRE_SECS {
        REFRESH_LEAD_SECS
    } else {
        expire / 3
    };
    Duration::from_secs(expire.saturating_sub(lead))
}

/// Body excerpt that is safe to put into an error message: values under secret-ish
/// keys (see [`is_secret_key`]) become `***`, a body that is not JSON is replaced
/// by its length, and the result is capped at [`PREVIEW_CAP`] bytes (a cut-off
/// preview ends in `…`). Design §6.4 forbids a full access token in a log line,
/// and these strings reach logs — and, through the agent, user-visible replies.
///
/// `pub(crate)`: the outbound layer and the inbound media
/// download need **the same** mask, and `platform.rs` had grown a second
/// implementation of it. Two copies of a discipline implementation is how they
/// start drifting, so there is now exactly one (the old
/// `platform::remote_preview` / `preview` / `mask_secret_values` trio is deleted).
pub(crate) fn body_preview(body: &str) -> String {
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(body) else {
        return format!("<non-JSON body, {} bytes>", body.len());
    };
    mask_secret_values(&mut value);
    capped(&value.to_string())
}

/// Cut `text` to [`PREVIEW_CAP`] bytes on a `char` boundary, marking the cut.
pub(crate) fn capped(text: &str) -> String {
    let mut out = String::with_capacity(PREVIEW_CAP + 3);
    for ch in text.chars() {
        if out.len() + ch.len_utf8() > PREVIEW_CAP {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

/// Key names whose value must always be masked before it can reach an error
/// message. Case-insensitive because the payload may pass through a gateway that
/// renames fields, and it covers the v3 endpoint's `access_token` / `token_type`
/// in advance.
pub(crate) fn is_secret_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    key.contains("token") || key.contains("secret") || key.contains("ticket")
}

/// Recursively replace the value under any [`is_secret_key`] key, at any depth.
pub(crate) fn mask_secret_values(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, entry) in map.iter_mut() {
                mask_secret_values(entry);
                if is_secret_key(key) {
                    *entry = serde_json::Value::String("***".into());
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                mask_secret_values(item);
            }
        }
        _ => {}
    }
}

/// Flat Feishu response. `code`/`tenant_access_token`/`expire` are required, so a
/// `data`-wrapped or partial body surfaces as an error instead of an empty
/// cached token; `msg` defaults to empty because Feishu omits it on some
/// rejections, and dropping it must not cost us the `code`.
#[derive(Deserialize)]
struct TokenResponse {
    code: i64,
    #[serde(default)]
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
    ///
    /// Contract for callers, all of it deliberate:
    /// - **Failures are not cached and not backed off.** A failed fetch returns
    ///   immediately and the next call hits the endpoint again. Single flight
    ///   covers the *success* path only: if the fetch fails while N callers wait,
    ///   they each retry in turn — so burst protection is the caller's job.
    /// - **On the documented shapes, no secret reaches a log line or an error
    ///   string** (§6.4): the fetched token value is never interpolated, and
    ///   remote text (body excerpt, `msg`, serde complaint) is masked + capped.
    ///   The module docs state the exact residual.
    /// - `invalidate()` landing **while a fetch is in flight** still returns the
    ///   minted token to that in-flight caller (it is fresh, and the next call
    ///   re-fetches because the entry kept the older epoch). Retrying on the
    ///   caller's side is the intended recovery, not a re-fetch loop here.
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
        let mut response = self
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
        // 有界读取，"远端控制的尺寸不得变成我们的分配量"这条纪律在本模块的落点。
        // 额度取 [`OUTBOUND_BODY_READ_CAP`] 而不是 [`BODY_READ_CAP`]：成功响应必须整份
        // 解析得动，把一枚**本来能用**的 token 截断成解析失败，代价是 Bot 直接发不出消息。
        // 读取中途出错在这里折成"body 提前结束"，于是失败统一落到下面的形状解析，
        // 不再单列一条只有传输层才有的错误文案。
        let body = read_capped_to(&mut response, OUTBOUND_BODY_READ_CAP).await;
        if !status.is_success() {
            return Err(AgentError::InternalError(format!(
                "feishu tenant_access_token request failed: HTTP {status}: {}",
                body_preview(&body)
            )));
        }

        // The serde message names the missing/mismatched field, which is the whole
        // diagnosis; the body is deliberately NOT included — a wrong-shaped body
        // still carries a live token (C-1). Capped because serde echoes the
        // offending scalar verbatim in `invalid type:` complaints.
        let parsed: TokenResponse = serde_json::from_str(&body).map_err(|e| {
            AgentError::InternalError(format!(
                "feishu tenant_access_token response is not the documented flat shape ({})",
                capped(&e.to_string())
            ))
        })?;
        // No error-code family here (`classify_reject` owns that): a rejection carries the
        // platform's own code and msg so the caller can log/classify it. `msg` is
        // remote text, so it goes through the same cap and never renders empty.
        if parsed.code != 0 {
            let msg = if parsed.msg.is_empty() {
                "<none>".to_string()
            } else {
                capped(&parsed.msg)
            };
            return Err(AgentError::InternalError(format!(
                "feishu tenant_access_token rejected: code={} msg={msg}",
                parsed.code
            )));
        }
        // `code: 0` with an empty token must not be cached: the caller would send
        // `Authorization: Bearer ` and `classify_reject` would read that back as our own
        // missing-header bug (99991661).
        if parsed.tenant_access_token.is_empty() {
            return Err(AgentError::InternalError(
                "feishu tenant_access_token rejected: code=0 but tenant_access_token is empty"
                    .to_string(),
            ));
        }

        let lifetime = cache_lifetime(parsed.expire);
        // Log the clamped expire: a bogus value would otherwise read as if the
        // cache contradicted the platform (`expire=18446744073709551615s, cached
        // for 6900s`). Never log the token itself (§6.4).
        debug!(
            "feishu tenant_access_token refreshed (expire={}s, cached for {}s)",
            parsed.expire.min(MAX_EXPIRE_SECS),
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

    /// Rotating tokens, but the **first** response is held back by `delay` so a
    /// caller can still be mid-flight when the test does something else.
    async fn delayed_first_server(expire: u64, delay: Duration) -> MockServer {
        let server = MockServer::start().await;
        let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        Mock::given(method("POST"))
            .and(path(TOKEN_PATH))
            .respond_with(move |_: &wiremock::Request| {
                let n = seen.fetch_add(1, Ordering::SeqCst) + 1;
                let template = ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "code": 0,
                    "msg": "ok",
                    "tenant_access_token": format!("t-{n}"),
                    "expire": expire,
                }));
                if n == 1 {
                    template.set_delay(delay)
                } else {
                    template
                }
            })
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

    /// 读取上限必须真的接在 token 端点的响应上：`fetch` 先前用的是无界的
    /// `response.text()`，远端把 body 撑到多大我们就吃多大——那是 `read_capped`
    /// 这条纪律在本模块剩下的最后一个口子。
    ///
    /// 断言的比较对象是 `bearer()` 的**返回值**，不是源码文本。body 是一份结构完全
    /// 合法、但体积超过 [`OUTBOUND_BODY_READ_CAP`] 的 JSON（`msg` 里灌两倍上限的
    /// padding）：不截断 ⇒ serde 解析成功 ⇒ `Ok("t-big")`；截断 ⇒ JSON 在字符串中间
    /// 断开 ⇒ serde 失败 ⇒ `Err`。于是"拿到 Err"就是"额度真的生效"的可见证据。
    ///
    /// 网络路径 ⇒ 刻意不用 `start_paused`（见 `media.rs` 模块头的测试时钟警告）。
    #[tokio::test]
    async fn oversized_token_body_is_not_buffered_whole() {
        let server = MockServer::start().await;
        let padding = "x".repeat(OUTBOUND_BODY_READ_CAP * 2);
        Mock::given(method("POST"))
            .and(path(TOKEN_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_string(format!(
                r#"{{"code":0,"msg":"{padding}","tenant_access_token":"t-big","expire":7200}}"#
            )))
            .mount(&server)
            .await;
        let cache = cache_for(&server);

        let err = cache
            .bearer()
            .await
            .expect_err("超过读取上限的 body 不该被整块吃进内存再解析");
        assert!(
            err.to_string().contains("not the documented flat shape"),
            "应报成形状解析失败，实测: {err}"
        );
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
        assert!(
            !err.to_string().contains("t-1"),
            "the error string must not carry the token value: {err}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn missing_credentials_errors_at_call_not_hang() {
        // Actually missing credentials: the cache is built with an empty
        // app_id/app_secret, the platform answers with a non-zero code, and
        // bearer() must fail at the call with that code/msg attached instead of
        // hanging or handing back the empty token in the body.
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
        let cache = TokenCache::new(
            reqwest::Client::new(),
            server.uri(),
            String::new(),
            String::new(),
        );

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
            (599, 400),         // just below: 599/3 = 199s lead (guards > vs >=)
            (120, 80),          // short-lived: 120/3 = 40s lead
            (1, 1),             // 1/3 = 0s lead
        ] {
            let server = rotating_server(expire).await;
            let cache = cache_for(&server);

            assert_eq!(cache.bearer().await.unwrap(), "t-1", "expire={expire}");
            // Step right up to the boundary in milliseconds: a coarse "lifetime - 1s"
            // step would make the short rows assert the same thing twice.
            tokio::time::advance(
                Duration::from_secs(lifetime).saturating_sub(Duration::from_millis(1)),
            )
            .await;
            assert_eq!(
                cache.bearer().await.unwrap(),
                "t-1",
                "expire={expire}: still valid 1ms before {}s",
                lifetime
            );
            tokio::time::advance(Duration::from_millis(2)).await;
            assert_eq!(
                cache.bearer().await.unwrap(),
                "t-2",
                "expire={expire}: must refresh at {}s",
                lifetime
            );
            assert_eq!(hits(&server).await, 2, "expire={expire}");
        }
    }

    /// C-1: a body that carries a valid token but the wrong envelope must fail
    /// **without** echoing the value (§6.4: never log / reply with a token).
    #[tokio::test(start_paused = true)]
    async fn parse_failure_error_does_not_leak_the_token() {
        let server = fixed_server(
            200,
            serde_json::json!({
                "code": 0,
                "msg": "ok",
                "data": { "tenant_access_token": "t-secret", "expire": 7200 }
            }),
        )
        .await;
        let cache = cache_for(&server);

        let err = cache.bearer().await.unwrap_err();
        let msg = err.to_string();

        assert!(msg.contains("missing field"), "shape complaint: {msg}");
        assert!(
            !msg.contains("t-secret"),
            "token value leaked into the error string: {msg}"
        );
    }

    /// Same rule for the non-2xx branch: the status stays, the token value does not.
    #[tokio::test(start_paused = true)]
    async fn http_error_body_does_not_leak_the_token() {
        let server = fixed_server(
            400,
            serde_json::json!({
                "code": 99991663,
                "msg": "invalid access token",
                "tenant_access_token": "t-secret",
                "expire": 7200
            }),
        )
        .await;
        let cache = cache_for(&server);

        let err = cache.bearer().await.unwrap_err();
        let msg = err.to_string();

        assert!(
            !msg.contains("t-secret"),
            "token value leaked into the error string: {msg}"
        );
        assert!(msg.contains("HTTP 400"), "status must stay: {msg}");
        assert!(
            msg.contains("99991663"),
            "the body still has to be diagnosable: {msg}"
        );
    }

    /// A remote body must not be able to lengthen our error string at will.
    #[tokio::test(start_paused = true)]
    async fn error_body_preview_is_capped() {
        let server = fixed_server(
            400,
            serde_json::json!({
                "code": 99991400,
                "msg": "r".repeat(5000),
                "tenant_access_token": "",
                "expire": 0
            }),
        )
        .await;
        let cache = cache_for(&server);

        let err = cache.bearer().await.unwrap_err();
        let msg = err.to_string();

        assert!(
            msg.len() < 300,
            "error string grew to {} bytes: {}",
            msg.len(),
            msg.chars().take(80).collect::<String>()
        );
        assert!(msg.contains('…'), "truncation must be visible: {msg}");
    }

    /// A body that isn't JSON gets a length note, not its raw bytes.
    #[tokio::test(start_paused = true)]
    async fn non_json_error_body_is_reported_by_length_only() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(TOKEN_PATH))
            .respond_with(ResponseTemplate::new(502).set_body_string("y".repeat(5000)))
            .mount(&server)
            .await;
        let cache = cache_for(&server);

        let err = cache.bearer().await.unwrap_err();
        let msg = err.to_string();

        assert!(
            msg.contains("5000 bytes"),
            "expected a length-only note, got: {msg}"
        );
        assert!(
            !msg.contains("yyyy"),
            "raw non-JSON body must not be echoed: {msg}"
        );
    }

    /// I-1: `code == 0` with an empty token is a failure, not a cacheable answer —
    /// serving "" would make every outbound call look like a missing header.
    #[tokio::test(start_paused = true)]
    async fn empty_token_with_zero_code_is_rejected() {
        let server = fixed_server(
            200,
            serde_json::json!({
                "code": 0, "msg": "ok", "tenant_access_token": "", "expire": 7200
            }),
        )
        .await;
        let cache = cache_for(&server);

        let err = cache.bearer().await.unwrap_err();

        assert!(matches!(err, AgentError::InternalError(_)), "got: {err:?}");
        // And it is not cached: the next call goes back to the endpoint.
        let _ = cache.bearer().await.unwrap_err();
        assert_eq!(hits(&server).await, 2);
    }

    /// I-2: `expire` is server-controlled; a bogus huge value must neither panic
    /// the clock arithmetic nor become an infinite cache (design caps it at 2h).
    #[tokio::test(start_paused = true)]
    async fn huge_expire_is_clamped_to_two_hours() {
        let server = rotating_server(u64::MAX).await;
        let cache = cache_for(&server);

        assert_eq!(cache.bearer().await.unwrap(), "t-1");
        tokio::time::advance(Duration::from_secs(6901)).await;

        assert_eq!(
            cache.bearer().await.unwrap(),
            "t-2",
            "expire must be clamped to 7200s (7200 - 300 lead = 6900s)"
        );
    }

    /// M6: Feishu omits `msg` on some rejections; that must not degrade the
    /// diagnosis into "shape mismatch" (and drop the code with it).
    #[tokio::test(start_paused = true)]
    async fn rejection_without_msg_still_reports_the_code() {
        let server = fixed_server(
            200,
            serde_json::json!({ "code": 10003, "tenant_access_token": "", "expire": 0 }),
        )
        .await;
        let cache = cache_for(&server);

        let err = cache.bearer().await.unwrap_err();
        let msg = err.to_string();

        assert!(
            msg.contains("rejected"),
            "expected the code!=0 branch: {msg}"
        );
        assert!(msg.contains("10003"), "code must be attached: {msg}");
        // An absent msg renders as a marker, never as a dangling `msg=`.
        assert!(msg.contains("msg=<none>"), "empty msg: {msg}");
    }

    /// M9: `domain` may be configured with a trailing slash.
    #[tokio::test(start_paused = true)]
    async fn trailing_slash_in_domain_still_fetches() {
        let server = rotating_server(7200).await;
        let cache = TokenCache::new(
            reqwest::Client::new(),
            format!("{}/", server.uri()),
            "cli_test".into(),
            "s3cr3t".into(),
        );

        assert_eq!(cache.bearer().await.unwrap(), "t-1");
        assert_eq!(hits(&server).await, 1);
    }

    /// M10: pins the window the outbound retry path actually hits — `invalidate()`
    /// landing while a fetch is in flight. The in-flight caller still gets its
    /// freshly minted token (safe, and it self-heals), but the entry carries the
    /// pre-invalidation epoch so the **next** call re-fetches. Semantics pinned,
    /// not changed.
    #[tokio::test(start_paused = true)]
    async fn invalidate_during_inflight_fetch_self_heals() {
        let server = delayed_first_server(7200, Duration::from_millis(500)).await;
        let cache = Arc::new(cache_for(&server));

        let inflight = {
            let cache = Arc::clone(&cache);
            tokio::spawn(async move { cache.bearer().await })
        };
        tokio::task::yield_now().await; // let it reach the endpoint call
        cache.invalidate();
        tokio::time::advance(Duration::from_millis(500)).await;

        assert_eq!(inflight.await.unwrap().unwrap(), "t-1");
        assert_eq!(cache.bearer().await.unwrap(), "t-2");
        assert_eq!(hits(&server).await, 2);
    }

    /// Fix round 2 / item 1: Feishu's field naming is not guaranteed, and a
    /// case-sensitive match lets `AccessToken` / `App_Secret` / `app_ticket` walk
    /// straight out of the mask and into a log line.
    #[tokio::test(start_paused = true)]
    async fn error_preview_masks_keys_regardless_of_case() {
        let server = fixed_server(
            400,
            serde_json::json!({
                "code": 99991663,
                "AccessToken": "t-x",
                "App_Secret": "s-x",
                "app_ticket": "tk-x",
            }),
        )
        .await;
        let cache = cache_for(&server);

        let msg = cache.bearer().await.unwrap_err().to_string();

        for secret in ["t-x", "s-x", "tk-x"] {
            assert!(
                !msg.contains(secret),
                "{secret} survived the mask (case-insensitive?): {msg}"
            );
        }
        assert!(msg.contains("99991663"), "diagnosis must survive: {msg}");
    }

    /// Fix round 2 / item 2: the `code != 0` branch has to obey the same bound as
    /// the body preview — `msg` is remote text.
    #[tokio::test(start_paused = true)]
    async fn rejection_msg_is_capped() {
        let server = fixed_server(
            200,
            serde_json::json!({
                "code": 99991400, "msg": "m".repeat(10_000),
                "tenant_access_token": "", "expire": 0
            }),
        )
        .await;
        let cache = cache_for(&server);

        let msg = cache.bearer().await.unwrap_err().to_string();

        assert!(
            msg.len() < 300,
            "10 KB of remote msg grew the error to {} bytes",
            msg.len()
        );
        assert!(msg.contains('…'), "truncation must be visible: {msg}");
    }

    /// 裁定 9 的正向半边：错误摘要必须**掩蔽 + 截断**。
    ///
    /// 从 `platform::tests::remote_preview_masks_secret_keys_and_caps_length`
    /// 搬来并改名：`platform.rs` 那份 `remote_preview` 是本函数逐字相同的复刻，已随
    /// helper 合并删除（两份纪律实现必然漂移）。断言本体一字未改——包括"上限按**字节**
    /// 比"这条，用 `chars().count()` 的话"改成 163 字符"这种回归照样是绿的。
    /// 反向断言（"错误串不含该值"）留在各调用方的用例里。
    #[test]
    fn body_preview_masks_secret_keys_and_caps_length() {
        let body = format!(
            "{{\"code\":0,\"msg\":\"{}\",\"app_secret\":\"s3cr3t_canary_value\",\"nested\":{{\"access_token\":\"tok_canary_value_xyz\"}}}}",
            "x".repeat(400)
        );
        let out = body_preview(&body);
        assert!(
            !out.contains("s3cr3t_canary_value"),
            "secret 键的值必须被掩蔽: {out}"
        );
        assert!(
            !out.contains("tok_canary_value_xyz"),
            "任意深度的 secret-ish 键都要掩蔽: {out}"
        );
        assert!(out.contains("***"), "掩蔽要留下可见痕迹: {out}");
        assert!(
            out.len() <= PREVIEW_CAP + '…'.len_utf8(),
            "摘要必须被截到 PREVIEW_CAP 字节 + 省略号，实测 {} 字节",
            out.len()
        );
        assert!(out.ends_with('…'), "截断要标记出来: … expected");
        assert_eq!(
            body_preview("plain text body"),
            "<non-JSON body, 15 bytes>",
            "非 JSON 只留长度，不回显内容"
        );
    }

    /// **读多少由我们定，不由远端定**。旧实现把复查放在
    /// `extend_from_slice` 之后（`while bytes.len() < CAP { chunk → extend_all }`），
    /// 于是远端一次推多大就吃多少——"上限"只约束了循环轮数，没约束单轮摄入量，
    /// 一个 8 KB 的 chunk 就能让"512 字节上限"变成 8192 字节实际占用。
    ///
    /// 断言的比较对象是 `read_capped` 返回值的**字节长度**，直接对着那个缺陷：
    /// 修复后必然恰好 512（正文远大于上限，每轮都填到边界）；修复前只要第一个
    /// chunk 大于 512（本机 loopback 上单次 8 KB 写入必然如此）就会超。
    ///
    /// 服务器用手写 TCP 而不是 wiremock：要的是"一次写完 8 KB"这个写入形状，
    /// `ResponseTemplate::set_delay`/分块都控制不了单个 chunk 的尺寸。
    #[tokio::test]
    async fn read_capped_never_takes_more_than_the_cap() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let body = vec![b'x'; 8 * 1024];
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut head: Vec<u8> = Vec::new();
                let mut buf = [0u8; 1024];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                let mut reply: Vec<u8> = Vec::new();
                reply.extend_from_slice(
                    format!(
                        "HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n",
                        body.len()
                    )
                    .as_bytes(),
                );
                reply.extend_from_slice(&body);
                let _ = sock.write_all(&reply).await;
                let _ = sock.shutdown().await;
            }
        });

        let response = reqwest::Client::new()
            .get(format!("http://{addr}/big-error-body"))
            .send()
            .await
            .expect("请求本机假服务器应成功");
        let mut response = response;
        let capped = tokio::time::timeout(Duration::from_secs(10), read_capped(&mut response))
            .await
            .expect("read_capped 不得挂死");

        assert_eq!(
            capped.len(),
            BODY_READ_CAP,
            "read_capped 必须恰好读满上限就停（正文 8 KB，上限 {BODY_READ_CAP}），实测 {} 字节",
            capped.len()
        );
        assert!(
            !capped.contains('…'),
            "read_capped 只管读，截断标记是 capped()/body_preview 的事: {capped}"
        );
    }
}
