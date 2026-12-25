use crate::{
    heavy_task,
    i18n::tr,
    snapshot_scale::{Shrinker, lay_over},
    storage_lock::lock_storage,
};
use std::{
    ffi::c_void,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    ptr::null_mut,
    sync::{Arc, Condvar, Mutex},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use image::{ExtendedColorType, ImageEncoder, RgbaImage};
use timelens_ipc::COLLECTOR_RESET_PAUSED_FILE;
use timelens_observer::{WindowObservation, WindowObserver};
use timelens_storage::{
    SnapshotDisplay, SnapshotMissingReason, SnapshotPolicy, SnapshotStoreRequest, SnapshotTrigger,
    Storage,
};
use windows::{
    Win32::{
        Foundation::{HANDLE, HMODULE, POINT, RECT},
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_UNKNOWN,
            Direct3D11::{
                D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
                D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
                D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
                ID3D11Texture2D,
            },
            Dxgi::Common::{
                DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_MODE_ROTATION,
                DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_ROTATE90,
                DXGI_MODE_ROTATION_ROTATE180, DXGI_MODE_ROTATION_ROTATE270,
            },
            Dxgi::{
                CreateDXGIFactory1, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
                DXGI_OUTPUT_DESC, IDXGIAdapter, IDXGIFactory1, IDXGIOutput, IDXGIOutput1,
                IDXGIOutput5, IDXGIOutputDuplication, IDXGIResource,
            },
            Gdi::{
                BI_RGB, BITMAP, BITMAPINFO, BitBlt, CAPTUREBLT, CreateCompatibleBitmap,
                CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject,
                GdiFlush, GetDC, GetObjectW, HBITMAP, HDC, HGDIOBJ, MONITOR_DEFAULTTONULL,
                MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint, ReleaseDC, SRCCOPY, SelectObject,
            },
        },
        Storage::FileSystem::GetDiskFreeSpaceExW,
        System::{
            RemoteDesktop::{
                WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK, WTSActive, WTSConnectState,
                WTSFreeMemory, WTSINFOEXW, WTSQuerySessionInformationW, WTSSessionInfoEx,
            },
            StationsAndDesktops::{
                CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS,
                DESKTOP_SWITCHDESKTOP, GetUserObjectInformationW, OpenInputDesktop, UOI_NAME,
            },
            WindowsProgramming::{QueryInterruptTimePrecise, QueryUnbiasedInterruptTimePrecise},
        },
        UI::WindowsAndMessaging::{
            CURSOR_SHOWING, CURSORINFO, DI_NORMAL, DrawIconEx, GetCursorInfo, GetCursorPos,
            GetIconInfo, GetSystemMetrics, HICON, ICONINFO, SM_REMOTESESSION,
        },
    },
    core::{Interface, PCWSTR, PWSTR},
};

const LOW_DISK_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_SNAPSHOT_DIMENSION: u32 = 1280;
/// How late a slot's image may still be taken and be that slot's own. Later it
/// would be a catch-up image, which a slot never gets.
const SLOT_GRACE: Duration = Duration::from_secs(5);
/// Missed slots that are recorded at most, the newest ones: over a month of one
/// a minute. Only a clock set years ahead goes past it.
const MISSED_SLOTS: i64 = 50_000;
/// How many of them are written while holding the storage lock once.
const MISSED_SLOTS_AT_ONCE: usize = 500;
static SCHEDULER_WAKE: SchedulerWake = SchedulerWake {
    revision: Mutex::new(0),
    changed: Condvar::new(),
};

struct SchedulerWake {
    revision: Mutex<u64>,
    changed: Condvar,
}

impl SchedulerWake {
    fn revision(&self) -> u64 {
        *self.revision.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wake(&self) {
        let mut revision = self.revision.lock().unwrap_or_else(|e| e.into_inner());
        *revision = revision.wrapping_add(1);
        self.changed.notify_all();
    }

    fn wait(&self, seen: u64, timeout: Option<Duration>) {
        let revision = self.revision.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(timeout) = timeout {
            let _ = self
                .changed
                .wait_timeout_while(revision, timeout, |r| *r == seen);
        } else {
            drop(self.changed.wait_while(revision, |r| *r == seen));
        }
    }
}

pub(crate) fn wake_scheduler() {
    SCHEDULER_WAKE.wake();
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CaptureSummary {
    pub stored: u32,
    pub missing: u32,
    pub encoded_bytes: u64,
    pub channel_range: Option<(u8, u8)>,
    /// The slot's start, and why a display went without an image.
    pub slot_utc_ms: i64,
    pub reason: Option<SnapshotMissingReason>,
}

struct CapturedFrame {
    webp: Vec<u8>,
    width: u32,
    height: u32,
    channel_low: u8,
    channel_high: u8,
}

struct OutputTarget {
    adapter: IDXGIAdapter,
    output: IDXGIOutput,
    desc: DXGI_OUTPUT_DESC,
}

impl OutputTarget {
    fn display(&self) -> SnapshotDisplay {
        display_from_desc(&self.desc)
    }
}

pub fn spawn_scheduler(storage: Arc<Mutex<Storage>>, data_directory: PathBuf) {
    thread::spawn(move || {
        let mut scheduler = Scheduler::new(storage, data_directory);
        let mut failures = 0_u32;
        loop {
            // Read the revision before loading settings so a change racing with
            // tick or the wait cannot leave the scheduler asleep on old settings.
            let seen = SCHEDULER_WAKE.revision();
            let timeout = match scheduler.tick() {
                Ok(()) => {
                    failures = 0;
                    scheduler.wait_duration(unix_time_ms())
                }
                Err(error) => {
                    failures = failures.saturating_add(1);
                    let backoff = failure_backoff(failures);
                    // A failure that keeps repeating is logged as it starts and
                    // then rarely, so it does not flush the log's real errors.
                    if failures == 1 || failures.is_power_of_two() {
                        eprintln!("snapshot scheduler failed ({failures} in a row): {error:#}");
                    }
                    Some(
                        scheduler
                            .wait_duration(unix_time_ms())
                            .map_or(backoff, |due| due.max(backoff)),
                    )
                }
            };
            SCHEDULER_WAKE.wait(seen, timeout);
        }
    });
}

pub fn capture_now(storage: &Arc<Mutex<Storage>>, data_directory: &Path) -> Result<CaptureSummary> {
    heavy_task::run(|| {
        let policy = lock_storage(storage)?.snapshots().policy()?;
        let mut observer = WindowObserver::new().context("failed to initialize window observer")?;
        capture_slot(
            storage,
            data_directory,
            &policy,
            unix_time_ms(),
            SnapshotTrigger::Manual,
            None,
            &mut observer,
        )
    })
}

/// The pixels of a preview, which unlike an image may cross threads.
pub(crate) fn decode_preview_pixels(
    webp: Vec<u8>,
    width: u32,
    height: u32,
) -> Result<slint::SharedPixelBuffer<slint::Rgba8Pixel>> {
    let rgba = image::load_from_memory(&webp)?.into_rgba8();
    drop(webp);
    if rgba.dimensions() != (width, height) {
        bail!(tr!("解密图片尺寸与元数据不一致"));
    }
    Ok(
        slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
            rgba.as_raw(),
            width,
            height,
        ),
    )
}

/// Grid thumbnails are small enough that a screenful costs a few MiB.
const THUMBNAIL_WIDTH: u32 = 240;
const THUMBNAIL_HEIGHT: u32 = 135;

pub(crate) fn decode_thumbnail(webp: &[u8]) -> Result<slint::SharedPixelBuffer<slint::Rgb8Pixel>> {
    let thumbnail = image::load_from_memory(webp)?
        .thumbnail(THUMBNAIL_WIDTH, THUMBNAIL_HEIGHT)
        .into_rgb8();
    Ok(slint::SharedPixelBuffer::clone_from_slice(
        thumbnail.as_raw(),
        thumbnail.width(),
        thumbnail.height(),
    ))
}

/// How far clocks may drift apart, or the wall clock be corrected, without
/// meaning anything.
const CLOCK_SLACK_MS: i64 = 5_000;
/// How long after waking a clock put forward is taken for the hardware clock
/// being put right, in time awake.
const JUST_WOKE_MS: i64 = 5 * 60_000;

/// The clocks at one moment, in milliseconds. Between two moments they tell
/// sleep and a changed wall clock apart, which the wall clock alone cannot.
///
/// They tell whether the computer slept, not reliably for how long: on waking
/// Windows takes that from the hardware clock and moves the wall clock and the
/// interrupt time on by the same amount, so a wrong hardware clock moves both.
/// Both ways are mended once the clock is put right: if it was ahead,
/// `Scheduler::take_back_sleep` takes back what never came, and if it was
/// behind, `Scheduler::skip_to` records what is missing. Not covered is a
/// hardware clock so far behind that no sleep shows at all, or one put right
/// later than `JUST_WOKE_MS`.
#[derive(Clone, Copy, Debug)]
struct Clocks {
    wall_utc_ms: i64,
    /// Goes on in sleep, and no change of the wall clock moves it.
    interrupt_ms: i64,
    /// Stands still in sleep.
    awake_ms: i64,
}

impl Clocks {
    fn now() -> Self {
        // SAFETY: Neither takes an argument; they return the interrupt times.
        let (interrupt, awake) = unsafe {
            (
                QueryInterruptTimePrecise(),
                QueryUnbiasedInterruptTimePrecise(),
            )
        };
        Self {
            wall_utc_ms: unix_time_ms(),
            interrupt_ms: (interrupt / 10_000) as i64,
            awake_ms: (awake / 10_000) as i64,
        }
    }

    fn slept_since(&self, before: &Self) -> bool {
        (self.interrupt_ms - before.interrupt_ms) - (self.awake_ms - before.awake_ms)
            > CLOCK_SLACK_MS
    }

    fn put_back_since(&self, before: &Self) -> bool {
        (self.interrupt_ms - before.interrupt_ms)
            .saturating_sub(self.wall_utc_ms.saturating_sub(before.wall_utc_ms))
            > CLOCK_SLACK_MS
    }

    /// What the wall clock would say had it not been put forward since.
    fn wall_by(&self, before: &Self) -> i64 {
        let passed = before
            .wall_utc_ms
            .saturating_add(self.interrupt_ms - before.interrupt_ms);
        if self.wall_utc_ms.saturating_sub(passed) > CLOCK_SLACK_MS {
            passed
        } else {
            self.wall_utc_ms
        }
    }
}

struct Scheduler {
    storage: Arc<Mutex<Storage>>,
    data_directory: PathBuf,
    observer: Option<WindowObserver>,
    schedule_key: Option<(i64, u32, bool)>,
    next_slot_utc_ms: i64,
    last: Clocks,
    /// The latest sleep with omissions recorded: when it began, and its last slot.
    slept: Option<(i64, i64)>,
    skipping: Option<Skipping>,
    /// `SLOT_GRACE`, shorter in tests.
    grace: Duration,
}

impl Scheduler {
    fn wait_duration(&self, now: i64) -> Option<Duration> {
        deadline_delay(self.schedule_key.map(|_| self.next_slot_utc_ms), now)
    }
    fn new(storage: Arc<Mutex<Storage>>, data_directory: PathBuf) -> Self {
        Self {
            storage,
            data_directory,
            observer: None,
            schedule_key: None,
            next_slot_utc_ms: 0,
            last: Clocks::now(),
            slept: None,
            skipping: None,
            grace: SLOT_GRACE,
        }
    }

