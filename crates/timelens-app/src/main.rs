#![cfg(windows)]
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app_icon;
mod appearance;
mod apps_ui;
mod background;
mod categories_ui;
mod collection_ui;
mod collector_link;
mod collector_task;
mod data_ui;
mod file_dialog;
mod general_ui;
mod heavy_task;
mod history;
mod i18n;
mod icon_cache;
mod labels;
mod live_input;
mod local_config;
mod maintenance_ui;
mod options;
mod pause;
#[cfg(debug_assertions)]
mod qa;
mod recovery;
mod short_apps;
mod snapshot;
mod snapshot_grid;
mod snapshot_scale;
mod snapshot_ui;
mod startup;
mod state;
mod status_ui;
mod storage_errors;
mod storage_lock;
mod timeline_ui;
mod timeline_view;
mod tray;
mod trend_ui;
mod ui_model;
mod ui_refresh;
mod ui_scale;
mod ui_tick;
mod window_chrome;
mod window_placement;
#[cfg(test)]
mod window_tests;

use i18n::tr;
use std::{
    cell::{Cell, RefCell},
    env,
    path::PathBuf,
    rc::Rc,
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use timelens_ipc::{
    COLLECTOR_RESET_REQUEST_FILE, PROTOCOL_VERSION, SingleInstanceGuard, current_pipe_name,
    diagnostics, require_elevated_peer, run_server_probe, trust_peer_directory,
};
use timelens_storage::Storage;

// Shared by most pages, so they reach them from the crate root.
use apps_ui::{LIVE_REFRESH, apps_scope};
use collector_link::COLLECTOR_NAMES;
use labels::{
    clock_label, format_bytes, format_duration, gap_reason_label, grouped_count, moment_label,
    ratio, retention_label, snapshot_policy_label, snapshot_reason_label, snapshot_time_label,
    span_label, unix_time_ms,
};
use options::Options;
use state::{AppsScope, RangeOrigin, SnapshotUiState, UiState};
use storage_lock::lock_storage;
use timeline_ui::refresh_timeline;

slint::include_modules!();

/// How often the maintenance thread runs the daily integrity check when due and
/// the retention cleanup. Snapshots and settings changes clean up on their own,
/// so history past its retention lingers at most this long.
const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// How long after the start its first run waits. Opening the dataset has just
/// checked it, and history that expired while Timelens was off can wait a little
/// longer. Runs shorter than this leave it to the next longer one.
const MAINTENANCE_DELAY: Duration = Duration::from_secs(3 * 60);

/// Timelens runs as the signed-in user; only the collector is elevated.
fn require_ordinary_privilege() -> Result<()> {
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation},
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };
    let mut token = std::ptr::null_mut();
    // SAFETY: The current-process pseudo handle needs no closing and `token` is a live out value.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        bail!(tr!("无法检查 Timelens 进程权限"));
    }
    let mut elevation = TOKEN_ELEVATION::default();
    let mut returned = 0;
    // SAFETY: `token` is open, and the output pointer and size describe the same live TOKEN_ELEVATION.
    let success = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            (&mut elevation as *mut TOKEN_ELEVATION).cast(),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
    };
    // SAFETY: `token` was opened above, is closed once and not used again.
    unsafe {
        CloseHandle(token);
    }
    if success == 0 || elevation.TokenIsElevated != 0 {
        bail!(tr!("Timelens 只允许以普通权限运行，请正常启动 Timelens"));
    }
    Ok(())
}

/// How `--uninstall-data` ends when everything it could find is deleted but the data or
/// a copy of it may be somewhere else. The uninstaller goes on and tells the user;
/// `maintenance.ps1` and `Timelens.iss` know the number.
const COPY_MAY_REMAIN: i32 = 20;

/// Deletes everything Timelens keeps for this user, when the uninstaller asks.
/// Returns what to tell the user of data that may still be somewhere.
fn delete_user_data(options: &Options) -> Result<Vec<String>> {
    let _instance = SingleInstanceGuard::acquire_core()?;
    let _collector =
        SingleInstanceGuard::acquire_collector().context(tr!("删除数据前必须先停止采集器"))?;
    let control = options.control_directory()?;
    let data = local_config::resolve_for_deletion(&control)?;
    local_config::delete_user_data(&control, &data)
}

