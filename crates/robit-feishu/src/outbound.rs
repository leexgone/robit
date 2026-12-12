//! 出站面：卡片发送、原地编辑、上传与媒体、宿主可读的 per-chat 预算快照。
//!
//! **自 [`crate::platform`] 纯搬移**（0 行为变更）：出站码原先写在
//! `platform.rs`，让它长回 3500+ 行；本模块照 `inbound.rs` / `media.rs` 的既有分法接走
//! 出站生产码与它的测试尾巴。`PlatformAdapter` 的 trait impl 块**不能跨文件拆分**，所以
//! 它留在 [`crate::platform`] 里，`edit_message` / `upload_file` / `send_media_message`
//! 三个方法退化为一行转发到本模块的 inherent 实现。
//!
//! 出站的三条硬口径（设计 §6.3 / 裁定 3/4/5）：只有卡片形态（没有 text 兜底）、edit 绝不
//! 回落 send、send 走 per-chat 令牌桶而 edit 走 per-message 节拍（两个节流面互不共享）。
//! 回合累积口径（为什么每次 PATCH 都带全文）见 `robit-chatbot/src/frontend.rs` 的
//! `ChatbotFrontend::turn_text` 与设计 §6.6。

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use robit_agent::error::{AgentError, NotReadyReason, Result};
use robit_chatbot::adapter::{PlatformAdapter, PlatformCaps, SendResult, UploadResult};
use robit_chatbot::throttle::{SendLimiter, ThrottleError, WaitMode};
use serde_json::Value;
use tracing::{debug, error, warn};

use crate::dedup::now_ms;
use crate::outbound_budget;
use crate::platform::{internal, sleep_or_shutdown, FeishuPlatformAdapter};
use crate::protocol::{
    build_file_content, build_image_content, classify_reject, files_url, images_url, message_url,
    messages_url, receive_id_type_for, send_uuid, Reject,
};
use crate::token::{body_preview, read_capped_to, OUTBOUND_BODY_READ_CAP};

/// 出站一条消息的形态：`edit_message` 据此决定肯不肯 PATCH（C7 的卡片更新接口只对
/// 卡片合法），并据此**拒绝编辑自己没发过的 id**。
///
/// 可编辑集合是设计裁定 2 的口径，不是"有 text 形态就能编"。
/// 只有 `Card` 可编辑：本期出站没有 text/post 形态（裁定 3"没有 text 兜底"），
/// 媒体消息（`image` / `file`）飞书没有原地更新接口，一律拒绝编辑。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutboundKind {
    /// `msg_type = interactive` 卡片：`PATCH /im/v1/messages/{id}` 整卡替换（C7）。
    Card,
    /// `msg_type = image` / `file`：飞书没有媒体消息的原地更新接口，编辑一律拒绝。
    Media,
    /// 曾经是可编辑卡片，但 PATCH 已被**非频控族**判死（不可写 / 我们的 bug）。
    /// 后续 edit 零请求直接拒，宿主因此自然不再对同一条刷 PATCH（裁定 5）。
    Unusable,
}

/// `msg_id` → 这条出站消息的登记项（裁定 2：形态 + 上次编辑时刻）。
///
/// 为什么不塞进 `SendResult`：那是 `robit-chatbot` 的公共类型，本分支不许动它
/// （设计 §6.3 明说"适配器记住每条出站 msg 的 msg_type"）。
#[derive(Debug, Clone)]
pub(crate) struct OutboundMsg {
    pub(crate) kind: OutboundKind,
    /// 发送时定下来的群聊 @ 前缀，编辑时**逐字复用**。
    ///
    /// 必须存下来而不是在 edit 时重查 `last_inbound_msg`：PATCH 是**整卡替换**，
    /// edit 不带前缀会把已发出的 @ 抹掉；而重查那张表又会在"期间同会话又来了新消息"
    /// 时 @ 错人。
    pub(crate) at_prefix: String,
    /// 上次真正发出 PATCH 的 unix-ms；`0` = 从未编辑过（节拍器据此补差）。
    pub(crate) last_edit_ms: u64,
    /// **溢出续卡链**（评审 C-1）：本回合首卡之后追加的续卡 `msg_id`，按顺序。
    ///
    /// 只有首卡这条记录会用；续卡自己的那份永远是空表（续卡的尾巴理论上还有，但
    /// `MAX_TURN_CARDS` 已经封顶，再长就只在日志里点名，不再无限追加）。
    /// 反复 flush 必须复用同一批续卡（PATCH 而不是再 POST），否则一次回合会堆出一
    /// 长列新消息，正踩 §2 反目标。
    pub(crate) continuations: Vec<String>,
    /// 上次**真正发出**的 PATCH 请求体的指纹（评审 M-1），`None` = 还没编辑过。
    ///
    /// 基座在回合收尾时会拿同一份 `turn_text` 再刷一次（`frontend.rs` 的
    /// `flush_buffer(true)`），内容与上一次成功的那帧逐字相同 ⇒ 这一次 PATCH 对
    /// 用户毫无意义，却白烧一格"单卡 5 QPS"的编辑额度（C7）。适配器是**唯一知道自己
    /// 往线上写了什么**的一方，所以去重落在适配器而不是基座。
    ///
    /// 存的是 `(字节长度, FNV-1a 64)` 而不是整条请求体：卡片正文可达 30KB，
    /// 而这个表是按 `msg_id` 常驻的。长度 + 64 位哈希对"同一回合内相邻两帧"这种
    /// 比较面足够，且假阳性只会少发一次**内容本来就相同**的 PATCH。
    pub(crate) last_wire: Option<(usize, u64)>,
    /// 登记进表的 unix-ms，**淘汰判据**。
    ///
    /// 不能用 `last_edit_ms` 代替：从未编辑过的卡片那一列恒为 0，拿它排序会把
    /// 刚发出去的首帧当成最旧条目丢掉。
    pub(crate) created_ms: u64,
}

/// 一条请求体的廉价指纹：`(字节长度, FNV-1a 64)`。
pub(crate) fn wire_fingerprint(body: &str) -> (usize, u64) {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in body.bytes() {
        h = (h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3);
    }
    (body.len(), h)
}

/// `outbound_msgs` 的时间窗：飞书卡片的可编辑窗（§6.3 C7 的 14 天）。过窗的 `msg_id`
/// 再 PATCH 必被平台拒，留着只是占内存，所以它天然就是"最旧条目该让位"的那一刻。
pub(crate) const OUTBOUND_MSG_WINDOW_MS: u64 = 14 * 24 * 3600 * 1000;

/// `outbound_msgs` 的条数上界。与去重表同量级：一条记录几十字节到几百字节，4096 条是
/// 几 MB 顶；再往上就是"机器人进过的历史消息数"，没有留着的理由。
pub(crate) const OUTBOUND_MSG_CAP: usize = 4096;

/// `send_limiters` 的闲置窗：滑动窗口最长也就配置里那几十秒，闲满一小时之后桶里已经
/// 没有任何状态可保留，重建一个的成本近似为零。
pub(crate) const SEND_LIMITER_IDLE_MS: u64 = 3600 * 1000;

/// `send_limiters` 的会话数上界（活跃面，不是历史面）。
pub(crate) const SEND_LIMITER_CAP: usize = 1024;

/// per-chat 令牌桶的表值：桶本身 + **最近一次被摸到的 unix-ms**。
///
/// 淘汰判据必须是"闲了多久"而不是"哪年建的"：一个持续发消息的会话，它的桶建得再早
/// 也得活着——提前丢掉等于把它的滑动窗口清零，那是真的可以超发。
pub(crate) struct LimiterSlot {
    pub(crate) limiter: Arc<SendLimiter>,
    pub(crate) last_used_ms: u64,
}

/// 按时刻把一张表收口在"窗口 + 容量"之内：先 `retain` 掉过窗的，仍超容量就逐个淘汰
/// 最旧的。与 `dedup::SeenEvents::seen` 同一口径（同一个 `retain` + `min_by_key` 循环），
/// 区别只是时刻由调用方从条目里取，于是两张形状不同的表共用一份淘汰纪律。
fn prune_by_age<V>(
    table: &mut HashMap<String, V>,
    now: u64,
    window_ms: u64,
    cap: usize,
    mut stamp: impl FnMut(&V) -> u64,
) {
    table.retain(|_, v| now.saturating_sub(stamp(v)) < window_ms);
    while table.len() > cap {
        match table
            .iter()
            .min_by_key(|(_, v)| stamp(v))
            .map(|(k, _)| k.clone())
        {
            Some(oldest) => {
                table.remove(&oldest);
            }
            None => break,
        }
    }
}

impl OutboundMsg {
    fn new(kind: OutboundKind, at_prefix: String) -> Self {
        Self {
            kind,
            at_prefix,
            last_edit_ms: 0,
            continuations: Vec::new(),
            last_wire: None,
            created_ms: now_ms(),
        }
    }

    /// 测试用：登记一张无前缀的可编辑卡片。
    #[cfg(test)]
    fn card() -> Self {
        Self::new(OutboundKind::Card, String::new())
    }

    /// 测试用：登记一张**已判死**的卡（I-2 的 not-ready 族用例）。
    #[cfg(test)]
    fn unusable() -> Self {
        let mut m = Self::card();
        m.kind = OutboundKind::Unusable;
        m
    }
}

/// 宿主可读的出站预算快照。约定见 `robit-chatbot/src/adapter.rs` 的 trait 文档：
/// 强制发送预算的适配器必须把它暴露成 inherent async method（不做成 trait 默认方法，
/// 否则装饰器漏转发就是"静默报告没有预算"）。
///
/// 语义对齐 `robit-wechat::outbound_state()`，但**字段自持一份、不跨 crate 引类型**：
/// 微信按"每进程一份预算"建模，飞书按 **每 chat 一份令牌桶**建模，所以这里带 `chat_id`
/// 参数。全是计数与时长，凭据材料不可达。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OutboundState {
    /// `[channels.feishu_bot.rate_limit].enabled`。`false` = 操作者把节流关掉了：
    /// `SendLimiter::reserve` 直接放行（`throttle.rs:315-317`）且**不订窗口**，
    /// 但 `note_throttled` 仍会写冷却原子值（`throttle.rs:377-387`）⇒ 下面的
    /// `cooling_down` / `window_*` 只是**记账与参考**，不代表发送真的被挡。
    /// 与 `robit-wechat::OutboundState::enabled` 同一口径。
    pub enabled: bool,
    /// 该 chat 的令牌桶是否在冷却（真突发被判频控后起的）。
    pub cooling_down: bool,
    /// 冷却剩余毫秒；`0` = 没在冷却。
    pub cooldown_remaining_ms: u64,
    /// 当前滑动窗口内已占的条数（陈旧条目不计）。
    pub window_used: usize,
    /// 窗口容量（配置值）。
    pub window_capacity: u32,
    /// 窗口长度（毫秒，配置值）。
    pub window_len_ms: u64,
}

/// 出站 `uuid` 幂等键 seq 的取模上限。
///
/// 飞书口径是"同 uuid 1 小时内至多成功发送一条"（设计 §6.4）。回合标签取**触发消息
/// 的 id**（全局唯一、跨重启稳定），seq 只负责区分同一回合里的多条发送，所以不需要
/// 无界计数器：一回合发不满 1<<20 条，取模不会与同回合更早那条撞。
const SEND_SEQ_MODULUS: u32 = 1 << 20;

/// `x-ogw-ratelimit-reset` 的响应头名（C8：频控时给出恢复周期）。
const RATELIMIT_RESET_HEADER: &str = "x-ogw-ratelimit-reset";

/// 出站 body 的 `Content-Type`。
///
/// **必须显式带**：`.body(String)` 不会自己带类型头，所以这里补。我们把已经量过的
/// **字符串**当 body 发（不用 `.json(&Value)`），为的是发送侧不再解析/重建一遍 JSON——
/// 线上上线的字节就是 `outbound_budget` 算过的那串，少一次往返就少一处能改坏行为的地方。
///
/// **订正（评审第 3 条）**：这里原来写的"`.json()` 会让 serde 重新序列化并**重排键序**、
/// `outer = 147` 的实测就失去意义"**是错的**（连"排位键序"那个错字一起）。本仓库
/// `serde_json` 未开 `preserve_order`（`cargo tree -e features` 确认），`Value::Object`
/// 是 `BTreeMap`，键序**恒为字典序**，`json!` 直出与 `Value` 往返产出同一串字节
/// ——所以 `.json()` 并不会作废 147。完整推论与实测见
/// [`crate::outbound_budget::bounded_card_body`] 的文档。
pub(crate) const JSON_CONTENT_TYPE: &str = "application/json";

/// 图片上传的本地预检上限（字节）：**10MB**，C12"上传图片 ≤10MB"。
/// 文件侧不设本文件常量——`PlatformCaps::feishu().max_upload_size`（30MB，C13 落地值）
/// 就是唯一权威，预检直接读它，避免两处 30MB 漂移。图片单列是因为 caps 的
/// `max_upload_size` 只有文件口径一个数（图片更严）。
pub(crate) const IMAGE_UPLOAD_MAX_BYTES: u64 = 10 * 1024 * 1024;

/// 群聊 open_id 的字符集守卫。
///
/// 长度上限 **64 是保守上界，不是官方口径**（评审第 6 条要我写清来源）：飞书文档里
/// "最大长度 64 字符"这条数据校验规则写的是**自定义 `user_id`**，而 `open_id` **没有公布
/// 长度上限**；官方给出的 open_id 示例一律是 `ou_` + 32 位 hex（35 字符）。所以 64 = 观察值
/// 35 向上取整到一个宽裕的界，既放过一切真实 open_id，又不给远端塞进超长文本的机会。
/// 真机 `open_id` 长度仍是待核对项，见设计 §8-3。
///
/// 字符集只放 `[A-Za-z0-9_-]`：这条才是真正挡住注入的臂——open_id 来自入站事件（远端可控），
/// 而它会被拼进**我们主动发出**的卡片正文。有了字符集白名单，长度上限只是第二道保险；
/// 防挂死的下限保证已经移到 `shrink_to_card_budget` 的预算夹取里，不再依赖本函数。
fn is_safe_at_id(open_id: &str) -> bool {
    !open_id.is_empty()
        && open_id.len() <= 64
        && open_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// 纯函数：**这次编辑还要补睡多久**（裁定 4 的节拍判定，r14 订正后的形态）。
///
/// `prev` = 上次**预约**的编辑 unix-ms（`0` = 从未编辑），`now` = 当前 unix-ms。
/// - `None` = 立刻可发（首次，或间隔已满）；
/// - `Some(d)` = 还要等 `d`。
///
/// 为什么抽成纯函数：节拍表按裁定存 unix-ms，来自 `SystemTime`；而 `tokio::time::pause()`
/// 只推进**虚拟时钟**、`SystemTime` 不动，用 `advance` 断言会空转甚至挂死。所以"该等多久"
/// 这一档用本函数精确钉死（零时钟依赖），真实小间隔的集成用例只证"它确实生效了"。
fn edit_backlog(prev: u64, now: u64, min_interval: Duration) -> Option<Duration> {
    if prev == 0 {
        return None;
    }
    let due = prev.saturating_add(min_interval.as_millis() as u64);
    (due > now).then(|| Duration::from_millis(due - now))
}

/// 预约下一次编辑的时刻：`now.max(prev + min)`。
///
/// 落表的是**预约值**而不是"实际发出时刻"，并发的多次编辑才会依次排队（间隔稳定），
/// 而不是全都看见同一个 `prev` 然后一起冲出去。
fn reserve_edit_slot(prev: u64, now: u64, min_interval: Duration) -> u64 {
    if prev == 0 {
        return now;
    }
    now.max(prev.saturating_add(min_interval.as_millis() as u64))
}

/// 尾巴没能续出去时的可见化（评审 C-1）：把"丢了多少标量"落到 warn 上。
///
/// 只在**拿不到 `msg_id`**（发出去了但无法原地更新）这一条退路上用；正常路径由
/// [`FeishuPlatformAdapter::deliver_overflow`] 自己点名。
fn note_undelivered(
    at_prefix: &str,
    card_text: &str,
    text: &str,
    caps: &PlatformCaps,
    chat_id: &str,
    why: &str,
) {
    if let Some(tail) = crate::outbound_budget::undelivered(at_prefix, card_text, text, caps) {
        warn!(
            "feishu: 回合正文超出单卡预算 {why}，{} 标量未能送达: chat_id={chat_id}",
            tail.chars().count()
        );
    }
}

/// `ThrottleError` → 宿主可据以决策的 `AgentError`。
///
/// 冷却与窗口饱和都是"等就好"⇒ `RateLimited`（`is_rate_limited()` = true）；
/// 关停是我们要退出 ⇒ `InternalError`，**不得**标成可重试，否则宿主会对着一个正在
/// 下线的进程反复排投。
fn throttle_to_agent_error(err: ThrottleError, chat_id: &str) -> AgentError {
    match err {
        ThrottleError::Cancelled => internal(format!(
            "feishu: send to {chat_id} cancelled by shutdown（进程在下线，不是平台限流）"
        )),
        other => AgentError::RateLimited {
            // 本进程的节流建议，不是服务端恢复时刻（CLAUDE.md 的出站分族纪律）。
            retry_after_secs: Some(other.retry_after().unwrap_or(Duration::ZERO).as_secs()),
            message: format!("feishu send to {chat_id} throttled: {other}"),
        },
    }
}

/// 一次出站 HTTP 的归因上下文。**只放标签与 id**：响应体绝不进这里（走
/// `body_preview`），凭据材料按类型就不可达。
///
/// `pub(crate)`（不是 `pub(super)`）：表情回执那条路（`crate::ack`）也要走同一个
/// token 重取执行器。理由与 `post_card` 同源——**"抄第二份就必然漂移"**，
/// token 失效重取、分族、冷却接线必须只有一份。
#[derive(Debug, Clone, Copy)]
pub(crate) struct RejectCtx<'a> {
    /// 打到哪个端点，做日志归因用（`send` / `edit` / `upload-image` / `upload-file`
    /// / `reaction-add` / `reaction-del`）。
    pub(crate) what: &'static str,
    pub(crate) chat_id: &'a str,
    /// 这次拒绝**可不可以**去动 per-chat 令牌桶的冷却。
    ///
    /// 只有走那个桶的路径（send / 媒体）才可以。`PATCH` 回 429 说的是"这张卡片
    /// 5 QPS 超了"（C8 的第三个配额域），跟"能不能再往这个会话发新消息"无关；
    /// 拿它去冷却发送端就把两个互不共享的节流面**焊在一起**了——一次密集的
    /// 原地编辑会让后续答案集体排队 `RateLimited`（变异测试 M1 抓到的正是这个）。
    /// 表情回执同理是 `false`：reactions 是第四个配额域（接口级 1000 次/分、50 次/秒），
    /// 它失败或撞限都丝毫不说明"这个会话还能不能发消息"。
    pub(crate) arms_send_bucket: bool,
}