    fn tick(&mut self) -> Result<()> {
        self.tick_by(Clocks::now)
    }

    fn tick_by(&mut self, mut clocks: impl FnMut() -> Clocks) -> Result<()> {
        // A long task may hold the storage for minutes. What went by until now
        // may have been sleep; that wait is not.
        let asked = clocks();
        let policy = lock_storage(&self.storage)?.snapshots().policy()?;
        self.tick_at(&policy, asked, clocks())
    }

    /// One look at the schedule: `asked` before waiting for the storage, `now`
    /// once it was there.
    fn tick_at(&mut self, policy: &SnapshotPolicy, asked: Clocks, now: Clocks) -> Result<()> {
        let last = std::mem::replace(&mut self.last, now);
        if asked.slept_since(&last) || now.slept_since(&asked) {
            self.skipping = Some(Skipping::JustWoke {
                slept_from_utc_ms: last.wall_utc_ms,
                woke_awake_ms: asked.awake_ms,
            });
        } else if now.put_back_since(&last) {
            self.skipping
                .take_if(|skipping| matches!(skipping, Skipping::JustWoke { .. }));
        }
        self.take_back_sleep(now.wall_utc_ms)?;
        if !policy.enabled {
            self.schedule_key = None;
            return Ok(());
        }

        let key = schedule_key(policy);
        let interval_ms = i64::from(policy.interval_minutes) * 60_000;
        let anew = next_boundary(policy.cycle_started_utc_ms, interval_ms, now.wall_utc_ms);
        // A slot further off than one interval was planned by a clock that has
        // since been set back.
        if self.schedule_key != Some(key)
            || self.next_slot_utc_ms > now.wall_utc_ms.saturating_add(interval_ms)
        {
            self.schedule_key = Some(key);
            self.next_slot_utc_ms = anew;
            return Ok(());
        }
        // Only slots whose time went by are due. Those a clock put forward
        // skipped never came, and may yet, once it is put right; `skip_to`
        // knows the exceptions.
        let reached = now.wall_by(&last);
        let put_forward = reached != now.wall_utc_ms;
        if reached < self.next_slot_utc_ms {
            return if put_forward {
                self.skip_to(anew, policy, &last, &now)
            } else {
                Ok(())
            };
        }

        let latest_due = self.next_slot_utc_ms.saturating_add(
            reached
                .saturating_sub(self.next_slot_utc_ms)
                .div_euclid(interval_ms)
                .saturating_mul(interval_ms),
        );
        let slept = Slept {
            from_utc_ms: last.wall_utc_ms,
            until_utc_ms: asked.wall_by(&last),
            before: asked.slept_since(&last),
            after: now.slept_since(&asked),
        };
        // Whatever happens to these slots, the schedule moves on: retrying the
        // same slot would capture the screen again every second.
        let outcome = self.run_due_slots(policy, latest_due, &slept, now.wall_utc_ms);
        self.next_slot_utc_ms = latest_due.saturating_add(interval_ms);
        if put_forward {
            outcome.and(self.skip_to(anew, policy, &last, &now))
        } else {
            outcome
        }
    }

    /// Goes on from the slot `next` after the clock was put forward. What it
    /// skipped is recorded only where the computer is known to have slept.
    /// It happened between the looks `last` and `now`, which can be a whole
    /// interval apart.
    fn skip_to(
        &mut self,
        next: i64,
        policy: &SnapshotPolicy,
        last: &Clocks,
        now: &Clocks,
    ) -> Result<()> {
        let first = std::mem::replace(&mut self.next_slot_utc_ms, next);
        let (after, until) = match self.skipping {
            Some(Skipping::JustWoke {
                slept_from_utc_ms,
                woke_awake_ms,
            }) if last.awake_ms - woke_awake_ms <= JUST_WOKE_MS => (
                slept_from_utc_ms,
                // By the clock now put right, awake since then.
                now.wall_utc_ms - (now.awake_ms - woke_awake_ms),
            ),
            Some(Skipping::TakenBack {
                after_utc_ms,
                until_utc_ms,
            }) => (after_utc_ms, until_utc_ms),
            _ => return Ok(()),
        };
        let mut skipped = missed_slots(
            first,
            next.min(until.saturating_add(1)),
            i64::from(policy.interval_minutes) * 60_000,
        );
        skipped.retain(|slot| *slot > after);
        let Some(last) = skipped.last() else {
            return Ok(());
        };
        if lock_storage(&self.storage)?.is_quarantined() {
            return Ok(());
        }
        // Should this clock be the wrong one, they can be taken back again.
        self.slept = Some((after, *last));
        self.record_missed_slots(
            &skipped,
            policy.capture_all_displays,
            SnapshotMissingReason::Sleep,
        )
    }

    /// Takes back omissions of the latest sleep whose time has not come after
    /// all: the clock was wrong on waking and has since been put right. A clock
    /// set to before that sleep began is itself wrong and takes nothing back.
    fn take_back_sleep(&mut self, now: i64) -> Result<()> {
        let Some((from, last)) = self.slept else {
            return Ok(());
        };
        if now < from || last <= now {
            return Ok(());
        }
        {
            let storage = lock_storage(&self.storage)?;
            if storage.is_quarantined() {
                return Ok(());
            }
            storage.snapshots().forget_sleep_omissions(now, last)?;
        }
        // Only now, so that a failure is tried again.
        self.slept = None;
        self.skipping = Some(Skipping::TakenBack {
            after_utc_ms: now,
            until_utc_ms: last,
        });
        // Those slots are still to come, so plan anew.
        self.schedule_key = None;
        Ok(())
    }

    /// Records the slots whose time has passed and captures (or records) the
    /// latest one.
    fn run_due_slots(
        &mut self,
        policy: &SnapshotPolicy,
        latest_due: i64,
        stretch: &Slept,
        now: i64,
    ) -> Result<()> {
        let interval_ms = i64::from(policy.interval_minutes) * 60_000;
        // A quarantined dataset takes no writes, so a capture could only be
        // thrown away; it would spend a full-screen capture and encode for nothing.
        if lock_storage(&self.storage)?.is_quarantined() {
            return Ok(());
        }
        let not_after = latest_due.saturating_add(self.grace.as_millis() as i64);
        let late = now > not_after;
        let missed = missed_slots(
            self.next_slot_utc_ms,
            if late {
                latest_due.saturating_add(interval_ms)
            } else {
                latest_due
            },
            interval_ms,
        );
        // Slots are in order, so those of either stretch are too.
        let (before, after) =
            missed.split_at(missed.partition_point(|slot| *slot <= stretch.until_utc_ms));
        for (slots, slept) in [(before, stretch.before), (after, stretch.after)] {
            let reason = if slept {
                SnapshotMissingReason::Sleep
            } else {
                SnapshotMissingReason::CaptureFailed
            };
            self.record_missed_slots(slots, policy.capture_all_displays, reason)?;
            if reason == SnapshotMissingReason::Sleep
                && let Some(last) = slots.last()
            {
                self.slept = Some((stretch.from_utc_ms, *last));
            }
        }
        if late {
            return Ok(());
        }
        // Another heavy task gets a moment to end, as most do.
        let patience = Duration::from_millis(not_after.saturating_sub(now).max(0) as u64);
        let captured = heavy_task::TURN
            .take_within(patience)
            .map(|_turn| self.capture_due(policy, latest_due, not_after));
        match captured {
            Some(Ok(())) => return Ok(()),
            Some(Err(error)) => eprintln!("scheduled snapshot slot failed: {error:#}"),
            None => eprintln!("scheduled snapshot slot skipped while another heavy task ran"),
        }
        record_session_missing(
            &self.storage,
            latest_due,
            SnapshotTrigger::Scheduled,
            SnapshotMissingReason::CaptureFailed,
        )?;
        Ok(())
    }

    /// Captures the slot that is due, in the turn taken for it.
    fn capture_due(
        &mut self,
        planned: &SnapshotPolicy,
        slot_utc_ms: i64,
        not_after: i64,
    ) -> Result<()> {
        // Turned off, planned anew or replaced with the dataset while waiting:
        // the slot is no longer one of the schedule's.
        let policy = lock_storage(&self.storage)?.snapshots().policy()?;
        if !policy.enabled || schedule_key(&policy) != schedule_key(planned) {
            return Ok(());
        }
        if self.observer.is_none() {
            self.observer =
                Some(WindowObserver::new().context("failed to initialize window observer")?);
        }
        let observer = self.observer.as_mut().expect("observer is initialized");
        capture_slot(
            &self.storage,
            &self.data_directory,
            &policy,
            slot_utc_ms,
            SnapshotTrigger::Scheduled,
            Some(not_after),
            observer,
        )?;
        Ok(())
    }

