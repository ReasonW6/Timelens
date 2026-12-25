use crate::i18n::tr;
use crate::{
    AppWindow, CollectionAction, CollectionState, ShellState, SnapshotState, heavy_task,
    status_ui::{seen, show_failure, show_failure_anywhere, show_progress},
    storage_errors::error_text,
};
use anyhow::{Result, anyhow};
use slint::ComponentHandle;
use std::{
    ptr::null,
    sync::{Arc, Mutex, mpsc},
    thread,
};
use windows_sys::Win32::{
    Foundation::*,
    System::LibraryLoader::GetModuleHandleW,
    UI::{Shell::*, WindowsAndMessaging::*},
};
const CALLBACK: u32 = WM_APP + 27;
const SHOW: u32 = WM_APP + 28;
const STOP: u32 = WM_APP + 29;
const TIP: u32 = WM_APP + 30;
/// Retries adding the tray icon while the notification area is not ready yet,
/// as at sign-in before Explorer has started.
const ADD_ICON_TIMER: usize = 1;
/// The first retry's delay; each further retry waits twice as long.
const ADD_ICON_RETRY_MS: u32 = 2_000;
/// After this many retries the timer stops: Explorer's TaskbarCreated
/// broadcast adds the icon once a notification area appears.
const ADD_ICON_RETRIES: u32 = 6;
static ADD_ICON_ATTEMPTS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// The file whose presence says the hide-to-tray notice was already shown.
pub const EXPLAINED_FILE: &str = "tray-explained.txt";
static WINDOW: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
static SHUTDOWN_READY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static EVENTS: Mutex<Option<EventSink>> = Mutex::new(None);
static COLLECTION_MENU: Mutex<CollectionMenu> = Mutex::new(CollectionMenu {
    paused: false,
    busy: false,
    resume: String::new(),
});
static NOTICE: Mutex<Option<Notice>> = Mutex::new(None);
static HIDE_EXPLAINED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
struct Notice {
    title: &'static str,
    text: String,
    success: bool,
}
struct EventSink {
    sender: mpsc::Sender<Event>,
    window: slint::Weak<AppWindow>,
}
#[derive(Clone, Default, PartialEq)]
struct CollectionMenu {
    paused: bool,
    busy: bool,
    /// When a timed pause ends, in words; empty otherwise.
    resume: String,
}
impl CollectionMenu {
    /// The tray tooltip and the menu's first line.
    fn status(&self) -> String {
        match (self.paused, self.resume.is_empty()) {
            (false, _) => tr!("正在记录").into(),
            (true, true) => tr!("已暂停记录").into(),
            (true, false) => tr!("已暂停记录 · {}", self.resume),
        }
    }
}
#[cfg_attr(test, derive(Debug, PartialEq))]
enum Event {
    Open,
    SetPaused(bool),
    PauseFor(i32),
    Capture,
    /// `shutdown` is true only when Windows itself is ending the session.
    Quit {
        shutdown: bool,
    },
    /// Quitting waits for other work on the data to finish.
    QuitWaiting,
    QuitReady,
    QuitFailed(String),
    /// A system setting such as the light or dark theme changed.
    SettingChanged,
}
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}
fn emit(event: Event) {
    if let Ok(sink) = EVENTS.lock()
        && let Some(sink) = &*sink
    {
        match event {
            Event::Open => {
                // Handle the user's activation immediately, while Windows still
                // allows this process to take foreground focus.
                let _ = sink.window.upgrade_in_event_loop(move |w| {
                    if let Err(error) = crate::window_chrome::show_and_activate(&w) {
                        show_failure(&w, tr!("打开窗口失败：{}", error));
                    }
                });
            }
            _ => {
                let _ = sink.sender.send(event);
                let _ = sink
                    .window
                    .upgrade_in_event_loop(|w| w.global::<ShellState>().invoke_tray_events_ready());
            }
        }
    }
}
fn collection_menu(w: &AppWindow, quitting: bool) {
    let state = w.global::<CollectionState>();
    let next = CollectionMenu {
        paused: state.get_paused(),
        busy: state.get_busy() || quitting,
        resume: state.get_resume_label().into(),
    };
    if let Ok(mut menu) = COLLECTION_MENU.lock()
        && *menu != next
    {
        let tip_changed = menu.status() != next.status();
        *menu = next;
        if tip_changed {
            relabel();
        }
    }
}
/// Rewrites the tooltip, as after the interface language changed; the menu is
/// built afresh each time it opens.
pub fn relabel() {
    let hwnd = WINDOW.load(std::sync::atomic::Ordering::Acquire) as HWND;
    if !hwnd.is_null() {
        // SAFETY: Posting takes no pointers; if the window is gone the call just fails.
        unsafe {
            PostMessageW(hwnd, TIP, 0, 0);
        }
    }
}
/// The pause lengths the tray offers, as menu id and minutes for `pause-for`.
fn pauses() -> [(usize, i32, &'static str); 4] {
    [
        (10, 15, tr!("15 分钟")),
        (11, 60, tr!("1 小时")),
        (12, -2, tr!("直到明天")),
        (13, -1, tr!("直到手动继续")),
    ]
}
fn popup_menu(state: &CollectionMenu) -> HMENU {
    // SAFETY: Every string passed is a temporary that lives until its call returns; the submenu is attached to `menu`, which the caller destroys.
    unsafe {
        let menu = CreatePopupMenu();
        if !menu.is_null() {
            AppendMenuW(
                menu,
                MF_STRING | MF_GRAYED,
                0,
                wide(&state.status()).as_ptr(),
            );
            AppendMenuW(menu, MF_SEPARATOR, 0, null());
            AppendMenuW(menu, MF_STRING, 1, wide(tr!("打开 Timelens")).as_ptr());
            AppendMenuW(menu, MF_STRING, 4, wide(tr!("立即拍摄快照")).as_ptr());
            let busy = if state.busy { MF_GRAYED } else { 0 };
            if state.paused {
                AppendMenuW(menu, MF_STRING | busy, 2, wide(tr!("继续记录")).as_ptr());
            } else {
                let lengths = CreatePopupMenu();
                for (id, _, text) in pauses() {
                    AppendMenuW(lengths, MF_STRING, id, wide(text).as_ptr());
                }
                AppendMenuW(
                    menu,
                    MF_POPUP | busy,
                    lengths as usize,
                    wide(tr!("暂停记录")).as_ptr(),
                );
            }
            AppendMenuW(menu, MF_SEPARATOR, 0, null());
            AppendMenuW(menu, MF_STRING, 3, wide(tr!("退出（停止记录）…")).as_ptr());
        }
        menu
    }
}
fn menu_event(selected: i32, state: &CollectionMenu) -> Option<Event> {
    match selected {
        1 => Some(Event::Open),
        2 if !state.busy => Some(Event::SetPaused(false)),
        3 => Some(Event::Quit { shutdown: false }),
        4 => Some(Event::Capture),
        id if !state.busy => pauses()
            .iter()
            .find(|(menu_id, ..)| *menu_id as i32 == id)
            .map(|(_, minutes, _)| Event::PauseFor(*minutes)),
        _ => None,
    }
}
/// Asks before quitting from the menu, since recording stops with Timelens.
fn confirm_quit(hwnd: HWND) -> bool {
    // SAFETY: `hwnd` is this thread's tray window and both strings outlive the call.
    unsafe {
        MessageBoxW(
            hwnd,
            wide(tr!("退出后不再记录活动、输入和快照，直到下次打开 Timelens。\n\n只想暂时不记录，可以改用「暂停记录」。")).as_ptr(),
            wide(tr!("退出 Timelens？")).as_ptr(),
            MB_OKCANCEL | MB_ICONQUESTION | MB_DEFBUTTON2,
        ) == IDOK
    }
}
/// The embedded Timelens icon (resource 1 in app.rc) at the small-icon size.
/// Shared icons are owned by the system, so repeated loads do not leak.
fn tray_icon() -> HICON {
    // SAFETY: Loads resource 1 from this executable; a failure returns null and falls back below.
    let icon = unsafe {
        LoadImageW(
            GetModuleHandleW(null()),
            1 as _,
            IMAGE_ICON,
            GetSystemMetrics(SM_CXSMICON),
            GetSystemMetrics(SM_CYSMICON),
            LR_SHARED,
        )
    };
    if icon.is_null() {
        // SAFETY: Loads a shared system icon; no pointers are involved.
        unsafe { LoadIconW(std::ptr::null_mut(), IDI_APPLICATION) }
    } else {
        icon
    }
}
fn notification_data(hwnd: HWND) -> NOTIFYICONDATAW {
    let mut d = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: CALLBACK,
        hIcon: tray_icon(),
        ..Default::default()
    };
    let status = COLLECTION_MENU
        .lock()
        .map(|menu| menu.status())
        .unwrap_or_default();
    for (slot, c) in d
        .szTip
        .iter_mut()
        .take(127)
        .zip(format!("Timelens · {status}").encode_utf16())
    {
        *slot = c;
    }
    d
}
unsafe extern "system" fn procedure(hwnd: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match message {
        WM_POWERBROADCAST => {
            crate::snapshot::wake_scheduler();
            1
        }
        WM_TIMER if w == ADD_ICON_TIMER => {
            add_icon(hwnd);
            0
        }
        WM_TIMECHANGE | WM_SETTINGCHANGE => {
            crate::snapshot::wake_scheduler();
            // Any setting of any program arrives here; only another time or time
            // zone makes the loaded days read differently.
            if time_zone_changed() || message == WM_TIMECHANGE {
                crate::history::invalidate();
            }
            emit(Event::SettingChanged);
            // SAFETY: Passes the window procedure's own arguments on unchanged.
            unsafe { DefWindowProcW(hwnd, message, w, l) }
        }
        WM_QUERYENDSESSION => 1,
        WM_ENDSESSION if w != 0 => {
            // This native message thread can wait while Slint, IPC and the
            // shutdown worker continue flushing on their own threads. Only a
            // shutdown or restart is a system end: signing out and Restart
            // Manager closing applications leave Windows running.
            let flags = l as u32;
            emit(Event::Quit {
                shutdown: flags & (ENDSESSION_LOGOFF | ENDSESSION_CLOSEAPP) == 0,
            });
            let started = std::time::Instant::now();
            while !SHUTDOWN_READY.load(std::sync::atomic::Ordering::Acquire)
                && started.elapsed() < std::time::Duration::from_secs(4)
            {
                thread::sleep(std::time::Duration::from_millis(20));
            }
            0
        }
        SHOW => {
            emit(Event::Open);
            0
        }
        STOP => {
            emit(Event::Quit { shutdown: false });
            0
        }
        TIP => {
            let mut data = notification_data(hwnd);
            data.uFlags = NIF_TIP;
            // SAFETY: `data` is a fully initialized NOTIFYICONDATAW that outlives the call.
            unsafe {
                Shell_NotifyIconW(NIM_MODIFY, &data);
            }
            0
        }
        CALLBACK => {
            match l as u32 & 0xffff {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK | NIN_SELECT => emit(Event::Open),
                NIN_BALLOONUSERCLICK => emit(Event::Open),
                // SAFETY: Runs on the tray window's thread: `point` is a live out value, `menu` is created above and destroyed once, and `hwnd` is the window this procedure serves.
                WM_RBUTTONUP | WM_CONTEXTMENU => unsafe {
                    let state = COLLECTION_MENU
                        .lock()
                        .map(|s| s.clone())
                        .unwrap_or_default();
                    let menu = popup_menu(&state);
                    if menu.is_null() {
                        return 0;
                    }
                    let mut point = POINT::default();
                    GetCursorPos(&mut point);
                    SetForegroundWindow(hwnd);
                    let selected = TrackPopupMenu(
                        menu,
                        TPM_RETURNCMD | TPM_NONOTIFY,
                        point.x,
                        point.y,
                        0,
                        hwnd,
                        null(),
                    );
                    DestroyMenu(menu);
                    // Complete the tray menu's foreground transition before an
                    // Open command activates the main window on the UI thread.
                    PostMessageW(hwnd, WM_NULL, 0, 0);
                    match menu_event(selected, &state) {
                        Some(Event::Quit { .. }) if !confirm_quit(hwnd) => {}
                        Some(event) => emit(event),
                        None => {}
                    }
                },
                _ => {}
            }
            0
        }
        WM_APP => {
            if let Ok(n) = NOTICE.lock()
                && let Some(Notice {
                    title,
                    text,
                    success,
                    ..
                }) = &*n
            {
                let mut data = notification_data(hwnd);
                data.uFlags = NIF_INFO;
                data.dwInfoFlags = if *success { NIIF_INFO } else { NIIF_ERROR };
                for (slot, c) in data.szInfoTitle.iter_mut().zip(title.encode_utf16()) {
                    *slot = c;
                }
                for (slot, c) in data.szInfo.iter_mut().take(255).zip(text.encode_utf16()) {
                    *slot = c;
                }
                // SAFETY: `data` is a fully initialized NOTIFYICONDATAW that outlives the call.
                unsafe {
                    Shell_NotifyIconW(NIM_MODIFY, &data);
                }
            }
            0
        }
        WM_DESTROY => {
            // SAFETY: The notification data is a temporary that outlives the call, and quitting only affects this thread's message loop.
            unsafe {
                Shell_NotifyIconW(NIM_DELETE, &notification_data(hwnd));
                PostQuitMessage(0);
            }
            0
        }
        _ => {
            if message == taskbar_created() {
                add_icon(hwnd);
                0
            } else {
                // SAFETY: Passes the window procedure's own arguments on unchanged.
                unsafe { DefWindowProcW(hwnd, message, w, l) }
            }
        }
    }
}
/// The message Explorer broadcasts when the taskbar (re)starts.
fn taskbar_created() -> u32 {
    static MESSAGE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    // SAFETY: The temporary wide string is NUL-terminated and outlives the call.
    *MESSAGE.get_or_init(|| unsafe { RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()) })
}
/// Whether local times read differently than when last asked: the offsets from
/// UTC over the past two years, month by month, tell time zones apart.
fn time_zone_changed() -> bool {
    use chrono::{Duration, Offset, TimeZone};
    static OFFSETS: Mutex<Vec<i32>> = Mutex::new(Vec::new());
    let now = chrono::Utc::now();
    let offsets = (0..24)
        .map(|month| {
            let at = now - Duration::days(month * 30);
            chrono::Local
                .offset_from_utc_datetime(&at.naive_utc())
                .fix()
                .local_minus_utc()
        })
        .collect::<Vec<_>>();
    let mut known = OFFSETS.lock().unwrap_or_else(|e| e.into_inner());
    let changed = !known.is_empty() && *known != offsets;
    *known = offsets;
    changed
}
/// Whether the icon was taken away for good, as Timelens quits.
static ICON_REMOVED: Mutex<bool> = Mutex::new(false);
/// Takes the icon out of the notification area at once. Left to the tray
/// window's end, it would outlive the process until the pointer passes over it.
fn remove_icon() {
    let mut removed = ICON_REMOVED.lock().unwrap_or_else(|e| e.into_inner());
    *removed = true;
    let hwnd = WINDOW.load(std::sync::atomic::Ordering::Acquire) as HWND;
    if !hwnd.is_null() {
        // SAFETY: The notification data is a temporary that outlives the call; the window handle only names the icon.
        unsafe {
            Shell_NotifyIconW(NIM_DELETE, &notification_data(hwnd));
        }
    }
}
/// Adds the tray icon. Until that succeeds a timer retries with growing delays
/// for a while; Explorer's TaskbarCreated broadcast also adds it again whenever
/// the taskbar (re)starts.
fn add_icon(hwnd: HWND) {
    use std::sync::atomic::Ordering;
    let removed = ICON_REMOVED.lock().unwrap_or_else(|e| e.into_inner());
    if *removed {
        return;
    }
    let data = notification_data(hwnd);
    // SAFETY: The notification data is a local that outlives the calls. A busy
    // Explorer can report a failed add that did take effect; then the icon is
    // already there and modifying it succeeds.
    let present = unsafe {
        Shell_NotifyIconW(NIM_ADD, &data) != 0 || Shell_NotifyIconW(NIM_MODIFY, &data) != 0
    };
    let attempts = if present {
        ADD_ICON_ATTEMPTS.store(0, Ordering::Relaxed);
        None
    } else {
        Some(ADD_ICON_ATTEMPTS.fetch_add(1, Ordering::Relaxed))
    };
    // SAFETY: The timer belongs to this thread's window; setting an existing one
    // replaces it and killing a missing one just fails.
    unsafe {
        match attempts {
            Some(done) if done < ADD_ICON_RETRIES => {
                SetTimer(hwnd, ADD_ICON_TIMER, ADD_ICON_RETRY_MS << done, None);
            }
            _ => {
                KillTimer(hwnd, ADD_ICON_TIMER);
            }
        }
    }
}

