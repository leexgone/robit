//! `robit-feishu` binary entry point.
//!
//! Loads config, bootstraps the agent (LLM client, tools, skills), connects to
//! the Feishu/Lark open platform over the long connection ("使用长连接接收事件"),
//! and runs the `ChatbotManager` event loop. Each Feishu chat (p2p or group) gets
//! an independent Agent session.
//!
//! 链条逐条对齐 `crates/robit-qq/src/main.rs`（设计 §6.1）：`clap` → 目录锁 →
//! `load_config` → `init_logging` → LLM 客户端 → skill 装配 → 工具注册 →
//! `FeishuConfig` → `connect` → `ChatbotManager` → 关停监视 → `run` → 收尾。
//!
//! 出站（发消息 / 编辑卡片）在 Task 10 落地；在那之前本二进制**收得到但回不出**
//! （`send_message` / `edit_message` 返回显式 `Err`，不是 panic）。

use std::sync::Arc;

use clap::Parser;
use robit_agent::skill::SkillRegistry;
use robit_agent::{
    create_tools_from_config, filter_skills_by_config, load_all_skills, log_skill_errors,
};
use robit_ai::{init_logging, load_config, LlmClient};
use robit_chatbot::tool::SendFileTool;
use robit_chatbot::ChatbotManager;
use robit_feishu::{FeishuConfig, FeishuPlatformAdapter};
use tokio_util::sync::CancellationToken;

/// 退出码分类（评审 M-3）。
///
/// 改前四条完全不同的结局都落在 **1** 上（工作目录锁被占、supervisor 致命放弃），
/// 外加两条 `.expect()` 的 **101**（config 缺失 / LLM 初始化失败）——运维侧看退出码
/// 分不出"我配错了、别重启"和"平台把我们踢了、值得重启"，而
/// `Restart=on-failure` 对两者都会一视同仁地拉起，形成崩溃循环。
///
/// 约定：**1xx = 操作者要动手，重启无用**；**2xx = 环境/平台侧，重启可能有用**。
/// `spawn_shutdown_watch` 的二次 Ctrl+C 强退仍用它自己的 1（在 robit-chatbot 里，
/// 本文件不碰），所以这里刻意避开 1。
mod exit_code {
    /// 工作目录已被另一实例锁住。重启无用（另一实例还在跑）。
    pub const LOCK_HELD: i32 = 111;
    /// 缺配置 / 配置非法 / LLM 初始化失败 / 平台段缺失。重启无用，要改 config.toml。
    pub const CONFIG: i32 = 112;
    /// 长连接被永久拒绝，supervisor 已放弃重连。重启**可能**有用（换凭据 / 平台恢复后），
    /// 但必须与"用户自己按了两下 Ctrl+C"区分开。
    pub const LINK_FATAL: i32 = 203;
}

