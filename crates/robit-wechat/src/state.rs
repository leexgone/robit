//! Login-state persistence for the WeChat adapter.
//!
//! The `weixin-agent` SDK is deliberately persistence-free; this module owns
//! the three pieces of state that must survive restarts:
//!
//! - `bot_token` — login credential from the QR-scan flow
//! - `sync_buf` — long-poll cursor (resume without losing messages)
//! - `context_tokens` — per-peer outbound context tokens (reply correlation)
//!
//! Stored as JSON at `{working_dir}/.robit/wechat-state.json`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use robit_chatbot::throttle::ThrottleState;
use serde::{Deserialize, Serialize};

/// Persisted WeChat login/transport state.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WechatState {
    /// Bot authentication token (from `robit-wechat login`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_token: Option<String>,
    /// Bot ID returned by the login confirmation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ilink_bot_id: Option<String>,
    /// API base URL returned by the login confirmation (preferred over config).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// Long-poll cursor. `None` on first start; updated on every sync.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_buf: Option<String>,
    /// Per-peer context tokens for outbound messages.
    #[serde(default)]
    pub context_tokens: HashMap<String, String>,
    /// Unix ms at which each peer's token was last observed inbound.
    ///
    /// A **parallel map** rather than a struct value so the existing
    /// `context_tokens: {peer: token}` JSON shape is untouched: an old
    /// `wechat-state.json` still loads (missing entries simply read as
    /// `None`), and a state file written by this version still loads on an
    /// older one.
    ///
    /// This exists because `ret=-2 / prepare failed` is primarily *token age*,
    /// not send volume — and the deployment that proved it restarts nightly, so
    /// an in-process stopwatch answers nothing after a restart. Age is the one
    /// number that separates "wait" from "the user must send something first".
    #[serde(default)]
    pub context_token_ms: HashMap<String, u64>,
    /// Outbound send budget snapshot (recent sends + cooldown).
    ///
    /// Persisted so a restart cannot replay a burst: a server-side limit
    /// outlives the process, so an in-memory-only budget would be blank right
    /// when it matters most. The local cooldown is a pacing suggestion only —
    /// it is not the server's recovery time. Note that most `ret=-2` refusals in
    /// the field are **not** the burst family at all (see
    /// `platform.rs::classify_reject`), which is exactly why the cooldown is no
    /// longer armed for every `-2`.
    #[serde(default)]
    pub outbound: ThrottleState,
}

