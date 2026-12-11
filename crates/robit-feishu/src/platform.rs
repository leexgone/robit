//! `PlatformAdapter` 的飞书实现：适配器、事件泵与长连接 supervisor。
//!
//! 入站面按职责拆在三个兄弟模块里——载荷映射 [`crate::inbound_map`]、同步入站桥
//! [`crate::inbound`]、媒体下载 [`crate::media`]；本模块留**适配器本身**：状态字段、
//! 事件泵 [`FeishuPlatformAdapter::run_inbound_pump`]、[`FeishuPlatformAdapter::connect`]
//! 起的重启 supervisor，以及 `PlatformAdapter` 的出站面。
//!
//! 两条塑造了这套形状的硬约束（详见 [`crate::inbound`] 模块头）：C2 的 3 秒 ACK 窗口
//! 把一切 `await` 挤到事件泵里；`Client::run(&self, handler: &H, ..)` 的借用边界把
//! `Handler` 挤到独立的 [`InboundBridge`](crate::inbound::InboundBridge) 上。
//!
//! 出站（`send_message` / `edit_message` / 两个节流面 / 上传）已在 Task 10 落地：
//! 只有卡片形态（裁定 3，没有 text 兜底），edit 绝不回落 send（裁定 5），send 走
//! per-chat 令牌桶、edit 走 per-message 节拍，两面互不共享（裁定 4）。细节见设计
//! §6.3 与下面各方法的文档。
//!
//! 秘密卫生（Task 4/5 立的规矩，Task 10 Step 0 起只有一份实现）：远端响应体只经
//! [`body_preview`](crate::token::body_preview)（掩蔽 + 截断）进入错误串与日志，
//! 并且读取前先设上限（[`read_capped`](crate::token::read_capped)）。本模块不打印
//! token、不打印 `app_secret`、不回显原始 body。

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use robit_agent::error::{AgentError, Result};
use robit_chatbot::adapter::{
    ChatMessage, PlatformAdapter, PlatformCaps, PlatformEvent, SendResult, UploadResult,
};
use robit_chatbot::throttle::{SendLimiter, ThrottleError, WaitMode};
use serde_json::Value;
use tokio::sync::{mpsc, Mutex};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, warn};

use crate::config::FeishuConfig;
use crate::dedup::{now_ms, SeenEvents, DEDUP_CAP, DEDUP_WINDOW};
use crate::feishu_ws::{Client, Config as WsConfig, Error as WsError, State};
use crate::inbound::{InboundBridge, InboundFrame};
use crate::outbound_budget;
use crate::protocol::{
    build_file_content, build_image_content, classify_reject, files_url, images_url, message_url,
    messages_url, receive_id_type_for, send_uuid, Reject,
};
use crate::token::TokenCache;
use crate::token::{body_preview, read_capped_to, OUTBOUND_BODY_READ_CAP};

/// 出站一条消息的形态：`edit_message` 据此决定肯不肯 PATCH（C7 的卡片更新接口只对
/// 卡片合法），并据此**拒绝编辑自己没发过的 id**。
///
/// Task 10 裁定 2 定义（计划里写"Task 8 的"是错的，Task 8 只做了入站）。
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
}

impl OutboundMsg {
    fn new(kind: OutboundKind, at_prefix: String) -> Self {
        Self {
            kind,
            at_prefix,
            last_edit_ms: 0,
        }
    }

    /// 测试用：登记一张无前缀的可编辑卡片。
    #[cfg(test)]
    fn card() -> Self {
        Self::new(OutboundKind::Card, String::new())
    }
}

/// chat_id → 最近一条触发消息的定位信息（泵登记、出站读取）。
///
/// 两个用途共用一张表：`message_id` 是 **uuid 的回合标签**（同一回合首发送填 uuid，
/// 设计 §6.4）兼排障锚点；`sender_open_id` 是**群聊 @ 回发送者**的目标（§6.3 群聊形态）。
#[derive(Debug, Clone, Default)]
pub(crate) struct InboundRef {
    pub(crate) message_id: Option<String>,
    pub(crate) sender_open_id: Option<String>,
}

