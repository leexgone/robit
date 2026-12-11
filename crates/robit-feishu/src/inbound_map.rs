//! 入站事件的**纯函数映射**：飞书 `im.message.receive_v1` 载荷 → `ChatMessage`。
//!
//! Task 10 Step 0 四分拆从 `platform.rs` 搬来，**行为逐字未变**。这里只有"拿一个
//! `serde_json::Value` 换另一个值"的纯函数：没有 IO、没有 `async`、没有状态。
//!
//! 单独立模块的理由是静态的：`Handler::on_event` 坐在 C2 的 3 秒 ACK 窗口上（见
//! [`crate::inbound`]），把会 `await` / 会 panic 的东西挡在这个模块外面，那条约束
//! 才有看得见的落点（`on_event_body_has_no_await_and_no_unwrap` 钉的就是它）。
//!
//! 口径：设计 `docs/robit-rfc-feishu-bot-design.md` §6.2（映射表 + r3 的 `content_v2`
//! 优先）、裁定 5（chat_id 约定）、裁定 6（未知类型 / 畸形 content 退化成可读正文，
//! 不丢消息）、裁定 7（入站 @ 占位剥离）。

use robit_chatbot::adapter::{ChatMessage, ChatType, MediaAttachment, SenderInfo};
use serde_json::Value;
use tracing::{debug, warn};

/// 本适配器唯一处理的事件类型；其余一律 `debug!` 忽略（裁定 6）。
const EVENT_TYPE_MESSAGE: &str = "im.message.receive_v1";
/// 官方 @ 占位前缀：入站 text 里的 @ 被替换成 `@_user_<序号>`。
const AT_PLACEHOLDER: &str = "@_user_";
/// 剥完 @ 之后正文为空时的提示。
///
/// 选"最小提示"而不是空串的依据（grep 结论见 task-8 报告）：基座
/// `ChatbotManager::handle_message`（`robit-chatbot/src/manager.rs:427-553`）**没有
/// 空文本丢弃分支**——空串会一路走到 `route_user_input`，变成一条空 user message
/// 进模型，档案标题再回落成 `"feishu 会话"`（同文件 `:1434`）。也就是说空串不是
/// "静默丢弃"，而是"打一次没内容的回合"；给一句可读提示既保住回合，也让档案与
/// 模型输入说得清"用户只 @ 了机器人"。
pub(crate) const AT_ONLY_HINT: &str = "（用户只 @ 了机器人，没有文字内容）";
/// 设计 §6.2 表里的正文占位。
const IMAGE_HINT: &str = "[图片]";
const MEDIA_HINT: &str = "[媒体]";

/// 事件类型（`/header/event_type`）；非字符串/空串 → `None`。
pub(crate) fn event_type_of(event: &Value) -> Option<&str> {
    event
        .pointer("/header/event_type")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
}

