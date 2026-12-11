//! `PlatformAdapter` 的飞书实现。入站面（设计 §6.1 / §6.2）：
//! 长连接事件 → 幂等判重（[`dedup`](crate::dedup)）→ 事件泵下载媒体（C11/C12）→
//! `PlatformEvent` 交给 `ChatbotManager`。
//!
//! Task 9 补上了**接线**：[`FeishuPlatformAdapter::connect`] 建适配器、取走并持续
//! 消费两条无界通道（事件泵 + 连接状态）、起 [`supervisor_loop`] 重启循环，并按 C1
//! 在启动时 `warn!` 一次单实例告警。出站仍是 Task 10。
//!
//! 两条硬约束塑造了这个文件的形状：
//!
//! 1. **C2 的 3 秒 ACK 窗口**：`Handler::on_event` 是同步 fn，ACK 在它返回之后才发。
//!    所以它体内只做「判重 + 纯函数映射 + 通道投递」：绝不 `await`、绝不 panic。
//!    媒体下载（要发 HTTP、要写盘）落在事件泵
//!    [`FeishuPlatformAdapter::run_inbound_pump`]。投递通道是**无界**的：`Handler`
//!    返回 `()` 没有失败通路，而 vendored 层在 handler 返回后**无条件**回
//!    `{"code":200}` —— 有界队列满即丢 = 已 ACK = 永久丢消息。
//! 2. **`Handler` 挂在 [`InboundBridge`] 上，不挂在适配器上**：`Client::run(&self,
//!    handler: &H, ..)` 把 `&H` 借给整个会话循环，挂在适配器上会与适配器自身的
//!    可变方法形成借用冲突（前序任务核实过的边界）。
//!
//! 出站（`send_message` / `edit_message` / 两个节流面 / 上传）是 Task 10；在那之前
//! 这两个方法是**返回 `Err` 的显式 stub**，不是 `todo!()`——误调用要看得见错误，
//! 不能把宿主进程打崩。`upload_file` / `send_media_message` 用 trait 默认实现。
//!
//! 秘密卫生（Task 4/5 立的规矩）：远端响应体只经 [`remote_preview`]（掩蔽 + 截断）
//! 进入错误串与日志，并且读取前先设上限（[`read_capped`]）。本模块不打印 token、
//! 不打印 `app_secret`、不回显原始 body。

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use robit_agent::error::{AgentError, Result};
use robit_chatbot::adapter::{
    ChatMessage, ChatType, MediaAttachment, PlatformAdapter, PlatformCaps, PlatformEvent,
    SendResult, SenderInfo,
};
use robit_chatbot::throttle::SendLimiter;
use serde_json::Value;
use tokio::sync::{mpsc, Mutex};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, warn};

use crate::config::FeishuConfig;
use crate::dedup::{event_key, now_ms, SeenEvents, DEDUP_CAP, DEDUP_WINDOW};
use crate::feishu_ws::{Client, Config as WsConfig, Error as WsError, Event, Handler, State};
use crate::protocol::{classify_reject, message_resource_url, Reject};
use crate::token::TokenCache;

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
/// 错误串里允许出现的响应体摘要长度上限（与 `token.rs` 同一套纪律）。
const PREVIEW_CAP: usize = 160;
/// 读错误 body 的字节上限：先钉死尺寸，远端不能用大 body 顶爆内存。
const BODY_READ_CAP: usize = 512;
/// Task 10 落地前出站的统一回绝文案（含 "Task 10"，日志里一眼可辨是没接线的桩）。
const OUTBOUND_STUB: &str = "feishu outbound is not implemented in this build: \
                             send_message / edit_message are implemented in Task 10 \
                             (docs/robit-rfc-feishu-bot-design.md §6.3)";

/// 出站一条消息的形态：Task 10 的 `edit_message` 据此选 `PATCH`（卡片）还是 `PUT`
/// （文本/富文本，受 20 次上限，C7）。本任务只建类型与登记表。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // constructed by Task 10
pub(crate) enum OutboundKind {
    /// `msg_type = interactive` 卡片。
    Card,
    /// `msg_type = text` / `post`。
    Text,
}

// ===========================================================================
// 入站映射（纯函数，无 IO）
// ===========================================================================

