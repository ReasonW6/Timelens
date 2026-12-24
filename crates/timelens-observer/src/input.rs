use std::{
    collections::{HashMap, HashSet},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{SystemTime, UNIX_EPOCH},
};

use windows::{
    Win32::{
        Foundation::{E_FAIL, HWND, LPARAM, LRESULT, WPARAM},
        System::{
            SystemInformation::GetTickCount,
            Threading::{
                GetCurrentThread, GetCurrentThreadId, SetThreadPriority,
                THREAD_PRIORITY_TIME_CRITICAL,
            },
        },
        UI::{
            Input::KeyboardAndMouse::{GetKeyboardLayout, GetLastInputInfo, LASTINPUTINFO},
            WindowsAndMessaging::{
                CallNextHookEx, GW_OWNER, GetForegroundWindow, GetMessageW, GetWindow,
                GetWindowThreadProcessId, HHOOK, KBDLLHOOKSTRUCT, LLKHF_EXTENDED, LLKHF_INJECTED,
                LLMHF_INJECTED, MSG, MSLLHOOKSTRUCT, PM_NOREMOVE, PeekMessageW, PostThreadMessageW,
                SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_APP,
                WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_QUIT, WM_RBUTTONDOWN,
                WM_SYSKEYDOWN, WM_SYSKEYUP,
            },
        },
    },
    core::Error,
};

const MAX_DISTINCT_INPUT_SAMPLES: usize = 4096;
const OTHER_SCAN_CODE: u16 = 0;
/// Asks the hook thread to put a new hook in place of the one it has, for the
/// device in `wParam`.
const REPLACE_HOOK: u32 = WM_APP;
/// Asks it to try a second hook beside that one instead.
const TRY_HOOK: u32 = WM_APP + 1;
/// Asks it to end that trial, keeping the new hook if `lParam` is not zero.
const END_TRIAL: u32 = WM_APP + 2;
/// Takes away the hook in use as Windows would, without telling anyone.
#[cfg(test)]
const LOSE_HOOK: u32 = WM_APP + 3;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum InputSampleKind {
    Keyboard {
        scan_code: u16,
        keyboard_layout: u64,
    },
    Mouse(MouseButton),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InputSample {
    pub minute_started_at_utc_ms: i64,
    pub window_id: u64,
    pub window_process_id: u32,
    /// The foreground window was an owned window, such as a dialog, and
    /// `window_id` is the root of its owner chain.
    pub owned: bool,
    pub kind: InputSampleKind,
    pub count: u32,
}

#[derive(Debug, Default, Eq, PartialEq)]
pub struct InputDrain {
    pub samples: Vec<InputSample>,
    pub overflowed: bool,
}

/// Counts physical key presses and clicks through low-level hooks.
///
/// Windows runs low-level hook callbacks on the installing thread, and every input
/// event system-wide waits for them. The hooks therefore live on a dedicated thread
/// that does nothing but pump messages, so slow work elsewhere in the collector can
/// never delay input or make Windows remove the hooks after repeated timeouts.
///
/// Windows may still remove them, without a word, most often as the device wakes.
/// They are therefore installed again after a break in observation, and a
/// [`HookWatch`] for each compares what they see with what Windows says it got.
pub struct InputMonitor {
    hook_thread_id: u32,
    hook_thread: Option<JoinHandle<()>>,
    watches: [HookWatch; 2],
}

/// A span in which the hook of one device was gone. Whatever that device sent
/// then was not counted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MissedInput {
    pub started_at_utc_ms: i64,
    pub ended_at_utc_ms: i64,
}

impl InputMonitor {
    pub fn new() -> Result<Self, Error> {
        if let Ok(mut state) = hook_state().lock() {
            state.reset();
        }
        hook_contention().store(false, Ordering::Release);
        for device in Device::ALL {
            device.feed().tick.store(tick_count(), Ordering::Release);
        }
        let (ready_sender, ready_receiver) = mpsc::sync_channel(1);
        let hook_thread = thread::Builder::new()
            .name("timelens-input-hooks".to_owned())
            .spawn(move || run_hook_thread(&ready_sender))?;
        match ready_receiver.recv() {
            Ok(Ok(hook_thread_id)) => Ok(Self {
                hook_thread_id,
                hook_thread: Some(hook_thread),
                watches: Default::default(),
            }),
            Ok(Err(error)) => {
                let _ = hook_thread.join();
                Err(error)
            }
            Err(_) => {
                let _ = hook_thread.join();
                Err(Error::new(
                    E_FAIL,
                    "the input hook thread exited during startup",
                ))
            }
        }
    }

    pub fn drain(&self) -> InputDrain {
        let contention = hook_contention().swap(false, Ordering::AcqRel);
        hook_state()
            .lock()
            .map(|mut state| state.drain(contention))
            .unwrap_or(InputDrain {
                samples: Vec::new(),
                overflowed: true,
            })
    }

    /// Observation of input begins again, after sleep or a locked session. The
    /// hooks may not have come through it, and keys let go meanwhile were not seen.
    /// Returns what [`Self::settle`] does, for the hooks from before.
    pub fn resume(&mut self, now_utc_ms: i64) -> Vec<MissedInput> {
        let missed = self.settle(now_utc_ms);
        self.interrupted();
        for device in Device::ALL {
            if self.watches[device as usize].resume() {
                self.tell_hook_thread(REPLACE_HOOK, device as usize, false);
            }
        }
        missed
    }

    /// Input went elsewhere for a while, to the secure desktop for example, where
    /// the hooks see nothing and need not: neither a held key that was let go
    /// there nor input that reached Windows there says anything about them.
    pub fn interrupted(&mut self) {
        if let Ok(mut state) = hook_state().lock() {
            state.pressed_scan_codes.clear();
        }
        for watch in &mut self.watches {
            watch.interrupted();
        }
    }

    /// Checks that the hooks still see the input Windows gets, and tries new ones
    /// beside them when they seem not to. Returns when input was missed, once a
    /// new hook proves that the old one was gone.
    pub fn check_hooks(&mut self, now_utc_ms: i64) -> Vec<MissedInput> {
        self.judge(now_utc_ms, HookWatch::check)
    }

    /// Returns when input was missed, by what trials show so far. For when input
    /// stops being counted, and there may be no later check.
    pub fn settle(&mut self, now_utc_ms: i64) -> Vec<MissedInput> {
        self.judge(now_utc_ms, HookWatch::settle)
    }