/// 出站统一执行器的单次结果。
enum Attempt {
    /// 成功，带响应里的 `data`（可能为 `Value::Null`）。
    Done(Value),
    /// token 失效族。调用方据此 `invalidate()` 后**只重取重试一次**（裁定 9）。
    TokenInvalid,
    /// 其余四族：已翻成宿主可用的错误，并起冷却 + 落日志，直接返回。
    ///
    /// 带上 `Option<Reject>` 是**判死依据**（评审 I-1）：只有平台明确说了"这条写不进去"
    /// 的族（`NotWritable` / `Permanent`）才能让 edit 把 msg_id 标成不可用。传输层失败
    /// 与 token 端点自己失败在这里是 `None`——一次网络抖动就把本来可编辑的卡片永久判死，
    /// 之后每帧 flush 零请求直接拒、基座随即发新消息，正是 §2 反目标。
    Rejected(AgentError, Option<Reject>),
}

impl FeishuPlatformAdapter {
    /// **节流面 1**：取该 chat 的令牌桶，没有就按 `config.throttle` 懒建。
    ///
    /// `SendLimiter` 不是 `Clone` ⇒ 存 `Arc`。一 chat 一配额域，对齐 C8"同一用户 /
    /// 同一群组 5 QPS"。接口级的 1000 次/分是全应用共享的，本地不建模（真撞到走
    /// `x-ogw-ratelimit-reset` 起冷却）。
    ///
    /// 这张表按 chat 增长，收口在 [`SEND_LIMITER_IDLE_MS`] + [`SEND_LIMITER_CAP`] 之内
    /// （`dedup::SeenEvents` 的窗口 + 容量口径，不是塞一个 LRU）：判据是"闲了多久"，
    /// 命中即续命，所以一个一直在发的会话永远不会被自己的老建表时刻挤掉。
    /// **读路径不经过这里**（`outbound_state` 只看已有条目），一次快照不会把表撑大。
    async fn send_limiter(&self, chat_id: &str) -> Arc<SendLimiter> {
        let mut map = self.send_limiters.lock().await;
        let now = now_ms();
        if let Some(slot) = map.get_mut(chat_id) {
            slot.last_used_ms = now;
            return Arc::clone(&slot.limiter);
        }
        let limiter = Arc::new(SendLimiter::new(self.config.throttle.clone()));
        map.insert(
            chat_id.to_string(),
            LimiterSlot {
                limiter: Arc::clone(&limiter),
                last_used_ms: now,
            },
        );
        prune_by_age(
            &mut map,
            now,
            SEND_LIMITER_IDLE_MS,
            SEND_LIMITER_CAP,
            |slot| slot.last_used_ms,
        );
        limiter
    }

    /// 登记一条出站消息，并顺手把 `outbound_msgs` 收口在窗口 + 容量之内。
    ///
    /// 三个登记点（首卡 / 续卡 / 媒体）都走这里，淘汰纪律因此只有一份。判据是
    /// `created_ms`，理由见该字段的注释——不要换成 `last_edit_ms`。
    async fn remember_outbound_msg(&self, msg_id: String, msg: OutboundMsg) {
        let mut registry = self.outbound_msgs.lock().await;
        registry.insert(msg_id, msg);
        prune_by_age(
            &mut registry,
            now_ms(),
            OUTBOUND_MSG_WINDOW_MS,
            OUTBOUND_MSG_CAP,
            |m| m.created_ms,
        );
    }

    /// 剥前缀 + 定 `receive_id_type`：`chat:x` → `("chat_id", "x")`，
    /// `user:x` → `("open_id", "x")`。不合规格由 `receive_id_type_for` 报
    /// `InternalError`（它只报长度，不回显 id 值）。
    fn receive_target(chat_id: &str) -> Result<(&'static str, String)> {
        let kind = receive_id_type_for(chat_id)?;
        let id = chat_id.split_once(':').map_or(chat_id, |(_, rest)| rest);
        Ok((kind, id.to_string()))
    }

    /// 本次发送的幂等 uuid：`send_uuid(回合标签, seq)`，**外加一次失败重试的去重**
    /// （评审 I-3）。
    ///
    /// 回合标签取**触发本回合的入站 message_id**，拿不到就回落 chat_id。裁定 3 说的
    /// "同一回合首次发送填 uuid"落在这里：每次 `send` 调用只算**一次**，token 重取的
    /// 那次重试复用同一个串——于是"我们以为失败、其实已送达"的重试会被服务端挡掉，
    /// 而同回合的下一条不同消息因 seq 不同不会被误挡。
    ///
    /// **I-3 补的那一手**：`fetch_add` 是每次调用都前进的，所以基座在"建卡失败后
    /// 再拿同一个正文试一次"时会拿到**新的** uuid —— 那正是幂等键唯一要挡的场景
    /// （POST 到了飞书、回包丢在路上），换个 uuid 就等于让服务端再也挡不住第二张卡。
    /// 于是这里按 chat 记住**上一次失败的** `(正文指纹, uuid)`：同一 chat 再交上同样的
    /// 正文就复用那个 uuid；换了正文就换新 uuid。
    ///
    /// 只在**失败**后保留（[`FeishuPlatformAdapter::note_create_failure`] /
    /// [`FeishuPlatformAdapter::clear_create_failure`]）：成功了还留着，下一回合
    /// 同样两个字的消息（比如用户连发两次"在吗"）会被服务端当成重复直接丢弃，
    /// 用户看到的就是"机器人没回第二句"。
    async fn next_send_uuid_for(&self, chat_id: &str, fingerprint: Option<u64>) -> String {
        let remembered = match fingerprint {
            None => None,
            Some(fp) => self
                .failed_creates
                .lock()
                .await
                .get(chat_id)
                .filter(|(prev, _)| *prev == fp)
                .map(|(_, uuid)| uuid.clone()),
        };
        if let Some(uuid) = remembered {
            return uuid;
        }
        let turn_tag = self
            .reply_msg_id(chat_id)
            .await
            .unwrap_or_else(|| chat_id.to_string());
        let seq = self.send_seq.fetch_add(1, Ordering::Relaxed) % SEND_SEQ_MODULUS;
        send_uuid(&turn_tag, seq)
    }

    /// 正文指纹：**送进闸门的那个正文字符串**的 FNV-1a 64。
    ///
    /// 不用整条请求体——请求体里含 uuid 本身，先有鸡还是先有蛋。正文字符串在
    /// 同一 chat + 同一 `at` 前缀下唯一决定卡片内容，够定位"是不是同一次没送出去的发送"。
    fn body_fingerprint(text: &str) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in text.bytes() {
            h = (h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3);
        }
        h
    }

    /// 记下一次**失败**的建卡尝试，让同正文的重试复用同一个 uuid（I-3）。
    async fn note_create_failure(&self, chat_id: &str, fingerprint: u64, uuid: &str) {
        self.failed_creates
            .lock()
            .await
            .insert(chat_id.to_string(), (fingerprint, uuid.to_string()));
    }

    /// 建卡成功 ⇒ 清掉那条待重试记录（见 [`Self::next_send_uuid_for`] 的"只在失败后保留"）。
    async fn clear_create_failure(&self, chat_id: &str) {
        self.failed_creates.lock().await.remove(chat_id);
    }

    /// 本次发送的幂等 uuid（无正文上下文时的旧口子：媒体出站用它，不参与 I-3 去重）。
    async fn next_send_uuid(&self, chat_id: &str) -> String {
        self.next_send_uuid_for(chat_id, None).await
    }

    /// 群聊出站的 @ 前缀（设计 §6.3 群聊形态）。单聊（`user:`）返回空串。
    ///
    /// **只在发送时调用一次**，结果存进该 msg_id 的登记项，编辑时逐字复用：PATCH 是
    /// 整卡替换，edit 不拼前缀会把已发出的 @ 抹掉；而 edit 时重查 `last_inbound_msg`
    /// 又会在"期间同会话又来了新消息"时 @ 错人。
    async fn group_at_prefix(&self, chat_id: &str) -> String {
        if !chat_id.starts_with("chat:") {
            return String::new();
        }
        let open = self
            .last_inbound_msg
            .lock()
            .await
            .get(chat_id)
            .and_then(|r| r.sender_open_id.clone());
        match open {
            Some(open) if is_safe_at_id(&open) => format!("<at id={open}></at>\n"),
            // 没登记到发送者（宿主主动推送、事件缺 open_id、或映射填的 "unknown"）：
            // 正常路径，不 @。
            Some(_) | None => String::new(),
        }
    }

    /// 带 token 发一次请求并把响应**分族**返回（token 重取不在这里做）。
    ///
    /// `build` 拿到裸 token、返回装好头的 `RequestBuilder`：重取时必须能**重新构造**
    /// 一次请求（`RequestBuilder` 是一次性消费的），所以这里收闭包而不是收建好的请求。
    async fn fire_once<F>(&self, build: &F, ctx: &RejectCtx<'_>) -> Attempt
    where
        F: Fn(&str) -> reqwest::RequestBuilder,
    {
        let token = match self.tokens.bearer().await {
            Ok(token) => token,
            // token 端点自己失败：`token` 已把它报成 InternalError（带 code + 掩蔽摘要）。
            Err(err) => return Attempt::Rejected(err, None),
        };
        let response = match build(&token).send().await {
            Ok(response) => response,
            Err(e) => {
                // 传输层失败：族未知，绝不能据此判死（评审 I-1）。
                return Attempt::Rejected(
                    internal(format!(
                        "feishu {} request failed: chat_id={} {}",
                        ctx.what, ctx.chat_id, e
                    )),
                    None,
                );
            }
        };
        let status = response.status();
        // 头必须在 body 被消费之前读：`x-ogw-ratelimit-reset` 决定冷却时长（裁定 9）。
        let reset = response
            .headers()
            .get(RATELIMIT_RESET_HEADER)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok());
        // 出站响应体里 `data.body.content` 会**回显整张卡片**（可达 30KB），所以用出站
        // 档而不是 512：截断会让 JSON 解析失败、`data.message_id` 拿不到，而那条消息其实
        // 已经送达 —— 判成失败会让宿主回落**再发一条**（§2 反目标）。
        let mut response = response;
        let raw = read_capped_to(&mut response, OUTBOUND_BODY_READ_CAP).await;
        let parsed = serde_json::from_str::<Value>(&raw).ok();
        let code = parsed
            .as_ref()
            .and_then(|v| v.get("code"))
            .and_then(Value::as_i64)
            .unwrap_or(0);

        if status.is_success() && code == 0 {
            return Attempt::Done(
                parsed
                    .as_ref()
                    .and_then(|v| v.get("data"))
                    .cloned()
                    .unwrap_or(Value::Null),
            );
        }

        let reject = classify_reject(code, status.as_u16(), reset);
        if reject == Reject::TokenInvalid {
            return Attempt::TokenInvalid;
        }
        Attempt::Rejected(
            self.reject_to_agent_error(reject.clone(), code, status.as_u16(), &raw, ctx)
                .await,
            // 带着族出去：调用方要靠它决定"要不要判死"（评审 I-1）。
            Some(reject),
        )
    }

    /// 发一次；`TokenInvalid` 时 `invalidate()` 后**只重取重试一次**（裁定 9）。
    ///
    /// 重试复用**同一个 body 字符串**，因此 uuid 不变 —— 服务端那一小时幂等正好挡掉
    /// "第一次其实已送达"的重复。请求总数可点：最多 2 次 bearer + 2 次业务请求。
    ///
    /// 失败时连带返回**拒绝族**（`None` = 不是平台拒绝：传输层失败 / token 端点自己失败 /
    /// 重取后仍 token 失效）。edit 只用 `NotWritable | Permanent` 判死，其余一律保留
    /// 可编辑性（评审 I-1）。
    pub(crate) async fn send_with_token_retry<F>(
        &self,
        build: F,
        ctx: &RejectCtx<'_>,
    ) -> std::result::Result<Value, Box<(AgentError, Option<Reject>)>>
    where
        F: Fn(&str) -> reqwest::RequestBuilder,
    {
        match self.fire_once(&build, ctx).await {
            Attempt::Done(data) => Ok(data),
            Attempt::Rejected(err, family) => Err(Box::new((err, family))),
            Attempt::TokenInvalid => {
                self.tokens.invalidate();
                match self.fire_once(&build, ctx).await {
                    Attempt::Done(data) => Ok(data),
                    Attempt::Rejected(err, family) => Err(Box::new((err, family))),
                    // 重取后仍被判 token 失效 ⇒ 不是过期，是 token 类型/权限问题
                    // （设计 §6.4："重取后仍报 → 判为 token 类型/权限问题"）。
                    // 这不是"这条写不进去"，不判死。
                    Attempt::TokenInvalid => Err(Box::new((
                        internal(format!(
                            "feishu {} refused: chat_id={} token still invalid after ONE refetch\
                             （凭据类型或权限问题，继续重取不会好）",
                            ctx.what, ctx.chat_id
                        )),
                        None,
                    ))),
                }
            }
        }
    }

    /// 拒绝族 → `AgentError`，外加冷却与日志。**处置互斥**（设计 §6.4）：
    ///
    /// - `RateLimited` → 起冷却（`x-ogw-ratelimit-reset` 优先，没给用配置 cooldown），
    ///   返回 `RateLimited`；
    /// - `Unknown` → 按频控上报**但明说是猜**，同样起冷却；
    /// - `NotWritable` → **非** `RateLimited`（`is_rate_limited()` 必须为 false）：
    ///   等、重启、原样重发同样无效；
    /// - `Permanent` → 我们的拼装/凭据 bug ⇒ `InternalError`，**不重取 token**；
    /// - `TokenInvalid` 走到这里 = 已重取一次仍失败 ⇒ 判 token 类型/权限问题。
    async fn reject_to_agent_error(
        &self,
        reject: Reject,
        code: i64,
        http: u16,
        raw: &str,
        ctx: &RejectCtx<'_>,
    ) -> AgentError {
        // 诊断串只带标签 / id / code / 状态 / 掩蔽摘要；`body_preview` 是唯一入口。
        let diag = format!(
            "feishu {} refused: chat_id={} code {code} HTTP {http} body {}",
            ctx.what,
            ctx.chat_id,
            body_preview(raw)
        );
        match reject {
            Reject::RateLimited { retry_after } => {
                let cooldown = retry_after.unwrap_or(self.config.throttle.cooldown);
                self.arm_cooldown(ctx, cooldown, false).await;
                AgentError::RateLimited {
                    retry_after_secs: Some(cooldown.as_secs()),
                    message: diag,
                }
            }
            Reject::Unknown => {
                let cooldown = self.config.throttle.cooldown;
                self.arm_cooldown(ctx, cooldown, true).await;
                AgentError::RateLimited {
                    retry_after_secs: Some(cooldown.as_secs()),
                    message: format!("{diag}（未识别 code，按频控处理是猜的）"),
                }
            }
            Reject::NotWritable(reason) => {
                warn!("{diag}; not-writable: {reason}");
                // 设计 §6.4 与 CLAUDE.md 的出站分族纪律：**等/重启/原样重发同样无效**
                // 的那一族必须报成 `ConversationNotReady`，不是 `InternalError`。
                // 基座 `flush_in_place` 正是靠这个谓词决定"本回合编辑判死"（评审 I-2）——
                // 报成 InternalError 会被当成瞬态，每帧白撞一次 PATCH。
                AgentError::ConversationNotReady {
                    reason: NotReadyReason::SessionExpired,
                    message: format!("{diag}; not-writable: {reason}"),
                }
            }
            Reject::Permanent(reason) => {
                error!("{diag}; our-bug: {reason}");
                AgentError::InternalError(format!("{diag}; our-bug: {reason}"))
            }
            Reject::TokenInvalid => {
                warn!("{diag}; token-invalid-after-refetch");
                AgentError::InternalError(format!("{diag}; token still invalid"))
            }
        }
    }

    /// 起冷却，并且**只在起了一条新冷却时** warn 一次。
    async fn arm_cooldown(&self, ctx: &RejectCtx<'_>, cooldown: Duration, guessed: bool) {
        if !ctx.arms_send_bucket {
            // 这条拒绝来自不共享配额域的路径（目前只有 PATCH 编辑）。冷却那个桶会让
            // 一次密集的卡片刷新顺带禁掉后续答案的发送——正是裁定 4 要避免的串面。
            return;
        }
        let limiter = self
            .send_limiters
            .lock()
            .await
            .get(ctx.chat_id)
            .map(|slot| Arc::clone(&slot.limiter));
        let Some(limiter) = limiter else {
            // 桶还没建（例如还没 reserve 就被拒）：没有本地配额域可冷却。下一次真发送
            // 再撞 429 时会建桶并起冷却，服务端该告诉我们的时刻我们已经读过了。
            return;
        };
        if !limiter.note_throttled(cooldown) {
            return;
        }
        warn!(
            "feishu: {}被限频，起本进程冷却 {}s（本地节流建议，不是服务端恢复时刻）{}: chat_id={}",
            ctx.what,
            cooldown.as_secs(),
            if guessed {
                "（code 未识别，判定是猜的）"
            } else {
                ""
            },
            ctx.chat_id,
        );
    }

    /// 出站卡片的共同路径：节流 → 组请求体（两道字节闸门）→ 发送（token 失效重取一次）
    /// → **装不下的尾巴改发续卡**（评审 C-1）。
    ///
    /// `mode` 决定必达（`Final`，排队到 `max_wait` 后 `RateLimited`）还是可丢
    /// （`BestEffort`，拿不到额度立刻 `Ok(None)` 且**零请求**，裁定 3/4）。
    pub(crate) async fn send_card(
        &self,
        chat_id: &str,
        text: &str,
        mode: WaitMode,
    ) -> Result<Option<SendResult>> {
        let (id_type, receive_id) = Self::receive_target(chat_id)?;
        let limiter = self.send_limiter(chat_id).await;
        if let Err(err) = limiter.reserve(mode, &self.shutdown).await {
            return match mode {
                WaitMode::Final => Err(throttle_to_agent_error(err, chat_id)),
                WaitMode::BestEffort => {
                    debug!("feishu: 可丢出站被节流跳过 chat_id={chat_id}: {err}");
                    Ok(None)
                }
            };
        }

        let at_prefix = self.group_at_prefix(chat_id).await;
        let fingerprint = Self::body_fingerprint(text);
        let uuid = self.next_send_uuid_for(chat_id, Some(fingerprint)).await;
        // 请求体**必须**由 outbound_budget 产出（裁定 6）：L1 收紧、at 前缀、
        // L2 终闸回退重切全在那一个函数里，手搓 json! 会让 147/365 变成假精度。
        let caps = Self::capabilities();
        let (body, card_text) =
            outbound_budget::bounded_card_body(&caps, &at_prefix, text, |content| {
                outbound_budget::card_request_body_for(&receive_id, content, &uuid)
            });

        let sent = wire_fingerprint(&body);
        let msg_id = match self.post_card(chat_id, id_type, &body).await {
            Ok(id) => {
                // 建卡成功 ⇒ 这条 chat 不再有"待复用的失败 uuid"。
                self.clear_create_failure(chat_id).await;
                id.unwrap_or_default()
            }
            Err(e) => {
                // 失败 ⇒ 记下正文指纹与这个 uuid，下一次同样正文的重试复用它（I-3）。
                // 判断不了"POST 到底有没有到飞书"，所以宁可复用（服务端能挡重复），
                // 不可换新（挡不住，用户会看见两张一模一样的卡）。
                self.note_create_failure(chat_id, fingerprint, &uuid).await;
                return Err(e);
            }
        };
        if msg_id.is_empty() {
            // `code == 0` 说明消息**已经送达**，只是我们拿不到 id。谎报失败会让
            // `ChatbotFrontend` 回落再发一条（§2 反目标），所以报成功 + 空 id；
            // 不登记 ⇒ 后续 edit 命中"未知 id"分支，零请求拒掉。
            warn!("feishu: 发送成功但响应没有 data.message_id，本条无法原地更新");
            note_undelivered(
                &at_prefix,
                &card_text,
                text,
                &caps,
                chat_id,
                "本条拿不到 id",
            );
            return Ok(Some(SendResult { msg_id }));
        }
        let mut registered = OutboundMsg::new(OutboundKind::Card, at_prefix.clone());
        // 建卡那一次上线的就是这个体，记下来。（POST 信封与 PATCH 信封不同串，
        // 所以这条只在"同一张卡后续又 POST 同体"时命中，去重的主要战场还是 PATCH。）
        registered.last_wire = Some(sent);
        self.remember_outbound_msg(msg_id.clone(), registered).await;
        self.deliver_overflow(chat_id, &msg_id, &at_prefix, &card_text, text)
            .await;
        Ok(Some(SendResult { msg_id }))
    }

    /// POST 一张卡的请求体，返回平台的 `message_id`（`None` = 响应里没有）。
    ///
    /// 从 [`Self::send_card`] 里分出来给续卡复用：token 重取、拒绝族、冷却接线只有一份，
    /// 抄第二份就必然漂移。**不占 per-chat 额度**——调用方负责（续卡走
    /// [`Self::post_continuation_card`] 那一手）。
    async fn post_card(&self, chat_id: &str, id_type: &str, body: &str) -> Result<Option<String>> {
        let url = format!(
            "{}?receive_id_type={id_type}",
            messages_url(&self.config.domain)
        );
        let ctx = RejectCtx {
            what: "send",
            chat_id,
            arms_send_bucket: true,
        };
        let data = self
            .send_with_token_retry(
                |token| {
                    self.http
                        .post(&url)
                        .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
                        .header(reqwest::header::CONTENT_TYPE, JSON_CONTENT_TYPE)
                        .body(body.to_string())
                },
                &ctx,
            )
            .await
            .map_err(|b| b.0)?;
        Ok(data
            .get("message_id")
            .and_then(Value::as_str)
            .map(str::to_string))
    }

    /// PATCH 一张已登记卡的请求体：per-message 节拍（节流面 2）+ 拒绝族判死（裁定 5）。
    ///
    /// 同样是从 [`Self::send_card`] / [`Self::edit_card`] 抽出来复用的下半段。
    async fn patch_card(&self, chat_id: &str, msg_id: &str, body: &str) -> Result<()> {
        let now = now_ms();
        let (prev, already) = {
            let registry = self.outbound_msgs.lock().await;
            let msg = registry.get(msg_id);
            (
                msg.map_or(0, |m| m.last_edit_ms),
                // 评审 M-1：与上一次**成功发出**的请求体逐字节相同 ⇒ 这次 PATCH 没有
                // 任何可见效果，直接跳过（零请求）。判定在适配器，因为只有它知道自己
                // 往线上写了什么；基座侧的"回合收尾再刷一次全文"是无辜的。
                msg.and_then(|m| m.last_wire) == Some(wire_fingerprint(body)),
            )
        };
        if already {
            debug!(
                "feishu: PATCH 内容与上一次成功的那帧逐字节相同，跳过（零请求）: msg_id={msg_id}"
            );
            return Ok(());
        }
        let slot = reserve_edit_slot(prev, now, self.config.edit_min_interval);
        if let Some(backlog) = edit_backlog(prev, now, self.config.edit_min_interval) {
            if sleep_or_shutdown(backlog, &self.shutdown).await {
                return Err(internal(
                    "feishu: edit wait cancelled by shutdown（进程在下线，不是平台限流）"
                        .to_string(),
                ));
            }
        }
        self.outbound_msgs
            .lock()
            .await
            .entry(msg_id.to_string())
            .and_modify(|m| m.last_edit_ms = slot);

        let url = message_url(&self.config.domain, msg_id);
        let ctx = RejectCtx {
            what: "edit",
            chat_id,
            // 编辑的 429 说的是"这张卡片刷太快"，与"能不能往这个会话发新消息"不同域。
            arms_send_bucket: false,
        };
        let result = self
            .send_with_token_retry(
                |token| {
                    self.http
                        .patch(&url)
                        .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
                        .header(reqwest::header::CONTENT_TYPE, JSON_CONTENT_TYPE)
                        .body(body.to_string())
                },
                &ctx,
            )
            .await;
        match result {
            Ok(_) => {
                let fp = wire_fingerprint(body);
                self.outbound_msgs
                    .lock()
                    .await
                    .entry(msg_id.to_string())
                    .and_modify(|m| m.last_wire = Some(fp));
                Ok(())
            }
            Err(boxed) => {
                let (err, family) = *boxed;
                if matches!(
                    family,
                    Some(Reject::NotWritable(_)) | Some(Reject::Permanent(_))
                ) {
                    self.outbound_msgs
                        .lock()
                        .await
                        .entry(msg_id.to_string())
                        .and_modify(|m| m.kind = OutboundKind::Unusable);
                }
                Err(err)
            }
        }
    }

    /// **评审 C-1 的收口**：首张卡装不下的尾巴，按同一套闸门继续送成续卡。
    ///
    /// 首卡那条链上的第 `i` 张续卡记在 `OutboundMsg::continuations[i]`：已有就 PATCH
    /// （一次回合反复 flush 只长出一列卡，不会每 flush 再 POST 一列，§2 反目标），
    /// 缺了才 POST 新卡。续卡**不带 at 前缀**（@ 只属于回答的那张卡）。
    /// 上限 `MAX_TURN_CARDS - 1` 张，触顶剩下的标量 `warn!` 点名，绝不静默。
    async fn deliver_overflow(
        &self,
        chat_id: &str,
        head: &str,
        at_prefix: &str,
        card_text: &str,
        text: &str,
    ) {
        let caps = Self::capabilities();
        let Some(mut pending) = outbound_budget::undelivered(at_prefix, card_text, text, &caps)
        else {
            return;
        };
        // 续卡是**新消息**，要寻址、要 POST 信封，所以这里自己解一次 receive_target
        // （不从调用方透传：那会把 `deliver_overflow` 推到 8 个参数）。
        let (id_type, receive_id) = match Self::receive_target(chat_id) {
            Ok(v) => v,
            Err(e) => {
                warn!("feishu: 续卡无法定位收件方，尾巴没送: chat_id={chat_id} {e}");
                return;
            }
        };
        let chain = self
            .outbound_msgs
            .lock()
            .await
            .get(head)
            .map(|m| m.continuations.clone())
            .unwrap_or_default();
        warn!(
            "feishu: 回合正文超出单卡预算，{} 标量改发续卡: chat_id={chat_id} head={head}",
            pending.chars().count()
        );

        // 只有"某张卡没发出去"才会提前 break；跑满区间而仍有尾巴，才是真正的卡数不够。
        let mut bailed_out_early = false;
        for slot in 0..outbound_budget::MAX_TURN_CARDS.saturating_sub(1) {
            let src = format!("{}{pending}", outbound_budget::CONTINUATION_PREFIX);
            let existing = chain.get(slot).cloned();
            let (body, shipped) = match &existing {
                Some(_) => outbound_budget::bounded_card_body(&caps, "", &src, |content| {
                    outbound_budget::card_edit_request_body(content)
                }),
                None => {
                    let uuid = self.next_send_uuid(chat_id).await;
                    outbound_budget::bounded_card_body(&caps, "", &src, |content| {
                        outbound_budget::card_request_body_for(&receive_id, content, &uuid)
                    })
                }
            };
            let alive = match &existing {
                Some(id) => match self.patch_card(chat_id, id, &body).await {
                    Ok(()) => Some(id.clone()),
                    Err(e) => {
                        warn!("feishu: 续卡 PATCH 失败，尾巴留在回合里: chat_id={chat_id} {e}");
                        None
                    }
                },
                None => self.post_continuation_card(chat_id, id_type, &body).await,
            };
            let Some(id) = alive else {
                bailed_out_early = true;
                break;
            };
            if existing.is_none() {
                self.outbound_msgs
                    .lock()
                    .await
                    .entry(head.to_string())
                    .and_modify(|m| m.continuations.push(id.clone()));
            }
            pending = outbound_budget::undelivered("", &shipped, &src, &caps).unwrap_or_default();
            if pending.is_empty() {
                return;
            }
        }
        if !pending.trim().is_empty() {
            // 两种成因分开报，否则运维会顺着"超过 N 张卡"去调上限，而真因是某张卡没发出去。
            if bailed_out_early {
                warn!(
                    "feishu: 续卡在发满之前就跳出（POST/PATCH 失败），剩余 {} 标量放不下（已丢弃，G2 终态不完整）: chat_id={chat_id}",
                    pending.chars().count()
                );
            } else {
                warn!(
                    "feishu: 回合正文超过 {} 张卡，仍有 {} 标量放不下（已丢弃，G2 终态不完整）: chat_id={chat_id}",
                    outbound_budget::MAX_TURN_CARDS,
                    pending.chars().count()
                );
            }
        }
    }

    /// 续卡的 POST：先占 per-chat 额度（续卡是**新消息**，与首卡同一配额域，C8），
    /// 再发出去并登记成可编辑卡片。额度拿不到 / 平台报错 ⇒ `None`，调用方就此收手
    /// （回合已经看得见一半，为一根尾巴把必达消息排到 `max_wait` 后炸 ❌ 更糟）。
    async fn post_continuation_card(
        &self,
        chat_id: &str,
        id_type: &str,
        body: &str,
    ) -> Option<String> {
        let limiter = self.send_limiter(chat_id).await;
        if limiter
            .reserve(WaitMode::BestEffort, &self.shutdown)
            .await
            .is_err()
        {
            warn!("feishu: 续卡被 per-chat 预算挡住，这一张没发出去: chat_id={chat_id}");
            return None;
        }
        let id = self.post_card(chat_id, id_type, body).await.ok()??;
        if id.is_empty() {
            return None;
        }
        // 登记成 Card（续卡同样是卡片，下一次 flush 要能 PATCH 它）；没有 at 前缀。
        self.remember_outbound_msg(
            id.clone(),
            OutboundMsg::new(OutboundKind::Card, String::new()),
        )
        .await;
        Some(id)
    }

    /// 媒体出站（image / file）的发送体。正文只是一个资源 key（几十字节），
    /// 撞不到 30000，所以不进字节预算，但**照样走 per-chat 令牌桶**——它和卡片
    /// 共用同一个"向同一会话发消息"的配额域（C8）。
    async fn send_content(
        &self,
        chat_id: &str,
        msg_type: &str,
        content_json: &str,
    ) -> Result<SendResult> {
        let (id_type, receive_id) = Self::receive_target(chat_id)?;
        let limiter = self.send_limiter(chat_id).await;
        limiter
            .reserve(WaitMode::Final, &self.shutdown)
            .await
            .map_err(|e| throttle_to_agent_error(e, chat_id))?;

        let uuid = self.next_send_uuid(chat_id).await;
        let body =
            outbound_budget::media_request_body_for(&receive_id, msg_type, content_json, &uuid);
        let url = format!(
            "{}?receive_id_type={id_type}",
            messages_url(&self.config.domain)
        );
        let ctx = RejectCtx {
            what: "send",
            chat_id,
            arms_send_bucket: true,
        };
        let data = self
            .send_with_token_retry(
                |token| {
                    self.http
                        .post(&url)
                        .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
                        .header(reqwest::header::CONTENT_TYPE, JSON_CONTENT_TYPE)
                        .body(body.clone())
                },
                &ctx,
            )
            .await
            .map_err(|b| b.0)?;

        let msg_id = data
            .get("message_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if msg_id.is_empty() {
            warn!("feishu: 媒体消息已送达但响应没有 data.message_id");
            return Ok(SendResult { msg_id });
        }
        // 登记成非卡片：飞书没有媒体消息的原地更新接口，edit 会零请求拒掉。
        self.remember_outbound_msg(
            msg_id.clone(),
            OutboundMsg::new(OutboundKind::Media, String::new()),
        )
        .await;
        Ok(SendResult { msg_id })
    }
}