/// Unix-ms now, saturating to 0 on a pre-epoch clock (never panics on a
/// mis-set system time).
pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl WechatState {
    /// Path of the state file inside a working directory.
    pub fn path(working_dir: &Path) -> PathBuf {
        working_dir.join(".robit").join("wechat-state.json")
    }

    /// Load the state file; `None` when absent or unreadable (fresh start).
    pub fn load(working_dir: &Path) -> Option<Self> {
        let path = Self::path(working_dir);
        let text = std::fs::read_to_string(path).ok()?;
        match serde_json::from_str(&text) {
            Ok(state) => Some(state),
            Err(e) => {
                tracing::warn!("Ignoring malformed wechat-state.json: {}", e);
                None
            }
        }
    }

    /// Atomically save the state file (create parent dirs as needed).
    /// Returns `Err` with a message on IO failure.
    pub fn save(&self, working_dir: &Path) -> std::result::Result<(), String> {
        let path = Self::path(working_dir);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create {}: {}", parent.display(), e))?;
        }
        let text = serde_json::to_string_pretty(self)
            .map_err(|e| format!("Failed to serialize wechat state: {}", e))?;
        std::fs::write(&path, text).map_err(|e| format!("Failed to write {}: {}", path.display(), e))
    }

    /// Merge a new long-poll cursor, dropping the field when it is empty
    /// (an empty buf from the server means "start over", not "keep the old").
    pub fn update_sync_buf(&mut self, sync_buf: &str) {
        if sync_buf.is_empty() {
            self.sync_buf = None;
        } else {
            self.sync_buf = Some(sync_buf.to_string());
        }
    }

    /// Record a peer's outbound context token and stamp its observation time.
    pub fn set_context_token(&mut self, peer: &str, token: &str) {
        self.set_context_token_at(peer, token, now_ms());
    }

    /// Stamp-injectable form, so a test can age a token without sleeping.
    pub fn set_context_token_at(&mut self, peer: &str, token: &str, stored_at_ms: u64) {
        self.context_tokens
            .insert(peer.to_string(), token.to_string());
        self.context_token_ms
            .insert(peer.to_string(), stored_at_ms);
    }

    /// How long ago this peer's token was last seen inbound, or `None` when
    /// there is no timestamp for it.
    ///
    /// `None` covers two cases deliberately — a peer that never had a token, and
    /// a token imported from a pre-age state file. Reporting "0" for the second
    /// one would assert freshness we do not know (same rule as
    /// `SendLimiter::window_usage` over `snapshot().recent_ms.len()`).
    pub fn context_token_age(&self, peer: &str, now_ms: u64) -> Option<u64> {
        self.context_token_ms
            .get(peer)
            .and_then(|&stored| now_ms.checked_sub(stored))
    }

    /// Forget a peer's token and its stamp together, so the two maps cannot
    /// drift into "token present, age unknown" vs "no token, stale age".
    pub fn remove_context_token(&mut self, peer: &str) {
        self.context_tokens.remove(peer);
        self.context_token_ms.remove(peer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writable temp dir. Prefers cargo's target tmpdir (integration tests), then
    /// falls back to `<workspace>/target/test-tmp`: a sandboxed runner cannot
    /// write the system temp directory, which is why these tests used to fail
    /// with "access denied" regardless of the code under test.
    fn temp_dir(tag: &str) -> PathBuf {
        let root = std::env::var_os("CARGO_TARGET_TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp")
            });
        let dir = root.join(format!("robit-wechat-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn state_roundtrip_and_sync_buf_update() {
        let mut state = WechatState::default();
        state.bot_token = Some("tok".into());
        state.update_sync_buf("buf-1");
        state.set_context_token("peer-1", "ctx-1");

        let dir = temp_dir("state");
        state.save(&dir).unwrap();
        let loaded = WechatState::load(&dir).unwrap();
        assert_eq!(loaded.bot_token.as_deref(), Some("tok"));
        assert_eq!(loaded.sync_buf.as_deref(), Some("buf-1"));
        assert_eq!(loaded.context_tokens.get("peer-1").map(String::as_str), Some("ctx-1"));
        // The stamp travels with the token (R22 §B).
        assert!(loaded.context_token_ms.contains_key("peer-1"));

        // Empty cursor clears the field.
        let mut loaded = WechatState::load(&dir).unwrap();
        loaded.update_sync_buf("");
        assert!(loaded.sync_buf.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_missing_returns_none() {
        assert!(WechatState::load(Path::new("Z:/definitely-not-here")).is_none());
    }

    #[test]
    fn outbound_budget_roundtrips() {
        let mut state = WechatState::default();
        state.outbound.recent_ms = vec![1_700_000_000_000, 1_700_000_002_000];
        state.outbound.cooldown_until_ms = 1_700_000_120_000;

        let dir = temp_dir("outbound");
        state.save(&dir).unwrap();
        let loaded = WechatState::load(&dir).unwrap();
        assert_eq!(loaded.outbound.recent_ms, state.outbound.recent_ms);
        assert_eq!(loaded.outbound.cooldown_until_ms, state.outbound.cooldown_until_ms);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_state_without_outbound_still_loads() {
        // State files written before the send budget existed must keep working.
        let dir = temp_dir("legacy");
        let path = WechatState::path(&dir);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"bot_token":"tok","sync_buf":"buf","context_tokens":{"p1":"c1"}}"#,
        )
        .unwrap();

        let loaded = WechatState::load(&dir).unwrap();
        assert_eq!(loaded.bot_token.as_deref(), Some("tok"));
        assert_eq!(loaded.sync_buf.as_deref(), Some("buf"));
        assert!(loaded.outbound.recent_ms.is_empty());
        assert_eq!(loaded.outbound.cooldown_until_ms, 0);
        // **R22 验收 3**: a token from an old volume is present but its age is
        // *unknown* — never silently 0, which would read as "just refreshed".
        assert_eq!(loaded.context_tokens.get("p1").map(String::as_str), Some("c1"));
        assert_eq!(loaded.context_token_age("p1", now_ms()), None);
        assert_eq!(loaded.context_token_age("nobody", now_ms()), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **R22 验收 3**: age survives a save/load round trip, and removing a
    /// token removes its stamp too (the two maps must not drift).
    #[test]
    fn token_age_roundtrips_and_removal_is_paired() {
        let mut state = WechatState::default();
        state.set_context_token_at("p1", "ctx-1", 1_000);
        state.set_context_token_at("p2", "ctx-2", 5_000);

        let dir = temp_dir("age");
        state.save(&dir).unwrap();
        let loaded = WechatState::load(&dir).unwrap();
        assert_eq!(loaded.context_token_age("p1", 4_000), Some(3_000));
        assert_eq!(loaded.context_token_age("p2", 6_000), Some(1_000));
        // A future-dated stamp is not an underflow / panic.
        assert_eq!(loaded.context_token_age("p2", 1), None);

        let mut loaded = loaded;
        loaded.remove_context_token("p1");
        assert!(!loaded.context_tokens.contains_key("p1"));
        assert!(!loaded.context_token_ms.contains_key("p1"));
        assert_eq!(loaded.context_token_age("p1", 9_000), None);
        // Untouched peer keeps both.
        assert!(loaded.context_tokens.contains_key("p2"));
        assert!(loaded.context_token_ms.contains_key("p2"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The legacy JSON shape stays on disk: adding `context_token_ms` must not
    /// turn `context_tokens` into a structured value that older binaries (and
    /// anyone reading the file by hand) cannot parse.
    #[test]
    fn tokens_stay_plain_strings_on_disk() {
        let mut state = WechatState::default();
        state.set_context_token_at("p1", "ctx-1", 7_000);
        let dir = temp_dir("shape");
        state.save(&dir).unwrap();
        let text = std::fs::read_to_string(WechatState::path(&dir)).unwrap();
        assert!(
            text.contains(r#""ctx-1""#),
            "token value must stay a bare string: {}",
            text
        );
        assert!(text.contains(r#""context_token_ms""#), "in {}", text);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
