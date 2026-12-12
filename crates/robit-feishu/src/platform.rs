//! `PlatformAdapter` 的飞书实现：适配器、事件泵与长连接 supervisor。
//!
//! 入站面按职责拆在三个兄弟模块里——载荷映射 `crate::inbound_map`、同步入站桥
//! `crate::inbound`、媒体下载 `crate::media`；本模块留**适配器本身**：状态字段、
//! 事件泵 `FeishuPlatformAdapter::run_inbound_pump`、[`FeishuPlatformAdapter::connect`]
//! 起的重启 supervisor，以及 `PlatformAdapter` 的出站面。
//!
//! 两条塑造了这套形状的硬约束（详见 `crate::inbound` 模块头）：C2 的 3 秒 ACK 窗口
//! 把一切 `await` 挤到事件泵里；`Client::run(&self, handler: &H, ..)` 的借用边界把
//! `Handler` 挤到独立的 `crate::inbound::InboundBridge` 上。
//!
//! 出站（`send_message` / `edit_message` / 两个节流面 / 上传 / 预算快照）的实现住在
//! `crate::outbound`（自本文件纯搬移）。`PlatformAdapter` 的 trait impl
//! 块留在这里——同一个 trait 的 impl 块不能跨文件拆，出站三方法按行转发过去。口径本身没动：
//! 只有卡片形态（裁定 3，没有 text 兜底），edit 绝不回落 send（裁定 5），send 走
//! per-chat 令牌桶、edit 走 per-message 节拍，两面互不共享（裁定 4）。细节见设计 §6.3。
//!
//! 秘密卫生（本 crate 的规矩，全层只有一份实现）：远端响应体只经
//! `crate::token::body_preview`（掩蔽 + 截断）进入错误串与日志，
//! 并且读取前先设上限（`crate::token::read_capped`）。本模块不打印
//! token、不打印 `app_secret`、不回显原始 body。

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use robit_agent::error::{AgentError, Result};
use robit_chatbot::adapter::{
    ChatMessage, PlatformAdapter, PlatformCaps, PlatformEvent, SendResult, UploadResult,
};
use robit_chatbot::throttle::WaitMode;
use tokio::sync::{mpsc, Mutex};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, warn};

use crate::ack::AckRequest;
use crate::config::FeishuConfig;
use crate::dedup::{SeenEvents, DEDUP_CAP, DEDUP_WINDOW};
use crate::feishu_ws::{Client, Config as WsConfig, Error as WsError, State};
use crate::inbound::{InboundBridge, InboundFrame};
use crate::outbound::{LimiterSlot, OutboundMsg};
use crate::token::TokenCache;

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

/// 一条入站媒体车道的登记表项：投递端 + 车道任务句柄（评审 I-4）。
type MediaLane = (mpsc::UnboundedSender<InboundFrame>, JoinHandle<()>);