/// 事件类型（`/header/event_type`）；非字符串/空串 → `None`。
fn event_type_of(event: &Value) -> Option<&str> {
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

// ===========================================================================
// 长连接 → 事件泵 的桥（`Handler` 的实现处）
// ===========================================================================

/// 桥 → 事件泵的一帧：投出去的 `PlatformEvent` + 这条消息自己的 `message_id`。
///
/// **偏离裁定 2 的字段形状之处**（那里写的是 `tx: UnboundedSender<PlatformEvent>`）：
/// 媒体下载端点是 `/im/v1/messages/{message_id}/resources/{file_key}`（C11/C12），
/// 必须 `message_id` 与 `file_key` **成对**，而 `PlatformEvent::Message` 里没有任何
/// 地方能带上 message_id（`ChatMessage` 是基座公共类型，本任务不许改它）。
/// 用"chat_id → 最近一条 message_id"兜则会在同会话连着两条带媒体消息时拿错 id
/// （撞 `234003`，媒体白丢）。所以让 id 与事件同帧投递；除多包一层外，
/// 桥的其余形状（`tx` / `seen` / `state_tx` 三个字段、Handler 不挂在适配器上）不变。
pub(crate) struct InboundFrame {
    pub(crate) message_id: Option<String>,
    pub(crate) event: PlatformEvent,
}

/// 挂在 `Client::run` 上的入站桥：判重 + 映射 + 投递。全程同步，不 await、不 panic。
pub(crate) struct InboundBridge {
    tx: mpsc::UnboundedSender<InboundFrame>,
    seen: Arc<StdMutex<SeenEvents>>,
    state_tx: mpsc::UnboundedSender<State>,
}

impl InboundBridge {
    pub(crate) fn new(
        tx: mpsc::UnboundedSender<InboundFrame>,
        seen: Arc<StdMutex<SeenEvents>>,
        state_tx: mpsc::UnboundedSender<State>,
    ) -> Self {
        Self { tx, seen, state_tx }
    }

    /// 这条事件是不是重投？拿不到锁（被占 / 中毒）一律按"未见过"放行——宁重不丢。
    /// 键由调用方算好传进来，`on_event` 的丢弃日志要复用同一个 id 做归因。
    fn is_duplicate(&self, key: Option<&str>) -> bool {
        let Some(key) = key else {
            // 没有幂等键：不去重，直接放行。
            return false;
        };
        match self.seen.try_lock() {
            Ok(mut seen) => seen.seen(key, now_ms()),
            Err(_) => {
                warn!("feishu: 去重窗口锁不可用（被占或中毒），按未见过放行（可能出现重复回合）");
                false
            }
        }
    }
}

impl Handler for InboundBridge {
    /// 顺序固定（裁定 3）：`event_key` → 判重 → `build_chat_message` → 投递。
    fn on_event(&self, event: Event) {
        let key = event_key(&event.payload);
        if self.is_duplicate(key.as_deref()) {
            // 带上 event_id：真机排"这条消息为什么没反应"时，这是唯一的归因线索。
            debug!(
                "feishu: 丢弃重投事件 event_id={}（C2 至少一次投递）",
                key.unwrap_or_default()
            );
            return;
        }
        let Some(message) = build_chat_message(&event.payload) else {
            debug!(
                "feishu: 忽略事件 type={}",
                event_type_of(&event.payload).unwrap_or("<无事件类型>")
            );
            return;
        };
        let message_id = message_id_of(&event.payload);
        if self
            .tx
            .send(InboundFrame {
                message_id,
                event: PlatformEvent::Message(message),
            })
            .is_err()
        {
            warn!("feishu: 事件泵已退出，这条消息无人处理（连接层照样回 ACK，飞书不会重投）");
        }
    }

    fn on_state(&self, state: State) {
        // 只做通道投递：Task 9 的 `observe_states` 把它取干并落日志（外加"连上过"的清零
        // 信号）。事件通道上的 `PlatformEvent::Disconnected` **只**由 supervisor 在永久
        // 错误时投——照状态投事件会让基座在每次网络抖动时拆掉全部会话（Task 10 加出站时
        // 别顺着这条注释往这里补事件）。
        let _ = self.state_tx.send(state);
    }
}

/// 事件里那条消息的 `message_id`（媒体下载与 reply 都要它）。
fn message_id_of(event: &Value) -> Option<String> {
    event
        .pointer("/event/message/message_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

// ===========================================================================
// 适配器
// ===========================================================================

/// 飞书平台适配器（本任务只装入站面）。
pub struct FeishuPlatformAdapter {
    pub(crate) config: FeishuConfig,
    pub(crate) http: reqwest::Client,
    pub(crate) tokens: Arc<TokenCache>,
    /// 事件泵 → manager（`recv_event` 取）。
    pub(crate) tx: mpsc::UnboundedSender<PlatformEvent>,
    rx: Mutex<mpsc::UnboundedReceiver<PlatformEvent>>,
    /// 桥 → 事件泵（无界，理由见模块头）。由 [`Self::take_pump_receiver`] 交给泵。
    pump_rx: StdMutex<Option<mpsc::UnboundedReceiver<InboundFrame>>>,
    /// 连接状态流，Task 9 的 supervisor 用 [`Self::take_state_receiver`] 取走。
    state_rx: StdMutex<Option<mpsc::UnboundedReceiver<State>>>,
    bridge: Arc<InboundBridge>,
    #[allow(dead_code)] // 与桥共享同一张去重表，留句柄便于诊断
    seen: Arc<StdMutex<SeenEvents>>,
    /// chat_id → 最近一条触发消息的 message_id（Task 10 的 reply 引用与排障用）。
    last_inbound_msg: Mutex<HashMap<String, String>>,
    #[allow(dead_code)] // Task 10：per-message 卡片编辑节拍（C7/C8 单卡片 5 QPS）
    edit_beat: Mutex<HashMap<String, u64>>,
    #[allow(dead_code)] // Task 10：per-chat 出站令牌桶（C8 同一用户/群组 5 QPS）
    send_limiters: Mutex<HashMap<String, Arc<SendLimiter>>>,
    #[allow(dead_code)] // Task 10：msg_id → 形态，决定 PATCH / PUT
    msg_kind: Mutex<HashMap<String, OutboundKind>>,
    shutdown: CancellationToken,
    /// supervisor / 状态消费者共用的两根信号线（连上后清零退避 + 致命放弃）。
    links: LinkSignals,
    /// 入站媒体落盘目录（= manager 的 `{working_dir}/media`，见 §6.2 / C11）。
    media_dir: PathBuf,
    /// 单次媒体下载上限（`[app.context] max_media_bytes`，缺省 20MB）。
    max_media_bytes: u64,
}

impl FeishuPlatformAdapter {
    /// 组装入站面。Task 9 的 `connect()` 用它，然后
    /// `take_pump_receiver` + [`Self::run_inbound_pump`] 起泵、
    /// `take_state_receiver` 把状态流交给 supervisor。
    ///
    /// `media_dir` **必须**等于 `ChatbotManager` 的 `working_dir.join("media")`
    /// （`robit-chatbot/src/manager.rs:494`），否则 `[app.bot.media]` 的保留策略
    /// 清不到我们写下的文件。
    pub(crate) fn new(
        config: FeishuConfig,
        media_dir: PathBuf,
        max_media_bytes: u64,
        shutdown: CancellationToken,
    ) -> Arc<Self> {
        // 媒体下载要的是"读空闲超时"而不是总超时（慢速网络下 20MB 合法地会跑很久，
        // 总超时会误杀正常下载；卡死的特征是读空闲），与 robit-agent/media.rs 同口径。
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(90))
            .pool_idle_timeout(Duration::from_secs(15))
            .tcp_keepalive(Duration::from_secs(30))
            .build()
            .unwrap_or_else(|e| {
                warn!("feishu: 无法装配带超时的 HTTP 客户端（{e}），退回默认客户端");
                reqwest::Client::new()
            });
        Self::with_http(config, http, media_dir, max_media_bytes, shutdown)
    }

    pub(crate) fn with_http(
        config: FeishuConfig,
        http: reqwest::Client,
        media_dir: PathBuf,
        max_media_bytes: u64,
        shutdown: CancellationToken,
    ) -> Arc<Self> {
        let tokens = Arc::new(TokenCache::new(
            http.clone(),
            config.domain.clone(),
            config.app_id.clone(),
            config.app_secret.clone(),
        ));
        let (tx, rx) = mpsc::unbounded_channel();
        let (bridge_tx, pump_rx) = mpsc::unbounded_channel();
        let (state_tx, state_rx) = mpsc::unbounded_channel();
        let seen = Arc::new(StdMutex::new(SeenEvents::new(DEDUP_WINDOW, DEDUP_CAP)));
        let bridge = Arc::new(InboundBridge::new(bridge_tx, Arc::clone(&seen), state_tx));

        Arc::new(Self {
            config,
            http,
            tokens,
            tx,
            rx: Mutex::new(rx),
            pump_rx: StdMutex::new(Some(pump_rx)),
            state_rx: StdMutex::new(Some(state_rx)),
            bridge,
            seen,
            last_inbound_msg: Mutex::new(HashMap::new()),
            edit_beat: Mutex::new(HashMap::new()),
            send_limiters: Mutex::new(HashMap::new()),
            msg_kind: Mutex::new(HashMap::new()),
            shutdown,
            links: LinkSignals::default(),
            media_dir,
            max_media_bytes,
        })
    }

    /// 交给 `Client::run` 的处理器。`Client::run(&self, handler: &H, ..)` 把 `&H`
    /// 借给整个会话循环，所以处理器挂在 [`InboundBridge`] 上、由 supervisor 持有。
    pub(crate) fn bridge(&self) -> Arc<InboundBridge> {
        Arc::clone(&self.bridge)
    }

    /// 取走桥→泵的事件泵通道。**必须**有人跑 [`Self::run_inbound_pump`]，
    /// 否则入站事件永远到不了 manager（[`Self::spawn_channels`] 用 `expect` 钉住这条）。
    pub(crate) fn take_pump_receiver(&self) -> Option<mpsc::UnboundedReceiver<InboundFrame>> {
        self.pump_rx.lock().ok()?.take()
    }

    /// 取走连接状态流，交给 [`observe_states`] 消费（`on_state` 忽略投递失败，
    /// 没人取就是一条静默无界增长的第二通道）。
    pub(crate) fn take_state_receiver(&self) -> Option<mpsc::UnboundedReceiver<State>> {
        self.state_rx.lock().ok()?.take()
    }

    /// 事件泵：从桥上取帧，**在这里**下载入站媒体（C11/C12），再交给 manager。
    ///
    /// 媒体下载在泵里而不是 `on_event` 里，是因为 `on_event` 是同步 fn 且坐在 C2 的
    /// 3 秒 ACK 路径上。泵串行处理，因此同一会话的回合顺序不变。
    pub(crate) async fn run_inbound_pump(
        self: Arc<Self>,
        mut frames: mpsc::UnboundedReceiver<InboundFrame>,
    ) {
        loop {
            let frame = tokio::select! {
                biased;
                maybe = frames.recv() => maybe,
                _ = self.shutdown.cancelled() => None,
            };
            let Some(InboundFrame { message_id, event }) = frame else {
                break;
            };
            let event = match event {
                PlatformEvent::Message(mut message) => {
                    self.record_inbound(&message.sender.chat_id, message_id.as_deref())
                        .await;
                    self.attach_media(&mut message, message_id.as_deref()).await;
                    PlatformEvent::Message(message)
                }
                other => other,
            };
            if self.tx.send(event).is_err() {
                break; // manager 已退出
            }
        }
    }

    /// 登记 chat_id → 最近一条触发消息的 message_id（Task 10 的 reply 引用与排障用）。
    /// 媒体下载不用它——`message_id` 与事件同帧投递（见 [`InboundFrame`]），
    /// 所以同会话连着两条带媒体消息也各自配对自己的 id。
    async fn record_inbound(&self, chat_id: &str, message_id: Option<&str>) {
        let Some(message_id) = message_id else {
            return;
        };
        self.last_inbound_msg
            .lock()
            .await
            .insert(chat_id.to_string(), message_id.to_string());
    }

    /// 给这条消息的附件补上 `local_path`。
    ///
    /// 下载失败的附件被**丢弃**：留着也没用——它的 `url` 只是个资源 key，
    /// manager 的通用下载会把 key 当 URL 再失败一次（`manager.rs:504-533`），
    /// 而正文里的 `[图片]` 占位已经把"这里本来有媒体"说清楚了。
    async fn attach_media(&self, message: &mut ChatMessage, message_id: Option<&str>) {
        if message.attachments.is_empty() {
            return;
        }
        let Some(message_id) = message_id else {
            warn!(
                "feishu: 事件里没有 message_id，{} 个入站附件无法下载，已丢弃",
                message.attachments.len()
            );
            message.attachments.clear();
            return;
        };

        let mut kept = Vec::with_capacity(message.attachments.len());
        for (index, att) in std::mem::take(&mut message.attachments)
            .into_iter()
            .enumerate()
        {
            match self.save_inbound_media(message_id, &att, index).await {
                Ok(done) => kept.push(done),
                Err(e) => warn!(
                    "feishu: 入站媒体下载失败 message_id={} file_key={}: {e}",
                    message_id, att.url
                ),
            }
        }
        message.attachments = kept;
    }

    /// 最近一条触发消息的 message_id（Task 10 的 reply 目标）。
    #[allow(dead_code)] // read by Task 10
    pub(crate) async fn reply_msg_id(&self, chat_id: &str) -> Option<String> {
        let ids = self.last_inbound_msg.lock().await;
        ids.get(chat_id).cloned()
    }

    /// `GET /open-apis/im/v1/messages/{message_id}/resources/{file_key}?type=image|file`
    /// （C11/C12）：带 `Authorization: Bearer <裸 token>`（`TokenCache::bearer` 返回裸值，
    /// 头由我们拼）；成功响应是**二进制流**不是 JSON，`content_type` 取响应头；
    /// 流式累加字节，超 `max_media_bytes` 拒收并**不留半截文件**；文件名过
    /// [`sanitize_filename`]。填上 `local_path` 后 manager 会跳过它的通用下载。
    ///
    /// `type=image` 不支持 Range，上传侧 30MB 上限（C12）也决定了这里无需分片。
    pub(crate) async fn save_inbound_media(
        &self,
        message_id: &str,
        att: &MediaAttachment,
        index: usize,
    ) -> Result<MediaAttachment> {
        if att.url.is_empty() {
            return Err(internal("feishu: 附件没有资源 key，无法下载".to_string()));
        }
        // `type` 是必填 query（C12）：image 用 image，file / 视频用 file。
        let kind = if att.content_type.starts_with("image/") {
            "image"
        } else {
            "file"
        };
        let url = message_resource_url(&self.config.domain, message_id, &att.url, kind);
        let token = self.tokens.bearer().await?;
        let mut response = self
            .http
            .get(&url)
            // TokenCache 给的是裸 token，这里自己拼方案名。
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .map_err(|e| internal(format!("feishu resource download request failed: {e}")))?;

        let status = response.status();
        let declared = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        // 成功是二进制流；非 2xx，或 200 配 JSON（`= {"code":!=0,...}` 的拒绝形态）
        // 都是失败。飞书在 HTTP 200 里也回错误体，所以两个条件都要看。
        if !status.is_success()
            || declared
                .as_deref()
                .is_some_and(|c| c.starts_with("application/json"))
        {
            let body = read_capped(&mut response).await;
            let code = serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|v| v.get("code").and_then(Value::as_i64))
                .unwrap_or(0);
            let family = match classify_reject(code, status.as_u16(), None) {
                Reject::RateLimited { .. } => "rate-limited",
                Reject::TokenInvalid => "token-invalid",
                Reject::NotWritable(_) => "not-writable",
                Reject::Permanent(_) => "permanent",
                Reject::Unknown => "unknown",
            };
            return Err(internal(format!(
                "feishu resource download refused: HTTP {} code {code} family {family} body {}",
                status.as_u16(),
                remote_preview(&body)
            )));
        }

        // Content-Length 预检（有头就早退），随后流式累加再兜一层（远端可以撒谎/无头）。
        self.check_advertised_length(&response)?;
        let content_type = declared.unwrap_or_else(|| att.content_type.clone());
        let base = att
            .filename
            .clone()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| att.url.clone());
        let base = sanitize_filename(&base);
        // 已经有扩展名就不再补（远端文件名通常带着），否则按响应的 MIME 补一个。
        let ext = if std::path::Path::new(&base).extension().is_some() {
            String::new()
        } else {
            extension_for(&content_type)
        };
        let name = format!("fs-{}-{index}-{base}{ext}", now_ms());
        let dest = self.media_dir.join(&name);

        use tokio::io::AsyncWriteExt;
        tokio::fs::create_dir_all(&self.media_dir)
            .await
            .map_err(|e| internal(format!("feishu: 建媒体目录失败: {e}")))?;
        let mut file = tokio::fs::File::create(&dest)
            .await
            .map_err(|e| internal(format!("feishu: 建媒体文件失败: {e}")))?;
        let mut total: u64 = 0;
        let streamed: Result<()> = async {
            loop {
                let chunk = response
                    .chunk()
                    .await
                    .map_err(|e| internal(format!("feishu: 读媒体流失败: {e}")))?;
                let Some(chunk) = chunk else { break };
                total += chunk.len() as u64;
                if self.exceeds_limit(total) {
                    return Err(internal(self.over_limit_message()));
                }
                file.write_all(&chunk)
                    .await
                    .map_err(|e| internal(format!("feishu: 写媒体失败: {e}")))?;
            }
            file.flush()
                .await
                .map_err(|e| internal(format!("feishu: 写媒体失败: {e}")))?;
            Ok(())
        }
        .await;
        if let Err(e) = streamed {
            drop(file);
            let _ = tokio::fs::remove_file(&dest).await;
            return Err(e);
        }
        drop(file);
        if total == 0 {
            let _ = tokio::fs::remove_file(&dest).await;
            return Err(internal("feishu: 媒体响应是空 body，已拒收".to_string()));
        }

        Ok(MediaAttachment {
            content_type,
            url: att.url.clone(),
            filename: Some(name),
            size: Some(total),
            width: att.width,
            height: att.height,
            local_path: Some(dest),
        })
    }

    fn exceeds_limit(&self, total: u64) -> bool {
        self.max_media_bytes > 0 && total > self.max_media_bytes
    }

    fn over_limit_message(&self) -> String {
        format!(
            "feishu: 媒体超过单次下载上限 {} 字节，已拒收",
            self.max_media_bytes
        )
    }

    fn check_advertised_length(&self, response: &reqwest::Response) -> Result<()> {
        if self.max_media_bytes == 0 {
            return Ok(());
        }
        match response.content_length() {
            Some(len) if len > self.max_media_bytes => Err(internal(self.over_limit_message())),
            _ => Ok(()),
        }
    }
}

/// 测试期的构造入口（Task 9 之前不接真飞书）。
#[cfg(test)]
impl FeishuPlatformAdapter {
    /// 只测入站映射 / 出站 stub：不碰磁盘，媒体目录指向临时位置。
    pub(crate) fn for_test(config: FeishuConfig) -> Arc<Self> {
        Self::new(
            config,
            std::env::temp_dir().join("robit-feishu-t8-unused"),
            robit_agent::context::DEFAULT_MAX_MEDIA_BYTES,
            CancellationToken::new(),
        )
    }

    /// 带媒体目录与字节上限的构造（wiremock 假飞书注入 `config.domain`）。
    pub(crate) fn for_test_media(
        config: FeishuConfig,
        media_dir: PathBuf,
        max_media_bytes: u64,
    ) -> Arc<Self> {
        Self::new(config, media_dir, max_media_bytes, CancellationToken::new())
    }
}

// ===========================================================================
// 接线：`connect()`、两条通道的消费任务、长连接 supervisor（设计 §6.1 / §6.2）
// ===========================================================================

/// 一次长连接尝试的结果：`Client::run` 的原样返回。抽成别名是为了让
/// [`supervisor_loop`] 的四条出口（正常收尾 / 重连预算试尽 / 永久拒绝 / 瞬时重试）能在
/// **不连真飞书**的情况下被注入测试驱动。
type RunOutcome = std::result::Result<(), WsError>;

