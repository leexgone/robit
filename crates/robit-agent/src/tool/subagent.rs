//! 子智能体（subagent）：把**自包含**的子任务派给一个独立运行的内层 `Agent`，
//! 它在后台跑完，父只收到一份报告。
//!
//! 设计依据 [`docs/robit-rfc-subagent.md`](../../../../docs/robit-rfc-subagent.md)，
//! 其中用户已拍板六条（D1-D6），本模块以那六条为口径：
//!
//! - **D1** 只有 background 一种形态，无 `mode` 参数、无配置。派发即返回 pending，父
//!   继续自己的工作；子的终局经 `Agent::handle_async_done` 在**回合边界**回灌。
//! - **D2** 不继承主记忆：子的 `MemoryMode::Off` + 剔除记忆工具 + 不注入 `memory.md`。
//! - **D3** 子必须有写能力：子的工具面是父的**镜像**（见 [`SUBAGENT_EXCLUDED_TOOLS`]）。
//! - **D5** 无角色、无配置：同模型、同技能、同工具面，只有人格提示词与记忆不同。
//! - **D6** `schedule_*` 仅主智能体可用。
//!
//! ## 为什么子是一个 `Agent`，而不是一份手搓循环
//!
//! `Agent::run` 按值吃 `self`、只在通道关闭时返回，`run_turn` 等全是私有方法
//! （RFC C2）——外部没法"驱动一轮"。所以这里把 `child.run(rx)` 当作一个 future 放进
//! `select!`：整条主循环（压缩、重试、步数上限、取消检查点、`Drop for Agent` 的级联
//! 取消）原样复用，一行不重写。
//!
//! **不 spawn 它**是刻意的：`AsyncTaskRunner::submit` 取消时是直接 drop 掉 work future
//! （`async_runner.rs`:97-99），若子被 spawn 出去，drop 只发生在外层，子会在后台继续跑
//! （且再没人读它的消息通道）。留在同一个 future 里，drop 就落到 `Agent` 身上，由它自己
//! 的 `Drop` 收拾。
//!
//! 反面教材在同一个 crate 里：`run_skill_turn`（`agent.rs`:1716）另写了一份回合循环，
//! 于是绕过 `run_agent_loop` 的 `turn_cancel.begin()/end()` 配对，结果技能回合既停不下、
//! `/stop` 回显还骗用户（`docs/roadmap.md`:95-99 已记账）。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch, OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::agent::Agent;
use crate::cancel::TurnCancel;
use crate::error::Result;
use crate::event::{new_session_id, AgentEvent, FrontendMessage};
use crate::frontend::Frontend;
use crate::memory::MemorySettings;
use crate::skill::SkillRegistry;
use crate::tool::{Tool, ToolCallInfo, ToolContext, ToolRegistry, ToolResult};
use robit_ai::config::{ContextConfig, MemoryMode};
use robit_ai::LlmClient;

// ============================================================================
// 常量（D5：配额是编译期常量，不是配置项）
// ============================================================================

/// 子的工具面 = 父 registry 镜像 − 本表。16 件，分六组（RFC §5.3）。
///
/// **这张表是唯一的闸门。** 不要用"少注入一个运行期句柄"代替它：句柄缺席只让工具调用
/// **失败**，工具本身照样出现在发给模型的 schema 里——那是"看得见、必失败"的最坏形态
/// （`schedule.rs`:30-34 的 `sched_ctx()` 就是这么报错的）。
///
/// 分组按**动机**而不是按来源：①–④ 是身份与隔离（防递归、D2 记忆、历史泄漏、D6 调度），
/// ⑤⑥ 是 D7「子不面向用户、只交付一份报告」推出来的两条——出站通道与异步任务运维面。
/// 新加宿主工具时先问它属不属于⑤⑥ 这一类：**凡是能把东西直接推到用户眼前、或让子去
/// 照看后台任务的能力，一律排除**，否则子就绕过了"报告交回父来判断"这条唯一出口。
pub const SUBAGENT_EXCLUDED_TOOLS: &[&str] = &[
    // ① 分身边界：结构上不存在"孙智能体"——LLM 看不见，所以也撞不到墙
    "subagent",
    "subagent_status",
    "subagent_wait",
    "subagent_kill",
    // ② D2 记忆隔离：不许读写长期记忆
    "memorize",
    "recall",
    "forget",
    "list_memories",
    // ③ 读的是共享 SQLite：跨会话信息泄漏
    "search_history",
    // ④ D6 调度专属主智能体
    "schedule_create",
    "schedule_edit",
    "schedule_list",
    "schedule_view",
    // ⑤ D7 子不面向用户：Bot 宿主注册的出站通道会把文件/图片**直接推给真人**，
    //    绕过父对措辞与时机的判断。它在子里其实也执行不了（`build_child` 传空
    //    extensions ⇒ 拿不到 `chatbot.platform_ext`），但"看得见、必失败"正是本表
    //    开头那段要避免的形态，所以必须在 registry 层剔除，而不是靠句柄缺席。
    "send_file",
    // ⑥ D7 子只有一个回合可以交付：`TurnComplete` 一到报告即冻结（`SubAgentFrontend`
    //    的 `finalized` CAS），而异步任务的结果只在 `run()` 顶层 select 被读
    //    （`agent.rs`:1941 是全仓唯一改写 TaskRegistry 的地方，`run_turn` 连 done_rx
    //    都摸不到）。所以子在回合内既拿不到生图产物、也只能把 query_task 查成永远
    //    的 Pending —— 留着这两个工具不是给能力，是给一个必然空转还容易让它误判"失败"
    //    的死循环。排除 generate_image 后子里已无任何异步工具（全仓 supports_async()
    //    为真者仅 subagent 与 generate_image 两处），query_task 因此是纯死重。
    "generate_image",
    "query_task",
];

/// 同时在途的子任务**缺省**上限（`[app.subagent] max_parallel` 未配置时用它）。
///
/// 这个数字与 `done_tx` 容量 32（`agent.rs`:242）相关：每个子终局都要发一条完成消息，
/// 而生产方 `send().await` 是**会阻塞**的（`async_runner.rs`:126）；父 Agent 退出时的
/// drain 只有 5 秒窗口（`agent.rs`:714-715），收不完就按"结果永久丢失"记 error
/// （:131-136）。留出余量给别的异步工具与多轮派发，4 是保守值。
///
/// 语义是**每 Agent 实例**（每 TUI 会话 / 每 GUI 会话 / 每 chat）一份，不是全局——
/// `SubAgentGroup` 随 `SubAgentContext` 一起由宿主按会话构造。N 个活跃会话的进程内
/// 总上界因此是 `N × max_parallel`。
pub const MAX_PARALLEL_SUBAGENTS: usize = 4;

/// `max_parallel` 的硬上限。配置写更大也只用这个值，并 WARN 点名。
///
/// 为什么要封顶而不是"用户写了就照办"：`done_tx` 容量是 32（`agent.rs`:242）且
/// 生产方 `send().await` 会阻塞——并发子数一旦逼近该容量，完成消息就会堆住，而父 Agent
/// 退出时的 drain 只有 5 秒窗口，收不完的结果按"永久丢失"记 error。与其让用户配出一个
/// 静默丢结果的配置，不如钳住并说清楚。
pub const MAX_PARALLEL_CEILING: usize = 16;

/// 单个子任务的墙钟上限**缺省值**（`[app.subagent] timeout_secs` 未配置时用它）。
pub const SUBAGENT_TIMEOUT_SECS: u64 = 900;

/// 解析生效的超时。`None` 表示**不限时**。
///
/// `0` 解释成"不限"而不是"未配置"——与 `max_parallel` 的 `0` 相反，是刻意的：这里
/// 跟随仓库其它**限制类**键的既有口径（`max_output_bytes` / `max_media_bytes` /
/// `typing_hold_secs` 都是 0 = 不限）。一个"配了 0 就等于没配"的超时键会让人以为
/// 自己关掉了上限，其实拿到的是 900 秒。
///
/// 不限时**不等于**永不停：父的 `/stop`、以及父 Agent 被 drop（Bot 会话过期）仍会级联
/// 到子。放弃的只是"卡住的子自己会停"这条保证。
pub fn resolve_timeout(configured: Option<u64>) -> Option<Duration> {
    match configured {
        None => Some(Duration::from_secs(SUBAGENT_TIMEOUT_SECS)),
        Some(0) => None,
        Some(secs) => Some(Duration::from_secs(secs)),
    }
}

/// 定时分支：`None` 即永不就绪（`select!` 的其它支照常工作）。
async fn sleep_until_deadline(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending::<()>().await,
    }
}

/// 子报告进父上下文前的自截上限。**先于** `[app.context].max_output_bytes` 生效：
/// 子报告是结论，被通用截断从中间削掉是最坏结局（RFC §4.8）。
pub const MAX_REPORT_BYTES: usize = 16 * 1024;

/// 每个子最多向父前端推多少条里程碑。超了静默不报——UI 落后绝不能反压子
/// （父的 event channel 是有界的，`tui/main.rs`:130 是 64）。
pub const MAX_ACTIVITY_EVENTS: usize = 20;

/// 已结束的子最多留几条供 `subagent_status` 回看（在途的永不淘汰）。
pub const MAX_TRACKED_CHILDREN: usize = 20;

/// 报告里"已触碰"清单的最大行数。
const MAX_TRACE_LINES: usize = 15;

/// 子的 system prompt（D5：不可配置，唯一与父不同的人格面）。
///
/// 正文在 `prompts/subagent.md`，与 `default.md` / `system.md` / `memory.md` 同目录同
/// 惯例：`include_str!` 编译期内嵌，**不是**运行时读取，因此用户无法覆盖（D5 的"固化"），
/// 也不依赖工作目录里是否存在该文件。文件内容逐字节进提示词——**里面不许写任何注释或说明**，
/// 那会原样发给模型；改动记录的落点是本注释与 `docs/robit-rfc-subagent.md`。
///
/// 走 `Agent::new` 的 `custom_prompt` ⇒ `PromptBuilder::with_custom_prompt`
/// （`prompt.rs`:47），**绕过 `AGENTS.md` 与宿主人格**——那些是写给"和用户对话的那个
/// 助手"的，而子没有用户可对话。
const SUBAGENT_SYSTEM_PROMPT: &str = include_str!("../../prompts/subagent.md");

// ============================================================================
// 状态与事件阶段
// ============================================================================

/// 子任务的真实生命周期状态（`SubAgentGroup` 里的唯一真相）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubAgentStatus {
    Running,
    Completed,
    Failed,
    /// 被主智能体 `subagent_kill` 终止。
    Cancelled,
    /// 撞到 `SUBAGENT_TIMEOUT_SECS`。
    Timeout,
}

impl SubAgentStatus {
    pub fn is_terminal(self) -> bool {
        !matches!(self, SubAgentStatus::Running)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            SubAgentStatus::Running => "running",
            SubAgentStatus::Completed => "completed",
            SubAgentStatus::Failed => "failed",
            SubAgentStatus::Cancelled => "cancelled",
            SubAgentStatus::Timeout => "timeout",
        }
    }
}

/// 事件里的阶段。与 [`SubAgentStatus`] 分开，是因为 `Started` / `Activity` 只存在于
/// 可见性面（前端渲染），不该混进状态机——混了就会有人写 `if phase == Activity`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubAgentPhase {
    Started,
    Activity,
    Completed,
    Failed,
    Cancelled,
    Timeout,
}

impl SubAgentPhase {
    fn from_status(status: SubAgentStatus) -> Self {
        match status {
            SubAgentStatus::Running => SubAgentPhase::Activity,
            SubAgentStatus::Completed => SubAgentPhase::Completed,
            SubAgentStatus::Failed => SubAgentPhase::Failed,
            SubAgentStatus::Cancelled => SubAgentPhase::Cancelled,
            SubAgentStatus::Timeout => SubAgentPhase::Timeout,
        }
    }
}

/// 一个子任务的可查询状态（`subagent_status` 的返回单元）。
#[derive(Debug, Clone)]
pub struct SubAgentState {
    pub id: String,
    pub label: String,
    pub status: SubAgentStatus,
    /// 已完成的工具调用轮次（≈ 子看到的 LLM 步数）。
    pub steps: usize,
    pub tool_calls: usize,
    pub current_tool: Option<String>,
    /// 子已碰过的文件/目录（`write`/`edit`/`read`/`grep` 的目标参数）。
    ///
    /// 存在的理由是**并行写冲突可见**：主智能体得能判断"再派一个会不会撞上这个"。
    /// 这比在 harness 里藏一把会死锁的文件锁诚实（RFC §5.6 末注）。
    pub touched: Vec<String>,
    /// 终局报告（终态后非空）。
    pub report: Option<String>,
}

impl SubAgentState {
    fn new(id: String, label: String) -> Self {
        Self {
            id,
            label,
            status: SubAgentStatus::Running,
            steps: 0,
            tool_calls: 0,
            current_tool: None,
            touched: Vec::new(),
            report: None,
        }
    }
}

// ============================================================================
// SubAgentGroup：唯一状态源
// ============================================================================

/// 注册表里的一条记录。
struct ChildEntry {
    started: Instant,
    /// 本子的终止信号：`subagent_kill` 触发它，驱动协程在 `select!` 里等它。
    ///
    /// 为什么不单靠子的 `TurnCancel`：`TurnCancel::cancel()` 只取消**当前** token 并立刻
    /// 装填一个新的（`cancel.rs`:100-110）。若此刻子恰好处在两次回合之间，那一刀会砍在
    /// 空处、后续回合照跑。这个令牌由驱动协程自己等，与子的内部状态无关，杀得掉。
    kill: CancellationToken,
    turn_cancel: TurnCancel,
    /// 预约式去重标记，见 [`SubAgentGroup::claim`]。
    claimed: Arc<AtomicBool>,
    state: SubAgentState,
    tx: watch::Sender<SubAgentState>,
}

/// 所有子任务的**唯一状态源**。
///
/// `subagent`（派发）、`subagent_status`、`subagent_wait`、`subagent_kill` 与
/// `SubAgentFrontend` 全都读写这一份。仓库里已反复为"两处真相各自漂移"付过学费
/// （`docs/roadmap.md`:98），不再加第三处。
///
/// 锁纪律照搬 `TaskRegistry`（`task_registry.rs`:10-13）：`std::sync::Mutex` 守 HashMap，
/// 所有操作都是纯读写，**绝不跨 `.await` 持锁**。
pub struct SubAgentGroup {
    inner: Mutex<GroupInner>,
    slots: Arc<Semaphore>,
    /// **生效值**（已应用缺省与钳位）。所有面向模型的文案都读它，不读常量——
    /// 否则配置改成 2 之后，报错还会说"上限 4"，把一个可复现的拒绝说成假的。
    capacity: usize,
}

struct GroupInner {
    children: HashMap<String, ChildEntry>,
    /// 落定终态的时序，用于淘汰最旧的已完成记录。
    finished: Vec<String>,
}

impl Default for SubAgentGroup {
    fn default() -> Self {
        Self::new()
    }
}

impl SubAgentGroup {
    pub fn new() -> Self {
        Self::with_capacity(Some(MAX_PARALLEL_SUBAGENTS))
    }

    /// 用配置值建组。**缺省 / 0 / 越界都在这里收口**（策略在实现侧，robit-ai 只给原值）。
    ///
    /// - `None` 或 `Some(0)` → [`MAX_PARALLEL_SUBAGENTS`]。`0` 不解释成"禁止派发"：
    ///   那等于注册了四个工具却一个都不能用，几乎肯定是笔误（口径同 `[app] max_steps`
    ///   对 `0` 的处理）。真想停掉子智能体该用 `enabled = false`。
    /// - 超过 [`MAX_PARALLEL_CEILING`] → 钳到上限并 WARN（理由见常量文档：`done_tx`
    ///   容量 32，超配会静默丢结果，不如钳住并说明）。
    pub fn with_capacity(requested: Option<usize>) -> Self {
        let (capacity, clamped) = match requested {
            None | Some(0) => (MAX_PARALLEL_SUBAGENTS, false),
            Some(n) if n > MAX_PARALLEL_CEILING => (MAX_PARALLEL_CEILING, true),
            Some(n) => (n, false),
        };
        if clamped {
            let requested = requested.unwrap_or(0);
            tracing::warn!(
                "[subagent] max_parallel = {} exceeds the ceiling, using {}. \
                 The ceiling exists because each finished child publishes one result on a \
                 32-slot done channel whose send blocks, and the Agent's exit drain waits \
                 at most 5s — beyond it, results are dropped and logged as lost.",
                requested,
                MAX_PARALLEL_CEILING,
            );
        }
        tracing::debug!("[subagent] per-session concurrency capacity = {}", capacity);
        Self {
            inner: Mutex::new(GroupInner {
                children: HashMap::new(),
                finished: Vec::new(),
            }),
            slots: Arc::new(Semaphore::new(capacity)),
            capacity,
        }
    }

    /// 本组实际生效的并发上限（供工具文案与状态表读）。
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// 派发入口取并发令牌。
    ///
    /// **排队是错的**：排队会让父以为派发成功了、而子根本没起来。拿不到就立刻报错，
    /// 让 LLM 自己减并发或先 `subagent_wait`。
    pub fn try_reserve(&self) -> Option<OwnedSemaphorePermit> {
        match self.slots.clone().try_acquire_owned() {
            Ok(permit) => Some(permit),
            Err(_) => {
                tracing::warn!(
                    "[subagent] parallel cap reached ({}), refusing dispatch",
                    self.capacity
                );
                None
            }
        }
    }

    /// 登记一个在途子。令牌由**调用方生成**（前端要在登记前就知道 id，否则收口事件会
    /// 带错归属）。返回的 permit 必须活到子任务结束——驱动协程持有它即自动回收。
    pub fn new_id() -> String {
        short_id(&new_session_id())
    }

    pub fn register(
        &self,
        id: String,
        label: String,
        turn_cancel: TurnCancel,
    ) -> (Arc<AtomicBool>, watch::Receiver<SubAgentState>, CancellationToken) {
        let state = SubAgentState::new(id.clone(), label);
        let (tx, rx) = watch::channel(state.clone());
        let claimed = Arc::new(AtomicBool::new(false));
        let kill = CancellationToken::new();
        let mut g = self.inner.lock().expect("subagent group lock poisoned");
        g.children.insert(
            id.clone(),
            ChildEntry {
                started: Instant::now(),
                kill: kill.clone(),
                turn_cancel,
                claimed: Arc::clone(&claimed),
                state,
                tx,
            },
        );
        self.prune_locked(&mut g);
        (claimed, rx, kill)
    }

