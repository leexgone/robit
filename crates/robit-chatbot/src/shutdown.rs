//! 跨终端形态的终止请求监听。
//!
//! ## 为什么 `tokio::signal::ctrl_c()` 不够
//!
//! 它依赖 Windows 的 **console control event**（`SetConsoleCtrlHandler`），而这个
//! 机制只在**真实控制台**里存在。在 ConPTY / xterm.js 这类内嵌伪终端里（VS Code
//! 集成终端、各类 GUI 的终端面板），终端模拟器把 Ctrl+C 编码成**字节 `0x03` (ETX)**
//! 写进 pty 输入流——不会产生 control event。
//!
//! 而 bot 的 run 路径**从不读 stdin**（唯一的 stdin 读取在 robit-wechat 的扫码登录
//! 里），于是那个字节进来后无人消费，进程对这次按键一无所知：不退出、也不打日志。
//!
//! 实测案例（2026-11-30）：`cargo run -p robit-qq` 跑在 DSH 内嵌终端里，Ctrl+C 后
//! 进程存活 12 分钟、持有目录锁、日志里**一条 `Received Ctrl+C` 都没有**；而同一个
//! 终端里 TUI 版 `robit` 能正常 Ctrl+C 退出——因为 TUI 从 stdin 读 crossterm 按键
//! 事件（`KeyCode::Char('c') + CONTROL`），走的正是**字节通道**。同一终端、两种
//! 机制、两种结果。
//!
//! ## 本模块的做法
//!
//! 同时监听三个来源，任一命中即视为一次终止请求：
//!
//! | 来源 | 场景 |
//! |---|---|
//! | console control event（`ctrl_c`） | 真实控制台（Windows Terminal、cmd、SSH 交互） |
//! | stdin 字节 `0x03` / `0x1c` | 伪终端（VS Code / GUI 内嵌面板 / tmux 等） |
//! | `SIGTERM`（仅 Unix） | systemd / docker stop / `kill` |
//!
//! **EOF 绝不等于终止请求**：很多启动方式会把 stdin 重定向到 `NUL` / `/dev/null`
//! （服务化、CI、`cargo run` 的某些包装），此时读 stdin 会立刻返回 EOF。若把它当成
//! Ctrl+C，进程会在启动瞬间自杀。因此 EOF/读错只结束扫描、不置位任何信号。
//!
//! ## 字节通道为什么必须用独立 OS 线程
//!
//! 用 `tokio::io::stdin()` 会把读派进 runtime 的 **blocking 线程池**，而阻塞在
//! `ReadFile` 上的线程**无法被 `abort()` 取消**。后果极其隐蔽：优雅收尾全部跑完、
//! 日志打到最后一行、目录锁也释放了，async main 正常返回——然后 `#[tokio::main]`
//! 丢 Runtime 时按文档「blocks until all spawned work has been stopped … waits
//! forever」**无限等待**，进程就是不退。
//!
//! 所以字节扫描跑在 `std::thread` 上：它不是 runtime task，Runtime::drop 不等它，
//! 进程正常返回时由 OS 终止。代价是无法主动停止（会一直持有 stdin 读），故本模块
//! 必须在其它 stdin 消费者之后启动。回归判据见 `examples/shutdown_probe`。

use std::sync::Arc;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// 终端里代表"中断"的字节：`0x03` = ETX（Ctrl+C），`0x1c` = FS（Ctrl+\，即 SIGBREAK）。
const INTR_BYTES: [u8; 2] = [0x03, 0x1c];

