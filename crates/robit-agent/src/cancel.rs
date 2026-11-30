//! 回合级取消（turn cancellation）。
//!
//! ## 为什么需要它
//!
//! 取消此前只有一条路：宿主发 `FrontendMessage::Cancel`。但 `message_rx` 只在
//! `Agent::run()` 的顶层 `select!` 被读取，`run_turn().await` 期间**完全不读**
//! （见 `docs/robit-rfc-context-command.md` §5.5）。于是三个前端各自写下的
//! "停止当前执行"其实都是空操作：
//!
//! | 宿主 | 现状 |
//! |---|---|
//! | TUI `Ctrl+D` | 发 `Cancel`，排在队尾；且注释声称 "cancel the in-flight operation" |
//! | GUI `cancel` | 自建 `CancellationToken`，watcher 收到后又翻译回 `Cancel` 塞进同一条队列 |
//! | Bot `/stop` | 同样发 `Cancel`，并回复"已发送停止信号" |
//!
//! `Cancel` 真正取消的只有 async 后台任务（生图那类，见 `handle_cancel_all`），
//! 普通流式回合根本没有任何取消对象可寻。本模块把取消从**消息通道**搬到
//! **共享句柄**——与 `ContextWatcher` 同一个范式（P1）：Agent 写、宿主读，
//! 不排队、不往返，回合进行中照样即时生效。
//!
//! ## 取消能停到哪一层（诚实边界）
//!
//! - ✅ 停止继续接收 SSE 流（逐 chunk 检查点，已流出的文本保留）
//! - ✅ 不再进入下一个 agent step（不再发起新的 LLM 调用）
//! - ✅ 不再执行尚未开跑的工具批次
//! - ❌ **不杀掉正在执行的同步工具进程**。`ToolContext::cancel_token` 目前没有任何
//!   工具轮询（`grep cancel_token.(is_cancelled|cancelled)` 在 `tool/*.rs` 零命中），
//!   `bash` 也没有 kill 路径。所以取消发生在一批工具执行中时，那一批会跑完，
//!   然后才在 step 边界停下来。要真正做到进程级中断，需要给 bash 接
//!   `child.kill()` 并让各工具轮询 token——那是独立的能力，不在本模块范围。
//!
//! 锁纪律沿用 `tool::task_registry`：`std::sync::Mutex`，临界区内绝不 `.await`。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

/// 宿主与 Agent 共享的回合取消句柄。可廉价 clone。
///
/// 用法：Agent 在每个回合开始时 [`begin`](Self::begin) 拿一份**本回合专属**的
/// token 并在各检查点轮询；宿主随时 [`cancel`](Self::cancel) 中断当前回合。
/// `cancel` 会顺手装填一个全新 token，因此**下一回合不受上一次取消的影响**——
/// 宿主空闲时误按取消也不会把会话永久打死。
#[derive(Debug, Clone)]
pub struct TurnCancel {
    current: Arc<Mutex<CancellationToken>>,
    active: Arc<AtomicBool>,
}

impl Default for TurnCancel {
    fn default() -> Self {
        Self::new()
    }
}

impl TurnCancel {
    pub fn new() -> Self {
        Self {
            current: Arc::new(Mutex::new(CancellationToken::new())),
            active: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Agent 侧：标记回合开始，返回本回合的 token。
    ///
    /// 可见性对齐 `ContextWatcher::update` / `TaskRegistry::insert` 的先例：
    /// 写入面留 `pub`（宿主只该读 `is_active` / 调 `cancel`），这样宿主的
    /// 会话记录与测试都能构造出「回合进行中」这一状态。
    ///
    /// 回合内所有检查点都用这一份**快照**，不要每步重新 `current()`——否则
    /// 中途 `cancel()` 换上的新 token 会让已取消的回合误以为自己重获清白。
    pub fn begin(&self) -> CancellationToken {
        self.active.store(true, Ordering::Release);
        self.current()
    }

    /// Agent 侧：标记回合结束（无论正常还是被取消）。
    pub fn end(&self) {
        self.active.store(false, Ordering::Release);
    }

    /// 当前是否有进行中的回合。
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    /// 取当前 token（一般只有 Agent 内部需要）。
    pub fn current(&self) -> CancellationToken {
        self.current
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    /// 取消正在进行的回合，并立刻装填新 token。
    ///
    /// 返回 `true` = 确有进行中的回合被取消；`false` = 当前空闲，什么也没发生。
    /// 宿主可据此区分「已停止」与「当前没有进行中的回合」两种回显，
    /// 而不是无脑承诺"已停止"（旧 `/stop` 正是这样骗用户的）。
    pub fn cancel(&self) -> bool {
        let was_active = self.active.swap(false, Ordering::AcqRel);
        if let Ok(mut guard) = self.current.lock() {
            // 顺序至关重要：**先取消旧的，再装填新的**。
            // CancellationToken 被 drop 并不会自我取消，若直接覆盖，持有旧 token
            // 快照的回合永远读不到取消——整个机制退化成本来要修的那个空操作。
            guard.cancel();
            *guard = CancellationToken::new();
        }
        was_active
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_aborts_the_held_snapshot() {
        let tc = TurnCancel::new();
        let turn = tc.begin();
        assert!(!turn.is_cancelled());
        assert!(tc.cancel(), "有回合在跑时应报告已取消");
        assert!(turn.is_cancelled(), "回合持有的 token 必须立刻可见取消");
        assert!(!tc.is_active(), "cancel 后 active 归位");
    }

    /// 关键回归：空闲时取消不得把会话永久打死。
    /// 若 `cancel()` 不装填新 token，下一次 `begin()` 会拿回已取消的 token，
    /// 之后每个回合都在第一个检查点自毁。
    #[test]
    fn cancel_when_idle_does_not_poison_next_turn() {
        let tc = TurnCancel::new();
        assert!(!tc.cancel(), "空闲时应报告没有回合被取消");
        let next = tc.begin();
        assert!(
            !next.is_cancelled(),
            "空闲期的取消不得污染下一回合（必须装填新 token）"
        );
    }

    #[test]
    fn each_turn_gets_its_own_token() {
        let tc = TurnCancel::new();
        let first = tc.begin();
        tc.end();
        tc.cancel();
        let second = tc.current();
        assert!(first.is_cancelled());
        assert!(!second.is_cancelled());
    }

    #[test]
    fn clones_share_the_same_state() {
        let tc = TurnCancel::new();
        let held = tc.begin();
        let host_copy = tc.clone();
        assert!(host_copy.is_active());
        assert!(host_copy.cancel());
        assert!(held.is_cancelled());
        assert!(!tc.is_active());
    }
}