fn main() -> Result<()> {
    run().inspect_err(|error| diagnostics::record(&format!("exited with an error: {error:#}")))
}

fn run() -> Result<()> {
    storage_errors::install();
    let options = Options::parse(env::args_os().skip(1))?;
    if let Ok(control) = options.control_directory() {
        i18n::init(&control);
    }
    require_ordinary_privilege()?;
    if options.shutdown {
        tray::activate_existing(true);
        return Ok(());
    }
    // The installer runs this once as the signed-in user, before the core's task
    // first starts, to place a new dataset in the directory chosen at setup.
    if let Some(destination) = &options.initial_data_location {
        if options.data_directory.is_some() || env::var_os("TIMELENS_DATA_DIR").is_some() {
            bail!("--set-data-location only applies to the default dataset");
        }
        let _instance = SingleInstanceGuard::acquire_core()?;
        let control = options.control_directory()?;
        if !local_config::adopt_initial(&control, destination)? {
            println!("existing Timelens data keeps its location");
        }
        return Ok(());
    }
    if options.uninstall_data {
        // Logging starts only once there is something to tell: the log is among what
        // gets deleted.
        let log = || {
            if let Ok(control) = options.control_directory() {
                let _ = std::fs::create_dir_all(&control);
                diagnostics::install(control.join(diagnostics::CORE_LOG_FILE), "Timelens");
            }
        };
        let left = delete_user_data(&options).inspect_err(|_| log())?;
        if !left.is_empty() {
            log();
            for line in left {
                diagnostics::record(&line);
            }
            std::process::exit(COPY_MAY_REMAIN);
        }
        return Ok(());
    }
    #[cfg(debug_assertions)]
    let qa_headless = qa::start_headless(options.data_directory.as_deref())?;
    #[cfg(not(debug_assertions))]
    let qa_headless = false;
    let waiting_since = std::time::Instant::now();
    let _instance = loop {
        // A headless QA run leaves the singleton to the installed core.
        if qa_headless {
            break None;
        }
        match SingleInstanceGuard::acquire_core() {
            Ok(instance) => break Some(instance),
            Err(_) if options.recover && waiting_since.elapsed() < Duration::from_secs(30) => {
                thread::sleep(Duration::from_millis(100));
            }
            Err(error) => {
                // The running core may still be starting, for example right after
                // install or logon; give its tray window a moment to appear.
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    if tray::activate_existing(false) {
                        return Ok(());
                    }
                    if Instant::now() >= deadline {
                        break;
                    }
                    thread::sleep(Duration::from_millis(200));
                }
                return Err(error)
                    .context("Timelens is already running, but its window is not ready");
            }
        }
    };
    let control_directory = options.control_directory()?;
    // Beside the collector's log: the control directory stays put when the
    // dataset moves.
    if !qa_headless {
        diagnostics::install(
            control_directory.join(diagnostics::CORE_LOG_FILE),
            "Timelens",
        );
    }
    // The singleton proves no previous core maintenance operation remains alive.
    match std::fs::remove_file(control_directory.join(COLLECTOR_RESET_REQUEST_FILE)) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let data_directory = options.data_directory();
    // Before the recovery window can open: work cut short there would otherwise
    // pile up, a whole dataset each time, until the disk is full. A headless QA run
    // has no singleton to say that nothing is running.
    if !qa_headless {
        let data = data_directory.as_ref().unwrap_or(&control_directory);
        if let Err(error) = data_ui::remove_unfinished_work(&control_directory, data) {
            diagnostics::record(&format!(
                "unfinished work could not be cleaned up yet: {error}"
            ));
        }
    }
    let mut storage = recovery::open(data_directory, &control_directory, options.recover)?;
    storage.set_control_directory(&control_directory)?;
    let data_directory = storage.data_directory().to_path_buf();
    storage.record_component_health("core", PROTOCOL_VERSION, None)?;
    let collector_task = options.collector_task();
    if let Some(task) = &collector_task {
        match collector_task::registered_collector(task) {
            Ok(Some(collector)) => {
                if let Err(error) = trust_peer_directory(&collector.directory) {
                    eprintln!(
                        "collector directory {} is unavailable: {error}",
                        collector.directory.display()
                    );
                }
                if collector.highest_privileges {
                    require_elevated_peer()?;
                }
            }
            Ok(None) => {}
            // Nothing says that its collector may be unelevated.
            Err(error) => {
                eprintln!("collector task {task} could not be read: {error}");
                require_elevated_peer()?;
            }
        }
    }
    let pipe_name = match options.pipe_name {
        Some(name) => name,
        // Its own pipe keeps the installed core's collector away from QA data.
        None if qa_headless => format!(r"\\.\pipe\Timelens.qa.{}", std::process::id()),
        None => current_pipe_name()?,
    };

    if options.handshake_once {
        let report = run_server_probe(&pipe_name, COLLECTOR_NAMES)?;
        storage.record_component_health(
            "collector",
            PROTOCOL_VERSION,
            Some(report.peer_process_id),
        )?;
        println!(
            "collector handshake ok: pid={} session={} path={} verification={:?}",
            report.peer_process_id,
            report.peer_session_id,
            report.peer_path.display(),
            report.verification
        );
        return Ok(());
    }

    let storage = Arc::new(Mutex::new(storage));
    if options.snapshot_once {
        let summary = snapshot::capture_now(&storage, &data_directory)?;
        println!(
            "snapshot capture complete: {}",
            snapshot_ui::capture_message(&summary)
        );
        return Ok(());
    }
    snapshot::spawn_scheduler(Arc::clone(&storage), data_directory.clone());
    if let Some(task) = &collector_task {
        collector_task::spawn_watchdog(task.clone());
    }
    let maintenance_storage = Arc::clone(&storage);
    thread::spawn(move || {
        // Both steps hold the storage, and on a day's first start the check reads
        // all of it. The window and the tray come first.
        thread::sleep(MAINTENANCE_DELAY);
        loop {
            // Each step runs on its own, so one that fails (as the integrity check
            // does on a quarantined dataset) does not skip the other; failures are
            // recorded instead of dropped.
            let checked = background::with_storage(&maintenance_storage, |storage| {
                storage
                    .maintenance()
                    .periodic_integrity_check(unix_time_ms())?;
                Ok(())
            });
            if let Err(error) = checked {
                diagnostics::record(&format!("periodic integrity check failed: {error:#}"));
            }
            let cleaned = background::with_storage(&maintenance_storage, |storage| {
                storage.maintenance().apply_retention(unix_time_ms())?;
                Ok(())
            });
            if let Err(error) = cleaned {
                diagnostics::record(&format!("retention cleanup failed: {error:#}"));
            }
            thread::sleep(MAINTENANCE_INTERVAL);
        }
    });

    run_window(
        storage,
        data_directory,
        pipe_name,
        options.background,
        collector_task,
    )
}

