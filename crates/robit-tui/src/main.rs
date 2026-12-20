//! robit — TUI frontend for the Robit AI automaton agent.
//!
//! Usage: cargo run -p robit
//!        or: robit (after install)

mod app;
mod input;
mod markdown;
mod tui_frontend;
mod ui;

use std::io;
use std::sync::Arc;

use clap::Parser;
use anyhow::Result;
use crossterm::cursor::{EnableBlinking, SetCursorStyle};
use crossterm::event::{DisableMouseCapture, EnableMouseCapture, Event, EventStream, KeyCode, KeyEventKind, KeyModifiers, MouseEventKind};
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use crossterm::ExecutableCommand;
use futures_util::StreamExt;
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use robit_agent::{Agent, AgentEvent, FrontendMessage, bootstrap, log_skill_errors};
use robit_ai::{init_logging_silent, load_config, resolve_image_provider, LlmClient};
use tokio::sync::mpsc;

use app::{App, InputMode};
use tui_frontend::{ConfirmRequest, TuiFrontend};

#[derive(Debug, Parser)]
#[command(name = "robit")]
#[command(about = "AI Automaton Agent with TUI")]
#[command(version)]
struct Cli {
    /// Auto-approve all tool calls, skipping user confirmation
    #[arg(long)]
    auto_approve: bool,

    /// Working directory for the agent
    #[arg(long, short = 'w')]
    workdir: Option<std::path::PathBuf>,
}

/// 终端初始化失败的统一报错：保留底层 io::Error（便于看到 os error 码），
/// 同时给出可操作的排查方向。
fn terminal_init_error(step: &str, err: io::Error) -> anyhow::Error {
    let hint = if err.raw_os_error() == Some(5) {
        "（Windows 上通常是当前控制台不可用：旧版 conhost 的窗口/缓冲区尺寸或字体设置异常、\
 当前进程没有可用的控制台，或被安全软件拦截。请换一个新的终端窗口重试，或重置\
 HKCU\\Console 下的 WindowSize/ScreenBufferSize）"
    } else {
        ""
    };
    anyhow::anyhow!("{step}失败：{err}{hint}")
}

/// `enable_raw_mode` 失败时的报错：绝大多数是终端不支持/不可用，而非程序缺陷。
fn raw_mode_error(err: io::Error) -> anyhow::Error {
    if err.raw_os_error() == Some(5) {
        return anyhow::anyhow!(
            "无法切换到 raw 模式：{err}。当前控制台拒绝了控制台模式设置，常见原因：\
1) 正在使用旧版 Windows 控制台（conhost），其窗口/缓冲区尺寸或字体配置异常；\
2) 进程没有可用的控制台（stdio 被重定向到管道/文件且没有终端）；\
3) 终端或安全软件禁止该操作。建议改用 Windows Terminal 并新开一个窗口重试；\
若必须在旧控制台运行，可重置 HKCU\\Console 下的 WindowSize、ScreenBufferSize"
        );
    }
    anyhow::anyhow!("无法切换到 raw 模式：{err}（当前终端可能不是交互式 TTY）")
}

