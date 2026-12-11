//! `robit-qq` binary entry point.
//!
//! Loads config, bootstraps the agent (LLM client, tools, skills), connects to
//! the QQ Official Bot WebSocket gateway, and runs the `ChatbotManager` event
//! loop. Each QQ chat (group or private) gets an independent Agent session.

use std::sync::Arc;

use clap::Parser;
use robit_agent::{create_tools_from_config, filter_skills_by_config, load_all_skills, log_skill_errors};
use robit_agent::skill::SkillRegistry;
use robit_ai::{init_logging, load_config, LlmClient};
use robit_chatbot::tool::SendFileTool;
use robit_chatbot::ChatbotManager;
use robit_qq::{QqConfig, QqPlatformAdapter};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Parser)]
#[command(name = "robit-qq")]
#[command(about = "Robit AI Agent - QQ Bot")]
#[command(version)]
struct Cli {
    /// Working directory for the agent (defaults to the current directory).
    #[arg(long, short = 'w')]
    workdir: Option<std::path::PathBuf>,

    /// Use global storage (~/.robit/memory/robit.db) for the session database.
    #[arg(long)]
    global_storage: bool,
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();

    // Load config first so we can use log_level from config
    let working_dir = cli
        .workdir
        .clone()
        .unwrap_or_else(|| std::env::current_dir().expect("Failed to get current directory"));

    // Acquire directory lock
    let _lock = match robit_agent::DirectoryLock::acquire(&working_dir, "robit-qq") {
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

    // Initialize logging with config
    init_logging(config.app.as_ref(), "robit_qq", &working_dir, &[]);

    // 2. Initialize the LLM client.
    let llm_client = Arc::new(
        LlmClient::from_config(&config, None).expect("Failed to initialize LLM client"),
    );

    // 3. Bootstrap tools and skills (with custom tool registration).
    let base_tool_names = ["read", "bash", "write", "edit"];
    let (skills, skill_load_errors) = load_all_skills(&working_dir);
    // let total_skills_loaded = skills.len();
    let filtered_skills = filter_skills_by_config(skills, &config);
    let skill_registry = Arc::new(SkillRegistry::new(filtered_skills, &base_tool_names));
    let mut tool_registry = create_tools_from_config(&config, Arc::clone(&skill_registry));

    // Register chatbot-specific tools.
    tool_registry.register(SendFileTool);

    let tool_registry = Arc::new(tool_registry);
    log_skill_errors(&skill_load_errors);

    // 4. Connect to the QQ platform (with shutdown signal for graceful exit).
    let qq_config = QqConfig::from_config(&config).expect("QQ Bot config not found");
    let shutdown = CancellationToken::new();
    let platform = QqPlatformAdapter::connect(qq_config, shutdown.clone())
        .await
        .expect("Failed to connect to QQ gateway");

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

    tracing::info!("robit-qq bot is running");

    // 6. Run with graceful shutdown.
    //
    // 终止请求由 `spawn_shutdown_watch` 统一收口，它同时监听三处：
    //   · 真实控制台的 Ctrl+C（Windows console control event / Unix SIGINT）
    //   · **伪终端里被编码成 0x03 字节的 Ctrl+C**（VS Code、GUI 内嵌终端面板等
    //     ConPTY 场景）——此前只靠 ctrl_c() 的宿主在这些终端里 Ctrl+C 完全无反应，
    //     因为 ConPTY 不产生 control event，而 bot 又不读 stdin，那个字节无人消费。
    //   · Unix SIGTERM（systemd / docker stop）
    // 第一次请求 → cancel token，走优雅收尾；第二次 → `process::exit`。
    //
    // 原来的两级 select 里，「A second Ctrl+C forces an immediate exit」只是注释：
    // 那个分支只 `warn!` 了一句就往下走同一条收尾路径，**整个文件没有一处
    // `process::exit`**（除了开头锁失败），逃生门并不存在。现在它是真的。
    //
    // 所有 spawn 出来的任务（WebSocket 心跳、dispatch、cleanup loop、agent）
    // 共享同一个 level-triggered token，取消后被逐个唤醒退出；`manager.run` 内部的
    // `drain_agents` 负责给在途回合有限窗口，超时则取消回合、再超时则 abort，
    // 保证不会出现「主流程走完了但还有活任务，Runtime drop 永远等不到」。
    let shutdown_watch = robit_chatbot::spawn_shutdown_watch(shutdown.clone());

    let result = manager.run(shutdown.clone()).await;
    shutdown_watch.abort();

    if let Err(e) = result {
        tracing::error!("ChatbotManager error: {}", e);
    }

    // Give background tasks a moment to flush (SQLite WAL, etc.)
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    tracing::info!("robit-qq bot has stopped");
}

#[cfg(test)]
mod tests {
    /// `--global-storage` 必须真的落到 `[app] global_storage` 上。`ChatbotManager` 只读
    /// 配置，flag 声明了却不接线就是一场"看着能用其实没用"的静默失效——二进制跑不了
    /// `--lib` 用例，所以按源码顺序钉形状（同 robit-feishu 对 `main.rs` 的做法）。
    ///
    /// 三条断言各自比较的是字符偏移：声明 < 赋值 < 交给 manager，缺任何一环都会红。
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
