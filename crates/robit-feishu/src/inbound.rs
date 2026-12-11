//! 长连接 → 事件泵 的**入站桥**（[`Handler`] 的实现处）。
//!
//! 本模块是 `platform.rs` 四分拆的产物，**行为逐字未变**。载荷映射在
//! [`crate::inbound_map`]，适配器与事件泵在 [`crate::platform`]；这里只有那座桥。
//!
//! 塑造这个模块形状的两条硬约束：
//!
//! 1. **C2 的 3 秒 ACK 窗口**：`Handler::on_event` 是同步 fn，ACK 在它返回之后才发。
//!    所以它体内只做「判重 + 纯函数映射 + 通道投递」：绝不 `await`、绝不 panic。
//!    投递通道是**无界**的：`Handler` 返回 `()` 没有失败通路，而 vendored 层在 handler
//!    返回后**无条件**回 `{"code":200}` —— 有界队列满即丢 = 已 ACK = 永久丢消息。
//! 2. **`Handler` 挂在 [`InboundBridge`] 上，不挂在适配器上**：`Client::run(&self,
//!    handler: &H, ..)` 把 `&H` 借给整个会话循环，挂在适配器上会与适配器自身的
//!    可变方法形成借用冲突（vendored 层 `Client::run` 的签名边界）。
//!
//! 设计：`docs/robit-rfc-feishu-bot-design.md` §6.2。

use std::sync::{Arc, Mutex as StdMutex};

use robit_chatbot::adapter::PlatformEvent;
use serde_json::Value;
use tokio::sync::mpsc;
use tracing::{debug, warn};

use crate::dedup::{event_key, now_ms, SeenEvents};
use crate::feishu_ws::{Event, Handler, State};
use crate::inbound_map::{build_chat_message, event_type_of};

/// 桥 → 事件泵的一帧：投出去的 `PlatformEvent` + 这条消息自己的 `message_id`。
///
/// **偏离裁定 2 的字段形状之处**（那里写的是 `tx: UnboundedSender<PlatformEvent>`）：
/// 媒体下载端点是 `/im/v1/messages/{message_id}/resources/{file_key}`（C11/C12），
/// 必须 `message_id` 与 `file_key` **成对**，而 `PlatformEvent::Message` 里没有任何
/// 地方能带上 message_id（`ChatMessage` 是基座公共类型，宿主侧不改它）。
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
        // 只做通道投递：supervisor 的 `observe_states` 把它取干并落日志（外加"连上过"的清零
        // 信号）。事件通道上的 `PlatformEvent::Disconnected` **只**由 supervisor 在永久
        // 错误时投——照状态投事件会让基座在每次网络抖动时拆掉全部会话（扩展出站时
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

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::{Arc, Mutex};

    use serde_json::json;

    use crate::dedup::{SeenEvents, DEDUP_CAP, DEDUP_WINDOW};
    use crate::inbound_map::tests::{message_event, with};

    use super::*;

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

    /// 装成 `Event` 交给 `on_event`。`pub(crate)`：媒体泵与适配器用例走同一条投递路径。
    pub(crate) fn ws_event(payload: Value) -> Event {
        Event {
            message_id: "frame-1".to_string(),
            trace_id: "trace-1".to_string(),
            payload,
        }
    }

    // ----------------------------------------------------------- 桥（Handler 侧）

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

    /// `on_state` 把状态投给 supervisor，supervisor 据此生成 Disconnected。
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
        let source = include_str!("inbound.rs");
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

    /// C2 的传递闭包：`on_event` 回 ACK 之前还会走进 `dedup.rs` 与 `inbound_map.rs`，
    /// 那两片的**生产区**同样不许出现 `await` / `unwrap()` / `expect(` / `panic!`——
    /// 在同步 `Handler` 里一次 panic 就等于没回 ACK，整条长连接被打死。
    ///
    /// 分界取第一个顶层 `#[cfg(test)]`：测试区里的 `unwrap` 是断言工具，不归这条纪律管。
    /// 只有分界还不够——它一旦被前移到 ACK 入口之前，被扫描的生产区就缩成空段，
    /// 那条扫描随之变成永真的空转。所以同时断言**被扫描的那段确实装着 ACK 路径的入口**
    /// （`event_key` / `seen` 判重，`event_type_of` / `build_chat_message` 映射）。
    #[test]
    fn ack_window_covers_inbound_dependencies_too() {
        for (name, source, entries) in [
            (
                "dedup.rs",
                include_str!("dedup.rs"),
                ["fn event_key", "fn seen("],
            ),
            (
                "inbound_map.rs",
                include_str!("inbound_map.rs"),
                ["fn event_type_of", "fn build_chat_message"],
            ),
        ] {
            let cut = source
                .find("\n#[cfg(test)]")
                .unwrap_or_else(|| panic!("{name} 应有顶层 #[cfg(test)] 测试区"));
            let prod = &source[..cut];
            for entry in entries {
                assert!(
                    prod.contains(entry),
                    "{name} 被扫描的生产区里找不到 ACK 路径入口 {entry} ⇒ 分界被切错了，这条断言在空转"
                );
            }
            for forbidden in [".await", "block_on", ".unwrap()", "expect(", "panic!"] {
                assert!(
                    !prod.contains(forbidden),
                    "{name} 的生产区里出现了 {forbidden}，会吃掉 C2 的 3 秒 ACK 窗口或打死连接"
                );
            }
        }
    }
}