    /// Records slots that went by without an image. The displays are those there
    /// now.
    fn record_missed_slots(
        &self,
        slots: &[i64],
        all_displays: bool,
        reason: SnapshotMissingReason,
    ) -> Result<()> {
        if slots.is_empty() {
            return Ok(());
        }
        let targets = if all_displays {
            enumerate_outputs().unwrap_or_default()
        } else {
            Vec::new()
        };
        let displays = if targets.is_empty() {
            vec![SnapshotDisplay::session()]
        } else {
            targets.iter().map(OutputTarget::display).collect()
        };
        for slots in slots.chunks(MISSED_SLOTS_AT_ONCE) {
            lock_storage(&self.storage)?
                .snapshots()
                .record_missing_slots(slots, &displays, SnapshotTrigger::Scheduled, reason)?;
        }
        Ok(())
    }
}

/// Why slots skipped by a clock put forward may have been slept through.
#[derive(Clone, Copy)]
enum Skipping {
    /// The hardware clock may have been behind on waking, and with it all that
    /// tells how long the sleep was.
    JustWoke {
        slept_from_utc_ms: i64,
        woke_awake_ms: i64,
    },
    /// The omissions of a sleep, up to and including the last, were taken back
    /// when the clock was put back. It may have been right before.
    TakenBack {
        after_utc_ms: i64,
        until_utc_ms: i64,
    },
}

/// Whether the computer slept before the storage was asked for, and while
/// waiting for it.
struct Slept {
    from_utc_ms: i64,
    until_utc_ms: i64,
    before: bool,
    after: bool,
}

/// What the slots are planned by; another key plans them anew.
fn schedule_key(policy: &SnapshotPolicy) -> (i64, u32, bool) {
    (
        policy.cycle_started_utc_ms,
        policy.interval_minutes,
        policy.capture_all_displays,
    )
}

/// The slots from `first` up to `end`, one an interval, however old: cleaning up
/// takes images away but keeps what says that one is missing.
fn missed_slots(first: i64, end: i64, interval_ms: i64) -> Vec<i64> {
    let mut first = first;
    let count = end
        .saturating_sub(first)
        .max(0)
        .saturating_add(interval_ms - 1)
        .div_euclid(interval_ms);
    if count > MISSED_SLOTS {
        eprintln!("snapshot slots before the newest {MISSED_SLOTS} missed ones are not recorded");
        first = first.saturating_add((count - MISSED_SLOTS).saturating_mul(interval_ms));
    }
    (first..end)
        .step_by(usize::try_from(interval_ms).unwrap_or(usize::MAX))
        .collect()
}

/// How long the scheduler waits after `failures` failed ticks in a row: one
/// second, doubling up to five minutes.
fn failure_backoff(failures: u32) -> Duration {
    Duration::from_secs(1u64 << failures.saturating_sub(1).min(9)).min(Duration::from_secs(300))
}

fn deadline_delay(next_slot: Option<i64>, now: i64) -> Option<Duration> {
    next_slot.map(|deadline| Duration::from_millis(deadline.saturating_sub(now).max(0) as u64))
}

fn capture_slot(
    storage: &Arc<Mutex<Storage>>,
    _data_directory: &Path,
    policy: &SnapshotPolicy,
    slot_utc_ms: i64,
    trigger: SnapshotTrigger,
    not_after: Option<i64>,
    observer: &mut WindowObserver,
) -> Result<CaptureSummary> {
    let (data_directory, control_directory, paused) = {
        let s = lock_storage(storage)?;
        (
            s.data_directory().to_path_buf(),
            s.control_directory().to_path_buf(),
            s.collection().policy()?.paused,
        )
    };
    if control_directory.join(COLLECTOR_RESET_PAUSED_FILE).exists()
        || control_directory
            .join(timelens_ipc::COLLECTOR_RESET_REQUEST_FILE)
            .exists()
        || paused
    {
        return record_session_missing(
            storage,
            slot_utc_ms,
            trigger,
            SnapshotMissingReason::GlobalPause,
        );
    }
    if let Some(reason) = session_missing_reason() {
        return record_session_missing(storage, slot_utc_ms, trigger, reason);
    }
    if free_disk_bytes(&data_directory).is_some_and(|bytes| bytes < LOW_DISK_BYTES) {
        return record_session_missing(
            storage,
            slot_utc_ms,
            trigger,
            SnapshotMissingReason::LowDisk,
        );
    }

    let observations = observer
        .reconcile()
        .context("failed to reconcile windows for snapshot")?;
    if !observations.iter().any(|window| window.displayed) {
        return record_session_missing(
            storage,
            slot_utc_ms,
            trigger,
            SnapshotMissingReason::DesktopIdle,
        );
    }

    let outputs = enumerate_outputs().context("failed to enumerate desktop outputs")?;
    let targets = select_targets(outputs, &observations, policy.capture_all_displays);
    if targets.is_empty() {
        return record_session_missing(
            storage,
            slot_utc_ms,
            trigger,
            SnapshotMissingReason::CaptureFailed,
        );
    }
    let exclusions = lock_storage(storage)?.snapshots().exclusions()?;
    let captured_at = unix_time_ms().max(slot_utc_ms);
    // Waiting for the turn or the storage took too long: an image now would no
    // longer be the slot's own.
    if not_after.is_some_and(|limit| captured_at > limit) {
        return record_session_missing(
            storage,
            slot_utc_ms,
            trigger,
            SnapshotMissingReason::CaptureFailed,
        );
    }
    let mut summary = CaptureSummary {
        slot_utc_ms,
        ..CaptureSummary::default()
    };

    for target in targets {
        let display = target.display();
        // Checked before and again after each display's capture, which can take
        // seconds per display: an excluded window that appears meanwhile drops the frame.
        let excluded_before = display_has_excluded_window(
            &target.desc.DesktopCoordinates,
            &observer
                .excluded_window_rects(&exclusions)
                .context("failed to check snapshot exclusions")?,
        );
        let captured = if excluded_before {
            None
        } else {
            // Checked again as soon as the pixels are in, before the slow encode,
            // so a window that came and went meanwhile still drops the frame.
            let grabbed = grab_output(&target);
            let excluded_after = display_has_excluded_window(
                &target.desc.DesktopCoordinates,
                &observer
                    .excluded_window_rects(&exclusions)
                    .context("failed to check snapshot exclusions")?,
            );
            (!excluded_after).then(|| grabbed.and_then(encode_output))
        };
        let Some(captured) = captured else {
            record_missing(
                storage,
                slot_utc_ms,
                trigger,
                std::slice::from_ref(&display),
                SnapshotMissingReason::PrivacyExclusion,
            )?;
            summary.missing += 1;
            summary
                .reason
                .get_or_insert(SnapshotMissingReason::PrivacyExclusion);
            continue;
        };
        match captured {
            Ok(frame) => {
                let request = SnapshotStoreRequest {
                    slot_started_utc_ms: slot_utc_ms,
                    captured_at_utc_ms: captured_at,
                    display,
                    pixel_width: frame.width,
                    pixel_height: frame.height,
                    trigger,
                    webp: frame.webp,
                };
                summary.encoded_bytes = summary
                    .encoded_bytes
                    .saturating_add(request.webp.len() as u64);
                summary.channel_range = Some(
                    summary
                        .channel_range
                        .map_or((frame.channel_low, frame.channel_high), |(low, high)| {
                            (low.min(frame.channel_low), high.max(frame.channel_high))
                        }),
                );
                lock_storage(storage)?.snapshots().store(&request)?;
                summary.stored += 1;
            }
            Err(error) => {
                eprintln!("snapshot capture failed for {}: {error:#}", display.key);
                record_missing(
                    storage,
                    slot_utc_ms,
                    trigger,
                    std::slice::from_ref(&display),
                    SnapshotMissingReason::CaptureFailed,
                )?;
                summary.missing += 1;
                summary
                    .reason
                    .get_or_insert(SnapshotMissingReason::CaptureFailed);
            }
        }
    }
    lock_storage(storage)?
        .maintenance()
        .apply_retention(unix_time_ms())?;
    if let Some((low, high)) = summary.channel_range {
        eprintln!(
            "snapshot stored: {} bytes, channels {low}–{high}",
            summary.encoded_bytes
        );
    }
    Ok(summary)
}

fn record_session_missing(
    storage: &Arc<Mutex<Storage>>,
    slot_utc_ms: i64,
    trigger: SnapshotTrigger,
    reason: SnapshotMissingReason,
) -> Result<CaptureSummary> {
    record_missing(
        storage,
        slot_utc_ms,
        trigger,
        &[SnapshotDisplay::session()],
        reason,
    )?;
    Ok(CaptureSummary {
        stored: 0,
        missing: 1,
        slot_utc_ms,
        reason: Some(reason),
        ..CaptureSummary::default()
    })
}

fn record_missing(
    storage: &Arc<Mutex<Storage>>,
    slot_utc_ms: i64,
    trigger: SnapshotTrigger,
    displays: &[SnapshotDisplay],
    reason: SnapshotMissingReason,
) -> Result<u32> {
    let storage = lock_storage(storage)?;
    let mut inserted = 0;
    for display in displays {
        if storage
            .snapshots()
            .record_missing(slot_utc_ms, display, trigger, reason)?
            .is_some()
        {
            inserted += 1;
        }
    }
    Ok(inserted)
}

fn enumerate_outputs() -> Result<Vec<OutputTarget>> {
    // SAFETY: Creating a DXGI factory takes no arguments; the result is a reference-counted interface.
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }?;
    let mut targets = Vec::new();
    for adapter_index in 0.. {
        // SAFETY: `factory` is a live DXGI factory; an out-of-range index returns an error that ends the loop.
        let Ok(adapter1) = (unsafe { factory.EnumAdapters1(adapter_index) }) else {
            break;
        };
        let adapter: IDXGIAdapter = adapter1.cast()?;
        for output_index in 0.. {
            // SAFETY: `adapter` is a live DXGI adapter; an out-of-range index returns an error that ends the loop.
            let Ok(output) = (unsafe { adapter.EnumOutputs(output_index) }) else {
                break;
            };
            // SAFETY: `output` is a live DXGI output.
            let desc = unsafe { output.GetDesc() }?;
            if desc.AttachedToDesktop.as_bool() {
                targets.push(OutputTarget {
                    adapter: adapter.clone(),
                    output,
                    desc,
                });
            }
        }
    }
    targets.sort_by_key(|target| {
        (
            target.desc.DesktopCoordinates.left,
            target.desc.DesktopCoordinates.top,
            target.display().key,
        )
    });
    Ok(targets)
}

fn select_targets(
    outputs: Vec<OutputTarget>,
    observations: &[WindowObservation],
    capture_all: bool,
) -> Vec<OutputTarget> {
    if capture_all || outputs.len() <= 1 {
        return outputs;
    }
    let focused_rect = observations
        .iter()
        .find(|window| window.focused)
        .and_then(window_rect);
    let display_rects = outputs
        .iter()
        .map(|output| output.desc.DesktopCoordinates)
        .collect::<Vec<_>>();
    // SAFETY: Takes a point by value and always returns a monitor.
    let primary_monitor = unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) };
    let primary_index = outputs
        .iter()
        .position(|output| output.desc.Monitor == primary_monitor);
    let selected_index = select_display_index(
        &display_rects,
        focused_rect.as_ref(),
        cursor_position(),
        primary_index,
    );
    selected_index
        .and_then(|index| outputs.into_iter().nth(index))
        .into_iter()
        .collect()
}

/// Whether any excluded window, switchable or not, overlaps the display.
fn display_has_excluded_window(display_rect: &RECT, excluded: &[RECT]) -> bool {
    excluded
        .iter()
        .any(|rect| intersection_area(rect, display_rect) > 0)
}

/// Where the window is drawn, without the invisible resize borders, so a
/// maximized window counts toward its own display only.
fn window_rect(window: &WindowObservation) -> Option<RECT> {
    let rect = timelens_observer::visible_frame(windows::Win32::Foundation::HWND(
        window.window_id as *mut c_void,
    ))?;
    (rect.right > rect.left && rect.bottom > rect.top).then_some(rect)
}

fn cursor_position() -> Option<POINT> {
    let mut point = POINT::default();
    // SAFETY: `point` is a live out value.
    unsafe { GetCursorPos(&mut point) }.ok()?;
    // SAFETY: Takes a point by value; no pointers are involved.
    let monitor = unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONULL) };
    (!monitor.is_invalid()).then_some(point)
}