/// 出站的 inherent 实现：`platform.rs` 的 trait impl 转发到这里，让"出站面"整体只住在一个
/// 文件里。
impl FeishuPlatformAdapter {
    /// 原地编辑卡片。**绝不回落成 send**（§2 反目标），走**节流面 2**
    /// （per-message 节拍），**从不碰 per-chat 令牌桶**（裁定 4/5）。
    /// 适配器**主动拒绝编辑**时交给宿主的错误：一律是"这条写不进去"族
    /// （`is_conversation_not_ready() == true`、`is_rate_limited() == false`）。
    ///
    /// 这三个分支（未知 id / 媒体消息 / 已判死）的共同点是"再试一万次也不会变成可写"，
    /// 所以它们必须落进基座 `flush_in_place` 认得的那一族（评审 I-2）——报成
    /// `InternalError` 会被当成瞬态，基座就每帧都来撞一次零请求的拒绝。
    fn edit_refused(chat_id: &str, detail: String) -> AgentError {
        AgentError::ConversationNotReady {
            reason: NotReadyReason::SessionExpired,
            message: format!("feishu: edit refused: chat_id={chat_id} {detail}"),
        }
    }

    pub(crate) async fn edit_card(&self, chat_id: &str, msg_id: &str, text: &str) -> Result<()> {
        let at_prefix = {
            let registry = self.outbound_msgs.lock().await;
            match registry.get(msg_id) {
                // 未知 id：我们没发过它。不猜形态、不打 PATCH（会撞 230071），
                // 也**绝不**因此发一条新消息。
                None => {
                    return Err(Self::edit_refused(
                        chat_id,
                        "msg_id 不是本适配器发出的（未知 id 一律拒绝编辑）".to_string(),
                    ));
                }
                Some(msg) if msg.kind == OutboundKind::Media => {
                    // 这条从来就不是卡片，不是"被判死"——文案要说清原因，否则运维会去查
                    // 一个根本不存在的拒绝码。
                    return Err(Self::edit_refused(
                        chat_id,
                        format!(
                            "msg_id={msg_id} 是媒体消息（image/file），飞书没有媒体消息的原地更新接口"
                        ),
                    ));
                }
                Some(msg) if msg.kind == OutboundKind::Unusable => {
                    return Err(Self::edit_refused(
                        chat_id,
                        format!("msg_id={msg_id} 编辑已被判死（不可写/永久族），本条不再发 PATCH"),
                    ));
                }
                Some(msg) => msg.at_prefix.clone(),
            }
        };

        // 编辑信封（只有 content 一个键）复用同一个 bounded 生产者：C7 说编辑的体积上限
        // 与发送一致，所以 L1/L2 两道闸门一步都不能省。at 前缀逐字复用上次的值。
        let caps = Self::capabilities();
        let (body, card_text) =
            outbound_budget::bounded_card_body(&caps, &at_prefix, text, |content| {
                outbound_budget::card_edit_request_body(content)
            });
        self.patch_card(chat_id, msg_id, &body).await?;

        // 首张卡装不下的尾巴改发续卡（评审 C-1）。失败只 `warn!`：首卡的 PATCH 已经落地，
        // 把尾巴的投递问题升级成"整次 edit 失败"会让基座误判这张卡写不进去。
        self.deliver_overflow(chat_id, msg_id, &at_prefix, &card_text, text)
            .await;
        Ok(())
    }

    /// 上传媒体换资源 key（C12）。图片走 `/im/v1/images`（`image_type` + `image`），
    /// 文件走 `/im/v1/files`（`file_type=stream` + **`file_name` 必发** + `file`）。
    pub(crate) async fn upload_media(
        &self,
        chat_id: &str,
        file_path: &str,
        media_type: &str,
    ) -> Result<UploadResult> {
        let is_image = media_type == "image";
        let (endpoint, key_field) = if is_image {
            (images_url(&self.config.domain), "image_key")
        } else {
            (files_url(&self.config.domain), "file_key")
        };

        // C12 本地预检：超限的媒体**一个请求都不发**——不拦的后果是"12MB 的图先完整
        // 上传再被飞书拒"，白烧上行带宽与用户等待，结局仍是同一个错误。限额口径：
        // 图片 = [`IMAGE_UPLOAD_MAX_BYTES`]（10MB）；文件 = `capabilities().max_upload_size`
        // （30MB，C13——caps 那个字段的生产消费者就是这里，别再抄一份 30MB 字面量）。
        // metadata 读不到（不存在/无权限）不在此处报错，让下面的 `fs::read` 走既有错误路径。
        let limit = if is_image {
            IMAGE_UPLOAD_MAX_BYTES
        } else {
            <Self as PlatformAdapter>::capabilities().max_upload_size
        };
        if let Ok(meta) = tokio::fs::metadata(file_path).await {
            if meta.len() > limit {
                return Err(internal(format!(
                    "feishu: {}体积超过上传限额（{}B > {}B），未发送上传请求（C12）",
                    if is_image { "图片" } else { "文件" },
                    meta.len(),
                    limit
                )));
            }
        }

        // `Form::file` 在 reqwest 里挂在 `stream` feature 上，本 workspace 没开；
        // 所以自己读字节再用 `Part::bytes`（顺带让"重取 token 后重建 multipart"成为可能，
        // Form 是一次性消费的）。
        let bytes = tokio::fs::read(file_path)
            .await
            .map_err(|e| internal(format!("feishu: 读上传文件失败: {e}")))?;
        let name = std::path::Path::new(file_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file")
            .to_string();
        let name = crate::media::sanitize_filename(&name);
        let field = if is_image { "image" } else { "file" };

        let ctx = RejectCtx {
            what: if is_image {
                "upload-image"
            } else {
                "upload-file"
            },
            chat_id,
            // 上传配额（C12，按 app/按资源）与"能不能往这个会话发消息"（C1/C11）**不同域**：
            // 一次图片上传被频控不代表该会话该进冷却，否则传一张大图会顺带掐掉这个群的
            // 文本回复。与 edit 同一处置理由（裁定 4 的两面隔离）。
            arms_send_bucket: false,
        };
        let data = self
            .send_with_token_retry(
                |token| {
                    let mut form = reqwest::multipart::Form::new().part(
                        field,
                        reqwest::multipart::Part::bytes(bytes.clone()).file_name(name.clone()),
                    );
                    form = if is_image {
                        form.text("image_type", "message".to_string())
                    } else {
                        // C12：`file_name` 是必填字段，缺了平台直接拒。
                        form.text("file_type", "stream".to_string())
                            .text("file_name", name.clone())
                    };
                    self.http
                        .post(&endpoint)
                        .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
                        .multipart(form)
                },
                &ctx,
            )
            .await
            .map_err(|b| b.0)?;

        let key = data
            .get(key_field)
            .and_then(Value::as_str)
            .unwrap_or_default();
        if key.is_empty() {
            return Err(internal(format!(
                "feishu: 上传成功但响应没有 {key_field}（chat_id={chat_id}）"
            )));
        }
        debug!("feishu: 上传完成 type={media_type} key={key}");
        // 设计 §6.3：`url` 也放 key —— `send_file` 工具会把 `upload_result.url` 当
        // `file_url` 传回 `send_media_message`，而那边要的是资源 key 不是可访问地址。
        Ok(UploadResult {
            file_id: key.to_string(),
            url: key.to_string(),
        })
    }

    /// 发媒体消息。`file_url` 装的是 [`Self::upload_media`] 返回的 key（同 QQ 的
    /// `file_info` 口径）；非本 bot 上传的 key 会撞 `230017`（C12）。
    pub(crate) async fn send_media_card(
        &self,
        chat_id: &str,
        file_url: &str,
        _file_name: &str,
        media_type: &str,
    ) -> Result<SendResult> {
        let (msg_type, content) = if media_type == "image" {
            ("image", build_image_content(file_url))
        } else {
            ("file", build_file_content(file_url))
        };
        self.send_content(chat_id, msg_type, &content).await
    }
}

impl FeishuPlatformAdapter {
    /// **出站预算可见性**（约定见 `robit-chatbot/src/adapter.rs` trait 文档：强制发送
    /// 预算的适配器必须把它做成 inherent async method，而不是带默认实现的 trait 方法——
    /// 默认实现会让装饰器漏转发变成"静默报告没有预算"）。
    ///
    /// 回答的是宿主的"这个会话现在能推吗、还要等多久"。**只读不建**：没有该 chat 的桶
    /// 就说明还没发过消息，返回配置面 + 零占用，而不是顺手往表里塞一条。
    pub async fn outbound_state(&self, chat_id: &str) -> OutboundState {
        let cfg = &self.config.throttle;
        let base = OutboundState {
            enabled: cfg.enabled,
            cooling_down: false,
            cooldown_remaining_ms: 0,
            window_used: 0,
            window_capacity: cfg.window_sends,
            window_len_ms: cfg.window_len.as_millis() as u64,
        };
        let limiter = match self.send_limiters.lock().await.get(chat_id) {
            Some(slot) => Arc::clone(&slot.limiter),
            None => return base,
        };
        OutboundState {
            enabled: cfg.enabled,
            cooling_down: limiter.is_cooling_down(),
            cooldown_remaining_ms: limiter
                .cooldown_remaining()
                .unwrap_or(Duration::ZERO)
                .as_millis() as u64,
            window_used: limiter.window_usage().await,
            window_capacity: cfg.window_sends,
            window_len_ms: cfg.window_len.as_millis() as u64,
        }
    }
}

#[cfg(test)]
mod tests {
    use robit_chatbot::adapter::PlatformCaps;
    use robit_chatbot::throttle::ThrottleConfig;
    use serde_json::json;
    use wiremock::matchers::{method, path, path_regex};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use crate::config::FeishuConfig;
    use crate::platform::tests::{fake_feishu, feishu_config, TempDir};
    use crate::platform::InboundRef;

