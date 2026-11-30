//! 终止通道诊断探针：在**目标终端**里跑它，按一次 Ctrl+C，看它打印哪条通道命中。
//!
//! ```text
//! cargo run -p robit-chatbot --example intr_probe
//! ```
//!
//! 为什么需要它：真实控制台与内嵌伪终端（VS Code / DSH 终端面板等 ConPTY 宿主）
//! 走的是**两条不同通道**——前者产生 console control event，后者把 Ctrl+C 编码成
//! 字节 `0x03` 写进 stdin。`spawn_shutdown_watch` 两条都监听，但「某个终端到底走
//! 哪条、甚至有没有把按键转发进来」只能实测。
//!
//! 判读：
//! - `SOURCE=ctrl_c_event` → 该终端产生真实控制台事件（PS / Windows Terminal 属此类）
//! - `SOURCE=stdin_byte`   → 该终端是伪终端，走字节通道（内嵌面板的预期结果）
//! - **什么都不打印、进程也不退** → 该终端根本没把 Ctrl+C 转发给进程
//!   （例如 GUI 把 Ctrl+C 当成「复制」快捷键吞掉了）。这种情况不是本仓库能修的，
//!   需要终端宿主侧放行，或改用其它退出方式。
//!
//! 无论哪条命中，进程都应当**干净退出（exit code 0）**——这同时验证了
//! 「stdin 监听不会拖住 Runtime::drop」那条修复。

use robit_chatbot::shutdown::spawn_shutdown_watch;
use tokio_util::sync::CancellationToken;

#[tokio::main]
async fn main() {
    let token = CancellationToken::new();
    let watch = spawn_shutdown_watch(token.clone());

    println!("READY — 现在按一次 Ctrl+C（再按一次会强退）");

    token.cancelled().await;

    let source = watch
        .last_source()
        .map(|s| s.as_str())
        .unwrap_or("unknown");
    println!("SOURCE={source}");
    println!("GRACEFUL_DONE");

    // `--linger <ms>`：模拟「优雅收尾还在进行中」。真实 bot 此刻正在 drain 在途
    // 回合，用户若再按一次 Ctrl+C 就应当强退。没有这个停留，探针会在第一次
    // 请求后立刻退出，第二次按键根本无从观察。
    if let Some(ms) = std::env::args()
        .position(|a| a == "--linger")
        .and_then(|i| std::env::args().nth(i + 1))
        .and_then(|v| v.parse::<u64>().ok())
    {
        println!("LINGERING {ms}ms — 再按一次 Ctrl+C 应强退");
        tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
    }

    watch.abort();
    // async main 返回 → Runtime::drop。若这里挂住，说明还有停不下来的阻塞工作。
}
