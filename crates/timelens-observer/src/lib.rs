#![cfg(windows)]

mod input;
mod poll_interval;

pub use input::{InputDrain, InputMonitor, InputSample, InputSampleKind, MouseButton};
pub use poll_interval::PollInterval;

use std::{
    collections::{HashMap, HashSet},
    marker::PhantomData,
    rc::Rc,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use windows::{
    Win32::{
        Foundation::{CloseHandle, FILETIME, HANDLE, HWND, LPARAM, PROPERTYKEY, RECT},
        Graphics::{
            Dwm::{
                DWM_CLOAKED_APP, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
            },
            Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONULL, MONITORINFO, MonitorFromWindow},
        },
        Storage::Packaging::Appx::{GetApplicationUserModelId, GetPackageFullName},
        System::{
            Com::StructuredStorage::PropVariantToStringAlloc,
            Com::{
                CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
                CoUninitialize,
            },
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
                TH32CS_SNAPPROCESS,
            },
            Threading::{
                GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
                QueryFullProcessImageNameW,
            },
        },
        UI::{
            Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
            Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow},
            Shell::{IVirtualDesktopManager, VirtualDesktopManager},
            WindowsAndMessaging::{
                CHILDID_SELF, DispatchMessageW, EVENT_OBJECT_CLOAKED, EVENT_OBJECT_CREATE,
                EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE, EVENT_OBJECT_UNCLOAKED,
                EVENT_SYSTEM_DESKTOPSWITCH, EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND,
                EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MOVESIZEEND, EnumWindows, GA_ROOT,
                GW_OWNER, GWL_EXSTYLE, GetAncestor, GetClassNameW, GetForegroundWindow, GetWindow,
                GetWindowLongPtrW, GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindow,
                IsWindowVisible, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx,
                OBJID_WINDOW, PM_REMOVE, PeekMessageW, QS_ALLINPUT, TranslateMessage,
                WINEVENT_OUTOFCONTEXT, WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
            },
        },
    },
    core::{BOOL, GUID, PWSTR},
};

