//! The main window's repeating timer: drains the background channels and keeps
//! what the window shows current, slower while it is out of sight.

use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};

use slint::{ComponentHandle, Timer, TimerMode};
use timelens_storage::{Quarantine, Storage};

use crate::background::Actions;
use crate::collector_link::{self, CollectorStatus};
use crate::i18n::tr;
use crate::state::{ActionStatus, AppsState, SnapshotUiState, UiState};
use crate::{
    AppWindow, CategoryState, CollectionState, DataState, Page, SettingsState, SettingsTab,
    ShellState, SnapshotState, StatsState, StatsTab, Theme, apps_ui, collection_ui, data_ui,
    history, live_input, snapshot_ui, status_ui::show_status, timeline_ui, tray, trend_ui,
    ui_refresh, window_chrome,
};

/// How often the UI timer runs while the main window can be seen, and while it
/// is hidden or minimized.
const SHOWN_TICK: Duration = Duration::from_millis(200);
const HIDDEN_TICK: Duration = Duration::from_secs(10);

/// How long the main window stays out of sight before memory it no longer
/// needs goes back to the system.
const RELEASE_AFTER: Duration = Duration::from_secs(30);

fn interval(shown: bool) -> Duration {
    if shown { SHOWN_TICK } else { HIDDEN_TICK }
}

/// Everything one tick reads or keeps between ticks.
pub(crate) struct UiTick {
    storage: Arc<Mutex<Storage>>,
    control_directory: PathBuf,
    ui_state: Rc<RefCell<UiState>>,
    snapshot_state: Rc<RefCell<SnapshotUiState>>,
    history_state: Rc<RefCell<history::HistoryState>>,
    actions: Actions,
    collector_statuses: mpsc::Receiver<CollectorStatus>,
    action_statuses: mpsc::Receiver<ActionStatus>,
    /// Set when the interface language changes; Rust-written words are
    /// rewritten on the next tick.
    relabel_pending: Rc<Cell<bool>>,
    ui_refresh: ui_refresh::UiRefresh,
    recovery_shown: bool,
    data_generation: u64,
    started: Instant,
    collector_seen: Option<Instant>,
    /// The native window exists only once shown, possibly later from the tray.
    chrome_applied: bool,
}