    /// 记一次工具调用进展。终态之后 no-op（子的收尾与新记录不该互相打架）。
    pub fn note_tool_call(&self, id: &str, tool: &str, touched: &[String]) {
        let mut g = self.inner.lock().expect("subagent group lock poisoned");
        let Some(e) = g.children.get_mut(id) else {
            return;
        };
        if e.state.status.is_terminal() {
            return;
        }
        e.state.steps += 1;
        e.state.tool_calls += 1;
        e.state.current_tool = Some(tool.to_string());
        for p in touched {
            if !e.state.touched.iter().any(|x| x == p) {
                e.state.touched.push(p.clone());
            }
        }
    }

    pub fn note_tool_result(&self, id: &str) {
        let mut g = self.inner.lock().expect("subagent group lock poisoned");
        if let Some(e) = g.children.get_mut(id) {
            e.state.current_tool = None;
        }
    }

    /// 落定终态。返回 `false` = 已是终态（重复收口，调用方不该再发事件）。
    pub fn finish(
        &self,
        id: &str,
        status: SubAgentStatus,
        report: Option<String>,
    ) -> bool {
        let mut g = self.inner.lock().expect("subagent group lock poisoned");
        let Some(e) = g.children.get_mut(id) else {
            return false;
        };
        if e.state.status.is_terminal() {
            return false;
        }
        e.state.status = status;
        e.state.current_tool = None;
        if report.is_some() {
            e.state.report = report;
        }
        let _ = e.tx.send(e.state.clone());
        g.finished.push(id.to_string());
        self.prune_locked(&mut g);
        true
    }

    pub fn state(&self, id: &str) -> Option<SubAgentState> {
        self.inner
            .lock()
            .expect("subagent group lock poisoned")
            .children
            .get(id)
            .map(|e| e.state.clone())
    }

    pub fn elapsed(&self, id: &str) -> Option<Duration> {
        self.inner
            .lock()
            .expect("subagent group lock poisoned")
            .children
            .get(id)
            .map(|e| e.started.elapsed())
    }

    /// 全部子（在途优先，其次落定先后），供 `subagent_status` 省略 id 时用。
    pub fn list(&self) -> Vec<(SubAgentState, Duration)> {
        let g = self.inner.lock().expect("subagent group lock poisoned");
        let mut all: Vec<(SubAgentState, Duration, u8, usize)> = g
            .children
            .values()
            .map(|e| {
                let rank = g
                    .finished
                    .iter()
                    .position(|k| k == &e.state.id)
                    .unwrap_or(usize::MAX);
                (
                    e.state.clone(),
                    e.started.elapsed(),
                    u8::from(e.state.status.is_terminal()),
                    rank,
                )
            })
            .collect();
        all.sort_by_key(|(_, _, terminal, rank)| (*terminal, *rank));
        all.truncate(MAX_TRACKED_CHILDREN);
        all.into_iter().map(|(s, d, _, _)| (s, d)).collect()
    }

    /// 在途子任务 id（`subagent_wait all` 与 `subagent_kill all` 用）。
    pub fn running_ids(&self) -> Vec<String> {
        let g = self.inner.lock().expect("subagent group lock poisoned");
        let ids: Vec<String> = g
            .children
            .values()
            .filter(|e| !e.state.status.is_terminal())
            .map(|e| e.state.id.clone())
            .collect();
        ids
    }

    /// 终止一个子：先落定 Cancelled（让此刻正在 `wait` 的调用方立刻返回），再触发
    /// kill 与子的回合取消。真正的资源回收仍由驱动协程完成（它等 `kill`，然后拆子 Agent）。
    pub fn kill(&self, id: &str) -> bool {
        let (kill, turn_cancel) = {
            let mut g = self.inner.lock().expect("subagent group lock poisoned");
            let Some(e) = g.children.get_mut(id) else {
                return false;
            };
            if e.state.status.is_terminal() {
                return false;
            }
            // 顺序有意如此：`e` 借自 `g.children`，而 `g.finished.push` 要再借一次 `g`。
            // 先把 `e` 上的读取全部取完，再动 `g` 的另一个字段，才不撞双重可变借用。
            e.state.status = SubAgentStatus::Cancelled;
            e.state.current_tool = None;
            let kill = e.kill.clone();
            let child_turn_cancel = e.turn_cancel.clone();
            let _ = e.tx.send(e.state.clone());
            g.finished.push(id.to_string());
            (kill, child_turn_cancel)
        };
        kill.cancel();
        turn_cancel.cancel();
        tracing::info!("[subagent] killed {}", id);
        true
    }

    /// `subagent_wait` 的**预约式** claim：在开始等待*之前*就宣布"这份报告由我交付"。
    ///
    /// 为什么不等真拿到报告再 CAS：那样与驱动协程的完成路径是平手竞争，谁先读到终态全看
    /// 调度，报告可能进历史两次、或一次都没有。先占后等把竞态消成确定序。
    pub fn claim(&self, id: &str) -> bool {
        self.inner
            .lock()
            .expect("subagent group lock poisoned")
            .children
            .get(id)
            .map(|e| !e.claimed.swap(true, Ordering::AcqRel))
            .unwrap_or(false)
    }

    /// `wait` 自己超时/被取消时把预约还回去，**当且仅当子还没完**。
    /// 不还的话，一份好端端的报告会因为"所有人都以为它已交付"而永久静默丢弃。
    pub fn release_claim(&self, id: &str) {
        let mut g = self.inner.lock().expect("subagent group lock poisoned");
        if let Some(e) = g.children.get_mut(id) {
            if !e.state.status.is_terminal() {
                e.claimed.store(false, Ordering::Release);
            }
        }
    }

    pub fn is_claimed(&self, id: &str) -> bool {
        self.inner
            .lock()
            .expect("subagent group lock poisoned")
            .children
            .get(id)
            .map(|e| e.claimed.load(Ordering::Acquire))
            .unwrap_or(false)
    }

    /// 取子的 kill 令牌（驱动协程要等它）。
    pub fn kill_token(&self, id: &str) -> Option<CancellationToken> {
        self.inner
            .lock()
            .expect("subagent group lock poisoned")
            .children
            .get(id)
            .map(|e| e.kill.clone())
    }

    /// 淘汰超出上限的**已完成**记录（在途的永不淘汰）。口径同 feishu 的 `prune_by_age`。
    fn prune_locked(&self, g: &mut GroupInner) {
        if g.children.len() <= MAX_TRACKED_CHILDREN {
            return;
        }
        let droppable: Vec<String> = g
            .finished
            .iter()
            .filter(|id| {
                g.children
                    .get(id.as_str())
                    .map(|e| e.state.status.is_terminal())
                    .unwrap_or(true)
            })
            .cloned()
            .collect();
        let excess = g.children.len() - MAX_TRACKED_CHILDREN;
        for id in droppable.into_iter().take(excess) {
            g.children.remove(&id);
            g.finished.retain(|k| k != &id);
        }
    }
}

fn short_id(uuid: &str) -> String {
    uuid.chars().take(8).collect()
}

// ============================================================================
// SubAgentContext：运行期共享句柄
// ============================================================================

/// 父 Agent 递给 `subagent*` 工具的共享句柄（RFC §5.1）。
///
/// 范式照搬 `ToolContext::schedule`（`tool/mod.rs`:216-221 的注释已写明理由）：
/// **绑定随 context 走，工具保持无状态单例**——`Arc<ToolRegistry>` 是跨会话共享的
/// （RFC C11），子的每次运行状态都绝不能挂在工具 `&self` 上。
#[derive(Clone)]
pub struct SubAgentContext {
    /// D5 分身：默认复用父的 client（同模型、同一套超时与重试设置）。
    pub parent_llm: Arc<LlmClient>,
    /// 镜像源（RFC C10：这就是 `Box<dyn Tool>` 改 `Arc<dyn Tool>` 的唯一动机）。
    pub parent_tools: Arc<ToolRegistry>,
    /// D5：同一份技能面（技能是提示词模板，不构成会话状态泄漏）。
    pub skills: Arc<SkillRegistry>,
    /// 只用于**转译进展事件**与**冒泡确认**。子的原始事件绝不进父通道（RFC C1）。
    pub parent_frontend: Arc<dyn Frontend>,
    pub working_dir: PathBuf,
    pub memory_dir: PathBuf,
    pub context_config: Option<ContextConfig>,
    pub context_window: Option<u64>,
    /// RFC §7：子的确认姿态**继承父的 `auto_approve`**，不新增配置。
    pub auto_approve: bool,
    /// 子回合步数上限。**由 `Agent::subagent_context_for_call` 在每次把句柄交给工具时
    /// 现取**父的 `max_loop_iterations`（D5：不另设旋钮），因此宿主怎么排 builder 顺序
    /// 都对。本字段在 `SubAgentContext::new` 里只是占位。
    pub max_steps: usize,
    pub group: Arc<SubAgentGroup>,
    /// 生效的墙钟超时（`None` = 不限），由 [`resolve_timeout`] 从配置解析而来。
    pub timeout: Option<Duration>,
    /// 是否把子的完整过程落成 JSONL（`[app.subagent] dump_transcripts`，缺省 **false**）。
    ///
    /// 走公开字段而不是 `new()` 的第 12 个参数：构造点分布在三个宿主加若干测试里，
    /// 为一个缺省关闭的诊断开关改一遍签名不值。宿主显式赋值，忘了就是 off——
    /// 与"不配置行为不变"一致。
    pub dump_transcripts: bool,
}

impl SubAgentContext {
    /// 宿主接线入口：在 `Agent::new` / `Agent::with_history` 之后、`run()` 之前调
    /// `agent.with_subagent(ctx)` 附上即可（与 `with_schedule` 同形）。
    ///
    /// `max_steps` 在这里只是占位——真正的继承发生在**使用点**
    /// （`Agent::subagent_context_for_call` 每次现取父当前的 `max_loop_iterations`），
    /// 所以宿主侧 builder 顺序无含义。
    ///
    /// `max_parallel` 直接传 `robit_ai::config::resolve_subagent_max_parallel(&config)`
    /// 即可：缺省、`0` 视为未配置、上限钳位都在 [`SubAgentGroup::with_capacity`] 收口，
    /// 宿主不参与策略（也就不存在两处真相互相漂移）。
    ///
    /// `timeout_secs` 同理：原样传 `resolve_subagent_timeout_secs(&config)`，缺省 900 秒
    /// 与 `0 = 不限` 的解释都在 [`resolve_timeout`] 收口（注意这个 `0` 的语义与
    /// `max_parallel` 的 `0` **相反**，是跟随仓库其它限制类键的既有口径）。
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        parent_llm: Arc<LlmClient>,
        parent_tools: Arc<ToolRegistry>,
        skills: Arc<SkillRegistry>,
        parent_frontend: Arc<dyn Frontend>,
        working_dir: PathBuf,
        memory_dir: PathBuf,
        context_config: Option<ContextConfig>,
        context_window: Option<u64>,
        auto_approve: bool,
        max_parallel: Option<usize>,
        timeout_secs: Option<u64>,
    ) -> Self {
        Self {
            parent_llm,
            parent_tools,
            skills,
            parent_frontend,
            working_dir,
            memory_dir,
            context_config,
            context_window,
            auto_approve,
            // 占位值：派发时由 Agent::subagent_context_for_call 现取覆盖。留着只是因为
            // 结构体不能有未初始化字段——别在这里赋真值，那会制造第二个真相。
            max_steps: crate::agent::DEFAULT_MAX_LOOP_ITERATIONS,
            group: Arc::new(SubAgentGroup::with_capacity(max_parallel)),
            timeout: resolve_timeout(timeout_secs),
            dump_transcripts: false,
        }
    }

    /// 打开过程转写落盘（`[app.subagent] dump_transcripts`，缺省关）。
    ///
    /// 做成链式方法而不是让宿主改公开字段：GUI 的构造点是内联在
    /// `agent.with_subagent(SubAgentContext::new(..))` 里的，赋值需要先拆成局部变量。
    pub fn with_dump_transcripts(mut self, on: bool) -> Self {
        self.dump_transcripts = on;
        self
    }
}

impl std::fmt::Debug for SubAgentContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubAgentContext")
            .field("working_dir", &self.working_dir)
            .field("auto_approve", &self.auto_approve)
            .field("max_steps", &self.max_steps)
            .field("tracked_children", &self.group.list().len())
            .finish_non_exhaustive()
    }
}

// ============================================================================
// SubAgentFrontend：子的唯一出口
// ============================================================================

/// 子 Agent 的前端（RFC §6.5）。
///
/// 存在的全部理由是 C1：`AgentEvent` 不带会话归属字段，子的 `TextDelta` / `TurnComplete`
/// 若原样进父通道，父的正文会被拼上子的话、父的会话状态更会被打成"已空闲"
/// （`gui/ui/src/App.tsx`:131 那条收口路径）。所以子的事件在这里就地消化，只有**转译后的
/// 里程碑**出去。
pub struct SubAgentFrontend {
    parent_frontend: Arc<dyn Frontend>,
    group: Arc<SubAgentGroup>,
    /// 归属键：父那次 `subagent` 调用的 `tool_call_id`。
    parent_tool_call_id: String,
    id: String,
    label: String,
    /// 冒泡确认时标注来源（RFC §7）。**不塞进 `name`**——GUI 按 name 查工具语义。
    origin: String,
    /// D7/RFC §7：子继承父的批准姿态。`true` 时子的写操作不问任何人。
    auto_approve: bool,
    /// 子的最终正文（其最后一条 assistant 消息）。
    text: Mutex<String>,
    /// 过程记录（`[app.subagent] dump_transcripts`）。`None` = 关闭，此时每个记录点都
    /// 只是一次锁 + 一次 `as_mut()` 判定，**不产生任何分配**——缺省路径必须零成本。
    trace: Mutex<Option<TraceBuf>>,
    /// 落盘目录（`<working_dir>/.robit/subagents/<yyyymmdd>`）。`None` = 关闭。
    dump_dir: Option<PathBuf>,
    /// 已推给父前端的里程碑条数（`MAX_ACTIVITY_EVENTS` 封顶）。
    emitted: AtomicU64,
    /// 收口只生效一次（子的 `TurnComplete` 可能与超时/终止赛跑）。
    finalized: AtomicBool,
}

/// 一次性开的过程缓冲（仅 dump 开启时存在）。
///
/// 三段状态放同一个 `Mutex` 里而不是拆成三个字段：记录点的顺序必须与事件真实顺序一致，
/// 分开锁会出现"正文比工具调用先落盘"这类假时序。
#[derive(Debug)]
struct TraceBuf {
    rows: Vec<serde_json::Value>,
    /// 已折进 `rows` 的 `text` 前缀长度，避免每个边界重抄一遍全文。
    text_at: usize,
    /// 自上次边界以来累积的思考文本（平时直接丢，只有 dump 才留）。
    thinking: String,
}

impl SubAgentFrontend {
    fn new(
        ctx: &SubAgentContext,
        parent_tool_call_id: String,
        id: String,
        label: String,
    ) -> Arc<Self> {
        let dump_dir = if ctx.dump_transcripts {
            Some(
                ctx.working_dir
                    .join(".robit")
                    .join("subagents")
                    .join(chrono::Local::now().format("%Y%m%d").to_string()),
            )
        } else {
            None
        };
        Arc::new(Self {
            parent_frontend: Arc::clone(&ctx.parent_frontend),
            group: Arc::clone(&ctx.group),
            parent_tool_call_id,
            origin: format!("subagent {}", id),
            id,
            label,
            auto_approve: ctx.auto_approve,
            text: Mutex::new(String::new()),
            trace: Mutex::new(
                dump_dir
                    .as_ref()
                    .map(|_| TraceBuf { rows: Vec::new(), text_at: 0, thinking: String::new() }),
            ),
            dump_dir,
            emitted: AtomicU64::new(0),
            finalized: AtomicBool::new(false),
        })
    }

    fn push_text(&self, delta: &str) {
        let mut g = self.text.lock().expect("subagent text lock poisoned");
        g.push_str(delta);
    }

    fn take_text(&self) -> String {
        let mut g = self.text.lock().expect("subagent text lock poisoned");
        std::mem::take(&mut *g)
    }

    /// 记一条过程事件。关闭时（`trace` 为 `None`）什么都不做。
    ///
    /// 每次记录前先把**自上一边界以来**的正文与思考折成行，这样 `rows` 的顺序就是事件
    /// 真实顺序；否则一份"全是工具调用、正文堆在末尾"的转写会让人误判子干了什么。
    fn note(&self, mut row: serde_json::Value) {
        // 先绑住守卫再取内部可变引用：`self.trace.lock().…as_mut()` 直接写会让守卫在
        // 语句结束时释放（E0716）。
        let mut guard = self.trace.lock().expect("subagent trace lock poisoned");
        let Some(buf) = guard.as_mut() else {
            return;
        };
        let at = buf.text_at;
        let full = self.text.lock().expect("subagent text lock poisoned").clone();
        if full.len() > at {
            buf.rows.push(serde_json::json!({
                "t": now_rfc3339(),
                "kind": "text",
                "text": full[at..],
            }));
            buf.text_at = full.len();
        }
        if !buf.thinking.is_empty() {
            buf.rows.push(serde_json::json!({
                "t": now_rfc3339(),
                "kind": "thinking",
                "text": std::mem::take(&mut buf.thinking),
            }));
        }
        // 时间戳在这里统一贴，调用点不必各自记得——漏一处就是一条没有 t 的记录。
        if let Some(obj) = row.as_object_mut() {
            obj.insert("t".into(), serde_json::json!(now_rfc3339()));
        }
        buf.rows.push(row);
    }

    /// 只在 dump 开启时才做参数截断等准备工作（缺省路径零成本）。
    fn dumping(&self) -> bool {
        self.dump_dir.is_some()
    }