const APP_USER_MODEL_ID: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3),
    pid: 5,
};
static WINDOW_EVENTS: Mutex<WindowEvents> = Mutex::new(WindowEvents {
    events: Vec::new(),
    reconcile: false,
});

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowEventKind {
    Changed,
    Destroyed,
    Foreground,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WindowEvent {
    pub window_id: u64,
    pub kind: WindowEventKind,
}

#[derive(Default)]
pub struct WindowEvents {
    pub events: Vec<WindowEvent>,
    pub reconcile: bool,
}

impl WindowEvents {
    fn push(&mut self, event: WindowEvent) {
        if self.events.len() >= 2048 {
            self.events.clear();
            self.reconcile = true;
        } else if !self.reconcile {
            self.events.push(event);
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum IdentitySource {
    ExecutablePath,
    Package,
    ProcessAppUserModelId,
    WindowAppUserModelId,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WindowObservation {
    pub window_id: u64,
    pub process_id: u32,
    pub process_started_at_100ns: u64,
    pub application_identity: String,
    pub identity_source: IdentitySource,
    pub executable_path: Option<String>,
    pub app_user_model_id: Option<String>,
    pub package_identity: Option<String>,
    pub displayed: bool,
    pub focused: bool,
    pub on_current_virtual_desktop: Option<bool>,
    pub virtual_desktop_id: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowTransitionKind {
    Opened,
    Updated,
    Closed,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WindowTransition {
    pub kind: WindowTransitionKind,
    pub observed_at_utc_ms: i64,
    pub monotonic_ms: u64,
    pub window: WindowObservation,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReconcileResult {
    pub current: Arc<Vec<WindowObservation>>,
    pub transitions: Vec<WindowTransition>,
    pub tray_transitions: Vec<TrayTransition>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TrayTransitionKind {
    Started,
    Ended,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TrayTransition {
    pub kind: TrayTransitionKind,
    pub observed_at_utc_ms: i64,
    pub monotonic_ms: u64,
    pub application_identity: String,
    pub process_id: u32,
    pub process_started_at_100ns: u64,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct TrayPresence {
    pub application_identity: String,
    pub process_id: u32,
    pub process_started_at_100ns: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum ObserverError {
    #[error("Windows window observation failed: {0}")]
    Windows(#[from] windows::core::Error),
}

pub type Result<T> = std::result::Result<T, ObserverError>;

pub struct WindowObserver {
    virtual_desktop: Option<IVirtualDesktopManager>,
    tracked: HashMap<usize, TrackedWindow>,
    tray_candidates: HashMap<TrayKey, TrayCandidate>,
    process_cache: HashMap<u32, ProcessInfo>,
    current: Arc<Vec<WindowObservation>>,
    tray_presence: Arc<Vec<TrayPresence>>,
    started: Instant,
    // COM interfaces above must be released before this apartment guard.
    _com: ComApartment,
}

impl WindowObserver {
    pub fn new() -> Result<Self> {
        // SAFETY: Initializes COM for this thread; the matching CoUninitialize runs in Drop on the same thread.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok()?;
        // SAFETY: COM is initialized on this thread, and the CLSID is a static GUID.
        let virtual_desktop: Option<IVirtualDesktopManager> =
            unsafe { CoCreateInstance(&VirtualDesktopManager, None, CLSCTX_ALL) }.ok();
        Ok(Self {
            virtual_desktop,
            tracked: HashMap::new(),
            tray_candidates: HashMap::new(),
            process_cache: HashMap::new(),
            current: Arc::new(Vec::new()),
            tray_presence: Arc::new(Vec::new()),
            started: Instant::now(),
            _com: ComApartment(PhantomData),
        })
    }

    /// Screen rectangles of every visible, uncloaked, non-minimized top-level
    /// window of an application in `identities`, whether or not it is switchable.
    /// Privacy exclusions err toward excluding: owned dialogs, tool windows and
    /// no-activate pop-ups count when they resolve to an excluded identity
    /// themselves, when their owner chain reaches a tracked window that does, or
    /// when they are untracked windows of a process with such a tracked window,
    /// as a picture-in-picture or notification window of a web app is. Tracked
    /// windows of another identity in that process (another UWP app, another
    /// browser profile) do not count, and neither do the shell's desktop and
    /// taskbars, though they share File Explorer's process, so excluding File
    /// Explorer leaves the screen capturable.
    pub fn excluded_window_rects(&mut self, identities: &[String]) -> Result<Vec<RECT>> {
        if identities.is_empty() {
            return Ok(Vec::new());
        }
        let excluded_owners = self
            .tracked
            .iter()
            .filter(|(_, tracked)| identities.contains(&tracked.application_identity))
            .map(|(handle, _)| *handle)
            .collect::<HashSet<_>>();
        let excluded_processes = excluded_owners
            .iter()
            .filter_map(|handle| self.tracked.get(handle))
            .map(|tracked| tracked.process_id)
            .collect::<HashSet<_>>();
        let mut process_cache = HashMap::<u32, Option<ProcessInfo>>::new();
        let mut rects = Vec::new();
        for hwnd in enumerate_windows()? {
            // SAFETY: Window handles are passed by value; a stale handle only makes the call return false.
            if !unsafe { IsWindowVisible(hwnd) }.as_bool()
                // SAFETY: Window handles are passed by value; a stale handle only makes the call return false.
                || unsafe { IsIconic(hwnd) }.as_bool()
                || window_cloak(hwnd).is_some_and(|value| value != 0)
                || is_shell_window(hwnd)
            {
                continue;
            }
            let Some(rect) = visible_frame(hwnd).filter(|r| r.right > r.left && r.bottom > r.top)
            else {
                continue;
            };
            let handle = window_id(hwnd) as usize;
            if let Some(tracked) = self.tracked.get(&handle) {
                // A tracked window goes by its own identity.
                if identities.contains(&tracked.application_identity) {
                    rects.push(rect);
                }
                continue;
            }
            let owned_by_excluded = focus_chain(hwnd)
                .iter()
                .any(|window| excluded_owners.contains(&(window_id(*window) as usize)));
            let excluded = owned_by_excluded || {
                let mut process_id = 0_u32;
                // SAFETY: `hwnd` may be stale, which the call reports as process 0; `process_id` is a live out value.
                unsafe { GetWindowThreadProcessId(hwnd, Some(&mut process_id)) };
                // A process-wide match is for a web app's or a player's small
                // pop-ups; a window as large as its display is more likely a
                // shell surface of that process than a pop-up of the app.
                (excluded_processes.contains(&process_id) && !covers_its_display(hwnd, &rect))
                    || (process_id != 0
                        && process_cache
                            .entry(process_id)
                            .or_insert_with(|| {
                                cached_process_info(
                                    &mut self.process_cache,
                                    process_id,
                                    process_creation_time,
                                    process_info,
                                )
                            })
                            .as_ref()
                            .and_then(|process| resolve_identity(hwnd, process))
                            .is_some_and(|identity| identities.contains(&identity.key)))
            };
            if excluded {
                rects.push(rect);
            }
        }
        Ok(rects)
    }

    pub fn reconcile(&mut self) -> Result<Vec<WindowObservation>> {
        Ok(self.reconcile_transitions()?.current.as_ref().clone())
    }

    pub fn timestamp(&self) -> (i64, u64) {
        (
            unix_time_ms(),
            self.started.elapsed().as_millis().min(u64::MAX as u128) as u64,
        )
    }

    pub fn seed_tray_presence(&mut self, seeds: impl IntoIterator<Item = TrayPresence>) {
        let mut changed = false;
        for seed in seeds {
            if process_matches(seed.process_id, seed.process_started_at_100ns) {
                changed |= self
                    .tray_candidates
                    .insert(
                        TrayKey {
                            process_id: seed.process_id,
                            process_started_at_100ns: seed.process_started_at_100ns,
                            application_identity: seed.application_identity,
                        },
                        TrayCandidate,
                    )
                    .is_none();
            }
        }
        replace_snapshot(&mut self.tray_presence, changed, || {
            tray_presence(&self.tray_candidates)
        });
    }

    pub fn current_tray_presence(&self) -> Arc<Vec<TrayPresence>> {
        Arc::clone(&self.tray_presence)
    }

    pub fn reconcile_transitions(&mut self) -> Result<ReconcileResult> {
        let windows = enumerate_windows()?;
        // Periodic full reconciliation refreshes metadata as well as window facts.
        self.process_cache.clear();
        self.observe_handles(windows, true, Vec::new())
    }

    pub fn apply_window_events(&mut self, events: WindowEvents) -> Result<ReconcileResult> {
        if events.reconcile {
            return self.reconcile_transitions();
        }
        let (utc, mono) = self.timestamp();
        let mut transitions = Vec::new();
        let mut handles = HashSet::new();
        for event in events.events {
            let handle = event.window_id as usize;
            if event.kind == WindowEventKind::Destroyed {
                close_tracked(&mut self.tracked, handle, utc, mono, &mut transitions);
            }
            let hwnd = HWND(handle as *mut _);
            // SAFETY: Window handles are passed by value; a stale handle only makes the call return null.
            if self.tracked.contains_key(&handle) || unsafe { GetAncestor(hwnd, GA_ROOT) } == hwnd {
                handles.insert(handle);
            }
        }
        // A foreground event changes both ends of the focus transfer.
        handles.extend(self.tracked.iter().filter_map(|(handle, tracked)| {
            tracked
                .last_observation
                .as_ref()
                .filter(|o| o.focused)
                .map(|_| *handle)
        }));
        // SAFETY: Takes no arguments and only returns a window handle.
        let foreground = unsafe { GetForegroundWindow() };
        // An owned dialog in the foreground focuses the window that owns it, which
        // may not have been focused before.
        handles.extend(
            focus_chain(foreground)
                .iter()
                .map(|w| window_id(*w) as usize),
        );
        self.observe_handles(
            handles.into_iter().map(|h| HWND(h as *mut _)).collect(),
            false,
            transitions,
        )
    }

    fn observe_handles(
        &mut self,
        windows: Vec<HWND>,
        full: bool,
        mut transitions: Vec<WindowTransition>,
    ) -> Result<ReconcileResult> {
        // SAFETY: Takes no arguments and only returns a window handle.
        let chain = focus_chain(unsafe { GetForegroundWindow() });
        // One window is focused: the first one on the owner chain that is tracked,
        // or the chain's root owner while none is, so an owned dialog focuses the
        // window that owns it and two tracked owners are never focused at once.
        let focused = chain
            .iter()
            .find(|w| self.tracked.contains_key(&(window_id(**w) as usize)))
            .or(chain.last())
            .copied();
        let observed_at_utc_ms = unix_time_ms();
        let monotonic_ms = self.started.elapsed().as_millis().min(u64::MAX as u128) as u64;
        let mut observed_handles = HashSet::new();
        let mut process_cache = HashMap::<u32, Option<ProcessInfo>>::new();

        for hwnd in windows {
            let handle = window_id(hwnd) as usize;
            // A window that leaves the taskbar, for example by hiding to the
            // notification area, is no longer an open window instance.
            let Some(facts) = inspect_window(hwnd, focused, self.virtual_desktop.as_ref())
                .filter(|facts| facts.on_taskbar)
            else {
                close_tracked(
                    &mut self.tracked,
                    handle,
                    observed_at_utc_ms,
                    monotonic_ms,
                    &mut transitions,
                );
                continue;
            };
            observed_handles.insert(handle);

            if self
                .tracked
                .get(&handle)
                .is_some_and(|tracked| tracked.process_id != facts.process_id)
            {
                close_tracked(
                    &mut self.tracked,
                    handle,
                    observed_at_utc_ms,
                    monotonic_ms,
                    &mut transitions,
                );
            }

            if !facts.onboarding_candidate && !self.tracked.contains_key(&handle) {
                continue;
            }

            let process = process_cache
                .entry(facts.process_id)
                .or_insert_with(|| {
                    cached_process_info(
                        &mut self.process_cache,
                        facts.process_id,
                        process_creation_time,
                        process_info,
                    )
                })
                .as_ref();

            if let Some(process) = process {
                if self.tracked.get(&handle).is_some_and(|tracked| {
                    tracked.process_started_at_100ns != process.started_at_100ns
                }) {
                    close_tracked(
                        &mut self.tracked,
                        handle,
                        observed_at_utc_ms,
                        monotonic_ms,
                        &mut transitions,
                    );
                }

                if facts.onboarding_candidate
                    && !self.tracked.contains_key(&handle)
                    && let Some(identity) = resolve_identity(hwnd, process)
                {
                    self.tracked.insert(
                        handle,
                        TrackedWindow::new(facts.process_id, process, identity),
                    );
                }
            }

            if let Some(tracked) = self.tracked.get_mut(&handle) {
                let observation = tracked.observation(handle as u64, &facts);
                if let Some(kind) = transition_kind(tracked.last_observation.as_ref(), &observation)
                {
                    transitions.push(WindowTransition {
                        kind,
                        observed_at_utc_ms,
                        monotonic_ms,
                        window: observation.clone(),
                    });
                }
                tracked.last_observation = Some(observation);
            }
        }

        let closed = self
            .tracked
            .keys()
            .filter(|handle| full && !observed_handles.contains(handle))
            .copied()
            .collect::<Vec<_>>();
        for handle in closed {
            close_tracked(
                &mut self.tracked,
                handle,
                observed_at_utc_ms,
                monotonic_ms,
                &mut transitions,
            );
        }
        replace_snapshot(&mut self.current, !transitions.is_empty(), || {
            let mut observations = self
                .tracked
                .values()
                .filter_map(|tracked| tracked.last_observation.clone())
                .collect::<Vec<_>>();
            observations.sort_unstable_by_key(|observation| observation.window_id);
            observations
        });
        let tray_transitions = update_tray_candidates(
            &mut self.tray_candidates,
            &self.current,
            observed_at_utc_ms,
            monotonic_ms,
            process_matches,
        );
        replace_snapshot(
            &mut self.tray_presence,
            !tray_transitions.is_empty(),
            || tray_presence(&self.tray_candidates),
        );
        if full {
            self.process_cache.retain(|pid, _| {
                self.tracked.values().any(|w| w.process_id == *pid)
                    || self
                        .tray_candidates
                        .keys()
                        .any(|key| key.process_id == *pid)
            });
        }
        Ok(ReconcileResult {
            current: Arc::clone(&self.current),
            transitions,
            tray_transitions,
        })
    }
}

fn replace_snapshot<T>(current: &mut Arc<Vec<T>>, changed: bool, build: impl FnOnce() -> Vec<T>) {
    if changed {
        *current = Arc::new(build());
    }
}

fn tray_presence(candidates: &HashMap<TrayKey, TrayCandidate>) -> Vec<TrayPresence> {
    let mut presence = candidates
        .keys()
        .map(|key| TrayPresence {
            application_identity: key.application_identity.clone(),
            process_id: key.process_id,
            process_started_at_100ns: key.process_started_at_100ns,
        })
        .collect::<Vec<_>>();
    presence.sort();
    presence
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct TrayKey {
    process_id: u32,
    process_started_at_100ns: u64,
    application_identity: String,
}

#[derive(Clone, Debug)]
struct TrayCandidate;

/// Notification-area time is not inferred: an application counts only while it
/// has a taskbar window. Continuations seeded from an earlier collector still
/// end once the application shows a window again or exits.
fn update_tray_candidates(
    candidates: &mut HashMap<TrayKey, TrayCandidate>,
    current: &[WindowObservation],
    observed_at_utc_ms: i64,
    monotonic_ms: u64,
    process_is_alive: impl Fn(u32, u64) -> bool,
) -> Vec<TrayTransition> {
    let mut transitions = Vec::new();
    candidates.retain(|key, _| {
        // Any window of the same process generation ends it, even when that window
        // now resolves to another identity, such as a helper's launcher.
        let alive = !current.iter().any(|w| {
            w.process_id == key.process_id
                && w.process_started_at_100ns == key.process_started_at_100ns
        }) && process_is_alive(key.process_id, key.process_started_at_100ns);
        if !alive {
            transitions.push(tray_transition(
                TrayTransitionKind::Ended,
                key.clone(),
                observed_at_utc_ms,
                monotonic_ms,
            ));
        }
        alive
    });
    transitions
}

fn tray_transition(
    kind: TrayTransitionKind,
    key: TrayKey,
    observed_at_utc_ms: i64,
    monotonic_ms: u64,
) -> TrayTransition {
    TrayTransition {
        kind,
        observed_at_utc_ms,
        monotonic_ms,
        application_identity: key.application_identity,
        process_id: key.process_id,
        process_started_at_100ns: key.process_started_at_100ns,
    }
}

pub struct WinEventMonitor {
    hooks: Vec<HWINEVENTHOOK>,
    _not_send: PhantomData<Rc<()>>,
}

// Moves and resizes are seen when they finish. Programmatic moves off every
// display or to zero area wait for the periodic full reconciliation.
const WIN_EVENT_RANGES: [(u32, u32); 6] = [
    (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
    (EVENT_SYSTEM_MOVESIZEEND, EVENT_SYSTEM_MOVESIZEEND),
    (EVENT_SYSTEM_DESKTOPSWITCH, EVENT_SYSTEM_DESKTOPSWITCH),
    (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
    (EVENT_OBJECT_CREATE, EVENT_OBJECT_HIDE),
    (EVENT_OBJECT_CLOAKED, EVENT_OBJECT_UNCLOAKED),
];

impl WinEventMonitor {
    pub fn new() -> Result<Self> {
        *WINDOW_EVENTS.lock().unwrap_or_else(|e| e.into_inner()) = WindowEvents::default();
        let mut hooks = Vec::with_capacity(WIN_EVENT_RANGES.len());
        for (start, end) in WIN_EVENT_RANGES {
            // SAFETY: The callback is a plain `extern "system"` function that lives for the whole program; out-of-context hooks need no module handle.
            let hook = unsafe {
                SetWinEventHook(
                    start,
                    end,
                    None,
                    Some(win_event_callback),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT,
                )
            };
            if hook.is_invalid() {
                return Err(windows::core::Error::from_thread().into());
            }
            hooks.push(hook);
        }
        Ok(Self {
            hooks,
            _not_send: PhantomData,
        })
    }

    pub fn wait_for_change(&self, timeout: Duration) -> bool {
        let events = self.wait_for_events(timeout);
        events.reconcile || !events.events.is_empty()
    }

    pub fn wait_for_events(&self, timeout: Duration) -> WindowEvents {
        let timeout_ms = message_wait_ms(timeout);
        // SAFETY: Waits on no handles, only on this thread's message queue.
        unsafe {
            MsgWaitForMultipleObjectsEx(None, timeout_ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
        }
        pump_messages();
        std::mem::take(&mut *WINDOW_EVENTS.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

fn message_wait_ms(timeout: Duration) -> u32 {
    // Rounding down a remaining fraction of a millisecond would busy-poll until
    // the absolute deadline; Windows can only wait in whole milliseconds.
    timeout.as_nanos().div_ceil(1_000_000).min(u32::MAX as u128) as u32
}

impl Drop for WinEventMonitor {
    fn drop(&mut self) {
        for hook in self.hooks.drain(..) {
            // SAFETY: `hook` came from SetWinEventHook and is removed once.
            let _ = unsafe { UnhookWinEvent(hook) };
        }
    }
}

unsafe extern "system" fn win_event_callback(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    object_id: i32,
    child_id: i32,
    _thread_id: u32,
    _event_time_ms: u32,
) {
    let object_event = (EVENT_OBJECT_CREATE..=EVENT_OBJECT_HIDE).contains(&event)
        || (EVENT_OBJECT_CLOAKED..=EVENT_OBJECT_UNCLOAKED).contains(&event);
    if object_event && (object_id != OBJID_WINDOW.0 || child_id != CHILDID_SELF as i32) {
        return;
    }
    let mut pending = WINDOW_EVENTS.lock().unwrap_or_else(|e| e.into_inner());
    if event == EVENT_SYSTEM_DESKTOPSWITCH || hwnd.is_invalid() {
        pending.reconcile = true;
    } else {
        pending.push(WindowEvent {
            window_id: window_id(hwnd),
            kind: if event == EVENT_SYSTEM_FOREGROUND {
                WindowEventKind::Foreground
            } else if event == EVENT_OBJECT_DESTROY {
                WindowEventKind::Destroyed
            } else {
                WindowEventKind::Changed
            },
        });
    }
}

fn pump_messages() {
    let mut message = MSG::default();
    // SAFETY: `message` is a live local that each PeekMessageW fills before it is translated and dispatched.
    unsafe {
        while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

struct ComApartment(PhantomData<Rc<()>>);

impl Drop for ComApartment {
    fn drop(&mut self) {
        // SAFETY: Balances the CoInitializeEx in `new`, on the thread that owns this value.
        unsafe { CoUninitialize() };
    }
}

#[derive(Clone)]
struct ProcessInfo {
    started_at_100ns: u64,
    path: Option<String>,
    app_user_model_id: Option<String>,
    package_identity: Option<String>,
}

#[derive(Clone)]
struct ResolvedIdentity {
    key: String,
    source: IdentitySource,
    app_user_model_id: Option<String>,
    package_identity: Option<String>,
}

struct TrackedWindow {
    process_id: u32,
    process_started_at_100ns: u64,
    application_identity: String,
    identity_source: IdentitySource,
    executable_path: Option<String>,
    app_user_model_id: Option<String>,
    package_identity: Option<String>,
    last_observation: Option<WindowObservation>,
}

impl TrackedWindow {
    fn new(process_id: u32, process: &ProcessInfo, identity: ResolvedIdentity) -> Self {
        Self {
            process_id,
            process_started_at_100ns: process.started_at_100ns,
            application_identity: identity.key,
            identity_source: identity.source,
            executable_path: process.path.clone(),
            app_user_model_id: identity.app_user_model_id,
            package_identity: identity.package_identity,
            last_observation: None,
        }
    }

    fn observation(&self, window_id: u64, facts: &WindowFacts) -> WindowObservation {
        WindowObservation {
            window_id,
            process_id: self.process_id,
            process_started_at_100ns: self.process_started_at_100ns,
            application_identity: self.application_identity.clone(),
            identity_source: self.identity_source,
            executable_path: self.executable_path.clone(),
            app_user_model_id: self.app_user_model_id.clone(),
            package_identity: self.package_identity.clone(),
            displayed: facts.displayed,
            focused: facts.focused,
            on_current_virtual_desktop: facts.on_current_virtual_desktop,
            virtual_desktop_id: facts.virtual_desktop_id.clone(),
        }
    }
}

fn transition_kind(
    previous: Option<&WindowObservation>,
    current: &WindowObservation,
) -> Option<WindowTransitionKind> {
    match previous {
        None => Some(WindowTransitionKind::Opened),
        Some(previous) if previous != current => Some(WindowTransitionKind::Updated),
        Some(_) => None,
    }
}

fn close_tracked(
    tracked: &mut HashMap<usize, TrackedWindow>,
    handle: usize,
    observed_at_utc_ms: i64,
    monotonic_ms: u64,
    transitions: &mut Vec<WindowTransition>,
) {
    if let Some(tracked) = tracked.remove(&handle)
        && let Some(window) = tracked.last_observation
    {
        transitions.push(WindowTransition {
            kind: WindowTransitionKind::Closed,
            observed_at_utc_ms,
            monotonic_ms,
            window,
        });
    }
}

struct WindowFacts {
    process_id: u32,
    on_taskbar: bool,
    onboarding_candidate: bool,
    displayed: bool,
    focused: bool,
    on_current_virtual_desktop: Option<bool>,
    virtual_desktop_id: Option<String>,
}

#[derive(Clone, Copy, Default)]
struct ClassifierInput {
    root_is_self: bool,
    has_owner: bool,
    app_window: bool,
    tool_window: bool,
    no_activate: bool,
    visible: bool,
    minimized: bool,
    cloaked: Option<bool>,
    app_cloaked: bool,
    monitor_present: bool,
    has_area: bool,
    on_current_virtual_desktop: Option<bool>,
    focused: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Classification {
    on_taskbar: bool,
    onboarding_candidate: bool,
    displayed: bool,
    focused: bool,
}

fn classify(input: ClassifierInput) -> Classification {
    let structural_candidate = input.root_is_self
        && (!input.has_owner || input.app_window)
        && (!input.tool_window || input.app_window)
        && (!input.no_activate || input.app_window);
    let cloak_allows_onboarding = !input.cloaked.unwrap_or(false)
        || input.on_current_virtual_desktop == Some(false)
        || input.focused;
    // The window has a taskbar button on this or another virtual desktop. Hidden,
    // tool and cloaked-away windows have none, and minimized windows keep theirs.
    // Unknown desktop membership keeps a cloaked window until a later query, and
    // a window cloaked only by its own application keeps its button.
    let on_taskbar = structural_candidate
        && input.visible
        && (!input.cloaked.unwrap_or(false)
            || input.app_cloaked
            || input.on_current_virtual_desktop != Some(true)
            || input.focused);
    let onboarding_candidate =
        on_taskbar && cloak_allows_onboarding && input.monitor_present && input.has_area;
    let displayed = structural_candidate
        && input.visible
        && !input.minimized
        && !input.cloaked.unwrap_or(false)
        && input.monitor_present
        && input.has_area
        && input.on_current_virtual_desktop.unwrap_or(true);
    Classification {
        on_taskbar,
        onboarding_candidate,
        displayed,
        // Windows may leave the foreground on a minimized window that is not on
        // screen; it is not focused until restored.
        focused: input.focused && !input.minimized,
    }
}

fn enumerate_windows() -> windows::core::Result<Vec<HWND>> {
    unsafe extern "system" fn callback(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` is the `&mut Vec<HWND>` that `enumerate_windows` passes, and EnumWindows calls back synchronously while that borrow is alive.
        let windows = unsafe { &mut *(lparam.0 as *mut Vec<HWND>) };
        windows.push(hwnd);
        true.into()
    }

    let mut windows = Vec::new();
    // SAFETY: The callback only runs during this call, and `windows` outlives it.
    unsafe { EnumWindows(Some(callback), LPARAM(&mut windows as *mut _ as isize)) }?;
    Ok(windows)
}

/// The most owners followed from the foreground window; owner chains are short.
const MAX_OWNER_DEPTH: usize = 16;

/// The foreground window followed by its owners. A modal dialog, a find box or a
/// password prompt belongs to the application that owns it, so its owner chain
/// holds the focused application's window.
fn focus_chain(foreground: HWND) -> Vec<HWND> {
    let mut chain = Vec::new();
    let mut window = foreground;
    while !window.is_invalid() && chain.len() < MAX_OWNER_DEPTH && !chain.contains(&window) {
        chain.push(window);
        // SAFETY: Window handles are passed by value; a stale handle only makes the call fail.
        window = unsafe { GetWindow(window, GW_OWNER) }.unwrap_or_default();
    }
    chain
}

fn inspect_window(
    hwnd: HWND,
    focused: Option<HWND>,
    virtual_desktop: Option<&IVirtualDesktopManager>,
) -> Option<WindowFacts> {
    // SAFETY: Takes a window handle by value; any value is allowed.
    if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return None;
    }

    let mut process_id = 0_u32;
    // SAFETY: `hwnd` may be stale, which the call reports as process 0; `process_id` is a live out value.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut process_id)) };
    if process_id == 0 {
        return None;
    }

    // SAFETY: Window handles are passed by value; a stale handle only makes the call return null.
    let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
    // SAFETY: Window handles are passed by value; a stale handle only makes the call fail.
    let owner = unsafe { GetWindow(hwnd, GW_OWNER) }.ok();
    // SAFETY: Window handles are passed by value; a stale handle only makes the call return 0.
    let extended_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
    // SAFETY: Window handles are passed by value; a stale handle only makes the call return false.
    let visible = unsafe { IsWindowVisible(hwnd) }.as_bool();
    // SAFETY: Window handles are passed by value; a stale handle only makes the call return false.
    let minimized = unsafe { IsIconic(hwnd) }.as_bool();
    let cloak = window_cloak(hwnd);
    let rect = window_rect(hwnd);
    // SAFETY: Window handles are passed by value; a stale handle only makes the call return null.
    let monitor_present = !unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL) }.is_invalid();
    let (on_current_virtual_desktop, virtual_desktop_id) = virtual_desktop
        // SAFETY: `manager` is a live COM interface on this thread and the window handle is passed by value.
        .map(|manager| unsafe {
            (
                manager
                    .IsWindowOnCurrentVirtualDesktop(hwnd)
                    .ok()
                    .map(|value| value.as_bool()),
                manager
                    .GetWindowDesktopId(hwnd)
                    .ok()
                    .map(|value| format!("{value:?}")),
            )
        })
        .unwrap_or((None, None));
    let classification = classify(ClassifierInput {
        root_is_self: root == hwnd,
        has_owner: owner.is_some(),
        app_window: extended_style & WS_EX_APPWINDOW.0 != 0,
        tool_window: extended_style & WS_EX_TOOLWINDOW.0 != 0,
        no_activate: extended_style & WS_EX_NOACTIVATE.0 != 0,
        visible,
        minimized,
        cloaked: cloak.map(|value| value != 0),
        app_cloaked: cloak == Some(DWM_CLOAKED_APP),
        monitor_present,
        has_area: rect.is_some_and(|value| value.right > value.left && value.bottom > value.top),
        on_current_virtual_desktop,
        focused: focused == Some(hwnd),
    });

    Some(WindowFacts {
        process_id,
        on_taskbar: classification.on_taskbar,
        onboarding_candidate: classification.onboarding_candidate,
        displayed: classification.displayed,
        focused: classification.focused,
        on_current_virtual_desktop,
        virtual_desktop_id,
    })
}

fn process_info(process_id: u32) -> Option<ProcessInfo> {
    let mut info = read_process_info(process_id)?;
    if let Some(launcher) = info
        .path
        .as_deref()
        .filter(|path| is_window_helper(path))
        .and_then(|helper| helper_launcher(process_id, info.started_at_100ns, helper))
    {
        // Identity and metadata come from the launcher; window and PID-reuse
        // checks still use the helper process that owns the window.
        info = ProcessInfo {
            started_at_100ns: info.started_at_100ns,
            ..launcher
        };
    }
    Some(info)
}

fn read_process_info(process_id: u32) -> Option<ProcessInfo> {
    // SAFETY: Takes only flags and a process id; the result is checked and wrapped so the handle is closed.
    let handle =
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id) }.ok()?;
    let handle = ProcessHandle(handle);
    let started_at_100ns = process_start_time(handle.0)?;
    let mut path_buffer = vec![0_u16; 32_768];
    let mut path_length = path_buffer.len() as u32;
    // SAFETY: `handle` is open, and `path_buffer` holds the `path_length` UTF-16 units the call may write.
    let path = unsafe {
        QueryFullProcessImageNameW(
            handle.0,
            Default::default(),
            PWSTR(path_buffer.as_mut_ptr()),
            &mut path_length,
        )
    }
    .ok()
    .map(|_| String::from_utf16_lossy(&path_buffer[..path_length as usize]));

    Some(ProcessInfo {
        started_at_100ns,
        path,
        app_user_model_id: query_process_string(handle.0, GetApplicationUserModelId),
        package_identity: query_process_string(handle.0, GetPackageFullName),
    })
}

/// Some programs draw their main window from a helper process, as Steam does with
/// `steamwebhelper.exe`. Such a window belongs to the program that started the
/// helper from its own installation folder, which is what the taskbar presents.
fn is_window_helper(path: &str) -> bool {
    let path = normalize_path(path);
    let name = path.rsplit('\\').next().unwrap_or_default();
    name.rsplit_once('.')
        .map_or(name, |(stem, _)| stem)
        .ends_with("helper")
}

fn installs_helper(launcher: &str, helper: &str) -> bool {
    let launcher = normalize_path(launcher);
    let helper = normalize_path(helper);
    launcher != helper
        && launcher
            .rsplit_once('\\')
            .is_some_and(|(folder, _)| helper.starts_with(&format!("{folder}\\")))
}

fn helper_launcher(process_id: u32, started_at_100ns: u64, helper: &str) -> Option<ProcessInfo> {
    let (mut child, mut child_started) = (process_id, started_at_100ns);
    // Browser-style helpers may be started by another copy of the same helper.
    for _ in 0..4 {
        let parent_id = parent_process_id(child)?;
        let parent = read_process_info(parent_id)?;
        // A parent started after its child is an unrelated process reusing the PID.
        if parent.started_at_100ns > child_started {
            return None;
        }
        let path = parent.path.as_deref()?;
        if normalize_path(path) != normalize_path(helper) {
            return installs_helper(path, helper).then_some(parent);
        }
        child = parent_id;
        child_started = parent.started_at_100ns;
    }
    None
}

fn parent_process_id(process_id: u32) -> Option<u32> {
    // SAFETY: Takes only flags; the result is checked and wrapped so the handle is closed.
    let snapshot = ProcessHandle(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }.ok()?);
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    // SAFETY: `snapshot` is open and `entry.dwSize` is set, as the call requires.
    let mut found = unsafe { Process32FirstW(snapshot.0, &mut entry) }.is_ok();
    while found {
        if entry.th32ProcessID == process_id {
            return Some(entry.th32ParentProcessID);
        }
        // SAFETY: `snapshot` is open and `entry.dwSize` is set, as the call requires.
        found = unsafe { Process32NextW(snapshot.0, &mut entry) }.is_ok();
    }
    None
}

fn process_matches(process_id: u32, expected_started_at_100ns: u64) -> bool {
    process_creation_time(process_id) == Some(expected_started_at_100ns)
}

fn cached_process_info(
    cache: &mut HashMap<u32, ProcessInfo>,
    pid: u32,
    creation: impl FnOnce(u32) -> Option<u64>,
    load: impl FnOnce(u32) -> Option<ProcessInfo>,
) -> Option<ProcessInfo> {
    if let Some(info) = cache.get(&pid)
        && creation(pid) == Some(info.started_at_100ns)
    {
        return Some(info.clone());
    }
    cache.remove(&pid);
    let info = load(pid)?;
    cache.insert(pid, info.clone());
    Some(info)
}

fn process_creation_time(process_id: u32) -> Option<u64> {
    // SAFETY: Takes only flags and a process id; the result is checked and wrapped so the handle is closed.
    unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id) }
        .ok()
        .and_then(|handle| {
            let handle = ProcessHandle(handle);
            process_start_time(handle.0)
        })
}

fn process_start_time(handle: HANDLE) -> Option<u64> {
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: The caller keeps `handle` open, and all four out pointers are live locals.
    unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) }.ok()?;
    Some(((creation.dwHighDateTime as u64) << 32) | creation.dwLowDateTime as u64)
}

fn query_process_string(
    handle: HANDLE,
    function: unsafe fn(HANDLE, *mut u32, Option<PWSTR>) -> windows::Win32::Foundation::WIN32_ERROR,
) -> Option<String> {
    let mut length = 0_u32;
    // SAFETY: `function` is one of the package-name APIs; with no buffer it only writes the required length into the live `length`.
    let _ = unsafe { function(handle, &mut length, None) };
    if length == 0 {
        return None;
    }
    let mut buffer = vec![0_u16; length as usize];
    // SAFETY: `buffer` holds `length` UTF-16 units, as the call above asked for.
    if unsafe { function(handle, &mut length, Some(PWSTR(buffer.as_mut_ptr()))) }.0 != 0 {
        return None;
    }
    let used = buffer
        .iter()
        .position(|value| *value == 0)
        .unwrap_or(buffer.len());
    (used > 0).then(|| String::from_utf16_lossy(&buffer[..used]))
}

fn resolve_identity(hwnd: HWND, process: &ProcessInfo) -> Option<ResolvedIdentity> {
    if process
        .path
        .as_deref()
        .is_some_and(|path| is_one_time_installer(path) || is_system_component(path))
    {
        return None;
    }
    let window_aumid = window_app_user_model_id(hwnd);
    if let Some(value) = window_aumid {
        return Some(ResolvedIdentity {
            key: format!("aumid:{}", value.to_lowercase()),
            source: IdentitySource::WindowAppUserModelId,
            app_user_model_id: Some(value),
            package_identity: process.package_identity.clone(),
        });
    }
    if let Some(value) = &process.app_user_model_id {
        return Some(ResolvedIdentity {
            key: format!("aumid:{}", value.to_lowercase()),
            source: IdentitySource::ProcessAppUserModelId,
            app_user_model_id: Some(value.clone()),
            package_identity: process.package_identity.clone(),
        });
    }
    if let Some(value) = &process.package_identity {
        return Some(ResolvedIdentity {
            key: format!("package:{}", value.to_lowercase()),
            source: IdentitySource::Package,
            app_user_model_id: None,
            package_identity: Some(value.clone()),
        });
    }
    process.path.as_ref().and_then(|path| {
        (!is_identityless_host(path)).then(|| ResolvedIdentity {
            key: format!("path:{}", normalize_path(path)),
            source: IdentitySource::ExecutablePath,
            app_user_model_id: None,
            package_identity: None,
        })
    })
}

fn window_app_user_model_id(hwnd: HWND) -> Option<String> {
    // SAFETY: Window handles are passed by value; COM is initialized on the observer thread that calls this.
    let store: IPropertyStore = unsafe { SHGetPropertyStoreForWindow(hwnd) }.ok()?;
    // SAFETY: `store` is a live property store and the key is a static PROPERTYKEY.
    let value = unsafe { store.GetValue(&APP_USER_MODEL_ID) }.ok()?;
    // SAFETY: `value` is a live PROPVARIANT that the store returned.
    let text = unsafe { PropVariantToStringAlloc(&value) }.ok()?;
    // SAFETY: PropVariantToStringAlloc succeeded, so `text` is a NUL-terminated string that stays allocated until the free below.
    let result = unsafe { text.to_string() }
        .ok()
        .filter(|value| !value.is_empty());
    // SAFETY: `text` was allocated with CoTaskMemAlloc, is freed once and not used again.
    unsafe { CoTaskMemFree(Some(text.0.cast())) };
    result
}

fn is_identityless_host(path: &str) -> bool {
    path.rsplit(['\\', '/']).next().is_some_and(|name| {
        name.eq_ignore_ascii_case("ApplicationFrameHost.exe")
            || name.eq_ignore_ascii_case("RuntimeBroker.exe")
    })
}

/// Installers and uninstallers run once and are not applications the user works
/// in, so they are never recorded. Like Windows' installer detection, this keys
/// on the file name. In a temporary directory only installer helpers count, such
/// as Inno Setup's `is-*.tmp\*.tmp` and NSIS's `~nsu*.tmp\Au_.exe`; portable or
/// self-extracted applications running there are still recorded.
fn is_one_time_installer(path: &str) -> bool {
    let path = normalize_path(path);
    let name = path.rsplit('\\').next().unwrap_or_default();
    let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
    let named_as_installer = ["setup", "install", "uninst"]
        .iter()
        .any(|keyword| stem.contains(keyword))
        || stem.starts_with("unins")
        || stem == "msiexec";
    let temporary = path.contains(r"\appdata\local\temp\")
        || path.contains(r"\windows\temp\")
        || std::env::temp_dir()
            .to_str()
            .map(normalize_path)
            .is_some_and(|temp| path.starts_with(temp.trim_end_matches('\\')));
    let folder = path.rsplit('\\').nth(1).unwrap_or_default();
    let helper = temporary && (name.ends_with(".tmp") || folder.ends_with(".tmp"));
    named_as_installer || helper
}

fn normalize_path(path: &str) -> String {
    path.replace('/', "\\").to_lowercase()
}

fn window_rect(hwnd: HWND) -> Option<RECT> {
    let mut rect = RECT::default();
    // SAFETY: `rect` is a live out value and the window handle is passed by value.
    unsafe { GetWindowRect(hwnd, &mut rect) }.ok()?;
    Some(rect)
}

/// Windows' own surfaces are not applications the user works in, so they are
/// never recorded, and history recorded before is not shown. Start, Search, the
/// notification center, the touch keyboard and the lock screen are Windows'
/// system apps; quick settings, file pickers, the "open with" chooser and
/// sign-in prompts are shell hosts in System32.
pub fn is_system_component(path: &str) -> bool {
    const SHELL_HOSTS: [&str; 7] = [
        "shellhost.exe",
        "pickerhost.exe",
        "openwith.exe",
        "credentialuibroker.exe",
        "logonui.exe",
        "consent.exe",
        "smartscreen.exe",
    ];
    let path = normalize_path(path);
    path.contains(r"\windows\systemapps\")
        || path.rsplit_once('\\').is_some_and(|(folder, name)| {
            folder.ends_with(r"\windows\system32") && SHELL_HOSTS.contains(&name)
        })
}

/// The desktop and taskbar windows of the shell, which belong to no application.
fn is_shell_window(hwnd: HWND) -> bool {
    const SHELL_CLASSES: [&str; 6] = [
        "Progman",
        "WorkerW",
        "Shell_TrayWnd",
        "Shell_SecondaryTrayWnd",
        "NotifyIconOverflowWindow",
        "TopLevelWindowForOverflowXamlIsland",
    ];
    let mut buffer = [0_u16; 64];
    // SAFETY: The buffer is live and its length is passed with it; a stale handle only makes the call return 0.
    let length = unsafe { GetClassNameW(hwnd, &mut buffer) };
    let Ok(length) = usize::try_from(length) else {
        return false;
    };
    let class = String::from_utf16_lossy(&buffer[..length.min(buffer.len())]);
    SHELL_CLASSES.contains(&class.as_str())
}

/// Whether `rect`, the window's frame, covers the whole display it is on.
fn covers_its_display(hwnd: HWND, rect: &RECT) -> bool {
    // SAFETY: Window handles are passed by value; a stale handle only makes the call return null.
    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL) };
    if monitor.is_invalid() {
        return false;
    }
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `info` is a live MONITORINFO whose size field is set, and the monitor handle came from Windows just above.
    if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
        return false;
    }
    let display = info.rcMonitor;
    rect.left <= display.left
        && rect.top <= display.top
        && rect.right >= display.right
        && rect.bottom >= display.bottom
}

/// The window's rectangle as it is drawn, without the invisible resize borders
/// that `GetWindowRect` includes, so a maximized window does not reach into the
/// neighbouring display.
pub fn visible_frame(hwnd: HWND) -> Option<RECT> {
    let mut rect = RECT::default();
    // SAFETY: `rect` is a live RECT and the size passed is exactly its size.
    let framed = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut rect as *mut RECT).cast(),
            std::mem::size_of::<RECT>() as u32,
        )
    };
    if framed.is_ok() {
        return Some(rect);
    }
    window_rect(hwnd)
}

fn window_cloak(hwnd: HWND) -> Option<u32> {
    let mut value = 0_u32;
    // SAFETY: `value` is a live u32 and the size passed is exactly its size.
    unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut value as *mut u32).cast(),
            std::mem::size_of::<u32>() as u32,
        )
    }
    .ok()?;
    Some(value)
}

fn window_id(hwnd: HWND) -> u64 {
    hwnd.0 as usize as u64
}

fn unix_time_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

struct ProcessHandle(HANDLE);

impl Drop for ProcessHandle {
    fn drop(&mut self) {
        // SAFETY: The handle was checked when it was opened, and this owner closes it once.
        unsafe { CloseHandle(self.0) }.ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_wait_rounds_remaining_fractions_up_without_delaying_due_checks() {
        for (nanos, milliseconds) in [(0, 0), (1, 1), (999_999, 1), (1_000_000, 1), (1_000_001, 2)]
        {
            assert_eq!(message_wait_ms(Duration::from_nanos(nanos)), milliseconds);
        }
        assert_eq!(message_wait_ms(Duration::from_secs(u64::MAX)), u32::MAX);
    }

    #[test]
    fn win_event_hooks_skip_cursor_rate_location_events_but_see_completed_moves() {
        let hooked = |event| {
            WIN_EVENT_RANGES
                .iter()
                .any(|&(start, end)| (start..=end).contains(&event))
        };
        // Out-of-context hooks cannot filter by object, so every cursor or caret
        // move would wake the collector even though the callback discards it.
        assert!(!hooked(
            windows::Win32::UI::WindowsAndMessaging::EVENT_OBJECT_LOCATIONCHANGE
        ));
        assert!(hooked(EVENT_SYSTEM_MOVESIZEEND));
    }

    #[test]
    fn unchanged_observations_reuse_the_snapshot_and_changed_ones_replace_it() {
        let mut current = Arc::new(vec![observation(true, true)]);
        let previous = Arc::clone(&current);
        replace_snapshot(&mut current, false, || {
            panic!("unchanged state must not be copied")
        });
        assert!(Arc::ptr_eq(&previous, &current));
        replace_snapshot(&mut current, true, || vec![observation(false, false)]);
        assert!(!Arc::ptr_eq(&previous, &current));
        assert!(previous[0].focused);
        assert!(!current[0].focused);
        let retired = Arc::downgrade(&previous);
        drop(previous);
        assert!(retired.upgrade().is_none());
    }

    #[test]
    fn event_overflow_requires_full_reconciliation_instead_of_losing_windows() {
        let mut events = WindowEvents::default();
        for id in 0..2050 {
            events.push(WindowEvent {
                window_id: id,
                kind: WindowEventKind::Changed,
            });
        }
        assert!(events.reconcile);
        assert!(events.events.is_empty());
    }

    #[test]
    fn process_cache_reuses_metadata_but_detects_pid_reuse_and_retries_denied_reads() {
        let mut cache = HashMap::new();
        let info = |started| ProcessInfo {
            started_at_100ns: started,
            path: Some(format!("process-{started}")),
            app_user_model_id: None,
            package_identity: None,
        };
        assert_eq!(
            cached_process_info(&mut cache, 1, |_| None, |_| Some(info(10)))
                .unwrap()
                .path
                .as_deref(),
            Some("process-10")
        );
        assert_eq!(
            cached_process_info(
                &mut cache,
                1,
                |_| Some(10),
                |_| panic!("metadata must be reused")
            )
            .unwrap()
            .started_at_100ns,
            10
        );
        assert_eq!(
            cached_process_info(&mut cache, 1, |_| Some(20), |_| Some(info(20)))
                .unwrap()
                .started_at_100ns,
            20
        );
        assert!(cached_process_info(&mut cache, 1, |_| None, |_| None).is_none());
        assert!(!cache.contains_key(&1));
        assert_eq!(
            cached_process_info(&mut cache, 1, |_| None, |_| Some(info(30)))
                .unwrap()
                .started_at_100ns,
            30
        );
    }

    fn observation(displayed: bool, focused: bool) -> WindowObservation {
        WindowObservation {
            window_id: 10,
            process_id: 20,
            process_started_at_100ns: 30,
            application_identity: "path:c:\\apps\\sample.exe".to_owned(),
            identity_source: IdentitySource::ExecutablePath,
            executable_path: Some(r"C:\Apps\Sample.exe".to_owned()),
            app_user_model_id: None,
            package_identity: None,
            displayed,
            focused,
            on_current_virtual_desktop: Some(true),
            virtual_desktop_id: Some("desktop".to_owned()),
        }
    }

    fn visible_window() -> ClassifierInput {
        ClassifierInput {
            root_is_self: true,
            visible: true,
            monitor_present: true,
            has_area: true,
            on_current_virtual_desktop: Some(true),
            ..Default::default()
        }
    }

    #[test]
    fn hidden_create_is_not_a_user_window() {
        let classified = classify(ClassifierInput {
            root_is_self: true,
            monitor_present: true,
            has_area: true,
            ..Default::default()
        });
        assert!(!classified.onboarding_candidate);
        assert!(!classified.displayed);
    }

    #[test]
    fn visible_top_level_window_onboards_and_displays() {
        let classified = classify(visible_window());
        assert!(classified.onboarding_candidate);
        assert!(classified.displayed);
    }

    #[test]
    fn owned_tool_and_no_activate_windows_do_not_onboard() {
        for input in [
            ClassifierInput {
                has_owner: true,
                ..visible_window()
            },
            ClassifierInput {
                tool_window: true,
                ..visible_window()
            },
            ClassifierInput {
                no_activate: true,
                ..visible_window()
            },
        ] {
            assert!(!classify(input).onboarding_candidate);
        }
    }

    #[test]
    fn minimized_window_is_open_but_not_displayed() {
        let classified = classify(ClassifierInput {
            minimized: true,
            ..visible_window()
        });
        assert!(classified.onboarding_candidate);
        assert!(!classified.displayed);
    }

    #[test]
    fn minimized_foreground_window_is_not_focused() {
        let classified = classify(ClassifierInput {
            minimized: true,
            focused: true,
            ..visible_window()
        });
        assert!(classified.on_taskbar);
        assert!(!classified.displayed);
        assert!(!classified.focused);
    }

    #[test]
    fn other_desktop_cloaked_window_can_onboard_as_background() {
        let classified = classify(ClassifierInput {
            cloaked: Some(true),
            on_current_virtual_desktop: Some(false),
            ..visible_window()
        });
        assert!(classified.onboarding_candidate);
        assert!(!classified.displayed);
    }

    #[test]
    fn identity_prefers_explicit_values_and_normalizes_path_fallback() {
        let process = ProcessInfo {
            started_at_100ns: 1,
            path: Some("C:/Apps/Sample.EXE".to_owned()),
            app_user_model_id: Some("Vendor.Process".to_owned()),
            package_identity: Some("Vendor.Package".to_owned()),
        };
        let identity = resolve_identity(HWND::default(), &process).unwrap();
        assert_eq!(identity.source, IdentitySource::ProcessAppUserModelId);
        assert_eq!(identity.key, "aumid:vendor.process");

        let fallback = resolve_identity(
            HWND::default(),
            &ProcessInfo {
                app_user_model_id: None,
                package_identity: None,
                ..process
            },
        )
        .unwrap();
        assert_eq!(fallback.source, IdentitySource::ExecutablePath);
        assert_eq!(fallback.key, "path:c:\\apps\\sample.exe");
    }

    #[test]
    fn closing_the_last_window_does_not_start_tray_background() {
        let mut candidates = HashMap::new();
        assert!(update_tray_candidates(&mut candidates, &[], 100, 10, |_, _| true).is_empty());
        assert!(candidates.is_empty());
    }

    #[test]
    fn seeded_tray_background_ends_when_a_window_returns_or_the_process_exits() {
        let window = observation(false, false);
        let key = TrayKey {
            process_id: window.process_id,
            process_started_at_100ns: window.process_started_at_100ns,
            application_identity: window.application_identity.clone(),
        };
        let mut candidates = HashMap::from([(key.clone(), TrayCandidate)]);
        assert!(update_tray_candidates(&mut candidates, &[], 100, 10, |_, _| true).is_empty());
        // The window may now resolve to another identity, such as a helper's launcher.
        let reopened = WindowObservation {
            application_identity: "path:c:\\apps\\launcher.exe".to_owned(),
            ..window
        };
        let ended = update_tray_candidates(&mut candidates, &[reopened], 200, 110, |_, _| true);
        assert_eq!(ended[0].kind, TrayTransitionKind::Ended);
        assert!(candidates.is_empty());

        candidates.insert(key, TrayCandidate);
        let ended = update_tray_candidates(&mut candidates, &[], 300, 210, |_, _| false);
        assert_eq!(ended[0].kind, TrayTransitionKind::Ended);
        assert!(candidates.is_empty());
    }

    #[test]
    fn windows_without_a_taskbar_button_are_not_open() {
        // Hidden to the notification area, turned into a tool window, or
        // cloaked away on the current desktop.
        for input in [
            ClassifierInput {
                visible: false,
                ..visible_window()
            },
            ClassifierInput {
                tool_window: true,
                ..visible_window()
            },
            ClassifierInput {
                cloaked: Some(true),
                ..visible_window()
            },
        ] {
            assert!(!classify(input).on_taskbar);
        }
        // A cloaked window stays open while its desktop membership is unknown or
        // when only its application cloaked it, and an app window keeps its
        // button despite WS_EX_NOACTIVATE.
        for input in [
            ClassifierInput {
                cloaked: Some(true),
                app_cloaked: true,
                ..visible_window()
            },
            ClassifierInput {
                cloaked: Some(true),
                on_current_virtual_desktop: None,
                ..visible_window()
            },
            ClassifierInput {
                no_activate: true,
                app_window: true,
                ..visible_window()
            },
        ] {
            assert!(classify(input).on_taskbar);
        }
        // Minimized windows keep their taskbar button off any monitor.
        assert!(
            classify(ClassifierInput {
                minimized: true,
                monitor_present: false,
                ..visible_window()
            })
            .on_taskbar
        );
    }

    #[test]
    fn windows_own_surfaces_such_as_start_search_and_the_lock_screen_are_not_applications() {
        for shell in [
            r"C:\Windows\SystemApps\Microsoft.Windows.StartMenuExperienceHost_cw5n1h2txyewy\StartMenuExperienceHost.exe",
            r"C:\Windows\SystemApps\MicrosoftWindows.Client.CBS_cw5n1h2txyewy\SearchHost.exe",
            r"C:\Windows\SystemApps\Microsoft.LockApp_cw5n1h2txyewy\LockApp.exe",
            r"c:/windows/system32/ShellHost.exe",
            r"C:\Windows\System32\OpenWith.exe",
        ] {
            assert!(is_system_component(shell), "{shell}");
        }
        // Ordinary packaged and system applications are recorded.
        for application in [
            r"C:\Program Files\WindowsApps\Vendor.App_1.0.0.0_x64__abc\App.exe",
            r"C:\Windows\ImmersiveControlPanel\SystemSettings.exe",
            r"C:\Windows\System32\notepad.exe",
            r"C:\Windows\explorer.exe",
            r"D:\Tools\System32\ShellHost.exe",
        ] {
            assert!(!is_system_component(application), "{application}");
        }
    }

    #[test]
    fn helper_windows_belong_to_the_launcher_that_installs_them() {
        assert!(is_window_helper(
            r"C:\Program Files (x86)\Steam\bin\cef\cef.win7x64\steamwebhelper.exe"
        ));
        assert!(installs_helper(
            r"C:\Program Files (x86)\Steam\steam.exe",
            r"C:\Program Files (x86)\Steam\bin\cef\cef.win7x64\steamwebhelper.exe"
        ));
        // Games launched from a library folder are applications in their own right.
        assert!(!is_window_helper(
            r"C:\Program Files (x86)\Steam\steamapps\common\Game\Game.exe"
        ));
        // A helper started from elsewhere keeps its own identity.
        assert!(!installs_helper(
            r"C:\Windows\explorer.exe",
            r"D:\Tools\Helper\ToolHelper.exe"
        ));
        assert!(!installs_helper(
            r"C:\Apps\Helper.exe",
            r"C:\Apps\Helper.exe"
        ));
    }

    #[test]
    fn identityless_system_hosts_are_not_applications() {
        assert!(is_identityless_host(
            r"C:\Windows\System32\ApplicationFrameHost.exe"
        ));
        assert!(is_identityless_host(
            r"C:\Windows\System32\RuntimeBroker.exe"
        ));
        assert!(!is_identityless_host(r"C:\Apps\Timelens.exe"));
    }

    #[test]
    fn one_time_installers_are_not_applications() {
        for installer in [
            r"D:\Downloads\Timelens-0.1.0-x64-setup.exe",
            r"C:\Users\Me\AppData\Local\Temp\is-ABC12.tmp\Timelens-0.1.0-x64-setup.tmp",
            r"C:\Program Files\Timelens\unins000.exe",
            r"C:\Program Files\Tool\Uninstall.exe",
            r"C:\Windows\System32\msiexec.exe",
            r"C:\Users\Me\Downloads\VSCodeUserSetup-x64.exe",
            r"C:\Users\Me\AppData\Local\Temp\~nsuA.tmp\Au_.exe",
        ] {
            assert!(is_one_time_installer(installer), "{installer}");
        }
        for application in [
            r"D:\Software\Microsoft VS Code\Code.exe",
            r"C:\Program Files\Timelens\Timelens.exe",
            r"C:\Windows\explorer.exe",
            // Squirrel-style launchers keep running the real application.
            r"C:\Users\Me\AppData\Local\Discord\Update.exe",
            // Self-extracted and portable applications run their UI from temp.
            r"C:\Users\Me\AppData\Local\Temp\7zS1234\payload.exe",
            r"C:\Windows\Temp\portable\Viewer.exe",
        ] {
            assert!(!is_one_time_installer(application), "{application}");
        }
    }

    #[test]
    fn transition_diff_reports_only_semantic_changes() {
        let displayed = observation(true, true);
        assert_eq!(
            transition_kind(None, &displayed),
            Some(WindowTransitionKind::Opened)
        );
        assert_eq!(transition_kind(Some(&displayed), &displayed), None);

        let background = observation(false, false);
        assert_eq!(
            transition_kind(Some(&displayed), &background),
            Some(WindowTransitionKind::Updated)
        );
    }
}