impl UiTick {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        storage: Arc<Mutex<Storage>>,
        control_directory: PathBuf,
        ui_state: Rc<RefCell<UiState>>,
        snapshot_state: Rc<RefCell<SnapshotUiState>>,
        history_state: Rc<RefCell<history::HistoryState>>,
        actions: Actions,
        collector_statuses: mpsc::Receiver<CollectorStatus>,
        action_statuses: mpsc::Receiver<ActionStatus>,
        relabel_pending: Rc<Cell<bool>>,
    ) -> Self {
        Self {
            storage,
            control_directory,
            ui_state,
            snapshot_state,
            history_state,
            actions,
            collector_statuses,
            action_statuses,
            relabel_pending,
            ui_refresh: ui_refresh::UiRefresh::new(Instant::now()),
            recovery_shown: false,
            data_generation: data_ui::data_generation(),
            started: Instant::now(),
            collector_seen: None,
            chrome_applied: false,
        }
    }

    /// Starts the timer, at the shown pace unless the window starts in the
    /// background, and follows the window in and out of sight. The timer
    /// lives as long as the returned handle.
    pub(crate) fn start(mut self, window: &AppWindow, background: bool) -> Rc<Timer> {
        let weak = window.as_weak();
        let release_storage = Arc::clone(&self.storage);
        let timer = Rc::new(Timer::default());
        timer.start(TimerMode::Repeated, interval(!background), {
            let weak = weak.clone();
            move || {
                if let Some(window) = weak.upgrade() {
                    self.tick(&window);
                }
            }
        });
        // Hidden, the timer only keeps channels drained and state current.
        let shown_timer = Rc::downgrade(&timer);
        window_chrome::watch(window, move |shown| {
            if let Some(timer) = shown_timer.upgrade() {
                timer.set_interval(interval(shown));
            }
            if let Some(window) = weak.upgrade() {
                window.global::<ShellState>().set_window_shown(shown);
            }
            if !shown {
                let weak = weak.clone();
                let storage = Arc::clone(&release_storage);
                Timer::single_shot(RELEASE_AFTER, move || {
                    if let Some(window) = weak.upgrade()
                        && (!window.window().is_visible() || window.window().is_minimized())
                    {
                        release_hidden_memory(&storage);
                    }
                });
            }
        });
        timer
    }

    fn tick(&mut self, window: &AppWindow) {
        if !self.chrome_applied && window.window().is_visible() {
            self.chrome_applied =
                window_chrome::apply(window.window(), window.global::<Theme>().get_dark());
        }
        show_page_statuses(window);
        window
            .global::<ShellState>()
            .set_action_busy(self.actions.running());
        let ui_active = window.window().is_visible() && !window.window().is_minimized();
        self.follow_live_input(window, ui_active);
        if ui_active {
            self.gather_statistics(window);
        }
        if !self.recovery_shown && self.stopped_by(Quarantine::Damaged) {
            self.recovery_shown = true;
            show_recovery_needed(window);
        }
        self.show_collector(window);
        let mut refresh_requested = self.follow_data_change(window);
        refresh_requested |= self.follow_relabel(window);
        refresh_requested |= self.show_action_results(window);
        self.ui_refresh.request(refresh_requested);
        if self
            .ui_refresh
            .due(ui_active, self.actions.running(), Instant::now())
        {
            self.refresh_pages(window);
        }
    }

    /// Live input is sent only while the statistics page shows it.
    fn follow_live_input(&self, window: &AppWindow, ui_active: bool) {
        let stats = window.global::<StatsState>();
        live_input::set_wanted(
            ui_active && window.global::<ShellState>().get_page() == Page::Stats,
            stats.get_tab() == StatsTab::Keys,
        );
        if live_input::wanted()
            && stats.get_tab() == StatsTab::Keys
            && collection_ui::keys_due(Instant::now())
        {
            collection_ui::refresh_keys(window);
        }
    }

    fn gather_statistics(&self, window: &AppWindow) {
        apps_ui::request_apps(window, &self.storage, &self.ui_state);
        trend_ui::request(window, &self.storage, &self.ui_state.borrow());
        if let Err(error) = apps_ui::poll_apps(window, &self.ui_state) {
            show_status(window, tr!("读取应用统计失败：{}", error));
        }
        let state = self.ui_state.borrow();
        let scope = apps_ui::apps_scope(window, &state);
        // Only a scope not shown yet reads as loading; the periodic refresh
        // of the one on screen keeps it as it is instead of dimming it.
        window.global::<StatsState>().set_loading(
            state
                .apps
                .shown
                .as_ref()
                .is_none_or(|(shown, _)| *shown != scope),
        );
    }

    fn show_collector(&mut self, window: &AppWindow) {
        let shell = window.global::<ShellState>();
        while let Ok(status) = self.collector_statuses.try_recv() {
            match status {
                CollectorStatus::Connected(message) => {
                    self.collector_seen = Some(Instant::now());
                    shell.set_collector_status(message.into());
                }
                CollectorStatus::Failed(error) => {
                    if collector_link::collector_reset_active(&self.control_directory) {
                        shell.set_collector_status(tr!("正在安全暂停采集器…").into());
                    } else {
                        shell.set_collector_status(tr!("握手失败：{}", error).into());
                    }
                }
            }
        }
        shell.set_collector_state(collector_link::collector_state(
            self.started.elapsed(),
            self.collector_seen.map(|seen| seen.elapsed()),
            collector_link::collector_reset_active(&self.control_directory),
        ));
    }

    /// Forgets what was read from the dataset once it changed underneath,
    /// for example after a restore or relocation.
    fn follow_data_change(&mut self, window: &AppWindow) -> bool {
        let snapshots = window.global::<SnapshotState>();
        if data_ui::data_generation() == self.data_generation {
            return false;
        }
        self.data_generation = data_ui::data_generation();
        *self.snapshot_state.borrow_mut() = SnapshotUiState::default();
        snapshot_ui::clear_snapshot_preview(window);
        snapshots.set_selected_index(-1);
        snapshots.set_detail(tr!("数据已变更，请重新选择快照").into());
        self.forget_gathered();
        true
    }

    /// Rewrites what Rust wrote after the interface language changed.
    fn follow_relabel(&self, window: &AppWindow) -> bool {
        let settings = window.global::<SettingsState>();
        let snapshots = window.global::<SnapshotState>();
        if !self.relabel_pending.take() {
            return false;
        }
        *self.snapshot_state.borrow_mut() = SnapshotUiState::default();
        snapshots.set_selected_index(-1);
        snapshots.set_detail("".into());
        // The trend's words and preset names follow the language too.
        self.forget_gathered();
        settings.invoke_general_opened();
        if settings.get_open() && settings.get_tab() == SettingsTab::Rules {
            window.global::<CollectionState>().invoke_opened();
        }
        tray::relabel();
        true
    }

    fn show_action_results(&self, window: &AppWindow) -> bool {
        let mut refresh_requested = false;
        while let Ok(status) = self.action_statuses.try_recv() {
            show_status(window, status.message);
            if status.refresh {
                // Cleaning or clearing may have removed earlier days' records.
                self.forget_gathered();
            }
            refresh_requested |= status.refresh;
        }
        refresh_requested
    }

    /// Drops the history pages, application totals and trend gathered so far.
    fn forget_gathered(&self) {
        history::reset(&self.history_state);
        self.ui_state.borrow_mut().apps = AppsState::default();
        trend_ui::invalidate();
    }

    fn refresh_pages(&mut self, window: &AppWindow) {
        let result = timeline_ui::refresh_timeline(window, &self.storage, &self.ui_state).and_then(
            |refreshed| {
                if refreshed && window.global::<SnapshotState>().get_open() {
                    snapshot_ui::refresh_snapshot_panel(
                        window,
                        &self.storage,
                        &self.ui_state,
                        &self.snapshot_state,
                    )?;
                }
                if refreshed {
                    history::refresh(window, &self.storage, &self.history_state)?;
                }
                Ok(refreshed)
            },
        );
        match result {
            Ok(true) => self.ui_refresh.refreshed(Instant::now()),
            // Storage is busy with a long task; try again on a later tick.
            Ok(false) => {}
            // Until the restart it was told to do, nothing may read; saying so
            // every time would only cover that up.
            Err(_) if self.stopped_by(Quarantine::KeyUnconfirmed) => {}
            Err(error) => show_status(window, tr!("刷新失败：{}", error)),
        }
    }

    fn stopped_by(&self, reason: Quarantine) -> bool {
        self.storage
            .try_lock()
            .is_ok_and(|storage| storage.quarantine() == Some(reason))
    }
}