/// 飞书平台适配器。入站面见 `inbound` / `media` 两个私有模块，出站面见
/// `crate::outbound`（trait impl 留在这里，按行转发过去）。
pub struct FeishuPlatformAdapter {
    pub(crate) config: FeishuConfig,
    pub(crate) http: reqwest::Client,
    pub(crate) tokens: Arc<TokenCache>,
    /// 事件泵 → manager（`recv_event` 取）。
    pub(crate) tx: mpsc::UnboundedSender<PlatformEvent>,
    rx: Mutex<mpsc::UnboundedReceiver<PlatformEvent>>,
    /// 桥 → 事件泵（无界，理由见模块头）。由 [`Self::take_pump_receiver`] 交给泵。
    pump_rx: StdMutex<Option<mpsc::UnboundedReceiver<InboundFrame>>>,
    /// 连接状态流，由 supervisor 经 [`Self::take_state_receiver`] 取走。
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
    /// 有界：三个登记点都走 `outbound` 里的 `remember_outbound_msg`，它按 `created_ms`
    /// 收口在飞书 14 天可编辑窗（§6.3 C7）与 `OUTBOUND_MSG_CAP` 之内，口径同
    /// `dedup::SeenEvents`。过窗的 id 再 PATCH 本来就会被平台拒，淘汰它是纯赚。
    pub(crate) outbound_msgs: Mutex<HashMap<String, OutboundMsg>>,
    /// **节流面 1**（per-chat 令牌桶，C8 同一用户/群组 5 QPS）：chat_id → limiter。
    /// `SendLimiter` 不是 `Clone`，所以存 `Arc`；按 chat 懒建。
    /// **与 edit 节拍互不共享**：edit 从不 `reserve`，send 从不看 `last_edit_ms`。
    /// 有界：`send_limiter` 按"闲了多久"收口在 `SEND_LIMITER_IDLE_MS` + `SEND_LIMITER_CAP`
    /// 之内，命中即续命——挤掉一个活跃会话的桶等于把它的滑动窗口清零，那是真能超发。
    pub(crate) send_limiters: Mutex<HashMap<String, LimiterSlot>>,
    /// `send_uuid` 的 seq：每次发送调用 +1。与回合标签合起来保证"同一次逻辑发送
    /// （含 token 重取那一次重试）uuid 相同，不同发送必不同"。
    pub(crate) send_seq: AtomicU32,
    /// chat_id → 上一次**失败**的建卡 `(正文指纹, uuid)`（评审 I-3）。
    ///
    /// 只记失败那一次，成功即清（见 `outbound.rs` 的 `note_create_failure` /
    /// `clear_create_failure`）：飞书"同 uuid 一小时内至多成功一条"正是靠这个复用
    /// 挡掉"POST 到了平台、回包丢在路上"的重复发卡。
    /// 每 chat 只占**一格**（同会话后一次失败覆盖前一次），但表本身随历史会话数增长，
    /// 目前**没有**淘汰路径 —— 见 `docs/roadmap.md` 的 per-chat 表收口一条。
    pub(crate) failed_creates: Mutex<HashMap<String, (u64, String)>>,
    pub(crate) shutdown: CancellationToken,
    /// supervisor / 状态消费者共用的两根信号线（连上后清零退避 + 致命放弃）。
    links: LinkSignals,
    /// 入站媒体落盘目录（= manager 的 `{working_dir}/media`，见 §6.2 / C11）。
    pub(crate) media_dir: PathBuf,
    /// 单次媒体下载上限（`[app.context] max_media_bytes`，缺省 20MB）。
    pub(crate) max_media_bytes: u64,
    /// 入站媒体车道表：`chat_id` → (投递端, 车道任务句柄)（评审 I-4）。
    ///
    /// 只在"这条会话此刻有媒体要下（或排队中）"时存在条目，队列排空且通道断开即摘除，
    /// 所以这张表的规模是**同时在飞的会话数**，不是历史会话数。
    pub(crate) media_lanes: Mutex<HashMap<String, MediaLane>>,
    /// 同时在飞的媒体下载上限（评审 I-4 的"小全局并发帽"）。
    ///
    /// 取 3：足够让一个会话的下载不成为全局串行的头，又足够小，不至于让
    /// `N 个会话 × 20MB` 同时占住内存/带宽。
    pub(crate) media_permits: Arc<tokio::sync::Semaphore>,
    /// 单条入站媒体的硬上限（评审 I-4）：**这道界不看 `max_media_bytes == 0`**。
    ///
    /// `shortcut:` 触发条件：本项一旦被产品侧改成"允许 0 = 不限"的真需求，就要
    /// 换成按队列水位动态收紧，而不是把这个常数调大。升级前它一直是常数。
    /// `AtomicU64` 只是为了让用例能把上限压到 KB 级（适配器活在 `Arc` 后面）。
    pub(crate) media_hard_bytes: AtomicU64,
    /// 单次入站媒体下载（含排队）的硬超时，毫秒（评审 I-4）。理由同 `media_hard_bytes`。
    pub(crate) media_timeout_ms: AtomicU64,
    /// 回合回执表情（`crate::ack`）的投递端。`set_typing` 只做一次 `send`，
    /// 所有 HTTP 与状态都在那条工作任务里——回合关键路径上零 await。
    pub(crate) ack_tx: mpsc::UnboundedSender<AckRequest>,
    /// 投递端 → 工作任务的那一头，由 [`Self::spawn_ack_worker`] 取走一次。
    /// 与 `pump_rx` 同形：`Option` + `StdMutex`，取走即空。
    ack_rx: StdMutex<Option<mpsc::UnboundedReceiver<AckRequest>>>,
    /// 回执链路**停用**闩：工作任务不在跑，或平台判定是我们的配置/拼装 bug
    /// （`231001` 表情键名不在官方表里那类——重试永远不会好）。
    /// 置位后 `set_ack` 零投递零请求，只说一次；不影响收发。
    pub(crate) ack_dead: AtomicBool,
}

impl FeishuPlatformAdapter {
    /// 组装入站面，`connect()` 用它，然后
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
        let (ack_tx, ack_rx) = mpsc::unbounded_channel();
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
            failed_creates: Mutex::new(HashMap::new()),
            shutdown,
            links: LinkSignals::default(),
            media_dir,
            max_media_bytes,
            media_lanes: Mutex::new(HashMap::new()),
            media_permits: Arc::new(tokio::sync::Semaphore::new(MEDIA_CONCURRENCY)),
            media_hard_bytes: AtomicU64::new(robit_agent::context::DEFAULT_MAX_MEDIA_BYTES),
            media_timeout_ms: AtomicU64::new(MEDIA_DOWNLOAD_TIMEOUT.as_millis() as u64),
            ack_tx,
            ack_rx: StdMutex::new(Some(ack_rx)),
            ack_dead: AtomicBool::new(false),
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

    /// 取走回执指令通道，交给 [`crate::ack::run_ack_worker`] 消费。
    ///
    /// 与 `pump_rx` 同一条纪律：**没人消费就等于无界增长**——`set_typing` 的 `send`
    /// 永远成功，指令在通道里堆到天荒地老，而用户一枚徽章也看不到。所以
    /// [`Self::spawn_ack_worker`] 用 `expect` 把它变成启动即失败，而不是静默降级。
    pub(crate) fn take_ack_receiver(&self) -> Option<mpsc::UnboundedReceiver<AckRequest>> {
        self.ack_rx.lock().ok()?.take()
    }