#[derive(Debug, Parser)]
#[command(name = "robit-feishu")]
#[command(about = "Robit AI Agent - Feishu/Lark Bot")]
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

    // Acquire directory lock. 注意这只锁住同一个 working directory：同一 app_id 在
    // 两个目录里并行跑是拦不住的，所以 `FeishuPlatformAdapter::connect` 另外 `warn!`
    // 一次 C1（同一 app_id 只有其一收到事件）。
    let _lock = match robit_agent::DirectoryLock::acquire(&working_dir, "robit-feishu") {
        Ok(lock) => lock,
        Err(e) => {
            eprintln!("无法锁定工作目录 {}：{e}", working_dir.display());
            std::process::exit(exit_code::LOCK_HELD);
        }
    };

    // 首次运行最常见的失败就是"没有 config.toml"。用 `.expect()` 会让首次启动打出一屏
    // Rust panic 回溯（`thread 'main' panicked at ...`），而这不是 bug，是用户还没配文件。
    // 改成一句人话 + 专属退出码，systemd 侧也能据此判定"重启无用"。
    let mut config = match load_config(Some(&working_dir)) {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("无法加载配置文件：{e}");
            eprintln!(
                "请在工作目录下创建 .robit/config.toml（含 [channels.feishu_bot] 段），\
                 或用 --workdir 指定项目目录。完整样例见 README 的「运行飞书 Bot」一节。"
            );
            std::process::exit(exit_code::CONFIG);
        }
    };
    if cli.global_storage {
        // 命令行覆盖 `[app] global_storage`：`ChatbotManager` 只读配置，所以这里落到配置里。
        // robit-qq / robit-wechat 的 `--global-storage` 声明了却没接（inert flag），
        // 这里不复制那个缺陷。
        config
            .app
            .get_or_insert_with(Default::default)
            .global_storage = Some(true);
    }

    // Initialize logging with config
    init_logging(config.app.as_ref(), "robit_feishu", &working_dir, &[]);

    // 2. Initialize the LLM client.
    // 与 config 同族：凭据/供应商配错属于"操作者要动手"，不该以 panic 收尾。
    let llm_client = match LlmClient::from_config(&config, None) {
        Ok(client) => Arc::new(client),
        Err(e) => {
            eprintln!("初始化 LLM 客户端失败：{e}");
            eprintln!(
                "请检查 config.toml 的 default_model / providers 配置与 .robit/.env 里的 API key。"
            );
            std::process::exit(exit_code::CONFIG);
        }
    };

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

    // 4. Connect to the Feishu platform. `connect()` owns the inbound pump and the
    //    reconnect supervisor; a bad long connection surfaces through the supervisor.
    //
    //    缺配置在这里就报错（明确文案），不会走到连接阶段才炸。
    //    秘密卫生：只取需要的两个运行期值，整份 `RobitConfig` 不进日志——它的
    //    `FeishuBotConfig` 是 derive 的 `Debug`，打出来就是 `app_secret` 原值。
    //    `from_config` 的错误串本身就只点字段名（凭据与占位符都不回显），可以直接打印。
    let feishu_config = match FeishuConfig::from_config(&config) {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(exit_code::CONFIG);
        }
    };
    let max_media_bytes = config
        .app
        .as_ref()
        .and_then(|a| a.context.as_ref())
        .and_then(|c| c.max_media_bytes)
        .unwrap_or(robit_agent::context::DEFAULT_MAX_MEDIA_BYTES);

    let shutdown = CancellationToken::new();
    // 首次连接失败最常见的原因是凭据不对或域名填错，同样不是 bug，不该一屏回溯。
    let platform = match FeishuPlatformAdapter::connect(
        feishu_config,
        working_dir.clone(),
        max_media_bytes,
        shutdown.clone(),
    )
    .await
    {
        Ok(adapter) => adapter,
        Err(e) => {
            eprintln!("连接飞书长连接失败：{e}");
            eprintln!("请核对 [channels.feishu_bot] 的 app_id / app_secret / domain。");
            std::process::exit(exit_code::CONFIG);
        }
    };
    // `ChatbotManager::new` 拿走 `platform` 的所有权，先留一份句柄给退出码判定（见步骤 6）。
    let supervisor = Arc::clone(&platform);

    // 5. Create the manager and run.
    let manager = match ChatbotManager::new(
        platform,
        config,
        working_dir,
        llm_client,
        tool_registry,
        skill_registry,
    ) {
        Ok(manager) => manager,
        Err(e) => {
            eprintln!("初始化 ChatbotManager 失败：{e}");
            std::process::exit(exit_code::CONFIG);
        }
    };

    tracing::info!("robit-feishu bot is running");

    // 6. Run with graceful shutdown.
    //
    // 终止请求由 `spawn_shutdown_watch` 统一收口，它同时监听三处：
    //   · 真实控制台的 Ctrl+C（Windows console control event / Unix SIGINT）
    //   · **伪终端里被编码成 0x03 字节的 Ctrl+C**（VS Code、GUI 内嵌终端面板等
    //     ConPTY 场景）——只靠 ctrl_c() 的宿主在这些终端里 Ctrl+C 完全无反应。
    //   · Unix SIGTERM（systemd / docker stop）
    // 第一次请求 → cancel token，走优雅收尾；第二次 → `process::exit`。
    //
    // 共享同一个 level-triggered token：`connect()` 起的泵、状态消费者与 supervisor
    // 都挂在它上面，取消后被逐个唤醒退出；`manager.run` 内部的 `drain_agents` 给在途
    // 回合有限窗口，超时则取消回合、再超时则 abort。
    let shutdown_watch = robit_chatbot::spawn_shutdown_watch(shutdown.clone());

    let result = manager.run(shutdown.clone()).await;
    shutdown_watch.abort();

    // supervisor 因**永久**错误放弃时长连接时，`PlatformEvent::Disconnected` 让
    // `manager.run` 以 `Ok(())` 收尾（robit-chatbot/src/manager.rs:360-362）：只看
    // result 分不出"Ctrl+C 优雅停止"和"长连接永久离线"，两者退出码都是 0，运维侧既
    // 没有告警依据、systemd 的 Restart= 也没有触发理由。致命路径以非 0 结束。
    let fatal = supervisor.supervisor_fatal();

    if let Err(e) = result {
        tracing::error!("ChatbotManager error: {}", e);
    }
    if fatal {
        tracing::error!(
            "feishu: 长连接被永久拒绝或后台链路任务已死，supervisor 已放弃重连；进程以退出码 {} 结束",
            exit_code::LINK_FATAL
        );
    }

    // Give background tasks a moment to flush (SQLite WAL, etc.)
    // supervisor 自己 `shutdown.cancel()` 过，泵与状态消费者已经走各自的退出腿。
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    if fatal {
        // **不占用 1**：`spawn_shutdown_watch` 的"第二次 Ctrl+C 强退"用的就是 1
        // （robit-chatbot/src/shutdown.rs），工作目录锁被占用也是 1（见 `exit_code`）。
        // 运维按退出码分诊时，203 = "平台把我们踢了/链路任务死了，重启可能有意义"，
        // 1 = "用户自己强退的，别重启"。
        std::process::exit(exit_code::LINK_FATAL);
    }

    tracing::info!("robit-feishu bot has stopped");
}
