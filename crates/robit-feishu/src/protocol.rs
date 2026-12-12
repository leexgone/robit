//! Feishu `im/v1` protocol layer: endpoint URLs, outbound message `content`
//! bodies, the card byte budget, and the outbound-rejection code families.
//!
//! Pure functions only — no HTTP client, no `async`, no state. See design
//! `docs/robit-rfc-feishu-bot-design.md` §3 (C6/C7/C8), §6.3, §6.4.
//!
//! Shape of the returned bodies: [`build_card_content`] and its siblings return
//! the value of Feishu's `content` field (a JSON **string**, layer L1), never the
//! whole request body (L2). Who does what downstream: `outbound_budget` owns the
//! **byte budgets** (`shrink_to_card_budget` on L1, `body_over_limit` on L2),
//! `outbound` builds the actual request — it wraps these strings into
//! `{"receive_id_type", "msg_type", "content", "uuid", …}` and fires the HTTP.
//!
//! Secret hygiene (the rule this module never breaks): nothing here
//! accepts, stores or interpolates remote text. [`classify_reject`] takes three
//! already-parsed scalars (`code`/HTTP status/reset header) and its descriptions
//! are `&'static str` compile-time constants; [`send_uuid`] hashes its tag, so no
//! inbound-derived string is ever echoed into an outbound field.
//!
//! 真机校准：分族码值取自官方文档（逐条 URL 见 [`code`] 注释），**真机可能不完全
//! 吻合，以真机为准，见设计 §8-3**。

use std::time::Duration;

use robit_agent::error::{AgentError, Result};

// ===========================================================================
// Endpoints
// ===========================================================================

/// Every `im/v1` call hangs off this prefix. Unlike the long-connection bootstrap
/// (C3: `POST {domain}/callback/ws/endpoint`, no prefix), the REST API is always
/// under `/open-apis/`.
const IM_ROOT: &str = "/open-apis/im/v1";

/// `POST {messages_url}?receive_id_type=…` — the caller adds the query from
/// [`receive_id_type_for`] (design §6.3).
pub(crate) fn messages_url(domain: &str) -> String {
    format!("{}/messages", im_root(domain))
}

/// `PUT` (text/post edit, C7) and `PATCH` (card edit, C7) share this URL.
///
/// `shortcut:` `message_id` 直接插值，未做百分号编码（与 `robit-qq` 的端点拼装同构）；
/// 真机若出现带保留字符的 id，升级办法是这两个函数改走 `url::Url` 的 segment 编码。
pub(crate) fn message_url(domain: &str, message_id: &str) -> String {
    format!("{}/messages/{message_id}", im_root(domain))
}

/// `POST` / `GET` 一条消息上的表情回复（回合回执用的就是 POST 这一手）。
///
/// 官方口径：<https://open.feishu.cn/document/server-docs/im-v1/message-reaction/create>
/// 与 <https://open.feishu.cn/document/server-docs/im-v1/message-reaction/list>，
/// 两者的 URL 相同、方法不同。接口级频率限制 1000 次/分、50 次/秒，**与发消息那条
/// 不是同一个配额域**（回执因此不碰 per-chat 令牌桶）。
///
/// `shortcut:` 同样不做百分号编码，理由与升级办法见 [`message_url`]。
pub(crate) fn reactions_url(domain: &str, message_id: &str) -> String {
    format!("{}/messages/{message_id}/reactions", im_root(domain))
}

/// `DELETE` 自己添加的那一条表情回复。
///
/// <https://open.feishu.cn/document/server-docs/im-v1/message-reaction/delete>
/// 使用限制里有一条决定了我们必须记住 `reaction_id`：**只能删除由自己添加的表情回复**，
/// 所以"按 emoji 名字撤掉"这种省事写法不存在，撤销必须凭添加时拿回的那个 id。
///
/// `shortcut:` 不做百分号编码，同 [`message_url`]。真机回包的 id 形如
/// `ZCaCIjUBVVWSrm5L-3ZTw****`（URL-safe 字符集），目前看不需要编码。
pub(crate) fn reaction_url(domain: &str, message_id: &str, reaction_id: &str) -> String {
    format!(
        "{}/messages/{message_id}/reactions/{reaction_id}",
        im_root(domain)
    )
}

/// `POST` multipart image upload → `image_key` (C12, ≤10 MB).
pub(crate) fn images_url(domain: &str) -> String {
    format!("{}/images", im_root(domain))
}

/// `POST` multipart file upload → `file_key` (C12, ≤30 MB, `file_name` required).
pub(crate) fn files_url(domain: &str) -> String {
    format!("{}/files", im_root(domain))
}

/// `GET` a resource attached to a message; `type` is mandatory (C12) and the bot
/// must be in that chat or it answers `234004` (C11).
///
/// `shortcut:` 同样不做百分号编码，理由与升级办法见 [`message_url`]。
pub(crate) fn message_resource_url(
    domain: &str,
    message_id: &str,
    file_key: &str,
    kind: &str,
) -> String {
    format!(
        "{}/messages/{message_id}/resources/{file_key}?type={kind}",
        im_root(domain)
    )
}

fn im_root(domain: &str) -> String {
    format!("{}{IM_ROOT}", domain.trim_end_matches('/'))
}

// ===========================================================================
// receive_id_type
// ===========================================================================

/// Inbound chat-id prefixes written by the event mapping in `inbound_map`.
const USER_PREFIX: &str = "user:";
/// Group chat prefix (design §6.2).
const CHAT_PREFIX: &str = "chat:";

/// Map our `chat_id` namespace onto Feishu's `receive_id_type` query value.
///
/// Returns `open_id` for a `user:`-prefixed id, `chat_id` for `chat:`. Anything
/// else is a malformed id on our side: `AgentError::InternalError`, and the
/// message reports only the **length** — the id itself is derived from inbound
/// platform text and must not be echoed.
pub(crate) fn receive_id_type_for(chat_id: &str) -> Result<&'static str> {
    if chat_id.starts_with(USER_PREFIX) {
        Ok("open_id")
    } else if chat_id.starts_with(CHAT_PREFIX) {
        Ok("chat_id")
    } else {
        Err(AgentError::InternalError(format!(
            "feishu chat_id has an unknown shape: expected a `{USER_PREFIX}` or `{CHAT_PREFIX}` \
             prefix, got a {}-byte id (value not echoed)",
            chat_id.len()
        )))
    }
}