    fn judge(
        &mut self,
        now_utc_ms: i64,
        verdict: fn(&mut HookWatch, Clock, Seen) -> HookVerdict,
    ) -> Vec<MissedInput> {
        // Read before what the hooks saw, so that they are never behind for an
        // event that came in between.
        let Some(system_tick) = last_system_input() else {
            return Vec::new();
        };
        let seen = Device::ALL.map(|device| device.feed().read());
        let clock = Clock {
            utc_ms: now_utc_ms,
            tick: tick_count(),
            system_tick,
            seen_tick: later(seen[0].tick, seen[1].tick),
        };
        let mut missed = Vec::new();
        for (device, seen) in seen.into_iter().enumerate() {
            match verdict(&mut self.watches[device], clock, seen) {
                HookVerdict::Undecided => {}
                HookVerdict::Try => self.tell_hook_thread(TRY_HOOK, device, false),
                HookVerdict::OldWorks => self.tell_hook_thread(END_TRIAL, device, false),
                HookVerdict::OldGone(span) => {
                    self.tell_hook_thread(END_TRIAL, device, true);
                    missed.push(span);
                }
            }
        }
        missed
    }

    fn tell_hook_thread(&self, message: u32, device: usize, keep_new: bool) {
        // SAFETY: Posting to a thread id takes no pointers; if the hook thread has exited the call just fails.
        let posted = unsafe {
            PostThreadMessageW(
                self.hook_thread_id,
                message,
                WPARAM(device),
                LPARAM(isize::from(keep_new)),
            )
        };
        if let Err(error) = posted {
            eprintln!("the input hook thread cannot be reached: {error}");
        }
    }
}

/// The devices whose events come through a hook of their own. Windows removes
/// one hook at a time.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Device {
    Keyboard,
    Mouse,
}

/// No hook is on trial.
const NO_SLOT: usize = usize::MAX;

/// What comes through the hooks of one device. A device has one hook, in one of
/// two slots, and during a trial a new one in the other. All counters only grow,
/// and wrap around.
struct Feed {
    /// When a hook last saw an event, in system ticks. Every event counts,
    /// whether or not it is one Timelens counts.
    tick: AtomicU32,
    /// The slot of the hook on trial.
    trial_slot: AtomicUsize,
    /// Events that the hook in use saw.
    events: AtomicU32,
    /// Events that the hook on trial saw, and the one in use as well or not.
    shared: AtomicU32,
    alone: AtomicU32,
    /// Whether this trial has yet to see an event alone.
    none_alone: AtomicBool,
    /// Trials that did not begin, since the hook could not be installed.
    failed: AtomicU32,
}

impl Feed {
    const fn new() -> Self {
        Self {
            tick: AtomicU32::new(0),
            trial_slot: AtomicUsize::new(NO_SLOT),
            events: AtomicU32::new(0),
            shared: AtomicU32::new(0),
            alone: AtomicU32::new(0),
            none_alone: AtomicBool::new(true),
            failed: AtomicU32::new(0),
        }
    }

    fn read(&self) -> Seen {
        Seen {
            tick: self.tick.load(Ordering::Acquire),
            shared: self.shared.load(Ordering::Acquire),
            alone: self.alone.load(Ordering::Acquire),
            failed: self.failed.load(Ordering::Acquire),
        }
    }
}

impl Device {
    const ALL: [Self; 2] = [Self::Keyboard, Self::Mouse];

    fn feed(self) -> &'static Feed {
        static FEEDS: [Feed; 2] = [Feed::new(), Feed::new()];
        &FEEDS[self as usize]
    }

    fn install(self, slot: usize) -> Result<HHOOK, Error> {
        type Callback = unsafe extern "system" fn(i32, WPARAM, LPARAM) -> LRESULT;
        let (kind, callbacks): (_, [Callback; 2]) = match self {
            Self::Keyboard => (
                WH_KEYBOARD_LL,
                [keyboard_hook_callback::<0>, keyboard_hook_callback::<1>],
            ),
            Self::Mouse => (
                WH_MOUSE_LL,
                [mouse_hook_callback::<0>, mouse_hook_callback::<1>],
            ),
        };
        // SAFETY: The callback is a plain `extern "system"` function that lives for the whole program, and module 0 with thread 0 is what low-level hooks require.
        unsafe { SetWindowsHookExW(kind, Some(callbacks[slot]), None, 0) }
    }
}

fn tick_count() -> u32 {
    // SAFETY: Takes no arguments and only reads the system tick count.
    unsafe { GetTickCount() }
}

/// Whether system tick `a` is after `b`. Ticks wrap around every 49.7 days.
fn is_after(a: u32, b: u32) -> bool {
    a.wrapping_sub(b) as i32 > 0
}

fn later(a: u32, b: u32) -> u32 {
    if is_after(a, b) { a } else { b }
}