/// Builds the main window: each page installs its own callbacks, then the
/// timer keeps them current until the event loop ends.
fn run_window(
    storage: Arc<Mutex<Storage>>,
    data_directory: PathBuf,
    pipe_name: String,
    background: bool,
    collector_task: Option<String>,
) -> Result<()> {
    let window = AppWindow::new()?;
    window.global::<AppIcons>().on_resize(app_icon::for_display);
    #[cfg(debug_assertions)]
    apply_qa_viewport(&window);
    // The collector control directory never moves, so the UI thread can read it
    // without taking the storage lock.
    let (storage_status, control_directory) = {
        let storage = lock_storage(&storage)?;
        (
            format!(
                "SQLCipher {} · schema v{}",
                storage.cipher_version(),
                storage.schema_version()?
            ),
            storage.control_directory().to_path_buf(),
        )
    };
    // Before the first frame, so the window opens in the chosen look.
    appearance::install(&window, control_directory.clone());
    ui_scale::install(&window, control_directory.clone());
    // What Rust wrote is rewritten on the next tick, with the state it needs.
    let relabel_pending = Rc::new(Cell::new(false));
    let relabel = Rc::clone(&relabel_pending);
    i18n::install(&window, control_directory.clone(), move |_| {
        relabel.set(true)
    });
    let _pause_timer = pause::install(&window, control_directory.clone());
    short_apps::load(&control_directory);
    let settings = window.global::<SettingsState>();
    settings.set_short_apps_hidden(short_apps::current().on);
    settings.set_short_apps_seconds(short_apps::current().seconds.to_string().into());
    settings.set_storage_status(storage_status.into());
    window
        .global::<ShellState>()
        .set_collector_status(tr!("等待受信采集器事件…").into());
    settings.set_build_version(env!("CARGO_PKG_VERSION").into());

    let collector_statuses =
        collector_link::spawn(Arc::clone(&storage), pipe_name, window.as_weak());

    let ui_state = Rc::new(RefCell::new(timeline_ui::today_state()));
    let snapshot_state = Rc::new(RefCell::new(SnapshotUiState::default()));
    let history_state = Rc::new(RefCell::new(history::HistoryState::new()));
    let (action_sender, action_receiver) = mpsc::channel();
    let actions = background::Actions::new(Arc::clone(&storage), action_sender);

    status_ui::install(&window);
    timeline_ui::install(
        &window,
        Arc::clone(&storage),
        Rc::clone(&ui_state),
        actions.clone(),
    );
    apps_ui::install(
        &window,
        Rc::clone(&ui_state),
        actions.clone(),
        control_directory.clone(),
    );
    history::install(
        &window,
        Arc::clone(&storage),
        Rc::clone(&ui_state),
        Rc::clone(&history_state),
    );
    maintenance_ui::install(&window, &actions);
    snapshot_ui::install(
        &window,
        &storage,
        &data_directory,
        &ui_state,
        &snapshot_state,
        &actions,
    );
    apps_ui::install_export_callback(&window, Rc::clone(&ui_state), actions.clone());

    refresh_timeline(&window, &storage, &ui_state)?;
    history::refresh(&window, &storage, &history_state)?;

    data_ui::install(&window, Arc::clone(&storage), Rc::clone(&snapshot_state));
    #[cfg(debug_assertions)]
    let tray_wanted = !qa::headless();
    #[cfg(not(debug_assertions))]
    let tray_wanted = true;
    // Headless QA shows no tray icon, and its tray window would answer for the
    // installed core.
    if tray_wanted {
        tray::install(&window, Arc::clone(&storage), control_directory.clone())?;
    }
    general_ui::install(&window, collector_task);
    collection_ui::install(&window, Arc::clone(&storage), Rc::clone(&ui_state))?;
    categories_ui::install(&window, Arc::clone(&storage));

    let timer = ui_tick::UiTick::new(
        storage,
        control_directory,
        ui_state,
        snapshot_state,
        history_state,
        actions,
        collector_statuses,
        action_receiver,
        relabel_pending,
    )
    .start(&window, background);
    if !background {
        window.show()?;
        window_chrome::hook(&window);
        window_placement::open_main(&window);
    }
    #[cfg(debug_assertions)]
    let _qa_timer = qa::install(&window);
    slint::run_event_loop_until_quit()?;
    drop(timer);
    Ok(())
}

/// A debug-only viewport override keeps native visual QA reproducible.
#[cfg(debug_assertions)]
fn apply_qa_viewport(window: &AppWindow) {
    if let Ok(viewport) = std::env::var("TIMELENS_QA_VIEWPORT")
        && let Some((width, height)) = viewport
            .split_once('x')
            .and_then(|(w, h)| Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?)))
        && (960..=3840).contains(&width)
        && (600..=2160).contains(&height)
    {
        window
            .window()
            .set_size(slint::LogicalSize::new(width as f32, height as f32));
    }
}

#[cfg(test)]
mod tests {
    use super::COPY_MAY_REMAIN;

    /// Any other number stops the uninstaller, as a failure does.
    #[test]
    fn the_uninstaller_knows_the_number_for_data_that_may_remain() {
        let installer = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../installer");
        for (script, line) in [
            (
                "maintenance.ps1",
                format!("$copyMayRemain = {COPY_MAY_REMAIN}"),
            ),
            (
                "Timelens.iss",
                format!("CopyMayRemainCode = {COPY_MAY_REMAIN};"),
            ),
        ] {
            let text = std::fs::read_to_string(installer.join(script)).unwrap();
            assert!(text.lines().any(|found| found.trim() == line), "{line}");
        }
    }
}