/// 取字符串字段；缺失或非字符串 → `None`（远端字段不可信）。
fn string_field(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// 取字符串字段，缺失回空串。
fn text_field(value: &Value, key: &str) -> String {
    string_field(value, key).unwrap_or_default()
}

/// 退化正文：`content` 本身是字符串就原样返回，否则返回它的 JSON 形态。
fn content_to_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn open_id_of(event: &Value) -> Option<String> {
    event
        .pointer("/event/sender/sender_id/open_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// 会话 id 约定（裁定 5）：`chat_type == "p2p"` → `"user:{sender_id.open_id}"`，
/// 其余（`group` / `topic_group` / 缺失）→ `"chat:{chat_id}"`。
///
/// **选定口径**（二选一里的那一个）：`p2p` 但拿不到 `open_id`（没开"获取用户 user ID"
/// 之外的权限、或事件畸形）时**回落 `chat:{chat_id}`**，而不是返回 `None`。理由：飞书
/// 单聊本身也有 `oc_` 会话 id，`receive_id_type=chat_id` 照样能发（见
/// [`crate::protocol::receive_id_type_for`]），回落保住消息；代价是该会话可能与先前
/// 用 `user:` 键建的会话不同源（各起一个 session）。真机 `open_id` 恒有，故属罕见路径。
/// 两个 id 都拿不到 → `None`：无法寻址，只能丢弃（调用方 `debug!`）。
pub(crate) fn chat_id_of(event: &Value) -> Option<String> {
    let message = event.pointer("/event/message")?;
    let chat = string_field(message, "chat_id");
    if string_field(message, "chat_type").as_deref() == Some("p2p") {
        if let Some(open) = open_id_of(event) {
            return Some(format!("user:{open}"));
        }
    }
    chat.map(|chat| format!("chat:{chat}"))
}

/// 飞书消息对象里的 `message_type`（事件体口径），兼容 `msg_type`（REST 口径）。
fn message_type_of(message: &Value) -> String {
    string_field(message, "message_type")
        .or_else(|| string_field(message, "msg_type"))
        .unwrap_or_default()
}

/// 被 @ 的成员的 `mentions[].key`（逐字删除用）。
fn mention_keys(message: &Value) -> Vec<String> {
    message
        .get("mentions")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| row.get("key"))
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// 造一条入站附件。`url` 装的是飞书资源 key（**不是**可 GET 的地址：资源端点要带
/// `Authorization`，下载由事件泵去做），`local_path` 留给泵填。
fn attachment(content_type: &str, url: String, filename: Option<String>) -> MediaAttachment {
    MediaAttachment {
        content_type: content_type.to_string(),
        url,
        filename,
        size: None,
        width: None,
        height: None,
        local_path: None,
    }
}

/// `content`（已解析的 JSON）按 `msg_type` 展开成 (正文, 附件)。
///
/// 任何缺失/类型错都退化成"可读正文 + 无附件"，不 panic、不返回 `None`（裁定 6）。
/// `post_v2` 是 `content.content_v2`：`md` 标签只出现在里面，能最大程度保住原始
/// Markdown（表格竖线、任务列表不会被客户端结构改写），所以有它就优先。
pub(crate) fn map_content(
    msg_type: &str,
    content: &Value,
    post_v2: Option<&Value>,
) -> (String, Vec<MediaAttachment>) {
    match msg_type {
        "text" => (
            string_field(content, "text").unwrap_or_else(|| content_to_text(content)),
            Vec::new(),
        ),
        "post" => map_post(content, post_v2),
        "image" => match string_field(content, "image_key") {
            Some(key) => (
                IMAGE_HINT.to_string(),
                vec![attachment("image/*", key, None)],
            ),
            None => (content_to_text(content), Vec::new()),
        },
        "file" => match string_field(content, "file_key") {
            Some(key) => {
                let name =
                    string_field(content, "file_name").unwrap_or_else(|| "未命名文件".to_string());
                (
                    format!("[文件: {name}]"),
                    vec![attachment("application/octet-stream", key, Some(name))],
                )
            }
            None => (content_to_text(content), Vec::new()),
        },
        "media" => match string_field(content, "file_key") {
            Some(key) => (
                MEDIA_HINT.to_string(),
                vec![attachment(
                    "application/octet-stream",
                    key,
                    string_field(content, "file_name"),
                )],
            ),
            None => (content_to_text(content), Vec::new()),
        },
        // 设计 §6.2 "其他"行：原样 content 字符串（audio / folder / share_chat /
        // 卡片等 MVP 不展开）。
        other => {
            debug!("feishu: 未映射的 msg_type `{other}`，按原样 content 投递");
            (content_to_text(content), Vec::new())
        }
    }
}

/// 定位 `post` 的正文对象。官方口径是扁平的 `{title, content, content_v2}`；
/// 也见过带语言层的 `{zh_cn:{title, content}}`。两种都要展开——否则整坨 JSON
/// 会当成正文投给模型（裁定 6 的退化只在真的畸形时才该发生）。
fn post_body(value: &Value) -> &Value {
    if value.get("content").is_some() || value.get("content_v2").is_some() {
        return value;
    }
    value
        .as_object()
        .and_then(|map| {
            map.values()
                .find(|v| v.get("content").is_some() || v.get("content_v2").is_some())
        })
        .unwrap_or(value)
}

/// `post`：优先 `content_v2`（含 `md` 原文），否则递归拼接 `content`。
///
/// 官方口径里 `content_v2` 的 `md` 会把图片写成 `![img](image_key)`，**img 节点只出现在
/// `content` 里**；所以正文按 v2 取的同时，附件仍要扫一遍 `content`（扫描结果只取附件、
/// 丢弃正文），否则富文本里的图片会静默消失。两轮撞到的同一个 key 按 url 去重。
fn map_post(content: &Value, post_v2: Option<&Value>) -> (String, Vec<MediaAttachment>) {
    let body = post_body(content);
    let title = text_field(body, "title");
    let v2_rows = post_v2
        .or_else(|| body.get("content_v2"))
        .and_then(Value::as_array);
    let plain_rows = body.get("content").and_then(Value::as_array);
    let rows = v2_rows.or(plain_rows);
    let Some(rows) = rows else {
        // 没有可展开的行结构：退化，但标题是用户内容，不能丢。
        return (
            if title.is_empty() {
                content_to_text(content)
            } else {
                title
            },
            Vec::new(),
        );
    };

    let mut parts: Vec<String> = Vec::new();
    let mut line = String::new();
    let mut attachments: Vec<MediaAttachment> = Vec::new();
    walk_rows(rows, &mut parts, &mut line, &mut attachments);
    if v2_rows.is_some() {
        if let Some(plain) = plain_rows {
            // 只为收附件再走一遍 `content`；正文丢弃，重复 key 由下面的去重兜住。
            walk_rows(plain, &mut Vec::new(), &mut String::new(), &mut attachments);
        }
    }
    // 扫两轮可能撞到同一个 key，按 url 去重（泵按 key 下载，重复项只会白下第二次）。
    let mut seen_keys: Vec<String> = Vec::new();
    attachments.retain(|att| {
        if seen_keys.contains(&att.url) {
            return false;
        }
        seen_keys.push(att.url.clone());
        true
    });

    let mut body = parts.join("\n");
    if !title.is_empty() {
        body = if body.is_empty() {
            title
        } else {
            format!("{title}\n{body}")
        };
    }
    (body, attachments)
}

/// 展开一段 `[[节点]]` 行成段落 + 附件。调用方丢弃 `parts` / `line` 即等于"只收附件"。
fn walk_rows(
    rows: &[Value],
    parts: &mut Vec<String>,
    line: &mut String,
    attachments: &mut Vec<MediaAttachment>,
) {
    for row in rows {
        let Some(nodes) = row.as_array() else {
            continue;
        };
        for node in nodes {
            let tag = node.get("tag").and_then(Value::as_str).unwrap_or("");
            match tag {
                // md / text 都逐字取 `text` 参数；md 保住表格竖线。
                "md" => {
                    flush_line(line, parts);
                    let md = text_field(node, "text");
                    if !md.is_empty() {
                        parts.push(md);
                    }
                }
                "text" | "" => line.push_str(&text_field(node, "text")),
                "a" => line.push_str(&format!(
                    "{}({})",
                    text_field(node, "text"),
                    text_field(node, "href")
                )),
                "code_block" => {
                    flush_line(line, parts);
                    let lang = text_field(node, "language").to_ascii_lowercase();
                    parts.push(format!("```{lang}\n{}\n```", text_field(node, "text")));
                }
                "img" => {
                    if let Some(key) = string_field(node, "image_key") {
                        attachments.push(attachment("image/*", key, None));
                    }
                }
                "media" => {
                    if let Some(key) = string_field(node, "file_key") {
                        attachments.push(attachment("application/octet-stream", key, None));
                    }
                }
                // at：提及由 `strip_at_placeholders` 负责；emotion / hr 不入正文。
                _ => {}
            }
        }
        flush_line(line, parts);
    }
}

/// 行内缓冲落到段落表；空行不产生空段。
fn flush_line(line: &mut String, parts: &mut Vec<String>) {
    if !line.is_empty() {
        parts.push(std::mem::take(line));
    }
    line.clear();
}

/// 剥掉入站 text 里的 @ 痕迹（裁定 7）：先删 `@_user_<数字>` 形态的占位，再逐字删
/// `mentions[].key`（真机的 key 就是 `@_user_N`，但键值可能不同形态），然后把被挖空
/// 出来的连续空白并成一个、吃掉行首空白，最后 trim。不做通用 `<at>` 处理
/// （真实 `<at>` 不出现在入站 text 里）。
fn strip_at_placeholders(text: &str, keys: &[String]) -> String {
    let mut stripped = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find(AT_PLACEHOLDER) {
        let after = &rest[pos + AT_PLACEHOLDER.len()..];
        let digits = after
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(after.len());
        if digits == 0 {
            // `@_user_` 后面没跟数字：不是官方占位形态，原样留着（不能吞用户的字）。
            stripped.push_str(&rest[..pos + AT_PLACEHOLDER.len()]);
            rest = after;
            continue;
        }
        stripped.push_str(&rest[..pos]);
        stripped.push(' ');
        rest = &after[digits..];
    }
    stripped.push_str(rest);

    for key in keys {
        if !key.is_empty() {
            stripped = stripped.replace(key, " ");
        }
    }

    let mut out = String::with_capacity(stripped.len());
    let mut blanks = 0usize;
    for ch in stripped.chars() {
        match ch {
            ' ' | '\t' => {
                blanks += 1;
                if blanks == 1 && !out.is_empty() {
                    out.push(' ');
                }
            }
            '\n' => {
                out.push('\n');
                blanks = 0;
            }
            other => {
                out.push(other);
                blanks = 0;
            }
        }
    }
    out.trim().to_string()
}

/// `im.message.receive_v1` 事件 → [`ChatMessage`]；其它事件类型 / 无法寻址 → `None`。
///
/// 同步、纯函数、不 panic：`on_event` 直接调它（C2 的 3 秒窗口）。
pub(crate) fn build_chat_message(event: &Value) -> Option<ChatMessage> {
    if event_type_of(event) != Some(EVENT_TYPE_MESSAGE) {
        return None;
    }
    let chat_id = chat_id_of(event)?;
    let message = event.pointer("/event/message")?;
    let msg_type = message_type_of(message);
    let is_p2p = string_field(message, "chat_type").as_deref() == Some("p2p");

    // 官方口径：`content` 是 JSON **字符串**。已经是个对象也接住（两种真机形态都见过）。
    // "原样文本"只在解析失败时才用，所以这里只借不拷：大卡片事件不该在 3 秒 ACK
    // 预算内白做一份深拷贝 + 全量序列化。
    let raw_str = match message.get("content") {
        Some(Value::String(s)) => Some(s.as_str()),
        _ => None,
    };
    let parsed = match message.get("content") {
        Some(Value::String(s)) => serde_json::from_str::<Value>(s).ok(),
        Some(other) => Some(other.clone()),
        None => None,
    };

    let (text, attachments) = match parsed {
        Some(content) => map_content(
            &msg_type,
            &content,
            if msg_type == "post" {
                content.get("content_v2")
            } else {
                None
            },
        ),
        None => {
            let raw = raw_str.unwrap_or_default();
            warn!(
                "feishu: msg_type `{msg_type}` 的 content 不是合法 JSON（{} 字节），按原样文本投递",
                raw.len()
            );
            (raw.to_string(), Vec::new())
        }
    };

    let mut text = if msg_type == "text" {
        strip_at_placeholders(&text, &mention_keys(message))
    } else {
        text.trim().to_string()
    };
    if text.is_empty() && attachments.is_empty() {
        text = AT_ONLY_HINT.to_string();
    }

    Some(ChatMessage {
        text,
        sender: SenderInfo {
            user_id: open_id_of(event).unwrap_or_else(|| "unknown".to_string()),
            chat_id,
            chat_type: if is_p2p {
                ChatType::Private
            } else {
                ChatType::Group
            },
        },
        attachments,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use serde_json::json;

    use super::*;

    /// 造一条 `im.message.receive_v1` 事件载荷。字段名按官方事件体
    /// （`message.message_type`；`message.content` 是 JSON **字符串**；`mentions[]`）。
    ///
    /// `pub(crate)`：入站桥、媒体泵与适配器用例共用同一个事件夹具。
    pub(crate) fn message_event(content: Value) -> Value {
        json!({
            "schema": "2.0",
            "header": {
                "event_id": "evt-fixed-1",
                "event_type": "im.message.receive_v1",
                "create_time": "1700000000000",
                "app_id": "cli_test",
                "tenant_key": "17_test"
            },
            "event": {
                "sender": {
                    "sender_id": {"open_id": "ou_sender", "union_id": "on_sender", "user_id": null},
                    "sender_type": "user",
                    "tenant_key": "17_test"
                },
                "message": {
                    "message_id": "om_trigger_1",
                    "chat_id": "oc_chat",
                    "chat_type": "p2p",
                    "message_type": "text",
                    "content": content.to_string(),
                    "mentions": []
                }
            }
        })
    }

    /// 改写载荷里的若干字段，避免每个用例重抄一遍事件体。
    pub(crate) fn with(mut event: Value, edits: &[(&str, Value)]) -> Value {
        for (pointer, value) in edits {
            let slot = event
                .pointer_mut(pointer)
                .unwrap_or_else(|| panic!("坏测试指针 {pointer}"));
            *slot = value.clone();
        }
        event
    }

    // ------------------------------------------------------- 5: chat_id 与内容映射

    #[test]
    fn p2p_text_maps_to_user_open_id_chat_id() {
        let event = message_event(json!({"text": "帮我改 main.rs"}));
        let msg = build_chat_message(&event).expect("最小 p2p 文本事件必须映射出消息");
        assert_eq!(msg.sender.chat_id, "user:ou_sender");
        assert_eq!(msg.sender.user_id, "ou_sender");
        assert_eq!(msg.sender.chat_type, ChatType::Private);
        assert_eq!(msg.text, "帮我改 main.rs");
        assert!(msg.attachments.is_empty(), "文本消息不该造出附件");
        assert_eq!(chat_id_of(&event).as_deref(), Some("user:ou_sender"));
    }

    /// 群聊 → `"chat:{chat_id}"`。
    #[test]
    fn group_text_maps_to_chat_chat_id() {
        let event = with(
            message_event(json!({"text": "帮我改 main.rs"})),
            &[("/event/message/chat_type", json!("group"))],
        );
        let msg = build_chat_message(&event).expect("群聊事件必须映射出消息");
        assert_eq!(msg.sender.chat_id, "chat:oc_chat");
        assert_eq!(msg.sender.chat_type, ChatType::Group);
        assert_eq!(chat_id_of(&event).as_deref(), Some("chat:oc_chat"));
    }

    /// 话题群等未列在裁定 5 里的 `chat_type` 仍按会话 id 归组，不得掉消息。
    #[test]
    fn unknown_chat_type_falls_back_to_chat_id() {
        let event = with(
            message_event(json!({"text": "话题里的消息"})),
            &[("/event/message/chat_type", json!("topic_group"))],
        );
        assert_eq!(chat_id_of(&event).as_deref(), Some("chat:oc_chat"));
    }

    /// 缺 `open_id` 时**回落 `chat:{chat_id}`**（`chat_id_of` 注释写明这是选定口径）；
    /// 连 `chat_id` 也没有才返回 None。`user_id: null` 本身（没开"获取用户 user ID"
    /// 权限，vendored 层的 fixture 就是这个形态）不得影响映射。
    #[test]
    fn sender_id_user_id_null_is_tolerated() {
        let no_user_id = message_event(json!({"text": "无 user_id 也要收"}));
        let msg = build_chat_message(&no_user_id).expect("user_id 为 null 是常态，必须映射");
        assert_eq!(msg.sender.chat_id, "user:ou_sender");

        let no_open_id = with(
            message_event(json!({"text": "缺 open_id"})),
            &[("/event/sender/sender_id", json!({"union_id": "on_x"}))],
        );
        assert_eq!(
            chat_id_of(&no_open_id).as_deref(),
            Some("chat:oc_chat"),
            "p2p 缺 open_id → 用事件的 chat_id 兜底，不让消息静默消失"
        );

        let hopeless = with(
            message_event(json!({"text": "啥都没有"})),
            &[
                ("/event/sender/sender_id", json!(null)),
                ("/event/message/chat_id", json!(null)),
            ],
        );
        assert_eq!(chat_id_of(&hopeless), None, "两个 id 都缺才判为无法寻址");
        assert!(build_chat_message(&hopeless).is_none());
    }

    /// `@_user_N` 占位与 `mentions[].key` 的逐字出现都要剥掉，正文保留（裁定 7）。
    #[test]
    fn group_text_strips_at_placeholder_and_mentions() {
        let event = with(
            message_event(json!({"text": "@_user_1 帮我改 main.rs"})),
            &[
                ("/event/message/chat_type", json!("group")),
                (
                    "/event/message/mentions",
                    json!([{"key": "@_user_1", "id": {"open_id": "ou_bot"}, "name": "机器人"}]),
                ),
            ],
        );
        let msg = build_chat_message(&event).expect("群聊 @ 消息必须映射");
        assert!(
            !msg.text.contains("@_user_1"),
            "@ 占位必须剥掉: {:?}",
            msg.text
        );
        assert_eq!(msg.text, "帮我改 main.rs");
    }

    /// mentions 的 key 不是 `@_user_N` 形态时也要按逐字删除处理。
    #[test]
    fn mention_key_is_stripped_verbatim_even_when_not_placeholder_shaped() {
        let event = with(
            message_event(json!({"text": "@custom-key 看下这个"})),
            &[("/event/message/mentions", json!([{"key": "@custom-key"}]))],
        );
        let msg = build_chat_message(&event).expect("必须映射");
        assert_eq!(msg.text, "看下这个");
    }

    /// 整条消息只有一个 @：剥完为空。仍然产出一条消息，正文用常量提示（裁定 7）。
    #[test]
    fn at_only_message_still_produces_a_turn_with_a_hint() {
        let event = with(
            message_event(json!({"text": "@_user_1"})),
            &[("/event/message/mentions", json!([{"key": "@_user_1"}]))],
        );
        let msg = build_chat_message(&event).expect("只有 @ 也必须产出回合");
        assert_eq!(msg.text, AT_ONLY_HINT, "空正文的处置必须可预测");
        assert_eq!(msg.sender.chat_id, "user:ou_sender");
    }

    /// `post` 优先用 `content_v2` 里的 `md` 原文，表格竖线不得被破坏（裁定 6）。
    #[test]
    fn post_prefers_content_v2_md() {
        let md = "| 文件 | 状态 |\n| --- | --- |\n| main.rs | 已改 |";
        let raw = json!({
            "content": [[{"tag": "text", "text": "被降级过的文本"}]],
            "content_v2": [[{"tag": "md", "text": md}]]
        });
        let (text, attachments) = map_content("post", &raw, raw.get("content_v2"));
        assert_eq!(text, md, "content_v2 的 md 必须逐字胜出");
        assert!(text.contains("| --- | --- |"), "表格分隔行不得被改写");
        assert!(
            !text.contains("被降级过的文本"),
            "有 content_v2 时不应再拼 content: {text}"
        );
        assert!(attachments.is_empty(), "{attachments:?}");
    }

    /// 无 `content_v2` 才递归拼接：标题在前、`a` 写成 `文字(url)`、`code_block` 加围栏、
    /// `img` 节点变成 image 附件。
    #[test]
    fn post_without_content_v2_joins_recursively_and_carries_images() {
        let raw = json!({
            "title": "周报",
            "content": [
                [
                    {"tag": "text", "text": "看这里 "},
                    {"tag": "a", "text": "文档", "href": "https://x.example/doc"}
                ],
                [{"tag": "img", "image_key": "img_v2_pic"}],
                [{"tag": "code_block", "language": "RUST", "text": "fn main() {}"}]
            ]
        });
        let (text, attachments) = map_content("post", &raw, None);
        assert!(text.starts_with("周报"), "标题要留在正文前: {text}");
        assert!(text.contains("看这里"), "text 节点要进正文: {text}");
        assert!(
            text.contains("文档(https://x.example/doc)"),
            "a 节点要写成 文字(url): {text}"
        );
        assert!(
            text.contains("```rust") && text.contains("fn main() {}"),
            "code_block 要加围栏: {text}"
        );
        assert_eq!(
            attachments.len(),
            1,
            "img 节点必须变成附件: {attachments:?}"
        );
        assert_eq!(attachments[0].url, "img_v2_pic");
        assert!(
            attachments[0].content_type.starts_with("image/"),
            "{:?}",
            attachments[0]
        );
        assert!(
            attachments[0].local_path.is_none(),
            "映射阶段不碰磁盘（下载在泵里）"
        );
    }

    /// 映射阶段的 image：`url` 填 `image_key`（不是可 GET 的地址）、
    /// `content_type` 未知留 `image/*`（由下载响应头纠正）、`local_path: None`。
    #[test]
    fn image_event_carries_image_key_attachment() {
        let event = with(
            message_event(json!({"image_key": "img_v2_abc"})),
            &[("/event/message/message_type", json!("image"))],
        );
        let msg = build_chat_message(&event).expect("图片消息必须映射");
        assert_eq!(msg.attachments.len(), 1, "{msg:?}");
        let att = &msg.attachments[0];
        assert_eq!(att.url, "img_v2_abc", "url 填 image_key");
        assert!(
            !att.url.contains("://"),
            "url 是 key 而非可 GET 的地址：适配器不下达就必丢媒体: {}",
            att.url
        );
        assert_eq!(
            att.content_type, "image/*",
            "真机类型未知时留通配，由下载响应头纠正"
        );
        assert!(att.local_path.is_none());
        assert!(
            msg.text.contains("图片"),
            "正文要有可辨识的占位: {:?}",
            msg.text
        );
    }

    /// file：`file_key` 进 url、`file_name` 进 filename。
    #[test]
    fn file_event_carries_filename() {
        let event = with(
            message_event(json!({"file_key": "file_v2_x", "file_name": "需求说明.pdf"})),
            &[("/event/message/message_type", json!("file"))],
        );
        let msg = build_chat_message(&event).expect("文件消息必须映射");
        assert_eq!(msg.attachments.len(), 1);
        assert_eq!(msg.attachments[0].url, "file_v2_x");
        assert_eq!(
            msg.attachments[0].filename.as_deref(),
            Some("需求说明.pdf"),
            "文件名要带着，供落盘与档案注解"
        );
        assert!(msg.text.contains("需求说明.pdf"), "{:?}", msg.text);
    }

    /// media（视频）→ `content.file_key`。
    #[test]
    fn media_event_carries_file_key() {
        let (text, attachments) = map_content(
            "media",
            &json!({"file_key": "file_v2_clip", "image_key": "img_cover"}),
            None,
        );
        assert_eq!(attachments.len(), 1, "{attachments:?}");
        assert_eq!(attachments[0].url, "file_v2_clip");
        assert!(!text.is_empty());
    }

    /// 畸形 content（不是合法 JSON 字符串 / 已知类型但字段类型错）：
    /// 不 panic、不返回 None，退化为原样文本 + 无附件。
    #[test]
    fn malformed_content_does_not_panic() {
        let broken = with(
            message_event(json!({"text": "占位"})),
            &[("/event/message/content", json!("{\"text\": 未闭合"))],
        );
        let msg = build_chat_message(&broken).expect("畸形 content 也必须产出消息");
        assert!(
            msg.text.contains("未闭合"),
            "原样文本要留着: {:?}",
            msg.text
        );
        assert!(msg.attachments.is_empty());

        // 已知类型但字段类型错：不造附件，仍留可读正文。
        let (text, atts) = map_content("image", &json!({"image_key": 12345}), None);
        assert!(atts.is_empty(), "非字符串 key 不能当附件: {atts:?}");
        assert!(!text.is_empty(), "仍要留下可读正文: {text}");
    }

    /// 带语言层的 `post` 形态（`{"zh_cn":{"title","content","content_v2"}}`）也要认：
    /// 正文取语言层里的 `content_v2` 的 `md` 原文，`img` 节点只在 `content` 里出现时
    /// 仍要收成附件（真机的 `md` 把图片写成 `![img](image_key)`，扁平 `content` 才有
    /// `img` 节点，见 §6.2 r3）。
    #[test]
    fn post_with_locale_wrapper_is_unwrapped() {
        let raw = json!({
            "zh_cn": {
                "title": "周会",
                "content": [
                    [{"tag": "text", "text": "纪要在此"}],
                    [{"tag": "img", "image_key": "img_loc"}]
                ],
                "content_v2": [[{"tag": "md", "text": "| a | b |\n| --- | --- |"}]]
            }
        });
        let (text, attachments) = map_content("post", &raw, None);
        assert!(
            text.contains("| a | b |"),
            "语言层里的 content_v2 必须优先于 content: {text}"
        );
        assert!(text.contains("周会"), "标题也要留着: {text}");
        assert_eq!(
            attachments.len(),
            1,
            "只在 content 里的 img 节点也要收成附件: {attachments:?}"
        );
        assert_eq!(attachments[0].url, "img_loc");
    }

    /// 两轮扫描（v2 正文 + content 附件）撞到的同一个 key 只留一个附件，
    /// 否则同一个 `file_key` 会被下载两次。
    #[test]
    fn duplicate_resource_keys_across_post_scans_are_deduped() {
        let raw = json!({
            "content": [[{"tag": "img", "image_key": "img_same"}]],
            "content_v2": [
                [{"tag": "img", "image_key": "img_same"}],
                [{"tag": "md", "text": "正文"}]
            ]
        });
        let (text, attachments) = map_content("post", &raw, raw.get("content_v2"));
        assert_eq!(text, "正文", "{text}");
        assert_eq!(attachments.len(), 1, "同一 key 只留一条: {attachments:?}");
    }

    /// `@_user_` 后面没跟数字时不是占位形态，正文要原样留着（不能吞用户的字）。
    #[test]
    fn placeholder_without_digits_is_kept() {
        let event = with(
            message_event(json!({"text": "@_user_hello 在吗"})),
            &[("/event/message/mentions", json!([]))],
        );
        let msg = build_chat_message(&event).expect("必须映射");
        assert_eq!(msg.text, "@_user_hello 在吗");
    }

    /// 非 `im.message.receive_v1` 事件一律忽略（裁定 6）。
    #[test]
    fn non_message_event_type_returns_none() {
        let event = with(
            message_event(json!({"text": "不该被处理"})),
            &[("/header/event_type", json!("im.chat.member.bot.added_v1"))],
        );
        assert!(build_chat_message(&event).is_none());
    }

    /// 事件体用 `message_type`，REST 口径用 `msg_type`；两种都要认（不猜真机）。
    #[test]
    fn message_type_alias_is_accepted() {
        let mut event = message_event(json!({"image_key": "img_alias"}));
        // `with()` 只改已存在的键，这里要新增 `msg_type`，直接写对象。
        event["event"]["message"]["message_type"] = json!(null);
        event["event"]["message"]["msg_type"] = json!("image");
        let msg = build_chat_message(&event).expect("msg_type 形态也要映射");
        assert_eq!(msg.attachments.len(), 1, "{msg:?}");
        assert_eq!(msg.attachments[0].url, "img_alias");
    }
}