fn main() -> Result<()> {
    // Parse CLI args first
    let cli = Cli::parse();

    // Resolve working directory
    let working_dir = if let Some(ref workdir) = cli.workdir {
        if !workdir.exists() {
            anyhow::bail!("Working directory does not exist: {}", workdir.display());
        }
        if !workdir.is_dir() {
            anyhow::bail!("Path is not a directory: {}", workdir.display());
        }
        std::fs::canonicalize(workdir)?
    } else {
        std::env::current_dir()?
    };

    // Acquire directory lock
    let _lock = match robit_agent::DirectoryLock::acquire(&working_dir, "robit-tui") {
        Ok(lock) => lock,
        Err(e) => {
            eprintln!("无法锁定工作目录 {}：{e}", working_dir.display());
            std::process::exit(1);
        }
    };

    let config = load_config(cli.workdir.as_deref())?;

    // Initialize tracing (logs go to sink, not terminal) with config log_level
    init_logging_silent(config.app.as_ref(), "robit_tui", &working_dir, &[]);

    // Determine auto_approve: CLI flag takes priority, then config, then default false
    let auto_approve = cli.auto_approve || config.app.as_ref().and_then(|a| a.auto_approve).unwrap_or(false);

    let client = Arc::new(LlmClient::from_config(&config, None)?);
    let model = client.model().to_string();

    // Resolve image generation model (if configured) for status bar display.
    let image_model = resolve_image_provider(&config)
        .ok()
        .map(|p| p.model_id);

    let context_config = config.app.as_ref().and_then(|a| a.context.as_ref());
    let context_window = client.resolved().context_window;

    // Bootstrap skills and tools
    let base_tool_names = ["read", "bash", "write", "edit"];
    let bootstrap_result = bootstrap(&config, &working_dir, &base_tool_names);
    log_skill_errors(&bootstrap_result.skill_load_errors);

    let skill_registry = bootstrap_result.skill_registry;
    let tools = bootstrap_result.tool_registry;

    let memory = robit_agent::memory::resolve_memory_settings(&config, &working_dir)?;

    // Create channels
    let (event_tx, mut event_rx) = mpsc::channel::<AgentEvent>(64);
    let (message_tx, message_rx) = mpsc::channel::<FrontendMessage>(16);
    let (confirm_tx, mut confirm_rx) = mpsc::channel::<ConfirmRequest>(4);

    let frontend = Arc::new(TuiFrontend {
        event_tx,
        confirm_tx,
    });

    // 子智能体接线要用的三份克隆：`Agent::new` 会把 originals move 进去。
    let sub_working_dir = working_dir.clone();
    let sub_memory_dir = memory.dir.clone();

    let mut agent = Agent::new(
        Arc::clone(&client),
        Arc::clone(&tools),
        Arc::clone(&skill_registry),
        Arc::clone(&frontend) as Arc<dyn robit_agent::Frontend>,
        context_config,
        context_window,
        working_dir,
        auto_approve,
        std::collections::HashMap::new(),
        memory,
        None,
    )
    .with_retry_settings(robit_agent::RetrySettings::from_config(
        config.app.as_ref().and_then(|a| a.retry.as_ref()),
    ))
    // 单回合 step 上限来自 [app] max_steps（未配置时默认 20）。此前这个配置项
    // 被解析但从未接线，改它无效——见 CHANGELOG。
    .with_max_steps(config.app.as_ref().and_then(|a| a.max_steps));

    // 子智能体接线（子智能体 RFC §9 M1；TUI 是首个接线前端，K 拍板）。
    //
    // `resolve_subagent_enabled` 缺省为**真**（D4，故与 `[app.schedule]` 的缺省假相反，
    // 一律走这个 resolver、不要手抄 `unwrap_or(false)`）。四个工具的注册在 bootstrap
    // 里完成，这里只补运行期句柄；关掉时两边都不动。
    //
    // 与 `with_max_steps` 的先后**无关**：子的步数在每次交给工具时现取父的
    // `max_loop_iterations`（`Agent::subagent_context_for_call`），所以这里怎么排都对。
    // 早先要求"必须在 with_max_steps 之后"，那是一条会静默失效的不变式，已消灭。
    if robit_ai::config::resolve_subagent_enabled(&config) {
        let sub_ctx = robit_agent::SubAgentContext::new(
            Arc::clone(&client),
            Arc::clone(&tools),
            Arc::clone(&skill_registry),
            Arc::clone(&frontend) as Arc<dyn robit_agent::Frontend>,
            sub_working_dir,
            sub_memory_dir,
            context_config.cloned(),
            context_window,
            auto_approve,
            // 并发上限来自 `[app.subagent] max_parallel`；缺省与钳位在
            // `SubAgentGroup::with_capacity` 里做，宿主只转原值。
            robit_ai::config::resolve_subagent_max_parallel(&config),
            // 同上：`[app.subagent] timeout_secs` 原值，缺省与 `0 = 不限` 由
            // `resolve_timeout` 收口。
            robit_ai::config::resolve_subagent_timeout_secs(&config),
        );
        agent = agent.with_subagent(
            sub_ctx.with_dump_transcripts(robit_ai::config::resolve_subagent_dump(&config)),
        );
    }

    // 上下文自省快照句柄必须在 agent 被 move 进 spawn 之前取走。
    // Agent 每步写入，App 侧只读（见 robit-rfc-context-command.md §5.4）。
    let context_watcher = agent.context_watcher();
    let turn_cancel = agent.turn_cancel();

    // Setup terminal
    // 终端初始化失败时，原始 io::Error 只会显示成 “拒绝访问。 (os error 5)”，
    // 看不出是哪一步、也无法对症处理，这里逐个补上下文。
    enable_raw_mode().map_err(raw_mode_error)?;
    let mut stdout = io::stdout();
    stdout
        .execute(EnterAlternateScreen)
        .map_err(|e| terminal_init_error("进入备用屏幕", e))?;
    stdout
        .execute(EnableMouseCapture)
        .map_err(|e| terminal_init_error("启用鼠标捕获", e))?;
    // Raw mode / alternate screen can leave the cursor steady; explicitly
    // re-enable blinking. Two sequences for coverage:
    //   - DECSET 12 keeps the user's cursor shape on terminals that honor it
    //     (Windows Terminal, xterm, ...);
    //   - DECSCUSR BlinkingBlock is the widely-honored fallback — notably
    //     xterm.js (VSCode's integrated terminal) ignores DECSET 12 but
    //     applies DECSCUSR.
    // Not undone on exit — blinking is the terminal default.
    stdout.execute(EnableBlinking)?;
    stdout.execute(SetCursorStyle::BlinkingBlock)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)
        .map_err(|e| terminal_init_error("初始化终端尺寸", e))?;

    // Panic hook: restore terminal on panic
    let original_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic_info| {
        let _ = disable_raw_mode();
        let _ = io::stdout().execute(LeaveAlternateScreen);
        let _ = io::stdout().execute(DisableMouseCapture);
        original_hook(panic_info);
    }));

    let rt = tokio::runtime::Runtime::new()?;
    let result = rt.block_on(async {
        let agent_handle = tokio::spawn(async move {
            agent.run(message_rx).await;
        });

        let mut app = App::new(
            model,
            image_model,
            &tools,
            Arc::clone(&skill_registry),
            context_watcher,
            turn_cancel,
        );
        app.status.tools_enabled = tools.tool_names().len();
        app.status.tools_total = tools.tool_names().len();

        // Config compatibility: `[app.schedule]` is a shared config section
        // (the Bot frontends schedule tasks). The TUI deliberately does not
        // run a scheduler — short-lived interactive sessions are not the
        // value scenario (RFC §11 decision). Startup must succeed regardless;
        // when the section is enabled, tell the user tasks will not fire here
        // instead of leaving them guessing.
        let schedule_enabled = config
            .app
            .as_ref()
            .and_then(|a| a.schedule.as_ref())
            .and_then(|s| s.enabled)
            .unwrap_or(false);
        if schedule_enabled {
            app.conversation.push(app::ConversationEntry::SystemNotice(
                "⏰ 已配置计划任务（[app.schedule] enabled = true），但 TUI 不支持调度——任务不会在此触发。请使用常驻 Bot 前端（robit-qq / robit-wechat）。".to_string(),
            ));
        }

        run_event_loop(
            &mut terminal,
            &mut app,
            &mut event_rx,
            &mut confirm_rx,
            &message_tx,
            agent_handle,
        )
        .await
    });

    // Restore terminal
    disable_raw_mode()?;
    io::stdout().execute(LeaveAlternateScreen)?;
    io::stdout().execute(DisableMouseCapture)?;

    result
}