/// Data and collection actions report through their own status; show it in
/// the toast wherever the action was started. Taking the message lets the
/// same one show again next time.
fn show_page_statuses(window: &AppWindow) {
    let data = window.global::<DataState>();
    let collection = window.global::<CollectionState>();
    let categories = window.global::<CategoryState>();
    for status in [
        data.get_status(),
        collection.get_status(),
        categories.get_status(),
    ] {
        if !status.is_empty() {
            show_status(window, status);
        }
    }
    data.set_status("".into());
    collection.set_status("".into());
    categories.set_status("".into());
}

fn show_recovery_needed(window: &AppWindow) {
    let settings = window.global::<SettingsState>();
    window.global::<DataState>().set_open(true);
    settings.set_open(true);
    settings.set_tab(SettingsTab::Data);
    window.global::<DataState>().set_recovery_needed(true);
    window.global::<DataState>().set_status(
        tr!("发现数据损坏，已停止写入。请进入恢复界面，保留原件并恢复到新目录。").into(),
    );
}

/// Drops read caches and returns free heap pages, then trims the working set,
/// so pages nobody touches while the window is out of sight leave physical
/// memory. Showing the window reads and pages in what it needs again.
fn release_hidden_memory(storage: &Arc<Mutex<Storage>>) {
    use windows_sys::Win32::System::{
        Memory::{GetProcessHeap, HeapCompact},
        Threading::{GetCurrentProcess, SetProcessWorkingSetSize},
    };
    // A long task holds the lock; its caches go next time.
    if let Ok(storage) = storage.try_lock() {
        let _ = storage.maintenance().release_memory();
    }
    // SAFETY: Both calls take pseudo handles for this process and plain values; neither touches Rust-owned memory.
    unsafe {
        HeapCompact(GetProcessHeap(), 0);
        SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}
