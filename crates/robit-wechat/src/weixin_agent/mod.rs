//! Vendored copy of `weixin-agent` 0.3.0 (MIT) — pure protocol SDK for the
//! Weixin iLink Bot API — plus the client-level typing API recorded in
//! [`VENDOR.md`]. Upstream: <https://github.com/SpenserCai/weixin-agent-sdk-rs>
//!
//! Do NOT edit this tree beyond the recorded deltas. Protocol improvements go
//! to upstream first (PRs), then sync back via `tools/revendor.ps1`. Lints are
//! relaxed crate-wide: the goal here is fidelity to upstream, not style.
#![allow(dead_code, unused_imports)]
#![allow(clippy::all, clippy::pedantic, clippy::missing_errors_doc)]

pub mod api;
pub mod cdn;
pub mod config;
pub mod error;
pub mod media;
pub mod messaging;
pub mod monitor;
pub mod qr_login;
pub mod types;
pub mod util;

mod client;

// ── Public re-exports ───────────────────────────────────────────────

pub use client::{WeixinClient, WeixinClientBuilder};
pub use config::{WeixinConfig, WeixinConfigBuilder};
pub use error::{Error, Result};
pub use messaging::inbound::{
    ContextTokenStore, MediaInfo, MessageContext, RefMessageInfo, SendResult,
};
pub use messaging::markdown_filter::{StreamingMarkdownFilter, filter_markdown};
pub use messaging::outbound_run::OutboundRun;
pub use monitor::poll_loop::{MessageHandler, TokenStaleInfo};
pub use qr_login::login::{LoginStatus, QrLoginApi, QrLoginSession, StandaloneQrLogin};
#[allow(deprecated)] // Re-exported so existing callers of the old name keep compiling.
pub use types::SESSION_EXPIRED_ERRCODE;
pub use types::{
    CdnMedia, MediaType, MessageItemType, MessageState, MessageType, STALE_TOKEN_ERRCODE,
    ToolCallResultItem, ToolCallStartItem, ToolCallStatus, TypingStatus, UploadMediaType,
};
pub use util::net_error::NetErrorKind;
