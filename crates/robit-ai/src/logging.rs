//! Shared logging initialization for Robit binaries.
//!
//! Provides a unified way to initialize logging with support for:
//! - Config file `app.log_level` setting
//! - Config file `app.log_file` setting (log to file, daily rotation at local
//!   midnight, local time)
//! - Local-time timestamps and log file names (falls back to UTC if the system
//!   offset can't be determined)
//! - Config file `app.log_retention_days` setting (delete old `robit-*.log`
//!   files on startup and on every rotation; default 14 days, `0` disables)
//! - Environment variable `RUST_LOG` (takes precedence)
//! - Sensible defaults for third-party crates
//!
//! # Which targets actually reach the output
//!
//! Every `tracing` event carries a `target`, which defaults to `module_path!()`
//! — so its **first path segment is the crate name** (`robit_wechat::platform`).
//! Nothing in this module overrides targets, so the crate name is the only knob.
//!
//! [`EnvFilter`] matches a directive against a target by **prefix**, and when
//! several directives match it uses the **most specific** (longest) one. So
//! `robit_wechat=debug` beats `robit=info` beats the bare default. The default
//! itself depends on `RUST_LOG`:
//!
//! | `RUST_LOG` | robit's own directives | targets nobody named |
//! |---|---|---|
//! | unset | added (see [`build_log_filter`]) | `ERROR` only |
//! | set but empty | added (see [`build_log_filter`]) | `ERROR` only |
//! | set with directives | **not added at all** | **fully silent, even `ERROR`** |
//!
//! The last row is the sharp edge: a non-empty `RUST_LOG` replaces the whole
//! filter, and `EnvFilter` then drops its `ERROR` floor because it has real
//! directives. Hosts setting `RUST_LOG` must therefore name every crate they
//! care about, including the platform crates.

use crate::config::AppConfig;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};
use time::format_description;
use time::OffsetDateTime;
use time::UtcOffset;
use tracing::Subscriber;
use tracing_subscriber::fmt::time::OffsetTime;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::Layer;
use tracing_subscriber::prelude::*;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::{filter::Directive, EnvFilter};

/// Every robit crate whose diagnostics must stay visible without the host
/// naming it.
///
/// Written as **crate names** (the first segment of a tracing target), not
/// directory names — `crates/robit-tui`'s package and crate are both `robit`,
/// so a `robit_tui` directive would never match. Platform crates belong here:
/// their `warn!` lines are the ones an operator needs during an outage, and an
/// embedder that forgot to name them silently loses everything below `ERROR`.
/// [`ROBIT_TARGET_PREFIX`] is the safety net for any crate missing from this
/// list; the explicit names stay because they document intent and are
/// assertable in the filter's `Display` output.
const ROBIT_CRATES: &[&str] = &[
    "robit_agent",
    "robit_chatbot",
    "robit_ai",
    "robit_wechat",
    "robit_qq",
    "robit_feishu",
];

/// Prefix directive so a **newly added** robit crate can never go dark again by
/// default. Covers every `robit_*` crate and the TUI's own `robit::…` targets.
const ROBIT_TARGET_PREFIX: &str = "robit";

/// Whether `RUST_LOG` should take full precedence over robit's own defaults.
///
/// An *empty* value must not count as "the operator configured the filter":
/// `RUST_LOG=` (common from `RUST_LOG=${RUST_LOG:-}` in a compose file) parses
/// to zero directives, which leaves `EnvFilter` at its bare `ERROR` floor — and
/// treating it as "set" used to skip robit's whole whitelist, silencing the
/// entire workspace below `ERROR` with no hint.
fn rust_log_overrides() -> bool {
    matches!(
        std::env::var_os("RUST_LOG"),
        Some(value) if !value.is_empty()
    )
}

/// Determine the system's local UTC offset.
///
/// Shared by log timestamps / daily log-file naming and robit-agent's
/// prompt date + daily memory filenames, so everything rolls at local
/// midnight consistently.
///
/// Falls back to UTC (with a stderr warning) if the offset can't be determined.
/// In `time` 0.3.37+ this works on any thread: Unix uses the reentrant
/// `localtime_r`, Windows uses `SystemTimeToTzSpecificLocalTime` - both
/// thread-safe - so it's safe to call even after the tokio runtime starts.
pub fn local_utc_offset() -> UtcOffset {
    match UtcOffset::current_local_offset() {
        Ok(offset) => offset,
        Err(_) => {
            eprintln!(
                "Could not determine local time offset; timestamps will be UTC."
            );
            UtcOffset::UTC
        }
    }
}

/// Timestamp layout shared by the fmt layers and the rotation banner, so a
/// boundary line is indistinguishable from a traced line when grepping.
const LOG_TS_FORMAT: &str =
    "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:6][offset_hour sign:mandatory]:[offset_minute]";

/// Build a tracing timer that stamps events with local time. The format matches
/// the prior default (`YYYY-MM-DDTHH:MM:SS.ffffff`) but carries the local
/// offset (e.g. `+08:00`) instead of `Z`. The format description is parsed
/// once at init from a `&'static str` literal, so the result is `'static` -
/// no leak needed.
fn local_timer(
    offset: UtcOffset,
) -> OffsetTime<format_description::FormatDescriptionV3<'static>> {
    let format = format_description::parse_borrowed::<3>(LOG_TS_FORMAT)
        .expect("hardcoded log timestamp format is valid");
    OffsetTime::new(offset, format)
}

// ---------------------------------------------------------------------------
// Daily-rotating file writer
// ---------------------------------------------------------------------------