/// When Windows last got input in this session, in system ticks.
fn last_system_input() -> Option<u32> {
    let mut info = LASTINPUTINFO {
        cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // SAFETY: `info` is a live out value whose size field is set.
    unsafe { GetLastInputInfo(&mut info) }
        .as_bool()
        .then_some(info.dwTime)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HookVerdict {
    Undecided,
    /// Put a new hook beside the old one.
    Try,
    /// The old hook sees what the new one does, so the new one can go.
    OldWorks,
    /// Only the new hook sees anything, so it takes over.
    OldGone(MissedInput),
}

/// When a check happens, and when input last came by then.
#[derive(Clone, Copy)]
struct Clock {
    utc_ms: i64,
    tick: u32,
    /// When Windows last got input, and when a hook of either device saw any.
    system_tick: u32,
    seen_tick: u32,
}

/// [`Feed`], as one check read it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Seen {
    tick: u32,
    shared: u32,
    alone: u32,
    failed: u32,
}

/// An event reaches the hooks this soon, even past the slow hooks of others.
const ON_ITS_WAY_TICKS: u32 = 100;
/// Input that Windows got and no hook saw counts as missed at most this often, and
/// this many times before anything comes of it.
const MISSED_INTERVAL_TICKS: u32 = 1_000;
const MISSED_BEFORE_ACTING: u32 = 3;
/// So many events have to reach only the new hook before the old one is gone. The
/// hook of another program, installed in between, may keep one from the old hook.
const ALONE_BEFORE_GONE: u32 = 10;
/// Input also comes from where no hook sees it, such as touch, so trials that show
/// nothing wrong grow further apart.
const FIRST_REST_TICKS: u32 = 60_000;
const LAST_REST_TICKS: u32 = 10 * 60_000;
/// A hook that could not be installed is tried again sooner than that.
const FIRST_RETRY_TICKS: u32 = 1_000;
const LAST_RETRY_TICKS: u32 = 60_000;

/// Decides whether the hook of one device is gone.
///
/// Windows only says when it last got input, not from which device. Input that no
/// hook saw is therefore no more than a reason to try a new hook beside the old
/// one. The next events of the device decide: either both see one, or only the new
/// one sees any. Until then the trial goes on, however long the device rests.
#[derive(Default)]
struct HookWatch {
    /// When the hook last was known to have missed nothing. Input of the other
    /// device may hide what it misses after that.
    complete_at_utc_ms: Option<i64>,
    last_tick: u32,
    missed: u32,
    missed_tick: Option<u32>,
    trial: Option<Trial>,
    /// No new trial until this long after that tick.
    rest: Option<(u32, u32)>,
    /// Trials in a row that could not begin.
    failures: u32,
}

struct Trial {
    since_utc_ms: i64,
    seen: Seen,
}

impl HookWatch {
    /// Input went where hooks do not reach. What came of it so far stands.
    fn interrupted(&mut self) {
        self.missed = 0;
        self.missed_tick = None;
    }

    /// Whether the hook is to be replaced, and watched afresh, as observation goes
    /// on. A hook that seemed gone while no new one could be installed stays, and a
    /// trial beside it is due: only that can still tell what was missed.
    fn resume(&mut self) -> bool {
        if self.failures > 0 {
            self.rest = None;
            return false;
        }
        *self = Self::default();
        true
    }

    fn check(&mut self, clock: Clock, seen: Seen) -> HookVerdict {
        if let Some(verdict) = self.end_trial(clock, seen, ALONE_BEFORE_GONE) {
            return verdict;
        }
        self.look_for_missed(clock, seen);
        let resting = self
            .rest
            .is_some_and(|(since, length)| clock.tick.wrapping_sub(since) < length);
        if resting || self.missed < MISSED_BEFORE_ACTING && self.failures == 0 {
            return HookVerdict::Undecided;
        }
        // A trial still undecided starts over as well: its hook may be gone too.
        self.missed = 0;
        let length = match self.rest {
            Some((_, last)) if self.failures == 0 => last.saturating_mul(2).min(LAST_REST_TICKS),
            _ => FIRST_REST_TICKS,
        };
        self.rest = Some((clock.tick, length));
        self.trial = Some(Trial {
            since_utc_ms: clock.utc_ms,
            seen,
        });
        HookVerdict::Try
    }

    /// Goes by any event that only the new hook saw, since there may be no more.
    fn settle(&mut self, clock: Clock, seen: Seen) -> HookVerdict {
        self.end_trial(clock, seen, 1)
            .unwrap_or(HookVerdict::Undecided)
    }

    /// What the trial shows by now, if it is over: it takes `enough` events that
    /// only the new hook saw.
    fn end_trial(&mut self, clock: Clock, seen: Seen, enough: u32) -> Option<HookVerdict> {
        let trial = self.trial.as_ref()?;
        if seen.shared != trial.seen.shared {
            *self = Self {
                complete_at_utc_ms: Some(clock.utc_ms),
                last_tick: seen.tick,
                rest: self.rest.map(|(_, length)| (clock.tick, length)),
                ..Self::default()
            };
            return Some(HookVerdict::OldWorks);
        }
        if seen.alone.wrapping_sub(trial.seen.alone) >= enough {
            // The new hook missed nothing, so what was missed ends with its trial.
            let ended_at_utc_ms = trial.since_utc_ms;
            let started_at_utc_ms = self
                .complete_at_utc_ms
                .map_or(ended_at_utc_ms, |at| at.min(ended_at_utc_ms));
            *self = Self {
                complete_at_utc_ms: Some(clock.utc_ms),
                last_tick: seen.tick,
                ..Self::default()
            };
            return Some(HookVerdict::OldGone(MissedInput {
                started_at_utc_ms,
                ended_at_utc_ms,
            }));
        }
        if seen.failed != trial.seen.failed {
            self.trial = None;
            let wait = FIRST_RETRY_TICKS << self.failures.min(6);
            self.failures += 1;
            self.rest = Some((clock.tick, wait.min(LAST_RETRY_TICKS)));
        } else {
            self.failures = 0;
        }
        None
    }

    fn look_for_missed(&mut self, clock: Clock, seen: Seen) {
        let newest = !is_after(clock.system_tick, seen.tick);
        // What came before the first check says nothing about the hook.
        let first = self.complete_at_utc_ms.is_none();
        if first || newest || seen.tick != self.last_tick {
            // The hook works, or did when it saw that event.
            let since = if first || newest {
                0
            } else {
                clock.tick.wrapping_sub(seen.tick)
            };
            // Unless only the new one did, which says so of that one alone.
            let of_new_one = self
                .trial
                .as_ref()
                .is_some_and(|trial| seen.alone != trial.seen.alone);
            if !of_new_one {
                self.complete_at_utc_ms = Some(clock.utc_ms.saturating_sub(i64::from(since)));
            }
            self.last_tick = seen.tick;
            self.missed = 0;
            self.missed_tick = None;
        }
        if !is_after(clock.system_tick, clock.seen_tick)
            || clock.tick.wrapping_sub(clock.system_tick) < ON_ITS_WAY_TICKS
        {
            return;
        }
        match self.missed_tick {
            // Nor does input from before it, or from before an interruption.
            None => self.missed_tick = Some(clock.system_tick),
            Some(last) if clock.system_tick.wrapping_sub(last) < MISSED_INTERVAL_TICKS => {}
            Some(_) => {
                self.missed_tick = Some(clock.system_tick);
                self.missed += 1;
            }
        }
    }
}

impl Drop for InputMonitor {
    fn drop(&mut self) {
        // The thread's message queue exists before it reports ready, so the quit
        // message cannot be lost; the thread removes its hooks before it exits.
        // SAFETY: Posting to a thread id takes no pointers; if the hook thread has already exited the call just fails.
        if unsafe { PostThreadMessageW(self.hook_thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) }.is_ok()
            && let Some(thread) = self.hook_thread.take()
        {
            let _ = thread.join();
        }
    }
}

fn run_hook_thread(ready: &mpsc::SyncSender<Result<u32, Error>>) {
    let mut message = MSG::default();
    // Create this thread's message queue before anyone can post WM_QUIT to it.
    // SAFETY: `message` is a live out value; the peek only creates this thread's message queue.
    let _ = unsafe { PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE) };
    // The callbacks do next to nothing, but every input event waits for them, and
    // Windows removes hooks that keep it waiting. A busy device must not cause that.
    let raised =
        // SAFETY: The pseudo handle of the calling thread is always valid and needs no closing.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL) };
    if let Err(error) = raised {
        eprintln!("the input hook thread keeps its normal priority: {error}");
    }
    let installed = DeviceHook::install(Device::Keyboard)
        .and_then(|keyboard| Ok([keyboard, DeviceHook::install(Device::Mouse)?]));
    let mut hooks = match installed {
        Ok(hooks) => hooks,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    // SAFETY: Returns the calling thread's id; no pointers are involved.
    if ready.send(Ok(unsafe { GetCurrentThreadId() })).is_ok() {
        // Hook callbacks are delivered while this thread waits here. Low-level hooks
        // post no window messages, so there is nothing to dispatch.
        // SAFETY: `message` is a live out value for each call.
        while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {
            if !message.hwnd.is_invalid() {
                continue;
            }
            // No callback runs until the next wait, so none sees a change half made.
            match (message.message, hooks.get_mut(message.wParam.0)) {
                (REPLACE_HOOK, Some(hook)) => hook.replace(),
                (TRY_HOOK, Some(hook)) => hook.try_new(),
                (END_TRIAL, Some(hook)) => hook.end_trial(message.lParam.0 != 0),
                #[cfg(test)]
                (LOSE_HOOK, Some(hook)) => unhook(hook.in_use),
                _ => {}
            }
        }
    }
}

/// The hook of one device, and the new one beside it during a trial. Only the
/// thread that pumps for them holds them.
struct DeviceHook {
    device: Device,
    slot: usize,
    in_use: HHOOK,
    on_trial: Option<HHOOK>,
    /// The last installation failed, and the log says so.
    failing: bool,
}

impl DeviceHook {
    fn install(device: Device) -> Result<Self, Error> {
        device.feed().trial_slot.store(NO_SLOT, Ordering::Release);
        Ok(Self {
            device,
            slot: 0,
            in_use: device.install(0)?,
            on_trial: None,
            failing: false,
        })
    }

    /// Installs a hook into the free slot, ahead of every hook there is.
    fn install_beside(&mut self) -> Option<HHOOK> {
        match self.device.install(1 - self.slot) {
            Ok(hook) => {
                self.failing = false;
                Some(hook)
            }
            Err(error) => {
                if !std::mem::replace(&mut self.failing, true) {
                    eprintln!(
                        "a new input hook ({:?}) could not be installed; trying again without logging it each time: {error}",
                        self.device
                    );
                }
                None
            }
        }
    }

    /// Puts a new hook in place of the one in use, which stays if that fails.
    fn replace(&mut self) {
        self.end_trial(false);
        if let Some(new) = self.install_beside() {
            unhook(std::mem::replace(&mut self.in_use, new));
            self.slot = 1 - self.slot;
        }
    }

    fn try_new(&mut self) {
        self.end_trial(false);
        self.on_trial = self.install_beside();
        let feed = self.device.feed();
        if self.on_trial.is_some() {
            feed.none_alone.store(true, Ordering::Release);
            feed.trial_slot.store(1 - self.slot, Ordering::Release);
        } else {
            feed.failed.fetch_add(1, Ordering::AcqRel);
        }
    }

    fn end_trial(&mut self, keep_new: bool) {
        let Some(new) = self.on_trial.take() else {
            return;
        };
        self.device
            .feed()
            .trial_slot
            .store(NO_SLOT, Ordering::Release);
        if keep_new {
            unhook(std::mem::replace(&mut self.in_use, new));
            self.slot = 1 - self.slot;
        } else {
            unhook(new);
        }
    }
}

impl Drop for DeviceHook {
    fn drop(&mut self) {
        self.end_trial(false);
        unhook(self.in_use);
    }
}

fn unhook(hook: HHOOK) {
    // SAFETY: `hook` came from SetWindowsHookExW; the call fails for one that Windows has already removed.
    let _ = unsafe { UnhookWindowsHookEx(hook) };
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct SampleKey {
    minute_started_at_utc_ms: i64,
    window_id: u64,
    window_process_id: u32,
    owned: bool,
    kind: InputSampleKind,
}

#[derive(Clone, Copy)]
struct SampleContext {
    minute_started_at_utc_ms: i64,
    window_id: u64,
    window_process_id: u32,
    owned: bool,
}

#[derive(Default)]
struct HookState {
    pressed_scan_codes: HashSet<u16>,
    counts: HashMap<SampleKey, u32>,
    overflowed: bool,
}

impl HookState {
    fn reset(&mut self) {
        self.pressed_scan_codes.clear();
        self.counts.clear();
        self.overflowed = false;
    }

    fn record_keyboard(
        &mut self,
        raw_scan_code: u32,
        extended: bool,
        injected: bool,
        key_down: bool,
        keyboard_layout: u64,
        context: SampleContext,
    ) {
        if injected {
            return;
        }
        let scan_code = normalized_scan_code(raw_scan_code, extended);
        if key_down {
            if self.pressed_scan_codes.insert(scan_code) {
                self.increment(SampleKey {
                    minute_started_at_utc_ms: context.minute_started_at_utc_ms,
                    window_id: context.window_id,
                    window_process_id: context.window_process_id,
                    owned: context.owned,
                    kind: InputSampleKind::Keyboard {
                        scan_code,
                        keyboard_layout,
                    },
                });
            }
        } else {
            self.pressed_scan_codes.remove(&scan_code);
        }
    }

    fn record_mouse(&mut self, button: MouseButton, injected: bool, context: SampleContext) {
        if !injected {
            self.increment(SampleKey {
                minute_started_at_utc_ms: context.minute_started_at_utc_ms,
                window_id: context.window_id,
                window_process_id: context.window_process_id,
                owned: context.owned,
                kind: InputSampleKind::Mouse(button),
            });
        }
    }

    fn increment(&mut self, key: SampleKey) {
        if let Some(count) = self.counts.get_mut(&key) {
            *count = count.saturating_add(1);
            return;
        }
        if self.counts.len() >= MAX_DISTINCT_INPUT_SAMPLES {
            self.overflowed = true;
            return;
        }
        self.counts.insert(key, 1);
    }

    fn drain(&mut self, external_overflow: bool) -> InputDrain {
        if external_overflow {
            self.pressed_scan_codes.clear();
        }
        let samples = self
            .counts
            .drain()
            .map(|(key, count)| InputSample {
                minute_started_at_utc_ms: key.minute_started_at_utc_ms,
                window_id: key.window_id,
                window_process_id: key.window_process_id,
                owned: key.owned,
                kind: key.kind,
                count,
            })
            .collect();
        let overflowed = std::mem::take(&mut self.overflowed) || external_overflow;
        InputDrain {
            samples,
            overflowed,
        }
    }
}

fn hook_state() -> &'static Mutex<HookState> {
    static STATE: OnceLock<Mutex<HookState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(HookState::default()))
}