    /// 收口时把过程写成 JSONL。**缺省（关闭）时立刻返回**，不开辟、不触 filesystem。
    ///
    /// 失败只 WARN 不上抛：转写是诊断件，它写不进去绝不能把子的报告也一起弄没。
    async fn write_dump(&self, status: SubAgentStatus, report: &str) {
        let Some(dir) = self.dump_dir.clone() else {
            return;
        };
        let rows = {
            let Some(mut buf) = self.trace.lock().expect("subagent trace lock poisoned").take()
            else {
                return;
            };
            // 末尾那段正文（最后一次工具调用之后的输出）就是报告本体，补进来。
            let at = buf.text_at;
            let body = self.text.lock().expect("subagent text lock poisoned").clone();
            if body.len() > at {
                buf.rows.push(serde_json::json!({
                    "t": now_rfc3339(),
                    "kind": "text",
                    "text": body[at..],
                }));
            }
            buf.rows
        };

        let header = serde_json::json!({
            "kind": "meta",
            "subagent_id": self.id,
            "label": self.label,
            "parent_tool_call_id": self.parent_tool_call_id,
            "origin": self.origin,
            "auto_approve": self.auto_approve,
            "status": status.as_str(),
            "report_bytes": report.len(),
            "written_at": now_rfc3339(),
        });
        let mut body = format!("{header}\n");
        for r in rows {
            body.push_str(&r.to_string());
            body.push('\n');
        }

        if let Err(e) = tokio::fs::create_dir_all(&dir).await {
            tracing::warn!("[subagent] transcript dir failed: {dir:?} {e}");
            return;
        }
        let path = dir.join(format!("{}.jsonl", self.id));
        match tokio::fs::write(&path, body.as_bytes()).await {
            Ok(()) => tracing::info!(
                "[subagent] transcript dumped: {} ({} bytes)",
                path.display(),
                body.len()
            ),
            Err(e) => tracing::warn!("[subagent] transcript write failed: {} {e}", path.display()),
        }
        prune_old_transcripts(&dir).await;
    }

    /// 发一条转译后的里程碑；超上限就丢弃。
    async fn emit(&self, phase: SubAgentPhase, summary: impl Into<String>) {
        if self.emitted.fetch_add(1, Ordering::Relaxed) >= MAX_ACTIVITY_EVENTS as u64 {
            return; // 静默丢：UI 落后绝不能反压子
        }
        let summary: String = summary.into().chars().take(200).collect();
        let _ = self
            .parent_frontend
            .on_event(AgentEvent::SubagentUpdate {
                parent_tool_call_id: self.parent_tool_call_id.clone(),
                subagent_id: self.id.clone(),
                label: self.label.clone(),
                phase,
                summary,
            })
            .await;
    }

    /// 把子的正文拼成报告（RFC §4.8 契约：状态行 + 结论 + 已触碰清单）。
    fn build_report(&self, body: &str, status: SubAgentStatus) -> String {
        let elapsed = self
            .group
            .elapsed(&self.id)
            .map(|d| format!("{}s", d.as_secs()))
            .unwrap_or_else(|| "?".into());
        let st = self.group.state(&self.id);
        let (steps, calls, touched) = st
            .as_ref()
            .map(|s| (s.steps, s.tool_calls, s.touched.clone()))
            .unwrap_or((0, 0, Vec::new()));

        let mut out = String::new();
        out.push_str(&format!(
            "[Subagent {} · {} · {} · elapsed {} · {} step(s) / {} tool call(s)]\n\n",
            self.id,
            self.label,
            status.as_str(),
            elapsed,
            steps,
            calls
        ));
        if body.trim().is_empty() {
            out.push_str("(the subagent produced no body text)\n");
        } else {
            out.push_str(body.trim_end());
            out.push('\n');
        }
        if !touched.is_empty() {
            out.push_str("\n—— touched ——\n");
            for p in touched.iter().take(MAX_TRACE_LINES) {
                out.push_str(&format!("{}\n", p));
            }
            if touched.len() > MAX_TRACE_LINES {
                out.push_str(&format!("…and {} more\n", touched.len() - MAX_TRACE_LINES));
            }
        }
        // 自截。`truncate_output` 是"保头不保尾"（context/mod.rs:70），而报告的尾部是
        // 已触碰清单——所以这里反过来：宁可砍正文也要保住结构，让主智能体至少看得见
        // 子实际碰了哪些文件。
        if out.len() > MAX_REPORT_BYTES {
            let keep = MAX_REPORT_BYTES.saturating_sub(2048);
            let cut = floor_char_boundary(&out, keep);
            out.truncate(cut);
            out.push_str("\n…(report exceeded its size cap; body truncated)\n");
            if let Some(tail) = touched_tail(st.as_ref()) {
                out.push_str(&tail);
            }
        }
        out
    }

    /// 由 `subagent` 工具在派发成功后调用一次，给用户一条"起来了"的回显。
    async fn announce_started(&self) {
        self.emit(SubAgentPhase::Started, format!("已启动：{}", self.label))
            .await;
    }
}

fn touched_tail(st: Option<&SubAgentState>) -> Option<String> {
    let touched = st?.touched.as_slice();
    if touched.is_empty() {
        return None;
    }
    let mut s = String::from("\n—— touched (after truncation) ——\n");
    for p in touched.iter().take(MAX_TRACE_LINES) {
        s.push_str(&format!("{}\n", p));
    }
    if touched.len() > MAX_TRACE_LINES {
        s.push_str(&format!("…and {} more\n", touched.len() - MAX_TRACE_LINES));
    }
    Some(s)
}

/// 终态里程碑的一行文案（`run_child` 补发卡片收口时用）。
fn status_label(status: SubAgentStatus) -> &'static str {
    match status {
        SubAgentStatus::Running => "进行中",
        SubAgentStatus::Completed => "完成",
        SubAgentStatus::Failed => "失败",
        SubAgentStatus::Cancelled => "已终止",
        SubAgentStatus::Timeout => "超时",
    }
}

/// 兜住"驱动协程被人半路 drop"这条路径的状态守卫。
///
/// 为什么必须有：`AsyncTaskRunner::submit` 在取消时是 `biased; select!` 直接 **drop 掉
/// work future**（`async_runner.rs`:97-99）并自己合成一条"已取消"结果送回。于是
/// `run_child` 末尾那段落定代码**一行都不会执行**——并发额度会随 `permit` 的 drop 自动
/// 归还（Semaphore 语义），但子任务状态会永远停在 `Running`，`subagent_status` 于是对主
/// 智能体撒谎（它会以为还有一个子占着位置，从而不敢再派）。
///
/// ⚠️ **必须作为参数传进 `run_child`，不能在函数体里构造**。第一版写在函数体内，测试
/// 在全量并行下稳定翻车：`biased; select!` 会**先**轮询取消分支，若令牌在 spawn 与首次
/// 轮询之间就已触发（本项目里完全可能，`execute` 与 spawn 之间没有任何 yield 点），
/// work future 会在**从未被 poll 的状态下**被 drop——函数体里的局部变量压根还不存在，
/// 守卫形同虚设。作为参数则它是 future 的字段，无论有没有被 poll，drop 都会执行。
struct FinalizeOnDrop {
    group: Arc<SubAgentGroup>,
    id: String,
}

impl FinalizeOnDrop {
    fn new(group: &Arc<SubAgentGroup>, id: &str) -> Self {
        Self {
            group: Arc::clone(group),
            id: id.to_string(),
        }
    }
}

impl Drop for FinalizeOnDrop {
    fn drop(&mut self) {
        self.group
            .finish(&self.id, SubAgentStatus::Cancelled, None);
    }
}

/// 按字节切但落在字符边界上（中文报告按字节砍会 panic）。
fn floor_char_boundary(s: &str, max: usize) -> usize {
    if max >= s.len() {
        return s.len();
    }
    let mut i = max;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// 转写行的时间戳（本地时区 RFC3339）。诊断件，精度到秒足够。
fn now_rfc3339() -> String {
    chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
}

/// 转写目录的保留天数。`dump_transcripts` 会往工作区里持续写文件，没有回收就是无限增长；
/// 目录名即日期（`yyyymmdd`），所以按目录名判龄，不看 mtime（跨盘/容器 mtime 不可靠）。
const TRANSCRIPT_RETENTION_DAYS: i64 = 14;

/// 清掉过期的日期目录。失败静默——这是回收，不是功能。
async fn prune_old_transcripts(dir: &Path) {
    let Some(parent) = dir.parent() else {
        return;
    };
    let cutoff = chrono::Local::now().date_naive() - chrono::Duration::days(TRANSCRIPT_RETENTION_DAYS);
    let Ok(mut rd) = tokio::fs::read_dir(parent).await else {
        return;
    };
    while let Ok(Some(ent)) = rd.next_entry().await {
        let name = ent.file_name().to_string_lossy().to_string();
        // 只认 8 位纯数字的目录名：同级的其他东西（用户手放的、旧格式）一律不碰。
        if name.len() != 8 || !name.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let parsed = chrono::NaiveDate::parse_from_str(&name, "%Y%m%d");
        if matches!(parsed, Ok(d) if d < cutoff) {
            let _ = tokio::fs::remove_dir_all(ent.path()).await;
        }
    }
}

#[async_trait]
impl Frontend for SubAgentFrontend {
    async fn on_event(&self, event: AgentEvent) -> Result<()> {
        match event {
            AgentEvent::TextDelta(delta) => {
                // 累积，**绝不外发**（RFC C1）。外发会让父的正文拼上子的话——
                // `child_stream_never_leaks_into_parent_channel` 专门钉这条。
                self.push_text(&delta);
            }
            AgentEvent::ThinkingDelta(delta) => {
                // display-only 且子没有观众，默认丢弃；只有开 dump 时才留（M2）。
                if self.dumping() {
                    if let Some(buf) =
                        self.trace.lock().expect("subagent trace lock poisoned").as_mut()
                    {
                        buf.thinking.push_str(&delta);
                    }
                }
            }
            AgentEvent::ToolCallRequested {
                tool_call_id,
                name,
                arguments,
            } => {
                let touched = extract_touched_paths(&name, &arguments);
                self.group.note_tool_call(&self.id, &name, &touched);
                // 必须在下面 move 之前记（非 auto_approve 分支会把 name/arguments 移走）。
                if self.dumping() {
                    self.note(serde_json::json!({
                        "kind": "tool_call",
                        "tool": name,
                        "args": first_line(&arguments, 400),
                    }));
                }
                self.emit(
                    SubAgentPhase::Activity,
                    format!("{} {}", name, first_line(&arguments, 80)),
                )
                .await;
                // 手动模式下**必须**把这条原样转发：GUI 的确认按钮挂在"已存在的工具卡片"上
                // （`gui/frontend.rs` 的 request_tool_confirmation 只塞 oneshot、自己不发
                // 事件），不转发就弹不出可点的卡（RFC §6.5「确认卡片的前置」）。
                if !self.auto_approve {
                    let _ = self
                        .parent_frontend
                        .on_event(AgentEvent::ToolCallRequested {
                            tool_call_id,
                            name,
                            arguments,
                        })
                        .await;
                }
            }
            AgentEvent::ToolCallResult { result, .. } => {
                self.group.note_tool_result(&self.id);
                let mark = if result.is_error { "✗" } else { "✓" };
                if self.dumping() {
                    self.note(serde_json::json!({
                        "kind": "tool_result",
                        "ok": !result.is_error,
                        "bytes": result.content.len(),
                        "head": first_line(&result.content, 400),
                    }));
                }
                self.emit(
                    SubAgentPhase::Activity,
                    format!("{} {}", mark, first_line(&result.content, 80)),
                )
                .await;
                // 子的工具图**不跨层搬运**：那会把子的工具结果混进父的多模态消息，
                // 语义未定义（RFC §6.5 表）。
            }
            AgentEvent::TurnComplete => {
                if self.finalized.swap(true, Ordering::AcqRel) {
                    return Ok(()); // 超时/终止已抢先收口
                }
                // 必须在 build_report 之前记：它会 `take_text()` 把正文搬空，之后再想
                // 折这段就没了（`note` 内部会把自上一边界以来的正文一并刷成行）。
                // 必须在 build_report 之前记：它会 `take_text()` 把正文搬空，之后再想折
                // 这段就没了（`note` 内部会把自上一边界以来的正文一并刷成行）。
                if self.dumping() {
                    self.note(serde_json::json!({ "kind": "turn_complete" }));
                }
                let body = self.take_text();
                let report = self.build_report(&body, SubAgentStatus::Completed);
                if self
                    .group
                    .finish(&self.id, SubAgentStatus::Completed, Some(report))
                {
                    self.emit(SubAgentPhase::Completed, "完成").await;
                }
            }
            AgentEvent::Error(e) => {
                if self.finalized.swap(true, Ordering::AcqRel) {
                    return Ok(());
                }
                if self.dumping() {
                    self.note(serde_json::json!({
                        "kind": "error",
                        "message": e.to_string(),
                    }));
                }
                let body = self.take_text();
                let report = self.build_report(&body, SubAgentStatus::Failed);
                let summary = e.to_string();
                if self.group.finish(&self.id, SubAgentStatus::Failed, Some(report)) {
                    self.emit(
                        SubAgentPhase::Failed,
                        format!("失败：{}", first_line(&summary, 80)),
                    )
                    .await;
                }
            }
            AgentEvent::SkillTriggered { name, .. } => {
                self.emit(SubAgentPhase::Activity, format!("技能 {}", name))
                    .await;
            }
            AgentEvent::AsyncToolCompleted { task_id, .. } => {
                self.emit(SubAgentPhase::Activity, format!("后台任务 {} 结束", task_id))
                    .await;
            }
            AgentEvent::ScheduledTaskFired { title, .. } => {
                // 子拿不到 schedule_*（D6），正常不会来；来了也只记一行。
                self.emit(SubAgentPhase::Activity, format!("计划任务 {}", title))
                    .await;
            }
            AgentEvent::ContextInfo { .. } => {}
            AgentEvent::SubagentUpdate { .. } => {
                // 子拿不到 `subagent*` 工具（D5/D6 排除集），所以这条正常不会到达。
                // 真到达说明排除集被改坏了——这里不外发也不计数，避免把孙的事件冒充成
                // 子的里程碑（`MAX_ACTIVITY_EVENTS` 的配额是给子的）。
            }
        }
        Ok(())
    }

    /// 子确认的唯一裁决点（RFC §7）。
    ///
    /// **绝不复用父前端的确认槽位语义**——C7：Web 是单槽（会把父自己的待批顶掉并判为拒绝）、
    /// Bot 靠 FIFO 前缀匹配、GUI 无超时。这里只在 `origin` 上标注来源，槽位归父前端管。
    async fn request_tool_confirmation(&self, info: &ToolCallInfo) -> Result<bool> {
        if self.auto_approve {
            // 与父同权限同风险（D3「分身」语义）：不问、不卡、不刷日志。
            return Ok(true);
        }
        let tagged = ToolCallInfo {
            id: info.id.clone(),
            name: info.name.clone(),
            arguments: info.arguments.clone(),
            origin: Some(self.origin.clone()),
        };
        // 冒泡给同一个真人。技术上成立：Agent 是直接 await 本方法（`agent.rs`:1375），
        // 不经 message_rx，所以卡住的是子自己，父的循环不受影响。
        self.parent_frontend.request_tool_confirmation(&tagged).await
    }
}

/// 一行摘要（按字符而非字节，中文安全）。
fn first_line(s: &str, max_chars: usize) -> String {
    let line = s.lines().next().unwrap_or("").trim();
    if line.chars().count() > max_chars {
        format!("{}…", line.chars().take(max_chars).collect::<String>())
    } else {
        line.to_string()
    }
}

/// 从工具参数里抠出子"碰过"的路径，供主智能体判断并行写冲突（§5.6 末注）。
///
/// 只认**明确的路径参数键**，不猜 `bash` 命令串——猜错会让主智能体误以为安全。
fn extract_touched_paths(tool: &str, arguments: &str) -> Vec<String> {
    let Ok(args) = serde_json::from_str::<Value>(arguments) else {
        return Vec::new();
    };
    let keys: &[&str] = match tool {
        "write" | "edit" | "read" | "read_image" => &["file_path", "path"],
        "grep" | "find" | "ls" => &["path"],
        _ => &[],
    };
    let mut out = Vec::new();
    for k in keys {
        if let Some(Value::String(p)) = args.get(*k) {
            if !p.is_empty() && !out.iter().any(|x: &String| x == p) {
                out.push(p.clone());
            }
        }
    }
    out
}

// ============================================================================
// 派发：subagent
// ============================================================================

/// `subagent` —— 把一个自包含的子任务派到后台（D1）。
pub struct SubAgentTool;

#[async_trait]
impl Tool for SubAgentTool {
    fn name(&self) -> &str {
        "subagent"
    }

    fn description(&self) -> &str {
        "\
Delegate a **self-contained** subtask to a subagent that works on it in the background; \
returns its id immediately, without blocking your work.
A subagent has its own context and **cannot see this conversation** — put the goal, the \
paths involved, the acceptance criteria and the expected output shape into `task`.
You receive a notification carrying its report when it finishes.

Good fit: questions that need many files or logs read before they can be answered; \
independently verifiable subgoals; several mutually independent directions (dispatch several \
and they run in parallel); heavy work whose intermediate output should not stay in your context.
Poor fit: one or two steps you can do yourself; tasks that need back-and-forth with the user; \
checks whose answer you already know; anything that only makes sense with this conversation in \
view; **several children writing the same set of files** — give one file set to one child, and \
to serialize, dispatch the next one after the first one's completion notice arrives.

What a child can and cannot do is in the Subagents section of your system prompt; companion \
tools: subagent_status to inspect, subagent_wait to await, subagent_kill to stop."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "task": {
                    "type": "string",
                    "description": "Self-contained task description: goal, paths involved, acceptance criteria, expected output shape. The subagent cannot see this conversation."
                },
                "label": {
                    "type": "string",
                    "description": "Optional. A one-line description shown to the user in progress events and the status table; defaults to the first line of task."
                }
            },
            "required": ["task"]
        })
    }

    /// 派发本身不改任何东西，所以不弹窗——真正的闸是子里那些需要确认的写操作（RFC §7）。
    /// 再叠一层弹窗与 D4「默认开启」的意图相反。
    fn requires_confirmation(&self) -> bool {
        false
    }

    fn supports_async(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolResult> {
        let Some(sc) = ctx.subagent.as_ref() else {
            return Ok(ToolResult::error(
                "Subagents are not enabled in this session ([app.subagent] enabled = false).",
            ));
        };
        let task = args
            .get("task")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string();
        if task.is_empty() {
            return Ok(ToolResult::error(
                "Missing `task`: a subagent cannot see this conversation, so it needs a \
                 self-contained task description.",
            ));
        }
        let label = args
            .get("label")
            .and_then(Value::as_str)
            .map(|s| first_line(s, 60))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| first_line(&task, 60));

        // 先拿并发令牌：拿不到立刻报错，不排队（见 try_reserve 文档）。permit 随后被
        // 驱动协程持有，协程结束即自动归还——不需要额外的登记/注销配对。
        let Some(permit) = sc.group.try_reserve() else {
            return Ok(ToolResult::error(format!(
                // 只报事实，不给动作指令（分层口径见 RFC §13-21）；且必须插生效值，
                // 写死常量就是 §13-15 那条静默谎言。
                "In-flight subagents reached this session's limit ({}). A slot frees when a \
                 child finishes.",
                sc.group.capacity()
            )));
        };

        let id = SubAgentGroup::new_id();
        let frontend = SubAgentFrontend::new(sc, ctx.tool_call_id.clone(), id.clone(), label.clone());

        // D3 + C10：镜像父的完整能力面（**含宿主自己追加的领域工具**，这是重建那条路
        // 做不到的），再按 D2/D5/D6 裁剪。名字在这里就排好，供派发日志核对"只减不增"。
        let child_registry = sc.parent_tools.mirror_excluding(SUBAGENT_EXCLUDED_TOOLS);
        let mut child_tools: Vec<String> =
            child_registry.tool_names().iter().map(|s| s.to_string()).collect();
        child_tools.sort();

        let child = build_child(sc, child_registry, Arc::clone(&frontend));
        // C2：`run` 会吃掉 self，所以取消句柄必须**现在**取走。写反顺序编译能过、
        // 但子的取消会永久失效——有源码形状钉子守着（§10 用例 14）。
        let turn_cancel = child.turn_cancel();
        let (claimed, rx, kill) = sc.group.register(id.clone(), label.clone(), turn_cancel.clone());

        let parent_tool_call_id = ctx.tool_call_id.clone();
        let group = Arc::clone(&sc.group);
        let session_id = ctx.session_id.clone();

        frontend.announce_started().await;

        let work = run_child(
            child,
            turn_cancel,
            frontend,
            group,
            id.clone(),
            claimed,
            rx,
            kill,
            task.clone(),
            permit,
            FinalizeOnDrop::new(&sc.group, &id),
            sc.timeout,
        );

        // 交给既有的异步执行机制：pending 结果 + `pending_tasks` 登记 + 回合边界回灌
        // （`handle_async_done`，`agent.rs`:1821）。这条通路正是 roadmap:63 点名留给
        // 子智能体的，不需要新机制。
        let task_id = ctx.async_runner.submit(
            parent_tool_call_id,
            session_id,
            "subagent".to_string(),
            Box::pin(work),
            ctx.cancel_token.clone(),
        );

        tracing::info!(
            "[subagent] dispatched id={} subagent_task_id={} tool_call_id={} label=\"{}\" \
             task_bytes={} auto_approve={} child_tools={:?}",
            id,
            task_id,
            ctx.tool_call_id,
            label,
            task.len(),
            sc.auto_approve,
            child_tools
        );

        Ok(ToolResult::pending(
            format!(
                // **只报事实，不给指令。** 行为指导（派发后收尾回合、别轮询 status、别守着
                // wait）统一在 `SUBAGENT_PROMPT_SECTION` 里。理由见 RFC §13-21：策略散进
                // 工具返回值，就会和提示词各说各话、改一处漏一处。
                "Subagent {} (\"{}\") started in the background, task_id={}. You will receive a \
                notification carrying its report when it finishes. Companion tools: \
                subagent_status (state + files touched), subagent_wait (blocking await for the \
                report; while waiting this turn is frozen, so the user's next message and other \
                background completions queue up behind it), subagent_kill (terminate).",
                id, label, task_id
            ),
            task_id,
        ))
    }
}