    use super::*;

    // ===================================================== 出站 send / edit

    /// 把 `feishu_config` 调成"只留节拍、别把用例拖慢"的出站预算：
    /// `min_interval = 0` + 大窗口 ⇒ `reserve` 一律立刻通过，节流相关的断言
    /// 交给专门的用例（它们自带小间隔配置）。
    fn unthrottled_config(domain: &str) -> FeishuConfig {
        FeishuConfig {
            throttle: ThrottleConfig {
                enabled: true,
                min_interval: Duration::ZERO,
                window_sends: 1_000,
                window_len: Duration::from_secs(3_600),
                cooldown: Duration::from_secs(15),
                max_wait: Duration::from_millis(50),
            },
            ..feishu_config(domain)
        }
    }

    /// 出站发送用的适配器：`domain` 指向假飞书，媒体目录指向临时目录。
    fn outbound_adapter(server: &MockServer) -> Arc<FeishuPlatformAdapter> {
        FeishuPlatformAdapter::for_test_media(
            unthrottled_config(&server.uri()),
            std::env::temp_dir().join("robit-feishu-t10-unused"),
            1 << 20,
        )
    }

    /// 假飞书回一条成功的新消息 id。
    async fn mock_send_ok(server: &MockServer, msg_id: &str) {
        Mock::given(method("POST"))
            .and(path("/open-apis/im/v1/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "code": 0, "msg": "success", "data": { "message_id": msg_id }
            })))
            .mount(server)
            .await;
    }

    /// 抓出站 HTTP 请求（token 端点那条不算）。
    async fn outbound_requests(
        server: &MockServer,
        path_part: &str,
    ) -> Vec<(String, String, String)> {
        server
            .received_requests()
            .await
            .expect("有请求记录")
            .iter()
            .filter(|r| !r.url.path().contains("tenant_access_token"))
            .filter(|r| r.url.path().contains(path_part))
            .map(|r| {
                (
                    r.method.to_string(),
                    r.url.to_string(),
                    String::from_utf8_lossy(&r.body).into_owned(),
                )
            })
            .collect()
    }

    /// 登记一条入站触发消息，让出站路径拿得到"这条 chat 的最近触发者"。
    async fn record_trigger(
        adapter: &FeishuPlatformAdapter,
        chat_id: &str,
        msg_id: &str,
        open: &str,
    ) {
        adapter.last_inbound_msg.lock().await.insert(
            chat_id.to_string(),
            InboundRef::new(Some(msg_id), Some(open)),
        );
    }

    /// **I-2 的生产者半边**：飞书的"写不进去"族必须报成 `ConversationNotReady`，
    /// 基座 `flush_in_place` 才认得它（报成 `InternalError` 会被当瞬态，每帧白撞一次）。
    ///
    /// 断言的比较对象是 `AgentError` 的两个族谓词，不是错误文案。
    #[tokio::test]
    async fn refused_edits_surface_as_conversation_not_ready() {
        let server = fake_feishu().await;
        let adapter = outbound_adapter(&server);
        // 未登记的 id：零请求拒绝，但族必须是 not-ready（不是 internal、不是限流）。
        let unknown = adapter
            .edit_message("chat:oc_nr", "om_never_1", "x")
            .await
            .expect_err("未知 id 不可编辑");
        assert!(
            unknown.is_conversation_not_ready(),
            "未知 id 的拒绝要说清楚「写不进去」: {unknown:?}"
        );
        assert!(!unknown.is_rate_limited(), "{unknown}");

        // 已判死的卡：同样 not-ready。
        adapter
            .outbound_msgs
            .lock()
            .await
            .insert("om_dead_1".to_string(), OutboundMsg::unusable());
        let dead = adapter
            .edit_message("chat:oc_nr", "om_dead_1", "x")
            .await
            .expect_err("判死的卡不可编辑");
        assert!(dead.is_conversation_not_ready(), "{dead:?}");

        // 平台真的回不可写码（230002）时，send 侧同样带族出去。
        Mock::given(method("POST"))
            .and(path("/open-apis/im/v1/messages"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "code": 230002, "msg": "Bot should be in the chat"
            })))
            .mount(&server)
            .await;
        let nowrite = adapter
            .send_message("chat:oc_nr", "机器人不在群里")
            .await
            .expect_err("230002 必须报错");
        assert!(
            nowrite.is_conversation_not_ready(),
            "不可写族要能被宿主按族处置: {nowrite:?}"
        );
        assert!(!nowrite.is_rate_limited(), "{nowrite}");
        assert!(nowrite.to_string().contains("not-writable"), "{nowrite}");
        assert!(nowrite.to_string().contains("230002"), "{nowrite}");
    }

    #[tokio::test]
    async fn send_message_creates_card_and_returns_msg_id() {
        let server = fake_feishu().await;
        mock_send_ok(&server, "om_card_1").await;
        let adapter = outbound_adapter(&server);

        let res = adapter
            .send_message("chat:oc_chat", "你好 **世界**")
            .await
            .expect("发送应成功");
        assert_eq!(
            res.msg_id, "om_card_1",
            "返回体 data.message_id 要进 SendResult"
        );

        let reqs = outbound_requests(&server, "/im/v1/messages").await;
        assert_eq!(reqs.len(), 1);
        let (method, url, body) = &reqs[0];
        assert_eq!(method, "POST");
        assert!(
            url.contains("receive_id_type=chat_id"),
            "群聊寻址必须 chat_id: {url}"
        );
        assert!(url.contains("/open-apis/im/v1/messages"), "{url}");
        let parsed: Value = serde_json::from_str(body).expect("请求体是 JSON");
        assert_eq!(
            parsed["msg_type"], "interactive",
            "出站只有卡片一种形态（裁定 3）"
        );
        assert_eq!(parsed["receive_id"], "oc_chat", "前缀必须剥掉: {parsed}");
        // outbound_msgs 登记表：这条 id 是卡片，edit_message 据此才肯 PATCH。
        assert_eq!(
            adapter
                .outbound_msgs
                .lock()
                .await
                .get("om_card_1")
                .map(|m| m.kind),
            Some(OutboundKind::Card),
            "发送成功必须登记 msg_id 的形态"
        );
    }

    #[tokio::test]
    async fn send_message_sets_idempotency_uuid_on_first_send() {
        let server = fake_feishu().await;
        mock_send_ok(&server, "om_uuid").await;
        let adapter = outbound_adapter(&server);
        record_trigger(&adapter, "chat:oc_chat", "om_trigger_1", "ou_sender").await;

        adapter
            .send_message("chat:oc_chat", "第一句话")
            .await
            .expect("发送应成功");

        let body: Value =
            serde_json::from_str(&outbound_requests(&server, "/im/v1/messages").await[0].2)
                .unwrap();
        let uuid = body["uuid"].as_str().unwrap_or_default();
        // 断言的比较对象：uuid 的**回合分量**（`send_uuid` 里 tag 哈希那一段）必须
        // 等于"本回合触发消息的 id"哈希出来的值——即 uuid 是按回合定位的，不是随机串。
        let probe = send_uuid("om_trigger_1", 99_999);
        let expected_prefix = probe.rsplit_once('-').expect("fixture uuid").0;
        let actual_prefix = uuid.rsplit_once('-').unwrap_or(("", "")).0;
        assert_eq!(
            actual_prefix, expected_prefix,
            "uuid 的回合分量必须由触发消息 id 推出: got {uuid}, want {expected_prefix}-N"
        );
        assert!(uuid.starts_with("robit-fs-"), "{uuid}");
        assert!(
            uuid.len() <= 50,
            "飞书 uuid 上限 50 字符，实测 {}",
            uuid.len()
        );
    }

    #[tokio::test]
    async fn edit_uses_patch_and_card_body() {
        let server = fake_feishu().await;
        mock_send_ok(&server, "om_edit").await;
        Mock::given(method("PATCH"))
            .and(path("/open-apis/im/v1/messages/om_edit"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"code": 0, "msg": "success"})),
            )
            .mount(&server)
            .await;
        let adapter = outbound_adapter(&server);

        adapter.send_message("chat:oc_chat", "初稿").await.unwrap();
        adapter
            .edit_message("chat:oc_chat", "om_edit", "改后的**全文**")
            .await
            .expect("编辑应成功");

        let patches = outbound_requests(&server, "/messages/om_edit").await;
        assert_eq!(patches.len(), 1, "编辑必须走 PATCH 且只发一次");
        assert_eq!(patches[0].0, "PATCH", "卡片编辑是 PATCH，不是 PUT");
        let parsed: Value = serde_json::from_str(&patches[0].2).unwrap();
        let keys: Vec<&str> = parsed
            .as_object()
            .expect("对象")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, vec!["content"], "PATCH 体只含 content，实测 {keys:?}");
        let card: Value = serde_json::from_str(parsed["content"].as_str().unwrap()).unwrap();
        assert_eq!(card["config"]["update_multi"], true, "C7 硬要求");
        assert_eq!(
            card["body"]["elements"][0]["content"]
                .as_str()
                .unwrap_or_default()
                .trim(),
            "改后的**全文**",
            "编辑必须是整卡替换成新的全文（不是追加）"
        );
    }

    /// §2 反目标 + 裁定 5 的核心：edit 失败**绝不**回落成 send。
    /// 断言的比较对象是"打到 messages 端点的 POST 次数"——回落 send 就是这里多一条。
    #[tokio::test]
    async fn edit_never_falls_back_to_send() {
        let server = fake_feishu().await;
        mock_send_ok(&server, "om_nofb").await;
        Mock::given(method("PATCH"))
            .and(path("/open-apis/im/v1/messages/om_nofb"))
            .respond_with(
                ResponseTemplate::new(429)
                    .set_body_json(json!({"code": 99991400, "msg": "frequency limit"})),
            )
            .mount(&server)
            .await;
        let adapter = outbound_adapter(&server);

        adapter.send_message("chat:oc_chat", "初稿").await.unwrap();
        let err = adapter
            .edit_message("chat:oc_chat", "om_nofb", "第二稿")
            .await
            .expect_err("PATCH 被拒必须报错");

        let posts = outbound_requests(&server, "/im/v1/messages")
            .await
            .into_iter()
            .filter(|r| r.0 == "POST")
            .count();
        assert_eq!(
            posts, 1,
            "除首条外不得再 POST 新消息（回落 send 会让一个快工具回合炸出十几条）；err={err}"
        );
        assert!(
            err.is_rate_limited(),
            "频控族应当仍可重试（不判死这条消息），got {err}"
        );
        // 频控是瞬态：不得把这条标成"编辑不可用"，否则下一次 flush 也救不回来。
        assert_eq!(
            adapter
                .outbound_msgs
                .lock()
                .await
                .get("om_nofb")
                .map(|m| m.kind),
            Some(OutboundKind::Card),
            "RateLimited 不得改判形态"
        );
    }

    /// 裁定 2/5：未知 msg_id 与媒体消息都拒绝编辑，且**零请求**（不浪费配额也不误发）。
    #[tokio::test]
    async fn edit_refuses_unknown_msg_id_without_any_http() {
        let server = fake_feishu().await;
        Mock::given(method("PATCH"))
            .and(path("/open-apis/im/v1/messages/om_never_sent"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"code": 0})))
            .mount(&server)
            .await;
        let adapter = outbound_adapter(&server);

        let err = adapter
            .edit_message("chat:oc_chat", "om_never_sent", "文本")
            .await
            .expect_err("没发过的 id 不许编辑");
        assert!(!err.is_rate_limited(), "{err}");
        let hits = outbound_requests(&server, "/messages/om_never_sent").await;
        assert!(hits.is_empty(), "拒绝编辑必须是零请求，实发 {hits:?}");
    }

    // ------------------------------------------------ 两个节流面（裁定 4 的核心）

    /// 把配置调成"节流面 1 一占满就立刻拒绝、节流面 2 用真实小间隔"的形态。
    ///
    /// `window_sends = 1` ⇒ 第一条出站占掉唯一额度，之后的 `BestEffort` 立刻被拒。
    /// `edit_min_interval` 取 40ms：够大到让"第二次编辑更早完成"这种回归变红，又不至于
    /// 拖慢套件。**r14 订正**：`now_ms()`/`SendLimiter` 都走 `SystemTime`，`start_paused`
    /// 只推进 tokio 的虚拟时钟，所以这里**不用** pause/advance——精确数值由纯函数用例
    /// `edit_beat_math_is_exact` 钉，真实时间只证"节拍确实生效了"。
    fn tight_budget_config(domain: &str) -> FeishuConfig {
        FeishuConfig {
            throttle: ThrottleConfig {
                enabled: true,
                min_interval: Duration::ZERO,
                window_sends: 1,
                window_len: Duration::from_secs(600),
                cooldown: Duration::from_secs(15),
                max_wait: Duration::from_millis(60),
            },
            edit_min_interval: Duration::from_millis(40),
            // 其余字段（含凭据与回执配置）取自共享夹具，不再逐字段抄一份：
            // 加配置项时这里不该跟着改。
            ..feishu_config(domain)
        }
    }

    fn tight_adapter(server: &MockServer) -> Arc<FeishuPlatformAdapter> {
        FeishuPlatformAdapter::for_test_media(
            tight_budget_config(&server.uri()),
            std::env::temp_dir().join("robit-feishu-t10b-unused"),
            1 << 20,
        )
    }

    /// **这条是"两个节流面互不干扰"的正面证据**。三处独立断言：
    /// 1. 连发 3 次 edit 前后 `outbound_state(A).window_used` **都还是 1**（只算那条
    ///    send）⇒ edit 从不占 per-chat 令牌桶；
    /// 2. 3 次 PATCH 全部落地 ⇒ edit 也没被那个已满的桶挡住；
    /// 3. 同一时刻另一个 chat 的 `BestEffort` send 照样成功 ⇒ 桶按 chat 分域。
    #[tokio::test]
    async fn send_uses_per_chat_budget_and_edit_uses_per_message_beat() {
        let server = fake_feishu().await;
        mock_send_ok(&server, "om_beat").await;
        Mock::given(method("PATCH"))
            .and(path("/open-apis/im/v1/messages/om_beat"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"code": 0})))
            .mount(&server)
            .await;
        let adapter = tight_adapter(&server);

        adapter
            .send_message("chat:ocA", "第一条")
            .await
            .expect("首条必达");
        let before = adapter.outbound_state("chat:ocA").await;
        assert_eq!(before.window_used, 1, "send 应当占一格");
        assert_eq!(before.window_capacity, 1);

        let started = std::time::Instant::now();
        // r14 形状：真实小间隔（40ms）+ `timeout` 包住，用例永不因节拍算错而挂死。
        // 上限给足（10s），慢 CI 也不会误红；下面的 70ms 只是**下界**断言。
        let edits = tokio::time::timeout(Duration::from_secs(10), async {
            let mut last = None;
            for i in 0..3 {
                if let Err(e) = adapter
                    .edit_message("chat:ocA", "om_beat", &format!("第{i}次编辑"))
                    .await
                {
                    last = Some(format!("第 {i} 次编辑不该被满窗口挡住: {e}"));
                    break;
                }
            }
            last
        })
        .await
        .expect("三次编辑不该超时（节拍或 shutdown 接线有问题）");
        if let Some(msg) = edits {
            panic!("{msg}");
        }
        let elapsed = started.elapsed();

        let after = adapter.outbound_state("chat:ocA").await;
        assert_eq!(
            after.window_used, 1,
            "edit 绝不占用 chat 令牌桶：三次编辑后窗口占用必须仍是 send 那一格"
        );
        assert!(
            elapsed >= Duration::from_millis(70),
            "edit_min_interval=40ms，三次串行编辑至少要跨 2 个间隔，实测 {elapsed:?}"
        );
        let patches = outbound_requests(&server, "/messages/om_beat").await;
        assert_eq!(patches.len(), 3, "三次 PATCH 都要真的发出去");

        // 另一个 chat 的桶独立新建，不受 ocA 满窗口影响。
        let other = adapter
            .send_message_best_effort("chat:ocB", "别的会话")
            .await
            .expect("另一个 chat 不该被 ocA 的窗口挡住")
            .expect("新桶有额度，应当发出去");
        assert_eq!(other.msg_id, "om_beat");
        assert_eq!(adapter.outbound_state("chat:ocB").await.window_used, 1);
    }

    /// 节拍判定的纯函数面：250ms 缺省值在这里精确钉死（零时钟依赖）。
    /// 断言的比较对象是 `edit_backlog` / `reserve_edit_slot` 的返回值。
    #[test]
    fn edit_beat_math_is_exact() {
        let min = Duration::from_millis(250);
        // 从未编辑过 ⇒ 不排队（否则首条编辑要白等 250ms）。
        assert_eq!(edit_backlog(0, 1_000_000, min), None, "首次编辑不得排队");
        // 刚编辑过 ⇒ 等满一个间隔。
        assert_eq!(
            edit_backlog(1_000_000, 1_000_000, min),
            Some(Duration::from_millis(250))
        );
        // 间隔已过 ⇒ 不等待。
        assert_eq!(edit_backlog(1_000_000, 1_000_300, min), None);
        // 差一点到点 ⇒ 只补差，不是重新等满 250ms。
        assert_eq!(
            edit_backlog(1_000_000, 1_000_200, min),
            Some(Duration::from_millis(50))
        );

        // 预约值决定串行排队：第二次必须排在第一次 +250ms 之后，
        // 否则连续编辑会挤在同一时刻冲出去（节拍形同不存在）。
        assert_eq!(reserve_edit_slot(0, 1_000_000, min), 1_000_000);
        assert_eq!(reserve_edit_slot(1_000_000, 1_000_000, min), 1_000_250);
        assert_eq!(reserve_edit_slot(1_000_250, 1_000_000, min), 1_000_500);
        // 落后很多时不补历史债，从 now 起算。
        assert_eq!(reserve_edit_slot(1_000_000, 1_010_000, min), 1_010_000);
    }

    #[tokio::test]
    async fn best_effort_returns_none_when_budget_saturated() {
        let server = fake_feishu().await;
        mock_send_ok(&server, "om_be").await;
        let adapter = tight_adapter(&server);

        adapter
            .send_message("chat:oc_be", "必达那条")
            .await
            .expect("第一条占额度");
        let before = outbound_requests(&server, "/im/v1/messages").await;

        let got = adapter
            .send_message_best_effort("chat:oc_be", "进度提示")
            .await
            .expect("预算被占不是错误");
        assert!(
            got.is_none(),
            "BestEffort 额度占满时必须返回 None，got {got:?}"
        );

        let after = outbound_requests(&server, "/im/v1/messages").await;
        assert_eq!(
            after.len(),
            before.len(),
            "返回 None 的那条必须**零请求**（既不排队也不打网络）"
        );
    }

    #[tokio::test]
    async fn rate_limited_response_sets_cooldown_from_reset_header() {
        let server = fake_feishu().await;
        Mock::given(method("POST"))
            .and(path("/open-apis/im/v1/messages"))
            .respond_with(
                ResponseTemplate::new(429)
                    .set_body_json(
                        json!({"code": 99991400, "msg": "request trigger frequency limit"}),
                    )
                    .insert_header("x-ogw-ratelimit-reset", "7"),
            )
            .mount(&server)
            .await;
        let adapter = outbound_adapter(&server);

        let err = adapter
            .send_message("chat:oc_rl", "撞限流")
            .await
            .expect_err("429 必须报错");
        assert!(err.is_rate_limited(), "频控族要报成可重试, got {err}");

        let state = adapter.outbound_state("chat:oc_rl").await;
        assert!(state.cooling_down, "读到 reset 头就必须起冷却");
        assert!(
            state.cooldown_remaining_ms > 0 && state.cooldown_remaining_ms <= 7_000,
            "冷却时长取自 x-ogw-ratelimit-reset=7s，实测 {}ms",
            state.cooldown_remaining_ms
        );

        // 冷却期内再发：必须被**本地桶**拒掉且不再打网络（这是冷却真的生效的证据）。
        let posts_before = outbound_requests(&server, "/im/v1/messages").await.len();
        let second = adapter
            .send_message_best_effort("chat:oc_rl", "冷却期内这条")
            .await
            .expect("BestEffort 被冷却挡住不是错误");
        assert!(second.is_none(), "冷却中应当直接跳过");
        assert_eq!(
            outbound_requests(&server, "/im/v1/messages").await.len(),
            posts_before,
            "冷却期内不得再打 messages 端点"
        );
    }

    #[tokio::test]
    async fn not_writable_error_is_not_rate_limited() {
        let server = fake_feishu().await;
        Mock::given(method("POST"))
            .and(path("/open-apis/im/v1/messages"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "code": 230002,
                "msg": "Bot should be in the chat"
            })))
            .mount(&server)
            .await;
        let adapter = outbound_adapter(&server);

        let err = adapter
            .send_message("chat:oc_nowrite", "机器人不在群里")
            .await
            .expect_err("230002 必须报错");
        // 裁定 5 的硬点：不可写族**不是**限流，宿主不能拿"等一会儿再试"处置它。
        assert!(!err.is_rate_limited(), "230002 绝不能报成可重试: {err}");
        // 评审 I-2：它得是宿主按族处置得用的那一族 —— `ConversationNotReady`
        // （旧实现报 InternalError，基座只会当成瞬态，每帧白撞一次 PATCH）。
        assert!(
            matches!(err, AgentError::ConversationNotReady { .. }),
            "got {err:?}"
        );
        let text = err.to_string();
        assert!(text.contains("230002"), "诊断要带平台 code: {text}");
        assert!(text.contains("chat:oc_nowrite"), "诊断要带 chat_id: {text}");
        assert!(text.contains("not-writable"), "要点明是哪一族: {text}");
        assert!(
            !text.contains("t_canary_token_value"),
            "不得回显 token: {text}"
        );
        assert!(!text.contains("secret_test"), "不得回显 app_secret: {text}");
    }

    // -------------------------------------------------------- 双重闸门与终闸回退断言

    /// **引号密集**的长回复在 §6.5 的 7400 落地后走的是哪一道闸门。
    ///
    /// 早前的真机口径是"14000 个引号能过 L1=28101 却让请求体到 56244B"，那时
    /// `max_message_length` 还是预留值 30000 ⇒ 只能靠 L2 回退重切兜。**7400 落地之后**
    /// 这条路在字符闸门就被砍成 7400 个引号 + `…`：每个引号在卡片 JSON 里要写成 `\"`
    /// 占 2B ⇒ L1 = 101 + 2×7400 = 14901 ≈ 14.9KB，落进 29488 的头寸不触发 L1 收紧；
    /// 卡片串再作为字符串塞进请求体时又被外层转义一次（每个 `\` 与 `"` 各再翻倍）⇒
    /// **L2 = L1 + 147（外层 envelope） + 2×已转义字节数 = 14901 + 147 + 14800 = 29848**，
    /// 等价于设计 §6.3 r5 复算的 `248 + 4×7400 = 29848` < 30000。也就是设计里那道
    /// "一个字符最坏吃 4 字节"的口粮在引号上正好取到等号。—— 这条现在钉的是"**7400 的
    /// 算术真的闭合了引号路径**"（绕过闸门原样发会直接把 L2 顶爆），而 L2 回退重切本身
    /// 在飞书生产 caps 下只剩**控制字符**一条路能撞，见
    /// [`control_char_answer_still_needs_the_l2_recut_at_production_caps`]。
    #[tokio::test]
    async fn escape_dense_answer_is_recut_below_the_wire_limit() {
        let server = fake_feishu().await;
        mock_send_ok(&server, "om_recut").await;
        let adapter = outbound_adapter(&server);
        let text = "\"".repeat(14_000);

        adapter
            .send_message("chat:oc_recut", &text)
            .await
            .expect("发送应成功");

        let received = &outbound_requests(&server, "/im/v1/messages").await[0].2;
        let parsed: Value = serde_json::from_str(received).unwrap();
        let content = parsed["content"].as_str().unwrap();
        assert!(
            !crate::outbound_budget::body_over_limit(received),
            "绕过两道闸门的原样正文会让请求体越过硬限，实测 {}B",
            received.len()
        );
        assert!(
            received.len() > 20_000,
            "夹具得真的贴近上限，否则这条在测\"随便砍砍就过了\": {}",
            received.len()
        );
        assert!(
            content.chars().count() > 1_000,
            "回退把正文砍到没意义了: content={}B",
            content.len()
        );
        // 砍短发生在**正文**上，不是在 envelope 上：正文长度正好是字符闸门的产物
        // （`truncate_to_max` 把最后 1 个字符让给 `…`），且卡片里没有第二道的"已截断"。
        let card: Value = serde_json::from_str(content).unwrap();
        let body = card["body"]["elements"][0]["content"]
            .as_str()
            .unwrap_or_default();
        assert_eq!(
            body.chars().count(),
            PlatformCaps::feishu().max_message_length,
            "字符闸门必须把正文砍到 caps.max_message_length（含末尾的 `…`）"
        );
        assert!(body.ends_with('…'), "字符闸门的标记是 `…`: {body}");
        assert!(
            !body.contains("已截断"),
            "字节闸门不该被触发（L1 已经落进预算）: {body}"
        );
    }

    /// **控制字符是 7400 之后仍能破 L2 的那条路**（设计 §6.3 r5 的保留条件），而且要在
    /// **生产接缝**上验：caps 取 `FeishuPlatformAdapter::capabilities()`（= 基座快照），
    /// 正文一路经 `send_card` → `bounded_card_body` → L2 回退重切。
    ///
    /// 每个控制标量在 L1 占 6B（`\u00XX`）、在外层再占 7B ⇒ 字符闸门砍到 7400 之后
    /// L1 ≈ 44KB 仍超 29488，第二道字节闸门必须接手；只过第二道（贴到 29488）又会让
    /// L2 到 ~34.6KB ⇒ 终闸回退必须再砍一轮。断言的比较对象是**线上请求体的字节数**。
    #[tokio::test]
    async fn control_char_answer_still_needs_the_l2_recut_at_production_caps() {
        let server = fake_feishu().await;
        mock_send_ok(&server, "om_ctl").await;
        let adapter = outbound_adapter(&server);
        let text = "\u{1}".repeat(9_000); // 7400 个控制标量 ⇒ L1 ≈ 44KB，必撞第二道闸门

        adapter
            .send_message("chat:oc_ctl", &text)
            .await
            .expect("控制字符正文也要发出去");

        let received = &outbound_requests(&server, "/im/v1/messages").await[0].2;
        assert!(
            !crate::outbound_budget::body_over_limit(received),
            "L2 回退重切没生效，请求体 {}B 越过硬限",
            received.len()
        );
        // 夹具必须真的把字节闸门顶起来（否则这条退化成"随便砍砍就过了"）：
        // 只过字符闸门的产物 L1 会是 9000×6≈54KB，远超 29488。
        let parsed: Value = serde_json::from_str(received).unwrap();
        let content = parsed["content"].as_str().unwrap();
        assert!(
            content.len()
                <= crate::protocol::CARD_BODY_BYTE_LIMIT
                    - crate::outbound_budget::REQUEST_ENVELOPE_ALLOWANCE,
            "第二道闸门的产物必须落进 L1 预算，实测 {}B",
            content.len()
        );
        let card: Value = serde_json::from_str(content).unwrap();
        let body = card["body"]["elements"][0]["content"]
            .as_str()
            .unwrap_or_default();
        assert!(
            body.contains("已截断"),
            "字节闸门的标记是 TRUNCATION_MARKER（含\"已截断\"），漏了说明没走收紧: {body}"
        );
    }

    /// 超长正文必须在**发出前**被压进卡片字节预算，且留下可见标记。
    ///
    /// §6.5 的 7400 落地后，60_000B 的纯中文正文先撞**字符闸门**（`prepare_outbound`
    /// 在编辑型平台上截断为 `max_message_length` + `…`），产物 L1≈22.3KB 已经在
    /// `L1_BYTE_BUDGET`=29488 之内 ⇒ 第二道字节闸门不再触发（`shrink_to_card_budget`
    /// 的"不需要收紧时原样返回"分支）。所以这里断的是**结果**（在预算内 + 有可见标记），
    /// 标记具体来自哪一道由 `edit_platform` 的截断符口径决定：字符闸门 ⇒ `…`，
    /// 字节闸门 ⇒ `TRUNCATION_MARKER`（含"已截断"，见控制字符那条用例）。
    #[tokio::test]
    async fn oversized_answer_is_byte_bounded_before_send() {
        let server = fake_feishu().await;
        mock_send_ok(&server, "om_big").await;
        let adapter = outbound_adapter(&server);
        let text = "中".repeat(20_000); // 60_000 字节，远超卡片预算

        adapter
            .send_message("chat:oc_big", &text)
            .await
            .expect("超长正文也要发出去，不能报错");

        let received = &outbound_requests(&server, "/im/v1/messages").await[0].2;
        let parsed: Value = serde_json::from_str(received).unwrap();
        let content = parsed["content"].as_str().unwrap();
        assert!(
            content.len() < crate::protocol::CARD_BODY_BYTE_LIMIT,
            "content 字段必须被压到 30000 字节以内，实测 {}B",
            content.len()
        );
        assert!(
            received.len() <= crate::protocol::CARD_BODY_BYTE_LIMIT,
            "整个请求体 {}B",
            received.len()
        );
        // 卡片正文（不是 L1 的 JSON 外壳）：标记与"真的砍短过"都只在这里看得见。
        let card: Value = serde_json::from_str(content).unwrap();
        let body = card["body"]["elements"][0]["content"]
            .as_str()
            .unwrap_or_default();
        assert!(
            body.contains("已截断") || body.ends_with('…'),
            "收紧必须留下可见标记，不能静默吞掉用户的长回复: {body}"
        );
        assert!(
            body.chars().count() < text.chars().count(),
            "卡片正文 {} 字符，输入 {} 字符：没砍短就说明闸门没生效",
            body.chars().count(),
            text.chars().count()
        );
    }

    // ---------------------------------------------------------------- 群聊 @ 形态

    #[tokio::test]
    async fn group_send_prefixes_at_mention() {
        let server = fake_feishu().await;
        mock_send_ok(&server, "om_at").await;
        let adapter = outbound_adapter(&server);
        record_trigger(&adapter, "chat:oc_chat", "om_trigger_1", "ou_sender").await;

        adapter
            .send_message("chat:oc_chat", "答案在这里")
            .await
            .expect("发送应成功");

        let received = &outbound_requests(&server, "/im/v1/messages").await[0].2;
        let parsed: Value = serde_json::from_str(received).unwrap();
        let card: Value = serde_json::from_str(parsed["content"].as_str().unwrap()).unwrap();
        let body = card["body"]["elements"][0]["content"].as_str().unwrap();
        assert!(
            body.starts_with("<at id=ou_sender></at>"),
            "群聊出站必须 @ 回发送者，实测正文开头: {body:?}"
        );
        assert!(body.contains("答案在这里"), "正文不能被前缀挤掉: {body}");
    }

    /// 单聊不加前缀（裁定 8）。断言的比较对象是卡片正文本身。
    #[tokio::test]
    async fn private_send_does_not_prefix_at_mention() {
        let server = fake_feishu().await;
        mock_send_ok(&server, "om_p2p").await;
        let adapter = outbound_adapter(&server);
        record_trigger(&adapter, "user:ou_sender", "om_trigger_1", "ou_sender").await;

        adapter
            .send_message("user:ou_sender", "单聊回复")
            .await
            .expect("发送应成功");

        let received = &outbound_requests(&server, "/im/v1/messages").await[0].2;
        let parsed: Value = serde_json::from_str(received).unwrap();
        assert_eq!(parsed["msg_type"], "interactive");
        assert!(
            !parsed["content"].as_str().unwrap().contains("<at "),
            "单聊不该出现 @ 标签: {}",
            parsed["content"]
        );
        let card: Value = serde_json::from_str(parsed["content"].as_str().unwrap()).unwrap();
        assert_eq!(
            card["body"]["elements"][0]["content"]
                .as_str()
                .unwrap()
                .trim(),
            "单聊回复"
        );
    }

    /// 评审补的边界：PATCH 是**整卡替换**，编辑时若不带同一个前缀，第一次刷新就会把
    /// 已发出的 @ 抹掉。这里同时钉"前缀从登记表复用、不是重查 last_inbound_msg"。
    #[tokio::test]
    async fn edit_preserves_the_at_prefix() {
        let server = fake_feishu().await;
        mock_send_ok(&server, "om_atedit").await;
        Mock::given(method("PATCH"))
            .and(path("/open-apis/im/v1/messages/om_atedit"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"code": 0})))
            .mount(&server)
            .await;
        let adapter = outbound_adapter(&server);
        record_trigger(&adapter, "chat:oc_chat", "om_trigger_1", "ou_sender").await;

        adapter
            .send_message("chat:oc_chat", "初稿")
            .await
            .expect("发送应成功");
        // 期间同会话又来了别人的消息：edit 若去重查表就会 @ 错人。
        record_trigger(&adapter, "chat:oc_chat", "om_later", "ou_someone_else").await;

        adapter
            .edit_message("chat:oc_chat", "om_atedit", "改后的稿子")
            .await
            .expect("编辑应成功");

        let patch = &outbound_requests(&server, "/messages/om_atedit").await[0].2;
        let parsed: Value = serde_json::from_str(patch).unwrap();
        let card: Value = serde_json::from_str(parsed["content"].as_str().unwrap()).unwrap();
        let body = card["body"]["elements"][0]["content"].as_str().unwrap();
        assert!(
            body.starts_with("<at id=ou_sender></at>"),
            "编辑必须复用发送时的 @ 前缀（整卡替换会抹掉它）: {body:?}"
        );
        assert!(
            !body.contains("ou_someone_else"),
            "edit 不得重查 last_inbound_msg，否则会 @ 到后来的人: {body:?}"
        );
    }

    // ------------------------------------------------------------------ token 语义

    /// token 端点按请求轮换 t-1/t-2 的假飞书。
    async fn rotating_token_server() -> (MockServer, Arc<std::sync::atomic::AtomicUsize>) {
        let server = MockServer::start().await;
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&hits);
        Mock::given(method("POST"))
            .and(path("/open-apis/auth/v3/tenant_access_token/internal"))
            .respond_with(move |_: &wiremock::Request| {
                let n = counted.fetch_add(1, Ordering::SeqCst) + 1;
                ResponseTemplate::new(200).set_body_json(json!({
                    "code": 0, "msg": "ok",
                    "tenant_access_token": format!("t-{n}"), "expire": 7200,
                }))
            })
            .mount(&server)
            .await;
        (server, hits)
    }

    /// 过期 token：invalidate → 重取 → 重试一次即成功。请求总数可点数：
    /// token 端点 2 次 + messages 端点 2 次 = **4 次**。
    ///
    /// **"总请求数 = 3"这种口径算漏了一次**：第一次被拒与第二次成功是两条
    /// 独立请求（1 bearer + 1 messages 被拒 + 1 bearer + 1 messages 成功）。这里按
    /// 真实可点数的 4 断言，而不是 3。
    #[tokio::test]
    async fn token_expiry_code_refetches_once() {
        let (server, token_hits) = rotating_token_server().await;
        let sends = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&sends);
        Mock::given(method("POST"))
            .and(path("/open-apis/im/v1/messages"))
            .respond_with(move |_: &wiremock::Request| {
                let n = counted.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    ResponseTemplate::new(400)
                        .set_body_json(json!({"code": 99991663, "msg": "invalid access token"}))
                } else {
                    ResponseTemplate::new(200).set_body_json(json!({
                        "code": 0, "msg": "success", "data": {"message_id": "om_retry_ok"}
                    }))
                }
            })
            .mount(&server)
            .await;
        let adapter = outbound_adapter(&server);

        let res = adapter
            .send_message("chat:oc_tk", "过期 token 这条")
            .await
            .expect("重取一次之后应当成功");
        assert_eq!(res.msg_id, "om_retry_ok");
        assert_eq!(
            token_hits.load(Ordering::SeqCst),
            2,
            "TokenInvalid 只能触发**一次**重取（3 次说明变成了重取循环）"
        );
        let posts = outbound_requests(&server, "/im/v1/messages").await;
        assert_eq!(posts.len(), 2, "第一次被拒 + 重试一次成功");
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            4,
            "总请求数 = 2 次 bearer + 2 次 messages"
        );
        // 幂等红利：重试必须复用同一个 uuid，否则服务端挡不住"其实已送达"的重复。
        let uuids: Vec<String> = posts
            .iter()
            .map(|(_, _, b)| {
                serde_json::from_str::<Value>(b).unwrap()["uuid"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            })
            .collect();
        assert_eq!(
            uuids[0], uuids[1],
            "token 重取那次重试要复用同一个 uuid: {uuids:?}"
        );
    }

    /// 99991661 = "我们没带 token"，属我们的拼装 bug ⇒ `InternalError` 且**不重取**。
    /// 断言的比较对象是 token 端点命中次数（重取了就会是 2）。
    #[tokio::test]
    async fn need_a_token_code_is_our_bug_not_retry() {
        let (server, token_hits) = rotating_token_server().await;
        Mock::given(method("POST"))
            .and(path("/open-apis/im/v1/messages"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "code": 99991661, "msg": "Need a token"
            })))
            .mount(&server)
            .await;
        let adapter = outbound_adapter(&server);

        let err = adapter
            .send_message("chat:oc_bug", "没带 token")
            .await
            .expect_err("我们的 bug 必须报错");
        assert!(matches!(err, AgentError::InternalError(_)), "got {err:?}");
        assert!(!err.is_rate_limited(), "99991661 不是限流: {err}");
        assert_eq!(
            token_hits.load(Ordering::SeqCst),
            1,
            "重取 token 修不了\"没带 token\"，不得重取"
        );
        assert_eq!(outbound_requests(&server, "/im/v1/messages").await.len(), 1);
        assert!(err.to_string().contains("99991661"), "{err}");
    }

    // ---------------------------------------------------------------------- 媒体

    /// 图片走 `/im/v1/images`（字段 `image_type` + `image`），文件走 `/im/v1/files`
    /// （字段 `file_type=stream` + **`file_name` 必发** + `file`），返回 key 进
    /// `UploadResult.file_id`。断言的比较对象是 multipart 原始字节里的字段名。
    #[tokio::test]
    async fn upload_image_multipart_and_file_name_required() {
        let server = fake_feishu().await;
        Mock::given(method("POST"))
            .and(path("/open-apis/im/v1/images"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "code": 0, "msg": "success", "data": {"image_key": "img_v2_uploaded"}
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/open-apis/im/v1/files"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "code": 0, "msg": "success", "data": {"file_key": "file_v2_uploaded"}
            })))
            .mount(&server)
            .await;

        let dir = TempDir::new("upload");
        let png = dir.path().join("pic.png");
        std::fs::write(&png, b"\x89PNG fake bytes").expect("写测试图片");
        let doc = dir.path().join("说明 v2.txt");
        std::fs::write(&doc, b"payload").expect("写测试文件");

        let adapter = outbound_adapter(&server);
        let img = adapter
            .upload_file("chat:oc_chat", png.to_str().unwrap(), "image")
            .await
            .expect("图片上传应成功");
        assert_eq!(img.file_id, "img_v2_uploaded", "file_id 必须是 image_key");
        assert_eq!(
            img.url, "img_v2_uploaded",
            "url 同值（send_file 工具会把它当 file_url 传回 send_media_message）"
        );

        let file = adapter
            .upload_file("chat:oc_chat", doc.to_str().unwrap(), "file")
            .await
            .expect("文件上传应成功");
        assert_eq!(file.file_id, "file_v2_uploaded", "file_id 必须是 file_key");

        let images = outbound_requests(&server, "/im/v1/images").await;
        assert_eq!(images.len(), 1);
        let body = &images[0].2;
        assert!(body.contains("image_type"), "缺 image_type: {body}");
        assert!(body.contains("message"), "image_type 取值 message: {body}");
        assert!(
            body.contains(r#"name="image""#),
            "文件部分字段名要是 image: {body}"
        );
        assert!(body.contains("PNG fake bytes"), "文件内容要真的带上");

        let files = outbound_requests(&server, "/im/v1/files").await;
        assert_eq!(files.len(), 1);
        let body = &files[0].2;
        assert!(body.contains("file_type"), "{body}");
        assert!(body.contains("stream"), "file_type 用 stream: {body}");
        // C12：file_name 必填。缺了平台直接拒，所以这是硬断言。
        assert!(
            body.contains(r#"name="file_name""#),
            "file_name 是 C12 必填字段，必须发出去: {body}"
        );
        assert!(body.contains("说明 v2.txt"), "文件名要带上: {body}");
        assert!(
            body.contains(r#"name="file""#),
            "文件部分字段名要是 file: {body}"
        );

        // 秘密卫生：multipart 里不得出现 app_secret。
        assert!(!body.contains("secret_test"), "上传体不得带密钥: {body}");
    }

    /// **C12 本地预检（图片支）**：钉"超过 10MB 的图片根本不发上传请求"。
    /// 比较对象是 `server.received_requests()`（连 token 拉取都没有），不是仅错误类型——
    /// "先完整上传再被飞书拒"正是要修掉的后果，只断 `Err` 会让"发出去了才报错"的
    /// 实现蒙混过关。夹具是稀疏文件（`set_len`），预检在 read 之前，不会真读 10MB。
    #[tokio::test]
    async fn oversized_image_upload_is_rejected_locally_without_http() {
        let server = fake_feishu().await;
        // 挂一个成功 mock：若预检缺失，上传会成功 → 错误断言先红（RED 的失败原因必须是
        // "功能不存在"，不能是"mock 没挂导致 404"）。
        Mock::given(method("POST"))
            .and(path("/open-apis/im/v1/images"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "code": 0, "msg": "success", "data": {"image_key": "img_v2_too_big"}
            })))
            .mount(&server)
            .await;

        let dir = TempDir::new("upload-cap-image");
        let png = dir.path().join("huge.png");
        let f = std::fs::File::create(&png).expect("建稀疏测试图");
        f.set_len(crate::outbound::IMAGE_UPLOAD_MAX_BYTES + 1)
            .expect("设为限额+1");

        let adapter = outbound_adapter(&server);
        let err = adapter
            .upload_file("chat:oc_chat", png.to_str().unwrap(), "image")
            .await
            .expect_err("限额+1 的图片必须被本地预检拒绝");
        assert!(
            matches!(err, AgentError::InternalError(_)),
            "本地尺寸预检走 InternalError 族（is_rate_limited/is_conversation_not_ready 都为 false），got {err:?}"
        );
        assert!(
            server.received_requests().await.unwrap().is_empty(),
            "预检必须发生在任何 HTTP 之前（含 token 拉取）"
        );
    }

    /// **C12 本地预检（文件支）**：同一形状，限额取 `capabilities().max_upload_size`
    /// （= `PlatformCaps::feishu()` 的 30MB，C13 行为变更的那个字段自此有了第一个
    /// 生产消费者——限额值改动会自动流到这里，不在本处重复 30MB 字面量）。
    #[tokio::test]
    async fn oversized_file_upload_is_rejected_locally_without_http() {
        let server = fake_feishu().await;
        Mock::given(method("POST"))
            .and(path("/open-apis/im/v1/files"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "code": 0, "msg": "success", "data": {"file_key": "file_v2_too_big"}
            })))
            .mount(&server)
            .await;

        let dir = TempDir::new("upload-cap-file");
        let doc = dir.path().join("huge.bin");
        let cap = <FeishuPlatformAdapter as PlatformAdapter>::capabilities().max_upload_size;
        assert_eq!(
            cap,
            30 * 1024 * 1024,
            "文件限额应取 caps 的 30MB（C12/C13），got {cap}"
        );
        let f = std::fs::File::create(&doc).expect("建稀疏测试文件");
        f.set_len(cap + 1).expect("设为限额+1");

        let adapter = outbound_adapter(&server);
        let err = adapter
            .upload_file("chat:oc_chat", doc.to_str().unwrap(), "file")
            .await
            .expect_err("限额+1 的文件必须被本地预检拒绝");
        assert!(matches!(err, AgentError::InternalError(_)), "got {err:?}");
        assert!(
            server.received_requests().await.unwrap().is_empty(),
            "预检必须发生在任何 HTTP 之前（含 token 拉取）"
        );
    }

    #[tokio::test]
    async fn send_media_message_uses_image_or_file_content() {
        let server = fake_feishu().await;
        Mock::given(method("POST"))
            .and(path("/open-apis/im/v1/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "code": 0, "msg": "success", "data": {"message_id": "om_media"}
            })))
            .mount(&server)
            .await;
        let adapter = outbound_adapter(&server);

        let img = adapter
            .send_media_message("chat:oc_media", "img_v2_key", "pic.png", "image")
            .await
            .expect("图片消息应发出");
        assert_eq!(img.msg_id, "om_media");

        let file = adapter
            .send_media_message("chat:oc_media", "file_v2_key", "doc.pdf", "file")
            .await
            .expect("文件消息应发出");
        assert_eq!(file.msg_id, "om_media");

        let sends = outbound_requests(&server, "/im/v1/messages").await;
        assert_eq!(sends.len(), 2);
        let first: Value = serde_json::from_str(&sends[0].2).unwrap();
        assert_eq!(first["msg_type"], "image", "图片消息的 msg_type");
        assert_eq!(first["content"], r#"{"image_key":"img_v2_key"}"#, "{first}");
        assert_eq!(first["receive_id"], "oc_media");
        let second: Value = serde_json::from_str(&sends[1].2).unwrap();
        assert_eq!(second["msg_type"], "file");
        assert_eq!(
            second["content"], r#"{"file_key":"file_v2_key"}"#,
            "{second}"
        );
    }

    /// 媒体消息登记成非卡片 ⇒ edit 零请求拒掉（飞书没有媒体消息的原地更新接口）。
    #[tokio::test]
    async fn edit_refuses_a_media_message_without_http() {
        let server = fake_feishu().await;
        Mock::given(method("POST"))
            .and(path("/open-apis/im/v1/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "code": 0, "msg": "success", "data": {"message_id": "om_media2"}
            })))
            .mount(&server)
            .await;
        let adapter = outbound_adapter(&server);

        adapter
            .send_media_message("chat:oc_m", "img_v2_k", "p.png", "image")
            .await
            .expect("媒体消息应发出");
        let err = adapter
            .edit_message("chat:oc_m", "om_media2", "想改一下")
            .await
            .expect_err("媒体消息不可编辑");

        let patches = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method == wiremock::http::Method::PATCH)
            .count();
        assert_eq!(patches, 0, "不可编辑必须零请求: {err}");
        assert!(!err.is_rate_limited(), "{err}");
    }

    // ------------------------------------------------------------ 预算可见性

    #[tokio::test]
    async fn outbound_state_reports_the_per_chat_budget() {
        let server = fake_feishu().await;
        mock_send_ok(&server, "om_state").await;
        let adapter = tight_adapter(&server);

        // 还没发过：不建桶，报配置面 + 零占用（读操作不得往表里塞条目）。
        let idle = adapter.outbound_state("chat:oc_state").await;
        assert!(!idle.cooling_down);
        assert_eq!(idle.cooldown_remaining_ms, 0);
        assert_eq!(idle.window_used, 0);
        assert_eq!(idle.window_capacity, 1);
        assert_eq!(idle.window_len_ms, 600_000);
        assert!(
            adapter.send_limiters.lock().await.is_empty(),
            "outbound_state 是只读，不得懒建桶"
        );

        adapter
            .send_message("chat:oc_state", "占额度")
            .await
            .unwrap();
        let used = adapter.outbound_state("chat:oc_state").await;
        assert_eq!(used.window_used, 1, "发一条应当占一格");
        assert!(!used.cooling_down, "只占额度不该看起来像冷却");

        // 另一个 chat 独立：这张快照是按 chat 报的，不是全局。
        assert_eq!(adapter.outbound_state("chat:oc_other").await.window_used, 0);
    }

    /// 预算满 + 冷却同时可见（口径要求：预算满时 `cooldown_remaining` 必须有值）。
    #[tokio::test]
    async fn outbound_state_reports_cooldown_when_window_saturated_and_throttled() {
        let server = fake_feishu().await;
        Mock::given(method("POST"))
            .and(path("/open-apis/im/v1/messages"))
            .respond_with(
                ResponseTemplate::new(429)
                    .set_body_json(json!({"code": 230020, "msg": "frequency limit"}))
                    .insert_header("x-ogw-ratelimit-reset", "5"),
            )
            .mount(&server)
            .await;
        let adapter = tight_adapter(&server);

        let err = adapter
            .send_message("chat:oc_sat", "第一条就被拒")
            .await
            .expect_err("429 必须报错");
        assert!(err.is_rate_limited(), "{err}");

        let state = adapter.outbound_state("chat:oc_sat").await;
        assert!(state.cooling_down, "被判频控后必须可见冷却");
        assert!(state.cooldown_remaining_ms > 0, "{state:?}");
        assert_eq!(state.window_capacity, 1);
    }

    /// **`enabled` 字段的理由**：`throttle.enabled = false` 时 `SendLimiter::reserve` 直接放行，
    /// 但 `note_throttled` 照样写 `cooldown_until_ms` 原子值 ⇒ 宿主读到
    /// `cooling_down = true` 而发送其实不受阻。补 `enabled` 字段让宿主能分辨（照
    /// `robit-wechat` 的 `OutboundState::enabled`：节流关掉时窗口/冷却数字仅供参考）。
    ///
    /// 断言的比较对象：`enabled` 取自配置、`cooling_down` 仍然为真（记账没停）、
    /// 且**线上请求数照增**（没被本地闸门挡住）。
    #[tokio::test]
    async fn outbound_state_reports_disabled_throttle() {
        let server = fake_feishu().await;
        Mock::given(method("POST"))
            .and(path("/open-apis/im/v1/messages"))
            .respond_with(
                ResponseTemplate::new(429)
                    .set_body_json(json!({"code": 230020, "msg": "frequency limit"}))
                    .insert_header("x-ogw-ratelimit-reset", "5"),
            )
            .mount(&server)
            .await;
        let cfg = FeishuConfig {
            throttle: ThrottleConfig {
                enabled: false,
                ..ThrottleConfig::default()
            },
            ..feishu_config(&server.uri())
        };
        let adapter = FeishuPlatformAdapter::for_test_media(
            cfg,
            std::env::temp_dir().join("robit-feishu-t11-off"),
            1 << 20,
        );

        adapter
            .send_message("chat:oc_off", "关了节流也会被平台拒")
            .await
            .expect_err("429 仍要报 RateLimited");
        let state = adapter.outbound_state("chat:oc_off").await;
        assert!(!state.enabled, "宿主必须看得见节流被关掉了: {state:?}");
        assert!(
            state.cooling_down,
            "记账照旧发生（这正是 `enabled` 存在的理由）: {state:?}"
        );
        assert!(state.cooldown_remaining_ms > 0, "{state:?}");
        assert_eq!(
            state.window_used, 0,
            "enabled=false 时 reserve 不订窗口，window_used 恒 0 ⇒ 数字仅供参考"
        );

        // 冷却中≠发不出去：第二次发送照样打到 HTTP 层（本地闸门没有挡）。
        adapter
            .send_message("chat:oc_off", "第二次照样出去")
            .await
            .expect_err("平台仍会拒");
        assert_eq!(
            outbound_requests(&server, "/im/v1/messages").await.len(),
            2,
            "节流关掉后不得因为 cooling_down 而本地拦掉请求"
        );
    }

    /// 非频控族的编辑失败要把这条判死，后续 edit **零请求**拒掉。
    /// 断言的比较对象是 PATCH 请求数（判死生效就只发过一次）。
    #[tokio::test]
    async fn edit_failure_marks_the_message_unusable_and_stops_patching() {
        let server = fake_feishu().await;
        mock_send_ok(&server, "om_dead").await;
        Mock::given(method("PATCH"))
            .and(path("/open-apis/im/v1/messages/om_dead"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "code": 230031, "msg": "card is older than 14 days"
            })))
            .mount(&server)
            .await;
        let adapter = outbound_adapter(&server);
        adapter.send_message("chat:oc_d", "初稿").await.unwrap();

        // r14 形状：edit 走真实 sleep 节拍，所以每个 await 都包 timeout，用例不可能挂住。
        let first = tokio::time::timeout(
            Duration::from_secs(30),
            adapter.edit_message("chat:oc_d", "om_dead", "第二稿"),
        )
        .await
        .expect("第一次编辑不该超时")
        .expect_err("230031 必须报错");
        assert!(!first.is_rate_limited(), "超时限不是限流: {first}");

        let second = tokio::time::timeout(
            Duration::from_secs(30),
            adapter.edit_message("chat:oc_d", "om_dead", "第三稿"),
        )
        .await
        .expect("第二次编辑不该超时（判死路径应当零请求直接返回）")
        .expect_err("已判死，后续直接拒");
        assert!(!second.is_rate_limited(), "{second}");

        let patches = outbound_requests(&server, "/messages/om_dead").await;
        assert_eq!(
            patches.len(),
            1,
            "判死后不得再打 PATCH（否则每帧都白撞一次 230031）"
        );
    }

    /// **两个节流面隔离的直接钉子**（变异测试 M1 抓到的真 bug）。
    ///
    /// PATCH 回 429 说的是"这张卡片刷得太快"（C8 单卡片 5 QPS），与"能不能再往这个
    /// 会话发新消息"无关。若 edit 的频控处置去碰 per-chat 令牌桶，一次密集的原地编辑
    /// 就会让后续答案集体 `RateLimited` —— 两个配额域被焊死。
    ///
    /// 断言的比较对象是 **edit 失败之后** `outbound_state(chat).cooling_down` 与一条
    /// 真实出站是否还能发出去，不是"某个标志有没有被写"。
    #[tokio::test]
    async fn edit_rate_limit_does_not_cool_the_send_bucket() {
        let server = fake_feishu().await;
        mock_send_ok(&server, "om_iso").await;
        Mock::given(method("PATCH"))
            .and(path("/open-apis/im/v1/messages/om_iso"))
            .respond_with(
                ResponseTemplate::new(429)
                    .set_body_json(json!({"code": 99991400, "msg": "card update frequency limit"}))
                    .insert_header("x-ogw-ratelimit-reset", "9"),
            )
            .mount(&server)
            .await;
        let adapter = outbound_adapter(&server);

        adapter
            .send_message("chat:oc_iso", "原始卡片")
            .await
            .unwrap();
        // r14 形状：edit 带真实节拍 sleep，await 必须包 timeout。
        tokio::time::timeout(
            Duration::from_secs(30),
            adapter.edit_message("chat:oc_iso", "om_iso", "刷太快了"),
        )
        .await
        .expect("编辑不该超时")
        .expect_err("PATCH 429 必须报错");

        let state = adapter.outbound_state("chat:oc_iso").await;
        assert!(
            !state.cooling_down,
            "编辑被频控不得冷却发送桶，否则两个节流面就共享状态了: {state:?}"
        );
        assert_eq!(state.cooldown_remaining_ms, 0, "{state:?}");

        // 而且发送路径确实还能走（不是"看起来没冷却但其实被挡"）。
        let again = adapter
            .send_message("chat:oc_iso", "编辑失败之后的新答案")
            .await
            .expect("编辑被限流不得影响后续发送");
        assert_eq!(again.msg_id, "om_iso");
    }

    /// **C-1 的复现/回归钉子**。
    ///
    /// 群聊出站把 `<at id=ou_x></at>\n`（真 open_id 下原始 33B / **L1 里 34B**）拼在 L1 收紧
    /// **之后**，而 `shrink_to_card_budget` 是**贴着**预算收尾的 ⇒ L1 落在
    /// `(29488−41, 29488]` 的群聊长回复会让层间不变量 `debug_assert!` 在 debug 构建
    /// 直接 panic（release 有 L2 兜住，所以线上不炸，但不变量被违反、开发期崩）。
    ///
    /// 其余出站用例的 `record_trigger` 都配短正文，恰好绕开了这个格子，所以原来全绿。
    /// 断言有三处：不 panic、请求体仍在硬限内、且**群聊保留的正文比单聊同输入短**
    /// （差值 ≈ 前缀字节）——最后这条证明确实是"前缀计入预算"，而不是碰巧没崩。
    ///
    /// **夹具口径**：这条要的是"**字节闸门贴着预算收尾**"
    /// 那个格子。纯中文正文在 caps=7400 时先被**字符闸门**砍到 7400 字符（含末尾那个
    /// `…`，见 [`escape_dense_answer_is_recut_below_the_wire_limit`] 的等长断言），
    /// L1 ≈ 22.3KB，第二道根本不触发，前缀格子随之消失（实测差值 1B），所以换成 emoji：
    /// 每标量 UTF-8 4B 且不额外转义 ⇒ `"🚀".repeat(7400)` 的 L1 = 101 + 4×7400 = 29701
    /// > 29488 触发收紧，而 L2 = 29488 + 248 < 30000 **不走** L2 回退（控制字符会连 L2
    /// 一起触发，把两轮砍完后的差值抹平，实测两条只差 1B — 那种夹具钉不住 C-1）。
    #[tokio::test]
    async fn group_at_prefix_is_counted_in_the_l1_budget() {
        let server = fake_feishu().await;
        mock_send_ok(&server, "om_c1").await;
        let adapter = outbound_adapter(&server);
        let text = "🚀".repeat(9_000); // L1 ≈ 36KB：字符闸门之后仍必然走完字节收紧

        // 群聊：有 open_id ⇒ 有前缀。
        record_trigger(
            &adapter,
            "chat:oc_c1",
            "om_trigger_1",
            "ou_sender_real_open_id_0123456789",
        )
        .await;
        let group = adapter
            .send_message("chat:oc_c1", &text)
            .await
            .expect("群聊贴预算正文不得 panic");

        // 单聊：同输入、无前缀，作为对照组。
        let solo = adapter
            .send_message("user:ou_other", &text)
            .await
            .expect("单聊同样要发出去");
        assert!(
            !group.msg_id.is_empty() && !solo.msg_id.is_empty(),
            "两条都必须真的发成功"
        );

        let sends = outbound_requests(&server, "/im/v1/messages").await;
        // C-1 溢出续卡之后每条长回答不止一张 POST，按 receive_id 取**各自的首卡**比对。
        let first_for = |who: &str| -> String {
            sends
                .iter()
                .find(|(_, _, b)| serde_json::from_str::<Value>(b).unwrap()["receive_id"] == who)
                .map(|(_, _, b)| b.clone())
                .expect("该 receive_id 至少有一张卡")
        };
        let card_len = |raw: &str| -> usize {
            let p: Value = serde_json::from_str(raw).unwrap();
            p["content"].as_str().unwrap().len()
        };
        let group_l1 = card_len(&first_for("oc_c1"));
        let solo_l1 = card_len(&first_for("ou_other"));

        for (label, raw) in [
            ("群聊", first_for("oc_c1")),
            ("单聊", first_for("ou_other")),
        ] {
            assert!(
                !crate::outbound_budget::body_over_limit(&raw),
                "{label} 请求体必须落进 30000B，实测 {}B",
                raw.len()
            );
        }
        // 前缀计入预算 ⇒ 群聊那张卡的正文只能更短（不可能更长）。
        assert!(
            group_l1 >= solo_l1,
            "群聊卡带了前缀，L1 只会 ≥ 单聊，got group={group_l1} solo={solo_l1}"
        );
        // **正文必须因为前缀而少留，而且要少够一个前缀成本**。这里刻意不用 `<=`：
        // 当前实现下两条正文本来就不会反向，`<=` 恒成立、没有牙齿（评审第 2 条点名过）。
        // 差值下限取前缀的 escaped 成本（`outbound_budget::at_prefix_l1_cost` 对这条真
        // open_id 前缀的读数 = 34B），既咬得住缺陷（0 差值）又不 flaky。
        let prefix = "<at id=ou_sender_real_open_id_0123456789></at>\n";
        let prefix_cost = crate::outbound_budget::at_prefix_l1_cost(prefix);
        let inner_len = |raw: &str| -> usize {
            let p: Value = serde_json::from_str(raw).unwrap();
            let card: Value = serde_json::from_str(p["content"].as_str().unwrap()).unwrap();
            card["body"]["elements"][0]["content"]
                .as_str()
                .unwrap()
                .len()
        };
        // 群聊那条的完整卡片正文里含前缀；按"完整正文 − 前缀成本"折算出纯正文长度，
        // 与单聊那条的纯正文直接可比。
        let group_body = inner_len(&first_for("oc_c1")) - prefix_cost;
        let solo_body = inner_len(&first_for("ou_other"));
        assert!(
            solo_body >= group_body + prefix_cost,
            "前缀必须从 L1 预算里扣：单聊正文 {solo_body}B − 群聊正文 {group_body}B = {}\
             ，不足前缀成本 {prefix_cost}B ⇒ 前缀是贴着预算白加的（C-1 原缺陷形状）",
            solo_body - group_body
        );
    }

    // ============================================================ 评审 C-1: 溢出续卡

    /// 剥掉闸门自己贴的尾部标记（字符闸门的 `…` / 字节闸门的 `TRUNCATION_MARKER`），
    /// 剩下的才是"从原文里真带出去的那串标量"。
    fn strip_shipped_markers(text: &str) -> &str {
        let no_byte = text
            .strip_suffix(robit_chatbot::outbound::TRUNCATION_MARKER)
            .unwrap_or(text);
        no_byte.strip_suffix('…').unwrap_or(no_byte)
    }

    /// 抓所有卡片正文（POST 与 PATCH 都算），按线上顺序，**已剥掉续卡首行标记**。
    ///
    /// 断言只依赖收到的 wire body，不读 `outbound_msgs` 等内部状态（C-1 要钉的就是
    /// "离开进程的东西"完整）。`strip_prefix` 只在正好开头时剥，剥不掉就原样留着，
    /// 于是"前缀漏到第二张卡"这种错也会被拼接断言抓到。
    async fn wire_card_bodies(server: &MockServer) -> Vec<String> {
        let mut out = Vec::new();
        for (method, url, body) in outbound_requests(server, "/im/v1/messages").await {
            let _ = (method, url);
            let parsed: Value = serde_json::from_str(&body).expect("出站体是 JSON");
            let content = parsed["content"].as_str().unwrap_or_default();
            let card: Value = serde_json::from_str(content).expect("content 是卡片 JSON");
            let text = card["body"]["elements"][0]["content"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            out.push(
                text.strip_prefix(crate::outbound_budget::CONTINUATION_PREFIX)
                    .unwrap_or(&text)
                    .to_string(),
            );
        }
        out
    }

    /// 每张卡的正文开头（不剥前缀也不剥标记），用来看 @ 前缀 / 续卡标记落在哪张上。
    /// 取 64 个标量：真 open_id 的 `<at>` 前缀本身就有 46 字符，取少了会切在断言中间。
    async fn wire_card_heads(server: &MockServer) -> Vec<String> {
        let mut out = Vec::new();
        for (_, _, body) in outbound_requests(server, "/im/v1/messages").await {
            let parsed: Value = serde_json::from_str(&body).unwrap();
            let content = parsed["content"].as_str().unwrap_or_default();
            let card: Value = serde_json::from_str(content).unwrap();
            out.push(
                card["body"]["elements"][0]["content"]
                    .as_str()
                    .unwrap_or_default()
                    .chars()
                    .take(64)
                    .collect(),
            );
        }
        out
    }

    /// POST 每次回一个不同的 `message_id`（固定 id 会把续卡登记成同一条，测不出链）。
    async fn mock_send_counting(server: &MockServer, prefix: &str) {
        let n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&n);
        let p = prefix.to_string();
        Mock::given(method("POST"))
            .and(path("/open-apis/im/v1/messages"))
            .respond_with(move |_: &wiremock::Request| {
                let i = counted.fetch_add(1, Ordering::SeqCst) + 1;
                ResponseTemplate::new(200).set_body_json(json!({
                    "code": 0, "msg": "success",
                    "data": { "message_id": format!("{p}_{i}") }
                }))
            })
            .mount(server)
            .await;
    }

    /// PATCH 一律回成功（溢出路径不关心被编辑那张的响应体）。
    async fn mock_patch_ok(server: &MockServer, msg_id: &str) {
        Mock::given(method("PATCH"))
            .and(path(format!("/open-apis/im/v1/messages/{msg_id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"code": 0})))
            .mount(server)
            .await;
    }

    /// PATCH **任意**消息都回成功：续卡链上的每一条都要能被原地更新。
    async fn mock_patch_ok_any(server: &MockServer) {
        Mock::given(method("PATCH"))
            .and(path_regex("/open-apis/im/v1/messages/.*"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"code": 0})))
            .mount(server)
            .await;
    }

    /// **C-1 主用例**：>7400 字的回合 = 首卡 PATCH + 至少一张续卡，且拼接回来一字不丢。
    ///
    /// 断言的比较对象：`wire_card_bodies()` 的拼接 == 送进去的原文；PATCH 次数 ≥1；
    /// POST 的续卡数 ≥1。改前首卡被字符闸门砍到 7400 就完事，尾巴静默消失 ⇒ 拼接断言红。
    #[tokio::test]
    async fn overlong_turn_delivers_the_tail_as_continuation_cards() {
        let server = fake_feishu().await;
        mock_send_counting(&server, "om_ov").await;
        mock_patch_ok(&server, "om_ov_1").await;
        let adapter = outbound_adapter(&server);

        adapter
            .send_message("chat:oc_ov", "开头")
            .await
            .expect("建卡应成功");
        let full = "甲".repeat(9_000);
        adapter
            .edit_message("chat:oc_ov", "om_ov_1", &full)
            .await
            .expect("编辑应成功");

        let patches = outbound_requests(&server, "/messages/om_ov_1").await;
        assert!(!patches.is_empty(), "首卡必须还是走 PATCH 原地更新");
        let bodies = wire_card_bodies(&server).await;
        assert!(
            bodies.len() >= 3,
            "建卡 + 首卡溢出 ⇒ 至少要有一张续卡，实际 {n} 张出体",
            n = bodies.len()
        );
        let delivered: String = bodies[1..]
            .iter()
            .map(|b| strip_shipped_markers(b))
            .collect();
        assert_eq!(
            delivered.chars().count(),
            full.chars().count(),
            "溢出续卡拼接后 {} 标量，原文 {} 标量 ⇒ 有字符丢了",
            delivered.chars().count(),
            full.chars().count()
        );
        assert_eq!(delivered, full, "离开进程的内容必须逐字等于回合全文");
    }

    /// **C-1 反向钉子**：≤7400 字 ⇒ 恰好一张卡，零额外 send。
    /// 比较对象是"打到 messages 端点的 POST 条数"——溢出逻辑误触发就会多 POST。
    #[tokio::test]
    async fn turn_within_cap_stays_one_card_with_no_extra_sends() {
        let server = fake_feishu().await;
        mock_send_counting(&server, "om_fit").await;
        mock_patch_ok(&server, "om_fit_1").await;
        let adapter = outbound_adapter(&server);

        let exact = "乙".repeat(PlatformCaps::feishu().max_message_length);
        adapter
            .send_message("chat:oc_fit", &exact)
            .await
            .expect("建卡应成功");
        adapter
            .edit_message("chat:oc_fit", "om_fit_1", &exact)
            .await
            .expect("编辑应成功");

        let posts = outbound_requests(&server, "/im/v1/messages")
            .await
            .into_iter()
            .filter(|r| r.0 == "POST")
            .count();
        assert_eq!(
            posts, 1,
            "恰好等于上限的回合不得多出任何一张卡，实发 {posts} POST"
        );
        let bodies = wire_card_bodies(&server).await;
        assert_eq!(
            bodies.len(),
            2,
            "建卡 + 编辑，两张卡都是同一回合正文: {bodies:?}"
        );
        assert!(
            bodies.iter().all(|b| !b.contains("接上条")),
            "没溢出就不许出现续卡标记: {bodies:?}"
        );
    }

    /// **C-1 群聊那一支**：溢出走 `at` 前缀路径时，前缀只能在首卡上。
    /// 比较对象是每张卡正文的开头 40 个标量。
    #[tokio::test]
    async fn overflow_keeps_the_at_prefix_on_the_first_card_only() {
        let server = fake_feishu().await;
        mock_send_counting(&server, "om_atov").await;
        let adapter = outbound_adapter(&server);
        record_trigger(
            &adapter,
            "chat:oc_atov",
            "om_trigger_1",
            "ou_sender_real_open_id_0123456789",
        )
        .await;

        adapter
            .send_message("chat:oc_atov", &"丙".repeat(20_000))
            .await
            .expect("超长群聊回合要发得出去");

        let heads = wire_card_heads(&server).await;
        assert!(heads.len() >= 2, "溢出必须多出续卡: {heads:?}");
        assert!(
            heads[0].starts_with("<at id=ou_sender_real_open_id_0123456789></at>"),
            "首卡必须带 @ 前缀: {heads:?}"
        );
        for (i, head) in heads.iter().enumerate().skip(1) {
            assert!(
                !head.contains("<at "),
                "第 {} 张续卡混进了 @ 前缀: {head:?}",
                i + 1
            );
            assert!(
                head.starts_with("（接上条）"),
                "第 {} 张续卡首行必须自解释，got {head:?}",
                i + 1
            );
        }
        let bodies = wire_card_bodies(&server).await;
        let delivered: String = bodies
            .iter()
            .map(|b| {
                b.trim_end_matches(robit_chatbot::outbound::TRUNCATION_MARKER)
                    .trim_end_matches('…')
            })
            .collect::<Vec<&str>>()
            .concat();
        let head_prefix = "<at id=ou_sender_real_open_id_0123456789></at>\n";
        let delivered = delivered.strip_prefix(head_prefix).unwrap_or(&delivered);
        assert_eq!(
            delivered.chars().count(),
            20_000,
            "溢出续卡必须把 20000 标量全送出去，got {}",
            delivered.chars().count()
        );
    }

    /// **C-1 反 §2 反目标的钉子**：同一回合反复 flush 必须复用同一批续卡（PATCH），
    /// 而不是每次 flush 再 POST 一列新卡。比较对象 = POST 总次数。
    #[tokio::test]
    async fn repeated_flush_reuses_the_continuation_chain() {
        let server = fake_feishu().await;
        mock_send_counting(&server, "om_rx").await;
        // 续卡链上的每一条都要能被 PATCH，所以挂的是通配 PATCH。
        mock_patch_ok_any(&server).await;
        let adapter = outbound_adapter(&server);

        adapter.send_message("chat:oc_rx", "起").await.unwrap();
        for extra in 1..=4 {
            adapter
                .edit_message("chat:oc_rx", "om_rx_1", &"丁".repeat(7_400 + extra * 900))
                .await
                .expect("每次 flush 的编辑都要成功");
        }
        let posts = outbound_requests(&server, "/im/v1/messages")
            .await
            .into_iter()
            .filter(|r| r.0 == "POST")
            .count();
        assert!(
            posts <= 3,
            "续卡必须复用（PATCH），四次溢出 flush 却 POST 了 {posts} 张新卡（首卡那张算 1）"
        );
    }

    /// 纯函数面：`undelivered` 必须按**线上交付了多少**算尾巴，不是按字符闸门推。
    /// 比较对象是返回值本身。
    #[test]
    fn undelivered_measures_what_actually_shipped() {
        let caps = PlatformCaps::feishu();
        let full = "戊".repeat(9_000);
        let at = "<at id=ou_x></at>\n";
        // 首卡贴了 at 前缀 + `…`（第一道闸门的产物）
        let shipped = format!("{at}{}", "戊".repeat(caps.max_message_length - 1) + "…");
        let tail = outbound_budget::undelivered(at, &shipped, &full, &caps).expect("有尾巴");
        assert_eq!(tail.chars().count(), 9_000 - (caps.max_message_length - 1));
        // 全送出去了 ⇒ None
        assert!(outbound_budget::undelivered(at, &shipped, "短", &caps).is_none());
        // 第二道/终闸砍得更狠时，尾巴要按更狠的那一刀算
        let harsh = format!(
            "{at}{}{}",
            "戊".repeat(100),
            robit_chatbot::outbound::TRUNCATION_MARKER
        );
        assert_eq!(
            outbound_budget::undelivered(at, &harsh, &full, &caps)
                .expect("更狠的一刀必须有尾巴")
                .chars()
                .count(),
            9_000 - 100
        );
    }

    /// 纯函数面：`MAX_TURN_CARDS` 与基座的分段上限同源（不另立常数）。
    #[test]
    fn turn_card_cap_reuses_the_base_segment_cap() {
        assert_eq!(
            outbound_budget::MAX_TURN_CARDS,
            robit_chatbot::outbound::MAX_OUTBOUND_SEGMENTS
        );
        assert!(outbound_budget::CONTINUATION_PREFIX.ends_with('\n'));
    }

    /// **I-3**：建卡失败之后，同一 chat 再交同样的正文必须复用**同一个 uuid**。
    ///
    /// 改前 `next_send_uuid` 每次都 `fetch_add(1)`（`outbound.rs:271-278`），于是
    /// "POST 到了飞书、回包丢在路上"的那次重试换了新 uuid ⇒ 服务端那一小时幂等根本
    /// 挡不住，兜底再发一张一模一样的卡。`outbound.rs:267-270` 声称的保证就此落空。
    ///
    /// 断言的比较对象是**两次 POST 请求体里的 `uuid` 字段**，不是内部状态。
    #[tokio::test]
    async fn failed_create_reuses_the_same_uuid_on_retry() {
        let server = fake_feishu().await;
        // 第一条 POST 回 5xx（我们以为失败），第二条回成功。
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&hits);
        Mock::given(method("POST"))
            .and(path("/open-apis/im/v1/messages"))
            .respond_with(move |_: &wiremock::Request| {
                let n = counted.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    ResponseTemplate::new(400).set_body_json(json!({"code": 230002}))
                } else {
                    ResponseTemplate::new(200).set_body_json(json!({
                        "code": 0, "msg": "success", "data": {"message_id": "om_reused"}
                    }))
                }
            })
            .mount(&server)
            .await;
        let adapter = outbound_adapter(&server);
        record_trigger(&adapter, "chat:oc_i3", "om_trigger_1", "ou_sender").await;

        let text = "同一句正文";
        let first = adapter.send_message("chat:oc_i3", text).await;
        assert!(first.is_err(), "第一次建卡必须真的失败，否则测不到重试");
        adapter
            .send_message("chat:oc_i3", text)
            .await
            .expect("重试应成功");

        let posts: Vec<String> = outbound_requests(&server, "/im/v1/messages")
            .await
            .into_iter()
            .filter(|r| r.0 == "POST")
            .map(|(_, _, b)| {
                serde_json::from_str::<Value>(&b).unwrap()["uuid"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            })
            .collect();
        assert_eq!(posts.len(), 2, "两次建卡尝试都要真的打到网络: {posts:?}");
        assert_eq!(
            posts[0], posts[1],
            "同一 chat 的同一正文重试必须复用同一个 uuid，否则服务端挡不住重复发卡"
        );
    }

    /// I-3 的另一半：**换了正文就要换新 uuid**——不然上一条没送出去的 uuid 会被
    /// 拿来发不同内容，服务端反而把这**新**的一条当重复丢掉（用户看见"机器人没回第二句"）。
    #[tokio::test]
    async fn a_different_body_after_a_failure_gets_a_fresh_uuid() {
        let server = fake_feishu().await;
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&hits);
        Mock::given(method("POST"))
            .and(path("/open-apis/im/v1/messages"))
            .respond_with(move |_: &wiremock::Request| {
                let n = counted.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    ResponseTemplate::new(400).set_body_json(json!({"code": 230002}))
                } else {
                    ResponseTemplate::new(200).set_body_json(json!({
                        "code": 0, "msg": "success", "data": {"message_id": "om_fresh"}
                    }))
                }
            })
            .mount(&server)
            .await;
        let adapter = outbound_adapter(&server);
        record_trigger(&adapter, "chat:oc_i3b", "om_trigger_1", "ou_sender").await;

        adapter
            .send_message("chat:oc_i3b", "失败的正文")
            .await
            .expect_err("第一次失败");
        adapter
            .send_message("chat:oc_i3b", "完全不同的正文")
            .await
            .expect("不同正文应当发出去");

        let posts: Vec<String> = outbound_requests(&server, "/im/v1/messages")
            .await
            .into_iter()
            .filter(|r| r.0 == "POST")
            .map(|(_, _, b)| {
                serde_json::from_str::<Value>(&b).unwrap()["uuid"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            })
            .collect();
        assert_eq!(posts.len(), 2);
        assert_ne!(
            posts[0], posts[1],
            "正文变了还复用旧 uuid ⇒ 新的这一条会被服务端当重复丢弃: {posts:?}"
        );
    }

    /// I-3 的第三半边：建卡**成功**之后必须清掉待复用记录，否则下一回合同样两个字
    /// 的消息（用户连发两遍"在吗"）会被服务端当重复丢掉。
    #[tokio::test]
    async fn a_successful_create_clears_the_reuse_slot() {
        let server = fake_feishu().await;
        mock_send_ok(&server, "om_clear").await;
        let adapter = outbound_adapter(&server);
        record_trigger(&adapter, "chat:oc_clear", "om_trigger_1", "ou_sender").await;

        adapter.send_message("chat:oc_clear", "在吗").await.unwrap();
        adapter.send_message("chat:oc_clear", "在吗").await.unwrap();

        let uuids: Vec<String> = outbound_requests(&server, "/im/v1/messages")
            .await
            .iter()
            .map(|(_, _, b)| {
                serde_json::from_str::<Value>(b).unwrap()["uuid"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            })
            .collect();
        assert_eq!(uuids.len(), 2);
        assert_ne!(
            uuids[0], uuids[1],
            "两次都成功了却复用同一个 uuid ⇒ 第二条被服务端静默丢弃: {uuids:?}"
        );
        assert!(
            adapter.failed_creates.lock().await.is_empty(),
            "成功之后待发记录必须清空"
        );
    }

    /// **M-1**：同一回合收尾时基座会用同一份 `turn_text` 再刷一次，内容与上一次
    /// 成功上线的那帧逐字节相同 —— 这次 PATCH 对用户零可见变化，却白烧一格
    /// "单卡 5 QPS" 的编辑额度（C7）。去重必须在适配器做，因为只有它知道自己
    /// 往线上写了什么。
    ///
    /// 断言的比较对象：PATCH 请求条数（2 次相同内容 ⇒ 只发 1 次），以及内容**变了**
    /// 之后确实再发一次（否则去重会把真正的更新也吃掉）。
    #[tokio::test]
    async fn identical_patch_payload_is_sent_only_once() {
        let server = fake_feishu().await;
        mock_send_ok(&server, "om_dedup").await;
        mock_patch_ok_any(&server).await;
        let adapter = outbound_adapter(&server);
        record_trigger(&adapter, "chat:oc_dd", "om_trigger_1", "ou_sender").await;

        adapter
            .send_message("chat:oc_dd", "同一段")
            .await
            .expect("建卡成功");
        adapter
            .edit_message("chat:oc_dd", "om_dedup", "同一段")
            .await
            .expect("第一次编辑应成功");
        adapter
            .edit_message("chat:oc_dd", "om_dedup", "同一段")
            .await
            .expect("重复编辑不算失败");
        assert_eq!(
            outbound_requests(&server, "/messages/om_dedup").await.len(),
            1,
            "与上一次成功上线的请求体完全相同时必须零请求跳过，实际发了 {} 次 PATCH",
            outbound_requests(&server, "/messages/om_dedup").await.len()
        );

        adapter
            .edit_message("chat:oc_dd", "om_dedup", "同一段，但有新增")
            .await
            .expect("内容变了就该真的发");
        assert_eq!(
            outbound_requests(&server, "/messages/om_dedup").await.len(),
            2,
            "内容一变就必须照发，去重不得吃掉真正的更新"
        );
    }

    /// **M-1 的边界**：上一次 PATCH **失败**时不得把它记成"已上线"，否则下一次
    /// 同样内容的重试会被误判为重复而跳过，用户永远看不到那段内容。
    #[tokio::test]
    async fn a_failed_patch_is_not_treated_as_already_sent() {
        let server = fake_feishu().await;
        mock_send_ok(&server, "om_fp").await;
        let adapter = outbound_adapter(&server);
        record_trigger(&adapter, "chat:oc_fp", "om_trigger_1", "ou_sender").await;

        adapter.send_message("chat:oc_fp", "甲").await.unwrap();
        // 第一次 PATCH 回 500 ⇒ 失败
        Mock::given(method("PATCH"))
            .and(path("/open-apis/im/v1/messages/om_fp"))
            .respond_with(ResponseTemplate::new(500).set_body_json(json!({"code": 230004})))
            .mount(&server)
            .await;
        let first = adapter.edit_message("chat:oc_fp", "om_fp", "乙").await;
        assert!(first.is_err(), "第一次编辑应失败");
        // 同一内容再试一次：因为上一次没成功，指纹没登记，必须真的再打一发。
        adapter
            .edit_message("chat:oc_fp", "om_fp", "乙")
            .await
            .expect_err("平台仍回 500，这次也该失败");
        assert_eq!(
            outbound_requests(&server, "/messages/om_fp").await.len(),
            2,
            "失败的那次不能算已上线，重试必须真的发出去"
        );
    }

    // ------------------------------------------- 评审 I-1 / I-3 / I-4 补的钉子

    /// **I-1**：传输层失败（拒绝族 = `None`）**绝不判死**。
    ///
    /// 一次 DNS 抖动/连接重置就把本来可编辑的卡片永久标成 `Unusable`，之后每帧 flush
    /// 零请求被拒、基座随即发新消息——正是 §2 反目标，而且症状是"同一回合反复冒新消息"，
    /// 极难归因。早先用 `!err.is_rate_limited()` 判死，把这一类一起算了进去。
    ///
    /// 断言的比较对象是登记表里那条记录**仍为 `Card`**（不是"没报错"）。
    #[tokio::test]
    async fn transport_failure_does_not_mark_the_card_unusable() {
        let server = fake_feishu().await;
        mock_send_ok(&server, "om_net").await;
        let adapter = outbound_adapter(&server);
        adapter.send_message("chat:oc_net", "初稿").await.unwrap();
        assert_eq!(
            adapter
                .outbound_msgs
                .lock()
                .await
                .get("om_net")
                .map(|m| m.kind),
            Some(OutboundKind::Card),
            "前置条件：发送后必须是 Card"
        );

        // 另建一个指向必然连不上端口的适配器（127.0.0.1:1 立刻拒连，不会挂到超时）。
        // 登记一条同名卡片，保证测的是**判死逻辑**而不是"登记表里没这条所以走了别的分支"。
        let dead = FeishuPlatformAdapter::for_test_media(
            unthrottled_config("http://127.0.0.1:1"),
            std::env::temp_dir().join("robit-feishu-i1-unused"),
            1 << 20,
        );
        dead.outbound_msgs
            .lock()
            .await
            .insert("om_net".to_string(), OutboundMsg::card());

        let err = tokio::time::timeout(
            Duration::from_secs(30),
            dead.edit_message("chat:oc_net", "om_net", "抖动这一次"),
        )
        .await
        .expect("不得挂死")
        .expect_err("连不上必须报错");
        assert!(matches!(err, AgentError::InternalError(_)), "{err:?}");
        assert!(!err.is_rate_limited(), "{err}");

        assert_eq!(
            dead.outbound_msgs
                .lock()
                .await
                .get("om_net")
                .map(|m| m.kind),
            Some(OutboundKind::Card),
            "传输层失败不得判死：族是 None（不是 NotWritable/Permanent），下一次 flush 还得能试"
        );
    }

    /// **I-3**：终闸守卫不能自指涉。
    ///
    /// 原先先从**收到的 body** 里解析字段、再喂回 `card_request_body_for` 重算 ⇒ 手搓
    /// `json!({...})` 也照样绿（字段本来就从那里来的）。这里改成**测试侧独立预言**，
    /// 分两段，各自钉住不同东西：
    ///
    /// 1. **短正文 ⇒ 逐字节相等**：期望串由本轮已知输入（固定的 `receive_id`、
    ///    `build_card_content(text)` 手工转义、以及线上读回的 uuid）拼出，**不调用**
    ///    `card_request_body_for`/`bounded_card_body`。键被改名/多删少删/取值变了都会红。
    /// 2. **长正文 ⇒ 必须仍在硬限内且带截断标记**：绕过 `bounded_card_body` 的手搓拼装
    ///    不会做 L1 收紧与 L2 回退，字节数就会越界——这一段才是"没人调用预算函数"的探针。
    ///
    /// **诚实边界**：短正文那一段抓不住"改回 `.json(&Value)`"——本仓库 `serde_json` 未开
    /// `preserve_order`，`Value` 是 `BTreeMap`，键序恒为字典序，两条路产出同一串字节
    /// （实测见 `outbound_budget` 模块文档）。那条改动本来就不改变线上字节，不是漏网。
    #[tokio::test]
    async fn send_wire_body_matches_an_independent_expected_body() {
        let server = fake_feishu().await;
        mock_send_ok(&server, "om_oracle").await;
        let adapter = outbound_adapter(&server);
        let text = "独立预言";

        adapter
            .send_message("user:ou_oracle", text)
            .await
            .expect("发送应成功");

        let (method, url, received) = &outbound_requests(&server, "/im/v1/messages").await[0];
        assert_eq!(method, "POST");
        assert!(url.contains("receive_id_type=open_id"), "{url}");

        // 段 1：期望串完全由已知输入构造，不借道任何生产拼装函数。
        // uuid 是唯一无法预测的量（含自增 seq），从线上读回后作为已知输入用。
        let parsed: Value = serde_json::from_str(received).unwrap();
        let uuid = parsed["uuid"].as_str().expect("带 uuid").to_string();
        let escaped = crate::protocol::build_card_content(text)
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        let expected = format!(
            "{{\"content\":\"{escaped}\",\"msg_type\":\"interactive\",\"receive_id\":\"ou_oracle\",\"uuid\":\"{uuid}\"}}"
        );
        assert_eq!(
            received.as_str(),
            expected,
            "线上 body 必须逐字节等于独立算出的期望串"
        );

        // 段 2：长正文的**首卡**必须还是"收紧过"的形状——绕过预算函数就露馅。
        // （C-1 溢出续卡之后最后一条 POST 是续卡，不带截断标记，所以这里取第一条长正文。）
        let long = "\"".repeat(14_000);
        let before = outbound_requests(&server, "/im/v1/messages").await;
        adapter
            .send_message("user:ou_oracle", &long)
            .await
            .expect("长正文也要发出去");
        let sends = outbound_requests(&server, "/im/v1/messages").await;
        let (_, _, long_body) = &sends[before.len()];
        assert!(
            !crate::outbound_budget::body_over_limit(long_body),
            "绕过 bounded_card_body 的手搓拼装会让请求体越过硬限，实测 {}B",
            long_body.len()
        );
        let lp: Value = serde_json::from_str(long_body).unwrap();
        let lp_content = lp["content"].as_str().unwrap_or_default();
        assert!(
            lp_content.contains("已截断") || lp_content.contains('…'),
            "越界正文必须带截断标记（说明真的执行过收紧/回退，不是原样塞进去）：\
             字符闸门留 `…`、字节闸门留\"已截断\"，§6.5 落地 7400 后引号夹具走前者"
        );
    }

    /// **I-4**：`is_safe_at_id` 是唯一挡住"远端可控 open_id 往我们主动发出的卡片里塞标签"
    /// 的守卫，此前零测试。
    #[tokio::test]
    async fn hostile_open_id_never_becomes_an_at_tag() {
        let long = "ou_".to_string() + &"x".repeat(70);
        for (case, open) in [
            ("html", "<script>x</script>"),
            ("quote-break", "ou_x\" onclick=\"evil"),
            ("newline", "ou_x\n<at id=ou_y></at>"),
            ("empty", ""),
            ("too-long", long.as_str()),
        ] {
            let server = fake_feishu().await;
            mock_send_ok(&server, "om_evil").await;
            let adapter = outbound_adapter(&server);
            record_trigger(&adapter, "chat:oc_evil", "om_trigger_1", open).await;

            adapter
                .send_message("chat:oc_evil", "正文在这里")
                .await
                .expect("发送本身要成功");

            let received = &outbound_requests(&server, "/im/v1/messages").await[0].2;
            let parsed: Value = serde_json::from_str(received).unwrap();
            let content = parsed["content"].as_str().unwrap();
            assert!(
                !content.contains("<at "),
                "[{case}] 不合规格的 open_id 竟被拼成 @ 标签: {content}"
            );
            assert!(
                !content.contains("evil") && !content.contains("script"),
                "[{case}] 远端文本被回显进出站卡片: {content}"
            );
            assert!(
                content.contains("正文在这里"),
                "[{case}] 丢掉前缀不能把正文一起丢掉: {content}"
            );
        }
    }

    /// **I-4 另一半**：同回合两条发送的 uuid 必须不同。
    /// 飞书口径"同 uuid 1 小时内至多成功一条"⇒ 撞车就是**第二条被服务端当重复丢弃**
    /// （用户看到"机器人没回第二句"）。这是那条丢弃的唯一防线，此前无测试。
    #[tokio::test]
    async fn two_sends_in_one_chat_get_different_uuids() {
        let server = fake_feishu().await;
        mock_send_ok(&server, "om_u").await;
        let adapter = outbound_adapter(&server);
        record_trigger(&adapter, "chat:oc_u", "om_trigger_1", "ou_sender").await;

        adapter.send_message("chat:oc_u", "第一条").await.unwrap();
        adapter.send_message("chat:oc_u", "第二条").await.unwrap();

        let uuids: Vec<String> = outbound_requests(&server, "/im/v1/messages")
            .await
            .iter()
            .map(|(_, _, b)| {
                serde_json::from_str::<Value>(b).unwrap()["uuid"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            })
            .collect();
        assert_eq!(uuids.len(), 2, "两条都要真的发出去");
        assert_ne!(
            uuids[0], uuids[1],
            "同回合两条发送的 uuid 相同 ⇒ 第二条会被服务端当重复丢弃"
        );
    }

    /// 出站登记表必须有上界：长期运行的群里每条回复都留一项，不收口就是无界增长。
    /// 断言的对象是**表的长度与留下的到底是哪一批键**，不是源码里有没有 prune 调用。
    #[tokio::test]
    async fn outbound_msgs_table_is_bounded_by_cap() {
        let server = fake_feishu().await;
        let adapter = tight_adapter(&server);
        let now = now_ms();
        let n = OUTBOUND_MSG_CAP + 64;

        for i in 0..n {
            let mut msg = OutboundMsg::card();
            // 全部落在窗口内，彼此只差"谁更旧"：这一条测的是容量，不是时间窗。
            msg.created_ms = now - ((n - i) * 1000) as u64;
            adapter
                .remember_outbound_msg(format!("om_{i:05}"), msg)
                .await;
        }

        let registry = adapter.outbound_msgs.lock().await;
        assert_eq!(
            registry.len(),
            OUTBOUND_MSG_CAP,
            "超出容量的部分应逐个淘汰最旧，表长收口在上界"
        );
        assert!(
            registry.contains_key("om_04159") && registry.contains_key("om_00064"),
            "留下的应是最新一批：om_00064..om_04159 都得在"
        );
        assert!(
            !registry.contains_key("om_00063") && !registry.contains_key("om_00000"),
            "最旧的 64 条（om_00000..om_00063）应已被淘汰"
        );
    }

    /// 过窗条目即便没挤满容量也要走：飞书 14 天之后 PATCH 必被拒，留着只是占内存。
    #[tokio::test]
    async fn outbound_msgs_drop_entries_past_the_edit_window() {
        let server = fake_feishu().await;
        let adapter = tight_adapter(&server);
        let now = now_ms();

        let mut stale = OutboundMsg::card();
        stale.created_ms = now - (OUTBOUND_MSG_WINDOW_MS + 1000);
        adapter
            .remember_outbound_msg("om_stale".into(), stale)
            .await;
        adapter
            .remember_outbound_msg("om_fresh".into(), OutboundMsg::card())
            .await;

        let registry = adapter.outbound_msgs.lock().await;
        assert!(!registry.contains_key("om_stale"), "过窗条目必须被剔掉");
        assert!(
            registry.contains_key("om_fresh"),
            "窗口内的条目不得被顺带清掉"
        );
    }

    /// per-chat 令牌桶表也要有上界，且**刚用过的会话必须活着**：淘汰一个正活跃的桶
    /// 等于把它的滑动窗口清零，那是真的可以超发。
    #[tokio::test]
    async fn send_limiters_are_bounded_and_keep_recently_used_chats() {
        let server = fake_feishu().await;
        let adapter = tight_adapter(&server);

        for i in 0..(SEND_LIMITER_CAP + 16) {
            adapter.send_limiter(&format!("chat:oc_{i:05}")).await;
        }
        assert_eq!(
            adapter.send_limiters.lock().await.len(),
            SEND_LIMITER_CAP,
            "令牌桶表应收口在容量上界"
        );

        // 把整张表调成闲过了空窗，只留一个刚摸过的会话，再建一个新桶触发收口：
        // 闲掉的那批必须走，活着的那个必须留下——判据是闲置时长，不是建表时刻。
        {
            let mut map = adapter.send_limiters.lock().await;
            for (chat, slot) in map.iter_mut() {
                if chat != "chat:oc_live" {
                    slot.last_used_ms = now_ms() - (SEND_LIMITER_IDLE_MS + 5000);
                }
            }
        }
        adapter.send_limiter("chat:oc_live").await;
        let map = adapter.send_limiters.lock().await;
        assert!(map.contains_key("chat:oc_live"), "刚用过的会话桶不得被淘汰");
        assert_eq!(
            map.len(),
            1,
            "闲过了空窗的桶里已无状态可留，应当整批清掉，实测 {}",
            map.len()
        );
    }
}