// ===========================================================================
// Message `content` bodies
// ===========================================================================

/// Design §6.3: the only outbound shape in the MVP — card JSON 2.0 with a single
/// `markdown` component. `config.update_multi` stays top-level in 2.0 and is
/// what makes the in-place `PATCH` legal at all (C7).
///
/// Returns the JSON string for the `content` field, not the request body.
pub(crate) fn build_card_content(text: &str) -> String {
    serde_json::json!({
        "schema": "2.0",
        "config": { "update_multi": true },
        "body": { "elements": [ { "tag": "markdown", "content": text } ] },
    })
    .to_string()
}

/// `msg_type = "text"`. Kept for the media/error paths only — text does not
/// render Markdown (C5), which is why it is not the reply shape.
///
/// **生产路径无调用方**（裁定 3：出站只有卡片，没有 `card_mode`、没有 text 兜底）。
/// 留窄口 `allow` 而不是直接删：它是本模块"四种 msg_type content 构造器"完整表的成员，
/// 与 [`build_image_content`] / [`build_file_content`] 同族，且
/// `build_text_image_file_content_are_single_key_json` 有用例钉它的形状。真要永久
/// 放弃 text 形态，正确收口是**连该族用例一起**删（见 `docs/roadmap.md`），而不是让出站
/// 哪天悄悄长出第二种形态。
#[allow(dead_code)] // 裁定 3 砍掉 text 兜底；删除须与同族用例一起收口
pub(crate) fn build_text_content(text: &str) -> String {
    serde_json::json!({ "text": text }).to_string()
}

/// `msg_type = "image"` (C12: the key must come from this bot's upload).
pub(crate) fn build_image_content(image_key: &str) -> String {
    serde_json::json!({ "image_key": image_key }).to_string()
}

/// `msg_type = "file"`.
pub(crate) fn build_file_content(file_key: &str) -> String {
    serde_json::json!({ "file_key": file_key }).to_string()
}

/// 表情回复的**请求体**（不是消息 `content`）：`{"reaction_type":{"emoji_type":…}}`。
///
/// 官方请求体示例逐字就是这个形状，没有第二个字段——`operator_id` 由 tenant token 隐含，
/// 传了反而会撞 `231006`。emoji 键名大小写照官方表情文案说明（`Typing` / `OnIt` 是真值，
/// `TYPING` 不在表内 ⇒ `231001`）；这里**不做白名单校验**，因为那张表有 180 多项且会增长，
/// 把平台侧的枚举抄成第二处真值源必然过时。写错的代价由 `classify_reject` 判成
/// `Permanent`，回执任务据此熔断并在日志里点名键名。
///
/// <https://open.feishu.cn/document/server-docs/im-v1/message-reaction/create>
pub(crate) fn build_reaction_content(emoji_type: &str) -> String {
    serde_json::json!({
        "reaction_type": { "emoji_type": emoji_type },
    })
    .to_string()
}

/// C6: Feishu's 30 KB card / rich-text ceiling, counted in **bytes** on the body
/// that actually goes on the wire. Design §6.3 takes the conservative 30 000
/// (真机 has to say whether it is 1000- or 1024-based, and whether the denominator
/// is the `content` field or the whole request body — §8-3).
///
/// Two gates share this number, on **different layers**: [`fits_card_budget`]
/// measures L1 (the card JSON string, i.e. the value of `content`) while
/// shrinking candidates, while `outbound_budget::body_over_limit` measures L2 (the whole
/// serialized request body), which is the authoritative one.
pub(crate) const CARD_BODY_BYTE_LIMIT: usize = 30_000;

/// **L1** byte check: does the card JSON string itself — the value Feishu puts in
/// the `content` field — fit inside [`CARD_BODY_BYTE_LIMIT`]? Boundary is
/// inclusive, matching §6.3's "超过 30000 才回退".
///
/// This is *not* the wire size. The text crosses a second JSON layer when it is
/// embedded into the request body, and every `"`/`\` inside L1 doubles again
/// there, so `fits_card_budget(l1) == true` does **not** imply the request fits:
/// L2 is `outbound_budget::body_over_limit` (see the inflation test for the measured
/// gap). Keeping the two functions on different layers is deliberate — do not
/// "unify" them by feeding L2 here.
pub(crate) fn fits_card_budget(content_json: &str) -> bool {
    content_json.len() <= CARD_BODY_BYTE_LIMIT
}

// ===========================================================================
// Outbound rejection families
// ===========================================================================

/// Feishu error codes, grouped by **remedy** — the groups are mutually exclusive,
/// which is why [`classify_reject`] matches on codes before looking at the status.
///
/// 真机校准：以下码值与含义均已核实到官方文档页（每条一个 URL），但开放平台的
/// 码表并不完整一致，**真机可能不完全吻合：以真机为准，见设计 §8-3**。
/// 每个常量在 `tests` 里有对应的断言（表 ↔ 测试双向钉）：改码必须同批改测试。
mod code {
    // --- 频控类 → `Reject::RateLimited`（等就好，处置：退避重试） ---

    /// `99991400` "request trigger frequency limit" — 通用频控码.
    /// <https://open.feishu.cn/document/server-docs/api-call-guide/generic-error-code>
    pub(super) const FREQ_GENERIC: i64 = 99991400;
    /// `11232` 频控族码值（设计 §3 C8 码表）.
    /// <https://open.feishu.cn/document/ukTMukTMukTM/uUzN04SN3QjL1cDN>
    pub(super) const FREQ_11232: i64 = 11232;
    /// `11233` 频控族码值（同上页码表）.
    /// <https://open.feishu.cn/document/ukTMukTMukTM/uUzN04SN3QjL1cDN>
    pub(super) const FREQ_11233: i64 = 11233;
    /// `11247` 频控族码值（同上页码表）.
    /// <https://open.feishu.cn/document/ukTMukTMukTM/uUzN04SN3QjL1cDN>
    pub(super) const FREQ_11247: i64 = 11247;
    /// `230020` "operation triggers the frequency limit" — im 侧频控.
    /// <https://open.feishu.cn/document/server-docs/im-v1/message/create>
    pub(super) const FREQ_IM: i64 = 230020;
    /// `231015` "repeated request is processing" — 同一消息上的表情请求撞车，
    /// 等一会儿再发就好（同页错误码表，见不可写族那段的页链接）.
    pub(super) const FREQ_REACT_RETRYING: i64 = 231015;

