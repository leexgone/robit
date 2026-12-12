//! robit-feishu: Feishu/Lark Bot platform frontend for the Robit agent.
//!
//! Implements [`robit_chatbot::PlatformAdapter`] for the Feishu/Lark open
//! platform (WebSocket long connection for inbound events + HTTP `im/v1` for
//! outbound messages) and ships the `robit-feishu` binary.
//!
//! Public surface is intentionally narrow (design §6.1): [`FeishuConfig`] and
//! `FeishuPlatformAdapter`, plus the internal `dedup` / `inbound` / `outbound`
//! modules. Design: docs/robit-rfc-feishu-bot-design.md.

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
/// single flight). 出站层与入站媒体下载都在用；`invalidate()` 由
/// token 失效族（含入站下载）调用，mod 级 `dead_code` allow 已摘。
mod token;

/// Feishu `im/v1` protocol layer: endpoint URLs, outbound message `content`
/// bodies, the card byte budget and the outbound-rejection code families
/// (design: docs/robit-rfc-feishu-bot-design.md §3 C6/C7/C8, §6.3, §6.4).
/// Pure functions — no HTTP, no `async`; `Reject` is mapped to `AgentError` by
/// the outbound layer, not here.
/// 入站引用 `classify_reject` / `message_resource_url` / `Reject`；其余（四个 URL
/// 构造器、`receive_id_type_for`、content 构造器、`send_uuid`、`fits_card_budget`、
/// `fnv1a64`）由出站层调用。
mod protocol;

/// 长度双闸门：`prepare_outbound` 之后的卡片字节复核（`shrink_to_card_budget`，量 L1）
/// 与发前的请求体闸门（`body_over_limit`，量 L2）。
/// 设计：docs/robit-rfc-feishu-bot-design.md §6.3（含 7400 的算术）、§3 C6/C10。
/// 出站两条路（卡片发送 / PATCH 原地编辑）都经它产请求体，见 `bounded_card_body`。
mod outbound_budget;

/// `[channels.feishu_bot]` → 运行期 [`FeishuConfig`]（含飞书自己的出站预算缺省）。
pub mod config;

/// 事件幂等窗口（`header.event_id` → 7 小时窗口 + 4096 条上限）。
/// 设计 docs/robit-rfc-feishu-bot-design.md §6.2 / §3 C2。
mod dedup;

/// 入站事件的纯函数映射（四分拆自 `platform.rs`，行为未变）。
mod inbound_map;

/// 长连接 → 事件泵的入站桥，`Handler` 的实现处（四分拆，行为未变）。
mod inbound;

/// 入站媒体下载（C11/C12，四分拆，行为未变）。
mod media;

/// 出站面：卡片发送 / PATCH 编辑 / 上传 / per-chat 预算快照（自
/// `platform.rs` 纯搬移，行为未变）。`PlatformAdapter` 的 trait impl 仍留在
/// [`platform`]——同一个 trait 的 impl 块不能跨文件拆，那边按行转发过来。
mod outbound;

/// 回合回执表情：飞书没有原生 typing 接口，基座的 `set_typing` 在这一端渲染成
/// 用户消息上的一枚表情回复（加/撤 + TTL 兜底 + 熔断）。
/// 官方 im/v1 方法列表里确实没有 typing 端点，见模块头的证据与出处。
mod ack;

/// [`PlatformAdapter`](robit_chatbot::PlatformAdapter) 的飞书实现分两面。入站面是
/// **事件映射、去重、事件泵里的媒体下载**，由 [`connect`] 接线
/// （取走并消费两条通道 + 长连接重启 supervisor + C1 单实例告警）接上二进制入口；
/// 出站面是只有卡片的 `send_message` / `send_message_best_effort`、
/// 绝不回落 send 的 `edit_message`、两个互不共享的节流面、上传与媒体发送，
/// 以及宿主可读的预算面 [`outbound::OutboundState`]。
///
/// [`connect`]: platform::FeishuPlatformAdapter::connect
pub mod platform;

pub use config::FeishuConfig;
pub use outbound::OutboundState;
pub use platform::FeishuPlatformAdapter;