async fn run_event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
    event_rx: &mut mpsc::Receiver<AgentEvent>,
    confirm_rx: &mut mpsc::Receiver<ConfirmRequest>,
    message_tx: &mpsc::Sender<FrontendMessage>,
    agent_handle: tokio::task::JoinHandle<()>,
) -> Result<()> {
    let mut event_stream = EventStream::new();
    // The tick keeps the loop alive for future animations (e.g. a busy
    // spinner); it deliberately does not trigger a redraw by itself — frames
    // are drawn on demand, when state actually changed.
    let mut tick_interval = tokio::time::interval(std::time::Duration::from_millis(100));
    tick_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let mut needs_draw = true;

    loop {
        tokio::select! {
            // Crossterm events (keyboard, mouse, resize)
            maybe_event = event_stream.next() => {
                if let Some(Ok(event)) = maybe_event {
                    handle_crossterm_event(app, event, message_tx).await;
                    needs_draw = true;
                }
            }

            // Agent events
            maybe_event = event_rx.recv() => {
                match maybe_event {
                    Some(event) => {
                        app.handle_agent_event(event);
                        drain_agent_events(app, event_rx);
                        needs_draw = true;
                    }
                    None => {
                        app.should_quit = true;
                    }
                }
            }

            // Confirmation requests from Agent
            maybe_req = confirm_rx.recv() => {
                if let Some(req) = maybe_req {
                    set_tool_status_by_id(
                        app,
                        &req.tool_info.id,
                        crate::app::ToolStatus::AwaitingConfirmation,
                    );
                    // 走队列而不是直接赋值：后台子智能体也可能请求确认，直接赋值会
                    // drop 掉正在等待的那条的 responder ⇒ 用户没按过键却被判"拒绝"
                    // （子智能体 RFC §13-18）。
                    app.enqueue_confirmation(req);
                    needs_draw = true;
                }
            }

            _ = tick_interval.tick() => {}
        }

        if app.should_quit {
            agent_handle.abort();
            break;
        }

        // Redraw only when something changed (ratatui still diffs the buffer,
        // but this avoids rebuilding/rendering it every tick).
        if needs_draw {
            terminal.draw(|f| ui::draw(f, app))?;
            needs_draw = false;
        }
    }

    Ok(())
}

