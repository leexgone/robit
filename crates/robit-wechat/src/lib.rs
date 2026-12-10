//! robit-wechat: WeChat iLink Bot platform frontend for the Robit agent.
//!
//! Implements [`robit_chatbot::PlatformAdapter`] for the official WeChat bot
//! channel (iLink AI Bot protocol, `ilinkai.weixin.qq.com`) via the
//! protocol-only `weixin-agent` SDK, and ships the `robit-wechat` binary.
//!
//! Login model: a one-time QR scan exchanges for a long-lived `bot_token`
//! (persisted in `wechat-state.json`); afterwards the client runs a long-poll
//! `getUpdates` loop — no public webhook needed, so intranet deployments work.

pub mod login;
pub mod platform;
pub mod state;
mod typing;

/// Vendored Weixin iLink Bot protocol SDK (MIT) — deltas & discipline in
/// `src/weixin_agent/VENDOR.md`. Do not extend; upstream improvements land
/// there first (design: docs/robit-rfc-weixin-agent-vendoring.md).
///
/// `#[rustfmt::skip]` is the guard that actually holds on stable rustfmt: the
/// `exclude` entry in `.rustfmt.toml` is nightly-only, so without this the
/// vendored tree would get reformatted out of byte-faithfulness to upstream.
#[rustfmt::skip]
pub(crate) mod weixin_agent;

pub use platform::{
    ConversationState, OutboundState, WechatConfig, WechatPlatformAdapter,
};