fn select_display_index(
    displays: &[RECT],
    focused: Option<&RECT>,
    cursor: Option<POINT>,
    primary_index: Option<usize>,
) -> Option<usize> {
    if let Some(focused) = focused {
        let mut selected = None;
        let mut largest_area = 0_i64;
        for (index, display) in displays.iter().enumerate() {
            let area = intersection_area(focused, display);
            if area > largest_area {
                selected = Some(index);
                largest_area = area;
            }
        }
        if selected.is_some() {
            return selected;
        }
    }
    if let Some(cursor) = cursor
        && let Some(index) = displays.iter().position(|display| {
            cursor.x >= display.left
                && cursor.x < display.right
                && cursor.y >= display.top
                && cursor.y < display.bottom
        })
    {
        return Some(index);
    }
    primary_index
        .filter(|index| *index < displays.len())
        .or_else(|| (!displays.is_empty()).then_some(0))
}

/// The display's image, bounded in size, with the pointer drawn in.
fn grab_output(target: &OutputTarget) -> Result<RgbaImage> {
    let desktop = &target.desc.DesktopCoordinates;
    let mut image = match duplicate_frame(target)? {
        Some(image) => image,
        // A still desktop may present nothing after the pointer-only first frame;
        // copy the same area through GDI instead.
        None => copy_screen_area(desktop)?,
    };
    // An image without the pointer is still the slot's image.
    if let Err(error) = overlay_cursor(&mut image, desktop) {
        eprintln!("snapshot taken without the pointer: {error:#}");
    }
    Ok(image)
}

/// The image encoded for storage.
fn encode_output(image: RgbaImage) -> Result<CapturedFrame> {
    let (width, height) = image.dimensions();
    let (channel_low, channel_high) = image
        .as_raw()
        .chunks_exact(4)
        .flat_map(|pixel| pixel[..3].iter().copied())
        .fold((u8::MAX, u8::MIN), |(low, high), channel| {
            (low.min(channel), high.max(channel))
        });
    let mut webp = Vec::new();
    image::codecs::webp::WebPEncoder::new_lossless(&mut webp).write_image(
        image.as_raw(),
        width,
        height,
        ExtendedColorType::Rgba8,
    )?;
    Ok(CapturedFrame {
        webp,
        width,
        height,
        channel_low,
        channel_high,
    })
}

/// The output's image through desktop duplication, bounded and turned the way it
/// is seen, or `None` when no
/// frame presenting the desktop arrives in time.
fn duplicate_frame(target: &OutputTarget) -> Result<Option<RgbaImage>> {
    let (device, context) = create_device(&target.adapter)?;
    let duplication = duplicate_output(&target.output, &device)?;
    let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
    let mut resource: Option<IDXGIResource> = None;
    let deadline = Instant::now() + Duration::from_millis(1_500);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }
        let wait = remaining.as_millis().min(500) as u32;
        // SAFETY: `duplication` is live on this thread, and both out values are live locals.
        match unsafe { duplication.AcquireNextFrame(wait, &mut frame_info, &mut resource) } {
            // The first frame after duplicating often carries only the pointer and
            // a black texture; wait for one that presented the desktop.
            Ok(()) if frame_info.LastPresentTime == 0 => {
                resource = None;
                // SAFETY: A frame was acquired just above, so it is released exactly once here.
                unsafe { duplication.ReleaseFrame() }?;
            }
            Ok(()) => break,
            Err(error) if error.code() == DXGI_ERROR_WAIT_TIMEOUT => continue,
            Err(error) => return Err(error.into()),
        }
    }
    let result = (|| {
        let texture: ID3D11Texture2D = resource
            .take()
            .context("desktop duplication returned no texture")?
            .cast()?;
        let mut source_desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `texture` is a live D3D11 texture and `source_desc` is a live out value.
        unsafe { texture.GetDesc(&mut source_desc) };
        let mut staging_desc = source_desc;
        staging_desc.Usage = D3D11_USAGE_STAGING;
        staging_desc.BindFlags = 0;
        staging_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        staging_desc.MiscFlags = 0;
        let mut staging = None;
        // SAFETY: `device` is live, `staging_desc` outlives the call and `staging` is a live out value.
        unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut staging)) }?;
        let staging = staging.context("failed to create desktop staging texture")?;
        // SAFETY: Both textures are live and were created with the same size and format.
        unsafe { context.CopyResource(&staging, &texture) };
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: `staging` is a CPU-readable staging texture created above, and `mapped` is a live out value.
        unsafe { context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }?;
        let image = shrink_mapped(&source_desc, &mapped);
        // SAFETY: `staging` was mapped above and is unmapped once, after the copy that read it.
        unsafe { context.Unmap(&staging, 0) };
        Ok(rotate_image(image?, target.desc.Rotation))
    })();
    // SAFETY: The frame acquired above is released once, after its texture is no longer used.
    let released = unsafe { duplication.ReleaseFrame() };
    result.and_then(|image| released.map(|_| Some(image)).map_err(Into::into))
}

/// Copy a desktop area, given in physical pixels, through GDI, bounded in size.
fn copy_screen_area(rect: &RECT) -> Result<RgbaImage> {
    let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
    if width <= 0 || height <= 0 {
        bail!("display has no area to copy");
    }
    // SAFETY: A null window asks for the whole-screen DC, which is released below.
    let screen = unsafe { GetDC(None) };
    if screen.is_invalid() {
        bail!("failed to open the screen for copying");
    }
    // SAFETY: `screen` is a live DC; the new DC is deleted below.
    let memory = unsafe { CreateCompatibleDC(Some(screen)) };
    // SAFETY: `screen` is a live DC; the new bitmap is deleted below.
    let bitmap = unsafe { CreateCompatibleBitmap(screen, width, height) };
    let result = (|| {
        if memory.is_invalid() || bitmap.is_invalid() {
            bail!("failed to create a screen copy");
        }
        // SAFETY: `memory` and `bitmap` are live; the previous object is selected back below.
        let old = unsafe { SelectObject(memory, HGDIOBJ(bitmap.0)) };
        // Copied in one go, so what moves meanwhile is not torn; only reading
        // it out goes in bands.
        // SAFETY: Both DCs are live, and the copied rectangle is the bitmap's own size.
        let copied = unsafe {
            BitBlt(
                memory,
                0,
                0,
                width,
                height,
                Some(screen),
                rect.left,
                rect.top,
                SRCCOPY | CAPTUREBLT,
            )
        };
        let image = copied
            .map_err(anyhow::Error::from)
            .and_then(|()| shrink_dc(memory, width, height));
        // SAFETY: Puts back the object that the earlier SelectObject returned.
        unsafe { SelectObject(memory, old) };
        image
    })();
    // SAFETY: Each GDI object created above is released once here, whether or not the copy succeeded.
    unsafe {
        let _ = DeleteObject(HGDIOBJ(bitmap.0));
        let _ = DeleteDC(memory);
        ReleaseDC(None, screen);
    }
    result
}

/// Rows of a screen copy read at once.
const ROWS_AT_ONCE: i32 = 64;

/// The top-left `width` by `height` pixels of a DC, bounded in size.
fn shrink_dc(source: HDC, width: i32, height: i32) -> Result<RgbaImage> {
    let band = Dib::new(width, height.min(ROWS_AT_ONCE))?;
    let mut shrinker = Shrinker::new(width as u32, height as u32, MAX_SNAPSHOT_DIMENSION);
    let mut rgb = Vec::with_capacity(width as usize * 3);
    for top in (0..height).step_by(ROWS_AT_ONCE as usize) {
        let rows = ROWS_AT_ONCE.min(height - top);
        // SAFETY: Both DCs are live for the call, and the band has room for `rows` rows of `width`.
        unsafe { BitBlt(band.dc, 0, 0, width, rows, Some(source), 0, top, SRCCOPY) }?;
        for row in band
            .pixels()
            .chunks_exact(width as usize * 4)
            .take(rows as usize)
        {
            rgb.clear();
            rgb.extend(
                row.chunks_exact(4)
                    .flat_map(|pixel| [pixel[2], pixel[1], pixel[0]]),
            );
            shrinker.push(&rgb);
        }
    }
    shrinker.finish()
}

/// A bitmap of 32-bit BGR rows from the top, in memory both GDI and this
/// process reach, with a DC to draw on it.
struct Dib {
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    bytes: usize,
}

impl Dib {
    fn new(width: i32, height: i32) -> Result<Self> {
        let mut info = BITMAPINFO::default();
        info.bmiHeader.biSize = std::mem::size_of_val(&info.bmiHeader) as u32;
        info.bmiHeader.biWidth = width;
        info.bmiHeader.biHeight = -height;
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = BI_RGB.0;
        // SAFETY: A null DC asks for one compatible with the screen; it is deleted on drop or on the error path below.
        let dc = unsafe { CreateCompatibleDC(None) };
        if dc.is_invalid() {
            bail!("failed to create a drawing context");
        }
        let mut bits = null_mut();
        // SAFETY: `info` outlives the call and `bits` is a live out pointer; the DIB memory belongs to the bitmap, which is deleted on drop.
        let created = unsafe { CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0) };
        let bitmap = match created {
            Ok(bitmap) => bitmap,
            Err(error) => {
                // SAFETY: `dc` was created above and is deleted once on this error path.
                let _ = unsafe { DeleteDC(dc) };
                return Err(error.into());
            }
        };
        Ok(Self {
            dc,
            bitmap,
            // SAFETY: `dc` and `bitmap` are live; the previous object is selected back on drop.
            old: unsafe { SelectObject(dc, HGDIOBJ(bitmap.0)) },
            bits: bits.cast(),
            bytes: width as usize * height as usize * 4,
        })
    }

    /// Makes every pixel the same grey.
    fn fill(&mut self, grey: u8) {
        // SAFETY: Takes no arguments; it only makes GDI finish drawing it may have batched.
        let _ = unsafe { GdiFlush() };
        // SAFETY: CreateDIBSection gave `bits`, which the bitmap owns until this is dropped: at 32 bits a pixel, `bytes` bytes without padding. `&mut self` keeps every slice over them away.
        unsafe { std::ptr::write_bytes(self.bits, grey, self.bytes) };
    }

    /// What has been drawn so far.
    fn pixels(&self) -> &[u8] {
        // SAFETY: Takes no arguments; it only makes GDI finish drawing it may have batched, so the memory holds it before it is read.
        let _ = unsafe { GdiFlush() };
        // SAFETY: The `bytes` bytes the bitmap owns until this is dropped; GDI has finished writing them, and callers draw again only once they are done with the slice.
        unsafe { std::slice::from_raw_parts(self.bits, self.bytes) }
    }
}

impl Drop for Dib {
    fn drop(&mut self) {
        // SAFETY: Restores the DC's original object, then deletes the bitmap and DC once.
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
            let _ = DeleteDC(self.dc);
        }
    }
}