/// supervisor 与状态消费者之间的两根共享信号线（随 [`FeishuPlatformAdapter::connect`]
/// 建好，两边各拿一份 `Arc`）。
///
/// - `connected`：[`observe_states`] 见过一条 `State::Connected` 就置位，supervisor 在
///   下一次可重试失败前取走它并把退避计数清零。supervisor 自己**看不见**"连上了"——
///   `Client::run` 只在整段连接结束时才返回，唯一看得见连接建立的就是状态通道。
/// - `fatal`：supervisor 因永久错误放弃时置位。`PlatformEvent::Disconnected` 会让
///   `manager.run` 以 `Ok(())` 收尾（`robit-chatbot/src/manager.rs:360-362`），宿主
///   光看返回值分不出"Ctrl+C 优雅停止"和"永久离线"，只能靠这根线把退出码变成非 0。
#[derive(Clone, Default)]
pub(crate) struct LinkSignals {
    connected: Arc<AtomicBool>,
    fatal: Arc<AtomicBool>,
}

impl LinkSignals {
    /// 状态消费者见过一次连接建立。
    fn mark_connected(&self) {
        self.connected.store(true, Ordering::SeqCst);
    }

    /// 取走"连上过"这件事（取完即清），supervisor 据此把退避计数归零。
    fn take_connected(&self) -> bool {
        self.connected.swap(false, Ordering::SeqCst)
    }

    /// supervisor 因永久错误放弃。
    fn mark_fatal(&self) {
        self.fatal.store(true, Ordering::SeqCst);
    }

    fn is_fatal(&self) -> bool {
        self.fatal.load(Ordering::SeqCst)
    }
}

/// 指数退避：2s、4s、8s、16s、32s，之后钉在 60s。
///
/// 起点比 robit-qq（1s/封顶 30s）高一档：飞书长连接的 `ReconnectCount` 由服务端下发
/// （`ClientConfig`，-1 = 无限），本地这一层只管"整次 `Client::run` 返回了"之后的重启
/// 节拍，太密只会把一个已经恢复的平台再打一遍。
fn reconnect_backoff(failures: u32) -> Duration {
    let secs = 2u64 << failures.saturating_sub(1).min(5);
    Duration::from_secs(secs.min(60))
}

/// 睡 `dur`；`shutdown` 取消则提前返回 `true`（调用方据此退出，不再重连）。
async fn sleep_or_shutdown(dur: Duration, shutdown: &CancellationToken) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(dur) => false,
        _ = shutdown.cancelled() => true,
    }
}

/// 长连接重启循环。`run_once` 每轮造一次 `Client::run`（真值由 [`Self::connect`] 注入）。
///
/// 四条出口（前三条照 robit-qq 的 `supervisor_loop` 语义，platform.rs:638-728；
/// `Unreachable` 那条是本 crate 特有的，理由见臂上注释）：
/// - `Ok(_)` → `Client::run` 只因关停 future 完成而返回 `Ok`，正常收尾，**不**投事件；
/// - `Unreachable(n)` → **按可重试处理**，退避后重开一轮（见臂上注释）；
/// - 其余永久错误（`Error::is_permanent()`：凭据错 / 无权限 / 连接数超限 / TLS 装配失败）→
///   `error!` 一次 + 投 `PlatformEvent::Disconnected` + 置致命标志 + `shutdown.cancel()` +
///   **不再重试**（重试是纯浪费，飞书只会继续拒）；
/// - 瞬时错误 → `reconnect_backoff` 退避后重来，退避期间 `select!` 上 `shutdown`。
///
/// 两条可重试出口共用 [`retry_with_backoff`]：连上过就把 `failures` 清零，退避从 2s 重起。
async fn supervisor_loop<F, Fut>(
    events: mpsc::UnboundedSender<PlatformEvent>,
    mut run_once: F,
    shutdown: CancellationToken,
    links: LinkSignals,
) where
    F: FnMut() -> Fut,
    Fut: Future<Output = RunOutcome>,
{
    let mut failures: u32 = 0;
    loop {
        // `biased` 让"这一轮连接结束"优先于关停信号被看见：同一 tick 两者都ready时，
        // 我们更想先按 run 的结果分类（永久错误要留下那条 error 日志）。
        let outcome = tokio::select! {
            biased;
            result = run_once() => result,
            _ = shutdown.cancelled() => {
                debug!("feishu: supervisor 收到关停信号");
                return;
            }
        };
        match outcome {
            Ok(()) => {
                debug!("feishu: 长连接已随关停退出");
                return;
            }
            // `Unreachable` 必须排在永久守卫**之前**（设计 §6.2 r9 裁定）：vendored 层把它计入
            // `is_permanent()`（`feishu_ws/error.rs:29`），但它的真实语义只是"按服务端
            // 下发的 `ReconnectCount` 试尽"（`feishu_ws/client.rs:214-219`），不是凭据/
            // 授权被拒。放它重开一轮而不是放弃：每轮重新进 `client.run` 时
            // `keep_connected` 从 `Settings::default()`、`failures = 0` 重新开始
            // （`feishu_ws/client.rs:204-208`），等于把整轮服务端重连预算重置——
            // 这正是长断网（> ReconnectCount × ReconnectInterval）恢复后要的行为。
            // 一刀切按永久处理的后果：断网半小时后平台恢复，本进程早已 `return` 并投了
            // `Disconnected`，永久离线只能靠 systemd 拉起。
            Err(err @ WsError::Unreachable(_)) => {
                if retry_with_backoff(&mut failures, &links, "服务端重连预算试尽", &err, &shutdown)
                    .await
                {
                    debug!("feishu: supervisor 在退避中收到关停信号");
                    return;
                }
            }
            Err(err) if err.is_permanent() => {
                error!(
                    "feishu: 长连接被拒绝且不再重连（检查 app_id/app_secret 与连接数上限）: {err}"
                );
                if events.send(PlatformEvent::Disconnected).is_err() {
                    debug!("feishu: manager 已退出，Disconnected 无人接收");
                }
                // 致命路径自己收尾：置标志（宿主据此以非 0 退出码结束，见
                // [`FeishuPlatformAdapter::supervisor_fatal`]），再 cancel，让泵与状态
                // 消费者走各自的退出腿，而不是靠 `main.rs` 那 200ms 之后的 runtime drop。
                links.mark_fatal();
                shutdown.cancel();
                return;
            }
            Err(err) => {
                if retry_with_backoff(&mut failures, &links, "瞬时错误", &err, &shutdown).await
                {
                    debug!("feishu: supervisor 在退避中收到关停信号");
                    return;
                }
            }
        }
    }
}

/// 一次"还能再来一轮"的失败的共同收尾：连上过就把 `failures` 清零，再按档位退避。
/// 返回 `true` 表示退避期间收到关停信号，调用方据此退出。
///
/// 清零是必须的：`Unreachable` 放宽成可重试之后，长期运行里每次抖动都会往上顶档位，
/// 不清零就每次都要等满 60s 封顶。supervisor 自己看不见"连上了"——`Client::run` 只在
/// 整段连接结束时才返回——所以由状态消费者置位（[`observe_states`] 的
/// `State::Connected` 分支），这里 `swap` 取走。
async fn retry_with_backoff(
    failures: &mut u32,
    links: &LinkSignals,
    reason: &str,
    err: &WsError,
    shutdown: &CancellationToken,
) -> bool {
    if links.take_connected() {
        *failures = 0;
    }
    *failures = failures.saturating_add(1);
    let n = *failures;
    let backoff = reconnect_backoff(n);
    warn!("feishu: 长连接第 {n} 次以{reason}结束，{backoff:?} 后重连: {err}");
    sleep_or_shutdown(backoff, shutdown).await
}

/// 状态通道的消费者：把 `on_state` 投出的连接状态**取干**并落日志。
///
/// 为什么必须有它：`InboundBridge::on_state` 是 `let _ = send(state)`（`Handler` 同步
/// 且无失败通路），没人取就是一条**静默无界增长**的第二通道——它不会报错，只会吃掉内存。
///
/// 这里**故意不**投 `PlatformEvent::Disconnected`：vendored 层每次掉线（含它自己会重连的
/// 瞬时掉线）都会投一条 `State::Disconnected(reason)`，照搬过去会让基座在每次网络抖动时
/// 拆掉会话。事件通道上的 `Disconnected` 只由 [`supervisor_loop`] 在永久错误时投。
///
/// 这里**只做两件对基座无害的事**：取干通道（否则无界增长）+ 把 `State::Connected`
/// 记到 `LinkSignals.connected` 上，供 supervisor 清零退避。连接状态本身不进事件通道。
/// 返回观察到的条数，只为让"确实在消费"这件事可断言（`connect()` 里丢弃）。
async fn observe_states(
    mut states: mpsc::UnboundedReceiver<State>,
    shutdown: CancellationToken,
    links: LinkSignals,
) -> usize {
    let mut observed = 0usize;
    loop {
        let next = tokio::select! {
            biased;
            maybe = states.recv() => maybe,
            // 关停时把缓冲里剩下的取干净再退，别把已投递的状态无声丢掉。
            _ = shutdown.cancelled() => states.try_recv().ok(),
        };
        let Some(state) = next else { break };
        observed += 1;
        match state {
            State::Connecting => debug!("feishu: 长连接状态 → Connecting"),
            State::Connected => {
                links.mark_connected();
                debug!("feishu: 长连接状态 → Connected");
            }
            State::Disconnected(reason) => {
                warn!("feishu: 长连接状态 → Disconnected: {reason}")
            }
        }
    }
    debug!("feishu: 状态通道消费结束，共 {observed} 条");
    observed
}

impl FeishuPlatformAdapter {
    /// 接上入站面：建适配器、**取走并消费两条通道**、起长连接 supervisor。
    ///
    /// - `media_dir` 固定 `working_dir.join("media")`，与 `ChatbotManager` 同一个目录
    ///   （`robit-chatbot/src/manager.rs:494`），否则 `[app.bot.media]` 的保留策略扫不到；
    /// - `max_media_bytes` 由调用方从 `[app.context]` 取（缺省 `DEFAULT_MAX_MEDIA_BYTES`），
    ///   这里不再定第二套缺省；
    /// - 启动时 `warn!` 一次 C1 单实例告警——`DirectoryLock` 只锁同一 workdir，
    ///   锁不住跨目录的并行部署，而飞书长连接是集群模式（不广播），只有其一收到事件。
    ///
    /// 日志里不出现 `app_secret`，也不 Debug 整份配置（`FeishuBotConfig` 的 derive Debug
    /// 会吐出原值；`FeishuConfig` 已遮蔽，但 `RobitConfig` 没有）。
    pub async fn connect(
        config: FeishuConfig,
        working_dir: PathBuf,
        max_media_bytes: u64,
        shutdown: CancellationToken,
    ) -> Result<Arc<Self>> {
        let app_id = config.app_id.clone();
        let domain = config.domain.clone();
        let adapter = Self::new(
            config,
            working_dir.join("media"),
            max_media_bytes,
            shutdown.clone(),
        );

        // 先装配客户端再 spawn：`Client::new` 失败时（TLS/HTTP 客户端建不起来）不该
        // 已经留下了两个跑在后台的任务。
        // 密钥只在交给 vendored 层的这一行被读出来，不进任何日志或错误串。
        let ws =
            WsConfig::new(app_id.clone(), adapter.config.app_secret.clone()).domain(domain.clone());
        let client = Arc::new(Client::new(ws).map_err(|e| {
            internal(format!(
                "feishu: 长连接客户端装配失败（TLS/HTTP 客户端）: {e}"
            ))
        })?);

        warn!(
            "feishu: 正在接管 app_id={app_id} 的事件长连接（domain={domain}）——同一 app_id 的多个实例里\
             只有其一收到事件（长连接为集群模式，不广播），且 DirectoryLock 只锁同一工作目录，\
             跨目录并行部署不会被拦住"
        );

        let (_pump, _states) = adapter.spawn_channels();

        let bridge = adapter.bridge();
        let token = shutdown.clone();
        let events = adapter.tx.clone();
        tokio::spawn(supervisor_loop(
            events,
            move || {
                let client = Arc::clone(&client);
                let bridge = Arc::clone(&bridge);
                let token = token.clone();
                async move { client.run(bridge.as_ref(), token.cancelled()).await }
            },
            shutdown,
            adapter.links.clone(),
        ));

        Ok(adapter)
    }