/// 监听终止请求，并实现两级语义：
///
/// - **第一次**请求 → `shutdown.cancel()`，宿主走优雅收尾（等在途回合、关连接）。
/// - **第二次**请求 → `std::process::exit(1)` **立即退出**。
///
/// 第二级是必须的：宿主可能正卡在一个不受控的 await 里（未闭合的网络读、外部进程）。
/// 只给"优雅"一条路，就等于在最需要它的时候没有出口——此前 `robit-qq` 的 main.rs
/// 注释写着 "A second Ctrl+C forces an immediate exit"，但那个分支只 `warn!` 了一句
/// 就继续走同一条收尾路径，**全文件没有一处 `process::exit`**，逃生门并不存在。
///
/// 返回 `(CancellationToken, watch::Receiver<u32>)`：token 供宿主挂进自己的等待链，
/// receiver 可用于观测已收到的请求次数（测试与诊断用）。
pub struct ShutdownWatch {
    /// 收到第一次终止请求时被取消。
    pub shutdown: CancellationToken,
    /// 请求计数（1 = 优雅、≥2 = 已触发强退）。
    pub requests: watch::Receiver<u32>,
    /// 最近一次请求的来源（诊断用：分清真实控制台 / 伪终端 / SIGTERM）。
    source: Arc<std::sync::Mutex<Option<ShutdownSource>>>,
    task: tokio::task::JoinHandle<()>,
}

impl ShutdownWatch {
    /// 停止监听（正常退出路径上调用，避免收尾完成后还吊着一个读 stdin 的任务）。
    ///
    /// 注意：这只停 async 侧的等待任务；stdin 字节线程是 detach 的 OS 线程，
    /// 无法主动停止，但它不阻塞进程退出（见 `spawn_shutdown_watch` 文档）。
    pub fn abort(&self) {
        self.task.abort();
    }

    /// 最近一次终止请求的来源；尚未收到任何请求时为 `None`。
    pub fn last_source(&self) -> Option<ShutdownSource> {
        self.source.lock().ok().and_then(|g| *g)
    }
}

/// 启动终止请求监听。必须在 `#[tokio::main]` 的运行时内调用。
///
/// stdin 字节通道跑在**脱离 runtime 的普通 OS 线程**上，而不是
/// `tokio::io::stdin()`。这一点是硬要求，不是风格选择：
///
/// `tokio::io::stdin()` 会把读派到 runtime 的 **blocking 线程池**，而阻塞在
/// `ReadFile` 上的线程**无法被 `JoinHandle::abort()` 取消**。于是优雅收尾全部
/// 跑完、async main 正常返回之后，`#[tokio::main]` 丢 Runtime 时按文档
/// 「blocks until all spawned work has been stopped … waits forever」无限等待
/// ——日志已经打到最后一行、目录锁也释放了，进程却不退出。
/// （实测：`examples/shutdown_probe` A/B 对照，起监听 HUNG、不起监听 352ms EXITED。）
///
/// 普通 `std::thread` 不是 runtime task，Runtime::drop 不会等它；进程正常返回时
/// 由 OS 终止该线程。代价是它无法被主动停止（会一直持有 stdin 读），因此本函数
/// 必须在任何其它 stdin 消费者**之后**调用（robit-wechat 的扫码登录读配对码在前）。
pub fn spawn_shutdown_watch(shutdown: CancellationToken) -> ShutdownWatch {
    let (tx, rx) = watch::channel(0u32);

    // 字节通道：OS 线程 → mpsc（跨线程安全，不依赖 runtime 存活）。
    //
    // 这里**不能用 CancellationToken**：它是电平触发且永不复位的，第一次命中后
    // 会一直 cancelled，于是监听循环的下一轮立刻又命中同一个信号 → 被当成
    // 「第二次请求」直接强退，优雅收尾根本走不到。（实测：往 stdin 写一个 0x03，
    // 旧实现打印 "second shutdown request" 并以 code 1 退出。）
    // mpsc 每个字节事件一条消息，天然一次性语义。
    let (intr_tx, mut intr_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let _stdin_thread = std::thread::Builder::new()
        .name("robit-stdin-intr".into())
        .spawn(move || scan_stdin_for_intr(intr_tx));
    // JoinHandle 刻意丢弃 = detach。留着它也没有意义：阻塞读无法被取消，
    // 而 detach 正是「不阻塞进程退出」的前提。

    // 任务里用 clone，原件留给返回值（宿主还要拿 `shutdown` 去挂自己的等待链）。
    let task_shutdown = shutdown.clone();
    let task_rx = rx.clone();
    let source_slot: Arc<std::sync::Mutex<Option<ShutdownSource>>> =
        Arc::new(std::sync::Mutex::new(None));
    let task_source = Arc::clone(&source_slot);
    let task = tokio::spawn(async move {
        loop {
            let source = wait_one_request(&mut intr_rx).await;
            if let Ok(mut g) = task_source.lock() {
                *g = Some(source);
            }
            let count = *task_rx.borrow() + 1;
            let _ = tx.send(count);
            if count == 1 {
                tracing::info!(
                    "Received shutdown request (source={}), shutting down gracefully \
                     (再按一次 Ctrl+C 立即退出)",
                    source.as_str()
                );
                task_shutdown.cancel();
            } else {
                // 强制退出：跳过所有析构（含 tracing 的 non-blocking writer 线程，
                // 所以这行可能只到 stderr、不进日志文件）。这是刻意取舍——
                // 走到这里说明优雅路径已经不可信。
                tracing::warn!(
                    "Second shutdown request (source={}); exiting immediately",
                    source.as_str()
                );
                eprintln!("robit: second shutdown request received, forcing exit");
                std::process::exit(1);
            }
        }
    });
    ShutdownWatch {
        shutdown,
        requests: rx,
        source: source_slot,
        task,
    }
}

/// 终止请求的来源。**记进日志**是为了让「Ctrl+C 有没有生效」可诊断：
/// 真实控制台走 `ctrl_c_event`，内嵌伪终端走 `stdin_byte`，服务化走 `sigterm`。
/// 用户报「按了没反应」时，看这一项就能立刻分清是通道问题还是别处。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownSource {
    /// 真实控制台的 console control event（Windows）/ SIGINT（Unix）。
    CtrlCEvent,
    /// 伪终端把 Ctrl+C 编码成的字节（ConPTY / xterm.js 等）。
    StdinByte,
    /// Unix SIGTERM（systemd / docker stop / kill）。
    SigTerm,
}