/// `{working_dir}/.robit/logs` — the directory every log file lives in.
fn logs_dir_of(working_dir: &Path) -> PathBuf {
    working_dir.join(".robit").join("logs")
}

/// `robit-YYYY-MM-DD.log` for a local calendar date.
///
/// Naming rule is unchanged from the pre-rotation implementation, so existing
/// `log_retention_days` cleanup and any host globbing keep working.
fn log_file_name(date: time::Date) -> String {
    let format = format_description::parse_borrowed::<3>("[year]-[month]-[day]")
        .expect("hardcoded log date format is valid");
    format!(
        "robit-{}.log",
        date.format(&format).expect("formatting a date never fails")
    )
}

struct LogInner {
    /// Julian day of the currently open file, in the configured offset.
    /// Compared as an integer so the steady-state cost is not a date format.
    day: i32,
    /// `None` after a failed rotation: writes are dropped rather than failing
    /// the event, and the next event retries the open.
    file: Option<File>,
}

struct LogShared {
    logs_dir: PathBuf,
    offset: UtcOffset,
    retention_days: u32,
    /// Clock seam; tests inject a fixed/advancing time to observe a rotation
    /// without waiting for midnight.
    clock: Box<dyn Fn() -> OffsetDateTime + Send + Sync>,
    inner: Mutex<LogInner>,
}

/// File writer that rolls to a new `robit-YYYY-MM-DD.log` when the **local**
/// date changes, so a long-running process's logs are actually findable by date.
///
/// Before this existed the file name was computed once at startup, so a process
/// started on the 1st kept appending to `robit-2026-12-01.log` through the 5th —
/// which silently breaks date-based log retrieval (fetching "yesterday's file"
/// returns an empty or wrong-day file) and shifts the `log_retention_days`
/// window, since cleanup keys off the file name and mtime.
///
/// Cloning shares one handle (the `Arc`), which is what makes it usable as a
/// `MakeWriter`: the layer borrows it per event.
#[derive(Clone)]
struct RotatingLogFile {
    shared: Arc<LogShared>,
}

/// One event's worth of writes; holds the lock so a rotation cannot happen
/// mid-event and split a single record across two files.
struct RotateGuard<'a> {
    inner: MutexGuard<'a, LogInner>,
}

/// Boundary line written straight into the new file, in the fmt layer's shape.
///
/// It is *not* a `tracing::info!`, and must not become one: per-layer filtering
/// (`Layer::with_filter`) keeps non-reentrant thread-local state
/// (`FILTERING` in tracing-subscriber's `layer_filters`), so an event emitted
/// from inside the writer path is silently swallowed. Verified empirically — a
/// sentinel from the same target lands outside the writer and vanishes inside
/// it. Writing the line directly also means hosts composing their own registry
/// via [`log_file_layer`] finally get a file-path announcement (the subscriber
/// is not installed yet while their layers are being built, so an event would be
/// dropped there too).
fn log_banner(offset: UtcOffset, now: OffsetDateTime, path: &Path) -> String {
    let format =
        format_description::parse_borrowed::<3>(LOG_TS_FORMAT).expect("LOG_TS_FORMAT is valid");
    format!(
        "{}  INFO robit_ai::logging: Logging to file: {}\n",
        now.to_offset(offset)
            .format(&format)
            .expect("formatting a timestamp never fails"),
        path.display()
    )
}

/// Poisoning must never kill logging: the data inside is a `File` handle, and a
/// panicked holder leaves it perfectly usable.
fn lock_inner(shared: &LogShared) -> MutexGuard<'_, LogInner> {
    match shared.inner.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

impl RotatingLogFile {
    /// Open (or create) today's file. The logs directory is created once here,
    /// never on the write path.
    ///
    /// `banner` writes the current path into the file as it opens. The two
    /// `init_logging` entry points pass `false` because they announce it through
    /// `tracing::info!` right after installing the subscriber (so it reaches the
    /// console too); [`log_file_layer`] passes `true` because a host's subscriber
    /// does not exist yet while its layers are being built.
    fn new(
        working_dir: &Path,
        offset: UtcOffset,
        retention_days: u32,
        banner: bool,
    ) -> io::Result<Self> {
        Self::with_clock(working_dir, offset, retention_days, banner, OffsetDateTime::now_utc)
    }

    /// Same, with the wall clock replaced by a seam so a test can cross local
    /// midnight without waiting for it. The file is opened from the *injected*
    /// clock too, so nothing here depends on the real date.
    fn with_clock(
        working_dir: &Path,
        offset: UtcOffset,
        retention_days: u32,
        banner: bool,
        clock: impl Fn() -> OffsetDateTime + Send + Sync + 'static,
    ) -> io::Result<Self> {
        let logs_dir = logs_dir_of(working_dir);
        std::fs::create_dir_all(&logs_dir)?;
        let shared = Arc::new(LogShared {
            logs_dir,
            offset,
            retention_days,
            clock: Box::new(clock),
            inner: Mutex::new(LogInner {
                day: 0,
                file: None,
            }),
        });
        // Seed the handle from the current (possibly injected) date.
        let now = (shared.clock)().to_offset(offset);
        let path = shared.logs_dir.join(log_file_name(now.date()));
        let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
        if banner {
            let _ = file.write_all(log_banner(offset, (shared.clock)(), &path).as_bytes());
        }
        let mut inner = lock_inner(&shared);
        inner.file = Some(file);
        inner.day = now.date().to_julian_day();
        drop(inner);
        // Retention cleanup at startup, as documented (`app.log_retention_days`).
        // Deliberately after releasing the lock and outside the write path:
        // `cleanup_old_logs` itself logs. A long-running process additionally
        // cleans on each rotation (see `rotate_if_needed`), because startup is
        // otherwise the only pass and a container that never restarts keeps
        // everything.
        cleanup_old_logs(&shared.logs_dir, retention_days);
        Ok(Self { shared })
    }