    /// 取走两条无界通道并各起一个消费任务。**两条都必须在这里被取走**：
    /// 忘接泵不会有任何报错，事件只会在通道里堆到天荒地老，而 `ChatbotManager` 的
    /// `recv_event()` 永久挂起——所以这里用 `expect` 把它变成启动即失败。
    /// 返回两个句柄：`connect()` 丢弃它们（任务自管生命周期，随 `shutdown` 退出），
    /// 测试用状态句柄断言"确实消费了 N 条"。
    fn spawn_channels(self: &Arc<Self>) -> (JoinHandle<()>, JoinHandle<usize>) {
        let frames = self
            .take_pump_receiver()
            .expect("泵通道必须被取走一次（否则入站事件永远到不了 manager）");
        let pump = tokio::spawn(self.clone().run_inbound_pump(frames));

        let states = self
            .take_state_receiver()
            .expect("状态通道必须被取走一次（否则 on_state 的投递无界增长）");
        let observer = tokio::spawn(observe_states(
            states,
            self.shutdown.clone(),
            self.links.clone(),
        ));

        (pump, observer)
    }

    /// supervisor 是否已因**永久**错误放弃长连接。
    ///
    /// 宿主的退出码要靠它：`PlatformEvent::Disconnected` 让 `ChatbotManager::run` 以
    /// `Ok(())` 收尾，只看返回值时"永久离线"和"Ctrl+C 优雅停止"长得一模一样（都是 0），
    /// systemd / 容器编排既看不到重启必要、也没有告警依据。
    pub fn supervisor_fatal(&self) -> bool {
        self.links.is_fatal()
    }
}

fn internal(text: String) -> AgentError {
    AgentError::InternalError(text)
}

/// 远端 body 的安全摘要：secret-ish 键（键名小写后含 token/secret/ticket）的值一律
/// `***`，非 JSON 只留长度，结果截到 [`PREVIEW_CAP`] 字节（char 边界，超出补 `…`）。
///
/// `token.rs` 里那三个 helper 是模块私有的，而本任务不许改 `token.rs`，所以这里
/// 按同一口径本地实现一份（见 task-8 报告 Decisions）。
fn remote_preview(body: &str) -> String {
    let Ok(mut value) = serde_json::from_str::<Value>(body) else {
        return format!("<non-JSON body, {} bytes>", body.len());
    };
    mask_secret_values(&mut value);
    preview(&value.to_string())
}

/// 递归掩蔽 secret-ish 键的值，任意深度、任意大小写。
fn mask_secret_values(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, entry) in map.iter_mut() {
                mask_secret_values(entry);
                let key = key.to_ascii_lowercase();
                if key.contains("token") || key.contains("secret") || key.contains("ticket") {
                    *entry = Value::String("***".into());
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                mask_secret_values(item);
            }
        }
        _ => {}
    }
}