/// 构造子的 `Agent` 实例（RFC §6.1）。
fn build_child(
    sc: &SubAgentContext,
    child_registry: ToolRegistry,
    frontend: Arc<SubAgentFrontend>,
) -> Agent {
    Agent::new(
        Arc::clone(&sc.parent_llm),
        Arc::new(child_registry),
        Arc::clone(&sc.skills),
        frontend,
        sc.context_config.as_ref(),
        sc.context_window,
        sc.working_dir.clone(),
        // RFC §7：子继承父的批准姿态，不新增配置。
        sc.auto_approve,
        HashMap::new(),
        // D2：记忆彻底归零。`build_memory_section` 对 Off 返回空串（`memory.rs`:80），
        // 所以子看不到 memory.md 的一个字。
        MemorySettings {
            mode: MemoryMode::Off,
            dir: sc.memory_dir.clone(),
        },
        // D5：唯一的人格差异——绕过父的 AGENTS.md 与宿主人格。
        Some(SUBAGENT_SYSTEM_PROMPT.to_string()),
    )
    .with_max_steps(Some(sc.max_steps))
}

/// 驱动子 Agent 跑到终局，产出交给父的 `ToolResult`。
///
/// 结构上的三个决定：
/// 1. `child.run(rx)` **不 spawn**，作为 `select!` 的一支（见模块头的解释）。
/// 2. 终局等待的是 **`SubAgentGroup` 的 watch**，不是 `done_rx`——父此刻正卡在工具里，
///    而 `done_rx` 只在 `run()` 顶层 select 被读（RFC C4）。
/// 3. 结束后 drop `msg_tx` 让子的 `run()` 自然跳出、进它自己的 drain 阶段
///    （`agent.rs`:697-741）收尸子的后台任务；给 6 秒宽限，超时就丢手（drop 即取消）。
#[allow(clippy::too_many_arguments)]
async fn run_child(
    child: Agent,
    turn_cancel: TurnCancel,
    frontend: Arc<SubAgentFrontend>,
    group: Arc<SubAgentGroup>,
    id: String,
    claimed: Arc<AtomicBool>,
    mut rx: watch::Receiver<SubAgentState>,
    kill: CancellationToken,
    task: String,
    _permit: OwnedSemaphorePermit,
    _finalize: FinalizeOnDrop,
    timeout: Option<Duration>,
) -> ToolResult {
    let (msg_tx, msg_rx) = mpsc::channel::<FrontendMessage>(8);
    let run_fut = child.run(msg_rx);
    tokio::pin!(run_fut);

    // 派发行：父给的原文，是子收到的唯一输入（子看不见对话）。
    // 记在这里而不是 `SubAgentTool::execute`，因为 `execute` 只是路径之一——测试的
    // `drive_child` 直接进本函数，放上面就会漏；放这里覆盖所有起跑路径。
    if frontend.dumping() {
        frontend.note(serde_json::json!({
            "kind": "dispatch",
            "task": task.clone(),
        }));
    }

    // 开回合：一条 UserInput。走 `run_turn` ⇒ 完整的取消检查点、压缩、步数闸门都在。
    let outcome: SubAgentStatus = if msg_tx
        .send(FrontendMessage::UserInput {
            text: task,
            attachments: Vec::new(),
        })
        .await
        .is_err()
    {
        SubAgentStatus::Failed
    } else {
        // 绝对时限：每轮循环都对同一个 `deadline` 做 `sleep_until`，不会因为事件不断
        // 而变相续期。`timeout = None`（配 `timeout_secs = 0`）时该支永不就绪，
        // 子只受 `/stop`、`subagent_kill` 与父 Agent drop 约束。
        let deadline = timeout.map(|d| tokio::time::Instant::now() + d);
        loop {
            let current = rx.borrow().status;
            if current.is_terminal() {
                break current;
            }
            tokio::select! {
                biased;
                // 终止优先：`subagent_kill` 已把状态置为 Cancelled，这一支只是确保
                // 即便状态通道出了岔子，我们也不会继续等一个该死的子。
                _ = kill.cancelled() => {
                    group.finish(&id, SubAgentStatus::Cancelled, None);
                    break SubAgentStatus::Cancelled;
                }
                _ = &mut run_fut => {
                    // 子的循环自己退出了（通道关闭 / /exit / 出错）。
                    let st = group.state(&id).map(|s| s.status).unwrap_or(SubAgentStatus::Failed);
                    if st.is_terminal() {
                        break st;
                    }
                    // 没落定就结束了 = 子没能产出 TurnComplete（例如被 drop）。
                    break SubAgentStatus::Failed;
                }
                _ = sleep_until_deadline(deadline) => {
                    turn_cancel.cancel();
                    group.finish(&id, SubAgentStatus::Timeout, None);
                    break SubAgentStatus::Timeout;
                }
                changed = rx.changed() => {
                    if changed.is_err() {
                        // sender 被 drop：驱动协程之外没人再更新状态了。
                        break SubAgentStatus::Failed;
                    }
                    // 回循环头读新状态。
                }
            }
        }
    };

    // 先让子自己收尾：drop msg_tx ⇒ 它的 `recv()` 返回 None ⇒ run() 跳出并 drain。
    drop(msg_tx);
    let _ = tokio::time::timeout(Duration::from_secs(6), run_fut).await;

    // 终态以 `SubAgentGroup` 里的为准（唯一状态源）；`outcome` 只在状态没被落定时兜底
    // ——正常路径下子的 `TurnComplete` 或 `subagent_kill` 已经写好了终态。
    let mut state = group
        .state(&id)
        .unwrap_or_else(|| SubAgentState::new(id.clone(), frontend.label.clone()));
    if !state.status.is_terminal() {
        group.finish(&id, outcome, None);
        state.status = outcome;
    }
    let status = state.status;

    // 报告兜底：kill / 超时 / 失败路径不会经过子的 TurnComplete，也就没有报告；
    // 这里用已累积的正文补一份，保证主智能体永远能看到"子做到哪了"。
    let report = match state.report.clone() {
        Some(r) => r,
        None => {
            let r = frontend.build_report(&frontend.take_text(), status);
            state.report = Some(r.clone());
            // 卡片收口：TurnComplete 路径由前端自己发终态里程碑，这几条路径没人发，
            // 于是父前端的子卡片会一直停在"进行中"。补一条（RFC §6.5 表）。
            frontend
                .emit(SubAgentPhase::from_status(status), status_label(status))
                .await;
            r
        }
    };

    // M2：过程转写落盘（缺省关闭，见 `[app.subagent] dump_transcripts`）。放在这里而不是
    // 各终态分支里，是因为四条收口路径（completed / failed / timeout / cancelled）都要过
    // 这一点——分散写必漏一条，而漏的那条正好是最需要看过程的 timeout。
    frontend.write_dump(status, &report).await;

    // 预约式去重：`subagent_wait` 已占走这份报告时，后台通知降级成短占位，
    // 同一份全文不会进历史两次（RFC §6.3）。
    if claimed.load(Ordering::Acquire) && status == SubAgentStatus::Completed {
        tracing::info!("[subagent] {} report delivered via subagent_wait", id);
        return ToolResult::success(format!(
            "[Subagent {} {}] the full report was already delivered by subagent_wait; \
             not repeated here.",
            id,
            status.as_str()
        ));
    }

    match status {
        SubAgentStatus::Completed => ToolResult::success(report),
        SubAgentStatus::Running | SubAgentStatus::Failed => {
            ToolResult::error(format!("{}\n(subagent {} did not finish)", report, id))
        }
        SubAgentStatus::Cancelled => ToolResult::error(format!(
            "{}\n(subagent {} was terminated by the main agent)",
            report, id
        )),
        SubAgentStatus::Timeout => ToolResult::error(format!(
            "{}\n(subagent {} timed out at step {}, terminated)",
            report, id, state.steps
        )),
    }
}

// ============================================================================
// 另外三个工具（D1 明要：查询 / 等待 / 终止）
// ============================================================================

/// 三个查询类工具共用的"没有句柄就报错"取出手。
///
/// 返回整个 `SubAgentContext` 而不只是 group：`subagent_wait` 还要读 `timeout`
/// 来推算自己的上限（等一个不限时的子没有意义，但也不能超过为子设的超时）。
fn need_ctx(ctx: &ToolContext) -> std::result::Result<SubAgentContext, ToolResult> {
    match ctx.subagent.as_ref() {
        Some(sc) => Ok(sc.clone()),
        None => Err(ToolResult::error(
            "Subagents are not enabled in this session ([app.subagent] enabled = false).",
        )),
    }
}

fn render_status(state: &SubAgentState, elapsed: Duration) -> String {
    let cur = state
        .current_tool
        .as_deref()
        .map(|t| format!(", running {}", t))
        .unwrap_or_default();
    let mut line = format!(
        "{} · {} · {} · elapsed {}s · {} step(s) / {} tool call(s){}",
        state.id,
        state.status.as_str(),
        state.label,
        elapsed.as_secs(),
        state.steps,
        state.tool_calls,
        cur
    );
    if !state.touched.is_empty() {
        let shown: Vec<&str> = state.touched.iter().take(5).map(String::as_str).collect();
        line.push_str(&format!(
            "\n    touched: {}{}",
            shown.join(", "),
            if state.touched.len() > 5 {
                format!(" …+{}", state.touched.len() - 5)
            } else {
                String::new()
            }
        ));
    }
    if let Some(report) = &state.report {
        line.push('\n');
        for l in report.lines().take(6) {
            line.push_str(&format!("    {}\n", l));
        }
    }
    line
}

/// `subagent_status` —— 查状态。
pub struct SubAgentStatusTool;

#[async_trait]
impl Tool for SubAgentStatusTool {
    fn name(&self) -> &str {
        "subagent_status"
    }
    fn description(&self) -> &str {
        "List or inspect subagent execution state: phase (running/completed/failed/cancelled/\
timeout), elapsed time, step count, the tool currently running, and the **files it has \
already touched** (to judge whether another child would collide with the same file set). \
Omit subagent_id to list everything, in-flight first."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "subagent_id": {
                    "type": "string",
                    "description": "Optional. Omit = list all subagents in this session."
                }
            }
        })
    }
    fn requires_confirmation(&self) -> bool {
        false
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolResult> {
        let sc = match need_ctx(ctx) {
            Ok(sc) => sc,
            Err(e) => return Ok(e),
        };
        let group = Arc::clone(&sc.group);
        if let Some(id) = args.get("subagent_id").and_then(Value::as_str) {
            return Ok(match (group.state(id), group.elapsed(id)) {
                (Some(s), Some(d)) => ToolResult::success(render_status(&s, d)),
                _ => ToolResult::error(format!(
                    "No subagent with id {} (it may have been evicted past the tracking cap; \
                     call subagent_status without an id to see the current records)",
                    id
                )),
            });
        }
        let all = group.list();
        if all.is_empty() {
            return Ok(ToolResult::success("No subagent records in this session."));
        }
        let running = all.iter().filter(|(s, _)| !s.status.is_terminal()).count();
        let mut out = format!(
            "{} subagent record(s) ({} in flight, concurrency limit {}):\n\n",
            all.len(),
            running,
            group.capacity()
        );
        for (s, d) in &all {
            out.push_str(&render_status(s, *d));
            out.push('\n');
        }
        Ok(ToolResult::success(out))
    }
}

/// `subagent_wait` —— 等结果。
pub struct SubAgentWaitTool;

/// `subagent_wait` 缺省等待时长。
///
/// 定得短是**刻意的**，理由有两条，都来自真机首跑（RFC §13-20）：
/// 1. 这是"我现在就要答案"的便利通道，不是让父把回合交给我保管。原来的 300 秒
///    配上"模型本来就倾向于当场等完"，实测把一次派发钉成了 103.7 秒的整回合冻结
///    ——期间用户的新消息和其它后台完成通知全部排在后面。
/// 2. 到点时返回的是"还在途"+ 一句明确的**结束回合**指令（见下面的 stuck 分支），
///    所以短默认值的真正作用是**制造一次纠正时机**：等不满就把手还给模型，让它
///    收尾、由通知在子完成时重新叫醒它。300 秒等于把这次纠正机会抹掉了。
///
/// 60 秒够装下"读几个文件就回话"这类短子；装不下的长任务本来就该走通知路径。
const WAIT_DEFAULT_SECS: u64 = 60;
/// 等待循环的轮询间隔。用轮询而非 select_all：`all=true` 时要同时盯 N 个 watch
/// receiver，拼装多路 select 的正确性远不如"每 100ms 读一次快照"直白，而开销可忽略。
const WAIT_POLL: Duration = Duration::from_millis(100);