    /// Path of the file currently being written.
    fn current_path(&self) -> PathBuf {
        let now = (self.shared.clock)().to_offset(self.shared.offset);
        self.shared.logs_dir.join(log_file_name(now.date()))
    }

    /// Roll to a new file if the local date changed. Returns the new path when
    /// it did, so the caller can also announce it to any console.
    ///
    /// The banner goes to the file **directly** — see [`log_banner`] for why it
    /// cannot be a `tracing` event from here.
    fn rotate_if_needed(&self) -> Option<PathBuf> {
        let now = (self.shared.clock)().to_offset(self.shared.offset);
        let day = now.date().to_julian_day();
        let rotated = {
            let mut inner = lock_inner(&self.shared);
            if inner.day == day {
                return None;
            }
            let path = self.shared.logs_dir.join(log_file_name(now.date()));
            match OpenOptions::new().create(true).append(true).open(&path) {
                Ok(mut file) => {
                    let _ = file.write_all(
                        log_banner(self.shared.offset, (self.shared.clock)(), &path).as_bytes(),
                    );
                    inner.file = Some(file);
                    inner.day = day;
                    Some(path)
                }
                Err(e) => {
                    // Keep the old handle so nothing is lost if the reopen fails
                    // transiently. Advance the day marker anyway: retrying the
                    // open on every event would spam stderr and stall logging on
                    // a persistent error (e.g. a read-only mount).
                    eprintln!("Failed to open rotated log {}: {}", path.display(), e);
                    inner.day = day;
                    None
                }
            }
        };
        if rotated.is_some() {
            // Retention cleanup used to run only at startup, so a process left
            // running for a month never deleted anything. Once per rotation
            // (i.e. once per day) is enough.
            cleanup_old_logs(&self.shared.logs_dir, self.shared.retention_days);
        }
        rotated
    }
}

impl io::Write for RotateGuard<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self.inner.file.as_mut() {
            Some(file) => file.write(buf),
            None => Ok(buf.len()),
        }
    }

    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        match self.inner.file.as_mut() {
            Some(file) => file.write_all(buf),
            None => Ok(()),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self.inner.file.as_mut() {
            Some(file) => file.flush(),
            None => Ok(()),
        }
    }
}

impl<'a> MakeWriter<'a> for RotatingLogFile {
    type Writer = RotateGuard<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        // The boundary banner is written by `rotate_if_needed` itself; nothing
        // here may emit a `tracing` event (see `log_banner`).
        self.rotate_if_needed();
        RotateGuard {
            inner: lock_inner(&self.shared),
        }
    }
}

/// Outcome of preparing file logging, so each entry point can phrase its own
/// fallback message (console vs silent) the way it always has.
enum FileLogger {
    /// `app.log_file` not enabled — normal, silent.
    Off,
    /// Enabled but unusable; the caller logs the reason and continues without
    /// file output rather than failing the process.
    Failed(io::Error),
    On(RotatingLogFile),
}

/// Shared by all three entry points: previously the path/open/cleanup dance was
/// duplicated per entry point, which is exactly how the rotation fix would have
/// had to land three times.
fn file_logger(app_config: Option<&AppConfig>, working_dir: &Path, banner: bool) -> FileLogger {
    if app_config.and_then(|c| c.log_file).unwrap_or(false) {
        let offset = local_utc_offset();
        let retention = app_config
            .and_then(|c| c.log_retention_days)
            .unwrap_or(14);
        match RotatingLogFile::new(working_dir, offset, retention, banner) {
            Ok(logger) => FileLogger::On(logger),
            Err(e) => FileLogger::Failed(e),
        }
    } else {
        FileLogger::Off
    }
}

/// Delete `robit-YYYY-MM-DD.log` files whose modification time is older than
/// `retention_days` days. Best-effort: unreadable entries and deletion
/// failures are logged via `tracing::warn!` and skipped. `retention_days == 0`
/// disables cleanup. Only files matching `robit-*.log` are considered, so
/// `err.log` and other files are left untouched. Called at startup and on each
/// daily rotation.
fn cleanup_old_logs(logs_dir: &Path, retention_days: u32) {
    if retention_days == 0 {
        return;
    }
    let cutoff = SystemTime::now() - Duration::from_secs(retention_days as u64 * 86_400);
    let entries = match std::fs::read_dir(logs_dir) {
        Ok(e) => e,
        Err(e) => {
            tracing::warn!("Failed to scan log dir for cleanup: {}", e);
            return;
        }
    };
    let mut removed = 0u32;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !(name.starts_with("robit-") && name.ends_with(".log")) {
            continue;
        }
        let modified = match entry.metadata().and_then(|m| m.modified()) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if modified < cutoff {
            if let Err(e) = std::fs::remove_file(entry.path()) {
                tracing::warn!("Failed to delete old log {}: {}", name, e);
            } else {
                removed += 1;
            }
        }
    }
    if removed > 0 {
        tracing::info!(
            "Cleaned up {} old log file(s) (retention {} days).",
            removed,
            retention_days
        );
    }
}