impl InboundRef {
    pub(crate) fn new(message_id: Option<&str>, sender_open_id: Option<&str>) -> Self {
        Self {
            message_id: message_id.map(str::to_string),
            sender_open_id: sender_open_id.map(str::to_string),
        }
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

/// 飞书平台适配器。入站面见 `inbound` / `media` 两个私有模块，出站面在本模块。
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
    /// chat_id → 最近一条触发消息（uuid 回合标签 + 群聊 @ 目标 + 排障锚点）。
    pub(crate) last_inbound_msg: Mutex<HashMap<String, InboundRef>>,
    /// **节流面 2**（per-message 250ms 节拍，C7/C8 单卡片 5 QPS）：`msg_id` → 登记项，
    /// 其中 `last_edit_ms` 就是节拍读数。裁定 2 把"形态"与"上次编辑时刻"合成一条记录，
    /// 所以不再有独立的第二张节拍表——同一份状态一次加锁读写，不会出现两表各自演化。
    ///
    /// `shortcut:` 这张表**只插不删**（全文无 prune 路径，已核），键是每一条出站卡片的
    /// `message_id`，所以它比 `send_limiters`（按会话数增长）**涨得快一个量级**：一个长期
    /// 运行的群机器人每条回复都留 一项、且永不清理。本期不收口是因为判死/节拍都必须跨
    /// 回合记忆，而消息 id 的唯一可靠淘汰依据是飞书 14 天编辑窗（§6.3 C7）——那需要一个
    /// 时间轮或按 `created_ms` 的窗口表，与 `dedup::SeenEvents` 同一口径。**收口归 Task 11/12**；
    /// 升级时顺带把 `at_prefix` 的 String 换成 `Box<str>` 或直接丢弃不再被编辑的条目。
    pub(crate) outbound_msgs: Mutex<HashMap<String, OutboundMsg>>,
    /// **节流面 1**（per-chat 令牌桶，C8 同一用户/群组 5 QPS）：chat_id → limiter。
    /// `SendLimiter` 不是 `Clone`，所以存 `Arc`；按 chat 懒建。
    /// **与 edit 节拍互不共享**：edit 从不 `reserve`，send 从不看 `last_edit_ms`。
    pub(crate) send_limiters: Mutex<HashMap<String, Arc<SendLimiter>>>,
    /// `send_uuid` 的 seq：每次发送调用 +1。与回合标签合起来保证"同一次逻辑发送
    /// （含 token 重取那一次重试）uuid 相同，不同发送必不同"。
    send_seq: AtomicU32,
    shutdown: CancellationToken,
    /// supervisor / 状态消费者共用的两根信号线（连上后清零退避 + 致命放弃）。
    links: LinkSignals,
    /// 入站媒体落盘目录（= manager 的 `{working_dir}/media`，见 §6.2 / C11）。
    pub(crate) media_dir: PathBuf,
    /// 单次媒体下载上限（`[app.context] max_media_bytes`，缺省 20MB）。
    pub(crate) max_media_bytes: u64,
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
            outbound_msgs: Mutex::new(HashMap::new()),
            send_limiters: Mutex::new(HashMap::new()),
            send_seq: AtomicU32::new(0),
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
                    self.record_inbound(&message, message_id.as_deref()).await;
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

    /// 登记 chat_id → 最近一条触发消息：`message_id` 给出站的 uuid 当回合标签，
    /// `sender_open_id` 给群聊出站当 @ 目标（设计 §6.3 群聊形态）。
    ///
    /// 媒体下载不读这张表——`message_id` 与事件同帧投递（见 [`InboundFrame`]），
    /// 所以同会话连着两条带媒体消息也各自配对自己的 id。
    ///
    /// 两个字段都拿不到时不登记：登记进去只会让出站拿一个陈旧标签去填 uuid。
    async fn record_inbound(&self, message: &ChatMessage, message_id: Option<&str>) {
        // `sender.user_id` 在缺 open_id 时是映射层填的字面量 "unknown"，不是可 @ 的 id。
        let open = match message.sender.user_id.as_str() {
            "" | "unknown" => None,
            other => Some(other),
        };
        if message_id.is_none() && open.is_none() {
            return;
        }
        self.last_inbound_msg.lock().await.insert(
            message.sender.chat_id.clone(),
            InboundRef::new(message_id, open),
        );
    }

    /// 最近一条触发消息的 message_id（出站 uuid 的回合标签 + 排障锚点）。
    pub(crate) async fn reply_msg_id(&self, chat_id: &str) -> Option<String> {
        let ids = self.last_inbound_msg.lock().await;
        ids.get(chat_id).and_then(|r| r.message_id.clone())
    }
}

/// 测试期的构造入口（Task 9 之前不接真飞书）。
#[cfg(test)]
impl FeishuPlatformAdapter {
    /// 轻量夹具：不碰磁盘，媒体目录指向临时位置（出站用例走 wiremock，不用这个）。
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

pub(crate) fn internal(text: String) -> AgentError {
    AgentError::InternalError(text)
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
const JSON_CONTENT_TYPE: &str = "application/json";

/// 群聊 open_id 的字符集守卫。
///
/// 长度上限 **64 是保守上界，不是官方口径**（评审第 6 条要我写清来源）：飞书文档里
/// "最大长度 64 字符"这条数据校验规则写的是**自定义 `user_id`**，而 `open_id` **没有公布
/// 长度上限**；官方给出的 open_id 示例一律是 `ou_` + 32 位 hex（35 字符）。所以 64 = 观察值
/// 35 向上取整到一个宽裕的界，既放过一切真实 open_id，又不给远端塞进超长文本的机会。
/// **真机核对项已记在 §8-3 / 报告 Concerns**（Task 13）。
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
#[derive(Debug, Clone, Copy)]
struct RejectCtx<'a> {
    /// 打到哪个端点，做日志归因用（`send` / `edit` / `upload-image` / `upload-file`）。
    what: &'static str,
    chat_id: &'a str,
    /// 这次拒绝**可不可以**去动 per-chat 令牌桶的冷却。
    ///
    /// 只有走那个桶的路径（send / 媒体）才可以。`PATCH` 回 429 说的是"这张卡片
    /// 5 QPS 超了"（C8 的第三个配额域），跟"能不能再往这个会话发新消息"无关；
    /// 拿它去冷却发送端就把两个互不共享的节流面**焊在一起**了——一次密集的
    /// 原地编辑会让后续答案集体排队 `RateLimited`（Task 10 变异测试 M1 抓到的正是这个）。
    arms_send_bucket: bool,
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
    /// `shortcut:` 这张表按 chat 无界增长，每条是一个 `Arc<SendLimiter>`，量级是
    /// "机器人进过的会话数"。真要收口，升级办法是照 `dedup::SeenEvents` 上窗口 + 容量，
    /// 不是在这里塞 LRU（设计 §6.2 对去重表同一口径）。
    async fn send_limiter(&self, chat_id: &str) -> Arc<SendLimiter> {
        let mut map = self.send_limiters.lock().await;
        if let Some(existing) = map.get(chat_id) {
            return Arc::clone(existing);
        }
        let created = Arc::new(SendLimiter::new(self.config.throttle.clone()));
        map.insert(chat_id.to_string(), Arc::clone(&created));
        created
    }

    /// 剥前缀 + 定 `receive_id_type`：`chat:x` → `("chat_id", "x")`，
    /// `user:x` → `("open_id", "x")`。不合规格由 `receive_id_type_for` 报
    /// `InternalError`（它只报长度，不回显 id 值）。
    fn receive_target(chat_id: &str) -> Result<(&'static str, String)> {
        let kind = receive_id_type_for(chat_id)?;
        let id = chat_id.split_once(':').map_or(chat_id, |(_, rest)| rest);
        Ok((kind, id.to_string()))
    }

    /// 本次发送的幂等 uuid：`send_uuid(回合标签, seq)`。
    ///
    /// 回合标签取**触发本回合的入站 message_id**，拿不到就回落 chat_id。裁定 3 说的
    /// "同一回合首次发送填 uuid"落在这里：每次 `send` 调用只算**一次**，token 重取的
    /// 那次重试复用同一个串——于是"我们以为失败、其实已送达"的重试会被服务端挡掉，
    /// 而同回合的下一条不同消息因 seq 不同不会被误挡。
    async fn next_send_uuid(&self, chat_id: &str) -> String {
        let turn_tag = self
            .reply_msg_id(chat_id)
            .await
            .unwrap_or_else(|| chat_id.to_string());
        let seq = self.send_seq.fetch_add(1, Ordering::Relaxed) % SEND_SEQ_MODULUS;
        send_uuid(&turn_tag, seq)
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
            // token 端点自己失败：Task 4 已把它报成 InternalError（带 code + 掩蔽摘要）。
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
    async fn send_with_token_retry<F>(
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
                AgentError::InternalError(format!("{diag}; not-writable: {reason}"))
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
        let limiter = self.send_limiters.lock().await.get(ctx.chat_id).cloned();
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

    /// 出站卡片的共同路径：节流 → 组请求体（两道字节闸门）→ 发送（token 失效重取一次）。
    ///
    /// `mode` 决定必达（`Final`，排队到 `max_wait` 后 `RateLimited`）还是可丢
    /// （`BestEffort`，拿不到额度立刻 `Ok(None)` 且**零请求**，裁定 3/4）。
    async fn send_card(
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
        let uuid = self.next_send_uuid(chat_id).await;
        // 请求体**必须**由 outbound_budget 产出（裁定 6 / Step 3.5）：L1 收紧、at 前缀、
        // L2 终闸回退重切全在那一个函数里，手搓 json! 会让 147/365 变成假精度。
        let caps = Self::capabilities();
        let (body, _) = outbound_budget::bounded_card_body(&caps, &at_prefix, text, |content| {
            outbound_budget::card_request_body_for(&receive_id, content, &uuid)
        });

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
            // `code == 0` 说明消息**已经送达**，只是我们拿不到 id。谎报失败会让
            // `ChatbotFrontend` 回落再发一条（§2 反目标），所以报成功 + 空 id；
            // 不登记 ⇒ 后续 edit 命中"未知 id"分支，零请求拒掉。
            warn!("feishu: 发送成功但响应没有 data.message_id，本条无法原地更新");
            return Ok(Some(SendResult { msg_id }));
        }
        self.outbound_msgs.lock().await.insert(
            msg_id.clone(),
            OutboundMsg::new(OutboundKind::Card, at_prefix),
        );
        Ok(Some(SendResult { msg_id }))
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
        self.outbound_msgs.lock().await.insert(
            msg_id.clone(),
            OutboundMsg::new(OutboundKind::Media, String::new()),
        );
        Ok(SendResult { msg_id })
    }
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

    /// 必达出站：**只发卡片**（裁定 3），走**节流面 1**（per-chat 令牌桶）。
    async fn send_message(&self, chat_id: &str, text: &str) -> Result<SendResult> {
        self.send_card(chat_id, text, WaitMode::Final)
            .await?
            .ok_or_else(|| internal("feishu: Final 发送不可能返回 None".to_string()))
    }

    /// 可丢出站（进度提示，`HintPolicy::BestEffort`）：预算被占 ⇒ `Ok(None)` 且
    /// **零请求**，不占额也不排队。
    async fn send_message_best_effort(
        &self,
        chat_id: &str,
        text: &str,
    ) -> Result<Option<SendResult>> {
        self.send_card(chat_id, text, WaitMode::BestEffort).await
    }

    /// 原地编辑卡片。**绝不回落成 send**（§2 反目标），走**节流面 2**
    /// （per-message 节拍），**从不碰 per-chat 令牌桶**（裁定 4/5）。
    async fn edit_message(&self, chat_id: &str, msg_id: &str, text: &str) -> Result<()> {
        let (at_prefix, prev) = {
            let registry = self.outbound_msgs.lock().await;
            match registry.get(msg_id) {
                // 未知 id：我们没发过它。不猜形态、不打 PATCH（会撞 230071），
                // 也**绝不**因此发一条新消息。
                None => {
                    return Err(internal(format!(
                        "feishu: edit refused: chat_id={chat_id} 的 msg_id 不是本适配器发出的\
                         （未知 id 一律拒绝编辑）"
                    )));
                }
                Some(msg) if msg.kind == OutboundKind::Media => {
                    // 这条从来就不是卡片，不是"被判死"——文案要说清原因，否则运维会去查
                    // 一个根本不存在的拒绝码。
                    return Err(internal(format!(
                        "feishu: edit refused: chat_id={chat_id} msg_id={msg_id} 是媒体消息\
                         （image/file），飞书没有媒体消息的原地更新接口"
                    )));
                }
                Some(msg) if msg.kind == OutboundKind::Unusable => {
                    return Err(internal(format!(
                        "feishu: edit refused: chat_id={chat_id} msg_id={msg_id} 编辑已被判死\
                         （不可写/永久族），本条不再发 PATCH"
                    )));
                }
                Some(msg) => (msg.at_prefix.clone(), msg.last_edit_ms),
            }
        };

        // 节流面 2：补差 sleep，等待 select! 上 shutdown。这里**没有任何**
        // send_limiter / reserve 调用——两条节流面互不共享（裁定 4）。
        let now = now_ms();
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

        // 编辑信封（只有 content 一个键）复用同一个 bounded 生产者：C7 说编辑的体积上限
        // 与发送一致，所以 L1/L2 两道闸门一步都不能省。at 前缀逐字复用上次的值。
        let caps = Self::capabilities();
        let (body, _) = outbound_budget::bounded_card_body(&caps, &at_prefix, text, |content| {
            outbound_budget::card_edit_request_body(content)
        });

        let url = message_url(&self.config.domain, msg_id);
        let ctx = RejectCtx {
            what: "edit",
            chat_id,
            arms_send_bucket: false,
        };
        let result = self
            .send_with_token_retry(
                |token| {
                    self.http
                        .patch(&url)
                        .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
                        .header(reqwest::header::CONTENT_TYPE, JSON_CONTENT_TYPE)
                        .body(body.clone())
                },
                &ctx,
            )
            .await;

        // 失败处置（裁定 5 + 评审 I-1）：**不回落 send**，且**只有平台明确说"这条写不进去"
        // 的族才判死**：
        // - `NotWritable` / `Permanent` ⇒ 标 `Unusable`，后续 edit 零请求直接拒，
        //   `ChatbotFrontend` 因此不再对同一条刷 PATCH；
        // - `RateLimited` / `Unknown` ⇒ 瞬态（或我们猜的），不改判，下一次 flush 再试；
        // - **族为 `None`**（传输层失败、token 端点自己失败、重取后仍 token 失效）⇒ 绝不判死。
        //   早先用 `!err.is_rate_limited()` 判死，把这三类也算进去了：一次网络抖动就把一张
        //   本来可编辑的卡片永久标死，之后每帧 flush 零请求被拒、基座随即发新消息——
        //   正是 §2 反目标，而且症状是"机器人对同一回合反复发新消息"，极难归因。
        if let Err(boxed) = result {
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
            return Err(err);
        }
        Ok(())
    }

    /// 上传媒体换资源 key（C12）。图片走 `/im/v1/images`（`image_type` + `image`），
    /// 文件走 `/im/v1/files`（`file_type=stream` + **`file_name` 必发** + `file`）。
    async fn upload_file(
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

    /// 发媒体消息。`file_url` 装的是 [`Self::upload_file`] 返回的 key（同 QQ 的
    /// `file_info` 口径）；非本 bot 上传的 key 会撞 `230017`（C12）。
    async fn send_media_message(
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

    async fn recv_event(&self) -> Result<PlatformEvent> {
        let mut rx = self.rx.lock().await;
        rx.recv().await.ok_or_else(|| {
            internal("feishu inbound channel closed（事件泵与 manager 都已退出）".to_string())
        })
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
            cooling_down: false,
            cooldown_remaining_ms: 0,
            window_used: 0,
            window_capacity: cfg.window_sends,
            window_len_ms: cfg.window_len.as_millis() as u64,
        };
        let limiter = match self.send_limiters.lock().await.get(chat_id) {
            Some(limiter) => Arc::clone(limiter),
            None => return base,
        };
        OutboundState {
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
pub(crate) mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    use robit_chatbot::adapter::{ChatMessage, ChatType, SenderInfo};
    use robit_chatbot::throttle::ThrottleConfig;
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use crate::config::FeishuConfig;

    use crate::feishu_ws::Handler;
    use crate::inbound::tests::ws_event;
    use crate::inbound_map::tests::message_event;

    use super::*;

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

    /// 测试专用媒体目录，离开作用域即删。`pub(crate)`：媒体用例也要它。
    pub(crate) struct TempDir(PathBuf);

    impl TempDir {
        pub(crate) fn new(tag: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("robit-feishu-t8-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("建临时媒体目录");
            Self(dir)
        }

        pub(crate) fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// `pub(crate)`：媒体与出站用例共用同一个配置夹具。
    pub(crate) fn feishu_config(domain: &str) -> FeishuConfig {
        FeishuConfig {
            app_id: "cli_test".into(),
            app_secret: "secret_test".into(),
            domain: domain.into(),
            throttle: ThrottleConfig::default(),
            edit_min_interval: Duration::from_millis(250),
        }
    }

    /// 假飞书：token 端点固定回一个含 canary 的裸 token，供反向断言泄漏。
    /// `pub(crate)`：媒体下载与出站用例都要它。
    pub(crate) async fn fake_feishu() -> MockServer {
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

    // ------------------------------------------------------------- 适配器入站面

    /// 出站已实现后保留这条的**精神**：域名解析不了时必须是 `Err`，不能 panic
    /// （原来的桩测试钉的是"stub 返回 Err 而不是 `todo!()`"，现在钉真路径）。
    #[tokio::test]
    async fn send_message_against_unreachable_host_errors_without_panic() {
        let adapter = FeishuPlatformAdapter::for_test(feishu_config("https://example.invalid"));
        let send = tokio::time::timeout(
            Duration::from_secs(30),
            adapter.send_message("chat:oc_chat", "hi"),
        )
        .await
        .expect("不得挂死");
        assert!(send.is_err(), "解析不了域名必须报错: {send:?}");
        let err = send.unwrap_err();
        assert!(
            !err.is_rate_limited(),
            "网络失败不该报成可重试的限流: {err}"
        );

        // 未知 msg_id 的编辑同样是 Err，且不得因为"编辑失败"就发出一条新消息。
        let edit = adapter.edit_message("chat:oc_chat", "om_never", "hi").await;
        assert!(edit.is_err());
    }

    /// 平台标识与 caps（裁定 5；caps 取值留给 Task 11）。
    #[test]
    fn platform_identity_is_feishu() {
        assert_eq!(FeishuPlatformAdapter::platform_name(), "feishu");
        // 原来这里比 `capabilities()` 与 `PlatformCaps::feishu()` 的 Debug 串——**恒真**：
        // 前者字面 return 后者，改坏 caps 两边一起变，什么都测不到。改成钉住出站路径
        // 真正依赖的能力位（取值本身归 Task 11）。
        let caps = FeishuPlatformAdapter::capabilities();
        assert!(caps.supports_edit, "原地编辑的前提，edit_message 全靠它");
        assert_eq!(
            caps.max_message_length,
            PlatformCaps::feishu().max_message_length,
            "caps 必须转发基座取值，不在平台侧另定一套"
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

    // ===================================================== Task 10: 出站 send / edit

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
            app_id: "cli_test".into(),
            app_secret: "secret_test".into(),
            domain: domain.into(),
            throttle: ThrottleConfig {
                enabled: true,
                min_interval: Duration::ZERO,
                window_sends: 1,
                window_len: Duration::from_secs(600),
                cooldown: Duration::from_secs(15),
                max_wait: Duration::from_millis(60),
            },
            edit_min_interval: Duration::from_millis(40),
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
        assert!(matches!(err, AgentError::InternalError(_)), "got {err:?}");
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

    // -------------------------------------------------------- Step 3.5 / 3.6 断言

    /// Step 3.6：`body_over_limit` 为真时的回退重切要**真做**。Task 6 实测 14000 个
    /// 引号能过 L1=28101 却让请求体到 56244B，这里正是那条路径。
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
            "回退重切必须把请求体压进 30000B，实测 {}B",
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
    }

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
        assert!(
            content.contains("已截断"),
            "收紧必须留下可见标记，不能静默吞掉用户的长回复"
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
    /// **brief Step 1 写的"总请求数 = 3"算漏了一次**：第一次被拒与第二次成功是两条
    /// 独立请求（1 bearer + 1 messages 被拒 + 1 bearer + 1 messages 成功）。这里按
    /// 真实可点数的 4 断言，并在报告里标注该订正。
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

    // ------------------------------------------------------------ 预算可见性（Step 6）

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

    /// 预算满 + 冷却同时可见（Step 6 要求的"预算满时 cooldown_remaining 有值"）。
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

    /// **两个节流面隔离的直接钉子**（Task 10 变异测试 M1 抓到的真 bug）。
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

    /// **C-1 的复现/回归钉子**（Task 10 评审）。
    ///
    /// 群聊出站把 `<at id=ou_x></at>\n`（真 open_id 下原始 33B / **L1 里 34B**）拼在 L1 收紧
    /// **之后**，而 `shrink_to_card_budget` 是**贴着**预算收尾的 ⇒ L1 落在
    /// `(29488−41, 29488]` 的群聊长回复会让层间不变量 `debug_assert!` 在 debug 构建
    /// 直接 panic（release 有 L2 兜住，所以线上不炸，但不变量被违反、开发期崩）。
    ///
    /// 其余出站用例的 `record_trigger` 都配短正文，恰好绕开了这个格子，所以原来全绿。
    /// 断言有三处：不 panic、请求体仍在硬限内、且**群聊保留的正文比单聊同输入短**
    /// （差值 ≈ 前缀字节）——最后这条证明确实是"前缀计入预算"，而不是碰巧没崩。
    #[tokio::test]
    async fn group_at_prefix_is_counted_in_the_l1_budget() {
        let server = fake_feishu().await;
        mock_send_ok(&server, "om_c1").await;
        let adapter = outbound_adapter(&server);
        let text = "中".repeat(12_000); // 36_000B，必然走完收紧并贴到预算边界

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
        assert_eq!(sends.len(), 2);
        let card_len = |raw: &str| -> usize {
            let p: Value = serde_json::from_str(raw).unwrap();
            p["content"].as_str().unwrap().len()
        };
        let group_l1 = card_len(&sends[0].2);
        let solo_l1 = card_len(&sends[1].2);

        for (label, raw) in [("群聊", &sends[0].2), ("单聊", &sends[1].2)] {
            assert!(
                !crate::outbound_budget::body_over_limit(raw),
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
        // 差值下限取前缀的 escaped 成本（34B）：shrink 按 3 字节/中文字符落点，实测群聊
        // 少留 48B，所以 34 是既咬得住缺陷（0 差值）又不 flaky 的下限。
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
        let group_body = inner_len(&sends[0].2) - prefix_cost;
        let solo_body = inner_len(&sends[1].2);
        assert!(
            solo_body >= group_body + prefix_cost,
            "前缀必须从 L1 预算里扣：单聊正文 {solo_body}B − 群聊正文 {group_body}B = {}\
             ，不足前缀成本 {prefix_cost}B ⇒ 前缀是贴着预算白加的（C-1 原缺陷形状）",
            solo_body - group_body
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

    /// **I-3**：Step 3.5 的守卫不能自指涉。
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

        // 段 2：长正文必须还是"收紧过"的形状——绕过预算函数就露馅。
        let long = "\"".repeat(14_000);
        adapter
            .send_message("user:ou_oracle", &long)
            .await
            .expect("长正文也要发出去");
        let sends = outbound_requests(&server, "/im/v1/messages").await;
        let (_, _, long_body) = &sends[sends.len() - 1];
        assert!(
            !crate::outbound_budget::body_over_limit(long_body),
            "绕过 bounded_card_body 的手搓拼装会让请求体越过硬限，实测 {}B",
            long_body.len()
        );
        let lp: Value = serde_json::from_str(long_body).unwrap();
        assert!(
            lp["content"].as_str().unwrap().contains("已截断"),
            "越界正文必须带截断标记（说明真的执行过收紧/回退，不是原样塞进去）"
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
}