/// The most owners followed from the foreground window; owner chains are short.
const MAX_OWNER_DEPTH: usize = 16;

/// The window input is attributed to, its process, and whether the foreground
/// window is owned. Like focus, this follows the owner chain to its root, so a
/// modal dialog or password prompt counts toward the owning application and its
/// exclusions, and the window and process always come from the same window.
fn attribution_window(foreground: HWND) -> (HWND, u32, bool) {
    let mut window = foreground;
    for _ in 0..MAX_OWNER_DEPTH {
        // SAFETY: Window handles are passed by value; a stale handle only makes the call fail.
        match unsafe { GetWindow(window, GW_OWNER) } {
            Ok(owner) if !owner.is_invalid() && owner != window => window = owner,
            _ => break,
        }
    }
    let mut process_id = 0;
    // SAFETY: `window` may be stale, which the call reports as process 0; `process_id` is a live out value.
    unsafe { GetWindowThreadProcessId(window, Some(&mut process_id)) };
    (window, process_id, window != foreground)
}

fn hook_contention() -> &'static AtomicBool {
    static CONTENTION: AtomicBool = AtomicBool::new(false);
    &CONTENTION
}

/// Passes an event of `device` on to the next hook and counts it, once, whether
/// one hook of ours sees it or two.
fn pass_on(
    device: Device,
    slot: usize,
    (code, wparam, lparam): (i32, WPARAM, LPARAM),
    count: impl FnOnce(),
) -> LRESULT {
    // SAFETY: Passes the hook's own arguments on unchanged, as every hook callback must.
    let next = || unsafe { CallNextHookEx(None, code, wparam, lparam) };
    if code < 0 || lparam.0 == 0 {
        return next();
    }
    let feed = device.feed();
    if feed.trial_slot.load(Ordering::Acquire) != slot {
        feed.tick.store(tick_count(), Ordering::Release);
        feed.events.fetch_add(1, Ordering::AcqRel);
        count();
        return next();
    }
    // Windows calls the newest hook first, and the older ones run before this
    // returns. The one in use has therefore counted the event, unless it is gone or
    // a hook of another program, between the two, kept the event to itself.
    let before = feed.events.load(Ordering::Acquire);
    let result = next();
    if feed.events.load(Ordering::Acquire) != before {
        feed.shared.fetch_add(1, Ordering::AcqRel);
        return result;
    }
    feed.tick.store(tick_count(), Ordering::Release);
    if feed.none_alone.swap(false, Ordering::AcqRel)
        && device == Device::Keyboard
        && let Ok(mut state) = hook_state().try_lock()
    {
        // Keys let go since the old hook went away still look pressed.
        state.pressed_scan_codes.clear();
    }
    feed.alone.fetch_add(1, Ordering::AcqRel);
    count();
    result
}