/// Build the EnvFilter from config and defaults.
///
/// This is the composable form of the filter robit's own `init_logging`
/// builds — hosts that assemble their own subscriber registry (own fmt
/// format, own layers) call this instead of `init_logging` so their whole
/// workspace is visible without hand-writing `"{crate}={level}"` directives:
///
/// - `RUST_LOG`, when set to a non-empty value, takes full precedence
///   (returned as-is) — **and then robit adds nothing at all**, so an unset
///   `ERROR` floor does not exist either: targets the operator did not name are
///   completely silent, `error!` included. Name the platform crates too if you
///   use `RUST_LOG`;
/// - otherwise every target in `host_targets` gets the level from
///   `app.log_level` (default `info`) — list the host workspace's crate
///   names here (e.g. `&["zimu_server", "zimu_agent", "zimu_market"]`);
/// - every robit crate is always added at the same level (deduplicated against
///   `host_targets`): the core library crates **and the platform crates**
///   (`robit_wechat` / `robit_qq` / `robit_feishu`), plus a broad `robit` prefix
///   directive so a platform crate added later cannot go dark. Embedders do
///   *not* need to name platform crates, and see the same logs robit's own
///   binaries do;
/// - because `EnvFilter` resolves the most specific (longest) matching target
///   first, and same-target directives added later replace earlier ones, a host
///   can always override any of the above via `additional_directives`
///   (e.g. `"robit_wechat=off"` to silence a chatty platform, or
///   `"robit_agent=trace"` to raise one);
/// - `additional_directives` are appended verbatim (e.g. `"tower_http=debug"`)
///   for anything else;
/// - noisy third-party crates (reqwest/hyper/tokio/…) are pinned to `warn`.
///   Against the `ERROR` floor that is a *widening*, not a suppression: those
///   crates' `warn!` lines do reach the output.
///
/// Also used as the filter for robit's file layer — see [`log_file_layer`].
pub fn build_log_filter(
    app_config: Option<&AppConfig>,
    host_targets: &[&str],
    additional_directives: &[&str],
) -> EnvFilter {
    let mut filter = EnvFilter::from_default_env();

    // If RUST_LOG is set (and non-empty), it owns the whole filter.
    if !rust_log_overrides() {
        // Use log_level from config if present, otherwise default to info
        let global_level = app_config
            .and_then(|c| c.log_level.as_deref())
            .unwrap_or("info");

        // Add host target directives
        for target in host_targets {
            if let Ok(dir) = format!("{}={}", target, global_level).parse() {
                filter = filter.add_directive(dir);
            }
        }

        // Also set robit crates to the same level
        for robit_crate in ROBIT_CRATES {
            if !host_targets.contains(robit_crate) {
                if let Ok(dir) = format!("{}={}", robit_crate, global_level).parse() {
                    filter = filter.add_directive(dir);
                }
            }
        }

        // Catch-all for robit crates missing from the list above (see
        // ROBIT_TARGET_PREFIX). Added before `additional_directives` so an
        // explicit same-target override there still wins.
        if let Ok(dir) = format!("{}={}", ROBIT_TARGET_PREFIX, global_level).parse() {
            filter = filter.add_directive(dir);
        }

        // Add additional directives
        for dir_str in additional_directives {
            if let Ok(dir) = dir_str.parse::<Directive>() {
                filter = filter.add_directive(dir);
            }
        }

        // Default third-party crates to warn
        for dep_crate in &[
            "reqwest",
            "hyper",
            "hyper_util",
            "tungstenite",
            "tokio_tungstenite",
            "tokio",
            "tauri",
        ] {
            if let Ok(dir) = format!("{}=warn", dep_crate).parse() {
                filter = filter.add_directive(dir);
            }
        }
    }

    filter
}

/// Build robit's file-logging layer for a host-managed subscriber registry.
///
/// Hosts that compose their own `tracing_subscriber::registry()` (own console
/// format, own layers) can add this layer to get the same file logging
/// `init_logging` provides: `{working_dir}/.robit/logs/robit-YYYY-MM-DD.log`
/// (rolled when the **local date** changes, so a long-running process splits
/// one file per day; no ANSI escapes, TRACE-level writer) plus best-effort
/// retention cleanup (`app.log_retention_days`, default 14) at startup and on
/// every rotation.
///
/// The filter is passed in — typically
/// [`build_log_filter`](crate::build_log_filter) with the host's workspace
/// crate list — so the host decides which targets reach the file.
///
/// Returns `None` (without failing the host) when `app.log_file` is not
/// enabled or the log file cannot be created/opened: `Option<L>` itself
/// implements `Layer`, so the common pattern is simply
///
/// ```no_run
/// use robit_ai::{build_log_filter, log_file_layer};
/// use std::path::Path;
/// use tracing_subscriber::prelude::*;
///
/// # let (app_config, working_dir) = (None, Path::new(".").to_path_buf());
/// let filter = build_log_filter(app_config.as_ref(), &["host_crate"], &[]);
/// tracing_subscriber::registry()
///     // host's own console format, sharing the same filter
///     .with(tracing_subscriber::fmt::layer().with_filter(filter.clone()))
///     // robit file logging; None (disabled / open failed) is a valid layer
///     .with(log_file_layer(app_config.as_ref(), &working_dir, filter))
///     .init();
/// ```
///
/// Note: unlike `init_logging`, the *initial* path is not announced via
/// `tracing::info!` here — the subscriber is usually not installed yet while
/// layers are being built, so that event would be dropped. A **rotation** is
/// announced (from the write path, once per day), because by then the
/// subscriber exists.
pub fn log_file_layer<S>(
    app_config: Option<&AppConfig>,
    working_dir: &Path,
    filter: EnvFilter,
) -> Option<Box<dyn Layer<S> + Send + Sync + 'static>>
where
    S: Subscriber + Send + Sync + 'static + for<'a> LookupSpan<'a>,
{
    let rotating = match file_logger(app_config, working_dir, true) {
        FileLogger::On(logger) => logger,
        FileLogger::Off => return None,
        FileLogger::Failed(e) => {
            eprintln!(
                "Failed to open log file: {}. Skipping file logging.",
                e
            );
            return None;
        }
    };

    let offset = local_utc_offset();
    let timer = local_timer(offset);
    let file_writer =
        tracing_subscriber::fmt::writer::MakeWriterExt::with_max_level(rotating, tracing::Level::TRACE);

    let layer = tracing_subscriber::fmt::layer()
        .with_writer(file_writer)
        .with_ansi(false)
        .with_timer(timer)
        .with_filter(filter);

    Some(Box::new(layer))
}