fn create_device(adapter: &IDXGIAdapter) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut device = None;
    let mut context = None;
    // SAFETY: `adapter` is live and the out values are live locals; the feature levels slice outlives the call.
    unsafe {
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    }?;
    Ok((
        device.context("D3D11 did not return a device")?,
        context.context("D3D11 did not return a context")?,
    ))
}

fn duplicate_output(output: &IDXGIOutput, device: &ID3D11Device) -> Result<IDXGIOutputDuplication> {
    if let Ok(output5) = output.cast::<IDXGIOutput5>() {
        let formats = [DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_B8G8R8A8_UNORM];
        // SAFETY: `output5` and `device` are live, and `formats` outlives the call.
        if let Ok(duplication) = unsafe { output5.DuplicateOutput1(device, 0, &formats) } {
            return Ok(duplication);
        }
    }
    let output1: IDXGIOutput1 = output.cast()?;
    // SAFETY: `output1` and `device` are live.
    unsafe { output1.DuplicateOutput(device) }.map_err(Into::into)
}

/// The mapped desktop, bounded in size, read row by row.
fn shrink_mapped(
    desc: &D3D11_TEXTURE2D_DESC,
    mapped: &D3D11_MAPPED_SUBRESOURCE,
) -> Result<RgbaImage> {
    let bytes_per_pixel = if desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM {
        4
    } else if desc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT {
        8
    } else {
        bail!("unsupported desktop duplication format {}", desc.Format.0);
    };
    let row_bytes = desc.Width as usize * bytes_per_pixel;
    if mapped.pData.is_null() || (mapped.RowPitch as usize) < row_bytes {
        bail!("desktop duplication returned an invalid mapped surface");
    }
    let mut shrinker = Shrinker::new(desc.Width, desc.Height, MAX_SNAPSHOT_DIMENSION);
    let mut rgb = Vec::with_capacity(desc.Width as usize * 3);
    for y in 0..desc.Height as usize {
        // SAFETY: `pData` is non-null and each mapped row holds at least `row_bytes` (both checked above); rows `0..Height` lie inside the mapped subresource, which stays mapped until the caller unmaps it.
        let row = unsafe {
            std::slice::from_raw_parts(
                (mapped.pData as *const u8).add(y * mapped.RowPitch as usize),
                row_bytes,
            )
        };
        rgb.clear();
        if bytes_per_pixel == 4 {
            rgb.extend(
                row.chunks_exact(4)
                    .flat_map(|pixel| [pixel[2], pixel[1], pixel[0]]),
            );
        } else {
            rgb.extend(row.chunks_exact(8).flat_map(|pixel| {
                [0, 2, 4].map(|at| {
                    tone_map_scrgb(half_to_f32(u16::from_le_bytes([pixel[at], pixel[at + 1]])))
                })
            }));
        }
        shrinker.push(&rgb);
    }
    shrinker.finish()
}

fn rotate_image(image: RgbaImage, rotation: DXGI_MODE_ROTATION) -> RgbaImage {
    if rotation == DXGI_MODE_ROTATION_ROTATE90 {
        image::imageops::rotate90(&image)
    } else if rotation == DXGI_MODE_ROTATION_ROTATE180 {
        image::imageops::rotate180(&image)
    } else if rotation == DXGI_MODE_ROTATION_ROTATE270 {
        image::imageops::rotate270(&image)
    } else {
        debug_assert!(rotation == DXGI_MODE_ROTATION_IDENTITY || rotation == DXGI_MODE_ROTATION(0));
        image
    }
}

/// Draws the pointer where it is, as large as the image shows the desktop.
fn overlay_cursor(image: &mut RgbaImage, desktop: &RECT) -> Result<()> {
    let mut cursor = CURSORINFO {
        cbSize: std::mem::size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `cursor.cbSize` is set and `cursor` is a live out value.
    unsafe { GetCursorInfo(&mut cursor) }?;
    let at = cursor.ptScreenPos;
    if cursor.flags != CURSOR_SHOWING
        || !(desktop.left..desktop.right).contains(&at.x)
        || !(desktop.top..desktop.bottom).contains(&at.y)
    {
        return Ok(());
    }
    let drawn = draw_cursor(cursor.hCursor.into())?;
    let scale = f64::from(image.width()) / f64::from(desktop.right - desktop.left);
    let scaled = |length: i32| f64::from(length) * scale;
    let size = |length: u32| (f64::from(length) * scale).round().max(1.0) as u32;
    let (width, height) = drawn.on_black.dimensions();
    let shrink = |image: &RgbaImage| -> Result<RgbaImage> {
        let mut shrinker = Shrinker::to(width, height, size(width), size(height));
        let mut rgb = Vec::with_capacity(width as usize * 3);
        for row in image.rows() {
            rgb.clear();
            rgb.extend(row.flat_map(|pixel| [pixel[0], pixel[1], pixel[2]]));
            shrinker.push(&rgb);
        }
        shrinker.finish()
    };
    lay_over(
        image,
        &shrink(&drawn.on_black)?,
        &shrink(&drawn.on_white)?,
        scaled(at.x - desktop.left - drawn.hotspot.x).round() as i64,
        scaled(at.y - desktop.top - drawn.hotspot.y).round() as i64,
    );
    Ok(())
}

/// A pointer drawn on black and on white, which together tell how it covers any
/// background, and the point in it that points.
struct DrawnCursor {
    on_black: RgbaImage,
    on_white: RgbaImage,
    hotspot: POINT,
}

/// Pointers are far smaller; a larger answer is not one.
const MAX_CURSOR_SIDE: i32 = 1024;

fn draw_cursor(cursor: HICON) -> Result<DrawnCursor> {
    let mut icon = ICONINFO::default();
    // SAFETY: The cursor handle is passed by value and `icon` is a live out value whose bitmaps are deleted below.
    unsafe { GetIconInfo(cursor, &mut icon) }?;
    let mut shape = BITMAP::default();
    // A pointer without colours has its two masks in one bitmap, one above the other.
    let colored = !icon.hbmColor.is_invalid();
    let bitmap = if colored { icon.hbmColor } else { icon.hbmMask };
    // SAFETY: `bitmap` is live until it is deleted below, and the pointer and size describe the same live BITMAP.
    let described = unsafe {
        GetObjectW(
            HGDIOBJ(bitmap.0),
            std::mem::size_of::<BITMAP>() as i32,
            Some((&raw mut shape).cast()),
        )
    };
    for bitmap in [icon.hbmMask, icon.hbmColor] {
        if !bitmap.is_invalid() {
            // SAFETY: GetIconInfo created the bitmap for the caller, which deletes it once.
            let _ = unsafe { DeleteObject(HGDIOBJ(bitmap.0)) };
        }
    }
    let width = shape.bmWidth;
    let height = if colored {
        shape.bmHeight
    } else {
        shape.bmHeight / 2
    };
    let sides = 1..=MAX_CURSOR_SIDE;
    if described == 0 || !sides.contains(&width) || !sides.contains(&height) {
        bail!("the pointer has no usable size ({width}x{height})");
    }
    Ok(DrawnCursor {
        on_black: draw_icon_on(cursor, width, height, 0)?,
        on_white: draw_icon_on(cursor, width, height, 255)?,
        hotspot: POINT {
            x: icon.xHotspot as i32,
            y: icon.yHotspot as i32,
        },
    })
}

/// The icon drawn at its own size on a background of one grey.
fn draw_icon_on(icon: HICON, width: i32, height: i32, background: u8) -> Result<RgbaImage> {
    let mut canvas = Dib::new(width, height)?;
    canvas.fill(background);
    // SAFETY: `canvas` holds a live DC, and the icon handle is passed by value.
    unsafe { DrawIconEx(canvas.dc, 0, 0, icon, width, height, 0, None, DI_NORMAL) }?;
    let pixels = canvas
        .pixels()
        .chunks_exact(4)
        .flat_map(|pixel| [pixel[2], pixel[1], pixel[0], 255])
        .collect();
    RgbaImage::from_raw(width as u32, height as u32, pixels)
        .context("the drawn pointer has inconsistent dimensions")
}

fn session_missing_reason() -> Option<SnapshotMissingReason> {
    classify_session_state(
        session_is_disconnected(),
        session_is_locked(),
        // SAFETY: Takes a metric index by value; no pointers are involved.
        unsafe { GetSystemMetrics(SM_REMOTESESSION) } != 0,
        input_desktop_name().as_deref(),
    )
}

fn classify_session_state(
    disconnected: Option<bool>,
    locked: Option<bool>,
    remote: bool,
    input_desktop_name: Option<&str>,
) -> Option<SnapshotMissingReason> {
    if disconnected == Some(true) {
        Some(SnapshotMissingReason::SessionDisconnected)
    } else if locked == Some(true) {
        Some(SnapshotMissingReason::Locked)
    } else if remote {
        Some(SnapshotMissingReason::RemoteSession)
    } else if !input_desktop_name.is_some_and(|name| name.eq_ignore_ascii_case("Default")) {
        Some(SnapshotMissingReason::SecureDesktop)
    } else {
        None
    }
}

fn session_is_disconnected() -> Option<bool> {
    let bytes = query_wts(WTSConnectState)?;
    if bytes.len() < std::mem::size_of::<i32>() {
        return None;
    }
    let state = i32::from_ne_bytes(bytes[..4].try_into().ok()?);
    Some(state != WTSActive.0)
}

fn session_is_locked() -> Option<bool> {
    let bytes = query_wts(WTSSessionInfoEx)?;
    if bytes.len() < std::mem::size_of::<WTSINFOEXW>() {
        return None;
    }
    // SAFETY: `bytes` holds at least one WTSINFOEXW (checked above); the read is unaligned because a Vec<u8> promises no alignment.
    let info = unsafe { std::ptr::read_unaligned(bytes.as_ptr().cast::<WTSINFOEXW>()) };
    if info.Level != 1 {
        return None;
    }
    // SAFETY: `Level` is 1, which WTS defines as meaning the level-1 member of the union is the one filled in.
    let level = unsafe { info.Data.WTSInfoExLevel1 };
    Some(level.SessionFlags == WTS_SESSIONSTATE_LOCK as i32)
}

fn query_wts(class: windows::Win32::System::RemoteDesktop::WTS_INFO_CLASS) -> Option<Vec<u8>> {
    let mut buffer = PWSTR::null();
    let mut bytes = 0_u32;
    // SAFETY: The query uses the current server and session; both out values are live locals, and the buffer is freed below.
    unsafe {
        WTSQuerySessionInformationW(None, WTS_CURRENT_SESSION, class, &mut buffer, &mut bytes)
    }
    .ok()?;
    if buffer.is_null() || bytes == 0 {
        return None;
    }
    // SAFETY: WTS returned `bytes` bytes at the non-null `buffer`, which stay valid until the free below.
    let result =
        unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), bytes as usize) }
            .to_vec();
    // SAFETY: `buffer` was allocated by WTS, is freed once and not used again.
    unsafe { WTSFreeMemory(buffer.as_ptr().cast()) };
    Some(result)
}