impl ShutdownSource {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::CtrlCEvent => "ctrl_c_event",
            Self::StdinByte => "stdin_byte",
            Self::SigTerm => "sigterm",
        }
    }
}

/// 等待**一次**终止请求，返回命中的来源。
async fn wait_one_request(
    intr_rx: &mut tokio::sync::mpsc::UnboundedReceiver<()>,
) -> ShutdownSource {
    tokio::select! {
        () = wait_ctrl_c_event() => ShutdownSource::CtrlCEvent,
        ev = intr_rx.recv() => {
            match ev {
                Some(()) => ShutdownSource::StdinByte,
                // 扫描线程已结束（EOF/读错）：这条通道作废，让另两条接管。
                None => std::future::pending::<ShutdownSource>().await,
            }
        }
        () = wait_sigterm() => ShutdownSource::SigTerm,
    }
}

/// 真实控制台的 Ctrl+C / Ctrl+Break。
async fn wait_ctrl_c_event() {
    // 注册失败（无控制台等）时永久挂起，让 stdin 字节与 SIGTERM 两条通道接管；
    // 这里刻意不用循环——一次 await 成功即为一次请求。
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// 在**独立 OS 线程**里阻塞读 stdin，检出中断字节即置位 `signal`。
///
/// 绝不能用 `tokio::io::stdin()`：那会把读派进 runtime 的 blocking 池，
/// 阻塞读无法被 abort，Runtime::drop 会无限等待（见 `spawn_shutdown_watch` 文档）。
fn scan_stdin_for_intr(signal: tokio::sync::mpsc::UnboundedSender<()>) {
    let stdin = std::io::stdin();
    let mut lock = stdin.lock();
    scan_for_intr(&mut lock, &signal);
}

/// 从任意字节流里扫中断字节。抽成泛型是为了能脱离真实 stdin 单测——
/// 这条通道是内嵌终端里 Ctrl+C 唯一走得通的路径，不能只靠人工验证。
///
/// 每检出一次中断字节就发一条消息并**继续扫描**（第二次 Ctrl+C 也要能收到）；
/// EOF / 读错 → 直接返回且**不发消息**（stdin 被重定向到 NUL 时立刻 EOF，
/// 误判会让 bot 启动瞬间自杀）。
fn scan_for_intr<R: std::io::Read>(
    reader: &mut R,
    signal: &tokio::sync::mpsc::UnboundedSender<()>,
) {
    let mut buf = [0u8; 64];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => {
                if buf[..n].iter().any(|b| INTR_BYTES.contains(b)) {
                    // 接收端已销毁（进程正在退出）→ 结束扫描。
                    if signal.send(()).is_err() {
                        return;
                    }
                }
                // 其它输入对 bot 无意义，忽略并继续等。
            }
            Err(_) => return,
        }
    }
}