/// Asks the collector to stop. Only a Windows shutdown or restart is a system
/// end marker. The request appears whole, so the collector never reads it half
/// written.
fn write_stop_request(stop: &std::path::Path, shutdown: bool) -> std::io::Result<()> {
    let pending = stop.with_extension("pending");
    std::fs::write(
        &pending,
        if shutdown {
            timelens_ipc::COLLECTOR_STOP_SHUTDOWN
        } else {
            timelens_ipc::COLLECTOR_STOP_QUIT
        },
    )?;
    std::fs::rename(&pending, stop)
}

/// How long quitting waits for other work on the data before it says so.
const QUIT_PATIENCE: std::time::Duration = std::time::Duration::from_secs(1);
/// How long the collector has to hand over what it holds and stop.
const COLLECTOR_STOP_TIME: std::time::Duration = std::time::Duration::from_secs(15);

/// Has the collector stop, then puts the database in order for the next start.
fn finish_recording(storage: &Mutex<timelens_storage::Storage>, shutdown: bool) -> Result<()> {
    let stop = storage
        .lock()
        .map_err(|_| anyhow!("storage lock poisoned"))?
        .control_directory()
        .join(timelens_ipc::COLLECTOR_STOP_REQUEST_FILE);
    write_stop_request(&stop, shutdown)?;
    let stopped = collector_stops(COLLECTOR_STOP_TIME);
    // Left behind, it would stop a collector that Timelens, not quitting after
    // all, goes on recording with.
    let _ = std::fs::remove_file(stop);
    if !stopped {
        return Err(anyhow!(tr!("采集器未能完成停止，请重试")));
    }
    // Everything is committed; folding the log in only tidies up and also happens
    // at the next start, so it never keeps Timelens from quitting.
    if let Err(error) = storage
        .lock()
        .map_err(|_| anyhow!("storage lock poisoned"))?
        .maintenance()
        .checkpoint()
    {
        eprintln!("the database log is left for the next start: {error}");
    }
    Ok(())
}