    /// 事件泵：从桥上取帧，**在这里**下载入站媒体（C11/C12），再交给 manager。
    ///
    /// 媒体下载在泵里而不是 `on_event` 里，是因为 `on_event` 是同步 fn 且坐在 C2 的
    /// 3 秒 ACK 路径上。
    ///
    /// **评审 I-4 之后的形状**：泵本身**不再等下载**。**每一条** `Message` 帧都被派给该会话的
    /// 串行"车道"（lane）任务，泵立刻回去收下一帧；同会话的后续帧（哪怕只是纯文本）
    /// 排同一条队列，所以**回合顺序不变**，而**别的会话不再被一次
    /// 20MB 下载挡住**（改前整个入站面是一条串行任务，一个慢文件停摆所有聊天）。
    /// 车道里没有附件时不占下载闸门、不发下载请求，纯文本只是过一遍 `record_inbound`。
    /// 车道跑完且队列空了就在锁内自我摘除，不常驻。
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
            let Some(frame) = frame else { break };
            let chat_id = match &frame.event {
                // **每一条** Message 都要走该会话的车道：`record_inbound` 登记触发者
                // （群聊 @ 前缀 + uuid 回合标签）就在车道里，漏掉它等于"群聊回复不再 @ 人"，
                // 而且纯文本会插到正在下载的那条媒体回合前面。
                PlatformEvent::Message(message) => message.sender.chat_id.clone(),
                // 非 Message 事件（断连等）：没有会话状态要登记，直接转发。
                _ => {
                    if self.tx.send(frame.event).is_err() {
                        break; // manager 已退出
                    }
                    continue;
                }
            };
            self.dispatch_media_lane(chat_id, frame).await;
        }
        // 关停：车道任务各自挂在 shutdown 上，会自己走退出腿。
    }

    /// 把这帧排进该会话的媒体车道；没有车道就新建一条。
    ///
    /// **取表、建道、投递必须在一把锁里做完**：车道任务的退出判定是"锁内看见队列空
    /// ⇒ 摘掉条目"，如果这里先释放锁再 send，就可能把帧投给一条刚刚被摘掉、马上就要
    /// 退出的车道——帧会永远躺在没人收的通道里，用户消息静默消失（这一版第一稿就是这么
    /// 写的，用例直接把它抓出来了）。`UnboundedSender::send` 是同步且永不阻塞的，
    /// 所以持锁投递不会把泵卡住。
    async fn dispatch_media_lane(self: &Arc<Self>, chat_id: String, frame: InboundFrame) {
        let mut frame = frame;
        let mut lanes = self.media_lanes.lock().await;
        let live_tx = lanes.get(&chat_id).map(|slot| slot.0.clone());
        if let Some(tx) = live_tx {
            // 车道活着 ⇒ 排队（同会话的后续帧哪怕只是纯文本也排同一条队列，
            // 否则它会插到正在下载的那条媒体回合前面）。
            match tx.send(frame) {
                Ok(()) => return,
                Err(dead) => frame = dead.0,
            }
            // send 失败 ⇒ 条目已经死了：`run_media_lane` panic 退出时 `rx` 随任务一起没了，
            // 而"条目在表里就意味着 tx 还活着"这条推论只覆盖**正常**退出（正常退出前会在
            // 锁内自己摘掉条目）。不摘不重派的话，该会话之后的每一帧都静默消失在死通道里。
            lanes.remove(&chat_id);
            warn!("feishu: 会话媒体车道已失能，摘除条目并重新派活: chat_id={chat_id}");
        }
        let (tx, rx) = mpsc::unbounded_channel::<InboundFrame>();
        let lane = Arc::clone(self);
        let id = chat_id.clone();
        let handle = tokio::spawn(async move { lane.run_media_lane(id, rx).await });
        // **先登记再投帧**。反过来写有个真竞态：车道任务收完这一帧就走到"队列空 ⇒ 摘条目"，
        // 而条目还没被插进去 → 摘掉的是空气，随后我们插进去一条已经没有人在收的条目，
        // 该会话之后的每一帧都永远躺在死通道里（消息静默消失）。
        lanes.insert(chat_id, (tx.clone(), handle));
        // 同锁内投递：条目对本次 send 可见，摘除判定不可能插到中间。
        // 唯一的失败来源是 `run_media_lane` 已经因 `shutdown` 取消而返回（rx 随之 drop）；
        // 那种情况下进程正在下线，这一帧没人收是预期行为，不是静默丢消息的 bug。
        if tx.send(frame).is_err() {
            debug!("feishu: 媒体车道已随关停退出，本帧不再投递（进程在下线）");
        }
    }

    /// 单次入站媒体下载的硬超时（含排队）。用例靠改 `media_timeout_ms` 压缩等待。
    pub(crate) fn media_timeout(&self) -> Duration {
        Duration::from_millis(self.media_timeout_ms.load(Ordering::Relaxed))
    }

    /// 一条会话车道：**串行**处理该会话的帧（下载受全局并发闸门 + 硬超时约束），
    /// 处理完即转发。
    ///
    /// 摘除判定必须在 `media_lanes` 锁内做：泵插帧也持同一把锁，所以"我们看见队列空"
    /// 与"泵把新帧交进这条车道"不可能同时成立——要么它先插（我们 `try_recv` 看得见、
    /// 带着那帧继续跑），要么它后插（看不见条目，自然新建一条车道）。
    ///
    /// 退出条件：`shutdown` 取消（进程在下线，扔下队列），或通道断开且队列空。
    async fn run_media_lane(
        self: Arc<Self>,
        chat_id: String,
        mut rx: mpsc::UnboundedReceiver<InboundFrame>,
    ) {
        loop {
            let frame = tokio::select! {
                biased;
                maybe = rx.recv() => maybe,
                _ = self.shutdown.cancelled() => None,
            };
            let Some(InboundFrame { message_id, event }) = frame else {
                return;
            };
            match event {
                PlatformEvent::Message(mut message) => {
                    // 每一条 Message 都登记，**无论有没有附件**：出站 @ 前缀与 uuid 的
                    // 回合标签读的就是这张表，漏一条文本等于群聊回复静默不 @ 人。
                    self.record_inbound(&message, message_id.as_deref()).await;
                    // 没有附件就不占全局闸门、不发下载请求——否则纯文本要为一次
                    // 空下载排队，I-4 拆车道的意义正好被抵消。
                    if !message.attachments.is_empty() {
                        // 全局并发闸门：拿不到就一直排队的等于没有上限，所以它自己也要有界。
                        let permit = match tokio::time::timeout(
                            self.media_timeout(),
                            self.media_permits.acquire(),
                        )
                        .await
                        {
                            Ok(Ok(permit)) => Some(permit),
                            _ => {
                                warn!(
                                    "feishu: 媒体下载并发闸门排队超 {:?}，本条按无附件转发: chat_id={chat_id}",
                                    self.media_timeout()
                                );
                                None
                            }
                        };
                        // 整个下载带硬超时：一条永远不结束的流不能把这条车道（= 该会话的
                        // 后续回合）永久占住。
                        let outcome = tokio::time::timeout(
                            self.media_timeout(),
                            self.attach_media(&mut message, message_id.as_deref()),
                        )
                        .await;
                        drop(permit);
                        if outcome.is_err() {
                            warn!(
                                "feishu: 入站媒体下载超时 {:?}，本条按无附件转发: chat_id={chat_id}",
                                self.media_timeout()
                            );
                            message.attachments.clear();
                        }
                    }
                    if self.tx.send(PlatformEvent::Message(message)).is_err() {
                        return; // manager 已退出
                    }
                }
                other => {
                    if self.tx.send(other).is_err() {
                        return;
                    }
                }
            }
            // 摘除判定必须在 `media_lanes` 锁内做，且与泵的投递共用同一把锁：
            // 泵"看见条目 → 投帧"与本函数"看见队列空 → 摘条目"不可能交叉发生，
            // 所以既不会把帧投给正在退出的车道，也不会留下没人收的条目。
            let mut lanes = self.media_lanes.lock().await;
            if rx.is_empty() {
                lanes.remove(&chat_id);
                return;
            }
            // 队列里还有东西 ⇒ 条目留着，下一轮 `rx.recv()` 直接取到它。
            drop(lanes);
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

/// 测试期的构造入口（生产路径走 `connect()`）。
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

/// 入站媒体下载的**全局**并发上限（评审 I-4）。3 条同时在飞：再多就是拿
/// 带宽和内存换一个本来就串行落盘的目录。
const MEDIA_CONCURRENCY: usize = 3;

/// 单条入站媒体从排队到落盘的硬上限（评审 I-4）。
///
/// `reqwest` 侧已有 connect 10s / read 空闲 90s（`with_http`），但那是**单次操作**的
/// 界；一条"每隔 89s 吐一个字节"的流可以合法地永远不结束，把该会话的车道永久占住。
/// 这一层是**整次下载**的界。
const MEDIA_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(120);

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
pub(crate) async fn sleep_or_shutdown(dur: Duration, shutdown: &CancellationToken) -> bool {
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

/// **后台任务看门狗**（评审 I-1）。
///
/// 改前 `connect()` 把三个 `JoinHandle` 全丢了（`let (_pump, _states) = …` + 裸
/// `tokio::spawn(supervisor_loop(…))`），而 vendored 层没有 `catch_unwind`：任何
/// 一个任务 panic 都会**静默**打死它。最坏的那条路是 pump 死掉——`manager.run()`
/// 从此永久等在 `recv_event()` 上（`adapter.tx` 还活着，通道永不关闭），进程带着
/// 一条已经聋了的长连接继续跑，收到 SIGTERM 才以 **0** 退出，外部监督既看不见
/// 告警也没有重启理由。
///
/// 处置复用 supervisor 永久拒绝那条已经有的接线（`LinkSignals::mark_fatal` +
/// `Disconnected` + `shutdown.cancel()`），因此宿主侧只需认得"致命"这一个事实；
/// 退出码本身归 `main.rs`（见 M-3 的分族）。
///
/// `biased` 让关停先于"任务结束"被看见：一次 Ctrl+C 会让三个任务都正常返回，
/// 那是预期收尾，不是事故。返回值 `Some((名字, 是否 panic))` 只为可断言性——
/// 副作用（标志 / 事件 / cancel）在返回前已经全部做完。
async fn watch_links<A, B, C>(
    pump: (&'static str, JoinHandle<A>),
    observer: (&'static str, JoinHandle<B>),
    supervisor: (&'static str, JoinHandle<C>),
    links: LinkSignals,
    events: mpsc::UnboundedSender<PlatformEvent>,
    shutdown: CancellationToken,
) -> Option<(&'static str, bool)> {
    let (pump_name, mut pump) = pump;
    let (observer_name, mut observer) = observer;
    let (supervisor_name, mut supervisor) = supervisor;
    let died = tokio::select! {
        biased;
        _ = shutdown.cancelled() => return None,
        r = &mut pump => (pump_name, r.is_err()),
        r = &mut observer => (observer_name, r.is_err()),
        r = &mut supervisor => (supervisor_name, r.is_err()),
    };
    let (name, panicked) = died;
    error!(
        "feishu: 后台链路任务 {name} 提前结束（{}）⇒ 判定长连接已失能，主动收摊\
         （不收摊的话 manager.run 会永久挂在 recv_event 上，进程还以 0 退出）",
        if panicked { "panic" } else { "意外返回" }
    );
    if events.send(PlatformEvent::Disconnected).is_err() {
        debug!("feishu: manager 已退出，看门狗的 Disconnected 无人接收");
    }
    links.mark_fatal();
    shutdown.cancel();
    Some(died)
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

        let (pump, observer) = adapter.spawn_channels();

        let bridge = adapter.bridge();
        let token = shutdown.clone();
        let events = adapter.tx.clone();
        let supervisor = tokio::spawn(supervisor_loop(
            events,
            move || {
                let client = Arc::clone(&client);
                let bridge = Arc::clone(&bridge);
                let token = token.clone();
                async move { client.run(bridge.as_ref(), token.cancelled()).await }
            },
            shutdown.clone(),
            adapter.links.clone(),
        ));

        // 三个句柄一次交给看门狗（评审 I-1）：句柄只能有一个主人，所以这里
        // **移动**进去，`connect()` 自己不再留副本。
        tokio::spawn(watch_links(
            ("pump", pump),
            ("state observer", observer),
            ("supervisor", supervisor),
            adapter.links.clone(),
            adapter.tx.clone(),
            shutdown,
        ));

        Ok(adapter)
    }

    /// 取走两条无界通道并各起一个消费任务。**两条都必须在这里被取走**：
    /// 忘接泵不会有任何报错，事件只会在通道里堆到天荒地老，而 `ChatbotManager` 的
    /// `recv_event()` 永久挂起——所以这里用 `expect` 把它变成启动即失败。
    /// 返回两个句柄：`connect()` 把它们**一次交给看门狗**（评审 I-1：句柄只能有一个主人，
    /// 交出去之后由看门狗负责"任务提前结束 ⇒ 判定链路失能"），自己不留副本；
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

        // 第三条：回合回执表情。**句柄故意不进看门狗**——这条链路失能只意味着
        // "没有徽章"，把它接进 `watch_links` 就等于让一次表情失败去判长连接链路 fatal
        // （进而走 203 退出码），那是本末倒置。它自己会收敛：任务退出后 `send` 失败，
        // `set_ack` 置 `ack_dead` 并 WARN 一次，之后零请求。
        drop(self.spawn_ack_worker());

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

#[async_trait]
impl PlatformAdapter for FeishuPlatformAdapter {
    fn capabilities() -> PlatformCaps {
        // 改 caps 取值是行为变更（C13），须进 CHANGELOG；这里原样转发基座口径。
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

    /// 原地编辑卡片。**绝不回落成 send**（§2 反目标），走**节流面 2**（per-message 节拍），
    /// **从不碰 per-chat 令牌桶**（裁定 4/5）。实现见
    /// 实现见 `crate::outbound` 的 `edit_card`（纯搬移）。
    async fn edit_message(&self, chat_id: &str, msg_id: &str, text: &str) -> Result<()> {
        self.edit_card(chat_id, msg_id, text).await
    }

    /// 上传媒体换资源 key（C12）。实现见
    /// 实现见 `crate::outbound` 的 `upload_media`（纯搬移）。
    async fn upload_file(
        &self,
        chat_id: &str,
        file_path: &str,
        media_type: &str,
    ) -> Result<UploadResult> {
        self.upload_media(chat_id, file_path, media_type).await
    }

    /// 发媒体消息，`file_url` 装的是资源 key。实现见
    /// 实现见 `crate::outbound` 的 `send_media_card`（纯搬移）。
    async fn send_media_message(
        &self,
        chat_id: &str,
        file_url: &str,
        file_name: &str,
        media_type: &str,
    ) -> Result<SendResult> {
        self.send_media_card(chat_id, file_url, file_name, media_type)
            .await
    }

    async fn recv_event(&self) -> Result<PlatformEvent> {
        let mut rx = self.rx.lock().await;
        rx.recv().await.ok_or_else(|| {
            internal("feishu inbound channel closed（事件泵与 manager 都已退出）".to_string())
        })
    }

    /// 回执表情开关走配置（`channels.feishu_bot.typing`），不只看 caps——
    /// 与微信那条 `typing_enabled()` 覆写同形，基座只在构造期取一次 caps 快照（C13）。
    fn typing_enabled(&self) -> bool {
        Self::capabilities().supports_typing && self.config.ack_enabled
    }

    /// 把回合的忙闲状态渲染成一枚表情回复（飞书没有原生 typing 接口，见 `crate::ack`）。
    ///
    /// 契约三条全在 `set_ack` 里兑现：立刻返回（只投递进通道）、幂等（去重在那条任务里）、
    /// 失败不外泄（内部只 `debug`/`warn`，恒返回 `Ok`）。
    async fn set_typing(&self, chat_id: &str, active: bool) -> Result<()> {
        self.set_ack(chat_id, active).await;
        Ok(())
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
    ///
    /// **回执表情在夹具里是关的**：打开它会让每一次回合多发两条表情请求，而出站用例
    /// 靠"请求总数可点"钉幂等与节流（`send_with_token_retry` 那条 2+2 的钉子），
    /// 混进表情请求就会把它们的计数搅浑。`ack` 模块自带开了回执的夹具。
    pub(crate) fn feishu_config(domain: &str) -> FeishuConfig {
        FeishuConfig {
            app_id: "cli_test".into(),
            app_secret: "secret_test".into(),
            domain: domain.into(),
            throttle: ThrottleConfig::default(),
            edit_min_interval: Duration::from_millis(250),
            ack_enabled: false,
            ack_emoji: "Typing".into(),
            ack_hold: Duration::from_secs(600),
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

    /// 平台标识与 caps（裁定 5；取值口径见设计 §6.5）。
    #[test]
    fn platform_identity_is_feishu() {
        assert_eq!(FeishuPlatformAdapter::platform_name(), "feishu");
        // 原来这里比 `capabilities()` 与 `PlatformCaps::feishu()` 的 Debug 串——**恒真**：
        // 前者字面 return 后者，改坏 caps 两边一起变，什么都测不到。改成钉住出站路径
        // 真正依赖的能力位。
        let caps = FeishuPlatformAdapter::capabilities();
        assert!(caps.supports_edit, "原地编辑的前提，edit_message 全靠它");
        // 出站按"整卡替换"取回合全文，靠的是这个位（设计 §6.6 / 基座 flush_buffer 分支）。
        assert!(
            caps.edits_in_place,
            "飞书 PATCH 是整卡替换，基座必须带全量；漏掉这条就会退回每帧增量"
        );
        assert_eq!(
            caps.max_message_length,
            PlatformCaps::feishu().max_message_length,
            "caps 必须转发基座取值，不在平台侧另定一套"
        );
        // §6.5 落地值（C13 行为变更）：7400 而不是预留的 30000。断的是**适配器转发出来的**
        // 那个值，所以基座取值被改回去时这里会红——上一条恒真的洞由这条补上。
        assert_eq!(caps.max_message_length, 7400, "§6.5：卡片正文的字符预算");
        assert_eq!(caps.max_upload_size, 30 * 1024 * 1024, "C12：文件 30MB");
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
    // ===================================================== 接线与重启循环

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

    /// **接线里最关键的一条**：`connect()` 之后，往桥 `on_event` 投一条事件，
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

    /// 代替"本该活到关停"的后台任务：永远等下去，直到被 drop。
    async fn wait_forever<T>() -> T {
        std::future::pending::<()>().await;
        unreachable!()
    }

    /// **I-1 的核心**：三个后台任务里任何一个 panic，`manager.run()` 不会知道——
    /// 它永久等在 `recv_event()` 上（泵死了但 `adapter.tx` 还活着），于是进程带着
    /// 一个**已经聋了的长连接**继续跑，退出码还是 0。看门狗必须把它变成
    /// `Disconnected` + 致命标志 + `shutdown.cancel()`。
    ///
    /// 断言的比较对象：看门狗返回的 `(名字, 是不是 panic)`、`links.is_fatal()`、
    /// 事件通道里**真的取到**一条 `PlatformEvent::Disconnected`、以及 token 已取消。
    ///
    /// 测法是**真 spawn 一个 panic 的任务**再把它交给看门狗，不是喂假 future：
    /// "任务 panic 只以 `JoinError` 回来、不会打死看门狗"这一环正是 spawn 边界提供的，
    /// 也就是评审要的"钉在生产接缝上"。
    #[tokio::test]
    async fn watch_links_contains_a_panicking_pump() {
        let (events, mut rx) = mpsc::unbounded_channel();
        let shutdown = CancellationToken::new();
        let links = LinkSignals::default();
        let pump = tokio::spawn(async {
            panic!("故意让泵炸掉");
        });
        let observer = tokio::spawn(wait_forever::<usize>());
        let supervisor = tokio::spawn(wait_forever::<()>());

        let died = tokio::time::timeout(
            Duration::from_secs(10),
            watch_links(
                ("pump", pump),
                ("state observer", observer),
                ("supervisor", supervisor),
                links.clone(),
                events,
                shutdown.clone(),
            ),
        )
        .await
        .expect("看门狗必须在泵死掉后自己收摊，而不是永远等下去");
        assert_eq!(
            died,
            Some(("pump", true)),
            "要指名死的是哪一个，并认定它是 panic（不是干净返回）"
        );
        assert!(
            links.is_fatal(),
            "panic 必须置致命标志（宿主据此非 0 退出）"
        );
        assert!(
            shutdown.is_cancelled(),
            "致命路径必须自己 cancel，让其余任务走退出腿"
        );
        let got = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("必须给 manager 投一条 Disconnected（它靠这个从 recv_event 回来）")
            .expect("通道没关");
        assert!(matches!(got, PlatformEvent::Disconnected), "{got:?}");
    }

    /// 正常关停**不算事故**：`shutdown` 已取消时看门狗要安静退出，
    /// 不得置致命标志、不得投 `Disconnected`（否则一次 Ctrl+C 就变成"永久离线"）。
    #[tokio::test]
    async fn watch_links_stays_quiet_on_intentional_shutdown() {
        let (events, mut rx) = mpsc::unbounded_channel();
        let shutdown = CancellationToken::new();
        let links = LinkSignals::default();
        // 三个任务都跟着关停一起正常结束。
        let closing = shutdown.clone();
        let pump = tokio::spawn(async move {
            closing.cancelled().await;
        });
        let closing = shutdown.clone();
        let observer = tokio::spawn(async move {
            closing.cancelled().await;
            0usize
        });
        let closing = shutdown.clone();
        let supervisor = tokio::spawn(async move {
            closing.cancelled().await;
        });
        shutdown.cancel();

        let outcome = tokio::time::timeout(
            Duration::from_secs(10),
            watch_links(
                ("pump", pump),
                ("state observer", observer),
                ("supervisor", supervisor),
                links.clone(),
                events,
                shutdown.clone(),
            ),
        )
        .await
        .expect("关停路径必须立刻返回");
        assert!(outcome.is_none(), "关停不该报「有任务死了」: {outcome:?}");
        assert!(
            !links.is_fatal(),
            "一次 Ctrl+C 不是永久离线，不许置致命标志"
        );
        assert!(rx.try_recv().is_err(), "关停不该给 manager 投 Disconnected");
    }

    /// 任务**自己干净返回**（没 panic、也没关停）同样是事故：这三个任务本该活到
    /// 关停，提前返回意味着链路再也不会给 manager 投事件。看门狗要抓，但标成非 panic。
    #[tokio::test]
    async fn watch_links_flags_an_unexpected_clean_exit_too() {
        let (events, mut rx) = mpsc::unbounded_channel();
        let shutdown = CancellationToken::new();
        let links = LinkSignals::default();
        let died = tokio::time::timeout(
            Duration::from_secs(10),
            watch_links(
                ("pump", tokio::spawn(async {})),
                ("state observer", tokio::spawn(async { 0usize })),
                ("supervisor", tokio::spawn(async {})),
                links.clone(),
                events,
                shutdown.clone(),
            ),
        )
        .await
        .expect("任务都返回了，看门狗必须收摊");
        assert!(
            matches!(died, Some((_, false))),
            "意外干净退出也要被抓住并标成非 panic: {died:?}"
        );
        assert!(links.is_fatal(), "提前收摊同样要置致命标志");
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(10), rx.recv())
                .await
                .expect("要投 Disconnected")
                .expect("通道没关"),
            PlatformEvent::Disconnected
        ));
    }

    /// **生产接缝的半边**：`connect()` 必须把**三个**句柄都交给看门狗，
    /// 而不是像改前那样 `let (_pump, _states) = ...` 丢掉。`--lib` 里跑不了真
    /// `#[tokio::main]`，所以这里钉源码形状（同 `main_turns_a_fatal_supervisor_...` 的做法）；
    /// 上面三条用例钉的是被接线的那个函数**真的**会 Disconnected + 置致命标志。
    #[test]
    fn connect_hands_all_three_handles_to_the_watchdog() {
        let source = include_str!("platform.rs");
        let start = source
            .find("pub async fn connect(")
            .expect("connect() 必须存在于 platform.rs");
        let end = source[start..]
            .find("Ok(adapter)")
            .map(|at| start + at)
            .expect("connect() 末尾应返回 adapter");
        let wiring = &source[start..end];

        // 改前的形状是 `let (_pump, _states) = adapter.spawn_channels();` + 裸 `tokio::spawn(supervisor_loop(...))`
        assert!(
            !wiring.contains("let (_pump"),
            "句柄又被丢弃了：panic 会静默打死整条链路"
        );
        assert!(
            wiring.contains("watch_links("),
            "connect() 必须起看门狗，否则三个任务的 JoinHandle 没人看"
        );
        // 三个都要被看着：pump / observer / supervisor 各出现一次
        for handle in ["pump", "observer", "supervisor"] {
            assert!(
                wiring.contains(handle),
                "看门狗少看一个任务（{handle}）: {wiring}"
            );
        }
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

    /// 退出码的另一半在 `main.rs`：把致命标志变成**专属**非 0 码。钉的是 main 判定分支的
    /// **源码形状**（`--lib` 里跑不了 `#[tokio::main] fn main`）；真二进制的 exit code 属
    /// 真机冒烟。也就是说：这条证明"main 读了标志、且在优雅收尾之后按标志退出"这段
    /// 代码存在且顺序对，**不**证明真进程实测退出码。
    ///
    /// 评审 M-3 之后要求的是**分流**而不只是"非 0"：致命链路必须与"用户按了两下
    /// Ctrl+C"（`spawn_shutdown_watch` 自己的 `exit(1)`）以及"工作目录锁被占"分开，
    /// 否则 `Restart=on-failure` 会把一次人为强退当成崩溃反复拉起。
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
            "std::process::exit(exit_code::LINK_FATAL)",
        ] {
            let at = after_run[cursor..]
                .find(step)
                .unwrap_or_else(|| panic!("main 的致命退出分支缺了一环或顺序不对: {step}"));
            cursor += at + 1;
        }
        assert!(
            after_run
                .matches("std::process::exit(exit_code::LINK_FATAL)")
                .count()
                == 1,
            "LINK_FATAL 只能挂在 fatal 分支上，Ctrl+C 那条腿必须仍是 0"
        );
    }

    /// **M-3 的分流本身**：三个终局各自有自己的码，且都不与强退的 1 相撞；
    /// 首次运行缺配置不得再以 panic（101）收场。
    ///
    /// 断言的比较对象是 `main.rs` 的源码：常量取值互不相同、四处退出点各用自己的常量、
    /// 启动段不再有 `.expect(`。
    #[test]
    fn exit_codes_are_split_apart_and_first_run_does_not_panic() {
        let source = include_str!("main.rs");
        let table = |name: &str| -> i64 {
            let at = source
                .find(&format!("pub const {name}"))
                .unwrap_or_else(|| panic!("main.rs 少了退出码常量 {name}"));
            let rest = &source[at..];
            let eq = rest.find('=').expect("常量应有赋值");
            let digits: String = rest[eq + 1..]
                .chars()
                .skip_while(|c| !c.is_ascii_digit())
                .take_while(|c| c.is_ascii_digit())
                .collect();
            digits
                .parse()
                .unwrap_or_else(|_| panic!("{name} 的退出码应是十进制整数"))
        };
        let lock = table("LOCK_HELD");
        let config = table("CONFIG");
        let fatal = table("LINK_FATAL");
        assert!(
            lock != config && lock != fatal && config != fatal,
            "三个终局必须可区分，got lock={lock} config={config} fatal={fatal}"
        );
        // 刻意避开 1：robit-chatbot 的二次 Ctrl+C 用的就是 1，撞了就分不开"人为强退"。
        for (name, code) in [
            ("LOCK_HELD", lock),
            ("CONFIG", config),
            ("LINK_FATAL", fatal),
        ] {
            assert_ne!(code, 1, "{name} 不得与强退的 1 相撞");
            assert!(code > 1, "{name} 应在 1 之外，got {code}");
        }

        // 启动段不得再 panic：五处 `.expect(...)` 全部换成 eprintln! + exit(CONFIG)。
        // （`current_dir().expect` 不在其列：那是 OS 层面的"拿不到工作目录"，真发生就是
        //  环境坏了，panic 反而合适。）
        let startup = &source[..source.find("let mut config =").expect("config 装载点")];
        let wiring = &source[startup.len()..source.find("manager.run(").expect("run 点")];
        assert!(
            !wiring.contains(".expect("),
            "装载与连接段里还有 .expect()，首次运行会以 panic(101) 收场而不是人话 + 专属码"
        );
        assert_eq!(
            wiring
                .matches("std::process::exit(exit_code::CONFIG)")
                .count(),
            5,
            "缺配置 / LLM 初始化失败 / 飞书段缺失 / 首次连接失败 / manager 构造失败 \
             五处都要走 CONFIG，实测不是 5 处"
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
    /// 运行时的日志形状属真机冒烟（设计 §6.9 末段）。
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

    /// `main.rs` 的链条是"漏一环就编不过或静默少一步"的形状（曾漏过 skill 装配）。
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