/// Batch-process all queued agent events so we redraw once per burst rather
/// than once per event (streaming sends one `TextDelta` per token).
fn drain_agent_events(app: &mut App, event_rx: &mut mpsc::Receiver<AgentEvent>) {
    loop {
        match event_rx.try_recv() {
            Ok(event) => app.handle_agent_event(event),
            Err(mpsc::error::TryRecvError::Empty) => break,
            Err(mpsc::error::TryRecvError::Disconnected) => {
                app.should_quit = true;
                break;
            }
        }
    }
}

/// Change a tool card's status by id (also invalidates its cached rendering).
fn set_tool_status_by_id(app: &mut App, tool_call_id: &str, new_status: crate::app::ToolStatus) {
    let idx = app.conversation.iter().position(|entry| match entry {
        crate::app::ConversationEntry::ToolCard { tool_call_id: id, .. } => id == tool_call_id,
        _ => false,
    });
    if let Some(idx) = idx {
        if let crate::app::ConversationEntry::ToolCard { status, .. } =
            &mut app.conversation[idx]
        {
            *status = new_status;
        }
        app.render_cache.invalidate(idx);
    }
}

async fn handle_crossterm_event(
    app: &mut App,
    event: Event,
    message_tx: &mpsc::Sender<FrontendMessage>,
) {
    match event {
        Event::Key(key) => {
            // Only handle key press events — Windows sends Press + Release,
            // which causes duplicate characters (especially with IME input).
            if key.kind != KeyEventKind::Press {
                return;
            }

            // Check for pending confirmation
            if matches!(app.input_mode, InputMode::Confirmation { .. }) {
                let mut decision: Option<(bool, String)> = None;
                if let InputMode::Confirmation {
                    tool_call_id,
                    responder,
                } = &mut app.input_mode
                {
                    match key.code {
                        KeyCode::Char('y') | KeyCode::Char('Y') => {
                            if let Some(tx) = responder.take() {
                                let _ = tx.send(true);
                            }
                            decision = Some((true, tool_call_id.clone()));
                        }
                        KeyCode::Char('n') | KeyCode::Char('N') => {
                            if let Some(tx) = responder.take() {
                                let _ = tx.send(false);
                            }
                            decision = Some((false, tool_call_id.clone()));
                        }
                        _ => {}
                    }
                }
                if let Some((approved, id)) = decision {
                    if approved {
                        // Immediate feedback: show the card as running. The
                        // final Success/Failed status arrives via ToolCallResult.
                        set_tool_status_by_id(app, &id, crate::app::ToolStatus::Running);
                    } else {
                        // Remember the rejection so the (error) result that the
                        // agent sends back is displayed as "Rejected", not "Failed".
                        app.rejected_tool_ids.insert(id);
                    }
                    // 撤下当前这条，并把排队的下一条提上来（如果有）。
                    app.close_current_confirmation();
                }
                return;
            }

            // Normal input mode
            match (key.code, key.modifiers) {
                (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                    // Ctrl+C = quit the application
                    app.should_quit = true;
                }
                (KeyCode::Char('d'), KeyModifiers::CONTROL) => {
                    // Ctrl+D = cancel the in-flight operation. The key is
                    // always consumed (even when idle) so `d` never leaks
                    // into the input box.
                    if app.is_agent_busy {
                        // ① 真·中止回合：走共享句柄，不经 message_rx——后者在
                        //    run_turn().await 期间完全不读，此前这条 Cancel 会
                        //    一路排到整个回合（最多 20 步）结束才被取走，
                        //    注释里的 "cancel the in-flight operation" 从未成立。
                        let _ = app.turn_cancel.cancel();
                        // ② 同时取消 async 后台任务（生图那类），保留既有语义
                        let _ = message_tx.send(FrontendMessage::Cancel).await;
                    }
                }
                (KeyCode::Enter, _) => {
                    if app.input.multi_line {
                        app.input.insert_newline();
                    } else if let Some(text) = app.input.take() {
                        app.handle_user_input(text, message_tx).await;
                    }
                }
                (KeyCode::Char('j'), KeyModifiers::CONTROL) => {
                    // Ctrl+J = send in multi-line mode
                    if let Some(text) = app.input.take() {
                        app.handle_user_input(text, message_tx).await;
                    }
                }
                (KeyCode::Tab, _) => {
                    app.input.multi_line = !app.input.multi_line;
                }
                (KeyCode::Backspace, _) => app.input.backspace(),
                (KeyCode::Delete, _) => app.input.delete(),
                (KeyCode::Left, _) => app.input.move_left(),
                (KeyCode::Right, _) => app.input.move_right(),
                (KeyCode::Up, _) => {
                    if app.scroll_mode || app.input.multi_line {
                        // Scroll conversation up
                        app.auto_scroll = false;
                        app.scroll_offset = app.scroll_offset.saturating_add(1);
                    } else {
                        app.input.history_prev();
                    }
                }
                (KeyCode::Down, _) => {
                    if app.scroll_mode || app.input.multi_line {
                        // Move toward the latest content (offset-from-bottom shrinks).
                        app.scroll_offset = app.scroll_offset.saturating_sub(1);
                        if app.scroll_offset == 0 {
                            app.auto_scroll = true;
                        }
                    } else {
                        app.input.history_next();
                    }
                }
                (KeyCode::F(8), _) => {
                    app.toggle_scroll_mode();
                }
                (KeyCode::Home, _) => app.input.move_home(),
                (KeyCode::End, _) => app.input.move_end(),
                (KeyCode::PageUp, _) => {
                    app.auto_scroll = false;
                    app.scroll_offset = app.scroll_offset.saturating_add(10);
                }
                (KeyCode::PageDown, _) => {
                    // Move toward the latest content.
                    app.scroll_offset = app.scroll_offset.saturating_sub(10);
                    if app.scroll_offset == 0 {
                        app.auto_scroll = true;
                    }
                }
                // Plain characters (Shift included, for capitals). Any
                // Ctrl/Alt combo not explicitly handled above is consumed
                // without inserting, so shortcuts never leak text into the
                // input box. AltGr (Ctrl+Alt) still inserts for
                // international keyboard layouts.
                (KeyCode::Char(c), m)
                    if !m.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                        || m.contains(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    app.input.insert_char(c)
                }
                _ => {}
            }
        }
        Event::Resize(_, _) => {
            // Terminal resize — ratatui handles this on next draw
        }
        Event::Mouse(me) => {
            // Always scroll the conversation pane — independent of scroll_mode.
            // scroll_offset is the distance from the bottom: wheel up moves
            // away from the latest content (into history), wheel down moves
            // back toward it.
            match me.kind {
                MouseEventKind::ScrollUp => {
                    app.auto_scroll = false;
                    app.scroll_offset = app.scroll_offset.saturating_add(3);
                }
                MouseEventKind::ScrollDown => {
                    app.scroll_offset = app.scroll_offset.saturating_sub(3);
                    if app.scroll_offset == 0 {
                        app.auto_scroll = true;
                    }
                }
                _ => {}
            }
        }
        _ => {}
    }

}
