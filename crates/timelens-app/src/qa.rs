//! Debug-only visual QA: with TIMELENS_QA_CAPTURE=<directory>, walk the main pages
//! once, write each rendered frame as a BMP, then exit. Release builds omit this.
//!
//! Adding TIMELENS_QA_HEADLESS=1 renders in memory instead: no window or tray
//! icon appears, so the run can share the desktop with the installed core.
use std::{
    cell::Cell,
    fs,
    io::Write,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

use anyhow::{Context, bail};
use slint::{
    ComponentHandle, EventLoopError, Model, PhysicalSize, PlatformError, Timer, TimerMode,
    platform::{
        EventLoopProxy, Platform, WindowAdapter,
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    },
};

use crate::{
    AppWindow, CategoryState, CollectionAction, CollectionPage, CollectionState, DataState,
    MovePhase, Page, RangeState, SettingsState, SettingsTab, ShellState, SnapshotState, StatsState,
    StatsTab, TimelineState,
};

static HEADLESS: AtomicBool = AtomicBool::new(false);

/// Whether this run renders in memory, without a window, tray icon or collector.
pub fn headless() -> bool {
    HEADLESS.load(Ordering::Relaxed)
}

/// Switch to the in-memory platform when asked. It must run before any window
/// exists. The run then skips the core's singleton, so it only accepts an
/// explicit `--data-dir` that is not the installed core's dataset.
pub fn start_headless(data_directory: Option<&Path>) -> anyhow::Result<bool> {
    if std::env::var_os("TIMELENS_QA_CAPTURE").is_none()
        || std::env::var_os("TIMELENS_QA_HEADLESS").is_none_or(|value| value != "1")
    {
        return Ok(false);
    }
    let Some(directory) = data_directory else {
        bail!("TIMELENS_QA_HEADLESS requires --data-dir with a separate dataset");
    };
    // A directory that does not exist yet cannot be the installed dataset.
    if let Ok(directory) = fs::canonicalize(directory) {
        let control = crate::local_config::control_directory()?;
        let installed = [crate::local_config::resolve(&control)?, control]
            .iter()
            .filter_map(|path| fs::canonicalize(path).ok())
            .collect::<Vec<_>>();
        // The directory may itself point elsewhere through a data-location file.
        let target = crate::local_config::resolve(&directory)?;
        if [directory, target]
            .iter()
            .any(|path| fs::canonicalize(path).is_ok_and(|path| installed.contains(&path)))
        {
            bail!("TIMELENS_QA_HEADLESS must not open the installed Timelens dataset");
        }
    }
    let (sender, receiver) = mpsc::channel();
    slint::platform::set_platform(Box::new(Headless { sender, receiver }))
        .context("the headless QA platform must be set before any window")?;
    HEADLESS.store(true, Ordering::Relaxed);
    Ok(true)
}

enum Message {
    Invoke(Box<dyn FnOnce() + Send>),
    Quit,
}

struct Headless {
    sender: mpsc::Sender<Message>,
    receiver: mpsc::Receiver<Message>,
}

impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        // The main window's preferred size; TIMELENS_QA_VIEWPORT may override it.
        window.set_size(PhysicalSize::new(1440, 900));
        Ok(window)
    }

    fn run_event_loop(&self) -> Result<(), PlatformError> {
        loop {
            slint::platform::update_timers_and_animations();
            // Frames are rendered only when the capture takes a snapshot.
            let message = match slint::platform::duration_until_next_timer_update() {
                Some(wait) => match self.receiver.recv_timeout(wait) {
                    Ok(message) => message,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
                },
                None => match self.receiver.recv() {
                    Ok(message) => message,
                    Err(_) => return Ok(()),
                },
            };
            match message {
                Message::Invoke(event) => event(),
                Message::Quit => return Ok(()),
            }
        }
    }

    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        Some(Box::new(Proxy(self.sender.clone())))
    }
}

struct Proxy(mpsc::Sender<Message>);

impl EventLoopProxy for Proxy {
    fn quit_event_loop(&self) -> Result<(), EventLoopError> {
        self.0
            .send(Message::Quit)
            .map_err(|_| EventLoopError::EventLoopTerminated)
    }

    fn invoke_from_event_loop(
        &self,
        event: Box<dyn FnOnce() + Send>,
    ) -> Result<(), EventLoopError> {
        self.0
            .send(Message::Invoke(event))
            .map_err(|_| EventLoopError::EventLoopTerminated)
    }
}