/// Install a panic hook that records panics through the tracing subscriber
/// (so they land in the log file) before chaining to the previous hook (which
/// prints to stderr).
///
/// Without this, a panic in a spawned task goes to stderr only. A binary run
/// detached (e.g. the robit-qq server under nohup/systemd with stderr in a
/// separate file) then leaves no trace in the tracing log, and the failure
/// looks like an unexplained silent stall. This is exactly what masked the QQ
/// gateway supervisor panic ("JoinHandle polled after completion"): it
/// appeared in err.log (stderr) but never in the tracing log, so the server
/// silently lost its QQ connection after every ~30-min gateway rotation.
///
/// Must be called AFTER the tracing subscriber is initialized, otherwise the
/// `tracing::error!` is dropped (no subscriber). The hook chains to whatever
/// hook was installed before it, so an existing hook still runs - e.g. the TUI
/// installs its terminal-restore hook after `init_logging_silent`, so its
/// `take_hook` captures this one and the chain becomes: TUI restore -> tracing
/// log -> default stderr.
///
/// Public so hosts that compose their own subscriber registry (instead of
/// using `init_logging`) can install the same panic capture - call it right
/// after `.init()`.
pub fn install_panic_hook() {
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // Best-effort message extraction. `panic!("literal")` yields `&'static str`,
        // `panic!("{}", x)` yields `String`; anything else falls back to a placeholder
        // so the log line is still useful.
        let payload_msg: String = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "<non-string panic payload>".to_string()
        };
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "<unknown location>".to_string());
        let thread_name = std::thread::current().name().unwrap_or("<unnamed>").to_string();

        // The default target is the module path (`robit_ai::logging`), which
        // the `robit_ai` EnvFilter directive (always added by `build_filter`)
        // matches, so this passes the filter in every config. `error!` is used
        // because a panic is always severe, and error >= any configured level
        // except `off`.
        tracing::error!(
            "thread '{}' panicked at {}: {}",
            thread_name,
            location,
            payload_msg
        );

        // Chain to the previous hook (default: stderr) so existing behavior is
        // preserved.
        previous_hook(info);
    }));
}

/// Initialize logging with optional app config and a target crate name.
///
/// Priority order:
/// 1. `RUST_LOG` environment variable (full control; see the module docs —
///    nothing of robit's own defaults survives it)
/// 2. `app.log_level` from config.toml (sets global level)
/// 3. Defaults to `info` for the target crate and all robit crates (core +
///    platform), and `warn` for third-party crates
///
/// If `app.log_file = true`, logs are also written to:
///   {working_dir}/.robit/logs/robit-YYYY-MM-DD.log
/// rolled automatically when the local date changes.
///
/// # Arguments
/// - `app_config`: Optional `AppConfig` from config.toml
/// - `target_crate`: Name of the target crate (e.g. "robit", "robit_qq")
/// - `working_dir`: Working directory for the agent (where .robit/logs is created)
/// - `additional_directives`: Optional additional `Directive`s for specific crates
pub fn init_logging(
    app_config: Option<&AppConfig>,
    target_crate: &str,
    working_dir: &PathBuf,
    additional_directives: &[&str],
) {
    let filter = build_log_filter(app_config, &[target_crate], additional_directives);

    // Local time offset, used for both the timestamp format and the daily log
    // file name. Falls back to UTC if undeterminable.
    let offset = local_utc_offset();
    let timer = local_timer(offset);

    let rotating = match file_logger(app_config, working_dir, false) {
        FileLogger::On(logger) => Some(logger),
        FileLogger::Off => None,
        FileLogger::Failed(e) => {
            // Fallback to console-only logging
            eprintln!("Failed to open log file: {}. Falling back to console-only logging.", e);
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_timer(timer)
                .init();
            install_panic_hook();
            return;
        }
    };

    match rotating {
        Some(rotating) => {
            // Log to both console and file
            let path = rotating.current_path();
            let file_writer = tracing_subscriber::fmt::writer::MakeWriterExt::with_max_level(
                rotating,
                tracing::Level::TRACE,
            );

            let console_layer = tracing_subscriber::fmt::layer()
                .with_writer(std::io::stdout)
                .with_timer(timer.clone())
                .with_filter(filter.clone());

            let file_layer = tracing_subscriber::fmt::layer()
                .with_writer(file_writer)
                .with_ansi(false)
                .with_timer(timer.clone())
                .with_filter(filter);

            // Combine layers
            let registry = tracing_subscriber::registry()
                .with(console_layer)
                .with(file_layer);

            registry.init();

            tracing::info!("Logging to file: {}", path.display());
        }
        None => {
            // Console-only logging (default)
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_timer(timer)
                .init();
        }
    }

    // Install after the subscriber is set up so panics are captured in the log.
    install_panic_hook();
}

