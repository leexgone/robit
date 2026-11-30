//! 关闭路径探针：验证「优雅收尾跑完后，进程能否真的退出」。
//!
//! 用法：`cargo run -p robit-chatbot --example shutdown_probe`
//!
//! 这个探针存在的理由是复现一个非常隐蔽的挂死：`spawn_shutdown_watch` 若用
//! `tokio::io::stdin()` 读中断字节，那次读会被派到 runtime 的 **blocking 线程池**，
//! 而阻塞在 `ReadFile` 上的线程**无法被 `abort()` 取消**。优雅收尾全部跑完、
//! async main 正常返回之后，`#[tokio::main]` 丢 Runtime 时会按文档
//! 「blocks until all spawned work has been stopped … waits forever」无限等待
//! —— 表现就是日志已经打到最后一行、锁也释放了，进程却不退出。
//!
//! 探针流程：起监听 → 模拟一次终止请求 → 走完优雅收尾 → 返回。
//! 若 stdin 上挂着无法取消的阻塞读，进程会**卡在退出前**；否则立刻退出。
//! 因此把它挂在一个「打开但永不写入」的 stdin 管道上跑，即可判定。
//!
//! 三种模式（`--no-watch` / `--tokio-stdin` / 默认）构成完整对照：
//!
//! | 模式 | 预期 | 含义 |
//! |---|---|---|
//! | 默认（独立 OS 线程） | EXITED | 修复后的正确实现 |
//! | `--no-watch` | EXITED | 对照组：证明挂死确由监听引入 |
//! | `--tokio-stdin` | **HUNG** | 复现旧写法，证明机理 |
//!
//! harness 见同目录 `probe_harness.ps1`（用 .NET Process 持有 stdin 写端不写不关）：
//!
//! ```text
//! cargo build -p robit-chatbot --example shutdown_probe
//! pwsh -NoProfile -File crates/robit-chatbot/examples/probe_harness.ps1
//! pwsh -NoProfile -File crates/robit-chatbot/examples/probe_harness.ps1 -ProbeArgs "--tokio-stdin"
//! ```

use robit_chatbot::shutdown::spawn_shutdown_watch;
use tokio_util::sync::CancellationToken;

#[tokio::main]
async fn main() {
    let no_watch = std::env::args().any(|a| a == "--no-watch");
    let tokio_stdin = std::env::args().any(|a| a == "--tokio-stdin");
    println!("READY");
    let token = CancellationToken::new();

    // 复现旧写法：tokio::io::stdin() 的读进 blocking 池，abort 停不掉它。
    let bad_task = if tokio_stdin {
        Some(tokio::spawn(async {
            use tokio::io::AsyncReadExt;
            let mut stdin = tokio::io::stdin();
            let mut buf = [0u8; 64];
            loop {
                match stdin.read(&mut buf).await {
                    Ok(0) | Err(_) => std::future::pending::<()>().await,
                    Ok(_) => {}
                }
            }
        }))
    } else {
        None
    };

    let watch = if no_watch || tokio_stdin {
        None
    } else {
        Some(spawn_shutdown_watch(token.clone()))
    };

    // 模拟「第一次终止请求」已经发生：直接 cancel，不必真的去读 stdin/等信号。
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    token.cancel();

    // 宿主侧的正常收尾：停监听、做点清理。
    if let Some(w) = watch {
        w.abort();
    }
    if let Some(t) = bad_task {
        // 旧实现正是这么"停"的——abort 对 blocking 池里的阻塞读无效。
        t.abort();
    }
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    println!("GRACEFUL_DONE");
    // async main 返回后 #[tokio::main] 会 drop Runtime —— 挂死就发生在这里。
}