unsafe extern "system" fn keyboard_hook_callback<const SLOT: usize>(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    pass_on(Device::Keyboard, SLOT, (code, wparam, lparam), || {
        let message = wparam.0 as u32;
        let key_down = message == WM_KEYDOWN || message == WM_SYSKEYDOWN;
        let key_up = message == WM_KEYUP || message == WM_SYSKEYUP;
        if key_down || key_up {
            // SAFETY: For WH_KEYBOARD_LL with a non-negative code, Windows passes a valid KBDLLHOOKSTRUCT in `lparam` for the duration of the callback (`pass_on` checks both).
            let event = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
            // SAFETY: Takes no arguments and only returns a window handle.
            let foreground = unsafe { GetForegroundWindow() };
            // SAFETY: `foreground` may be stale, which the call reports as thread 0.
            let thread_id = unsafe { GetWindowThreadProcessId(foreground, None) };
            // SAFETY: Takes a thread id by value; an unknown id returns the default layout.
            let layout = unsafe { GetKeyboardLayout(thread_id) };
            let (window, process_id, owned) = attribution_window(foreground);
            match hook_state().try_lock() {
                Ok(mut state) => state.record_keyboard(
                    event.scanCode,
                    event.flags.contains(LLKHF_EXTENDED),
                    event.flags.contains(LLKHF_INJECTED),
                    key_down,
                    layout.0 as usize as u64,
                    SampleContext {
                        minute_started_at_utc_ms: unix_minute_started_at_ms(),
                        window_id: window_id(window),
                        window_process_id: process_id,
                        owned,
                    },
                ),
                Err(_) => hook_contention().store(true, Ordering::Release),
            }
        }
    })
}

unsafe extern "system" fn mouse_hook_callback<const SLOT: usize>(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    pass_on(Device::Mouse, SLOT, (code, wparam, lparam), || {
        let button = match wparam.0 as u32 {
            WM_LBUTTONDOWN => Some(MouseButton::Left),
            WM_MBUTTONDOWN => Some(MouseButton::Middle),
            WM_RBUTTONDOWN => Some(MouseButton::Right),
            _ => None,
        };
        if let Some(button) = button {
            // SAFETY: For WH_MOUSE_LL with a non-negative code, Windows passes a valid MSLLHOOKSTRUCT in `lparam` for the duration of the callback (`pass_on` checks both).
            let event = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
            // SAFETY: Takes no arguments and only returns a window handle.
            let foreground = unsafe { GetForegroundWindow() };
            let (window, process_id, owned) = attribution_window(foreground);
            match hook_state().try_lock() {
                Ok(mut state) => state.record_mouse(
                    button,
                    event.flags & LLMHF_INJECTED != 0,
                    SampleContext {
                        minute_started_at_utc_ms: unix_minute_started_at_ms(),
                        window_id: window_id(window),
                        window_process_id: process_id,
                        owned,
                    },
                ),
                Err(_) => hook_contention().store(true, Ordering::Release),
            }
        }
    })
}

fn window_id(window: HWND) -> u64 {
    window.0 as usize as u64
}

fn normalized_scan_code(raw: u32, extended: bool) -> u16 {
    if raw == 0 || raw > 0xff {
        OTHER_SCAN_CODE
    } else {
        raw as u16 | if extended { 0x100 } else { 0 }
    }
}