#[async_trait]
impl Tool for SubAgentWaitTool {
    fn name(&self) -> &str {
        "subagent_wait"
    }
    fn description(&self) -> &str {
        // 这里的「60 秒」是字面量（`-> &str` 没法插值），由
        // `wait_wording_states_the_effective_default` 守着：改常量不改文案立刻变红。
        //
        // 只写「这个工具是什么 + 什么代价」，不写「你该不该用它」——后者是策略，归
        // `SUBAGENT_PROMPT_SECTION`（RFC §13-21）。原先这里有"通常不需要它 / 只在…才等"
        // 两句，和提示词逐字重复；重复的策略一定会分头演化。
        "Wait for one (or all) subagents to finish and get their full reports back directly. \
Cost: this turn is completely frozen while waiting — the user's next message and every other \
background completion queue up behind it (/stop can still interrupt the wait). Defaults to 60 \
seconds; if a child is still running at that point, the result says so and lists the ids."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "subagent_id": { "type": "string", "description": "Wait for this one. Mutually exclusive with all." },
                "all": { "type": "boolean", "description": "Wait for all in-flight subagents." },
                "timeout_secs": {
                    "type": "integer",
                    // 插值而不要写字面量：文案与常量分头演化 = 用假数字指导模型决策
                    // （同 RFC §13-15 那条"配额文案要读生效值"的教训）。
                    "description": format!("Upper bound for this wait, in seconds. Default {}.", WAIT_DEFAULT_SECS)
                }
            }
        })
    }
    fn requires_confirmation(&self) -> bool {
        false
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolResult> {
        let sc = match need_ctx(ctx) {
            Ok(sc) => sc,
            Err(e) => return Ok(e),
        };
        let group = Arc::clone(&sc.group);
        let all = args.get("all").and_then(Value::as_bool).unwrap_or(false);
        let ids: Vec<String> = if all {
            group.running_ids()
        } else {
            match args.get("subagent_id").and_then(Value::as_str) {
                Some(id) => vec![id.to_string()],
                None => {
                    return Ok(ToolResult::error("Need either subagent_id or all=true."));
                }
            }
        };
        if ids.is_empty() {
            return Ok(ToolResult::success("No subagent is in flight; nothing to wait for."));
        }
        // `wait` 自己的上限与子的墙钟上限挂钩：等一个不限时的子等到天荒地老没有意义，
        // 但也不能超过用户为子设的超时（那才是"最坏多久有结果"）。子不限时（配 0）时
        // 回落到 `WAIT_DEFAULT_SECS`，即"最多等这么久，然后如实报还在途"。
        let cap = sc.timeout.map(|d| d.as_secs()).unwrap_or(WAIT_DEFAULT_SECS);
        let secs = args
            .get("timeout_secs")
            .and_then(Value::as_u64)
            .filter(|s| *s > 0)
            .unwrap_or(WAIT_DEFAULT_SECS.min(cap.max(1)))
            .min(cap.max(1));

        // **先占后等**（消竞态，见 SubAgentGroup::claim）。
        for id in &ids {
            group.claim(id);
        }

        let mut unknown: Vec<String> = Vec::new();
        let mut pending: HashSet<String> = HashSet::new();
        for id in &ids {
            if group.state(id).is_some() {
                pending.insert(id.clone());
            } else {
                unknown.push(id.clone());
            }
        }

        let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
        while !pending.is_empty() {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            // 先看一眼，避免子已完成还要空等一个轮询周期。
            pending.retain(|id| {
                group
                    .state(id)
                    .map(|s| !s.status.is_terminal())
                    .unwrap_or(false)
            });
            if pending.is_empty() {
                break;
            }
            let nap = WAIT_POLL.min(deadline - now);
            tokio::select! {
                biased;
                _ = ctx.turn_token.cancelled() => break,
                _ = tokio::time::sleep(nap) => {}
            }
        }

        let mut out = String::new();
        let mut stuck: Vec<String> = Vec::new();
        let cancelled = ctx.turn_token.is_cancelled();
        for id in &ids {
            match group.state(id) {
                Some(st) if st.status.is_terminal() => {
                    out.push_str(st.report.as_deref().unwrap_or("(no report)"));
                    if !out.ends_with('\n') {
                        out.push('\n');
                    }
                }
                Some(_) => {
                    // 还没完：把预约还回去，否则它的报告会因"已交付"而永久静默丢弃。
                    group.release_claim(id);
                    stuck.push(id.clone());
                }
                None => {}
            }
        }

        if out.is_empty() && stuck.is_empty() && unknown.is_empty() {
            return Ok(ToolResult::success("Wait finished with no report to deliver."));
        }
        let mut notes = String::new();
        if !unknown.is_empty() {
            notes.push_str(&format!("(subagent not found: {})\n", unknown.join(", ")));
        }
        if !stuck.is_empty() {
            // **只报事实，不给指令。** 两种"没等到"由前缀区分（被 /stop 掐断 vs 等待到点），
            // 而"该怎么做"——结束回合、别连着再 wait、别轮询 status——属于策略，统一写在
            // `SUBAGENT_PROMPT_SECTION` 里（RFC §13-21）。返回值是事实信源，策略塞进来就会
            // 和提示词各说各话、改一处漏一处。
            notes.push_str(&format!(
                "({}still in flight: {}. You will be notified when a child finishes.)",
                if cancelled { "This turn was cancelled; " } else { "Wait ended; " },
                stuck.join(", ")
            ));
        }
        let body = format!("{}{}", out, notes);
        if stuck.is_empty() {
            Ok(ToolResult::success(body))
        } else {
            // 有没收到的 → 报成 error，让父明确知道"结果还不全"，而不是把残缺当结论。
            Ok(ToolResult::error(body))
        }
    }
}

/// `subagent_kill` —— 终止。
pub struct SubAgentKillTool;