/// Initialize logging but discard console output (for TUI mode).
///
/// Same as `init_logging` but logs go to `/dev/null` instead of stdout, so
/// they don't corrupt the terminal UI. When `app.log_file = true`, logs are
/// still written to `{working_dir}/.robit/logs/robit-YYYY-MM-DD.log` - only
/// console output is suppressed.
pub fn init_logging_silent(
    app_config: Option<&AppConfig>,
    target_crate: &str,
    working_dir: &PathBuf,
    additional_directives: &[&str],
) {
    let filter = build_log_filter(app_config, &[target_crate], additional_directives);

    let offset = local_utc_offset();
    let timer = local_timer(offset);

    let rotating = match file_logger(app_config, working_dir, false) {
        FileLogger::On(logger) => Some(logger),
        FileLogger::Off => None,
        FileLogger::Failed(e) => {
            // Fallback to silent logging
            eprintln!("Failed to open log file: {}. Falling back to silent logging.", e);
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_writer(std::io::sink)
                .with_timer(timer)
                .init();
            install_panic_hook();
            return;
        }
    };

    match rotating {
        Some(rotating) => {
            // TUI mode: no console output, but write to file.
            let path = rotating.current_path();
            let file_writer =
                tracing_subscriber::fmt::writer::MakeWriterExt::with_max_level(
                    rotating,
                    tracing::Level::TRACE,
                );
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_writer(file_writer)
                .with_ansi(false)
                .with_timer(timer)
                .init();
            tracing::info!("Logging to file: {}", path.display());
        }
        None => {
            // No file logging configured: discard all logs (TUI mode).
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_writer(std::io::sink)
                .with_timer(timer)
                .init();
        }
    }

    // Install after the subscriber is set up so panics are captured in the log.
    install_panic_hook();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serializes every test that touches `RUST_LOG` *and* every test that
    /// builds a filter: `std::env::set_var` is process-global, so without this a
    /// test asserting the default path could observe another test's override and
    /// fail nondeterministically.
    static ENV: Mutex<()> = Mutex::new(());

    /// Skip the config-derived assertions when the developer really did set a
    /// non-empty `RUST_LOG` — it takes full precedence, so there is nothing
    /// deterministic to assert. (An empty value must NOT skip: that is the
    /// regression this module fixed, and it is covered explicitly.)
    fn rust_log_blocks_assertions() -> bool {
        rust_log_overrides()
    }

    /// A writable temp dir for this test, created and cleaned up by the caller.
    ///
    /// Location priority: cargo's target-specific tmpdir (set for integration
    /// tests) → `<workspace>/target/test-tmp` derived from the manifest dir.
    /// The fallback matters: a sandboxed test runner cannot write the system
    /// temp directory (access denied), which is why the pre-existing cleanup
    /// test used to fail for an environmental reason instead of a real one.
    /// `target/` is always writable (cargo itself writes there) and gitignored.
    fn temp_dir(tag: &str) -> PathBuf {
        let root = std::env::var_os("CARGO_TARGET_TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp"));
        let dir = root.join(format!("robit-log-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("test temp dir must be creatable");
        dir
    }

    /// Take the env serialization lock (poison-tolerant: a panicked test leaves
    /// a `()` behind, which is still fine to hold).
    fn env_guard() -> MutexGuard<'static, ()> {
        match ENV.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// `cleanup_old_logs` must delete only old `robit-*.log` files: keep recent
    /// robit logs, and leave non-matching files (e.g. `err.log`) untouched
    /// regardless of age. `retention_days == 0` disables cleanup entirely.
    #[test]
    fn cleanup_old_logs_deletes_old_keeps_recent_and_ignores_others() {
        let dir = temp_dir("cleanup");
        std::fs::create_dir_all(&dir).unwrap();

        // mtime far in the past => older than any reasonable retention window.
        let ancient = SystemTime::now() - Duration::from_secs(60 * 86_400); // 60 days ago

        let write_with_mtime = |name: &str, mtime: SystemTime| {
            let path = dir.join(name);
            let f = std::fs::File::create(&path).unwrap();
            f.set_modified(mtime).unwrap();
            path
        };

        let old = write_with_mtime("robit-2000-01-01.log", ancient); // should be deleted
        let recent = write_with_mtime("robit-2099-01-01.log", SystemTime::now()); // keep
        let other = write_with_mtime("err.log", ancient); // untouched (non-robit)

        cleanup_old_logs(&dir, 14);

        assert!(!old.exists(), "old robit-*.log should be deleted");
        assert!(recent.exists(), "recent robit-*.log should be kept");
        assert!(other.exists(), "non-robit file should be untouched");

        // retention_days == 0 disables cleanup: even ancient files survive.
        let old2 = write_with_mtime("robit-2001-01-01.log", ancient);
        cleanup_old_logs(&dir, 0);
        assert!(old2.exists(), "retention_days=0 should disable cleanup");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `build_log_filter` reflects the configured level across the whole
    /// surface it governs (host targets + robit crates).
    #[test]
    fn build_log_filter_reflects_configured_level() {
        let _env = env_guard();
        if rust_log_blocks_assertions() {
            return;
        }

        let app = AppConfig {
            log_level: Some("error".to_string()),
            ..Default::default()
        };
        let filter = build_log_filter(Some(&app), &["host_a", "host_b"], &[]);
        let directives = filter.to_string();
        // Host targets and robit crates all follow the configured level
        for target in [
            "host_a=error",
            "host_b=error",
            "robit_ai=error",
            "robit_agent=error",
        ] {
            assert!(directives.contains(target), "missing {} in {}", target, directives);
        }

        // Default (no config) is info
        let filter = build_log_filter(None, &["host_a"], &[]);
        let directives = filter.to_string();
        assert!(directives.contains("host_a=info"), "in {}", directives);
        assert!(directives.contains("robit_ai=info"), "in {}", directives);
    }

    /// A host target that IS a robit crate is not added twice; additional
    /// directives pass through verbatim; third-party crates default to warn.
    #[test]
    fn build_log_filter_dedupes_and_passes_directives() {
        let _env = env_guard();
        if rust_log_blocks_assertions() {
            return;
        }

        let filter = build_log_filter(None, &["robit_ai"], &["other_crate=trace"]);
        let directives = filter.to_string();
        assert!(directives.contains("other_crate=trace"), "in {}", directives);
        assert!(directives.contains("tokio=warn"), "in {}", directives);

        // The directive list is a Display of `Directive`s; count occurrences
        // of "robit_ai=" to verify the robit crate wasn't duplicated.
        let count = directives.matches("robit_ai=").count();
        assert_eq!(count, 1, "in {}", directives);
    }

    /// **L1**: platform crates are enabled without the embedder naming them,
    /// so an embedded adapter's `warn!` diagnostics can never be silently
    /// swallowed to `ERROR`-only again. The broad prefix directive is the net
    /// for a platform crate nobody added to the list.
    #[test]
    fn build_log_filter_allows_platform_crates() {
        let _env = env_guard();
        if rust_log_blocks_assertions() {
            return;
        }

        let filter = build_log_filter(None, &["host"], &[]);
        let directives = filter.to_string();
        for target in [
            "robit_wechat=info",
            "robit_qq=info",
            "robit_feishu=info",
            "robit=info",
        ] {
            assert!(
                directives.contains(target),
                "missing {} in {} — an embedder that does not name the crate \
                 would lose every log line below ERROR",
                target,
                directives
            );
        }

        // Uniqueness, same shape as `host_can_still_override_a_platform_crate`:
        // the named list must emit `robit_feishu` exactly once.
        assert_eq!(
            directives.matches("robit_feishu=").count(),
            1,
            "exactly one robit_feishu directive, in {}",
            directives
        );

        // The configured level, not a hardcoded info.
        let app = AppConfig {
            log_level: Some("warn".to_string()),
            ..Default::default()
        };
        let directives = build_log_filter(Some(&app), &["host"], &[]).to_string();
        assert!(directives.contains("robit_wechat=warn"), "in {}", directives);
    }

    /// **L1 reversibility**: widening the whitelist must not take away the
    /// host's ability to quiet or raise one crate. `EnvFilter` matches the
    /// longest target first and replaces same-target directives added later, so
    /// an explicit directive always wins over both the named list and the
    /// prefix catch-all. Pinned as a test because reordering the `add_directive`
    /// calls would silently break it.
    #[test]
    fn host_can_still_override_a_platform_crate() {
        let _env = env_guard();
        if rust_log_blocks_assertions() {
            return;
        }

        let directives = build_log_filter(None, &["host"], &["robit_wechat=off"]).to_string();
        assert!(
            directives.contains("robit_wechat=off"),
            "additional_directives must override the built-in platform directive: {}",
            directives
        );
        assert_eq!(
            directives.matches("robit_wechat=").count(),
            1,
            "exactly one robit_wechat directive, in {}",
            directives
        );

        // Same via host_targets (the crate is skipped as a built-in, so it is
        // not emitted twice).
        let directives = build_log_filter(None, &["robit_qq"], &[]).to_string();
        assert_eq!(
            directives.matches("robit_qq=").count(),
            1,
            "in {}",
            directives
        );
    }

    /// **L1**: `RUST_LOG` set to an empty value must behave like "unset"
    /// (robit's whitelist still applied), while a real value still takes the
    /// whole filter over.
    #[test]
    fn empty_rust_log_does_not_disable_robit_defaults() {
        // This test mutates the process-wide env var, so it holds the shared
        // lock for its whole body; every other filter test takes it too.
        // SAFETY: Edition 2024 起 set_var/remove_var 是 unsafe fn，上述 `env_guard()`
        // 串行化正是它要求的“无并发读写方”前提（见 :832 注释）。
        let _env = env_guard();
        let previous = std::env::var_os("RUST_LOG");
        unsafe { std::env::set_var("RUST_LOG", "") };

        let directives = build_log_filter(None, &["host_a"], &[]).to_string();
        assert!(
            directives.contains("robit_wechat=info"),
            "empty RUST_LOG must not silence the workspace: {}",
            directives
        );
        assert!(directives.contains("host_a=info"), "in {}", directives);

        unsafe { std::env::set_var("RUST_LOG", "only_this=trace") };
        let directives = build_log_filter(None, &["host_a"], &[]).to_string();
        assert!(
            directives.contains("only_this=trace"),
            "in {}",
            directives
        );
        assert!(
            !directives.contains("robit_wechat="),
            "a non-empty RUST_LOG must still own the filter entirely: {}",
            directives
        );

        // Restore the environment for other tests in this binary.
        match previous {
            Some(value) => unsafe { std::env::set_var("RUST_LOG", value) },
            None => unsafe { std::env::remove_var("RUST_LOG") },
        }
    }

    /// The file layer is opt-in (`app.log_file`).
    #[test]
    fn log_file_layer_disabled_returns_none() {
        let _env = env_guard();
        let filter = build_log_filter(None, &[], &[]);
        assert!(
            log_file_layer::<tracing_subscriber::Registry>(None, Path::new("."), filter).is_none()
        );
    }

    /// **L2**: a long-running process must not keep writing yesterday's file.
    /// Crossing local midnight has to produce a second, correctly named file,
    /// leave the first one's bytes alone, and not re-create the directory.
    #[test]
    fn file_layer_rolls_at_local_midnight() {
        let _env = env_guard();
        let dir = temp_dir("rotate");
        let logs = dir.join(".robit").join("logs");

        // Clock seam: start late in the day, then jump past midnight.
        let day = Arc::new(std::sync::atomic::AtomicI32::new(0));
        let clock_day = Arc::clone(&day);
        let base = time::macros::datetime!(2026-12-01 23:59:00 UTC);

        let rotating = RotatingLogFile::with_clock(
            &dir,
            UtcOffset::UTC,
            14,
            false,
            move || {
                let offset = clock_day.load(std::sync::atomic::Ordering::SeqCst);
                base + time::Duration::days(offset as i64)
            },
        )
        .unwrap();

        let filter = build_log_filter(None, &["robit_log_test"], &[]);
        let layer = tracing_subscriber::fmt::layer()
            .with_writer(
                tracing_subscriber::fmt::writer::MakeWriterExt::with_max_level(
                    rotating,
                    tracing::Level::TRACE,
                ),
            )
            .with_ansi(false)
            .with_timer(local_timer(UtcOffset::UTC))
            .with_filter(filter);
        let subscriber = tracing_subscriber::registry().with(layer);

        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(target: "robit_log_test", "before-midnight");
            day.store(1, std::sync::atomic::Ordering::SeqCst);
            tracing::info!(target: "robit_log_test", "after-midnight");
            // And again on the new day: no third file, no churn.
            tracing::info!(target: "robit_log_test", "still-new-day");
        });

        let mut names: Vec<String> = std::fs::read_dir(&logs)
            .expect("logs dir must exist")
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec!["robit-2026-12-01.log", "robit-2026-12-02.log"],
            "exactly one file per local date"
        );

        let day1 = std::fs::read_to_string(logs.join("robit-2026-12-01.log")).unwrap();
        let day2 = std::fs::read_to_string(logs.join("robit-2026-12-02.log")).unwrap();
        assert!(day1.contains("before-midnight"), "in {}", day1);
        assert!(!day1.contains("after-midnight"), "old file must not grow: {}", day1);
        assert!(day2.contains("after-midnight"), "in {}", day2);
        assert!(day2.contains("still-new-day"), "in {}", day2);
        // The boundary is announced **inside the new file** (written directly,
        // not via `tracing` — the writer path must never re-enter the
        // subscriber), so an operator can see where a day's log starts.
        assert!(
            day2.contains("Logging to file:"),
            "rotation must announce the new file: {}",
            day2
        );
        assert!(
            !day1.contains("Logging to file:"),
            "banner=false: no announcement on the initial open: {}",
            day1
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **L2**: same-day restarts keep appending to one file (pre-existing
    /// behavior the rotation change must not disturb).
    #[test]
    fn same_day_reopen_appends() {
        let dir = temp_dir("append");
        let first = RotatingLogFile::new(&dir, UtcOffset::UTC, 14, false).unwrap();
        let path = first.current_path();
        {
            let mut writer = first.make_writer();
            let _ = writer.write_all(b"line-one\n");
        }
        drop(first);

        let second = RotatingLogFile::new(&dir, UtcOffset::UTC, 14, false).unwrap();
        assert_eq!(second.current_path(), path, "same day => same file");
        {
            let mut writer = second.make_writer();
            let _ = writer.write_all(b"line-two\n");
        }

        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.matches("line-").count(), 2, "in {}", text);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **L2**: with `banner = true` (the [`log_file_layer`] host path, whose
    /// subscriber does not exist yet while layers are built) the current file
    /// path is announced on the initial open too, so an operator can tell which
    /// file a run is writing without guessing from the directory listing.
    /// **L2 regression guard**: moving the path/open/cleanup dance into the
    /// rotating writer must not lose the documented startup cleanup
    /// (`app.log_retention_days`), which used to happen inline in all three
    /// entry points.
    #[test]
    fn construction_runs_retention_cleanup() {
        let dir = temp_dir("startup-cleanup");
        let logs = logs_dir_of(&dir);
        std::fs::create_dir_all(&logs).unwrap();
        let ancient = SystemTime::now() - Duration::from_secs(60 * 86_400);
        let old = logs.join("robit-2000-01-01.log");
        std::fs::File::create(&old).unwrap().set_modified(ancient).unwrap();

        let logger = RotatingLogFile::new(&dir, UtcOffset::UTC, 14, false).unwrap();
        assert!(!old.exists(), "startup cleanup must still run");
        // The freshly opened file must survive its own cleanup pass.
        assert!(logger.current_path().exists());
        drop(logger);

        // retention_days == 0 disables it entirely.
        std::fs::File::create(&old)
            .unwrap()
            .set_modified(ancient)
            .unwrap();
        let logger = RotatingLogFile::new(&dir, UtcOffset::UTC, 0, false).unwrap();
        assert!(old.exists(), "retention 0 must keep everything");
        drop(logger);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn banner_on_open_announces_path() {
        let dir = temp_dir("banner");
        let logger = RotatingLogFile::new(&dir, UtcOffset::UTC, 14, true).unwrap();
        let path = logger.current_path();
        drop(logger);

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("Logging to file:"), "in {}", text);
        assert!(text.contains("robit-"), "path in {}", text);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