/// char 边界截到 [`PREVIEW_CAP`] 字节，被截则补 `…`。
fn preview(text: &str) -> String {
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

/// 只读 body 的前 [`BODY_READ_CAP`] 字节：读多少由我们定，不由远端定。
async fn read_capped(response: &mut reqwest::Response) -> String {
    let mut bytes: Vec<u8> = Vec::new();
    while bytes.len() < BODY_READ_CAP {
        match response.chunk().await {
            Ok(Some(chunk)) => bytes.extend_from_slice(&chunk),
            _ => break,
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// 把远端文件名/资源 key 收成单个安全的路径分量：丢控制字符、分隔符（`/ \ :`）换
/// 下划线、去掉前导非字母数字（`..\evil` → `evil`）、清掉尾部点号（Windows 不允许）、
/// 空结果兜底 `unnamed`。本地实现，不跨 crate 引私有函数。
fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|c| !c.is_control())
        .map(|c| match c {
            '/' | '\\' | ':' => '_',
            other => other,
        })
        .collect();
    let trimmed = cleaned
        .trim()
        .trim_start_matches(|c: char| !c.is_alphanumeric())
        .trim_end_matches('.')
        .trim();
    if trimmed.is_empty() {
        "unnamed".to_string()
    } else {
        trimmed.to_string()
    }
}

/// 落盘名缺扩展时按响应 `Content-Type` 补一个（`read` 工具与外部查看器都靠它认类型）。
/// 已有扩展名时不加。
fn extension_for(content_type: &str) -> String {
    let mime = content_type.split(';').next().unwrap_or("").trim();
    let ext = match mime {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "video/mp4" => "mp4",
        "application/pdf" => "pdf",
        _ => return String::new(),
    };
    format!(".{ext}")
}

#[async_trait]
impl PlatformAdapter for FeishuPlatformAdapter {
    fn capabilities() -> PlatformCaps {
        // Task 11 调 caps 取值（C13 是行为变更，要进 CHANGELOG），本任务原样转发。
        PlatformCaps::feishu()
    }

    fn platform_name() -> &'static str {
        "feishu"
    }

    /// Task 10 的占位：返回错误而不是 `todo!()`/`unimplemented!()`——误调用要看得见
    /// 错误，不能把宿主进程打崩。
    async fn send_message(&self, _chat_id: &str, _text: &str) -> Result<SendResult> {
        Err(internal(OUTBOUND_STUB.to_string()))
    }

    /// 同上。必须覆写：trait 的默认实现会把 edit 退化成 send（凭空多一条消息）。
    async fn edit_message(&self, _chat_id: &str, _msg_id: &str, _text: &str) -> Result<()> {
        Err(internal(OUTBOUND_STUB.to_string()))
    }

    async fn recv_event(&self) -> Result<PlatformEvent> {
        let mut rx = self.rx.lock().await;
        rx.recv().await.ok_or_else(|| {
            internal("feishu inbound channel closed（事件泵与 manager 都已退出）".to_string())
        })
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use robit_chatbot::adapter::{
        ChatMessage, ChatType, MediaAttachment, PlatformAdapter, PlatformCaps, PlatformEvent,
        SenderInfo,
    };
    use robit_chatbot::throttle::ThrottleConfig;
    use serde_json::{json, Value};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use crate::config::FeishuConfig;
    use crate::dedup::{SeenEvents, DEDUP_CAP, DEDUP_WINDOW};
    use crate::feishu_ws::{Event, State};

    use super::*;

    // ---------------------------------------------------------------- fixtures

    /// 造一条 `im.message.receive_v1` 事件载荷。字段名按官方事件体
    /// （`message.message_type`；`message.content` 是 JSON **字符串**；`mentions[]`）。
    fn message_event(content: Value) -> Value {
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
    fn with(mut event: Value, edits: &[(&str, Value)]) -> Value {
        for (pointer, value) in edits {
            let slot = event
                .pointer_mut(pointer)
                .unwrap_or_else(|| panic!("坏测试指针 {pointer}"));
            *slot = value.clone();
        }
        event
    }

    fn chat_message(text: &str) -> ChatMessage {
        ChatMessage {
            text: text.to_string(),
            sender: SenderInfo {
                user_id: "ou_sender".into(),
                chat_id: "chat:oc_chat".into(),
                chat_type: ChatType::Group,
            },
            attachments: vec![],
        }
    }

    /// 测试专用媒体目录，离开作用域即删。
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("robit-feishu-t8-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("建临时媒体目录");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn feishu_config(domain: &str) -> FeishuConfig {
        FeishuConfig {
            app_id: "cli_test".into(),
            app_secret: "secret_test".into(),
            domain: domain.into(),
            throttle: ThrottleConfig::default(),
            edit_min_interval: Duration::from_millis(250),
        }
    }

    /// 假飞书：token 端点固定回一个含 canary 的裸 token，供反向断言泄漏。
    async fn fake_feishu() -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/open-apis/auth/v3/tenant_access_token/internal"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "code": 0,
                "msg": "ok",
                "tenant_access_token": "t_canary_token_value",
                "expire": 3600
            })))
            .mount(&server)
            .await;
        server
    }

    fn image_attachment() -> MediaAttachment {
        MediaAttachment {
            content_type: "image/*".into(),
            url: "img_v2_abc".into(),
            filename: None,
            size: None,
            width: None,
            height: None,
            local_path: None,
        }
    }

    /// 发出资源下载请求那条（token 端点那条不算）。
    async fn download_request(server: &MockServer) -> wiremock::Request {
        server
            .received_requests()
            .await
            .expect("有请求记录")
            .into_iter()
            .find(|r| r.url.path().contains("/resources/"))
            .expect("应发出资源下载请求")
    }

    /// 裸 TCP 假服务器：**不发 Content-Length**（close-delimited），
    /// 用来钉住"流式累加字节"那一道闸门——wiremock 的 ResponseTemplate 总会带上
    /// Content-Length，只能验预检分支。
    async fn spawn_chunked_server(body: Vec<u8>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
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
                if head.starts_with(b"POST") {
                    let json: &[u8] =
                        br#"{"code":0,"msg":"ok","tenant_access_token":"t_canary_token_value","expire":3600}"#;
                    reply.extend_from_slice(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                            json.len()
                        )
                        .as_bytes(),
                    );
                    reply.extend_from_slice(json);
                } else {
                    // 关键：不带 Content-Length，body 由连接关闭定界。
                    reply.extend_from_slice(b"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\n\r\n");
                    reply.extend_from_slice(&body);
                };
                let _ = sock.write_all(&reply).await;
                let _ = sock.shutdown().await;
            }
        });
        format!("http://{addr}")
    }

    // ------------------------------------------------------- 5: chat_id 与内容映射

    /// 单聊 → `"user:{sender_id.open_id}"`（裁定 5 / 设计 §6.2）。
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

    // ----------------------------------------------------------- 桥（Handler 侧）

    struct BridgeFixture {
        bridge: InboundBridge,
        frames: mpsc::UnboundedReceiver<InboundFrame>,
        states: mpsc::UnboundedReceiver<State>,
    }

    fn bridge_fixture() -> BridgeFixture {
        let (tx, frames) = mpsc::unbounded_channel();
        let (state_tx, states) = mpsc::unbounded_channel();
        let seen = Arc::new(Mutex::new(SeenEvents::new(DEDUP_WINDOW, DEDUP_CAP)));
        BridgeFixture {
            bridge: InboundBridge::new(tx, Arc::clone(&seen), state_tx),
            frames,
            states,
        }
    }

    fn ws_event(payload: Value) -> Event {
        Event {
            message_id: "frame-1".to_string(),
            trace_id: "trace-1".to_string(),
            payload,
        }
    }

    /// 同 `event_id` 重投只投一次给下游（G5 回归钉）。比较对象：下游收到的帧数。
    #[test]
    fn bridge_delivers_one_event_per_event_id() {
        let mut fx = bridge_fixture();
        let payload = message_event(json!({"text": "重投测试"}));
        fx.bridge.on_event(ws_event(payload.clone()));
        fx.bridge.on_event(ws_event(payload.clone()));
        fx.bridge.on_event(ws_event(payload));

        let first = fx.frames.try_recv().expect("第一条必须投递");
        assert!(
            fx.frames.try_recv().is_err(),
            "同 event_id 的第 2、3 次重投不得再投递"
        );
        match first.event {
            PlatformEvent::Message(msg) => assert_eq!(msg.text, "重投测试"),
            other => panic!("应是 Message, got {other:?}"),
        }
        assert_eq!(first.message_id.as_deref(), Some("om_trigger_1"));
    }

    /// 无幂等键的事件不去重（宁重不丢）。
    #[test]
    fn bridge_never_dedups_events_without_ids() {
        let mut fx = bridge_fixture();
        let payload = with(
            message_event(json!({"text": "没有 event_id"})),
            &[("/header", json!({"event_type": "im.message.receive_v1"}))],
        );
        fx.bridge.on_event(ws_event(payload.clone()));
        fx.bridge.on_event(ws_event(payload));
        assert!(fx.frames.try_recv().is_ok());
        assert!(fx.frames.try_recv().is_ok(), "无键 → 两条都放行");
    }

    /// `try_lock()` 失败按"未见过"放行（裁定 3）。测试线程占住锁，行为确定性复现。
    #[test]
    fn bridge_forwards_when_dedup_lock_is_busy() {
        let (tx, mut frames) = mpsc::unbounded_channel();
        let (state_tx, _states) = mpsc::unbounded_channel();
        let seen = Arc::new(Mutex::new(SeenEvents::new(DEDUP_WINDOW, DEDUP_CAP)));
        let bridge = InboundBridge::new(tx, Arc::clone(&seen), state_tx);

        let guard = seen.lock().expect("先占住去重锁");
        bridge.on_event(ws_event(message_event(json!({"text": "锁被占"}))));
        assert!(
            frames.try_recv().is_ok(),
            "拿不到锁时必须按未见过放行（宁重不丢）"
        );
        drop(guard);
    }

    /// 锁中毒（别处 panic 留下的）同样不得让事件丢掉，也不得在 ACK 路径上 panic。
    #[test]
    fn bridge_forwards_when_dedup_lock_is_poisoned() {
        let (tx, mut frames) = mpsc::unbounded_channel();
        let (state_tx, _states) = mpsc::unbounded_channel();
        let seen = Arc::new(Mutex::new(SeenEvents::new(DEDUP_WINDOW, DEDUP_CAP)));
        let bridge = InboundBridge::new(tx, Arc::clone(&seen), state_tx);

        let poison = Arc::clone(&seen);
        let handle = std::thread::spawn(move || {
            let _guard = poison.lock().unwrap();
            panic!("故意中毒");
        });
        let _ = handle.join();
        assert!(seen.is_poisoned(), "前置条件：锁已中毒");

        bridge.on_event(ws_event(message_event(json!({"text": "中毒后仍要收"}))));
        assert!(frames.try_recv().is_ok(), "中毒必须按未见过放行");
    }

    /// 非消息事件、投递失败（下游已 drop）都不 panic。
    #[test]
    fn bridge_never_panics_on_unhandled_or_closed_channel() {
        let (tx, frames) = mpsc::unbounded_channel();
        let (state_tx, _states) = mpsc::unbounded_channel();
        let seen = Arc::new(Mutex::new(SeenEvents::new(DEDUP_WINDOW, DEDUP_CAP)));
        let bridge = InboundBridge::new(tx, seen, state_tx);
        drop(frames); // 事件泵已退出

        bridge.on_event(ws_event(message_event(json!({"text": "无人在听"}))));
        let other = with(
            message_event(json!({"text": "非消息事件"})),
            &[("/header/event_type", json!("im.message.recalled_v1"))],
        );
        bridge.on_event(ws_event(other));
        bridge.on_event(ws_event(json!(null)));
        bridge.on_event(ws_event(json!({"event": {"message": {"content": 7}}})));
        bridge.on_event(ws_event(json!({"event": "不是对象"})));
    }

    /// `on_state` 把状态投给 supervisor（Task 9 用它生成 Disconnected）。
    #[test]
    fn bridge_forwards_connection_states() {
        let mut fx = bridge_fixture();
        fx.bridge.on_state(State::Connected);
        fx.bridge.on_state(State::Disconnected("read error".into()));
        assert_eq!(fx.states.try_recv(), Ok(State::Connected));
        assert!(matches!(fx.states.try_recv(), Ok(State::Disconnected(_))));
    }

    /// C2 的结构断言：ACK 在 `on_event` 返回后才发，所以函数体里既不能出现
    /// `await` / 阻塞调用，也不能有会 panic 的 `unwrap()` / `expect(` / `panic!`。
    #[test]
    fn on_event_body_has_no_await_and_no_unwrap() {
        let source = include_str!("platform.rs");
        let start = source
            .find("fn on_event(&self, event: Event)")
            .expect("Handler 必须实现在 InboundBridge 上，签名照 vendored 层");
        let rest = &source[start..];
        let end = rest
            .find("fn on_state")
            .expect("on_event 之后应是 on_state");
        let body = &rest[..end];
        for forbidden in [".await", "block_on", ".unwrap()", "expect(", "panic!"] {
            assert!(
                !body.contains(forbidden),
                "on_event 里出现了 {forbidden}，会吃掉 C2 的 3 秒 ACK 窗口或打死连接"
            );
        }
    }

    // ------------------------------------------------------------- 适配器入站面

    /// 出站是 Task 10：stub 必须返回 Err，绝不能 panic（`todo!()` 会把误调用变崩溃）。
    #[tokio::test]
    async fn outbound_stubs_return_err_not_panic() {
        let adapter = FeishuPlatformAdapter::for_test(feishu_config("https://example.invalid"));
        let send = adapter.send_message("chat:oc_chat", "hi").await;
        assert!(
            send.is_err(),
            "Task 10 之前 send_message 不能假装成功: {send:?}"
        );
        assert!(
            send.unwrap_err().to_string().contains("Task 10"),
            "错误文案要指明未实现的落点"
        );

        let edit = adapter
            .edit_message("chat:oc_chat", "om_x", "hi")
            .await
            .unwrap_err();
        assert!(edit.to_string().contains("Task 10"), "{edit}");
    }

    /// 平台标识与 caps（裁定 5；caps 取值留给 Task 11）。
    #[test]
    fn platform_identity_is_feishu() {
        assert_eq!(FeishuPlatformAdapter::platform_name(), "feishu");
        assert_eq!(
            format!("{:?}", FeishuPlatformAdapter::capabilities()),
            format!("{:?}", PlatformCaps::feishu()),
            "capabilities() 必须原样转发 PlatformCaps::feishu()"
        );
    }

    /// `recv_event()` 直接吐通道里的 `PlatformEvent`（对照 robit-qq）。
    #[tokio::test]
    async fn recv_event_pops_the_channel() {
        let adapter = FeishuPlatformAdapter::for_test(feishu_config("https://example.invalid"));
        adapter
            .tx
            .send(PlatformEvent::Message(chat_message("来自通道")))
            .expect("通道活着");
        match adapter.recv_event().await.expect("应取到事件") {
            PlatformEvent::Message(msg) => assert_eq!(msg.text, "来自通道"),
            other => panic!("应是 Message, got {other:?}"),
        }
    }

    /// 媒体名 sanitize：目录分量、控制字符、纯点号都要处理（本地实现，不跨 crate 引私有函数）。
    #[test]
    fn sanitize_filename_keeps_a_single_safe_component() {
        assert_eq!(sanitize_filename("../../etc/passwd"), "etc_passwd");
        assert_eq!(sanitize_filename("报告\0.pdf"), "报告.pdf");
        assert_eq!(sanitize_filename(""), "unnamed");
        assert_eq!(sanitize_filename("."), "unnamed");
        assert_eq!(sanitize_filename("a/b/c.txt"), "a_b_c.txt");
    }

    /// 裁定 9 的正向半边：错误摘要必须**掩蔽 + 截断**（反向断言在各媒体用例里）。
    #[test]
    fn remote_preview_masks_secret_keys_and_caps_length() {
        let body = format!(
            "{{\"code\":0,\"msg\":\"{}\",\"app_secret\":\"s3cr3t_canary_value\",\"nested\":{{\"access_token\":\"tok_canary_value_xyz\"}}}}",
            "x".repeat(400)
        );
        let out = remote_preview(&body);
        assert!(
            !out.contains("s3cr3t_canary_value"),
            "secret 键的值必须被掩蔽: {out}"
        );
        assert!(
            !out.contains("tok_canary_value_xyz"),
            "任意深度的 secret-ish 键都要掩蔽: {out}"
        );
        assert!(out.contains("***"), "掩蔽要留下可见痕迹: {out}");
        // 上限的口径是**字节**（见 preview 的实现），断言也必须按字节比，
        // 用 chars().count() 的话"改成 163 字符"这种回归照样是绿的。
        assert!(
            out.len() <= PREVIEW_CAP + '…'.len_utf8(),
            "摘要必须被截到 PREVIEW_CAP 字节 + 省略号，实测 {} 字节",
            out.len()
        );
        assert!(out.ends_with('…'), "截断要标记出来: … expected");
        assert_eq!(
            remote_preview("plain text body"),
            "<non-JSON body, 15 bytes>",
            "非 JSON 只留长度，不回显内容"
        );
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

    // ------------------------------------------------------------- 媒体下载（泵侧）

    /// 下载请求必须带 `Authorization: Bearer <裸 token>` 与必填的 `type` query（C12），
    /// `Content-Type` 从响应头取回，文件落进 media 目录并填 `local_path`。
    #[tokio::test]
    async fn media_download_sends_bearer_auth_and_type_query() {
        let server = fake_feishu().await;
        Mock::given(method("GET"))
            .and(path(
                "/open-apis/im/v1/messages/om_trigger_1/resources/img_v2_abc",
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(b"PNGDATA".to_vec())
                    .insert_header("content-type", "image/png"),
            )
            .mount(&server)
            .await;
        let media = TempDir::new("auth");
        let adapter = FeishuPlatformAdapter::for_test_media(
            feishu_config(&server.uri()),
            media.path().to_path_buf(),
            1 << 20,
        );

        let att = adapter
            .save_inbound_media("om_trigger_1", &image_attachment(), 0)
            .await
            .expect("应下载成功");

        let request = download_request(&server).await;
        assert_eq!(
            request
                .headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default(),
            "Bearer t_canary_token_value",
            "TokenCache 给裸 token，Authorization 由我们自己拼"
        );
        assert!(
            request
                .url
                .query_pairs()
                .any(|(k, v)| k == "type" && v == "image"),
            "type 是必填 query（C12）: {}",
            request.url
        );
        assert_eq!(att.content_type, "image/png", "content_type 取响应头");
        assert!(
            att.local_path.as_ref().is_some_and(|p| p.exists()),
            "文件要落盘"
        );
        assert!(att.local_path.as_ref().unwrap().starts_with(media.path()));
        assert_eq!(att.size, Some(7), "记下真实字节数");
        assert_eq!(att.url, "img_v2_abc", "url 保留原 key 便于排障");
        // 无文件名时用资源 key 当基名，并按响应 MIME 补扩展名。
        let name = att.filename.clone().expect("落盘名要回传");
        assert!(name.starts_with("fs-"), "{name}");
        assert!(name.ends_with("-0-img_v2_abc.png"), "{name}");
        assert_eq!(
            att.local_path
                .as_ref()
                .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                .as_deref(),
            Some(name.as_str()),
            "filename 必须就是实际落盘名"
        );
    }

    /// 文件名过 `sanitize_filename`；非 `image/*` 的内容类型走 `type=file`。
    #[tokio::test]
    async fn media_download_sanitizes_remote_filename_and_picks_file_type() {
        let server = fake_feishu().await;
        Mock::given(method("GET"))
            .and(path("/open-apis/im/v1/messages/om_1/resources/file_v2_x"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(b"payload".to_vec())
                    .insert_header("content-type", "application/pdf"),
            )
            .mount(&server)
            .await;
        let media = TempDir::new("sanitize");
        let adapter = FeishuPlatformAdapter::for_test_media(
            feishu_config(&server.uri()),
            media.path().to_path_buf(),
            1 << 20,
        );
        let mut att = image_attachment();
        att.url = "file_v2_x".into();
        att.content_type = "video/mp4".into();
        att.filename = Some("../../..\x00恶意 报告.pdf".into());

        let done = adapter
            .save_inbound_media("om_1", &att, 0)
            .await
            .expect("非 image/* 应走 type=file 下载");
        let name = done
            .local_path
            .as_ref()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .expect("落盘名可见");
        assert!(
            !name.contains('/') && !name.contains('\\') && !name.contains(".."),
            "落盘名只能是单个路径分量: {name}"
        );
        assert!(
            name.chars().all(|c| !c.is_control()),
            "控制字符必须清掉: {name:?}"
        );
        assert!(name.ends_with("恶意 报告.pdf"), "{name}");
        assert_eq!(done.filename.as_deref(), Some(name.as_str()));

        let request = download_request(&server).await;
        assert!(
            request
                .url
                .query_pairs()
                .any(|(k, v)| k == "type" && v == "file"),
            "非 image/* 必须用 type=file: {}",
            request.url
        );
    }

    /// `Content-Length` 预检：上限之外直接拒收，不读 body、不留文件。
    #[tokio::test]
    async fn media_download_rejects_advertised_length_over_limit() {
        let server = fake_feishu().await;
        Mock::given(method("GET"))
            .and(path("/open-apis/im/v1/messages/om_1/resources/img_v2_abc"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(vec![b'x'; 4096])
                    .insert_header("content-type", "image/png"),
            )
            .mount(&server)
            .await;
        let media = TempDir::new("length");
        let adapter = FeishuPlatformAdapter::for_test_media(
            feishu_config(&server.uri()),
            media.path().to_path_buf(),
            1024,
        );

        let err = adapter
            .save_inbound_media("om_1", &image_attachment(), 0)
            .await
            .expect_err("4KB 正文配 1KB 上限必须被拒");
        assert!(
            err.to_string().contains("1024"),
            "错误要给出上限便于自查: {err}"
        );
        assert_eq!(dir_count(media.path()), 0, "拒收后不能留下文件");
    }

    /// 流式累加闸门：响应**不带** `Content-Length` 时，靠逐块累加撞上限，
    /// 拒收并删掉已写入的半截文件（远端可以撒谎或不声明长度）。
    #[tokio::test]
    async fn media_download_rejects_undisclosed_stream_over_limit_and_leaves_no_file() {
        let domain = spawn_chunked_server(vec![b'x'; 4096]).await;
        let media = TempDir::new("stream");
        let adapter = FeishuPlatformAdapter::for_test_media(
            feishu_config(&domain),
            media.path().to_path_buf(),
            1024,
        );

        let err = tokio::time::timeout(
            Duration::from_secs(10),
            adapter.save_inbound_media("om_1", &image_attachment(), 0),
        )
        .await
        .expect("假服务器应尽快回包")
        .expect_err("无 Content-Length 的 4KB 正文配 1KB 上限必须被累加闸门拒收");
        assert!(err.to_string().contains("1024"), "错误要给出上限: {err}");
        assert_eq!(dir_count(media.path()), 0, "拒收后不能留下半截文件");
    }

    /// 目录里的文件数。**目录不存在即失败**：`check_advertised_length` 在建目录之前
    /// 就返回，若这里退化成 `unwrap_or(0)`，"拒收后不留文件"会变成恒真断言。
    fn dir_count(dir: &Path) -> usize {
        std::fs::read_dir(dir)
            .expect("媒体目录应存在（TempDir::new 已建）")
            .count()
    }

    /// 飞书用 JSON 错误体（HTTP 200 + `code != 0`）回绝下载时：错误要能诊断，
    /// 但**不得**把响应体里的 token 原值带进错误串（裁定 9 的反向断言）。
    #[tokio::test]
    async fn media_download_rejection_does_not_leak_secrets() {
        let server = fake_feishu().await;
        Mock::given(method("GET"))
            .and(path("/open-apis/im/v1/messages/om_1/resources/img_v2_abc"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "code": 234004,
                "msg": "Bot should be in the chat to access the resource",
                "tenant_access_token": "t_canary_token_value"
            })))
            .mount(&server)
            .await;
        let media = TempDir::new("reject");
        let adapter = FeishuPlatformAdapter::for_test_media(
            feishu_config(&server.uri()),
            media.path().to_path_buf(),
            1 << 20,
        );

        let err = adapter
            .save_inbound_media("om_1", &image_attachment(), 0)
            .await
            .expect_err("HTTP 200 配 code != 0 必须判为失败");
        let text = err.to_string();
        assert!(text.contains("234004"), "要带上平台 code 便于诊断: {text}");
        assert!(
            text.contains("not-writable"),
            "234004 应按不可写族报出（C11）: {text}"
        );
        assert!(
            !text.contains("t_canary_token_value"),
            "错误串不得回显响应体里的 token 值: {text}"
        );
        assert!(
            !text.contains("secret_test"),
            "错误串不得回显 app_secret: {text}"
        );
    }

    /// 非 2xx 的纯文本错误体同样不得原样回显。
    #[tokio::test]
    async fn media_download_http_error_does_not_echo_raw_body() {
        let server = fake_feishu().await;
        Mock::given(method("GET"))
            .and(path("/open-apis/im/v1/messages/om_1/resources/img_v2_abc"))
            .respond_with(
                ResponseTemplate::new(403)
                    .set_body_string("forbidden, token=t_canary_token_value please retry"),
            )
            .mount(&server)
            .await;
        let media = TempDir::new("httperr");
        let adapter = FeishuPlatformAdapter::for_test_media(
            feishu_config(&server.uri()),
            media.path().to_path_buf(),
            1 << 20,
        );

        let err = adapter
            .save_inbound_media("om_1", &image_attachment(), 0)
            .await
            .expect_err("非 2xx 必须失败");
        let text = err.to_string();
        assert!(text.contains("403"), "要带上 HTTP 状态: {text}");
        assert!(
            !text.contains("t_canary_token_value"),
            "非 JSON 错误体也不得原样回显: {text}"
        );
    }

    /// 泵侧链路闭合证明：`on_event → 泵（下载媒体、填 local_path）→ recv_event`。
    /// C11 说 manager 见 `local_path` 才跳过它的通用下载，而映射只给出 `image_key`
    /// （不是可 GET 的地址），所以媒体必须由泵下载——这条用例钉的就是这件事。
    #[tokio::test]
    async fn pump_downloads_media_before_forwarding() {
        let server = fake_feishu().await;
        Mock::given(method("GET"))
            .and(path(
                "/open-apis/im/v1/messages/om_trigger_1/resources/img_v2_abc",
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(b"PNGDATA".to_vec())
                    .insert_header("content-type", "image/png"),
            )
            .mount(&server)
            .await;
        let media = TempDir::new("pump");
        let adapter = FeishuPlatformAdapter::for_test_media(
            feishu_config(&server.uri()),
            media.path().to_path_buf(),
            1 << 20,
        );

        let frames = adapter.take_pump_receiver().expect("泵通道只能取一次");
        let handle = tokio::spawn(adapter.clone().run_inbound_pump(frames));

        let image_event = with(
            message_event(json!({"image_key": "img_v2_abc"})),
            &[("/event/message/message_type", json!("image"))],
        );
        adapter.bridge().on_event(ws_event(image_event));

        let got = tokio::time::timeout(Duration::from_secs(10), adapter.recv_event())
            .await
            .expect("泵应在超时前投出消息")
            .expect("recv_event 应成功");
        let msg = match got {
            PlatformEvent::Message(m) => m,
            other => panic!("应是 Message, got {other:?}"),
        };
        assert_eq!(msg.attachments.len(), 1, "{msg:?}");
        assert!(
            msg.attachments[0]
                .local_path
                .as_ref()
                .is_some_and(|p| p.exists()),
            "泵必须已把媒体落到本地: {:?}",
            msg.attachments[0]
        );
        assert_eq!(msg.attachments[0].content_type, "image/png");
        assert_eq!(
            adapter.reply_msg_id("user:ou_sender").await.as_deref(),
            Some("om_trigger_1"),
            "泵登记的触发消息 id 要能被 reply 路径取到"
        );
        handle.abort();
    }

    /// 同会话连着两条带媒体的消息：各自的 `message_id` 必须配各自的 key
    /// （用"最近一条"兜会拿错 id 撞 234003，媒体白丢）。
    #[tokio::test]
    async fn pump_pairs_each_attachment_with_its_own_message_id() {
        let server = fake_feishu().await;
        for (mid, key) in [("om_first", "img_first"), ("om_second", "img_second")] {
            Mock::given(method("GET"))
                .and(path(format!(
                    "/open-apis/im/v1/messages/{mid}/resources/{key}"
                )))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_bytes(b"DATA".to_vec())
                        .insert_header("content-type", "image/png"),
                )
                .mount(&server)
                .await;
        }
        let media = TempDir::new("pairing");
        let adapter = FeishuPlatformAdapter::for_test_media(
            feishu_config(&server.uri()),
            media.path().to_path_buf(),
            1 << 20,
        );
        let frames = adapter.take_pump_receiver().expect("泵通道只能取一次");
        let handle = tokio::spawn(adapter.clone().run_inbound_pump(frames));

        for (event_id, mid, key) in [
            ("e-first", "om_first", "img_first"),
            ("e-second", "om_second", "img_second"),
        ] {
            let event = with(
                message_event(json!({"image_key": key})),
                &[
                    ("/header/event_id", json!(event_id)),
                    ("/event/message/message_id", json!(mid)),
                    ("/event/message/message_type", json!("image")),
                ],
            );
            adapter.bridge().on_event(ws_event(event));
        }

        let mut paths = Vec::new();
        for _ in 0..2 {
            let got = tokio::time::timeout(Duration::from_secs(10), adapter.recv_event())
                .await
                .expect("两条消息都要投出来")
                .expect("recv_event 应成功");
            let PlatformEvent::Message(msg) = got else {
                panic!("应是 Message")
            };
            assert_eq!(msg.attachments.len(), 1, "各自的媒体都不能丢: {msg:?}");
            paths.push(
                msg.attachments[0]
                    .local_path
                    .as_ref()
                    .expect("已落盘")
                    .clone(),
            );
        }
        assert_ne!(paths[0], paths[1], "两条消息的媒体应是两个不同文件");

        let requests = server.received_requests().await.unwrap();
        let downloaded: Vec<String> = requests
            .iter()
            .filter(|r| r.url.path().contains("/resources/"))
            .map(|r| r.url.path().to_string())
            .collect();
        assert_eq!(
            downloaded,
            vec![
                "/open-apis/im/v1/messages/om_first/resources/img_first",
                "/open-apis/im/v1/messages/om_second/resources/img_second",
            ],
            "message_id 必须按投递顺序与各自的 key 配对"
        );
        handle.abort();
    }

    /// **不变量**：媒体下载失败只丢附件，不丢回合——正文（含 `[图片]` 占位）仍要
    /// 投给 manager。这是"绝不静默丢消息"的底线，也是后人最顺手改坏的地方
    /// （给 `attach_media` 加个 `return` / 给泵加个 `continue` 就会把整条消息吃掉）。
    #[tokio::test]
    async fn pump_forwards_text_when_media_download_fails() {
        let server = fake_feishu().await;
        Mock::given(method("GET"))
            .and(path(
                "/open-apis/im/v1/messages/om_trigger_1/resources/img_v2_abc",
            ))
            .respond_with(ResponseTemplate::new(403).set_body_string("bot not in chat"))
            .mount(&server)
            .await;
        let media = TempDir::new("mediafail");
        let adapter = FeishuPlatformAdapter::for_test_media(
            feishu_config(&server.uri()),
            media.path().to_path_buf(),
            1 << 20,
        );
        let frames = adapter.take_pump_receiver().expect("泵通道只能取一次");
        let handle = tokio::spawn(adapter.clone().run_inbound_pump(frames));

        let image_event = with(
            message_event(json!({"image_key": "img_v2_abc"})),
            &[("/event/message/message_type", json!("image"))],
        );
        adapter.bridge().on_event(ws_event(image_event));

        let got = tokio::time::timeout(Duration::from_secs(10), adapter.recv_event())
            .await
            .expect("下载失败也必须把消息投出去（不得静默丢回合）")
            .expect("recv_event 应成功");
        let msg = match got {
            PlatformEvent::Message(m) => m,
            other => panic!("应是 Message, got {other:?}"),
        };
        assert!(msg.attachments.is_empty(), "失败的附件不带着走: {msg:?}");
        assert_eq!(msg.text, "[图片]", "正文占位必须留着: {:?}", msg.text);
        assert_eq!(dir_count(media.path()), 0, "403 之后不该留下文件");
        handle.abort();
    }

    // ===================================================== Task 9: 接线与重启循环

    /// 假的 `POST {domain}/callback/ws/endpoint`：`code = 0` 让 vendored 层认为凭据可用，
    /// 但 `data.URL` **不带 `service_id`** —— `client.rs:265` 会在建任何 TCP 连接之前
    /// 就返回 `Error::Protocol`（非永久），于是 supervisor 只打这一两次 endpoint
    /// 就退进 `ReconnectInterval` 长睡，**既不连外网也不投 PlatformEvent**。
    /// 这样"泵已接上"的断言不会被重启路径的杂音污染。
    async fn idle_endpoint() -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/callback/ws/endpoint"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "code": 0,
                "msg": "ok",
                "data": {
                    "URL": "ws://127.0.0.1:1/ws",
                    "ClientConfig": {
                        "ReconnectCount": -1,
                        "ReconnectInterval": 3600,
                        "ReconnectNonce": 0,
                        "PingInterval": 60
                    }
                }
            })))
            .mount(&server)
            .await;
        server
    }

    /// **本任务最关键的一条**：`connect()` 之后，往桥 `on_event` 投一条事件，
    /// `ChatbotManager::recv_event()` 必须取得到。
    ///
    /// 断言的比较对象是**从 `recv_event()` 取出的那个 `PlatformEvent` 的正文**，
    /// 不是"某个函数被调用过"。桥 → 无界通道 → 泵 → `adapter.tx` → `recv_event()`
    /// 这条链上只有泵会写 `adapter.tx`，所以取到即证明 `connect()` 真的取走了泵通道
    /// 并且泵任务活着在消费。顺带钉住 `media_dir` / `max_media_bytes` 与
    /// "两条通道都已被取走"（再取一次必得 `None`）。
    #[tokio::test]
    async fn connect_wires_the_inbound_pump() {
        let server = idle_endpoint().await;
        let work = TempDir::new("connect");
        let shutdown = CancellationToken::new();
        let adapter = FeishuPlatformAdapter::connect(
            feishu_config(&server.uri()),
            work.path().to_path_buf(),
            1 << 20,
            shutdown.clone(),
        )
        .await
        .expect("connect 应成功");

        // 泵通道的接收端已被 connect() 取走：这里再取必须是 None。
        assert!(
            adapter.take_pump_receiver().is_none(),
            "connect() 必须取走泵通道（拿不走就说明没人跑泵）"
        );
        assert!(
            adapter.take_state_receiver().is_none(),
            "connect() 必须取走状态通道（否则 on_state 的投递只会无限堆）"
        );
        assert_eq!(
            adapter.media_dir,
            work.path().join("media"),
            "媒体必须落 working_dir/media，否则 [app.bot.media] 保留策略扫不到"
        );
        assert_eq!(adapter.max_media_bytes, 1 << 20, "上限要照调用方传的走");

        adapter.bridge().on_event(ws_event(message_event(json!({
            "text": "泵接上了才会出现在这里"
        }))));

        let got = tokio::time::timeout(Duration::from_secs(10), adapter.recv_event())
            .await
            .expect("桥投的事件必须由泵送到 recv_event（泵没接上就会永远挂在这里）")
            .expect("recv_event 应成功");
        match got {
            PlatformEvent::Message(msg) => {
                assert_eq!(msg.text, "泵接上了才会出现在这里");
                assert_eq!(msg.sender.chat_id, "user:ou_sender");
            }
            other => panic!("应是 Message, got {other:?}"),
        }

        // endpoint 的非永久失败（URL 缺 service_id → Error::Protocol）由 supervisor 自己
        // 退避重试，不许惊动 manager：这里再等一小段，必须什么都取不到。
        let quiet = tokio::time::timeout(Duration::from_millis(400), adapter.recv_event()).await;
        assert!(quiet.is_err(), "瞬时失败不该给 manager 投事件: {quiet:?}");
        shutdown.cancel();
    }

    /// 状态通道也必须被**持续消费**（裁定 1）。测法是数消费者真正取到的条数：
    /// `on_state` 里 `let _ = send(state)` 忽略失败，没人取就是第二条无界增长通道，
    /// 而这条通道没有任何下游报错——只有计数抓得住它。
    #[tokio::test]
    async fn state_observer_drains_the_state_channel() {
        let shutdown = CancellationToken::new();
        let work = TempDir::new("states");
        let adapter = FeishuPlatformAdapter::new(
            feishu_config("https://example.invalid"),
            work.path().to_path_buf(),
            1 << 20,
            shutdown.clone(),
        );
        let (_pump, states) = adapter.spawn_channels();
        assert!(
            adapter.take_state_receiver().is_none(),
            "状态通道只能被取走一次"
        );

        adapter.bridge().on_state(State::Connecting);
        adapter.bridge().on_state(State::Connected);
        adapter
            .bridge()
            .on_state(State::Disconnected("receive failed".into()));

        // 不关停的话这个消费者会永远等在 recv 上——所以"它返回了"本身不是证据，
        // 返回时数到的条数才是。
        shutdown.cancel();
        let observed = tokio::time::timeout(Duration::from_secs(10), states)
            .await
            .expect("状态消费者必须随关停退出")
            .expect("消费者任务不得 panic");
        assert_eq!(
            observed, 3,
            "on_state 投了 3 条，消费者就必须取走 3 条（少取即通道在无人消费地增长）"
        );
    }

    /// 真 `Client` + 真 `connect()`：假 endpoint 回鉴权失败码（C1/C3 的凭据错场景）→
    /// 投出 `PlatformEvent::Disconnected`，且**只打一次** endpoint。
    ///
    /// 与注入式的 [`permanent_refusal_stops_retrying`] 互补：那条数重试次数（快且确定），
    /// 这条钉"vendored 客户端真的被接上了 `connect()`"这整条路径。等待窗口取在
    /// `reconnect_backoff(1)`（2s）之上——若实现错成"永久错误也重连"，2.2s 内必已二次命中。
    #[tokio::test]
    async fn connect_reports_endpoint_rejection_as_disconnected_without_retrying() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/callback/ws/endpoint"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"code": 10003, "msg": "invalid app secret"})),
            )
            .mount(&server)
            .await;
        let work = TempDir::new("refused");
        let shutdown = CancellationToken::new();
        let adapter = FeishuPlatformAdapter::connect(
            feishu_config(&server.uri()),
            work.path().to_path_buf(),
            1 << 20,
            shutdown.clone(),
        )
        .await
        .expect("connect 只做装配，不该在握手阶段就失败");

        let got = tokio::time::timeout(Duration::from_secs(10), adapter.recv_event())
            .await
            .expect("凭据被拒必须变成 PlatformEvent::Disconnected 交给 manager")
            .expect("recv_event 应成功");
        assert!(
            matches!(got, PlatformEvent::Disconnected),
            "应是 Disconnected, got {got:?}"
        );

        tokio::time::sleep(Duration::from_millis(2200)).await;
        let hits = server
            .received_requests()
            .await
            .expect("有请求记录")
            .iter()
            .filter(|r| r.url.path() == "/callback/ws/endpoint")
            .count();
        assert_eq!(hits, 1, "永久错误后不得再打 endpoint，实际 {hits} 次");
        shutdown.cancel();
    }

    #[test]
    fn reconnect_backoff_grows_then_caps() {
        assert_eq!(reconnect_backoff(1), Duration::from_secs(2));
        assert_eq!(reconnect_backoff(2), Duration::from_secs(4));
        assert_eq!(reconnect_backoff(3), Duration::from_secs(8));
        assert_eq!(reconnect_backoff(4), Duration::from_secs(16));
        assert_eq!(reconnect_backoff(5), Duration::from_secs(32));
        // 2 << 5 = 64s, capped at 60s.
        assert_eq!(reconnect_backoff(6), Duration::from_secs(60));
        assert_eq!(reconnect_backoff(100), Duration::from_secs(60));
    }

    /// 关停：`run_once` 永远不返回时，supervisor 也必须被 `shutdown` 拉出来。
    /// 没有这一条，"Ctrl+C 后进程退不掉"就只能靠真机发现。
    #[tokio::test]
    async fn run_loop_returns_on_shutdown() {
        let (events, mut rx) = mpsc::unbounded_channel();
        let shutdown = CancellationToken::new();
        let handle = tokio::spawn(supervisor_loop(
            events,
            futures_util::future::pending::<RunOutcome>,
            shutdown.clone(),
            LinkSignals::default(),
        ));
        tokio::task::yield_now().await;
        assert!(!handle.is_finished(), "还没关停时 supervisor 不应自己退出");

        shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(10), handle)
            .await
            .expect("cancel 后 supervisor 必须在有限时间内退出")
            .expect("supervisor 任务不得 panic");
        assert!(
            rx.try_recv().is_err(),
            "正常关停不是断线，不该投 PlatformEvent::Disconnected"
        );
    }

    /// 永久错误（凭据错，C1/C3 场景）：`error!` 一次、投一条 `Disconnected`、
    /// **不再重试**。重试计数是直接数出来的，不是"看起来没日志"。
    #[tokio::test]
    async fn permanent_refusal_stops_retrying() {
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (events, mut rx) = mpsc::unbounded_channel();
        let shutdown = CancellationToken::new();
        let counted = Arc::clone(&attempts);
        let handle = tokio::spawn(supervisor_loop(
            events,
            move || {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async {
                    Err(WsError::Rejected {
                        code: 10003,
                        message: "invalid app secret".into(),
                    })
                }
            },
            shutdown.clone(),
            LinkSignals::default(),
        ));

        let got = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("永久拒绝必须投出 Disconnected")
            .expect("通道没关");
        assert!(matches!(got, PlatformEvent::Disconnected), "{got:?}");
        tokio::time::timeout(Duration::from_secs(10), handle)
            .await
            .expect("永久拒绝后 supervisor 必须退出")
            .expect("supervisor 任务不得 panic");
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "永久错误重试是纯浪费（飞书只会继续拒），必须只尝试一次"
        );
        assert!(rx.try_recv().is_err(), "Disconnected 只能投一条");
    }

    /// 瞬时错误：按 `reconnect_backoff` 退避后**继续**重试，且不退避成永久等待。
    /// `start_paused` 让 2s + 4s 在虚拟时间里走完，断言的是真实经过的（模拟）时长，
    /// 所以"只调了三次"和"每次都退了避"两件事同时被钉住。
    #[tokio::test(start_paused = true)]
    async fn transient_failure_retries_with_backoff() {
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (events, mut rx) = mpsc::unbounded_channel();
        let shutdown = CancellationToken::new();
        let counted = Arc::clone(&attempts);
        let started = tokio::time::Instant::now();
        let handle = tokio::spawn(supervisor_loop(
            events,
            move || {
                let n = counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async move {
                    if n < 2 {
                        Err(WsError::Unavailable {
                            code: 1,
                            message: "system busy".into(),
                        })
                    } else {
                        Ok(())
                    }
                }
            },
            shutdown.clone(),
            LinkSignals::default(),
        ));

        tokio::time::timeout(Duration::from_secs(30), handle)
            .await
            .expect("瞬时错误应退避重试，最终随 Ok 收尾退出")
            .expect("supervisor 任务不得 panic");
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            3,
            "两次瞬时失败 → 第三次成功，共 3 次尝试"
        );
        assert_eq!(
            started.elapsed(),
            Duration::from_secs(6),
            "退避必须是 2s + 4s（reconnect_backoff 的取值），不能是零间隔热循环"
        );
        assert!(
            rx.try_recv().is_err(),
            "瞬时错误由 supervisor 自己重连，不该惊动 manager"
        );
    }

    /// 等条件成立（期间让别的任务先跑）。兜底用**墙钟**：本文件多条测试跑在
    /// `start_paused` 的虚拟时间里，`tokio::time::timeout` 的那条腿会被自动推进，
    /// 只有墙钟能区分"还没轮到"和"真卡住了"。
    async fn wait_until(what: &str, cond: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !cond() {
            assert!(std::time::Instant::now() < deadline, "等不到：{what}");
            tokio::task::yield_now().await;
        }
    }

    /// **Important 那条的回归钉**：vendored 的 `is_permanent()` 把 `Error::Unreachable(_)`
    /// 也算永久（`feishu_ws/error.rs:29`），但它的真实语义只是"按服务端下发的
    /// `ReconnectCount` 试尽"（`feishu_ws/client.rs:214-219`），**不是**凭据/授权被拒。
    /// 断网超过约 `ReconnectCount × ReconnectInterval` 后飞书恢复，一刀切会让本进程
    /// 永久离线、只能靠 systemd 拉起。
    ///
    /// 断言的比较对象是**真实经过的（虚拟）时长**与**事件通道里的东西**：两次
    /// `Unreachable` 之间必须真的等了 `2s + 4s`（不是零间隔热循环，也不是直接退出），
    /// 且 manager 那条通道上一条事件都没有（投 `Disconnected` 会拆掉全部会话）。
    #[tokio::test(start_paused = true)]
    async fn unreachable_budget_exhaustion_retries_instead_of_giving_up() {
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (events, mut rx) = mpsc::unbounded_channel();
        let shutdown = CancellationToken::new();
        let counted = Arc::clone(&attempts);
        let started = tokio::time::Instant::now();
        let handle = tokio::spawn(supervisor_loop(
            events,
            move || {
                let n = counted.fetch_add(1, Ordering::SeqCst);
                async move {
                    if n < 2 {
                        Err(WsError::Unreachable(1000))
                    } else {
                        Ok(())
                    }
                }
            },
            shutdown.clone(),
            LinkSignals::default(),
        ));

        tokio::time::timeout(Duration::from_secs(30), handle)
            .await
            .expect("Unreachable 试尽的是服务端那一轮预算，必须重开一轮而不是永久放弃")
            .expect("supervisor 任务不得 panic");
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            3,
            "两次 Unreachable 之后还要再试，第三次成功才收尾"
        );
        assert_eq!(
            started.elapsed(),
            Duration::from_secs(6),
            "两轮退避必须真的等了 2s + 4s（reconnect_backoff 的取值）"
        );
        assert!(
            rx.try_recv().is_err(),
            "长断网恢复由 supervisor 自己重连，不许投 Disconnected 拆掉全部会话"
        );
        assert!(!shutdown.is_cancelled(), "可重试的失败不该把宿主一起拉下线");
    }

    /// 放宽 `Unreachable` 之后必须有这一条：`failures` 在**连上过**之后清零，否则长期
    /// 运行里每次抖动都要等满 60s 封顶。测法是真的起一个 [`observe_states`] 消费者 +
    /// 真通道，钉的是"消费者看见 `Connected` ⇒ supervisor 的退避从头算"这条接线，
    /// 不是"某个标志被写过"。
    ///
    /// 序列：fail(2s) → fail(4s) →〔Connected〕→ fail(2s) → Ok ⇒ 合计 **8s**；
    /// 不清零的话第三次退避爬到 8s，合计 14s。
    #[tokio::test(start_paused = true)]
    async fn connected_state_resets_backoff_so_a_flap_is_not_capped() {
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (events, mut rx) = mpsc::unbounded_channel();
        let (state_tx, state_rx) = mpsc::unbounded_channel();
        let shutdown = CancellationToken::new();
        let links = LinkSignals::default();
        let observer = tokio::spawn(observe_states(state_rx, shutdown.clone(), links.clone()));

        let counted = Arc::clone(&attempts);
        let gate_states = state_tx;
        let gate_links = links.clone();
        let started = tokio::time::Instant::now();
        let handle = tokio::spawn(supervisor_loop(
            events,
            move || {
                let states = gate_states.clone();
                let links = gate_links.clone();
                let counted = Arc::clone(&counted);
                async move {
                    let n = counted.fetch_add(1, Ordering::SeqCst);
                    if n == 2 {
                        // 第三轮：先让状态消费者真的把 Connected 取走并置位，再返回失败，
                        // "清零"与"算退避"的先后就没有歧义（不靠调度运气）。
                        states.send(State::Connected).expect("状态消费者还活着");
                        wait_until("observe_states 没把 Connected 变成清零信号", || {
                            links.connected.load(Ordering::SeqCst)
                        })
                        .await;
                    }
                    if n < 3 {
                        Err(WsError::Unavailable {
                            code: 1,
                            message: "system busy".into(),
                        })
                    } else {
                        Ok(())
                    }
                }
            },
            shutdown.clone(),
            links.clone(),
        ));

        tokio::time::timeout(Duration::from_secs(30), handle)
            .await
            .expect("三次失败后应随第四次成功收尾退出")
            .expect("supervisor 任务不得 panic");
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            4,
            "三次失败 + 一次成功 = 4 次尝试"
        );
        assert_eq!(
            started.elapsed(),
            Duration::from_secs(8),
            "连上过之后的那次抖动必须从 2s 重新起退，而不是接着 8s 往 60s 封顶爬"
        );
        assert!(
            rx.try_recv().is_err(),
            "抖动全程都由 supervisor 自己重连，不该惊动 manager"
        );

        shutdown.cancel();
        let observed = tokio::time::timeout(Duration::from_secs(10), observer)
            .await
            .expect("状态消费者必须随关停退出")
            .expect("消费者任务不得 panic");
        assert!(
            observed >= 1,
            "那条 Connected 必须真被消费者取走，got {observed}"
        );
    }

    /// 致命（永久）路径的**两半**：留下 `fatal` 标志（宿主据此非 0 退出）+ 自己
    /// `shutdown.cancel()`（泵与状态消费者走各自的退出腿，而不是靠 `main.rs` 那 200ms
    /// 之后的 runtime drop）；`Disconnected` 仍要投——`manager.run` 靠它收口。
    #[tokio::test]
    async fn permanent_refusal_marks_fatal_and_cancels_shutdown() {
        let (events, mut rx) = mpsc::unbounded_channel();
        let shutdown = CancellationToken::new();
        let links = LinkSignals::default();
        let handle = tokio::spawn(supervisor_loop(
            events,
            || async {
                Err(WsError::Rejected {
                    code: 10003,
                    message: "invalid app secret".into(),
                })
            },
            shutdown.clone(),
            links.clone(),
        ));

        tokio::time::timeout(Duration::from_secs(10), handle)
            .await
            .expect("永久拒绝后 supervisor 必须退出")
            .expect("supervisor 任务不得 panic");
        assert!(
            links.is_fatal(),
            "永久放弃必须留下致命标志，否则退出码仍是 0，运维分不出\"死了\"和\"Ctrl+C 优雅停止\""
        );
        assert!(
            shutdown.is_cancelled(),
            "致命路径必须在 return 前自己 cancel，让泵与状态消费者走退出腿"
        );
        let got = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("Disconnected 仍要投给 manager，它靠这条收口")
            .expect("通道没关");
        assert!(matches!(got, PlatformEvent::Disconnected), "{got:?}");
    }

    /// 退出码的另一半在 `main.rs`：把致命标志变成非 0。钉的是 main 判定分支的**源码形状**
    /// （`--lib` 里跑不了 `#[tokio::main] fn main`）；真二进制的 exit code 属 Task 13 冒烟。
    /// 也就是说：这条证明"main 读了标志、且在优雅收尾之后按标志 exit(1)"这段代码存在且顺序对，
    /// **不**证明真进程实测退出码。
    #[test]
    fn main_turns_a_fatal_supervisor_into_a_nonzero_exit_code() {
        let source = include_str!("main.rs");
        let after_run = &source[source
            .find("manager.run(")
            .expect("main.rs 必须跑 manager.run")..];
        let mut cursor = 0usize;
        for step in [
            "let fatal = ",
            "supervisor_fatal()",
            "if fatal {",
            "Duration::from_millis(200)",
            "std::process::exit(1)",
        ] {
            let at = after_run[cursor..]
                .find(step)
                .unwrap_or_else(|| panic!("main 的致命退出分支缺了一环或顺序不对: {step}"));
            cursor += at + 1;
        }
        assert!(
            after_run.matches("std::process::exit(1)").count() == 1,
            "非 0 退出只能挂在 fatal 分支上，Ctrl+C 那条腿必须仍是 0"
        );
    }

    /// 裁定 5（C1 单实例告警）+ 裁定 6（秘密卫生）的形状钉：接线区里必须**恰好一次**
    /// 把"同一 app_id 只有其一收到事件"说出口，且这一段不得把配置对象送进任何 Debug
    /// 插值（`RobitConfig`/`FeishuBotConfig` 是 derive 的 `Debug`，`{config:?}` 打出来
    /// 就是 `app_secret` 原值）。
    ///
    /// **为什么是源码断言而不是抓日志**：`tracing` 的 callsite interest 是**全局缓存**，
    /// 而 `set_default` 装的订阅者是**线程局部**的；本文件其他测试也打同一个
    /// `connect()` callsite，于是"我这轮装的订阅者收不收得到那条 warn"取决于测试并发
    /// 顺序——实测 8 轮全量里红过 1 次（`connecting to feishu failed` 收到了，
    /// `connect()` 自己那条没收到）。钉一条日志需要把整个套件串行化，代价不成比例。
    /// 运行时的日志形状属真机冒烟（设计 §6.9 末段 / Task 13）。
    #[test]
    fn connect_wires_single_instance_warning_and_never_debug_prints_config() {
        let source = include_str!("platform.rs");
        let start = source
            .find("pub async fn connect(")
            .expect("connect() 必须存在于 platform.rs");
        let end = source
            .find("fn spawn_channels(")
            .expect("connect() 之后应是 spawn_channels()");
        let wiring = &source[start..end];

        assert!(wiring.contains("warn!"), "C1 告警必须走 warn 级: {wiring}");
        assert_eq!(
            wiring.matches("只有其一").count(),
            1,
            "单实例告警必须说出口且只说一次（重连循环里重复说是噪音）: {wiring}"
        );
        // 秘密卫生：接线区不许 Debug 打印任何配置对象，也不许把 secret 送进日志。
        for forbidden in [
            "config:?",
            "config:#?",
            "cfg:?",
            "{:#?}",
            "app_secret }",
            "app_secret)",
        ] {
            assert!(
                !wiring.contains(forbidden),
                "接线区出现了 {forbidden}，可能把 app_secret 打进日志"
            );
        }
        // 唯一一次 secret 的读取必须是喂给 vendored WsConfig，不是插进字符串。
        let secret_uses: Vec<&str> = wiring
            .lines()
            .filter(|line| line.contains("app_secret"))
            .collect();
        assert_eq!(
            secret_uses.len(),
            1,
            "app_secret 只应出现一次（交给 WsConfig）: {secret_uses:?}"
        );
        assert!(
            secret_uses[0].contains("WsConfig") || secret_uses[0].contains("app_secret.clone()"),
            "app_secret 必须只被交给 vendored 层: {}",
            secret_uses[0]
        );
    }

    /// 秘密卫生的正向半边：`FeishuConfig` 的 `Debug` 必须是遮蔽版，所以哪怕日后有人
    /// 在接线区写了 `{config:?}`，漏出去的也是 `[masked]` 而不是原值。（遮蔽本身由
    /// `config::tests::debug_output_masks_app_secret` 钉死；这里钉的是"接线区拿到的
    /// 就是那个已遮蔽的类型"，两者合起来才是完整链条。）
    #[test]
    fn the_config_type_used_at_startup_is_the_masked_one() {
        let config = feishu_config("https://example.invalid");
        let rendered = format!("{config:?}");
        assert!(
            !rendered.contains("secret_test"),
            "Debug 漏出了原值: {rendered}"
        );
        assert!(rendered.contains("[masked]"), "应走遮蔽 Debug: {rendered}");
    }

    /// `main.rs` 的链条是"漏一环就编不过或静默少一步"的形状（Task 1 就漏过 skill 装配）。
    /// 二进制本身没法在 --lib 里跑，所以这里按源码顺序钉住每一环（同
    /// `on_event_body_has_no_await_and_no_unwrap` 的源码形状断言）。
    #[test]
    fn main_wires_the_bootstrap_chain_in_order() {
        let source = include_str!("main.rs");
        let chain = [
            "Cli::parse()",
            "DirectoryLock::acquire(&working_dir, \"robit-feishu\")",
            "load_config(Some(&working_dir))",
            "init_logging(config.app.as_ref(), \"robit_feishu\", &working_dir, &[])",
            "LlmClient::from_config(&config, None)",
            "load_all_skills(&working_dir)",
            "filter_skills_by_config(skills, &config)",
            "SkillRegistry::new(filtered_skills, &base_tool_names)",
            "create_tools_from_config(&config, Arc::clone(&skill_registry))",
            "tool_registry.register(SendFileTool)",
            "log_skill_errors(&skill_load_errors)",
            "FeishuConfig::from_config(&config)",
            "FeishuPlatformAdapter::connect(",
            "ChatbotManager::new(",
            "spawn_shutdown_watch(shutdown.clone())",
            "manager.run(shutdown.clone())",
            "shutdown_watch.abort()",
            "Duration::from_millis(200)",
        ];
        let mut cursor = 0usize;
        for step in chain {
            let at = source[cursor..]
                .find(step)
                .unwrap_or_else(|| panic!("main.rs 缺了链条里的一环或顺序不对: {step}"));
            cursor += at + 1;
        }
        // 秘密卫生（裁定 6）：RobitConfig 的 derive Debug 会原样吐出 app_secret。
        for forbidden in ["config:?}", "config:#?", "feishu_config:?", "cfg:?"] {
            assert!(
                !source.contains(forbidden),
                "main.rs 里出现了 {forbidden}，会把 app_secret 打进日志"
            );
        }
    }
}