/// Unix 下的 SIGTERM（systemd / docker stop / kill）。非 Unix 时永不触发。
#[cfg(unix)]
async fn wait_sigterm() {
    match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        Ok(mut s) => {
            s.recv().await;
        }
        // 装不上就退回前两条通道。
        Err(_) => std::future::pending::<()>().await,
    }
}

#[cfg(not(unix))]
async fn wait_sigterm() {
    std::future::pending::<()>().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intr_bytes_cover_etx_and_fs_only() {
        assert_eq!(INTR_BYTES, [0x03, 0x1c]);
        // 0x04 (EOT, Ctrl+D) 绝不能被当成中断——它在本仓库里另有语义。
        assert!(!INTR_BYTES.contains(&0x04));
    }

    #[tokio::test]
    async fn watch_starts_uncancelled_and_reports_zero_requests() {
        let token = CancellationToken::new();
        let watch = spawn_shutdown_watch(token.clone());
        // 还没任何输入：token 未取消、计数为 0。
        assert!(!token.is_cancelled());
        assert_eq!(*watch.requests.borrow(), 0);
        watch.abort();
    }

    /// 内嵌终端（ConPTY / xterm.js）里 Ctrl+C 的真实形态：一个 0x03 字节。
    /// 这条正是 robit-qq 退不掉的根因所在，必须有直接覆盖。
    #[test]
    fn scan_detects_etx_byte_from_stream() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut cur = std::io::Cursor::new(vec![0x03u8]);
        scan_for_intr(&mut cur, &tx);
        assert_eq!(rx.try_recv(), Ok(()), "0x03 必须被识别为终止请求");
    }

    #[test]
    fn scan_detects_sigbreak_byte_and_mixed_input() {
        // Ctrl+\ (0x1c)，以及中断字节混在普通输入里的情况。
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut cur = std::io::Cursor::new(vec![b'h', b'i', 0x1c, b'!']);
        scan_for_intr(&mut cur, &tx);
        assert_eq!(rx.try_recv(), Ok(()));
    }

    /// 关键安全边界：stdin 被重定向到 NUL / EOF 时**绝不能**当成 Ctrl+C。
    /// 否则服务化启动（systemd、CI、`cargo run` 的某些包装）会让 bot 一启动就自杀。
    /// 同时这也保证 EOF 时扫描线程**立刻结束**，不会滞留。
    #[test]
    fn scan_does_not_fire_on_eof_or_ordinary_input() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut cur = std::io::Cursor::new(vec![b'p', b's', b'1']);
        scan_for_intr(&mut cur, &tx);
        assert!(rx.try_recv().is_err(), "普通输入 + EOF 不是终止请求");

        let mut empty = std::io::Cursor::new(Vec::<u8>::new());
        scan_for_intr(&mut empty, &tx);
        assert!(rx.try_recv().is_err(), "EOF 不得被误判为 Ctrl+C");
    }

    /// **回归守卫（本条最关键）**：一个中断字节 = 恰好一次请求。
    ///
    /// 曾用 `CancellationToken` 传信号，而它是电平触发且永不复位的：第一次命中后
    /// 一直 cancelled，监听循环下一轮立刻又命中 → 被当成「第二次请求」直接
    /// `process::exit(1)`，**优雅收尾根本走不到**。实测症状：往 stdin 写一个
    /// 0x03，进程打印 "second shutdown request" 并以 code 1 退出。
    /// 真实控制台不受影响（`ctrl_c()` 每轮重建 future、等新事件），所以 PS 里
    /// 测不出来——只有伪终端字节通道会踩到。
    #[tokio::test]
    async fn one_intr_byte_yields_exactly_one_request() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut cur = std::io::Cursor::new(vec![0x03u8]);
        scan_for_intr(&mut cur, &tx);
        drop(tx); // 扫描结束（EOF）

        // 第一次：必须命中字节通道。
        assert_eq!(wait_one_request(&mut rx).await, ShutdownSource::StdinByte);

        // 第二次：同一个字节不得再次触发（否则会被误判为「再按一次」而强退）。
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(120),
                wait_one_request(&mut rx)
            )
            .await
            .is_err(),
            "一个中断字节只能产生一次请求"
        );
    }

    /// 两次独立按键必须产生两次事件（第二次强退依赖它）。
    /// 用逐字节 reader 模拟「分两次 read 到达」——真实按键不可能挤在同一次 read 里。
    #[test]
    fn two_separate_presses_yield_two_events() {
        struct OneByteAtATime {
            data: Vec<u8>,
            pos: usize,
        }
        impl std::io::Read for OneByteAtATime {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.pos >= self.data.len() || buf.is_empty() {
                    return Ok(0);
                }
                buf[0] = self.data[self.pos];
                self.pos += 1;
                Ok(1)
            }
        }

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut cur = OneByteAtATime {
            data: vec![0x03u8, b'x', 0x03u8],
            pos: 0,
        };
        scan_for_intr(&mut cur, &tx);
        assert_eq!(rx.try_recv(), Ok(()), "第一次按键");
        assert_eq!(rx.try_recv(), Ok(()), "第二次按键");
        assert!(rx.try_recv().is_err(), "不得凭空多出第三次");
    }

    /// 回归守卫：字节通道必须跑在**脱离 runtime 的 OS 线程**上。
    ///
    /// 若改回 `tokio::io::stdin()`，读会被派进 runtime 的 blocking 池，阻塞读
    /// 无法被 abort，`Runtime::drop` 会无限等待——表现为「日志打完、锁也放了，
    /// 进程却不退出」。
    ///
    /// 判据：`shutdown_timeout(500ms)` 只有在存在**无法取消的 blocking 工作**时
    /// 才会耗满整个窗口；干净时是毫秒级。留 250ms 余量（约 50×）以免 CI 抖动误报。
    ///
    /// 局限（诚实说明）：若运行环境的 stdin 恰好是 EOF，旧实现的读会立刻返回，
    /// 本测试就抓不到回归——所以它只是尽力守卫。**权威判据是
    /// `examples/shutdown_probe` 的 A/B 对照**（把 stdin 挂在永不写入的管道上）。
    #[test]
    fn watch_does_not_leave_runtime_blocking_work() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let token = CancellationToken::new();
            let watch = spawn_shutdown_watch(token.clone());
            watch.abort();
        });
        let started = std::time::Instant::now();
        rt.shutdown_timeout(std::time::Duration::from_millis(500));
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_millis(250),
            "runtime 关闭耗时 {:?}，疑似残留无法取消的阻塞读\
             （stdin 字节通道必须用独立 OS 线程，不能用 tokio::io::stdin）",
            elapsed
        );
    }
}