#[async_trait]
impl Tool for SubAgentKillTool {
    fn name(&self) -> &str {
        "subagent_kill"
    }
    fn description(&self) -> &str {
        "Terminate one (or all) in-flight subagents: interrupts its turn, releases the \
concurrency slot, and delivers whatever it had already gathered as the final result. It \
signals the child's own cancellation token, so it takes effect **immediately** rather than at \
a turn boundary."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "subagent_id": { "type": "string", "description": "Terminate this one. Mutually exclusive with all." },
                "all": { "type": "boolean", "description": "Terminate all in-flight subagents." }
            }
        })
    }
    fn requires_confirmation(&self) -> bool {
        false
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolResult> {
        let sc = match need_ctx(ctx) {
            Ok(sc) => sc,
            Err(e) => return Ok(e),
        };
        let group = Arc::clone(&sc.group);
        let all = args.get("all").and_then(Value::as_bool).unwrap_or(false);
        let targets: Vec<String> = if all {
            group.running_ids()
        } else {
            match args.get("subagent_id").and_then(Value::as_str) {
                Some(id) => vec![id.to_string()],
                None => {
                    return Ok(ToolResult::error("Need either subagent_id or all=true."));
                }
            }
        };
        if targets.is_empty() {
            return Ok(ToolResult::success("No subagent is in flight."));
        }
        let mut done = Vec::new();
        let mut skipped = Vec::new();
        for id in &targets {
            if group.kill(id) {
                done.push(id.clone());
            } else {
                skipped.push(id.clone());
            }
        }
        let mut msg = format!("Terminated {} in-flight subagent(s)", done.len());
        if !done.is_empty() {
            msg.push_str(&format!(": {}", done.join(", ")));
        }
        if !skipped.is_empty() {
            msg.push_str(&format!(
                "\ncould not terminate (already finished or unknown): {}",
                skipped.join(", ")
            ));
        }
        Ok(ToolResult::success(msg))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frontend::Frontend;
    use robit_ai::ResolvedModel;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    // ---- 测试替身 ------------------------------------------------------------

    struct StubTool {
        name: &'static str,
        confirm: bool,
    }

    #[async_trait]
    impl Tool for StubTool {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "stub"
        }
        fn parameters_schema(&self) -> Value {
            json!({"type": "object", "properties": {}})
        }
        fn requires_confirmation(&self) -> bool {
            self.confirm
        }
        async fn execute(&self, _args: Value, _ctx: &ToolContext) -> Result<ToolResult> {
            Ok(ToolResult::success("stub"))
        }
    }

    struct NoopFrontend;

    #[async_trait]
    impl Frontend for NoopFrontend {
        async fn on_event(&self, _event: AgentEvent) -> Result<()> {
            Ok(())
        }
        async fn request_tool_confirmation(&self, _info: &ToolCallInfo) -> Result<bool> {
            Ok(true)
        }
    }

    /// 父前端的事件记录器。用来断言 C1：子的事件**绝不**以原始形态出现在父流上。
    struct Recorder {
        tx: mpsc::UnboundedSender<AgentEvent>,
    }

    #[async_trait]
    impl Frontend for Recorder {
        async fn on_event(&self, event: AgentEvent) -> Result<()> {
            let _ = self.tx.send(event);
            Ok(())
        }
        async fn request_tool_confirmation(&self, _info: &ToolCallInfo) -> Result<bool> {
            Ok(true)
        }
    }

    fn parent_registry(entries: &[(&'static str, bool)]) -> Arc<ToolRegistry> {
        let mut reg = ToolRegistry::new();
        for (name, confirm) in entries {
            reg.register(StubTool {
                name: *name,
                confirm: *confirm,
            });
        }
        Arc::new(reg)
    }

    fn tool_context(sc: Option<SubAgentContext>) -> ToolContext {
        let (done_tx, _done_rx) = mpsc::channel(1);
        ToolContext {
            working_dir: PathBuf::from("."),
            memory_dir: PathBuf::from("."),
            session_id: "sess".into(),
            tool_call_id: "tc_parent".into(),
            frontend: Arc::new(NoopFrontend),
            extensions: HashMap::new(),
            supports_images: false,
            async_runner: crate::tool::async_runner::AsyncTaskRunner::new(done_tx),
            cancel_token: CancellationToken::new(),
            turn_token: CancellationToken::new(),
            task_registry: crate::tool::task_registry::TaskRegistry::new(),
            schedule: None,
            subagent: sc,
        }
    }

    /// 一次文本回应的 SSE 流（无工具调用 ⇒ 子一轮即收口）。
    fn text_sse(text: &str) -> String {
        format!(
            "data: {{\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{}\"}},\"finish_reason\":null}}]}}\n\n\
             data: {{\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\n\
             data: [DONE]\n\n",
            text
        )
    }

    async fn mock_llm(sse: String) -> (MockServer, Arc<LlmClient>) {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse),
            )
            .mount(&server)
            .await;
        let client = Arc::new(LlmClient::from_resolved(ResolvedModel {
            profile_name: "test".into(),
            model_id: "test-model".into(),
            base_url: server.uri(),
            api_key: "sk-test".into(),
            max_tokens: None,
            temperature: None,
            context_window: Some(65536),
            supports_images: false,
            supports_tools: true,
            thinking: robit_ai::ThinkingMode::Auto,
        }));
        (server, client)
    }

    fn subagent_context(
        client: Arc<LlmClient>,
        tools: Arc<ToolRegistry>,
        frontend: Arc<dyn Frontend>,
        auto_approve: bool,
        capacity: usize,
    ) -> SubAgentContext {
        SubAgentContext::new(
            client,
            tools,
            Arc::new(SkillRegistry::new(vec![], &[])),
            frontend,
            PathBuf::from("."),
            PathBuf::from("."),
            None,
            Some(65536),
            auto_approve,
            Some(capacity),
            None, // → 缺省 900s；需要短超时的用例直接改 sc.timeout
        )
    }

    /// 直接跑一次子的驱动协程（绕开父 Agent 的 pending 登记，专注断言子侧行为）。
    /// 父前端的事件要事后从调用方给的 receiver 里读，所以这里只返回结果。
    async fn drive_child(sc: &SubAgentContext, label: &str) -> (String, ToolResult) {
        let id = SubAgentGroup::new_id();
        let frontend =
            SubAgentFrontend::new(sc, "tc_parent".into(), id.clone(), label.to_string());
        let child_registry = sc.parent_tools.mirror_excluding(SUBAGENT_EXCLUDED_TOOLS);
        let child = build_child(
            sc,
            child_registry,
            Arc::clone(&frontend),
        );
        let turn_cancel = child.turn_cancel();
        let (claimed, rx, kill) = sc
            .group
            .register(id.clone(), label.to_string(), turn_cancel.clone());
        let permit = sc.group.try_reserve().expect("test permit");
        let result = run_child(
            child,
            turn_cancel,
            frontend,
            Arc::clone(&sc.group),
            id.clone(),
            claimed,
            rx,
            kill,
            "调研并给出结论".to_string(),
            permit,
            FinalizeOnDrop::new(&sc.group, &id),
            sc.timeout,
        )
        .await;
        (id, result)
    }

    // ---- 排除集与工具面 ------------------------------------------------------

    /// 排除集内容就是设计文档那张表：16 件、六组，**一件不多一件不少**。
    /// 这个测试存在的意义是"改动会被看见"——有人往表里加/删条目时必须是有意的。
    #[test]
    fn excluded_set_is_exactly_the_documented_sixteen() {
        assert_eq!(
            SUBAGENT_EXCLUDED_TOOLS.len(),
            16,
            "排除集条目数变了：RFC §5.3 的六组需要同步更新"
        );
        for name in [
            // ① 分身边界
            "subagent",
            "subagent_status",
            "subagent_wait",
            "subagent_kill",
            // ② D2 记忆隔离
            "memorize",
            "recall",
            "forget",
            "list_memories",
            // ③ 跨会话泄漏
            "search_history",
            // ④ D6 调度独占
            "schedule_create",
            "schedule_edit",
            "schedule_list",
            "schedule_view",
            // ⑤⑥ D7 不面向用户、不照看后台任务
            "send_file",
            "query_task",
            "generate_image",
        ] {
            assert!(
                SUBAGENT_EXCLUDED_TOOLS.contains(&name),
                "{} 必须在排除集里",
                name
            );
        }
        // D3：写能力是用户明确要的，**不许**被顺手排除。
        for name in ["write", "edit", "bash"] {
            assert!(
                !SUBAGENT_EXCLUDED_TOOLS.contains(&name),
                "{} 被排除了，违反决策 D3（子必须有写能力）",
                name
            );
        }
        // D5：子与父共享同一个 SkillRegistry，技能面是**刻意保留**的能力。
        assert!(
            !SUBAGENT_EXCLUDED_TOOLS.contains(&"load_skill"),
            "load_skill 不该被排除：D5 决定子沿用父的技能清单"
        );
    }

    /// 镜像 = 父集 − 排除集，且**保住宿主自己的领域工具**（这是路线 C「重建注册表」
    /// 做不到、因而被否掉的直接证据）。
    #[tokio::test]
    async fn mirror_keeps_domain_and_write_tools_and_drops_the_excluded() {
        let tools = parent_registry(&[
            ("read", false),
            ("write", true),
            ("bash", true),
            ("search_history", false),
            ("memorize", false),
            ("schedule_create", true),
            ("subagent", false),
            // D7 三件：宿主注入的出站通道 + 异步生图与它的查询工具。父有，子必须没有。
            ("send_file", false),
            ("query_task", false),
            ("generate_image", true),
            ("get_quote", false), // 宿主 extra_tools 的化身
        ]);
        let mirrored = tools.mirror_excluding(SUBAGENT_EXCLUDED_TOOLS);
        let mut got: Vec<&str> = mirrored.tool_names();
        got.sort_unstable();
        assert_eq!(got, vec!["bash", "get_quote", "read", "write"]);
        // 无孙（结构性的，不是运行时报错）
        assert!(!mirrored.contains("subagent"));
        // D2 / D6
        assert!(!mirrored.contains("memorize"));
        assert!(!mirrored.contains("search_history"));
        assert!(!mirrored.contains("schedule_create"));
        // D7：出站通道、生图、任务查询必须在 registry 层就消失。只靠"子的 extensions
        // 为空"或"异步结果反正收不到"会变成"模型看得见、调了必落空"，白烧一步还让它
        // 误判失败（同 D6 的判断，RFC §5.3 第 ⑤⑥ 组）。
        assert!(!mirrored.contains("send_file"));
        assert!(!mirrored.contains("query_task"));
        assert!(!mirrored.contains("generate_image"));
        // D3
        assert!(mirrored.contains("write") && mirrored.contains("bash"));
    }

    /// 三段口径必须一致：排除表、父侧提示词、子侧提示词说的是同一批能力。
    ///
    /// 这不是"文案钉子"式的形状测试——用户明确要求子的能力范围**写进两侧提示词**
    /// （RFC §13-23），因为模型只有从提示词里才知道"这件事不该派给子"。任一侧漏项，
    /// 症状都是父把带出站/生图需求的任务派下去，子空转一圈交回一份缺东西的报告。
    #[test]
    fn both_prompts_state_the_child_capability_boundary() {
        // 父侧（agent.rs 的 SUBAGENT_PROMPT_SECTION 由 with_subagent 追加）
        let parent = crate::agent::SUBAGENT_PROMPT_SECTION;
        for needle in [
            "Design goal",
            "Capability scope",
            "send files or images to the user",
            "generate images",
            "poll async task status",
            "Once you dispatch, wrap up the turn",
        ] {
            assert!(
                parent.contains(needle),
                "父侧提示词缺了能力边界的一项：{needle}"
            );
        }
        // 子侧
        for needle in [
            "dispatched by the main agent",
            "no conversation history",
            "sending files or messages to a real person is not yours to do",
            "generating images",
            "polling async task status",
        ] {
            assert!(
                SUBAGENT_SYSTEM_PROMPT.contains(needle),
                "子侧提示词缺了能力边界的一项：{needle}"
            );
        }

        // ── 两段正文已从代码字面量搬到 prompts/*.md（include_str!）——以下三条只可能
        // 被"文件本身出问题"触发，是搬移之后新增的失败面 ──

        // 1. 文件里不该有 Rust 时代的转义残留：把 `"...\\"..."` 字面量原样贴进 .md，
        //    模型就会看见反斜杠。
        for (name, text) in [
            ("subagent.md", SUBAGENT_SYSTEM_PROMPT),
            ("subagent-delegation.md", parent),
        ] {
            assert!(
                !text.contains('\\'),
                "{name} 里有反斜杠残留——多半是把 Rust 字面量原样贴进了 md：{}",
                text.chars().take(80).collect::<String>()
            );
        }

        // 2. 首行是节标题：`with_subagent` 的去重锚点由它推导（不再另写常量），标题若
        //    变成空行或正文，追加判定会拿一个无意义的串去 contains——静默失效。
        let first = parent.lines().next().unwrap_or_default();
        assert!(
            first.starts_with("## ") && first.contains("Subagents"),
            "subagent-delegation.md 的首行必须仍是节标题，实际是 {first:?}"
        );

        // 3. 空文件会让 include_str! 静默返回 ""，提示词整段消失而编译照过。
        assert!(
            SUBAGENT_SYSTEM_PROMPT.len() > 200 && parent.len() > 1000,
            "提示词文件疑似为空或被截断：子 {} 字节 / 父 {} 字节",
            SUBAGENT_SYSTEM_PROMPT.len(),
            parent.len()
        );
    }

    #[test]
    fn all_four_subagent_tools_skip_confirmation() {
        // 派发本身不改任何东西，再叠一层弹窗与 D4「默认开启」的意图相反（RFC §5/§7）。
        assert!(!SubAgentTool.requires_confirmation());
        assert!(!SubAgentStatusTool.requires_confirmation());
        assert!(!SubAgentWaitTool.requires_confirmation());
        assert!(!SubAgentKillTool.requires_confirmation());
        // 派发是异步的（前端可据此给进度位）。
        assert!(SubAgentTool.supports_async());
    }

    // ---- 状态机 / 配额 ------------------------------------------------------

    #[test]
    fn claim_then_release_roundtrip_only_while_running() {
        let group = SubAgentGroup::new();
        let (claimed, _rx, _kill) = group.register("a1".into(), "调研".into(), TurnCancel::new());
        assert!(!claimed.load(Ordering::Acquire));
        assert!(group.claim("a1"), "首次预约应成功");
        assert!(!group.claim("a1"), "重复预约必须失败（同一份报告不能被交付两次）");
        assert!(group.is_claimed("a1"));

        // 在途时还得回去，否则子将来的报告会静默丢失。
        group.release_claim("a1");
        assert!(!group.is_claimed("a1"));
        assert!(group.claim("a1"), "归还后应能重新预约");

        // 已终态则不再归还——那份报告已经发出去了，清掉就等于允许第二次交付。
        group.finish("a1", SubAgentStatus::Completed, Some("报告".into()));
        group.release_claim("a1");
        assert!(group.is_claimed("a1"), "终态后归还预约应无效");
    }

    #[test]
    fn finish_is_first_writer_wins() {
        let group = SubAgentGroup::new();
        let (_c, _rx, _k) = group.register("b2".into(), "x".into(), TurnCancel::new());
        assert!(group.finish("b2", SubAgentStatus::Completed, Some("第一份".into())));
        assert!(
            !group.finish("b2", SubAgentStatus::Timeout, Some("第二份".into())),
            "已落定的子不该被改判"
        );
        let st = group.state("b2").unwrap();
        assert_eq!(st.status, SubAgentStatus::Completed);
        assert_eq!(st.report.as_deref(), Some("第一份"));
    }

    #[test]
    fn kill_only_targets_running_children() {
        let group = SubAgentGroup::new();
        let (_c, _rx, kill) = group.register("c3".into(), "x".into(), TurnCancel::new());
        assert!(!group.kill("nope"), "不存在的 id 应返回 false");
        assert!(group.kill("c3"));
        assert_eq!(group.state("c3").unwrap().status, SubAgentStatus::Cancelled);
        assert!(kill.is_cancelled(), "kill 必须触发子的终止令牌，驱动协程靠它收手");
        assert!(!group.kill("c3"), "重复 kill 不生效");
    }

    #[test]
    fn running_ids_and_list_order_put_active_first() {
        let group = SubAgentGroup::new();
        for id in ["r1", "r2", "r3"] {
            let (_c, _rx, _k) = group.register(id.into(), id.into(), TurnCancel::new());
        }
        group.finish("r2", SubAgentStatus::Completed, Some("done".into()));
        let mut running = group.running_ids();
        running.sort();
        assert_eq!(running, vec!["r1", "r3"]);
        let listed = group.list();
        assert_eq!(listed.len(), 3);
        assert!(
            !listed[0].0.status.is_terminal() && !listed[1].0.status.is_terminal(),
            "在途的应排在前面"
        );
        assert!(listed[2].0.status.is_terminal());
    }

    #[test]
    fn prune_drops_finished_but_never_running() {
        let group = SubAgentGroup::new();
        for i in 0..(MAX_TRACKED_CHILDREN + 5) {
            let id = format!("id{}", i);
            let (_c, _rx, _k) = group.register(id.clone(), id.clone(), TurnCancel::new());
            if i % 2 == 0 {
                group.finish(&id, SubAgentStatus::Completed, Some("r".into()));
            }
        }
        let all = group.list();
        assert!(
            all.len() <= MAX_TRACKED_CHILDREN,
            "总数应被压到上限内，实际 {}",
            all.len()
        );
        // 在途的必须留着——它们的 kill/wait 句柄不能被回收掉。
        let running = group.running_ids();
        assert!(
            running.len() >= 10,
            "在途记录不该被淘汰，实际剩 {}",
            running.len()
        );
        for id in &running {
            assert!(group.state(id).is_some(), "在途子 {} 被淘汰了", id);
        }
    }

    #[tokio::test]
    async fn quota_exhaustion_errors_instead_of_queueing() {
        // 排队会让父以为派发成功了、而子根本没起来（RFC §5.6）。
        let (_server, client) = mock_llm(text_sse("占位")).await;
        let (tx, _rx) = mpsc::unbounded_channel();
        let recorder = Arc::new(Recorder { tx });
        let sc = subagent_context(
            client,
            parent_registry(&[("read", false)]),
            recorder as Arc<dyn Frontend>,
            true,
            1,
        );
        let ctx = tool_context(Some(sc.clone()));

        let first = SubAgentTool
            .execute(json!({"task": "第一件事"}), &ctx)
            .await
            .unwrap();
        assert!(first.is_pending, "派发应返回 pending 占位");

        let second = SubAgentTool
            .execute(json!({"task": "第二件事"}), &ctx)
            .await
            .unwrap();
        assert!(second.is_error, "超配额应报错，不是排队");
        assert!(second.content.contains("limit"), "文案要点名上限：{}", second.content);
        ctx.cancel_token.cancel();
    }

    #[tokio::test]
    async fn tools_report_unavailable_without_context_handle() {
        // 宿主没接 with_subagent 时不能静默假成功。
        let ctx = tool_context(None);
        for tool in [
            &SubAgentTool as &dyn Tool,
            &SubAgentStatusTool,
            &SubAgentWaitTool,
            &SubAgentKillTool,
        ] {
            let r = tool.execute(json!({"task": "x", "all": true}), &ctx).await.unwrap();
            assert!(r.is_error, "{} 应报错", tool.name());
            assert!(
                r.content.contains("enabled"),
                "{} 的报错要指向开关：{}",
                tool.name(),
                r.content
            );
        }
    }

    // ---- 报告与文本处理 ------------------------------------------------------

    #[test]
    fn floor_char_boundary_never_splits_a_multibyte_char() {
        let s = "中文报告abc";
        for i in 0..=s.len() {
            let cut = floor_char_boundary(s, i);
            assert!(s.is_char_boundary(cut), "切点 {} 不在字符边界", cut);
            assert!(cut <= i);
        }
        assert_eq!(floor_char_boundary(s, 999), s.len());
    }

    #[test]
    fn touched_paths_come_only_from_known_argument_keys() {
        // 只认明确的路径键，不猜 bash 命令串（猜错会让主智能体误以为安全）。
        assert_eq!(
            extract_touched_paths("write", r#"{"file_path":"a.rs","content":"x"}"#),
            vec!["a.rs".to_string()]
        );
        assert_eq!(
            extract_touched_paths("edit", r#"{"path":"b.rs","old_string":"1","new_string":"2"}"#),
            vec!["b.rs".to_string()]
        );
        assert_eq!(
            extract_touched_paths("grep", r#"{"pattern":"x","path":"crates"}"#),
            vec!["crates".to_string()]
        );
        // bash 的命令串**不**解析
        assert!(extract_touched_paths("bash", r#"{"command":"echo hi > a.rs"}"#).is_empty());
        // 坏 JSON / 缺键 不 panic
        assert!(extract_touched_paths("write", "not json").is_empty());
        assert!(extract_touched_paths("read", "{}").is_empty());
    }

    #[test]
    fn oversized_report_keeps_structure_and_drops_body() {
        let tools = parent_registry(&[("read", false)]);
        let group = Arc::new(SubAgentGroup::new());
        let (tx, _rx) = mpsc::unbounded_channel();
        let recorder = Arc::new(Recorder { tx });
        let mut sc = SubAgentContext::new(
            // 报告构造不碰网络，给个指不到哪的 client 即可。
            Arc::new(LlmClient::from_resolved(ResolvedModel {
                profile_name: "t".into(),
                model_id: "m".into(),
                base_url: "http://127.0.0.1:1/v1".into(),
                api_key: "k".into(),
                max_tokens: None,
                temperature: None,
                context_window: Some(65536),
                supports_images: false,
                supports_tools: true,
                thinking: robit_ai::ThinkingMode::Auto,
            })),
            tools,
            Arc::new(SkillRegistry::new(vec![], &[])),
            recorder as Arc<dyn Frontend>,
            PathBuf::from("."),
            PathBuf::from("."),
            None,
            Some(65536),
            true,
            Some(MAX_PARALLEL_SUBAGENTS),
            None,
        );
        sc.group = Arc::clone(&group);

        let id = "trunc1";
        let frontend = SubAgentFrontend::new(&sc, "tc".into(), id.into(), "长报告".into());
        let (_c, _rx, _k) = group.register(id.into(), "长报告".into(), TurnCancel::new());
        // 攒够已触碰清单，再喂一份远超上限的正文。
        let many: Vec<String> = (0..40).map(|i| format!("crates/robit-agent/src/f{}.rs", i)).collect();
        group.note_tool_call(id, "write", &many);
        let body = "很长的中文结论。".repeat(4000);
        let report = frontend.build_report(&body, SubAgentStatus::Completed);

        assert!(report.len() <= MAX_REPORT_BYTES, "报告应自截到上限内");
        assert!(report.starts_with("[Subagent trunc1 · 长报告 · completed"), "状态行要在最前");
        assert!(report.contains("touched"), "尾部结构不能被砍掉");
        assert!(report.contains("f39.rs") || report.contains("more"), "清单要留下或被如实折叠");
    }

    // ---- 端到端：子跑一整轮 -------------------------------------------------

    /// RFC §10 用例 4 的核心钉子：子跑完一整轮，父的通道上**只**该出现
    /// `SubagentUpdate`；子的 `TextDelta` 与 `TurnComplete` 一条都不许漏进来。
    /// 漏了就会被 GUI 当父正文拼接、并把父会话状态打成 ready（RFC C1）。
    #[tokio::test]
    async fn child_stream_never_leaks_into_parent_channel() {
        let (server, client) = mock_llm(text_sse("结论在 agent.rs:771")).await;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let recorder = Arc::new(Recorder { tx });
        let sc = subagent_context(
            Arc::clone(&client),
            parent_registry(&[("read", false)]),
            Arc::clone(&recorder) as Arc<dyn Frontend>,
            true,
            MAX_PARALLEL_SUBAGENTS,
        );

        let (id, result) = drive_child(&sc, "查取消检查点").await;

        assert!(!result.is_error, "子应正常收口：{}", result.content);
        assert!(
            result.content.contains("结论在 agent.rs:771"),
            "报告要含子的正文：{}",
            result.content
        );
        assert!(
            result.content.contains(&format!("[Subagent {}", id)),
            "报告要带归属头"
        );

        // 把记录器里的事件读干净。
        let mut saw_update = false;
        let mut leaked: Vec<&'static str> = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            match ev {
                AgentEvent::SubagentUpdate { .. } => saw_update = true,
                AgentEvent::TextDelta(_) => leaked.push("TextDelta"),
                AgentEvent::TurnComplete => leaked.push("TurnComplete"),
                AgentEvent::ThinkingDelta(_) => leaked.push("ThinkingDelta"),
                AgentEvent::ToolCallRequested { .. } => leaked.push("ToolCallRequested"),
                AgentEvent::ToolCallResult { .. } => leaked.push("ToolCallResult"),
                AgentEvent::Error(_) => leaked.push("Error"),
                AgentEvent::AsyncToolCompleted { .. } => leaked.push("AsyncToolCompleted"),
                AgentEvent::SkillTriggered { .. } => leaked.push("SkillTriggered"),
                AgentEvent::ScheduledTaskFired { .. } => leaked.push("ScheduledTaskFired"),
                AgentEvent::ContextInfo { .. } => leaked.push("ContextInfo"),
            }
        }
        assert!(saw_update, "父侧至少该收到里程碑事件");
        assert!(
            leaked.is_empty(),
            "子事件泄漏进父通道：{:?}（会污染父正文/会话状态，RFC C1）",
            leaked
        );

        drop(server);
    }

    /// RFC §10 用例 5 的另一半：`subagent_wait` 已预约时，后台路径降级成短占位，
    /// 同一份全文不会进历史两次。
    #[tokio::test]
    async fn claimed_report_is_delivered_as_a_short_placeholder() {
        let (server, client) = mock_llm(text_sse("这份报告很长很长")).await;
        let (tx, _rx) = mpsc::unbounded_channel();
        let recorder = Arc::new(Recorder { tx });
        let sc = subagent_context(
            client,
            parent_registry(&[("read", false)]),
            Arc::clone(&recorder) as Arc<dyn Frontend>,
            true,
            MAX_PARALLEL_SUBAGENTS,
        );

        // 先预约（模拟 wait 已进入等待）。
        let id = SubAgentGroup::new_id();
        let frontend = SubAgentFrontend::new(&sc, "tc_parent".into(), id.clone(), "预约".into());
        let child = build_child(
            &sc,
            sc.parent_tools.mirror_excluding(SUBAGENT_EXCLUDED_TOOLS),
            Arc::clone(&frontend),
        );
        let turn_cancel = child.turn_cancel();
        let (claimed, rx, kill) = sc
            .group
            .register(id.clone(), "预约".into(), turn_cancel.clone());
        assert!(claimed.swap(true, Ordering::AcqRel) == false);
        let _ = claimed; // 真正的标志由 group 持有，这里只用它确认预约成功
        let permit = sc.group.try_reserve().expect("permit");
        let result = run_child(
            child,
            turn_cancel,
            frontend,
            Arc::clone(&sc.group),
            id.clone(),
            Arc::new(AtomicBool::new(true)), // 已交付
            rx,
            kill,
            "任务".into(),
            permit,
            FinalizeOnDrop::new(&sc.group, &id),
            sc.timeout,
        )
        .await;

        assert!(!result.is_error);
        assert!(
            result.content.contains("already delivered by subagent_wait"),
            "占位文案要点明去重：{}",
            result.content
        );
        assert!(
            !result.content.contains("这份报告很长很长"),
            "全文不该再出现在后台通知里"
        );
        drop(server);
    }

    /// RFC §10 用例 6：`subagent_kill` 之后终局是 cancelled，并带着已获得的部分。
    #[tokio::test]
    async fn kill_short_circuits_the_child_and_reports_partial() {
        // 一段慢流：先给半句，再长时间静默 ⇒ 驱动协程应被 kill 打断而不是等满超时。
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(concat!(
                        "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"已获得的一半结论\"},\"finish_reason\":null}]}\n\n",
                    )),
            )
            .mount(&server)
            .await;
        let client = Arc::new(LlmClient::from_resolved(ResolvedModel {
            profile_name: "test".into(),
            model_id: "test-model".into(),
            base_url: server.uri(),
            api_key: "sk-test".into(),
            max_tokens: None,
            temperature: None,
            context_window: Some(65536),
            supports_images: false,
            supports_tools: true,
            thinking: robit_ai::ThinkingMode::Auto,
        }));

        let (tx, _rx) = mpsc::unbounded_channel();
        let recorder = Arc::new(Recorder { tx });
        let sc = subagent_context(
            client,
            parent_registry(&[("read", false)]),
            Arc::clone(&recorder) as Arc<dyn Frontend>,
            true,
            MAX_PARALLEL_SUBAGENTS,
        );

        let id = SubAgentGroup::new_id();
        let frontend = SubAgentFrontend::new(&sc, "tc_parent".into(), id.clone(), "慢子".into());
        let child = build_child(
            &sc,
            sc.parent_tools.mirror_excluding(SUBAGENT_EXCLUDED_TOOLS),
            Arc::clone(&frontend),
        );
        let turn_cancel = child.turn_cancel();
        let (claimed, rx, kill) = sc
            .group
            .register(id.clone(), "慢子".into(), turn_cancel.clone());
        let permit = sc.group.try_reserve().expect("permit");
        let group = Arc::clone(&sc.group);
        let kill_id = id.clone();

        let driver = tokio::spawn(async move {
            let guard = FinalizeOnDrop::new(&group, &kill_id);
            run_child(
                child,
                turn_cancel,
                frontend,
                group,
                kill_id,
                claimed,
                rx,
                kill,
                "跑一个不会结束的任务".into(),
                permit,
                guard,
                sc.timeout,
            )
            .await
        });

        // 等子真的开跑（收到第一步事件），再下刀。
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while tokio::time::Instant::now() < deadline {
            if !sc.group.running_ids().is_empty() && sc.group.state(&id).is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(sc.group.kill(&id), "kill 应命中在途子");

        let result = tokio::time::timeout(Duration::from_secs(20), driver)
            .await
            .expect("驱动协程应在 kill 后收手，而不是拖到超时")
            .expect("driver task panicked");

        assert!(result.is_error, "终止应报成 error，让父明确知道没跑完");
        assert!(
            result.content.contains("was terminated by the main agent"),
            "文案要写明终止：{}",
            result.content
        );
        assert_eq!(
            sc.group.state(&id).map(|s| s.status),
            Some(SubAgentStatus::Cancelled)
        );
    }

    /// **全链路**：真实父 Agent → `subagent` 工具 → `async_runner.submit` → 子跑完 →
    /// `handle_async_done` 在回合边界回灌并唤醒父。
    ///
    /// 存在的理由：其余用例都直接调 `SubAgentTool::execute`（手工 ToolContext）或
    /// `run_child`，**没有一条走过 `pending` 登记与完成回灌那段真路径**——而"父已判取消、
    /// 子还在后台写文件"这个最阴的失败模式正发生在那一段（§10-7 标注过的缺口）。
    /// 父与子各指一个 mock server，所以两边的回应互不干扰。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn dispatch_through_a_real_parent_agent_delivers_the_report() {
        use std::sync::atomic::Ordering;

        // 子：一次文本回应即收口。
        let (_child_server, child_client) = mock_llm(text_sse("子结论在 agent.rs:771")).await;

        // 父：第 1 次要求调 subagent，第 2 次（被完成通知唤醒）给最终回答。
        let parent_server = MockServer::start().await;
        let calls = Arc::new(AtomicU64::new(0));
        let calls_for_mock = Arc::clone(&calls);
        let tool_call_sse = concat!(
            "data: {\"id\":\"p1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_sub_1\",\"type\":\"function\",\"function\":{\"name\":\"subagent\",\"arguments\":\"{\\\"task\\\":\\\"查取消检查点在哪\\\",\\\"label\\\":\\\"定位\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"p1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let final_sse = text_sse("收到，已按子的结论答复用户");
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(move |_: &wiremock::Request| {
                let n = calls_for_mock.fetch_add(1, Ordering::SeqCst);
                let body = if n == 0 { tool_call_sse } else { final_sse.as_str() };
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(body)
            })
            .mount(&parent_server)
            .await;
        let parent_client = Arc::new(LlmClient::from_resolved(ResolvedModel {
            profile_name: "test".into(),
            model_id: "test-model".into(),
            base_url: parent_server.uri(),
            api_key: "sk-test".into(),
            max_tokens: None,
            temperature: None,
            context_window: Some(65536),
            supports_images: false,
            supports_tools: true,
            thinking: robit_ai::ThinkingMode::Auto,
        }));

        let mut parent_tools = ToolRegistry::new();
        parent_tools.register(SubAgentTool);
        parent_tools.register(SubAgentStatusTool);
        parent_tools.register(SubAgentWaitTool);
        parent_tools.register(SubAgentKillTool);
        let tools = Arc::new(parent_tools);

        let (tx, mut rx) = mpsc::unbounded_channel();
        let recorder = Arc::new(Recorder { tx });
        let sc = SubAgentContext::new(
            // 子刻意用另一个 client，好让两边的 mock 互不干扰；生产上是同一个 Arc。
            child_client,
            Arc::clone(&tools),
            Arc::new(SkillRegistry::new(vec![], &[])),
            Arc::clone(&recorder) as Arc<dyn Frontend>,
            PathBuf::from("."),
            PathBuf::from("."),
            None,
            Some(65536),
            true,
            Some(MAX_PARALLEL_SUBAGENTS),
            None,
        );

        let (msg_tx, msg_rx) = mpsc::channel::<FrontendMessage>(8);
        let agent = Agent::new(
            parent_client,
            Arc::clone(&tools),
            Arc::new(SkillRegistry::new(vec![], &[])),
            Arc::clone(&recorder) as Arc<dyn Frontend>,
            None,
            Some(65536),
            PathBuf::from("."),
            true,
            HashMap::new(),
            MemorySettings {
                mode: MemoryMode::Off,
                dir: PathBuf::from("."),
            },
            None,
        )
        .with_subagent(sc);
        let handle = tokio::spawn(async move { agent.run(msg_rx).await });

        msg_tx
            .send(FrontendMessage::UserInput {
                text: "帮我定位取消检查点".into(),
                attachments: Vec::new(),
            })
            .await
            .unwrap();

        // 观察整条链：pending 占位 → 子完成 → AsyncToolCompleted → 父被唤醒再答一次。
        let mut saw_pending_placeholder = false;
        let mut saw_async_completed = false;
        let mut completed_content = String::new();
        let mut parent_answered = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(40);
        while tokio::time::Instant::now() < deadline {
            let ev = tokio::time::timeout(Duration::from_secs(30), rx.recv()).await;
            match ev {
                Ok(Some(AgentEvent::ToolCallResult { result, .. })) => {
                    if result.is_pending && result.content.contains("Subagent") {
                        saw_pending_placeholder = true;
                    }
                }
                Ok(Some(AgentEvent::AsyncToolCompleted { result, .. })) => {
                    saw_async_completed = true;
                    completed_content = result.content.clone();
                }
                Ok(Some(AgentEvent::TextDelta(t))) => {
                    if t.contains("已按子的结论答复") {
                        parent_answered = true;
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
            if saw_pending_placeholder && saw_async_completed && parent_answered {
                break;
            }
        }

        assert!(
            saw_pending_placeholder,
            "派发必须以 pending 占位返回，父才不会被按在原地（D1）"
        );
        assert!(
            saw_async_completed,
            "子的终局必须经 handle_async_done 回灌（走的是既有异步通路，非新机制）"
        );
        assert!(
            completed_content.contains("子结论在 agent.rs:771"),
            "回灌的要是子的报告全文，实际：{}",
            completed_content
        );
        assert!(parent_answered, "回灌后父应被唤醒并继续回答");
        assert!(
            calls.load(Ordering::SeqCst) >= 2,
            "父应被唤醒发起第 2 次调用，实际 {}",
            calls.load(Ordering::SeqCst)
        );

        drop(msg_tx);
        let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
    }

    /// §10-7：**经 `async_runner` 的取消路径**（不是直接调 `run_child`）。
    ///
    /// `AsyncTaskRunner::submit` 在取消时是 `biased; select!` 直接 **drop 掉 work
    /// future**（`async_runner.rs`:97-99），并自己合成一条 "已取消" 的结果送回。也就是说
    /// `run_child` 的最后一段收尾代码**根本不会执行**——如果终态只在收尾里落定，子就会
    /// 永远停在 Running：不泄漏额度（permit 随 future drop 自动归还），但 `subagent_status`
    /// 会撒谎，且没人保证那个子 Agent 真被拆掉。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cancel_via_async_runner_does_not_leave_a_phantom_running_child() {
        // 一段**真的拖住**的流：30s 才回首字节（远晚于本用例的取消），所以取消一定发生在
        // `run_child` 内部而不是"子已经自己失败收尾"之后。
        // （第一版这里用空 body，子瞬间报错走完正常路径，测试只在单跑时偶然为绿——
        // 全量并行时稳定翻车。留这句注释是为了别改回去。）
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_delay(Duration::from_secs(30)),
            )
            .mount(&server)
            .await;
        let client = Arc::new(LlmClient::from_resolved(ResolvedModel {
            profile_name: "test".into(),
            model_id: "test-model".into(),
            base_url: server.uri(),
            api_key: "sk-test".into(),
            max_tokens: None,
            temperature: None,
            context_window: Some(65536),
            supports_images: false,
            supports_tools: true,
            thinking: robit_ai::ThinkingMode::Auto,
        }));

        let (tx, _rx) = mpsc::unbounded_channel();
        let recorder = Arc::new(Recorder { tx });
        let sc = subagent_context(
            client,
            parent_registry(&[("read", false)]),
            recorder as Arc<dyn Frontend>,
            true,
            MAX_PARALLEL_SUBAGENTS,
        );

        let (done_tx, done_rx) = mpsc::channel::<crate::tool::async_runner::AsyncTaskDone>(4);
        let cancel = CancellationToken::new();
        let mut ctx = tool_context(Some(sc.clone()));
        ctx.async_runner = crate::tool::async_runner::AsyncTaskRunner::new(done_tx);
        ctx.cancel_token = cancel.clone();

        let dispatched = SubAgentTool
            .execute(json!({"task": "跑一个不会结束的调研"}), &ctx)
            .await
            .unwrap();
        assert!(dispatched.is_pending);
        let group = Arc::clone(&sc.group);
        let child_id = group.running_ids().pop().expect("应有一个在途子");
        assert_eq!(
            group.state(&child_id).unwrap().status,
            SubAgentStatus::Running
        );

        // 取消：work future 会被直接 drop。
        cancel.cancel();
        let done = tokio::time::timeout(Duration::from_secs(20), {
            let mut done_rx = done_rx;
            async move { done_rx.recv().await }
        })
        .await
        .expect("应收到取消结果")
        .expect("done 通道不应提前关闭");
        assert!(done.cancelled, "标记应为已取消");

        // 关键断言：状态不能停在 Running（否则 status 在撒谎），额度必须归还。
        let settled = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(st) = group.state(&child_id) {
                    if st.status.is_terminal() {
                        return st.status;
                    }
                } else {
                    return SubAgentStatus::Cancelled; // 记录被淘汰也视为已收口
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or(SubAgentStatus::Running);
        assert!(
            settled.is_terminal(),
            "取消后子的状态必须落定，实际仍是 {:?}：subagent_status 会对主智能体撒谎",
            settled
        );

        // 配额随 future drop 归还：还能再派发一次（上限就是 1 个容量的话）。
        let tight = {
            let mut sc2 = sc.clone();
            sc2.group = Arc::new(SubAgentGroup::with_capacity(Some(1)));
            sc2
        };
        let mut ctx2 = tool_context(Some(tight.clone()));
        ctx2.async_runner = ctx.async_runner.clone();
        let again = SubAgentTool
            .execute(json!({"task": "第二个"}), &ctx2)
            .await
            .unwrap();
        assert!(
            again.is_pending,
            "上一个子被取消后应把额度还回来，实际：{}",
            again.content
        );
        ctx2.cancel_token.cancel();
    }

    /// `max_parallel` 的三条收口规则，逐条钉住（配置项没有这些断言，就等于把
    /// "缺省 4 / 0 当未配置 / 超界钳到 16"写在了注释里而非代码里）。
    #[test]
    fn capacity_applies_default_zero_as_unset_and_ceiling() {
        assert_eq!(
            SubAgentGroup::with_capacity(None).capacity(),
            MAX_PARALLEL_SUBAGENTS,
            "未配置应落到缺省 4"
        );
        assert_eq!(
            SubAgentGroup::with_capacity(Some(0)).capacity(),
            MAX_PARALLEL_SUBAGENTS,
            "0 视为未配置：0 等于注册了四个工具却一个都不能用，几乎肯定是笔误；\
             真要停用该用 enabled = false"
        );
        assert_eq!(SubAgentGroup::with_capacity(Some(2)).capacity(), 2);
        assert_eq!(
            SubAgentGroup::with_capacity(Some(MAX_PARALLEL_CEILING)).capacity(),
            MAX_PARALLEL_CEILING,
            "正好等于上限不该被误钳"
        );
        assert_eq!(
            SubAgentGroup::with_capacity(Some(MAX_PARALLEL_CEILING + 100)).capacity(),
            MAX_PARALLEL_CEILING,
            "超上限必须钳住：done_tx 容量 32，放行超配会得到一个静默丢结果的配置"
        );
    }

    /// 拒绝文案与状态表要读**生效值**。否则配置改成 2 之后，模型收到的仍是
    /// "已达上限（4）"——把一个可复现的拒绝说成假的，主智能体会照着错的信息去决策。
    #[tokio::test]
    async fn rejection_and_status_report_the_effective_capacity_not_the_default() {
        let (_server, client) = mock_llm(text_sse("占位")).await;
        let (tx, _rx) = mpsc::unbounded_channel();
        let recorder = Arc::new(Recorder { tx });
        // 刻意配成 2（既不是缺省 4，也不触发钳位）。
        let sc = subagent_context(
            client,
            parent_registry(&[("read", false)]),
            recorder as Arc<dyn Frontend>,
            true,
            2,
        );
        let ctx = tool_context(Some(sc.clone()));

        assert!(
            SubAgentTool
                .execute(json!({"task": "第一件"}), &ctx)
                .await
                .unwrap()
                .is_pending
        );
        assert!(
            SubAgentTool
                .execute(json!({"task": "第二件"}), &ctx)
                .await
                .unwrap()
                .is_pending
        );
        let third = SubAgentTool
            .execute(json!({"task": "第三件"}), &ctx)
            .await
            .unwrap();
        assert!(third.is_error, "第 3 个应被拒（上限 2）");
        assert!(
            third.content.contains("limit (2)"),
            "拒绝文案要报生效值 2，不是缺省 4：{}",
            third.content
        );
        assert!(!third.content.contains("(4)"), "不该出现缺省值：{}", third.content);

        let status = SubAgentStatusTool
            .execute(json!({}), &ctx)
            .await
            .unwrap();
        assert!(
            status.content.contains("concurrency limit 2"),
            "状态表同样报生效值：{}",
            status.content
        );
        ctx.cancel_token.cancel();
    }

    /// `resolve_timeout` 的三条规则。**`0` 的语义与 `max_parallel` 的 `0` 相反**
    /// （这里 0 = 不限，那里 0 = 未配置），是跟随仓库其它限制类键的既有口径，
    /// 所以必须有用例钉住，否则迟早有人"顺手统一"掉。
    #[test]
    fn resolve_timeout_maps_unset_zero_and_explicit() {
        assert_eq!(
            resolve_timeout(None),
            Some(Duration::from_secs(SUBAGENT_TIMEOUT_SECS)),
            "未配置 → 缺省 900s"
        );
        assert_eq!(resolve_timeout(Some(0)), None, "0 = 不限时，不是未配置");
        assert_eq!(resolve_timeout(Some(3)), Some(Duration::from_secs(3)));
    }

    /// RFC §10-10：**超时路径**。这条在 `SUBAGENT_TIMEOUT` 还是编译期常量时**无法测**
    /// （900 秒的等待没法进单测），当时被记在"仍未覆盖"清单里；把超时做成配置项顺带
    /// 把这条缺口补上了——这正是那次配置化的额外收益，不只是多一个旋钮。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn timeout_terminates_the_child_and_reports_it() {
        // 子卡在首字节上 30 秒，远超我们配的 1 秒超时。
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_delay(Duration::from_secs(30)),
            )
            .mount(&server)
            .await;
        let client = Arc::new(LlmClient::from_resolved(ResolvedModel {
            profile_name: "test".into(),
            model_id: "test-model".into(),
            base_url: server.uri(),
            api_key: "sk-test".into(),
            max_tokens: None,
            temperature: None,
            context_window: Some(65536),
            supports_images: false,
            supports_tools: true,
            thinking: robit_ai::ThinkingMode::Auto,
        }));

        let (tx, _rx) = mpsc::unbounded_channel();
        let recorder = Arc::new(Recorder { tx });
        let mut sc = subagent_context(
            client,
            parent_registry(&[("read", false)]),
            recorder as Arc<dyn Frontend>,
            true,
            MAX_PARALLEL_SUBAGENTS,
        );
        // 配置化之后超时可注入：1 秒。
        sc.timeout = Some(Duration::from_secs(1));

        let id = SubAgentGroup::new_id();
        let frontend = SubAgentFrontend::new(&sc, "tc_parent".into(), id.clone(), "慢子".into());
        let child = build_child(
            &sc,
            sc.parent_tools.mirror_excluding(SUBAGENT_EXCLUDED_TOOLS),
            Arc::clone(&frontend),
        );
        let turn_cancel = child.turn_cancel();
        let (claimed, rx, kill) = sc
            .group
            .register(id.clone(), "慢子".into(), turn_cancel.clone());
        let permit = sc.group.try_reserve().expect("permit");
        let started = tokio::time::Instant::now();
        let result = run_child(
            child,
            turn_cancel,
            frontend,
            Arc::clone(&sc.group),
            id.clone(),
            claimed,
            rx,
            kill,
            "跑不完的任务".into(),
            permit,
            FinalizeOnDrop::new(&sc.group, &id),
            sc.timeout,
        )
        .await;
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_secs(20),
            "应在 1 秒超时附近收手，实际用了 {:?}",
            elapsed
        );
        assert!(result.is_error, "超时应报成 error，让父知道没跑完");
        assert!(
            result.content.contains("timed out"),
            "报告要点名超时：{}",
            result.content
        );
        assert_eq!(
            sc.group.state(&id).map(|s| s.status),
            Some(SubAgentStatus::Timeout)
        );
    }

    /// RFC §10-8 / C6：`/stop` 必须掐得断**正阻塞在 `subagent_wait` 里**的父回合。
    ///
    /// 这条是 §12-3 那句"`/stop` 能生效（靠 C6 的 `turn_token`），其余不能"的凭据——
    /// 写得出那句话不等于做得到。机制上：父在跑工具期间 `run()` 的顶层 select **不读**
    /// `message_rx`（C4），`/stop` 转成的取消信号根本走不到工具内部，等待循环里唯一的
    /// 逃生口就是 `ctx.turn_token` 那一支。拔掉它，本用例要一直等到子那 30 秒的响应落地
    /// 才返回，用户看到的症状就是"按了停止，界面还冻着"。
    ///
    /// 与 `agent.rs` 的 `sync_tool_observes_turn_cancellation_mid_batch` **不重复**：
    /// 那条走真父 Agent，用一个自己轮询令牌的替身工具，证明的是**接线**（`turn_token`
    /// 确实是父本轮的快照，不是新建的）；接线对了而 `subagent_wait` 的循环里没接这一支，
    /// 那条照样是绿的。这条测的是这个具体工具的消费面 + 下面那条预约归还。
    ///
    /// 同时钉一条更容易出事的副作用：中断**必须归还预约**。`wait` 是"先占后等"
    /// （见 `claim`），占而不还 = 这个子的报告日后完成时会被当成"已交付"而永久静默
    /// 丢弃。父被打断、子写完的东西却再也不见，两头都不报错，比卡住更难查。
    /// 造一个**必定还在跑**的子：卡在首字节 30 秒，且不受子墙钟约束。
    ///
    /// 两条 `subagent_wait` 路径的用例（§10-8 被 `/stop` 掐断、§10-5 反向的等待超时）
    /// 都需要同一个稳态。30 秒的 mock 延迟 + `sc.timeout = None` 保证子不会自己收场，
    /// 于是任何"提前返回"都只可能来自被测机制本身。
    ///
    /// `MockServer` 必须随返回值一起活着（调用方用 `_server` 接住）：它一被 drop，子会
    /// 立刻拿到连接错误并落终态，稳态就没了——那会让两条用例都退化成"测了个已完成的子"。
    async fn spawn_stalled_child() -> (
        MockServer,
        SubAgentContext,
        String,
        tokio::task::JoinHandle<ToolResult>,
    ) {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_delay(Duration::from_secs(30)),
            )
            .mount(&server)
            .await;
        let client = Arc::new(LlmClient::from_resolved(ResolvedModel {
            profile_name: "test".into(),
            model_id: "test-model".into(),
            base_url: server.uri(),
            api_key: "sk-test".into(),
            max_tokens: None,
            temperature: None,
            context_window: Some(65536),
            supports_images: false,
            supports_tools: true,
            thinking: robit_ai::ThinkingMode::Auto,
        }));

        let (tx, _rx) = mpsc::unbounded_channel();
        let recorder = Arc::new(Recorder { tx });
        let mut sc = subagent_context(
            client,
            parent_registry(&[("read", false)]),
            recorder as Arc<dyn Frontend>,
            true,
            MAX_PARALLEL_SUBAGENTS,
        );
        sc.timeout = None; // 不限时：没有任何东西该替子收场

        let id = SubAgentGroup::new_id();
        let frontend =
            SubAgentFrontend::new(&sc, "tc_parent".into(), id.clone(), "卡住的子".into());
        let child = build_child(
            &sc,
            sc.parent_tools.mirror_excluding(SUBAGENT_EXCLUDED_TOOLS),
            Arc::clone(&frontend),
        );
        let turn_cancel = child.turn_cancel();
        let (claimed, rx, kill) = sc
            .group
            .register(id.clone(), "卡住的子".into(), turn_cancel.clone());
        let permit = sc.group.try_reserve().expect("permit");
        let driver = tokio::spawn(run_child(
            child,
            turn_cancel,
            frontend,
            Arc::clone(&sc.group),
            id.clone(),
            claimed,
            rx,
            kill,
            "跑不完的任务".into(),
            permit,
            FinalizeOnDrop::new(&sc.group, &id),
            sc.timeout,
        ));

        (server, sc, id, driver)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn stop_interrupts_a_blocking_wait_and_returns_the_claim() {
        // 数值间距是刻意的：子还要 30 秒、wait 上限给到 60 秒，断言却要求 3 秒内返回
        // ——所以"很快返回"只可能来自取消，不可能来自超时，也不可能来自子跑完了。
        let (_server, sc, id, driver) = spawn_stalled_child().await;
        let group = Arc::clone(&sc.group);
        let ctx = tool_context(Some(sc));
        let turn = ctx.turn_token.clone();

        let wait = SubAgentWaitTool.execute(
            json!({"subagent_id": id, "timeout_secs": 60}),
            &ctx,
        );
        let canceller = async {
            // 300ms > 轮询周期 100ms：确保 wait 已经**进到循环里**在睡，而不是开局
            // 就揣着一个已取消的令牌——那是另一条路径，测不出"掐断阻塞中的等待"。
            tokio::time::sleep(Duration::from_millis(300)).await;
            turn.cancel();
        };
        let started = tokio::time::Instant::now();
        let (result, ()) = tokio::join!(wait, canceller);
        let elapsed = started.elapsed();
        let result = result.unwrap();

        assert!(
            elapsed < Duration::from_secs(3),
            "/stop 之后 wait 应立刻返回，实际等了 {:?}（子的响应此时还剩约 29 秒）",
            elapsed
        );
        assert!(
            result.is_error,
            "没拿到报告就该报 error，不能把残缺当结论：{}",
            result.content
        );
        assert!(
            result.content.contains("This turn was cancelled"),
            "要说清是取消导致的，而不是含糊的\"等待结束\"：{}",
            result.content
        );
        assert!(
            result.content.contains(&id),
            "要点名还在途的是哪个子：{}",
            result.content
        );
        assert_eq!(
            group.state(&id).map(|s| s.status),
            Some(SubAgentStatus::Running),
            "wait 返回时子必须**还在跑**——否则上面那条 elapsed 断言毫无意义"
        );
        assert!(
            !group.is_claimed(&id),
            "被打断的等待要归还预约，否则这份报告日后会被当成已交付而永久丢弃"
        );

        driver.abort(); // 收场：掐掉那条还要睡 30 秒的后台任务
    }

    /// RFC §10-5 的反向用例：**等待到点**时如实报"还在跑"，并归还预约。
    ///
    /// 这条测试盯的是两件事：① 上限真的生效（1 秒附近返回，不是等子自然结束）；
    /// ② 超时分支也 `release_claim`——与取消分支一样，占而不还 = 报告日后被当成
    /// "已交付"而永久静默丢弃。
    ///
    /// **不断言任何行为指导**：返回值只报事实，"该结束回合、别连着再等"是策略，
    /// 归 `SUBAGENT_PROMPT_SECTION`（RFC §13-21）。上一版把纠正指令写进返回值并为此
    /// 断言，属于分层搞错——策略散进工具文案就会和提示词各说各话、改一处漏一处。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn wait_timeout_reports_still_running_and_returns_the_claim() {
        let (_server, sc, id, driver) = spawn_stalled_child().await;
        let group = Arc::clone(&sc.group);
        let ctx = tool_context(Some(sc));

        let started = tokio::time::Instant::now();
        let result = SubAgentWaitTool
            .execute(json!({"subagent_id": id.clone(), "timeout_secs": 1}), &ctx)
            .await
            .unwrap();
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_secs(10),
            "1 秒上限该在 1 秒附近返回，实际 {:?}",
            elapsed
        );
        assert!(
            result.is_error,
            "没拿到报告就该报 error，不能把残缺当结论：{}",
            result.content
        );
        assert!(
            result.content.contains("Wait ended") && result.content.contains(&id),
            "要说清是等待到点、并点名还在途的子：{}",
            result.content
        );
        assert!(
            result.content.contains("You will be notified when a child finishes"),
            "要带上那条事实（否则模型不知道结果还会来），但不许带行为指令：{}",
            result.content
        );
        assert_eq!(
            group.state(&id).map(|s| s.status),
            Some(SubAgentStatus::Running),
            "返回时子应仍在跑——否则这条测的是完成路径"
        );
        assert!(
            !group.is_claimed(&id),
            "超时返回同样要归还预约，否则这份报告日后会被当成已交付而永久丢弃"
        );

        driver.abort();
    }

    /// `subagent_wait` 面向模型的两处时长文案必须与 `WAIT_DEFAULT_SECS` 一致。
    ///
    /// schema 那处是插值（天然同步）；description 那处是字面量（`-> &str` 插不了值），
    /// 所以要有这条守着。改常量忘改文案 = 用一个假数字指导模型决策，与 RFC §13-15
    /// 那条"配额文案要读生效值"是同一类静默谎言。
    #[test]
    fn wait_wording_states_the_effective_default() {
        let want = WAIT_DEFAULT_SECS.to_string();

        let d = SubAgentWaitTool.description();
        assert!(
            d.contains(&want),
            "description 要写出生效缺省 {} 秒，当前文案里没有它",
            want
        );

        let schema = SubAgentWaitTool.parameters_schema();
        let arg = schema["properties"]["timeout_secs"]["description"]
            .as_str()
            .expect("timeout_secs 应带 description");
        assert!(
            arg.contains(&want),
            "参数说明要写出生效缺省 {} 秒：{}",
            want,
            arg
        );
    }

    /// 父前端的记录替身：同时记录**事件**与**确认请求**，用来钉 §10-11 的冒泡契约。
    ///
    /// 单独一个类型（而不是扩展现有的 `Recorder`）是为了不动那几条已经依赖
    /// `Recorder { tx }` 字面量构造的用例。
    struct SpyFrontend {
        events: Mutex<Vec<&'static str>>,
        confirms: Mutex<Vec<ToolCallInfo>>,
        answer: bool,
    }

    impl SpyFrontend {
        fn new(answer: bool) -> Arc<Self> {
            Arc::new(Self {
                events: Mutex::new(Vec::new()),
                confirms: Mutex::new(Vec::new()),
                answer,
            })
        }
        fn event_tags(&self) -> Vec<&'static str> {
            self.events.lock().unwrap().clone()
        }
        fn confirms(&self) -> Vec<ToolCallInfo> {
            self.confirms.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl Frontend for SpyFrontend {
        async fn on_event(&self, event: AgentEvent) -> Result<()> {
            let tag = match event {
                AgentEvent::TextDelta(_) => "text_delta",
                AgentEvent::ThinkingDelta(_) => "thinking_delta",
                AgentEvent::ToolCallRequested { .. } => "tool_call_requested",
                AgentEvent::ToolCallResult { .. } => "tool_call_result",
                AgentEvent::TurnComplete => "turn_complete",
                AgentEvent::Error(_) => "error",
                AgentEvent::SkillTriggered { .. } => "skill_triggered",
                AgentEvent::AsyncToolCompleted { .. } => "async_tool_completed",
                AgentEvent::ScheduledTaskFired { .. } => "scheduled_task_fired",
                AgentEvent::SubagentUpdate { .. } => "subagent_update",
                AgentEvent::ContextInfo { .. } => "context_info",
            };
            self.events.lock().unwrap().push(tag);
            Ok(())
        }

        async fn request_tool_confirmation(&self, info: &ToolCallInfo) -> Result<bool> {
            self.confirms.lock().unwrap().push(info.clone());
            Ok(self.answer)
        }
    }

    /// 手工模式下子要确认时：必须**恰好一条**冒泡到父前端，且
    /// `origin` 标注来源、**`name` 一个字节都没被改**、`id` 原样透传。
    ///
    /// `name` 不能携带来源这件事是硬约束：GUI 按 `name` 查 registry 决定是否渲染
    /// 按钮（RFC C8），把来源拼进 name 会让确认卡片直接失效——症状比"看不出是谁在问"
    /// 严重得多。所以这条断言是防未来有人"顺手美化文案"。
    #[tokio::test]
    async fn child_confirmation_bubbles_once_tagged_and_with_name_untouched() {
        let (_server, client) = mock_llm(text_sse("x")).await;
        let spy = SpyFrontend::new(false);
        let sc = subagent_context(
            client,
            parent_registry(&[("write", true)]),
            Arc::clone(&spy) as Arc<dyn Frontend>,
            // 手动模式：子必须问到人。
            false,
            MAX_PARALLEL_SUBAGENTS,
        );
        let id = "ab12cd34";
        let frontend = SubAgentFrontend::new(&sc, "tc_parent".into(), id.into(), "改解析器".into());

        let info = ToolCallInfo {
            id: "call_child_write".into(),
            name: "write".into(),
            arguments: r#"{"file_path":"src/p.rs"}"#.into(),
            origin: None,
        };
        let approved = frontend.request_tool_confirmation(&info).await.unwrap();

        assert!(!approved, "父前端答拒绝，子应拿到拒绝");
        let got = spy.confirms();
        assert_eq!(got.len(), 1, "应恰好冒泡一条确认请求");
        assert_eq!(got[0].name, "write", "name 不得携带来源（GUI 按它查 registry）");
        assert_eq!(got[0].id, "call_child_write", "id 必须原样透传，否则回填找不到等待者");
        let origin = got[0]
            .origin
            .clone()
            .expect("冒泡的确认必须带 origin，否则用户分不清是谁在问");
        assert!(
            origin.contains("subagent") && origin.contains(id),
            "origin 要能定位到具体是哪个子：{}",
            origin
        );
    }

    /// 自动批准模式下**一条都不问**：既不冒泡确认，也不把子的 `ToolCallRequested`
    /// 灌进父的会话列表（那会让用户看到一排莫名出现的工具卡片）。
    #[tokio::test]
    async fn auto_approve_child_never_bubbles_confirmation_or_tool_cards() {
        let (_server, client) = mock_llm(text_sse("x")).await;
        let spy = SpyFrontend::new(true);
        let sc = subagent_context(
            client,
            parent_registry(&[("write", true)]),
            Arc::clone(&spy) as Arc<dyn Frontend>,
            true,
            MAX_PARALLEL_SUBAGENTS,
        );
        let frontend = SubAgentFrontend::new(&sc, "tc_parent".into(), "id1".into(), "标签".into());

        frontend
            .on_event(AgentEvent::ToolCallRequested {
                tool_call_id: "c1".into(),
                name: "write".into(),
                arguments: "{}".into(),
            })
            .await
            .unwrap();
        let info = ToolCallInfo {
            id: "c1".into(),
            name: "write".into(),
            arguments: "{}".into(),
            origin: None,
        };
        assert!(
            frontend.request_tool_confirmation(&info).await.unwrap(),
            "继承父的 auto_approve ⇒ 直接批准"
        );

        assert!(spy.confirms().is_empty(), "auto_approve 时不该问任何人");
        let tags = spy.event_tags();
        assert!(
            !tags.contains(&"tool_call_requested"),
            "不该把子的工具卡片灌进父的会话流：{:?}",
            tags
        );
        assert!(
            tags.contains(&"subagent_update"),
            "但仍要有可观测的里程碑：{:?}",
            tags
        );
    }

    /// 手动模式的另一半：**必须**转发子的 `ToolCallRequested`。
    ///
    /// 这不是美化，是功能正确性的前提：`GuiFrontend::request_tool_confirmation` 只往
    /// map 里塞一个 oneshot、自己不发任何事件，React 的 Allow/Deny 按钮条挂在**先到的
    /// 工具卡片**上。少了这条转发，子要求写文件时用户会看到一个永远不出现的弹窗
    /// （而 GUI 的确认已有超时，症状就是"子的写操作被静默拒绝，谁都不知道为什么"）。
    #[tokio::test]
    async fn manual_mode_forwards_child_tool_card_so_confirmation_can_be_answered() {
        let (_server, client) = mock_llm(text_sse("x")).await;
        let spy = SpyFrontend::new(true);
        let sc = subagent_context(
            client,
            parent_registry(&[("write", true)]),
            Arc::clone(&spy) as Arc<dyn Frontend>,
            false,
            MAX_PARALLEL_SUBAGENTS,
        );
        let frontend = SubAgentFrontend::new(&sc, "tc_parent".into(), "id2".into(), "标签".into());

        frontend
            .on_event(AgentEvent::ToolCallRequested {
                tool_call_id: "child_call".into(),
                name: "edit".into(),
                arguments: "{}".into(),
            })
            .await
            .unwrap();

        let tags = spy.event_tags();
        assert!(
            tags.contains(&"tool_call_requested"),
            "手动模式必须转发子的卡片，否则确认无处可点：{:?}",
            tags
        );
        // 转发的是原始 id/name（前端靠 id 回填 oneshot）。
        assert!(
            tags.contains(&"subagent_update"),
            "转发之外仍要有里程碑：{:?}",
            tags
        );
    }

    #[tokio::test]
    async fn status_tool_surfaces_touched_paths_for_conflict_checks() {
        let group = Arc::new(SubAgentGroup::new());
        let (c, _rx, _k) = group.register("d4".into(), "改解析器".into(), TurnCancel::new());
        group.note_tool_call("d4", "write", &["src/parser.rs".into()]);
        group.note_tool_result("d4");
        drop(c);

        let tools = parent_registry(&[("read", false)]);
        let (tx, _rx) = mpsc::unbounded_channel();
        let recorder = Arc::new(Recorder { tx });
        let mut sc = subagent_context(
            Arc::new(LlmClient::from_resolved(ResolvedModel {
                profile_name: "t".into(),
                model_id: "m".into(),
                base_url: "http://127.0.0.1:1/v1".into(),
                api_key: "k".into(),
                max_tokens: None,
                temperature: None,
                context_window: Some(65536),
                supports_images: false,
                supports_tools: true,
                thinking: robit_ai::ThinkingMode::Auto,
            })),
            tools,
            recorder as Arc<dyn Frontend>,
            true,
            MAX_PARALLEL_SUBAGENTS,
        );
        sc.group = Arc::clone(&group);

        let ctx = tool_context(Some(sc.clone()));
        let one = SubAgentStatusTool
            .execute(json!({"subagent_id": "d4"}), &ctx)
            .await
            .unwrap();
        assert!(!one.is_error);
        assert!(one.content.contains("src/parser.rs"), "已触碰要可见：{}", one.content);
        assert!(one.content.contains("running"));

        let all = SubAgentStatusTool
            .execute(json!({}), &ctx)
            .await
            .unwrap();
        assert!(all.content.contains("d4"));

        let missing = SubAgentStatusTool
            .execute(json!({"subagent_id": "nope"}), &ctx)
            .await
            .unwrap();
        assert!(missing.is_error, "查不存在的 id 要明确报错");

        let killed = SubAgentKillTool
            .execute(json!({"all": true}), &ctx)
            .await
            .unwrap();
        assert!(!killed.is_error);
        assert!(killed.content.contains("d4"));
        assert_eq!(group.state("d4").unwrap().status, SubAgentStatus::Cancelled);
    }

    /// M2：开 `dump_transcripts` 后子的过程落成 JSONL，且**行序 = 事件真实顺序**。
    ///
    /// 断言不止"文件存在"：转写唯一的用处是事后解释"子为什么这么答"，一份顺序错乱
    /// （正文全堆在末尾）或漏时间戳的转写会误导读它的人，比没有更坏。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn dump_transcripts_writes_jsonl_in_event_order() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (_server, client) = mock_llm(text_sse("结论在正文里")).await;
        let mut sc = subagent_context(
            client,
            parent_registry(&[("read", false)]),
            Arc::new(NoopFrontend),
            true,
            MAX_PARALLEL_SUBAGENTS,
        );
        sc.dump_transcripts = true;
        sc.working_dir = dir.path().to_path_buf();

        let (id, result) = drive_child(&sc, "转写用例").await;
        assert!(!result.is_error, "子应正常收口：{}", result.content);

        let day = chrono::Local::now().format("%Y%m%d").to_string();
        let path = dir
            .path()
            .join(".robit")
            .join("subagents")
            .join(&day)
            .join(format!("{id}.jsonl"));
        let body = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("应写出转写文件 {path:?}：{e}"));

        let rows: Vec<serde_json::Value> = body
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).expect("每行都必须是合法 JSON"))
            .collect();

        assert_eq!(rows[0]["kind"], "meta", "首行必须是元信息");
        assert_eq!(rows[0]["status"], "completed");
        assert_eq!(rows[0]["subagent_id"], id.as_str());
        assert_eq!(rows[1]["kind"], "dispatch", "第二行是父给的原文");
        assert!(
            rows[1]["task"]
                .as_str()
                .is_some_and(|t| t.contains("调研并给出结论")),
            "转写要能还原子收到的输入：{}",
            rows[1]
        );
        assert!(
            rows.iter().skip(2).any(|r| r["kind"] == "text"),
            "子的正文要落进去，实际：{body}"
        );
        assert!(
            rows.iter().skip(1).all(|r| r["t"].is_string()),
            "除 meta 外每行都要有时间戳——漏贴的记录点从结果上看不出来"
        );
    }

    /// 缺省必须**完全不落盘**。写文件进用户工作区是有副作用的能力，不能默认开：
    /// D4 那次破例只给了 `enabled`，这里走仓库常规的「不配置行为逐字节不变」。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn dump_transcripts_is_off_by_default() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (_server, client) = mock_llm(text_sse("x")).await;
        let mut sc = subagent_context(
            client,
            parent_registry(&[("read", false)]),
            Arc::new(NoopFrontend),
            true,
            MAX_PARALLEL_SUBAGENTS,
        );
        sc.working_dir = dir.path().to_path_buf();
        // 刻意不碰 dump_transcripts，让 new() 的缺省值自己说话。

        let (_id, result) = drive_child(&sc, "缺省用例").await;
        assert!(!result.is_error);
        assert!(
            !dir.path().join(".robit").exists(),
            "未开启时不得在工作区建任何目录"
        );
    }
}
