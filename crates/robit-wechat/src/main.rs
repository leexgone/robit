//! `robit-wechat` binary entry point.
//!
//! Two modes:
//! - `robit-wechat login`: interactive QR-code login that persists the
//!   long-lived `bot_token` to `wechat-state.json`.
//! - default run: loads config, bootstraps the agent (LLM client, tools,
//!   skills), starts the WeChat iLink Bot long-poll loop, and runs the
//!   `ChatbotManager` event loop. Each WeChat peer gets an independent Agent
//!   session.

use std::sync::Arc;

use clap::{Parser, Subcommand};
use robit_agent::skill::SkillRegistry;
use robit_agent::{
    create_tools_from_config, filter_skills_by_config, load_all_skills, log_skill_errors,
};
use robit_ai::{init_logging, load_config, LlmClient};
use robit_chatbot::tool::SendFileTool;
use robit_chatbot::ChatbotManager;
use robit_wechat::{login, WechatConfig, WechatPlatformAdapter};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Parser)]
#[command(name = "robit-wechat")]
#[command(about = "Robit AI Agent - WeChat Bot (iLink Bot channel)")]
#[command(version)]
struct Cli {
    /// Working directory for the agent (defaults to the current directory).
    #[arg(long, short = 'w', global = true)]
    workdir: Option<std::path::PathBuf>,

    /// Use global storage (~/.robit/memory/robit.db) for the session database.
    #[arg(long, global = true)]
    global_storage: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Scan a QR code with WeChat to log in and save the bot token.
    Login,
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();

    let working_dir = cli
        .workdir
        .clone()
        .unwrap_or_else(|| std::env::current_dir().expect("Failed to get current directory"));

    // Acquire directory lock (shared name across modes: login writes the
    // state file the running bot reads).
    let _lock = match robit_agent::DirectoryLock::acquire(&working_dir, "robit-wechat") {
        Ok(lock) => lock,
        Err(e) => {
            eprintln!("无法锁定工作目录 {}：{e}", working_dir.display());
            std::process::exit(1);
        }
    };

    let mut config = load_config(Some(&working_dir)).expect("Failed to load config.toml");

    if cli.global_storage {
        // 命令行覆盖 `[app] global_storage`：`ChatbotManager` 只读配置，所以这里落到配置里。
        // 早先这个 flag 声明了却没接（inert flag），传上去等于没传。
        config
            .app
            .get_or_insert_with(Default::default)
            .global_storage = Some(true);
    }

    // Login subcommand: only needs config + interactive QR flow.
    if let Some(Command::Login) = cli.command {
        if let Err(e) = login::run_login(&working_dir, &config).await {
            eprintln!("登录失败: {}", e);
            std::process::exit(1);
        }
        return;
    }

    // Initialize logging with config
    init_logging(config.app.as_ref(), "robit_wechat", &working_dir, &[]);

    // 2. Initialize the LLM client.
    let llm_client = Arc::new(
        LlmClient::from_config(&config, None).expect("Failed to initialize LLM client"),
    );

    // 3. Bootstrap tools and skills (with custom tool registration).
    let base_tool_names = ["read", "bash", "write", "edit"];
    let (skills, skill_load_errors) = load_all_skills(&working_dir);
    let filtered_skills = filter_skills_by_config(skills, &config);
    let skill_registry = Arc::new(SkillRegistry::new(filtered_skills, &base_tool_names));
    let mut tool_registry = create_tools_from_config(&config, Arc::clone(&skill_registry));

    // Register chatbot-specific tools.
    tool_registry.register(SendFileTool);

    let tool_registry = Arc::new(tool_registry);
    log_skill_errors(&skill_load_errors);

    // 4. Connect to the WeChat platform (long-poll loop starts in the
    //    background; a missing token surfaces here with a login hint).
    let wechat_config = match WechatConfig::from_config(&config, &working_dir) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{}", e);
            std::process::exit(1);
        }
    };
    let shutdown = CancellationToken::new();
    let platform = WechatPlatformAdapter::connect(wechat_config, shutdown.clone())
        .await
        .expect("Failed to start WeChat poll loop");

    // 5. Create the manager and run.
    let manager = ChatbotManager::new(
        platform,
        config,
        working_dir,
        llm_client,
        tool_registry,
        skill_registry,
    )
    .expect("Failed to create ChatbotManager");

    tracing::info!("robit-wechat bot is running");

    // 6. Run with graceful shutdown.
    //
    // The shared token is level-triggered (a cancellation is remembered even
    // if it arrives mid-message). Termination requests come from
    // `spawn_shutdown_watch`, which covers three sources: the real-console
    // Ctrl+C (console control event), the **0x03 byte that pseudo-terminals
    // (ConPTY / xterm.js panels) encode Ctrl+C into**, and SIGTERM on Unix.
    // Previously only `ctrl_c()` was watched, so Ctrl+C did nothing at all in
    // embedded terminals — the bot never reads stdin, so the byte had no
    // consumer. The first request drains gracefully, the second exits via
    // `process::exit` (the old "second Ctrl+C forces an immediate exit" branch
    // only logged; there was no exit call anywhere in this file).
    //
    // Spawned after `run_login` (which is the only place this binary reads
    // stdin for the pair code) — two concurrent stdin readers would compete
    // for the same bytes.
    let shutdown_watch = robit_chatbot::spawn_shutdown_watch(shutdown.clone());

    let result = manager.run(shutdown.clone()).await;
    shutdown_watch.abort();

    if let Err(e) = result {
        tracing::error!("ChatbotManager error: {}", e);
    }

    // Give background tasks a moment to flush (SQLite WAL, state file, etc.)
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    tracing::info!("robit-wechat bot has stopped");
}

#[cfg(test)]
mod tests {
    /// `--global-storage` 必须真的落到 `[app] global_storage` 上。`ChatbotManager` 只读
    /// 配置，flag 声明了却不接线就是一场"看着能用其实没用"的静默失效——二进制跑不了
    /// `--lib` 用例，所以按源码顺序钉形状（同 robit-feishu 对 `main.rs` 的做法）。
    ///
    /// 三条断言各自比较的是字符偏移：声明 < 赋值 < 交给 manager，缺任何一环都会红。
    /// 只动 `src/main.rs`：`api/client.rs` 与 `VENDOR.md` 正由 `fix/wechat-tests` 改。
    #[test]
    fn global_storage_flag_reaches_config_before_manager() {
        let source = include_str!("main.rs");
        let declared = source
            .find("global_storage: bool")
            .expect("Cli 应声明 --global-storage");
        let assigned = source
            .find(".global_storage = Some(true)")
            .expect("--global-storage 必须写进 config.app.global_storage");
        let used = source
            .find("ChatbotManager::new")
            .expect("入口必须构造 ChatbotManager");
        assert!(
            declared < assigned && assigned < used,
            "覆盖必须发生在读 Cli 之后、把 config 交给 ChatbotManager 之前：\
             declared={declared} assigned={assigned} used={used}"
        );
    }
}