/// Waits until no collector runs, for `patience` at most.
fn collector_stops(patience: std::time::Duration) -> bool {
    let start = std::time::Instant::now();
    loop {
        if timelens_ipc::SingleInstanceGuard::acquire_collector().is_ok() {
            return true;
        }
        if start.elapsed() > patience {
            return false;
        }
        thread::sleep(std::time::Duration::from_millis(50));
    }
}

pub fn activate_existing(stop: bool) -> bool {
    // SAFETY: The class name is a temporary NUL-terminated string; window handles and process ids are passed by value, and a vanished window only makes the calls fail.
    unsafe {
        let hwnd = FindWindowW(wide("Timelens.Tray.v1").as_ptr(), null());
        if hwnd.is_null() {
            return false;
        }
        if !stop {
            // A shortcut launch owns the foreground permission; pass it to the
            // existing core before requesting that it show its window.
            let mut process = 0;
            GetWindowThreadProcessId(hwnd, &mut process);
            if process != 0 {
                AllowSetForegroundWindow(process);
            }
        }
        PostMessageW(hwnd, if stop { STOP } else { SHOW }, 0, 0) != 0
    }
}
/// A notice for a result the hidden window cannot show; a click opens Timelens.
pub fn show_message(title: &'static str, text: String, success: bool) {
    show_notice(Notice {
        title,
        text,
        success,
    });
}
fn show_notice(notice: Notice) {
    if let Ok(mut n) = NOTICE.lock() {
        *n = Some(notice);
    }
    let hwnd = WINDOW.load(std::sync::atomic::Ordering::Acquire) as HWND;
    if !hwnd.is_null() {
        // SAFETY: Posting takes no pointers; if the window is gone the call just fails.
        unsafe {
            PostMessageW(hwnd, WM_APP, 0, 0);
        }
    }
}
pub fn install(
    w: &AppWindow,
    storage: Arc<Mutex<timelens_storage::Storage>>,
    control: std::path::PathBuf,
) -> Result<()> {
    let (sender, receiver) = mpsc::channel();
    *EVENTS.lock().map_err(|_| anyhow!(tr!("托盘锁不可用")))? = Some(EventSink {
        sender,
        window: w.as_weak(),
    });
    collection_menu(w, false);
    let (ready_sender, ready_receiver) = mpsc::channel();
    // SAFETY: This thread creates and owns the tray window: the class and title strings outlive the calls that read them, and the message loop runs on the same thread.
    thread::spawn(move || unsafe {
        let name = wide("Timelens.Tray.v1");
        let instance = GetModuleHandleW(null());
        let class = WNDCLASSW {
            lpfnWndProc: Some(procedure),
            hInstance: instance,
            lpszClassName: name.as_ptr(),
            ..Default::default()
        };
        RegisterClassW(&class);
        let hwnd = CreateWindowExW(
            0,
            name.as_ptr(),
            wide("Timelens background").as_ptr(),
            0,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            null(),
        );
        if hwnd.is_null() {
            let _ = ready_sender.send(false);
            return;
        }
        WINDOW.store(hwnd as isize, std::sync::atomic::Ordering::Release);
        // Remembers the time zone the days are first read in.
        time_zone_changed();
        // The notification area may not be ready yet, as at sign-in: Timelens
        // keeps running and the icon follows once it can be added.
        add_icon(hwnd);
        let _ = ready_sender.send(true);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    });
    if !ready_receiver
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap_or(false)
    {
        return Err(anyhow!(tr!("系统托盘初始化失败")));
    }
    let weak = w.as_weak();
    w.window().on_close_requested(move || {
        if let Some(w) = weak.upgrade() {
            let _ = w.hide();
        }
        // Closing the window only hides it; say so once, ever, so recording in
        // the background is never a surprise.
        let marker = control.join(EXPLAINED_FILE);
        if !HIDE_EXPLAINED.swap(true, std::sync::atomic::Ordering::AcqRel) && !marker.exists() {
            let _ = std::fs::create_dir_all(&control).and_then(|()| std::fs::write(&marker, b"1"));
            show_notice(Notice {
                title: tr!("Timelens 仍在后台记录"),
                text: tr!("窗口已收起到通知区域，记录照常进行。点击托盘图标可重新打开；右键可以暂停记录或退出。").into(),
                success: true,
            });
        }
        slint::CloseRequestResponse::KeepWindowShown
    });
    let quitting = std::rc::Rc::new(std::cell::Cell::new(false));
    let weak = w.as_weak();
    let menu_quitting = std::rc::Rc::clone(&quitting);
    w.global::<CollectionState>().on_menu_changed(move || {
        if let Some(w) = weak.upgrade() {
            collection_menu(&w, menu_quitting.get());
        }
    });
    let weak = w.as_weak();
    w.global::<ShellState>().on_tray_events_ready(move || {
        let Some(w) = weak.upgrade() else {
            return;
        };
        while let Ok(event) = receiver.try_recv() {
            match event {
                Event::Open => unreachable!("activation bypasses this queue"),
                Event::SetPaused(paused) => {
                    let state = w.global::<CollectionState>();
                    if !quitting.get() && !state.get_busy() {
                        state.set_paused(paused);
                        state.invoke_action(CollectionAction::SetPaused);
                    }
                }
                Event::PauseFor(minutes) => {
                    if !quitting.get() {
                        w.global::<CollectionState>().invoke_pause_for(minutes);
                    }
                }
                Event::Capture => {
                    if !quitting.get() {
                        w.global::<SnapshotState>().invoke_capture_now();
                    }
                }
                Event::Quit { shutdown } => {
                    if quitting.get() {
                        continue;
                    }
                    quitting.set(true);
                    crate::collector_task::suspend();
                    show_progress(&w, tr!("正在保存并退出 Timelens…"));
                    let storage = Arc::clone(&storage);
                    thread::spawn(move || {
                        let turn = heavy_task::TURN.take_within(QUIT_PATIENCE);
                        let turn = turn.unwrap_or_else(|| {
                            emit(Event::QuitWaiting);
                            heavy_task::TURN.take()
                        });
                        match finish_recording(&storage, shutdown) {
                            Ok(()) => {
                                // Nothing starts on the data any more.
                                std::mem::forget(turn);
                                emit(Event::QuitReady);
                            }
                            Err(e) => emit(Event::QuitFailed(error_text(&e))),
                        }
                    });
                }
                Event::QuitWaiting => {
                    let text = tr!("正在处理数据，完成后会自动退出…");
                    show_progress(&w, text);
                    if !seen(&w) {
                        show_message("Timelens", text.into(), true);
                    }
                }
                Event::QuitReady => {
                    remove_icon();
                    SHUTDOWN_READY.store(true, std::sync::atomic::Ordering::Release);
                    let _ = slint::quit_event_loop();
                }
                Event::QuitFailed(error) => {
                    quitting.set(false);
                    crate::collector_task::resume();
                    show_failure_anywhere(&w, tr!("退出未完成：{}", error));
                }
                Event::SettingChanged => crate::appearance::follow_system(&w),
            }
        }
        collection_menu(&w, quitting.get());
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stop_request_says_whether_windows_is_shutting_down() {
        let directory = tempfile::tempdir().unwrap();
        let stop = directory
            .path()
            .join(timelens_ipc::COLLECTOR_STOP_REQUEST_FILE);
        write_stop_request(&stop, false).unwrap();
        assert_eq!(
            std::fs::read(&stop).unwrap(),
            timelens_ipc::COLLECTOR_STOP_QUIT
        );
        // A request already waiting is replaced, and no side file stays.
        write_stop_request(&stop, true).unwrap();
        assert_eq!(
            std::fs::read(&stop).unwrap(),
            timelens_ipc::COLLECTOR_STOP_SHUTDOWN
        );
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn only_another_time_zone_makes_days_read_differently() {
        time_zone_changed();
        assert!(!time_zone_changed());
    }

    #[test]
    fn a_quit_that_fails_leaves_no_request_to_stop_behind() {
        timelens_ipc::use_instance_scope("tray-quit");
        let directory = tempfile::tempdir().unwrap();
        let storage = Mutex::new(timelens_storage::Storage::open(directory.path()).unwrap());
        let stop = directory
            .path()
            .join(timelens_ipc::COLLECTOR_STOP_REQUEST_FILE);
        finish_recording(&storage, false).unwrap();
        assert!(!stop.exists());
        let (holding, held) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        let collector = thread::spawn(move || {
            let _guard = timelens_ipc::SingleInstanceGuard::acquire_collector().unwrap();
            holding.send(()).unwrap();
            let _ = released.recv();
        });
        held.recv().unwrap();
        assert!(!collector_stops(std::time::Duration::from_millis(60)));
        drop(release);
        collector.join().unwrap();
        assert!(collector_stops(std::time::Duration::from_millis(60)));
    }

    #[test]
    fn menu_commands_pause_resume_capture_and_quit() {
        let running = CollectionMenu::default();
        assert_eq!(menu_event(1, &running), Some(Event::Open));
        assert_eq!(
            menu_event(3, &running),
            Some(Event::Quit { shutdown: false })
        );
        assert_eq!(menu_event(4, &running), Some(Event::Capture));
        assert_eq!(menu_event(10, &running), Some(Event::PauseFor(15)));
        assert_eq!(menu_event(13, &running), Some(Event::PauseFor(-1)));
        assert_eq!(menu_event(0, &running), None);
        let paused = CollectionMenu {
            paused: true,
            ..CollectionMenu::default()
        };
        assert_eq!(menu_event(2, &paused), Some(Event::SetPaused(false)));
        let busy = CollectionMenu {
            busy: true,
            ..paused
        };
        assert_eq!(menu_event(2, &busy), None);
        assert_eq!(menu_event(10, &busy), None);
    }

    #[test]
    fn native_menu_shows_recording_state_and_disables_pending_changes() {
        for paused in [false, true] {
            for busy in [false, true] {
                let state = CollectionMenu {
                    paused,
                    busy,
                    resume: if paused {
                        "还剩 5 分钟".into()
                    } else {
                        String::new()
                    },
                };
                let menu = popup_menu(&state);
                assert!(!menu.is_null());
                // SAFETY: `menu` is a live menu built in this test, and each label buffer is a live local whose length is passed.
                unsafe {
                    assert_eq!(GetMenuItemCount(menu), 7);
                    let label = |position: u32| {
                        let mut text = [0_u16; 80];
                        let len = GetMenuStringW(
                            menu,
                            position,
                            text.as_mut_ptr(),
                            text.len() as i32,
                            MF_BYPOSITION,
                        );
                        String::from_utf16_lossy(&text[..len as usize])
                    };
                    assert_eq!(label(0), state.status());
                    assert_eq!(label(2), "打开 Timelens");
                    assert_eq!(label(3), "立即拍摄快照");
                    assert_eq!(
                        label(4),
                        if paused {
                            "继续记录"
                        } else {
                            "暂停记录"
                        }
                    );
                    assert_eq!(label(6), "退出（停止记录）…");
                    assert_eq!(GetMenuItemID(menu, 6), 3);
                    assert_ne!(GetMenuState(menu, 5, MF_BYPOSITION) & MF_SEPARATOR, 0);
                    assert_eq!(GetMenuState(menu, 4, MF_BYPOSITION) & MF_GRAYED != 0, busy);
                    assert_eq!(GetMenuState(menu, 3, MF_BYCOMMAND) & MF_GRAYED, 0);
                    DestroyMenu(menu);
                }
            }
        }
    }
}