fn unix_minute_started_at_ms() -> i64 {
    let utc_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64;
    utc_ms.div_euclid(60_000) * 60_000
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn counts_only_physical_up_to_down_transitions() {
        let mut state = HookState::default();
        let context = SampleContext {
            minute_started_at_utc_ms: 60_000,
            window_id: 10,
            window_process_id: 0,
            owned: false,
        };
        state.record_keyboard(0x1e, false, false, true, 20, context);
        state.record_keyboard(0x1e, false, false, true, 20, context);
        state.record_keyboard(0x30, false, true, true, 20, context);
        state.record_keyboard(0x1e, false, false, false, 20, context);
        state.record_keyboard(0x1e, false, false, true, 20, context);

        let drain = state.drain(false);
        assert!(!drain.overflowed);
        assert_eq!(drain.samples.len(), 1);
        assert_eq!(drain.samples[0].count, 2);
        assert_eq!(
            drain.samples[0].kind,
            InputSampleKind::Keyboard {
                scan_code: 0x1e,
                keyboard_layout: 20
            }
        );
    }

    #[test]
    fn mouse_counts_only_supported_non_injected_buttons() {
        let mut state = HookState::default();
        let context = SampleContext {
            minute_started_at_utc_ms: 60_000,
            window_id: 10,
            window_process_id: 0,
            owned: false,
        };
        state.record_mouse(MouseButton::Left, false, context);
        state.record_mouse(MouseButton::Left, false, context);
        state.record_mouse(MouseButton::Right, true, context);
        let drain = state.drain(false);
        assert_eq!(drain.samples.len(), 1);
        assert_eq!(drain.samples[0].count, 2);
        assert_eq!(
            drain.samples[0].kind,
            InputSampleKind::Mouse(MouseButton::Left)
        );
    }

    #[test]
    fn splits_counts_at_minute_boundaries_and_reports_external_overflow() {
        let mut state = HookState::default();
        let first_minute = SampleContext {
            minute_started_at_utc_ms: 60_000,
            window_id: 10,
            window_process_id: 0,
            owned: false,
        };
        let second_minute = SampleContext {
            minute_started_at_utc_ms: 120_000,
            window_id: 10,
            window_process_id: 0,
            owned: false,
        };
        state.record_keyboard(0x1e, false, false, true, 20, first_minute);
        state.record_keyboard(0x1e, false, false, false, 20, first_minute);
        state.record_keyboard(0x1e, false, false, true, 20, second_minute);
        let drain = state.drain(true);
        assert!(drain.overflowed);
        assert_eq!(drain.samples.len(), 2);
        assert_eq!(
            drain
                .samples
                .iter()
                .map(|sample| sample.minute_started_at_utc_ms)
                .collect::<HashSet<_>>(),
            HashSet::from([60_000, 120_000])
        );

        state.record_keyboard(0x1e, false, false, true, 20, second_minute);
        assert_eq!(state.drain(false).samples.len(), 1);
    }

    /// The watches of both devices, checked once a second. Every event reaches
    /// Windows half a second before a check.
    struct Watched {
        watches: [HookWatch; 2],
        second: i64,
        system_tick: u32,
        seen: [Seen; 2],
        /// Whether the hook in use is there, and the one on trial, if any.
        in_use: [bool; 2],
        on_trial: [Option<bool>; 2],
        installable: bool,
        /// How many events make up the input of a second.
        events: u32,
        verdicts: [HookVerdict; 2],
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Input {
        None,
        Of(Device),
        /// Input that no hook ever sees.
        Touch,
    }
    const KEY: Input = Input::Of(Device::Keyboard);
    const CLICK: Input = Input::Of(Device::Mouse);

    impl Watched {
        fn new() -> Self {
            let mut watched = Self {
                watches: Default::default(),
                second: 100,
                system_tick: 0,
                seen: Default::default(),
                in_use: [true; 2],
                on_trial: [None; 2],
                installable: true,
                events: ALONE_BEFORE_GONE,
                verdicts: [HookVerdict::Undecided; 2],
            };
            watched.next(KEY);
            watched.next(CLICK);
            watched
        }

        /// Does to the hooks what the hook thread does, and returns what was missed.
        fn next(&mut self, input: Input) -> Vec<(Device, MissedInput)> {
            self.second += 1;
            let tick = self.second as u32 * 1_000;
            if input != Input::None {
                self.system_tick = tick - 500;
            }
            if let Input::Of(device) = input {
                let index = device as usize;
                let seen = &mut self.seen[index];
                if self.in_use[index] || self.on_trial[index] == Some(true) {
                    seen.tick = tick - 500;
                }
                if self.on_trial[index] == Some(true) {
                    let both = self.in_use[index];
                    seen.shared += self.events * u32::from(both);
                    seen.alone += self.events * u32::from(!both);
                }
            }
            self.judge(HookWatch::check)
        }

        fn judge(
            &mut self,
            question: fn(&mut HookWatch, Clock, Seen) -> HookVerdict,
        ) -> Vec<(Device, MissedInput)> {
            let clock = Clock {
                utc_ms: self.second * 1_000,
                tick: self.second as u32 * 1_000,
                system_tick: self.system_tick,
                seen_tick: later(self.seen[0].tick, self.seen[1].tick),
            };
            let mut missed = Vec::new();
            for device in Device::ALL {
                let index = device as usize;
                let verdict = question(&mut self.watches[index], clock, self.seen[index]);
                self.verdicts[index] = verdict;
                match verdict {
                    HookVerdict::Undecided => {}
                    HookVerdict::Try if self.installable => self.on_trial[index] = Some(true),
                    HookVerdict::Try => {
                        self.on_trial[index] = None;
                        self.seen[index].failed += 1;
                    }
                    HookVerdict::OldWorks => {
                        assert!(self.in_use[index]);
                        self.on_trial[index] = None;
                    }
                    HookVerdict::OldGone(span) => {
                        self.in_use[index] = self.on_trial[index].take().unwrap();
                        missed.push((device, span));
                    }
                }
            }
            missed
        }

        /// Observation goes on after a break.
        fn resume(&mut self) -> Vec<(Device, MissedInput)> {
            let missed = self.judge(HookWatch::settle);
            for index in 0..2 {
                if self.watches[index].resume() {
                    self.in_use[index] |= self.installable;
                    self.on_trial[index] = None;
                }
            }
            missed
        }

        /// The same input every second, and in which of these seconds a hook of
        /// `device` was tried. Nothing may turn out missed.
        fn tries(&mut self, device: Device, input: Input, seconds: usize) -> Vec<usize> {
            (1..=seconds)
                .filter(|_| {
                    assert_eq!(self.next(input), []);
                    self.verdicts[device as usize] == HookVerdict::Try
                })
                .collect()
        }

        fn ms(&self) -> i64 {
            self.second * 1_000
        }
    }

    #[test]
    fn hooks_that_see_all_input_or_none_when_there_is_none_are_left_alone() {
        let mut watched = Watched::new();
        for second in 0..600 {
            let input = [KEY, CLICK, Input::None, Input::None][second % 4];
            assert_eq!(watched.next(input), []);
            assert_eq!(watched.verdicts, [HookVerdict::Undecided; 2]);
        }
    }

    #[test]
    fn an_event_on_its_way_to_the_hooks_is_not_missed() {
        let mut watch = HookWatch::default();
        for second in 1..100_u32 {
            // Windows got it just now, and a hook saw the one before.
            let clock = Clock {
                utc_ms: i64::from(second) * 1_000,
                tick: second * 1_000,
                system_tick: second * 1_000 - 20,
                seen_tick: second * 1_000 - 30,
            };
            assert_eq!(watch.check(clock, Seen::default()), HookVerdict::Undecided);
        }
        assert_eq!(watch.missed, 0);
    }

    #[test]
    fn a_hook_that_is_gone_is_replaced_and_the_missed_time_is_known() {
        for (device, input) in [(Device::Keyboard, KEY), (Device::Mouse, CLICK)] {
            let mut watched = Watched::new();
            watched.next(input);
            watched.next(Input::None);
            let complete = watched.ms();
            watched.in_use = [false; 2];
            assert_eq!(watched.tries(device, input, 4), [4]);
            let tried = watched.ms();
            // The new hook counts from here on, however late it first sees anything.
            watched.tries(device, Input::None, 300);
            let missed = MissedInput {
                started_at_utc_ms: complete,
                ended_at_utc_ms: tried,
            };
            assert_eq!(watched.next(input), [(device, missed)]);
            assert!(watched.tries(device, input, 100).is_empty());
        }
    }

    #[test]
    fn touch_between_keys_and_clicks_is_never_taken_for_a_lost_hook() {
        let mut watched = Watched::new();
        let mut tries = 0;
        for _ in 0..200 {
            tries += watched.tries(Device::Mouse, Input::Touch, 5).len();
            // Both hooks see the next event, so the old one works.
            assert_eq!(watched.next(CLICK), []);
            assert_eq!(watched.next(KEY), []);
            assert_eq!(watched.on_trial, [None; 2]);
        }
        // 1400 seconds: at 4, then a minute, two, four, eight later.
        assert_eq!(tries, 5);
        // Touch alone goes on the same way, up to every ten minutes.
        let mut watched = Watched::new();
        let tries = watched.tries(Device::Mouse, Input::Touch, 5_000);
        assert_eq!(tries[..4], [4, 64, 184, 424]);
        assert!(
            tries
                .windows(2)
                .skip(4)
                .all(|pair| pair[1] - pair[0] == 600)
        );
    }

    #[test]
    fn one_lost_hook_shows_although_the_other_device_is_in_use() {
        for (device, input, other) in [(Device::Keyboard, KEY, CLICK), (Device::Mouse, CLICK, KEY)]
        {
            let mut watched = Watched::new();
            watched.next(input);
            let complete = watched.ms();
            watched.next(other);
            watched.in_use[device as usize] = false;
            let mut missed = Vec::new();
            for second in 0..20 {
                missed.extend(watched.next(if second % 2 == 0 { input } else { other }));
            }
            // Only the lost one is replaced. The time counts from when it last had
            // seen everything, since the other device hides what came after.
            assert_eq!(watched.on_trial, [None; 2]);
            assert_eq!(missed.len(), 1);
            assert_eq!(missed[0].0, device);
            assert_eq!(missed[0].1.started_at_utc_ms, complete);
            assert_eq!(watched.in_use, [true; 2]);
        }
    }

    #[test]
    fn a_hook_that_cannot_be_installed_is_tried_again_soon_and_nothing_is_forgotten() {
        let mut watched = Watched::new();
        watched.next(KEY);
        watched.next(Input::None);
        let complete = watched.ms();
        watched.in_use = [false; 2];
        watched.installable = false;
        let tries = watched.tries(Device::Keyboard, KEY, 200);
        assert_eq!(tries[..6], [4, 6, 9, 14, 23, 40], "{tries:?}");
        assert!(tries.windows(2).all(|pair| pair[1] - pair[0] <= 61));
        // It does not take more missed input to try again.
        watched.installable = true;
        let again = watched.tries(Device::Keyboard, Input::None, 61);
        assert_eq!(again.len(), 1);
        let tried = watched.ms() - (61 - again[0] as i64) * 1_000;
        let missed = watched.next(KEY);
        assert_eq!(missed.len(), 1);
        assert_eq!(
            missed[0].1,
            MissedInput {
                started_at_utc_ms: complete,
                ended_at_utc_ms: tried,
            }
        );
    }

    #[test]
    fn a_trial_hook_that_is_lost_as_well_is_tried_again() {
        let mut watched = Watched::new();
        watched.in_use = [false; 2];
        watched.tries(Device::Keyboard, KEY, 4);
        watched.on_trial = [Some(false); 2];
        // The next trial begins after the rest, and its hook sees the next key.
        assert_eq!(watched.tries(Device::Keyboard, KEY, 60), [60]);
        assert_eq!(watched.next(KEY).len(), 1);
    }

    #[test]
    fn an_interruption_clears_what_was_missed_but_not_what_a_trial_shows() {
        let mut watched = Watched::new();
        watched.in_use = [false; 2];
        for _ in 0..20 {
            // Input on the secure desktop reaches no hook.
            assert!(watched.tries(Device::Keyboard, KEY, 3).is_empty());
            watched.watches.iter_mut().for_each(HookWatch::interrupted);
        }
        assert_eq!(watched.tries(Device::Keyboard, KEY, 4), [4]);
        watched.watches.iter_mut().for_each(HookWatch::interrupted);
        assert_eq!(watched.next(KEY).len(), 1);
    }

    #[test]
    fn one_event_that_another_program_keeps_is_no_proof() {
        let mut watched = Watched::new();
        watched.events = 1;
        watched.tries(Device::Keyboard, Input::Touch, 4);
        for _ in 1..ALONE_BEFORE_GONE {
            watched.in_use = [false; 2];
            assert_eq!(watched.next(KEY), []);
        }
        // The next one gets through to the old hook, which was there all along.
        watched.in_use = [true; 2];
        assert_eq!(watched.next(KEY), []);
        assert_eq!(watched.verdicts[0], HookVerdict::OldWorks);

        // Without that, one more would have settled it, as of before the first.
        let mut watched = Watched::new();
        watched.events = 1;
        watched.next(KEY);
        watched.next(Input::None);
        let started_at_utc_ms = watched.ms();
        watched.in_use = [false; 2];
        watched.tries(Device::Keyboard, KEY, 4);
        let ended_at_utc_ms = watched.ms();
        let mut missed = Vec::new();
        for event in 1..=ALONE_BEFORE_GONE {
            assert_eq!(missed, [], "{event}");
            missed = watched.next(KEY);
        }
        let span = MissedInput {
            started_at_utc_ms,
            ended_at_utc_ms,
        };
        assert_eq!(missed, [(Device::Keyboard, span)]);
    }

    #[test]
    fn a_break_settles_what_a_trial_shows_by_then() {
        let lost = || {
            let mut watched = Watched::new();
            watched.events = 1;
            watched.in_use = [false; 2];
            watched.tries(Device::Keyboard, KEY, 4);
            watched
        };
        // Nothing yet: the new hook has seen no event of its own.
        assert_eq!(lost().resume(), []);
        let mut watched = lost();
        assert_eq!(watched.next(KEY), []);
        assert_eq!(watched.resume().len(), 1);
        // It is said once, and the hooks from after the break are watched afresh.
        assert_eq!(watched.resume(), []);
        assert!(watched.tries(Device::Keyboard, KEY, 100).is_empty());
    }

    #[test]
    fn a_hook_that_could_not_be_replaced_before_a_break_is_not_forgotten() {
        let mut watched = Watched::new();
        watched.next(KEY);
        watched.next(Input::None);
        let complete = watched.ms();
        watched.in_use = [false; 2];
        watched.installable = false;
        assert!(watched.tries(Device::Keyboard, KEY, 100).len() > 3);
        assert_eq!(watched.resume(), []);
        assert_eq!(watched.resume(), []);
        // Tried again at once, not after what was left of the wait.
        watched.installable = true;
        assert_eq!(watched.tries(Device::Keyboard, Input::None, 1), [1]);
        let missed = watched.next(KEY);
        assert_eq!(missed.len(), 1);
        assert_eq!(missed[0].1.started_at_utc_ms, complete);
    }

    #[test]
    fn a_new_watch_claims_nothing_from_before_it_began() {
        // A key hours ago, sleep, a click on the way in, and then the first check.
        let mut watch = HookWatch::default();
        let key = Seen {
            tick: 1_000,
            ..Seen::default()
        };
        let clock = |tick| Clock {
            utc_ms: 1_000_000 + i64::from(tick),
            tick,
            system_tick: 9_000_000,
            seen_tick: 1_000,
        };
        for tick in (9_001_000..9_100_000).step_by(1_000) {
            assert_eq!(watch.check(clock(tick), key), HookVerdict::Undecided);
        }
        assert_eq!(watch.complete_at_utc_ms, Some(1_000_000 + 9_001_000));
        // A key and then a click, both since: the hook worked until that key.
        let key = Seen {
            tick: 9_100_300,
            ..Seen::default()
        };
        let clock = Clock {
            system_tick: 9_100_800,
            seen_tick: 9_100_800,
            ..clock(9_101_000)
        };
        assert_eq!(watch.check(clock, key), HookVerdict::Undecided);
        assert_eq!(watch.complete_at_utc_ms, Some(1_000_000 + 9_100_300));
        // Ticks that wrap around do not look like missed input.
        assert!(is_after(5, u32::MAX) && !is_after(u32::MAX, 5));
        assert_eq!(later(5, u32::MAX), 5);
    }

    /// Moves the pointer by nothing, which every mouse hook sees, until `done`.
    /// False where the desktop takes no input.
    fn nudge(done: impl Fn() -> bool) -> bool {
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT, SendInput,
        };
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dwFlags: MOUSEEVENTF_MOVE,
                    ..Default::default()
                },
            },
        };
        (0..20).any(|_| {
            // SAFETY: The slice holds one fully initialized input of the size given.
            unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
            thread::sleep(std::time::Duration::from_millis(10));
            done()
        })
    }

    #[test]
    fn a_new_hook_tells_whether_the_one_in_use_still_works() {
        let mut monitor = InputMonitor::new().unwrap();
        hook_state().lock().unwrap().pressed_scan_codes.insert(0x5b);
        assert_eq!(monitor.resume(1), []);
        assert!(hook_state().lock().unwrap().pressed_scan_codes.is_empty());
        assert_eq!(monitor.check_hooks(1), []);

        let feed = Device::Mouse.feed();
        let events = || feed.events.load(Ordering::Acquire);
        let before = events();
        if !nudge(|| events() != before) {
            // Past the test harness, which keeps the output of tests that pass.
            let _ = writeln!(
                std::io::stderr(),
                "SKIPPED a_new_hook_tells_whether_the_one_in_use_still_works: this desktop takes no simulated input"
            );
            return;
        }
        // Sent before the hook thread hears of it, input may still be on its way.
        let settle = || thread::sleep(std::time::Duration::from_millis(100));
        let tell = |message, keep_new| {
            monitor.tell_hook_thread(message, Device::Mouse as usize, keep_new);
            settle();
        };
        let moves = || {
            let (events, seen) = (events(), feed.read());
            nudge(|| false);
            settle();
            let now = feed.read();
            (
                feed.events.load(Ordering::Acquire) != events,
                now.shared != seen.shared,
                now.alone != seen.alone,
            )
        };
        // Twice over, so that each slot has been in use and on trial.
        for _ in 0..2 {
            // The hook in use sees what the new one does.
            tell(TRY_HOOK, false);
            assert_eq!(moves(), (true, true, false));
            // Once it is gone, only the new one does.
            tell(LOSE_HOOK, false);
            assert_eq!(moves(), (false, false, true));
            // The new one takes over.
            tell(END_TRIAL, true);
            assert_eq!(moves(), (true, false, false));
        }
        tell(TRY_HOOK, false);
        tell(END_TRIAL, false);
        assert_eq!(moves(), (true, false, false));
        // Hooks lost altogether come back after a break.
        tell(LOSE_HOOK, false);
        assert_eq!(moves(), (false, false, false));
        monitor.resume(1);
        settle();
        assert_eq!(moves(), (true, false, false));
    }
}
