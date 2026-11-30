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
//! Ctrl+C，进程会在启动瞬间自杀。因此 EOF/读错只停止这条监听、不影响其它来源。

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
    task: tokio::task::JoinHandle<()>,
}

impl ShutdownWatch {
    /// 停止监听（正常退出路径上调用，避免收尾完成后还吊着一个读 stdin 的任务）。
    pub fn abort(&self) {
        self.task.abort();
    }
}

/// 启动终止请求监听。必须在 `#[tokio::main]` 的运行时内调用。
pub fn spawn_shutdown_watch(shutdown: CancellationToken) -> ShutdownWatch {
    let (tx, rx) = watch::channel(0u32);
    // 任务里用 clone，原件留给返回值（宿主还要拿 `shutdown` 去挂自己的等待链）。
    let task_shutdown = shutdown.clone();
    let task_rx = rx.clone();
    let task = tokio::spawn(async move {
        loop {
            wait_one_request().await;
            let count = *task_rx.borrow() + 1;
            let _ = tx.send(count);
            if count == 1 {
                tracing::info!(
                    "Received shutdown request, shutting down gracefully \
                     (再按一次 Ctrl+C 立即退出)"
                );
                task_shutdown.cancel();
            } else {
                // 强制退出：跳过所有析构（含 tracing 的 non-blocking writer 线程，
                // 所以这行可能只到 stderr、不进日志文件）。这是刻意取舍——
                // 走到这里说明优雅路径已经不可信。
                tracing::warn!("Second shutdown request; exiting immediately");
                eprintln!("robit: second shutdown request received, forcing exit");
                std::process::exit(1);
            }
        }
    });
    ShutdownWatch {
        shutdown,
        requests: rx,
        task,
    }
}

/// 等待**一次**终止请求（三来源任一命中即返回）。
async fn wait_one_request() {
    tokio::select! {
        () = wait_ctrl_c_event() => {}
        () = wait_intr_byte() => {}
        () = wait_sigterm() => {}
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

/// 伪终端里被编码成字节的 Ctrl+C。
async fn wait_intr_byte() {
    let stdin = tokio::io::stdin();
    tokio::pin!(stdin);
    scan_for_intr(&mut stdin).await;
}

/// 从任意字节流里等一个中断字节。抽出来是为了能脱离真实 stdin 单测——
/// 这条通道是内嵌终端里 Ctrl+C 唯一走得通的路径，不能只靠人工验证。
async fn scan_for_intr<R>(reader: &mut R)
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;
    let mut buf = [0u8; 64];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) => {
                // stdin 被关闭或已重定向到 NUL：**不是**终止请求（见模块头）。
                std::future::pending::<()>().await;
            }
            Ok(n) => {
                if buf[..n].iter().any(|b| INTR_BYTES.contains(b)) {
                    return;
                }
                // 其它输入对 bot 无意义，忽略并继续等。
            }
            Err(_) => std::future::pending::<()>().await,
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

/// 供不便 spawn 的调用方直接使用：等待第一次终止请求后取消 `token`。
pub async fn cancel_on_shutdown_request(token: CancellationToken) {
    wait_one_request().await;
    token.cancel();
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

    #[tokio::test]
    async fn cancel_on_shutdown_request_is_pending_without_signal() {
        // 没有任何终止来源时，该 future 必须一直挂着（尤其不得因 stdin EOF 而返回）。
        let token = CancellationToken::new();
        let t = token.clone();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(120), cancel_on_shutdown_request(t))
                .await
                .is_err(),
            "无信号时不得自行取消"
        );
        assert!(!token.is_cancelled());
    }

    /// 内嵌终端（ConPTY / xterm.js）里 Ctrl+C 的真实形态：一个 0x03 字节。
    /// 这条正是 robit-qq 退不掉的根因所在，必须有直接覆盖。
    #[tokio::test]
    async fn scan_detects_etx_byte_from_stream() {
        let mut cur = std::io::Cursor::new(vec![0x03u8]);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), scan_for_intr(&mut cur))
                .await
                .is_ok(),
            "0x03 必须被识别为终止请求"
        );
    }

    #[tokio::test]
    async fn scan_detects_sigbreak_byte_and_mixed_input() {
        // Ctrl+\ (0x1c)，以及中断字节混在普通输入里的情况。
        let mut cur = std::io::Cursor::new(vec![b'h', b'i', 0x1c, b'!']);
        assert!(tokio::time::timeout(std::time::Duration::from_millis(200), scan_for_intr(&mut cur))
            .await
            .is_ok());
    }

    /// 关键安全边界：stdin 被重定向到 NUL / EOF 时**绝不能**当成 Ctrl+C。
    /// 否则服务化启动（systemd、CI、`cargo run` 的某些包装）会让 bot 一启动就自杀。
    #[tokio::test]
    async fn scan_does_not_fire_on_eof_or_ordinary_input() {
        // 先喂普通字节（无中断），流随后 EOF：必须永不返回。
        let mut cur = std::io::Cursor::new(vec![b'p', b's', b'1']);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(150), scan_for_intr(&mut cur))
                .await
                .is_err(),
            "普通输入 + EOF 不是终止请求"
        );

        // 空 stdin（立即 EOF）同样不得触发。
        let mut empty = std::io::Cursor::new(Vec::<u8>::new());
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(150), scan_for_intr(&mut empty))
                .await
                .is_err(),
            "EOF 不得被误判为 Ctrl+C"
        );
    }
}