type Step = (&'static str, fn(&AppWindow));

fn settings(window: &AppWindow, tab: SettingsTab) {
    window.global::<SettingsState>().set_open(true);
    window.global::<SettingsState>().set_tab(tab);
    window
        .global::<SnapshotState>()
        .set_open(tab == SettingsTab::Snapshots);
    match tab {
        SettingsTab::Snapshots => window.global::<SnapshotState>().invoke_opened(),
        SettingsTab::Rules => {
            // As the settings do: the rules page, not the key statistics.
            window
                .global::<CollectionState>()
                .set_page(CollectionPage::Rules);
            window.global::<CollectionState>().invoke_opened();
        }
        SettingsTab::Categories => window.global::<CategoryState>().invoke_opened(),
        _ => {}
    }
}

/// Pick the history's first activity that has applications used alongside it,
/// or else its first activity.
fn select_activity(window: &AppWindow) {
    let items = window
        .global::<TimelineState>()
        .get_history()
        .iter()
        .collect::<Vec<_>>();
    let entry = items
        .iter()
        .find(|item| item.kind == 2 && item.stack.row_count() > 0)
        .or_else(|| items.iter().find(|item| item.kind == 2));
    if let Some(entry) = entry {
        window
            .global::<TimelineState>()
            .invoke_select(entry.key.clone());
    }
}

const STEPS: &[Step] = &[
    ("01-timeline", |w| {
        w.global::<ShellState>().invoke_navigate(Page::Timeline)
    }),
    ("02-timeline-detail", select_activity),
    ("03-timeline-scrolled", |w| {
        w.global::<TimelineState>().invoke_close();
        w.global::<TimelineState>().set_follow(false);
        w.global::<TimelineState>().set_scroll(-300.0);
    }),
    ("03a-timeline-top", |w| {
        w.global::<TimelineState>().set_scroll(0.0)
    }),
    ("03b-apps", |w| {
        w.global::<TimelineState>().set_follow(true);
        w.global::<TimelineState>()
            .set_to_end(w.global::<TimelineState>().get_to_end() + 1);
        w.global::<StatsState>().set_tab(StatsTab::Apps);
        w.global::<ShellState>().invoke_navigate(Page::Stats);
    }),
    ("04-apps-detail", |w| {
        w.global::<StatsState>().set_detail_open(true);
        w.global::<StatsState>().invoke_app_selected(1);
    }),
    ("05-snapshots", |w| {
        w.global::<StatsState>().set_detail_open(false);
        w.global::<ShellState>().invoke_navigate(Page::Snapshots);
    }),
    ("05a-snapshots-wide-list", |w| {
        w.global::<SnapshotState>().set_list_width(760.0);
        w.global::<SnapshotState>().invoke_step(-1, 1);
    }),
    ("05b-snapshot-viewer", |w| {
        w.global::<SnapshotState>().set_list_width(432.0);
        w.global::<SnapshotState>().set_viewer_open(true);
    }),
    ("05c-stats-keys", |w| {
        w.global::<SnapshotState>().set_viewer_open(false);
        w.global::<StatsState>().set_tab(StatsTab::Keys);
        w.global::<ShellState>().invoke_navigate(Page::Stats);
        w.global::<CollectionState>().set_page(CollectionPage::Keys);
        w.global::<CollectionState>()
            .invoke_action(CollectionAction::LoadKeys);
    }),
    ("06-stats-gaps", |w| {
        w.global::<StatsState>().set_tab(StatsTab::Apps);
        w.global::<StatsState>().set_detail_open(false);
        w.global::<StatsState>().set_gaps_open(true);
    }),
    ("06a-stats-trend", |w| {
        w.global::<StatsState>().set_gaps_open(false);
        w.global::<StatsState>().set_tab(StatsTab::Trend);
    }),
    ("08-settings-privacy", |w| {
        settings(w, SettingsTab::Recording)
    }),
    ("09-settings-snapshots", |w| {
        settings(w, SettingsTab::Snapshots)
    }),
    ("10-settings-rules", |w| settings(w, SettingsTab::Rules)),
    ("10a-settings-categories", |w| {
        settings(w, SettingsTab::Categories)
    }),
    ("11-settings-data", |w| settings(w, SettingsTab::Data)),
    ("13-settings-about", |w| settings(w, SettingsTab::About)),
    ("14-move-progress", |w| {
        let data = w.global::<DataState>();
        data.set_move_progress(0.42);
        data.set_move_step(crate::i18n::tr!("正在复制 {} / {}", "12.4 MB", "29.5 MB").into());
        data.set_move_phase(MovePhase::Moving);
    }),
    ("15-move-failed", |w| {
        let data = w.global::<DataState>();
        data.set_move_message(
            "目标目录必须为空；Timelens 不会合并数据
原来的数据没有改动，Timelens 会继续使用原位置。"
                .into(),
        );
        data.set_move_phase(MovePhase::Failed);
    }),
    ("16-dark-timeline", |w| {
        w.global::<DataState>().set_move_phase(MovePhase::Idle);
        w.global::<SettingsState>().set_open(false);
        w.global::<SettingsState>().invoke_theme_mode_selected(2);
        w.global::<ShellState>().invoke_navigate(Page::Timeline);
        select_activity(w);
    }),
    ("17-dark-apps", |w| {
        w.global::<TimelineState>().invoke_close();
        w.global::<StatsState>().set_tab(StatsTab::Apps);
        w.global::<ShellState>().invoke_navigate(Page::Stats);
    }),
    ("18-dark-keys", |w| {
        w.global::<StatsState>().set_tab(StatsTab::Keys);
        w.global::<CollectionState>().set_page(CollectionPage::Keys);
        w.global::<CollectionState>()
            .invoke_action(CollectionAction::LoadKeys);
    }),
    // The fixture's day, hour by hour.
    ("18a-dark-trend-day", |w| {
        w.global::<StatsState>().set_tab(StatsTab::Trend);
        w.global::<StatsState>().set_all(false);
        w.global::<RangeState>().invoke_day_selected(-1);
        w.global::<StatsState>().invoke_scope_changed();
    }),
    ("19-dark-snapshots", |w| {
        w.global::<ShellState>().invoke_navigate(Page::Snapshots)
    }),
    ("21-dark-settings-general", |w| {
        settings(w, SettingsTab::General)
    }),
    ("22-dark-settings-data", |w| settings(w, SettingsTab::Data)),
];

pub fn install(window: &AppWindow) -> Option<Timer> {
    let directory = PathBuf::from(std::env::var_os("TIMELENS_QA_CAPTURE")?);
    fs::create_dir_all(&directory).ok()?;
    let weak = window.as_weak();
    let step = Rc::new(Cell::new(0_usize));
    // A frame that could not be taken or written makes the run exit with 1 at the end,
    // so a capture that misses a page does not look like a complete one.
    let failed = Rc::new(Cell::new(false));
    let timer = Timer::default();
    // Each tick saves the previous step's frame, then performs the next step.
    timer.start(
        TimerMode::Repeated,
        Duration::from_millis(1600),
        move || {
            let Some(window) = weak.upgrade() else {
                return;
            };
            let index = step.get();
            if index > 0 {
                let path = directory.join(format!("{}.bmp", STEPS[index - 1].0));
                match window.window().take_snapshot() {
                    Ok(frame) => {
                        if let Err(error) = write_bmp(&path, &frame) {
                            eprintln!("QA capture failed for {}: {error}", path.display());
                            failed.set(true);
                        }
                    }
                    Err(error) => {
                        eprintln!("QA snapshot failed for {}: {error}", path.display());
                        failed.set(true);
                    }
                }
            }
            match STEPS.get(index) {
                Some((_, action)) => {
                    action(&window);
                    step.set(index + 1);
                }
                None => std::process::exit(i32::from(failed.get())),
            }
        },
    );
    Some(timer)
}

fn write_bmp(
    path: &std::path::Path,
    frame: &slint::SharedPixelBuffer<slint::Rgba8Pixel>,
) -> std::io::Result<()> {
    let (width, height) = (frame.width(), frame.height());
    let pixels = width as usize * height as usize * 4;
    let mut file = fs::File::create(path)?;
    let mut header = Vec::with_capacity(54);
    header.extend_from_slice(b"BM");
    header.extend_from_slice(&(54 + pixels as u32).to_le_bytes());
    header.extend_from_slice(&[0; 4]);
    header.extend_from_slice(&54_u32.to_le_bytes());
    header.extend_from_slice(&40_u32.to_le_bytes());
    header.extend_from_slice(&(width as i32).to_le_bytes());
    // A negative height stores rows top to bottom.
    header.extend_from_slice(&(-(height as i32)).to_le_bytes());
    header.extend_from_slice(&1_u16.to_le_bytes());
    header.extend_from_slice(&32_u16.to_le_bytes());
    header.extend_from_slice(&[0; 24]);
    file.write_all(&header)?;
    let mut body = Vec::with_capacity(pixels);
    for pixel in frame.as_slice() {
        body.extend_from_slice(&[pixel.b, pixel.g, pixel.r, pixel.a]);
    }
    file.write_all(&body)
}