    // --- 不可写类 → `Reject::NotWritable`（处置：等待/重发同样无效） ---

    /// `230031` 卡片仅 14 天内发送的消息可更新.
    /// <https://open.feishu.cn/document/server-docs/im-v1/message-card/patch>
    pub(super) const CARD_EDIT_WINDOW: i64 = 230031;
    /// `230072` 文本消息编辑达 20 次上限.
    /// <https://open.feishu.cn/document/server-docs/im-v1/message/update>
    pub(super) const TEXT_EDIT_COUNT: i64 = 230072;
    /// `230071` 只能编辑自己发的消息（msg_id 映射串了就会撞到）.
    /// <https://open.feishu.cn/document/server-docs/im-v1/message/update>
    pub(super) const EDIT_FOREIGN_MESSAGE: i64 = 230071;
    /// `230075` 超出可编辑时长（时长由企业管理员设定，非固定 14 天，C7）.
    /// <https://open.feishu.cn/document/server-docs/im-v1/message/update>
    pub(super) const EDIT_WINDOW_PASSED: i64 = 230075;
    /// `230002` 机器人不在该会话内.
    /// <https://open.feishu.cn/document/server-docs/im-v1/message/create>
    pub(super) const BOT_NOT_IN_CHAT: i64 = 230002;
    /// `234004` 下载资源时机器人不在该消息所属会话内（C11）.
    /// <https://open.feishu.cn/document/server-docs/im-v1/message/get-2>
    pub(super) const BOT_NOT_IN_CHAT_RESOURCE: i64 = 234004;
    /// `234003` `file_key` 与 `message_id` 不匹配.
    /// <https://open.feishu.cn/document/server-docs/im-v1/message/get-2>
    pub(super) const KEY_NOT_IN_MESSAGE: i64 = 234003;
    /// `230017` 资源不是本 bot 上传的（C12）.
    /// <https://open.feishu.cn/document/server-docs/im-v1/message/get-2>
    pub(super) const NOT_OWN_RESOURCE: i64 = 230017;
    /// `230025` 消息体长度超限（C6：撞到这里说明我们的字节闸门少算了）.
    /// <https://open.feishu.cn/document/server-docs/im-v1/message/create>
    pub(super) const BODY_TOO_LARGE: i64 = 230025;

    // --- 表情回复族的不可写码（回执用）---
    // 全部出自同一页的错误码表：
    // <https://open.feishu.cn/document/server-docs/im-v1/message-reaction/create>
    // 共同点：等、重发、重启同样无效——消息没了 / 机器人没资格碰它 / 用户或租户管理员
    // 不允许。处置与卡片编辑的不可写族一致，所以复用 `NotWritable`，不另立一族。
    // 刻意**不进表**的两个：`231006`（operator_id 非法，官方只说"请重试"，语义不明，
    // 落 `Unknown` 比瞎猜诚实）与 `231012`（pageToken 非法，只影响 GET，我们不读列表）。

    /// `230110` 消息已被删除，无法操作.
    pub(super) const REACT_MSG_DELETED: i64 = 230110;
    /// `231002` 调用方没有对该消息加删表情的权限（通常是机器人不在该会话内）.
    pub(super) const REACT_NO_PERMISSION: i64 = 231002;
    /// `231003` 找不到目标消息（id 错或已撤回）.
    pub(super) const REACT_MSG_NOT_FOUND: i64 = 231003;
    /// `231004` 消息所属会话不存在、已解散或归档.
    pub(super) const REACT_CHAT_NOT_FOUND: i64 = 231004;
    /// `231005` 话题消息被无痕撤回，不能加表情.
    pub(super) const REACT_THREAD_NO_TRACE: i64 = 231005;
    /// `231008` 操作人对该消息不可见（不在消息所在会话）.
    pub(super) const REACT_NO_ACCESS: i64 = 231008;
    /// `231017` 该消息类型不支持本操作（官方新增的不支持消息类型校验）.
    pub(super) const REACT_TYPE_UNSUPPORTED: i64 = 231017;
    /// `231018` 该消息对操作者不可见.
    pub(super) const REACT_MSG_INVISIBLE: i64 = 231018;
    /// `231019` 目标用户设置（如屏蔽消息）导致暂时不能操作.
    pub(super) const REACT_USER_SETTING: i64 = 231019;
    /// `231020` 租户管理员配置禁止对该用户执行本操作.
    pub(super) const REACT_TENANT_ADMIN: i64 = 231020;
    /// `231021` 没有权限操作外部群.
    pub(super) const REACT_EXTERNAL_CHAT: i64 = 231021;
    /// `231022` 单聊用户不在应用机器人的可用范围内（或被判为禁用成员）.
    pub(super) const REACT_BOT_AVAILABILITY: i64 = 231022;
    /// `232009` 群组已被解散.
    pub(super) const REACT_CHAT_DISSOLVED: i64 = 232009;

    // --- token 失效 → `Reject::TokenInvalid`（处置：清缓存重取，重试一次） ---

    /// `99991663` invalid access token：token 过期，或该接口不接受 tenant token.
    /// <https://open.feishu.cn/document/server-docs/api-call-guide/generic-error-code>
    pub(super) const TOKEN_INVALID: i64 = 99991663;
    /// `99991665` invalid tenant code.
    /// <https://open.feishu.cn/document/server-docs/api-call-guide/generic-error-code>
    pub(super) const TENANT_CODE_INVALID: i64 = 99991665;

    // --- 我们的 bug → `Reject::Permanent`（处置：改代码 / 改配置，重取无用） ---

    /// `99991661` Need a token：请求没带 Authorization 或格式不对.
    /// <https://open.feishu.cn/document/server-docs/api-call-guide/generic-error-code>
    pub(super) const MISSING_TOKEN: i64 = 99991661;
    /// `99991662` app not in use：应用被停用.
    /// <https://open.feishu.cn/document/server-docs/api-call-guide/generic-error-code>
    pub(super) const APP_NOT_IN_USE: i64 = 99991662;
    /// `99991664` invalid app token：凭据类型用错（自建 vs 商店）.
    /// <https://open.feishu.cn/document/server-docs/api-call-guide/generic-error-code>
    pub(super) const APP_TOKEN_INVALID: i64 = 99991664;