fn input_desktop_name() -> Option<String> {
    let access = DESKTOP_ACCESS_FLAGS(DESKTOP_READOBJECTS.0 | DESKTOP_SWITCHDESKTOP.0);
    // SAFETY: Takes only flags; the desktop handle is closed below.
    let desktop = unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, access) }.ok()?;
    let mut required = 0_u32;
    // SAFETY: A null buffer of size 0 asks only for the required size, written into the live `required`.
    let _ = unsafe {
        GetUserObjectInformationW(HANDLE(desktop.0), UOI_NAME, None, 0, Some(&mut required))
    };
    let mut buffer = vec![0_u16; (required as usize / 2).max(1)];
    // SAFETY: `buffer` holds at least `required` bytes, and the size passed is its byte length.
    let result = unsafe {
        GetUserObjectInformationW(
            HANDLE(desktop.0),
            UOI_NAME,
            Some(buffer.as_mut_ptr().cast()),
            buffer.len() as u32 * 2,
            Some(&mut required),
        )
    };
    // SAFETY: `desktop` was opened above and is closed once.
    unsafe { CloseDesktop(desktop) }.ok()?;
    result.ok()?;
    let length = buffer
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(buffer.len());
    Some(String::from_utf16_lossy(&buffer[..length]))
}

fn free_disk_bytes(directory: &Path) -> Option<u64> {
    let wide = directory
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let mut available = 0_u64;
    // SAFETY: `wide` is a NUL-terminated path that outlives the call, and the out values are live locals.
    unsafe {
        GetDiskFreeSpaceExW(
            PCWSTR::from_raw(wide.as_ptr()),
            Some(&mut available),
            None,
            None,
        )
    }
    .ok()?;
    Some(available)
}

fn display_from_desc(desc: &DXGI_OUTPUT_DESC) -> SnapshotDisplay {
    let name_length = desc
        .DeviceName
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(desc.DeviceName.len());
    let rect = desc.DesktopCoordinates;
    SnapshotDisplay {
        key: String::from_utf16_lossy(&desc.DeviceName[..name_length]),
        x: rect.left,
        y: rect.top,
        width: rect.right.saturating_sub(rect.left) as u32,
        height: rect.bottom.saturating_sub(rect.top) as u32,
        orientation_degrees: rotation_degrees(desc.Rotation),
    }
}

fn rotation_degrees(rotation: DXGI_MODE_ROTATION) -> u16 {
    if rotation == DXGI_MODE_ROTATION_ROTATE90 {
        90
    } else if rotation == DXGI_MODE_ROTATION_ROTATE180 {
        180
    } else if rotation == DXGI_MODE_ROTATION_ROTATE270 {
        270
    } else {
        0
    }
}

fn intersection_area(first: &RECT, second: &RECT) -> i64 {
    let width = first.right.min(second.right) - first.left.max(second.left);
    let height = first.bottom.min(second.bottom) - first.top.max(second.top);
    if width <= 0 || height <= 0 {
        0
    } else {
        i64::from(width) * i64::from(height)
    }
}

/// The first slot after `now`. A cycle that starts later, as after the clock was
/// set back, is counted backwards from its start.
fn next_boundary(cycle_started_utc_ms: i64, interval_ms: i64, now_utc_ms: i64) -> i64 {
    cycle_started_utc_ms.saturating_add(
        now_utc_ms
            .saturating_sub(cycle_started_utc_ms)
            .div_euclid(interval_ms)
            .saturating_add(1)
            .saturating_mul(interval_ms),
    )
}

fn half_to_f32(bits: u16) -> f32 {
    let sign = u32::from(bits & 0x8000) << 16;
    let exponent = (bits >> 10) & 0x1f;
    let mantissa = u32::from(bits & 0x03ff);
    let value = match exponent {
        0 if mantissa == 0 => sign,
        0 => {
            let mut mantissa = mantissa;
            let mut exponent = 113_u32;
            while mantissa & 0x0400 == 0 {
                mantissa <<= 1;
                exponent -= 1;
            }
            sign | (exponent << 23) | ((mantissa & 0x03ff) << 13)
        }
        31 => sign | 0x7f80_0000 | (mantissa << 13),
        _ => sign | ((u32::from(exponent) + 112) << 23) | (mantissa << 13),
    };
    f32::from_bits(value)
}

fn tone_map_scrgb(value: f32) -> u8 {
    if !value.is_finite() || value <= 0.0 {
        return 0;
    }
    let mapped = value / (1.0 + value);
    let srgb = if mapped <= 0.003_130_8 {
        mapped * 12.92
    } else {
        1.055 * mapped.powf(1.0 / 2.4) - 0.055
    };
    (srgb.clamp(0.0, 1.0) * 255.0).round() as u8
}

