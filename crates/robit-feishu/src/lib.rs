//! robit-feishu: Feishu/Lark Bot platform frontend for the Robit agent.
//!
//! Implements [`robit_chatbot::PlatformAdapter`] for the Feishu/Lark open
//! platform (WebSocket long connection for inbound events + HTTP `im/v1` for
//! outbound messages) and ships the `robit-feishu` binary.
//!
//! Public surface is intentionally narrow (design §6.1): [`FeishuConfig`] now,
//! plus `FeishuPlatformAdapter` when the adapter lands — `dedup` / `platform`
//! come with Tasks 8–10. Design: docs/robit-rfc-feishu-bot-design.md.

/// Vendored Feishu long-connection SDK (MIT OR Apache-2.0) — deltas & discipline
/// in `src/feishu_ws/VENDOR.md`. Do not extend; upstream improvements land there
/// first (design: docs/robit-rfc-feishu-bot-design.md §6.10).
///
/// `#[rustfmt::skip]` is the guard that actually holds on stable rustfmt: the
/// `exclude` entry in `.rustfmt.toml` is nightly-only, so without this the
/// vendored tree would get reformatted out of byte-faithfulness to upstream.
#[rustfmt::skip]
pub(crate) mod feishu_ws;

/// Upstream end-to-end tests against an in-process fake Feishu server (moved in
/// from `feishu-ws` 0.1.0's `tests/fake_feishu.rs`). Kept as a `#[cfg(test)]`
/// module rather than `tests/` because they reach into the private vendored layer.
///
/// `#[rustfmt::skip]` here too: rustfmt recurses into the module's file, and the
/// upstream test code is kept verbatim (see `src/feishu_ws/VENDOR.md`).
#[rustfmt::skip]
#[cfg(test)]
mod fake_feishu;

/// `tenant_access_token` cache (fetch + in-memory cache + refresh before expiry +
/// single flight). Used by the outbound layer (`platform.rs`, Task 10) — hence
/// the `dead_code` allowance until that lands.
#[allow(dead_code)] // wired up by Task 10 (design: docs/robit-rfc-feishu-bot-design.md §6.4)
mod token;

/// Feishu `im/v1` protocol layer: endpoint URLs, outbound message `content`
/// bodies, the card byte budget and the outbound-rejection code families
/// (design: docs/robit-rfc-feishu-bot-design.md §3 C6/C7/C8, §6.3, §6.4).
/// Pure functions — no HTTP, no `async`; `Reject` is mapped to `AgentError` by
/// the outbound layer, not here.
#[allow(dead_code)] // wired up by Tasks 6/10 (design: docs/robit-rfc-feishu-bot-design.md §6.3)
mod protocol;

/// 长度双闸门：`prepare_outbound` 之后的卡片字节复核（`shrink_to_card_budget`，量 L1）
/// 与发前的请求体闸门（`body_over_limit`，量 L2）。
/// 设计：docs/robit-rfc-feishu-bot-design.md §6.3（含 7400 的算术）、§3 C6/C10。
#[allow(dead_code)] // wired up by Task 10 (design: docs/robit-rfc-feishu-bot-design.md §6.3)
mod outbound_budget;

/// `[channels.feishu_bot]` → 运行期 [`FeishuConfig`]（含飞书自己的出站预算缺省）。
pub mod config;

/// 事件幂等窗口（`header.event_id` → 7 小时窗口 + 4096 条上限）。
/// 设计 docs/robit-rfc-feishu-bot-design.md §6.2 / §3 C2。
mod dedup;

/// [`PlatformAdapter`](robit_chatbot::PlatformAdapter) 的飞书实现。Task 8 落的是
/// **入站面**（事件映射、去重、事件泵里的媒体下载）；`send_message` / `edit_message`
/// 目前是返回 `Err` 的显式 stub，出站与两个节流面在 Task 10。
pub mod platform;

pub use config::FeishuConfig;
pub use platform::FeishuPlatformAdapter;