    /// `231001` "reaction type is invalid"：`emoji_type` 不在官方枚举表里——我们配的
    /// 键名拼错（官方表大小写混排，`Typing` / `OnIt` / `THUMBSUP` 都是真值，
    /// `TYPING` 不是）。等和重取都不会好，只有改配置能好。
    /// <https://open.feishu.cn/document/server-docs/im-v1/message-reaction/create>
    pub(super) const REACT_EMOJI_INVALID: i64 = 231001;
    /// `231013` "invalid AuthType"：没用 tenant/user access token 授权，请求拼装 bug.
    /// <https://open.feishu.cn/document/server-docs/im-v1/message-reaction/create>
    pub(super) const REACT_AUTH_TYPE: i64 = 231013;
    /// `231014` `user_id_type` 非法：本 crate 从不传该参数，出现即我们的拼装 bug.
    /// <https://open.feishu.cn/document/server-docs/im-v1/message-reaction/create>
    pub(super) const REACT_USER_ID_TYPE: i64 = 231014;
}

/// How the outbound layer should treat a Feishu rejection (design §6.4).
///
/// The families differ by **remedy**, and that is the whole point of the split:
/// a limit that heals by waiting must not be confused with one that never heals.
/// Mapping onto `AgentError` is the outbound layer's job — this enum deliberately stays
/// crate-private and platform-shaped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Reject {
    /// Transient platform frequency limit; waiting clears it. `retry_after` comes
    /// from `x-ogw-ratelimit-reset` (seconds) when the response carried one.
    RateLimited { retry_after: Option<Duration> },
    /// The `tenant_access_token` is stale or not accepted here: invalidate the
    /// cache, fetch a new one and retry **once** (§6.4).
    TokenInvalid,
    /// This message / conversation / resource simply cannot be written — waiting,
    /// restarting and re-sending unchanged all fail identically.
    NotWritable(&'static str),
    /// Our own request-building bug. Re-minting a token does not help either, so
    /// this must not reach the retryable paths.
    Permanent(&'static str),
    /// Unrecognised code. The caller reports it as rate limited **and warns that the
    /// bucket is a guess** (§6.4); nothing here pretends to know.
    Unknown,
}

/// Upper bound on the trust we place in `x-ogw-ratelimit-reset`. The header is
/// remote-controlled: honouring `u64::MAX` would park the outbound cooldown for
/// centuries, which is indistinguishable from a dead bot. A real reset window is
/// one minute (C8 counts per-minute and per-second), so 1 h is generous.
/// Private on purpose — callers read the clamped [`Reject::RateLimited`] value,
/// not this constant.
const MAX_RETRY_AFTER_SECS: u64 = 3600;

/// Bucket a rejected Feishu call.
///
/// Inputs are the three **already-parsed scalars** the caller can read without
/// touching the body: the JSON `code`, the HTTP status, and
/// `x-ogw-ratelimit-reset` in seconds. No response text, no `msg`, nothing
/// remote-controlled beyond those numbers — the caller keeps
/// the body for its own masked/capped logging (`token::body_preview`-style).
///
/// Order is load-bearing: a code that names a non-waiting remedy wins over the
/// status, because the official docs only promise 429 for frequency limits and
/// note that some older APIs answer 400 — so a `230002` riding on a 429 must
/// still read as "not writable", never as "wait and retry". The status is only
/// consulted for codes the table does not know: 429 → frequency limit, and
/// `401`/`403` with no `code` → token problem.
pub(crate) fn classify_reject(code: i64, http: u16, reset_hdr: Option<u64>) -> Reject {
    let rate_limited = || Reject::RateLimited {
        retry_after: reset_hdr.map(|secs| Duration::from_secs(secs.min(MAX_RETRY_AFTER_SECS))),
    };

    match code {
        // 频控类：码命中即频控（HTTP 429，部分旧版 OpenAPI 返回 400 — 双条件任一，
        // 设计 §3 C8 / §6.4）。
        code::FREQ_GENERIC | code::FREQ_11232 | code::FREQ_11233 | code::FREQ_11247 | code::FREQ_IM
        | code::FREQ_REACT_RETRYING => {
            rate_limited()
        }
        // 不可写类：处置与频控互斥，绝不能判成 RateLimited（设计 §6.4）。
        code::CARD_EDIT_WINDOW => Reject::NotWritable(
            "card is older than 14 days and can no longer be patched (230031): send a new message",
        ),
        code::TEXT_EDIT_COUNT => Reject::NotWritable(
            "this message already hit the 20-edit limit for text/post (230072): send a new message",
        ),
        code::EDIT_FOREIGN_MESSAGE => Reject::NotWritable(
            "only the bot's own messages can be edited (230071): this msg_id was not sent by us",
        ),
        code::EDIT_WINDOW_PASSED => Reject::NotWritable(
            "the tenant's edit window has passed for this message (230075): send a new message",
        ),
        code::BOT_NOT_IN_CHAT => {
            Reject::NotWritable("bot is not a member of this chat (230002): it cannot post here")
        }
        code::BOT_NOT_IN_CHAT_RESOURCE => Reject::NotWritable(
            "bot is not in the chat that owns the message, so its resource is undownloadable (234004)",
        ),
        code::KEY_NOT_IN_MESSAGE => Reject::NotWritable(
            "file_key does not belong to this message_id (234003): re-map the attachment from this event",
        ),
        code::NOT_OWN_RESOURCE => Reject::NotWritable(
            "the key was not uploaded by this bot (230017): only this app's uploads are readable",
        ),
        code::BODY_TOO_LARGE => Reject::NotWritable(
            "message body exceeded Feishu's size limit (230025): our byte gate under-counted",
        ),
        // 表情回复族的不可写码，按**能做的处置**分五组（同一页错误码表）：这些判断对
        // 发送/编辑路径同样成立，所以复用 `NotWritable` 而不是为回执另立一族。
        code::REACT_MSG_DELETED
        | code::REACT_MSG_NOT_FOUND
        | code::REACT_MSG_INVISIBLE
        | code::REACT_THREAD_NO_TRACE => Reject::NotWritable(
            "the target message is gone or invisible to us (230110/231003/231005/231018): \
             recalled or filtered out — there is nothing to acknowledge",
        ),
        code::REACT_NO_PERMISSION
        | code::REACT_NO_ACCESS
        | code::REACT_EXTERNAL_CHAT
        | code::REACT_BOT_AVAILABILITY => Reject::NotWritable(
            "the bot may not react here (231002/231008/231021/231022): it is not in the chat, \
             the chat is external, or the user is outside the app's availability range",
        ),
        code::REACT_USER_SETTING | code::REACT_TENANT_ADMIN => Reject::NotWritable(
            "reactions are forbidden by the recipient's settings or the tenant admin \
             (231019/231020): only an admin change clears this",
        ),
        code::REACT_CHAT_NOT_FOUND | code::REACT_CHAT_DISSOLVED => Reject::NotWritable(
            "the chat owning the message is gone or archived (231004/232009)",
        ),
        code::REACT_TYPE_UNSUPPORTED => Reject::NotWritable(
            "this message type does not accept reactions (231017): see Feishu's \
             unsupported-message-type check",
        ),
        // token 失效：清缓存重取并重试一次（设计 §6.4）。
        code::TOKEN_INVALID | code::TENANT_CODE_INVALID => Reject::TokenInvalid,
        // 没带 / 带错 Authorization：我们的拼装 bug，重取无用，故不是 TokenInvalid。
        code::MISSING_TOKEN => Reject::Permanent(
            "request carried no usable Authorization header (99991661): our assembly bug",
        ),
        // 应用状态 / 凭据类型：等与重取 tenant token 都不会好，所以不进 Unknown
        // （设计 §6.4 r4 修订）。
        code::APP_NOT_IN_USE => Reject::Permanent(
            "the app is not in use (99991662): check the app status and the credential type (self-built vs marketplace)",
        ),
        code::APP_TOKEN_INVALID => Reject::Permanent(
            "the app token is invalid (99991664): check the app status and the credential type (self-built vs marketplace)",
        ),
        // 回执的两个拼装面 bug：配错键名 / 请求头没带对。等与重取同样无用，
        // 而且**重试只会一直一直失败**，所以调用方要据此熔断，不是排投。
        code::REACT_EMOJI_INVALID => Reject::Permanent(
            "emoji_type was rejected (231001): the configured key is not in Feishu's emoji table \
             (the table is mixed-case: `Typing` and `OnIt` are valid, `TYPING` is not)",
        ),
        code::REACT_AUTH_TYPE | code::REACT_USER_ID_TYPE => Reject::Permanent(
            "malformed reaction request (231013/231014): wrong AuthType, or a user_id_type we \
             never send — our assembly bug",
        ),
        // 网关常在不带 body code 的情况下用 401/403 表达 token 过期——落 Unknown 就等于
        // 让出站起冷却而不是重取 token。真机口径未定，见设计 §6.4 / §8-3。
        0 if matches!(http, 401 | 403) => Reject::TokenInvalid,
        // 未知码：官方频控页说限流回 429（旧接口 400）——状态命中也按频控。
        _ if http == 429 => rate_limited(),
        // 其余一律 Unknown（出站按频控上报，但 warn 明说是猜）。
        _ => Reject::Unknown,
    }
}

// ===========================================================================
// Send idempotency uuid
// ===========================================================================

/// Human-readable marker in front of every send uuid, so `uuid` values in a
/// Feishu-side log are recognisable as ours.
const SEND_UUID_PREFIX: &str = "robit-fs";

/// Idempotency key for `POST /im/v1/messages` (design §6.4: same uuid succeeds at
/// most once per hour, ≤50 chars — this is the server-side half of our duplicate
/// suppression, so a collision would silently drop a reply).
///
/// `turn_tag` is inbound-derived (an event id / chat id), so it is
/// **hashed rather than echoed**: the output is fixed-length, `[a-z0-9_-]` only,
/// and carries no remote text. Same `(turn_tag, seq)` always yields the same
/// value; `seq` keeps successive flushes of one turn distinct.
pub(crate) fn send_uuid(turn_tag: &str, seq: u32) -> String {
    let tag_hash = fnv1a64(turn_tag);
    format!("{SEND_UUID_PREFIX}-{tag_hash:016x}-{seq}") // 8 + 1 + 16 + 1 + ≤10 = ≤36
}

/// FNV-1a, 64-bit (<https://isthe.com/chongo/tech/comp/fnv/>). Chosen over
/// `std::hash::DefaultHasher` on purpose: the standard hasher's output is a
/// toolchain implementation detail, while FNV-1a is fixed by its spec — and a
/// restart mid-turn must not turn an idempotency key into a different one.
/// 64 bits put same-turn collisions far below the volume of a bot session.
fn fnv1a64(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Literal on purpose (same discipline as `token.rs`): these tests pin the
    /// documented shapes against the spec, not against this module's constants.
    const DOMAIN: &str = "https://open.feishu.cn";

    // ------------------------------------------------------------------- URLs

    #[test]
    fn im_endpoints_are_open_api_paths_under_domain() {
        assert_eq!(
            messages_url(DOMAIN),
            "https://open.feishu.cn/open-apis/im/v1/messages"
        );
        assert_eq!(
            message_url(DOMAIN, "om_abc"),
            "https://open.feishu.cn/open-apis/im/v1/messages/om_abc"
        );
        assert_eq!(
            images_url(DOMAIN),
            "https://open.feishu.cn/open-apis/im/v1/images"
        );
        assert_eq!(
            files_url(DOMAIN),
            "https://open.feishu.cn/open-apis/im/v1/files"
        );
    }

    #[test]
    fn reaction_endpoints_match_the_official_paths() {
        // POST 与 GET 共用一条 URL（添加 / 列出），撤销必须带 reaction_id：
        // 官方明确「只能删除由自己添加的表情回复」，所以撤销没有按 emoji 名撤的写法。
        assert_eq!(
            reactions_url(DOMAIN, "om_abc"),
            "https://open.feishu.cn/open-apis/im/v1/messages/om_abc/reactions"
        );
        assert_eq!(
            reaction_url(DOMAIN, "om_abc", "ZCaCIjUBVVWSrm5L-3ZTw4"),
            "https://open.feishu.cn/open-apis/im/v1/messages/om_abc/reactions/ZCaCIjUBVVWSrm5L-3ZTw4"
        );
        // 域名尾斜杠同口径（回执 URL 也吃操作者配的 domain）。
        assert_eq!(
            reactions_url("https://open.feishu.cn/", "om_abc"),
            "https://open.feishu.cn/open-apis/im/v1/messages/om_abc/reactions"
        );
    }

    #[test]
    fn message_resource_url_carries_required_type_query() {
        // C12: `type` is mandatory on the resource download endpoint.
        assert_eq!(
            message_resource_url(DOMAIN, "om_abc", "img_v2_key", "image"),
            "https://open.feishu.cn/open-apis/im/v1/messages/om_abc/resources/img_v2_key?type=image"
        );
        assert!(message_resource_url(DOMAIN, "om_1", "file_key_1", "file").ends_with("?type=file"));
    }

    #[test]
    fn domain_trailing_slash_does_not_double_up() {
        // `[channels.feishu_bot] domain` is operator input (design §6.7); a
        // trailing slash must not produce `//open-apis`.
        for domain in [DOMAIN, "https://open.feishu.cn/"] {
            assert_eq!(
                messages_url(domain),
                "https://open.feishu.cn/open-apis/im/v1/messages"
            );
        }
    }

    // -------------------------------------------------------------- card shape

    #[test]
    fn build_card_content_is_json2_with_shared_update_flag() {
        let text = "表格 **测试**\n- item \"quoted\" \\ backslash\n";
        let card: serde_json::Value = serde_json::from_str(&build_card_content(text)).unwrap();

        assert_eq!(card["schema"], "2.0", "卡片 JSON 2.0 (C7)");
        assert_eq!(
            card["config"]["update_multi"], true,
            "PATCH 卡片要求顶层 config.update_multi=true (C7)"
        );
        assert_eq!(card["body"]["elements"][0]["tag"], "markdown");
        assert_eq!(
            card["body"]["elements"][0]["content"], text,
            "正文必须逐字回来（含引号/反斜杠/换行的转义由 serde 负责）"
        );
        assert_eq!(
            card["body"]["elements"].as_array().unwrap().len(),
            1,
            "单 markdown 组件形态（design §6.3）"
        );
    }

    #[test]
    fn card_envelope_overhead_is_under_120_bytes() {
        // Design §6.3's arithmetic premise: the empty-card envelope is
        // ~100 B, so 7400 chars × 4 B still lands under 30 KB. Pinned byte-for-byte
        // as well, because the budget is spent on this exact overhead (serde_json
        // has no `preserve_order`, so its map keys come out sorted).
        let envelope = build_card_content("");
        assert_eq!(
            envelope,
            r#"{"body":{"elements":[{"content":"","tag":"markdown"}]},"config":{"update_multi":true},"schema":"2.0"}"#
        );
        assert!(envelope.len() < 120, "envelope is {} bytes", envelope.len());
    }

    #[test]
    fn build_card_content_is_the_content_field_not_the_request_body() {
        // The outbound layer wraps this into `{"receive_id_type","msg_type","content",…}`;
        // leaking request-body keys in here would double-wrap them.
        let json = build_card_content("hi");
        for foreign in ["msg_type", "receive_id", "uuid"] {
            assert!(
                !json.contains(foreign),
                "unexpected request-body key {foreign}: {json}"
            );
        }
        assert!(json.starts_with('{'), "must be a bare card JSON object");
    }

    #[test]
    fn build_text_image_file_content_are_single_key_json() {
        let text: serde_json::Value = serde_json::from_str(&build_text_content("a\"b\\c")).unwrap();
        assert_eq!(text, serde_json::json!({ "text": "a\"b\\c" }));

        let image: serde_json::Value =
            serde_json::from_str(&build_image_content("img_v2_x")).unwrap();
        assert_eq!(image, serde_json::json!({ "image_key": "img_v2_x" }));

        let file: serde_json::Value =
            serde_json::from_str(&build_file_content("file_v2_x")).unwrap();
        assert_eq!(file, serde_json::json!({ "file_key": "file_v2_x" }));
    }

    #[test]
    fn reaction_content_is_the_documented_single_field() {
        // 官方请求体只有 reaction_type.emoji_type 一个路径；多带 operator_id 会撞 231006。
        let body: serde_json::Value =
            serde_json::from_str(&build_reaction_content("Typing")).unwrap();
        assert_eq!(
            body,
            serde_json::json!({ "reaction_type": { "emoji_type": "Typing" } })
        );
        assert_eq!(
            body.as_object().map(|m| m.len()),
            Some(1),
            "请求体只许有一个顶层字段"
        );
        // 键名原样透传，不做大小写归一（官方表本身大小写混排）。
        let upper: serde_json::Value =
            serde_json::from_str(&build_reaction_content("THUMBSUP")).unwrap();
        assert_eq!(upper["reaction_type"]["emoji_type"], "THUMBSUP");
    }

    #[test]
    fn card_body_byte_limit_is_30_000() {
        // C6: 卡片/富文本消息体 ≤ 30KB. Pinned as a literal, not derived.
        assert_eq!(CARD_BODY_BYTE_LIMIT, 30_000usize);
    }

    #[test]
    fn card_budget_boundary_is_inclusive() {
        let at = "x".repeat(CARD_BODY_BYTE_LIMIT);
        let over = "x".repeat(CARD_BODY_BYTE_LIMIT + 1);
        assert!(fits_card_budget(&at), "exactly at the limit is allowed");
        assert!(!fits_card_budget(&over), "one byte over must not fit");
    }

    #[test]
    fn wrapping_the_card_into_a_request_body_inflates_it_past_the_limit() {
        // 两层 JSON（设计 §3 C10 / §6.3 r9）：L1 = build_card_content 的卡片串（飞书
        // `content` 字段的值），L2 = 真正上线的请求体 `{"content":"<L1>"}`。L1 里每个
        // `"` 和 `\` 在外层再翻一倍，最坏 2×，所以 **L1 ≤ 30000 不蕴含 L2 ≤ 30000**。
        // fits_card_budget 量的是 L1；L2 闸门是 `body_over_limit`。
        let text = "\"".repeat(5000) + &"\\".repeat(5000);
        let l1 = build_card_content(&text);
        let l2 = serde_json::json!({ "content": l1 }).to_string();

        assert!(
            l2.len() > l1.len(),
            "the outer layer must not shrink the payload: l1={}, l2={}",
            l1.len(),
            l2.len()
        );
        assert!(
            l2.len() <= 2 * l1.len() + 32,
            "outer layer broke the 2x+envelope bound: l1={}, l2={}",
            l1.len(),
            l2.len()
        );
        assert!(fits_card_budget(&l1), "fixture must be L1-legal");
        assert!(
            l2.len() > CARD_BODY_BYTE_LIMIT,
            "fixture must show L1-legal can still be L2-illegal: l1={}, l2={}",
            l1.len(),
            l2.len()
        );
    }

    // ----------------------------------------------------------- receive_id_type

    #[test]
    fn receive_id_type_maps_prefixes() {
        assert_eq!(receive_id_type_for("user:ou_x").unwrap(), "open_id");
        assert_eq!(receive_id_type_for("chat:oc_x").unwrap(), "chat_id");
        let err = receive_id_type_for("bogus").unwrap_err();
        assert!(
            matches!(err, AgentError::InternalError(_)),
            "unknown prefix must be InternalError, got: {err:?}"
        );
    }

    #[test]
    fn receive_id_type_error_does_not_echo_the_chat_id() {
        // 秘密卫生纪律：the offending id may be
        // the error names the contract, not the payload.
        let err = receive_id_type_for("raw_ou_leakme_unprefixed")
            .unwrap_err()
            .to_string();
        assert!(!err.contains("ou_leakme"), "chat_id echoed: {err}");
        assert!(
            err.contains("user:") || err.contains("chat:"),
            "unusable diagnosis: {err}"
        );
    }

    // ------------------------------------------------------------- reject families

    #[test]
    fn reject_splits_rate_limit_from_not_writable() {
        // 分族表里每个码值在这里都有对应断言（表 ↔ 测试双向钉，设计 §6.4）。
        // 频控类: 99991400 / 11232 / 11233 / 11247 / 230020, HTTP 429 或旧接口 400.
        for (code, http) in [
            (99991400, 429),
            (99991400, 400),
            (11232, 429),
            (11233, 429),
            (11247, 429),
            (230020, 400),
        ] {
            assert!(
                matches!(
                    classify_reject(code, http, None),
                    Reject::RateLimited { .. }
                ),
                "code={code} http={http} must be RateLimited"
            );
        }
        // 不可写类（处置与频控互斥）
        for code in [230031, 230072, 230002, 234004, 234003, 230017, 230025] {
            assert!(
                matches!(classify_reject(code, 400, None), Reject::NotWritable(_)),
                "code={code} must be NotWritable, never RateLimited"
            );
        }
        // token 失效（清缓存重取）
        for code in [99991663, 99991665] {
            assert_eq!(classify_reject(code, 400, None), Reject::TokenInvalid);
        }
        // 我们的 bug：没带/带错 Authorization → 重取无用
        assert!(
            matches!(classify_reject(99991661, 400, None), Reject::Permanent(_)),
            "99991661 must be Permanent"
        );
        assert!(
            !matches!(
                classify_reject(99991661, 400, None),
                Reject::RateLimited { .. } | Reject::TokenInvalid
            ),
            "99991661 must not read as retryable"
        );
    }

    #[test]
    fn not_writable_code_beats_a_429_status() {
        // 互斥优先：不可写码即便配着 429 也必须保持不可写，否则出站会对
        // "机器人不在会话"起冷却并无限重试（设计 §6.4：处置互斥）。
        for code in [
            230031, 230072, 230071, 230075, 230002, 234004, 234003, 230017, 230025,
        ] {
            assert!(
                matches!(classify_reject(code, 429, Some(30)), Reject::NotWritable(_)),
                "code={code} arrived with 429 and must still be NotWritable"
            );
        }
        for code in [99991662, 99991664] {
            let got = classify_reject(code, 429, Some(30));
            assert!(
                matches!(got, Reject::Permanent(_)),
                "code={code} arrived with 429 and must still be Permanent, got {got:?}"
            );
            assert!(
                !matches!(got, Reject::RateLimited { .. } | Reject::TokenInvalid),
                "code={code} must not become retryable because of the status, got {got:?}"
            );
        }
        assert_eq!(classify_reject(99991663, 429, None), Reject::TokenInvalid);
        assert!(matches!(
            classify_reject(99991661, 429, None),
            Reject::Permanent(_)
        ));
    }

    #[test]
    fn edit_guard_codes_stay_not_writable() {
        // 设计 §3 C7：`230071` 只能编辑自己发的消息、`230075` 可编辑时长由企业管理员
        // 设定。两者都与"等一会儿再试"无关（设计 §6.4 的 r4/r9 修订）。
        for code in [230071, 230075] {
            let got = classify_reject(code, 400, Some(30));
            assert!(
                matches!(got, Reject::NotWritable(_)),
                "code={code} must be NotWritable, got {got:?}"
            );
            assert!(
                !matches!(got, Reject::RateLimited { .. }),
                "code={code} must never read as retryable, got {got:?}"
            );
        }
    }

    #[test]
    fn reaction_codes_split_by_remedy() {
        // 回执族的分族口径与卡片出站同构：**等就好**的进 RateLimited，**等/重发/重启
        // 同样无效**的进 NotWritable，**只有改配置或改代码能好**的进 Permanent。
        // 表 ↔ 测试双向钉：`code` 模块里每个 REACT_* 常量都必须在这里出现一次。
        for code in [
            230110, 231002, 231003, 231004, 231005, 231008, 231017, 231018, 231019, 231020, 231021,
            231022, 232009,
        ] {
            let got = classify_reject(code, 400, None);
            assert!(
                matches!(got, Reject::NotWritable(_)),
                "code={code} must be NotWritable, got {got:?}"
            );
            // 429 不得把它们洗成可重试：处置互斥（设计 §6.4）。
            let with_429 = classify_reject(code, 429, Some(30));
            assert!(
                matches!(with_429, Reject::NotWritable(_)),
                "code={code} arrived with 429 and must still be NotWritable, got {with_429:?}"
            );
        }
        // 配错 emoji_type 是配置 bug：重取 token 无用，起冷却同样无用。
        assert!(
            matches!(classify_reject(231001, 400, None), Reject::Permanent(_)),
            "231001 must be Permanent"
        );
        for code in [231013, 231014] {
            assert!(
                matches!(classify_reject(code, 400, None), Reject::Permanent(_)),
                "code={code} must be Permanent (our request-assembly bug)"
            );
        }
        // 231015 说的是"上一个重复请求还在处理"，等一会儿再发就好。
        assert!(
            matches!(
                classify_reject(231015, 400, None),
                Reject::RateLimited { .. }
            ),
            "231015 must read as retryable"
        );
        // 刻意不进表的两个码必须落 Unknown，而不是被我们瞎猜成某个族。
        for code in [231006, 231012] {
            assert_eq!(
                classify_reject(code, 400, None),
                Reject::Unknown,
                "code={code} is deliberately unmapped"
            );
        }
    }

    #[test]
    fn app_state_codes_are_permanent_not_retryable() {
        // 设计 §6.4 r4：99991662 / 99991664 是"应用被停用 / app token 非法"，
        // 等和重取 tenant token 都不会好，所以既不是 RateLimited 也不是 TokenInvalid。
        for code in [99991662, 99991664] {
            let got = classify_reject(code, 400, Some(30));
            assert!(
                matches!(got, Reject::Permanent(_)),
                "code={code} must be Permanent, got {got:?}"
            );
            assert!(
                !matches!(got, Reject::RateLimited { .. } | Reject::TokenInvalid),
                "code={code} must not trigger a cooldown or a token refetch, got {got:?}"
            );
        }
    }

    #[test]
    fn auth_status_without_code_is_token_invalid() {
        // 网关在 token 过期时常直接回 401/403 而没有可读 `code`；落 Unknown 就等于
        // 让出站起冷却而不是重取 token。真机口径未定，见设计 §6.4 / §8-3。
        for http in [401u16, 403] {
            let got = classify_reject(0, http, Some(30));
            assert_eq!(
                got,
                Reject::TokenInvalid,
                "HTTP {http} must be TokenInvalid"
            );
            assert!(
                !matches!(got, Reject::RateLimited { .. }),
                "HTTP {http} must not read as retryable-by-waiting"
            );
        }
        // 只有 401/403 走这条；其它状态配 code=0 仍然什么都不知道。
        assert_eq!(classify_reject(0, 500, None), Reject::Unknown);
    }

    #[test]
    fn reset_header_becomes_retry_after() {
        let Reject::RateLimited { retry_after } = classify_reject(99991400, 429, Some(3)) else {
            panic!("expected RateLimited");
        };
        assert_eq!(retry_after, Some(Duration::from_secs(3)));
    }

    #[test]
    fn missing_reset_header_leaves_retry_after_none() {
        // Status-only hit: rate limited with no advisory window.
        assert_eq!(
            classify_reject(99991400, 429, None),
            Reject::RateLimited { retry_after: None }
        );
    }

    #[test]
    fn reset_header_zero_passes_through_and_huge_value_is_capped() {
        // `0` means "the window is already over" — pass it through, the caller decides.
        assert_eq!(
            classify_reject(230020, 429, Some(0)),
            Reject::RateLimited {
                retry_after: Some(Duration::ZERO)
            }
        );
        // A remote header must not be able to freeze outbound for a "century".
        // Literal 3600 on purpose: comparing against the implementation's own
        // constant would pass even if someone raised it to a useless value.
        assert_eq!(
            classify_reject(230020, 429, Some(u64::MAX)),
            Reject::RateLimited {
                retry_after: Some(Duration::from_secs(3600))
            }
        );
    }

    #[test]
    fn bare_429_with_unknown_code_is_rate_limited() {
        // 码与状态双条件，任一命中即判频控（设计 §3 C8 / §6.4）。
        assert_eq!(
            classify_reject(0, 429, Some(7)),
            Reject::RateLimited {
                retry_after: Some(Duration::from_secs(7))
            }
        );
        assert_eq!(
            classify_reject(77777, 429, None),
            Reject::RateLimited { retry_after: None }
        );
    }

    #[test]
    fn unclassified_code_is_unknown() {
        assert_eq!(classify_reject(77777, 400, None), Reject::Unknown);
        // 状态也不命中（既不是 429 也不是 401/403）⇒ 仍然什么都不知道。
        assert_eq!(classify_reject(77777, 500, None), Reject::Unknown);
    }

    // ------------------------------------------------------------------ uuid

    #[test]
    fn send_uuid_within_50_chars_and_stable() {
        let a = send_uuid("turn-tag-1", 3);
        assert_eq!(
            a,
            send_uuid("turn-tag-1", 3),
            "must be stable per (tag, seq)"
        );
        assert_ne!(
            a,
            send_uuid("turn-tag-1", 4),
            "seq must discriminate the uuid"
        );
        assert_ne!(
            a,
            send_uuid("turn-tag-2", 3),
            "tag must discriminate the uuid"
        );
        assert!(a.len() <= 50, "{a} is {} chars", a.chars().count());
    }

    #[test]
    fn send_uuid_stays_short_and_charset_safe_for_any_tag() {
        // 设计 §6.4（uuid ≤50 字符）: longest input still ≤50 chars, and the uuid never
        // carries a character Feishu might reject (nor remote text we did not vet).
        let nasty = "🚀".repeat(400) + "\n\" \\ ?&=#%+ " + &"x".repeat(10_000);
        for tag in [
            "",
            "u",
            &"z".repeat(10_000),
            &nasty,
            "chat:oc_abcdefghij_klmnopqrstuvwxyz0123456789",
        ] {
            for seq in [0u32, 1, 999_999, u32::MAX] {
                let id = send_uuid(tag, seq);
                assert!(id.len() <= 50, "len {} for tag len {}", id.len(), tag.len());
                assert!(
                    id.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
                    "illegal char in uuid: {id}"
                );
            }
        }
    }
}