fn unix_time_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::{
        Foundation::COLORREF,
        Graphics::Gdi::SetPixelV,
        UI::WindowsAndMessaging::{IDC_ARROW, LoadCursorW},
    };

    #[test]
    fn a_mapped_desktop_is_read_in_both_formats_without_its_row_padding() {
        for format in [DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT] {
            let stride = if format == DXGI_FORMAT_B8G8R8A8_UNORM {
                4
            } else {
                8
            };
            let row_pitch = 3 * stride + 8;
            let mut source = vec![0xEE_u8; row_pitch * 2];
            for (y, row) in source.chunks_exact_mut(row_pitch).enumerate() {
                for (x, pixel) in row.chunks_exact_mut(stride).take(3).enumerate() {
                    if stride == 4 {
                        pixel.copy_from_slice(&[x as u8 * 40, y as u8 * 70, 200, 23]);
                    } else {
                        for (channel, value) in
                            [0_u16, 0x3800, 0x3c00, 0x3c00].into_iter().enumerate()
                        {
                            pixel[channel * 2..channel * 2 + 2]
                                .copy_from_slice(&value.to_le_bytes());
                        }
                    }
                }
            }
            let desc = D3D11_TEXTURE2D_DESC {
                Width: 3,
                Height: 2,
                Format: format,
                ..Default::default()
            };
            let mapped = D3D11_MAPPED_SUBRESOURCE {
                pData: source.as_mut_ptr().cast(),
                RowPitch: row_pitch as u32,
                ..Default::default()
            };
            let expected = RgbaImage::from_fn(3, 2, |x, y| {
                image::Rgba(if stride == 4 {
                    [200, y as u8 * 70, x as u8 * 40, 255]
                } else {
                    [0, tone_map_scrgb(0.5), tone_map_scrgb(1.0), 255]
                })
            });
            let image = shrink_mapped(&desc, &mapped).unwrap();
            assert_eq!(image, expected);
            assert_eq!(
                rotate_image(image.clone(), DXGI_MODE_ROTATION_IDENTITY),
                expected
            );
            // Where the top left corner goes, turning clockwise.
            for (rotation, size, corner) in [
                (DXGI_MODE_ROTATION_ROTATE90, (2, 3), (1, 0)),
                (DXGI_MODE_ROTATION_ROTATE180, (3, 2), (2, 1)),
                (DXGI_MODE_ROTATION_ROTATE270, (2, 3), (0, 2)),
            ] {
                let mut marked = image.clone();
                marked.put_pixel(0, 0, image::Rgba([1, 2, 3, 255]));
                let turned = rotate_image(marked, rotation);
                assert_eq!(turned.dimensions(), size);
                assert_eq!(turned.get_pixel(corner.0, corner.1).0, [1, 2, 3, 255]);
            }
            let short = D3D11_MAPPED_SUBRESOURCE {
                RowPitch: 3 * stride as u32 - 1,
                ..mapped
            };
            assert!(shrink_mapped(&desc, &short).is_err());
        }
    }

    #[test]
    fn a_screen_copy_is_read_whole_and_the_right_way_up() {
        // Taller than two bands, the last one short.
        let (width, height) = (5, 2 * ROWS_AT_ONCE + 3);
        let source = Dib::new(width, height).unwrap();
        for y in 0..height {
            for x in 0..width {
                // SAFETY: `source` holds a live DC; the point lies on its bitmap.
                unsafe {
                    SetPixelV(
                        source.dc,
                        x,
                        y,
                        COLORREF(y as u32 | (x as u32 * 50) << 8 | 7 << 16),
                    )
                }
                .unwrap();
            }
        }
        let image = shrink_dc(source.dc, width, height).unwrap();
        assert_eq!(
            image,
            RgbaImage::from_fn(width as u32, height as u32, |x, y| image::Rgba([
                y as u8,
                x as u8 * 50,
                7,
                255
            ]))
        );
    }

    #[test]
    fn the_system_pointer_is_drawn_and_leaves_its_surroundings_clear() {
        // SAFETY: Loads a predefined shared cursor, which is never destroyed.
        let arrow = unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap();
        let drawn = draw_cursor(arrow.into()).unwrap();
        assert_eq!(drawn.on_black.dimensions(), drawn.on_white.dimensions());
        let clear = |black: &image::Rgba<u8>, white: &image::Rgba<u8>| {
            black.0[..3] == [0; 3] && white.0[..3] == [255; 3]
        };
        let pairs = || drawn.on_black.pixels().zip(drawn.on_white.pixels());
        assert!(pairs().any(|(black, white)| !clear(black, white)));
        assert!(pairs().any(|(black, white)| clear(black, white)));
    }

    #[test]
    fn missed_slots_are_all_there_and_never_run_away() {
        let minute = 60_000;
        assert_eq!(
            missed_slots(minute, 4 * minute, minute),
            [minute, 2 * minute, 3 * minute]
        );
        assert!(missed_slots(minute, minute, minute).is_empty());
        // Longer than images are kept by default, and still every slot.
        let days = 24 * 60 * minute;
        assert_eq!(
            missed_slots(minute, minute + 9 * days, minute).len(),
            12_960
        );
        let ahead = 365 * 70 * days;
        let slots = missed_slots(minute, ahead, minute);
        assert_eq!(slots.len() as i64, MISSED_SLOTS);
        assert_eq!(*slots.last().unwrap(), ahead - minute);
        assert_eq!(slots[0] % minute, 0);
    }

    #[test]
    fn a_long_sleep_records_every_slot_without_reading_displays_each_time() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Arc::new(Mutex::new(Storage::open(directory.path()).unwrap()));
        let scheduler = Scheduler::new(Arc::clone(&storage), directory.path().to_path_buf());
        let slots = missed_slots(60_000, 60_000 * 1_401, 60_000);
        assert_eq!(slots.len(), 1_400);
        // Recorded once, however often it is tried.
        for _ in 0..2 {
            scheduler
                .record_missed_slots(&slots, false, SnapshotMissingReason::Sleep)
                .unwrap();
        }
        let storage = storage.lock().unwrap();
        assert_eq!(
            storage.snapshots().count_slots(0, i64::MAX).unwrap(),
            (0, 1_400)
        );
    }

    /// A slot a minute falls 40 seconds after it.
    const START: i64 = 1_700_000_000_001;
    const HOUR: i64 = 3_600_000;

    /// What one look finds after so many seconds in turn: awake, asleep, then
    /// waiting for the storage awake and asleep, and how far the wall clock was
    /// put forward (or back) before the storage was asked for.
    struct Went {
        what: &'static str,
        awake: i64,
        asleep: i64,
        waiting: i64,
        asleep_waiting: i64,
        put_forward: i64,
        /// The reasons recorded, for one slot a minute.
        sleep: usize,
        failed: usize,
    }

    #[test]
    fn every_way_time_goes_by_is_told_apart() {
        const DAY: i64 = 86_400;
        let none = Went {
            what: "",
            awake: 0,
            asleep: 0,
            waiting: 0,
            asleep_waiting: 0,
            put_forward: 0,
            sleep: 0,
            failed: 0,
        };
        for went in [
            Went {
                what: "asleep",
                asleep: 300,
                sleep: 5,
                ..none
            },
            Went {
                what: "awake but kept waiting",
                waiting: 300,
                failed: 5,
                ..none
            },
            Went {
                what: "awake and late for another cause",
                awake: 300,
                failed: 5,
                ..none
            },
            Went {
                what: "asleep, then kept waiting",
                asleep: 180,
                waiting: 120,
                sleep: 3,
                failed: 2,
                ..none
            },
            Went {
                what: "asleep while waiting",
                waiting: 120,
                asleep_waiting: 180,
                sleep: 5,
                ..none
            },
            Went {
                what: "clock put forward",
                awake: 1,
                put_forward: DAY,
                ..none
            },
            Went {
                what: "clock put back",
                awake: 1,
                put_forward: -DAY,
                ..none
            },
            Went {
                what: "clock corrected a little in sleep",
                asleep: 300,
                put_forward: 3,
                sleep: 5,
                ..none
            },
            Went {
                what: "asleep, and the clock put forward",
                asleep: 300,
                put_forward: DAY,
                sleep: 5 + 1_440,
                ..none
            },
            Went {
                what: "asleep, and the clock put back a little",
                asleep: 300,
                put_forward: -60,
                sleep: 4,
                ..none
            },
            Went {
                what: "clock put forward, then kept waiting",
                waiting: 300,
                put_forward: DAY,
                failed: 5,
                ..none
            },
        ] {
            let directory = tempfile::tempdir().unwrap();
            let storage = Arc::new(Mutex::new(Storage::open(directory.path()).unwrap()));
            let (mut scheduler, policy) = minute_scheduler(&storage);
            let start = Clocks {
                wall_utc_ms: START,
                interrupt_ms: 50_000_000,
                awake_ms: 40_000_000,
            };
            scheduler.last = start;
            scheduler.next_slot_utc_ms = START + 40_000;
            let after = |from: Clocks, awake: i64, asleep: i64| Clocks {
                wall_utc_ms: from.wall_utc_ms + (awake + asleep) * 1_000,
                interrupt_ms: from.interrupt_ms + (awake + asleep) * 1_000,
                awake_ms: from.awake_ms + awake * 1_000,
            };
            let mut asked = after(start, went.awake, went.asleep);
            asked.wall_utc_ms += went.put_forward * 1_000;
            let now = after(asked, went.waiting, went.asleep_waiting);
            scheduler.tick_at(&policy, asked, now).unwrap();

            let reasons = missing_reasons(&storage, i64::MAX - 1);
            let count = |reason| reasons.iter().filter(|r| **r == Some(reason)).count();
            assert_eq!(
                (
                    count(SnapshotMissingReason::Sleep),
                    count(SnapshotMissingReason::CaptureFailed),
                    reasons.len()
                ),
                (went.sleep, went.failed, went.sleep + went.failed),
                "{}",
                went.what
            );
            // Nothing is recorded ahead of the clock, and the next slot is near.
            let next = scheduler.next_slot_utc_ms;
            assert!(next > now.wall_utc_ms, "{}", went.what);
            assert!(next <= now.wall_utc_ms + 60_000, "{}", went.what);
            assert_eq!(
                missing_reasons(&storage, now.wall_utc_ms).len(),
                reasons.len(),
                "{}",
                went.what
            );
        }
    }

    /// A scheduler with one slot a minute, and its policy.
    fn minute_scheduler(storage: &Arc<Mutex<Storage>>) -> (Scheduler, SnapshotPolicy) {
        let policy = {
            let storage = storage.lock().unwrap();
            let mut policy = storage.snapshots().policy().unwrap();
            policy.interval_minutes = 1;
            storage.snapshots().set_policy(policy, 1).unwrap();
            storage.snapshots().policy().unwrap()
        };
        let mut scheduler = Scheduler::new(Arc::clone(storage), PathBuf::new());
        scheduler.schedule_key = Some(schedule_key(&policy));
        (scheduler, policy)
    }

    /// Why each slot up to `end` has no image.
    fn missing_reasons(
        storage: &Arc<Mutex<Storage>>,
        end: i64,
    ) -> Vec<Option<SnapshotMissingReason>> {
        let storage = storage.lock().unwrap();
        let slots = storage.snapshots().list_slots(1, end, 2_000).unwrap();
        assert!(slots.iter().all(|slot| !slot.success));
        slots.iter().map(|slot| slot.missing_reason).collect()
    }

    #[test]
    fn a_clock_wrong_on_waking_takes_its_omissions_back_once_put_right() {
        // Asleep for five minutes, but the hardware clock says over an hour,
        // or one minute too many.
        for minutes in [65, 6] {
            let directory = tempfile::tempdir().unwrap();
            let storage = Arc::new(Mutex::new(Storage::open(directory.path()).unwrap()));
            let (mut scheduler, policy) = minute_scheduler(&storage);
            let start = Clocks {
                wall_utc_ms: START,
                interrupt_ms: 50_000_000,
                awake_ms: 40_000_000,
            };
            scheduler.last = start;
            scheduler.next_slot_utc_ms = START + 40_000;
            let woken = Clocks {
                wall_utc_ms: START + minutes * 60_000,
                interrupt_ms: start.interrupt_ms + minutes * 60_000,
                awake_ms: start.awake_ms,
            };
            scheduler.tick_at(&policy, woken, woken).unwrap();
            assert_eq!(
                missing_reasons(&storage, i64::MAX - 1),
                asleep(minutes as usize)
            );

            // Set to long before the sleep, the clock is no better.
            let later = |wall_utc_ms, seconds: i64| Clocks {
                wall_utc_ms,
                interrupt_ms: woken.interrupt_ms + seconds * 1_000,
                awake_ms: woken.awake_ms + seconds * 1_000,
            };
            if minutes == 65 {
                let wrong = later(1_000_000_000_000, 1);
                scheduler.tick_at(&policy, wrong, wrong).unwrap();
            }
            assert_eq!(
                missing_reasons(&storage, i64::MAX - 1),
                asleep(minutes as usize)
            );

            let right = later(START + 5 * 60_000, 2);
            scheduler.tick_at(&policy, right, right).unwrap();
            assert_eq!(missing_reasons(&storage, i64::MAX - 1), asleep(5));
            assert!(scheduler.next_slot_utc_ms > right.wall_utc_ms);
            assert!(scheduler.next_slot_utc_ms <= right.wall_utc_ms + 60_000);
        }
    }

    /// A scheduler that slept for an hour by the clock, from `START` on, and the
    /// clocks so many seconds after it woke.
    fn slept_for_an_hour(
        storage: &Arc<Mutex<Storage>>,
    ) -> (Scheduler, SnapshotPolicy, impl Fn(i64, i64) -> Clocks) {
        let (mut scheduler, policy) = minute_scheduler(storage);
        let start = Clocks {
            wall_utc_ms: START,
            interrupt_ms: 50_000_000,
            awake_ms: 40_000_000,
        };
        scheduler.last = start;
        scheduler.next_slot_utc_ms = START + 40_000;
        let clocks = move |wall_utc_ms, awake: i64| Clocks {
            wall_utc_ms,
            interrupt_ms: start.interrupt_ms + HOUR + awake * 1_000,
            awake_ms: start.awake_ms + awake * 1_000,
        };
        let woken = clocks(START + HOUR, 0);
        scheduler.tick_at(&policy, woken, woken).unwrap();
        assert_eq!(missing_reasons(storage, i64::MAX - 1), asleep(60));
        (scheduler, policy, clocks)
    }

    fn asleep(count: usize) -> Vec<Option<SnapshotMissingReason>> {
        vec![Some(SnapshotMissingReason::Sleep); count]
    }

    #[test]
    fn a_clock_behind_on_waking_has_the_rest_of_the_sleep_recorded_once_put_right() {
        // Put right soon after waking, just within the time for it (five slots
        // had come by then), and long after.
        for (before, awake, recorded) in [(9, 10, 480), (290, 330, 475), (599, 600, 60)] {
            let directory = tempfile::tempdir().unwrap();
            let storage = Arc::new(Mutex::new(Storage::open(directory.path()).unwrap()));
            let (mut scheduler, policy, clocks) = slept_for_an_hour(&storage);
            // Eight hours in truth.
            scheduler.last = clocks(START + HOUR + before * 1_000, before);
            scheduler.next_slot_utc_ms = START + HOUR + (awake + 20) / 60 * 60_000 + 40_000;
            let right = clocks(START + 8 * HOUR + awake * 1_000, awake);
            scheduler.tick_at(&policy, right, right).unwrap();
            assert_eq!(missing_reasons(&storage, i64::MAX - 1), asleep(recorded));
            assert!(scheduler.next_slot_utc_ms > right.wall_utc_ms);
            assert!(scheduler.next_slot_utc_ms <= right.wall_utc_ms + 60_000);
        }
    }

    #[test]
    fn a_clock_put_back_into_a_sleep_and_forward_again_loses_none_of_it() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Arc::new(Mutex::new(Storage::open(directory.path()).unwrap()));
        let (mut scheduler, policy, clocks) = slept_for_an_hour(&storage);
        // More than once, and long after waking.
        for awake in [600, 1_200] {
            let back = clocks(START + HOUR / 2, awake);
            scheduler.tick_at(&policy, back, back).unwrap();
            assert_eq!(missing_reasons(&storage, i64::MAX - 1), asleep(30));
            let again = clocks(START + HOUR + awake * 1_000 + 1_000, awake + 1);
            scheduler.tick_at(&policy, again, again).unwrap();
            // The minutes awake since waking are no sleep.
            assert_eq!(missing_reasons(&storage, i64::MAX - 1), asleep(60));
        }
    }

    #[test]
    fn a_clock_put_back_and_forward_after_waking_makes_no_more_sleep() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Arc::new(Mutex::new(Storage::open(directory.path()).unwrap()));
        let (mut scheduler, policy, clocks) = slept_for_an_hour(&storage);
        let back = clocks(START - HOUR, 130);
        scheduler.tick_at(&policy, back, back).unwrap();
        let again = clocks(START + HOUR + 131_000, 131);
        scheduler.tick_at(&policy, again, again).unwrap();
        assert_eq!(missing_reasons(&storage, i64::MAX - 1), asleep(60));
    }

    #[test]
    fn the_clocks_are_read_before_and_after_waiting_for_the_storage() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Arc::new(Mutex::new(Storage::open(directory.path()).unwrap()));
        let (mut scheduler, _) = minute_scheduler(&storage);
        let start = Clocks {
            wall_utc_ms: START,
            interrupt_ms: 50_000_000,
            awake_ms: 40_000_000,
        };
        scheduler.last = start;
        scheduler.next_slot_utc_ms = START + 40_000;
        let (holding, held) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        let long_task = thread::spawn({
            let storage = Arc::clone(&storage);
            move || {
                let _storage = storage.lock().unwrap();
                holding.send(()).unwrap();
                // Given up on should the clocks be read only after the wait.
                let _ = released.recv_timeout(Duration::from_secs(5));
            }
        });
        held.recv().unwrap();
        // Three minutes asleep, then two awake while the long task goes on.
        let mut reads = 0;
        let busy = Arc::clone(&storage);
        scheduler
            .tick_by(|| {
                reads += 1;
                assert_eq!(busy.try_lock().is_err(), reads == 1, "read {reads}");
                let waited = if reads == 1 { 0 } else { 2 * 60_000 };
                if reads == 1 {
                    release.send(()).unwrap();
                }
                Clocks {
                    wall_utc_ms: START + 3 * 60_000 + waited,
                    interrupt_ms: start.interrupt_ms + 3 * 60_000 + waited,
                    awake_ms: start.awake_ms + waited,
                }
            })
            .unwrap();
        long_task.join().unwrap();
        assert_eq!(reads, 2);
        let reasons = missing_reasons(&storage, i64::MAX - 1);
        let count = |reason| reasons.iter().filter(|r| **r == Some(reason)).count();
        assert_eq!(count(SnapshotMissingReason::Sleep), 3);
        assert_eq!(count(SnapshotMissingReason::CaptureFailed), 2);
    }

    #[test]
    fn waiting_for_the_storage_makes_the_slot_late_and_is_not_counted_twice() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Arc::new(Mutex::new(Storage::open(directory.path()).unwrap()));
        let (mut scheduler, _) = minute_scheduler(&storage);
        scheduler.next_slot_utc_ms = unix_time_ms();
        scheduler.grace = Duration::from_millis(200);
        let (holding, held) = std::sync::mpsc::channel();
        let long_task = thread::spawn({
            let storage = Arc::clone(&storage);
            move || {
                let _storage = storage.lock().unwrap();
                holding.send(()).unwrap();
                thread::sleep(Duration::from_millis(600));
                Clocks::now()
            }
        });
        held.recv().unwrap();
        scheduler.tick().unwrap();
        let released = long_task.join().unwrap();
        // The next look counts from when the storage was there.
        assert!(scheduler.last.interrupt_ms >= released.interrupt_ms);
        assert!(scheduler.last.wall_utc_ms >= released.wall_utc_ms);
        assert_eq!(
            missing_reasons(&storage, i64::MAX - 1),
            [Some(SnapshotMissingReason::CaptureFailed)]
        );
    }

    #[test]
    fn a_slot_is_given_up_once_scheduled_snapshots_are_off() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Arc::new(Mutex::new(Storage::open(directory.path()).unwrap()));
        let (mut scheduler, planned) = minute_scheduler(&storage);
        let mut off = planned;
        off.enabled = false;
        storage
            .lock()
            .unwrap()
            .snapshots()
            .set_policy(off, 2)
            .unwrap();
        scheduler
            .capture_due(&planned, unix_time_ms(), i64::MAX)
            .unwrap();
        assert!(scheduler.observer.is_none());
        assert!(missing_reasons(&storage, i64::MAX - 1).is_empty());
    }

    #[test]
    fn preview_keeps_decoded_colors_alpha_and_dimensions() {
        let pixels = RgbaImage::from_fn(8, 3, |x, y| {
            image::Rgba([x as u8 * 20, y as u8 * 60, 120, (x * 30) as u8])
        });
        let mut webp = Vec::new();
        image::codecs::webp::WebPEncoder::new_lossless(&mut webp)
            .write_image(pixels.as_raw(), 8, 3, ExtendedColorType::Rgba8)
            .unwrap();
        let previous = image::load_from_memory(&webp).unwrap().to_rgba8();
        let actual = decode_preview_pixels(webp.clone(), 8, 3).unwrap();
        assert_eq!(actual.as_bytes(), previous.as_raw());
        assert!(decode_preview_pixels(webp, 7, 3).is_err());
    }

    #[test]
    fn thumbnails_fit_the_grid_and_keep_the_aspect_ratio() {
        for (width, height, expected) in [(1920, 1080, (240, 135)), (1080, 1920, (76, 135))] {
            let pixels = RgbaImage::from_pixel(width, height, image::Rgba([40, 90, 200, 255]));
            let mut webp = Vec::new();
            image::codecs::webp::WebPEncoder::new_lossless(&mut webp)
                .write_image(pixels.as_raw(), width, height, ExtendedColorType::Rgba8)
                .unwrap();
            let thumbnail = decode_thumbnail(&webp).unwrap();
            assert_eq!((thumbnail.width(), thumbnail.height()), expected);
            assert_eq!(thumbnail.as_slice()[0], slint::Rgb8Pixel::new(40, 90, 200));
        }
    }

    #[test]
    fn scheduler_sleeps_until_the_slot_and_disabled_capture_waits_for_a_change() {
        assert_eq!(
            deadline_delay(Some(901_000), 1_000),
            Some(Duration::from_secs(900))
        );
        assert_eq!(deadline_delay(Some(901_000), 901_001), Some(Duration::ZERO));
        assert_eq!(deadline_delay(None, 1_000), None);
    }

    #[test]
    fn repeated_scheduler_failures_back_off_to_five_minutes() {
        assert_eq!(failure_backoff(1), Duration::from_secs(1));
        assert_eq!(failure_backoff(2), Duration::from_secs(2));
        assert_eq!(failure_backoff(5), Duration::from_secs(16));
        assert_eq!(failure_backoff(9), Duration::from_secs(256));
        assert_eq!(failure_backoff(10), Duration::from_secs(300));
        assert_eq!(failure_backoff(u32::MAX), Duration::from_secs(300));
    }

    #[test]
    fn a_change_between_reading_settings_and_waiting_is_not_lost() {
        let wake = SchedulerWake {
            revision: Mutex::new(0),
            changed: Condvar::new(),
        };
        let seen = wake.revision();
        wake.wake();
        let started = Instant::now();
        wake.wait(seen, Some(Duration::from_secs(60)));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn a_disabled_scheduler_wakes_when_settings_or_the_system_change() {
        let wake = Arc::new(SchedulerWake {
            revision: Mutex::new(0),
            changed: Condvar::new(),
        });
        let worker = Arc::clone(&wake);
        let seen = wake.revision();
        let waiting = thread::spawn(move || worker.wait(seen, None));
        wake.wake();
        waiting.join().unwrap();
    }

    #[test]
    fn fixed_slots_start_at_the_next_boundary() {
        assert_eq!(next_boundary(1_000, 300_000, 1_000), 301_000);
        assert_eq!(next_boundary(1_000, 300_000, 300_999), 301_000);
        assert_eq!(next_boundary(1_000, 300_000, 301_000), 601_000);
        assert_eq!(next_boundary(3_001_000, 300_000, 1_500), 301_000);
    }

    #[test]
    fn intersection_uses_positive_area_only() {
        let first = RECT {
            left: 0,
            top: 0,
            right: 100,
            bottom: 100,
        };
        let overlapping = RECT {
            left: 50,
            top: 25,
            right: 150,
            bottom: 75,
        };
        let touching = RECT {
            left: 100,
            top: 0,
            right: 200,
            bottom: 100,
        };
        assert_eq!(intersection_area(&first, &overlapping), 2_500);
        assert_eq!(intersection_area(&first, &touching), 0);
    }

    #[test]
    fn a_display_is_excluded_only_when_an_excluded_window_overlaps_it() {
        let display = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let beside = RECT {
            left: 1920,
            top: 0,
            right: 3840,
            bottom: 1080,
        };
        let on_it = RECT {
            left: 100,
            top: 100,
            right: 400,
            bottom: 300,
        };
        assert!(!display_has_excluded_window(&display, &[]));
        assert!(!display_has_excluded_window(&display, &[beside]));
        assert!(display_has_excluded_window(&display, &[beside, on_it]));
    }

    #[test]
    fn active_display_prefers_focused_area_then_cursor_then_primary() {
        let displays = [
            RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
            RECT {
                left: 1920,
                top: 0,
                right: 3840,
                bottom: 1080,
            },
        ];
        let crossing_focus = RECT {
            left: 1800,
            top: 100,
            right: 2600,
            bottom: 900,
        };
        assert_eq!(
            select_display_index(
                &displays,
                Some(&crossing_focus),
                Some(POINT { x: 100, y: 100 }),
                Some(0),
            ),
            Some(1)
        );
        assert_eq!(
            select_display_index(&displays, None, Some(POINT { x: 2500, y: 500 }), Some(0),),
            Some(1)
        );
        assert_eq!(
            select_display_index(&displays, None, None, Some(0)),
            Some(0)
        );
        assert_eq!(select_display_index(&[], None, None, None), None);
    }

    #[test]
    fn session_boundaries_are_conservative_and_have_stable_precedence() {
        assert_eq!(
            classify_session_state(Some(true), Some(true), true, Some("Winlogon")),
            Some(SnapshotMissingReason::SessionDisconnected)
        );
        assert_eq!(
            classify_session_state(Some(false), Some(true), true, Some("Winlogon")),
            Some(SnapshotMissingReason::Locked)
        );
        assert_eq!(
            classify_session_state(Some(false), Some(false), true, Some("Default")),
            Some(SnapshotMissingReason::RemoteSession)
        );
        assert_eq!(
            classify_session_state(Some(false), Some(false), false, Some("Winlogon")),
            Some(SnapshotMissingReason::SecureDesktop)
        );
        assert_eq!(
            classify_session_state(Some(false), Some(false), false, None),
            Some(SnapshotMissingReason::SecureDesktop)
        );
        assert_eq!(
            classify_session_state(Some(false), Some(false), false, Some("default")),
            None
        );
    }

    #[test]
    fn half_float_and_tone_mapping_cover_sdr_and_hdr_values() {
        assert_eq!(half_to_f32(0x0000), 0.0);
        assert_eq!(half_to_f32(0x3c00), 1.0);
        assert_eq!(half_to_f32(0x4000), 2.0);
        assert_eq!(tone_map_scrgb(-1.0), 0);
        assert!(tone_map_scrgb(2.0) > tone_map_scrgb(1.0));
    }
}
