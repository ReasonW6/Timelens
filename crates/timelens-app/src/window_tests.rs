//! Tests that need the main window itself, drawn in memory.

use std::{
    cell::RefCell,
    rc::Rc,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use slint::{
    ComponentHandle, ModelRc, PhysicalSize, PlatformError, VecModel,
    platform::{
        Platform, WindowAdapter, WindowEvent,
        software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType},
    },
};

use timelens_storage::Storage;

use crate::{
    AppWindow, Page, RangeState, ShellState, SnapshotRow, SnapshotState, SnapshotUiState,
    TimelineState, snapshot_ui, state::UiState,
};

struct InMemory {
    window: Rc<MinimalSoftwareWindow>,
    started: Instant,
}

impl Platform for InMemory {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(Rc::clone(&self.window) as Rc<dyn WindowAdapter>)
    }

    fn duration_since_start(&self) -> Duration {
        self.started.elapsed()
    }
}

/// The main window on a platform of this test's own thread.
pub(crate) struct Drawn {
    pub(crate) window: AppWindow,
    native: Rc<MinimalSoftwareWindow>,
}

impl Drawn {
    pub(crate) fn new() -> Self {
        let native = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        slint::platform::set_platform(Box::new(InMemory {
            window: Rc::clone(&native),
            started: Instant::now(),
        }))
        .expect("each test runs on a thread of its own");
        let window = AppWindow::new().unwrap();
        native.set_size(PhysicalSize::new(1280, 800));
        window.show().unwrap();
        Self { window, native }
    }

    /// Runs what is due and draws, until things have settled.
    pub(crate) fn settle(&self) {
        for _ in 0..12 {
            slint::platform::update_timers_and_animations();
            self.native.draw_if_needed(|renderer| {
                let mut pixels = vec![PremultipliedRgbaColor::default(); 1280 * 800];
                renderer.render(&mut pixels, 1280);
            });
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    pub(crate) fn press(&self, key: impl Into<slint::SharedString>) {
        let text = key.into();
        let window = self.window.window();
        window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        window.dispatch_event(WindowEvent::KeyReleased { text });
        self.settle();
    }
}

#[test]
fn the_snapshot_grid_says_what_it_shows_each_time_the_page_opens() {
    let drawn = Drawn::new();
    let shell = drawn.window.global::<ShellState>();
    let snapshots = drawn.window.global::<SnapshotState>();
    let rows = (0..400)
        .map(|index| SnapshotRow {
            identity: index.to_string().into(),
            success: true,
            ..Default::default()
        })
        .collect::<Vec<_>>();
    snapshots.set_snapshots(ModelRc::new(VecModel::from(rows)));
    let reported = Rc::new(RefCell::new(Vec::new()));
    let seen = Rc::clone(&reported);
    snapshots.on_visible(move |first, last| seen.borrow_mut().push((first, last)));

    shell.set_page(Page::Snapshots);
    drawn.settle();
    let (first, last) = *reported.borrow().last().expect("the first screen is told");
    assert_eq!(first, 0);
    assert!(last > 0 && last < 400);

    let position = slint::LogicalPosition::new(360.0, 400.0);
    drawn
        .window
        .window()
        .dispatch_event(WindowEvent::PointerScrolled {
            position,
            delta_x: 0.0,
            delta_y: -4_000.0,
        });
    drawn.settle();
    let (scrolled, _) = *reported.borrow().last().unwrap();
    assert!(scrolled > last, "{scrolled}");

    shell.set_page(Page::Timeline);
    drawn.settle();
    reported.borrow_mut().clear();
    shell.set_page(Page::Snapshots);
    drawn.settle();
    // The grid starts at its top again, so thumbnails belong there.
    assert_eq!(reported.borrow().last(), Some(&(0, last)));
}

#[test]
fn the_calendar_is_one_tab_stop_that_the_arrow_keys_move_in() {
    use slint::platform::Key;
    let drawn = Drawn::new();
    let timeline = drawn.window.global::<TimelineState>();
    drawn.window.global::<RangeState>().set_today_ymd(20261224);
    timeline.set_day_ymd(20261224);
    timeline.set_earliest_ymd(20261010);
    let picked = Rc::new(RefCell::new(Vec::new()));
    let seen = Rc::clone(&picked);
    timeline.on_jump(move |date| seen.borrow_mut().push(date.to_string()));
    let pick_after = |keys: &[Key]| {
        timeline.set_jump_requests(timeline.get_jump_requests() + 1);
        drawn.settle();
        // The month before, and then the days; there is no month after.
        drawn.press(Key::Tab);
        drawn.press(Key::Tab);
        for key in keys {
            drawn.press(*key);
        }
        drawn.press(Key::Return);
        picked.borrow_mut().pop().unwrap_or_default()
    };
    drawn.settle();
    assert_eq!(pick_after(&[]), "2026-12-24");
    // Tomorrow can't be picked, so the keyboard stays.
    assert_eq!(pick_after(&[Key::RightArrow]), "2026-12-24");
    assert_eq!(pick_after(&[Key::LeftArrow, Key::UpArrow]), "2026-12-16");
    assert_eq!(pick_after(&[Key::Home, Key::LeftArrow]), "2026-11-30");
    assert_eq!(pick_after(&[Key::PageUp, Key::End]), "2026-11-30");
    assert_eq!(
        pick_after(&[Key::PageUp, Key::PageUp, Key::Home]),
        "2026-10-10"
    );
}

#[test]
fn opening_the_snapshots_again_keeps_what_the_grid_shows() {
    let drawn = Drawn::new();
    let directory = tempfile::tempdir().unwrap();
    let storage = Arc::new(Mutex::new(Storage::open(directory.path()).unwrap()));
    let ui_state = Rc::new(RefCell::new(UiState::recent_hours(24)));
    let shown = Rc::new(RefCell::new(SnapshotUiState::default()));
    shown.borrow_mut().visible = Some((96, 119));
    snapshot_ui::install_opened(&drawn.window, &storage, &ui_state, &shown);
    // As the page's settings button and a second click in the sidebar do.
    drawn.window.global::<SnapshotState>().invoke_opened();
    assert_eq!(shown.borrow().visible, Some((96, 119)));
}
