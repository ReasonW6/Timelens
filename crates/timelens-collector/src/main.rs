#![cfg(windows)]
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod collection;
mod collector_loop;
mod data_directory;
mod delivery;
mod event_wait;
mod input_identity;
mod live;
mod spool;
mod suspend;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    env,
    io::Write,
    path::PathBuf,
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use timelens_ipc::{
    CollectorEvent, DailyKeyCounts, EventBatch, IdentitySource as ProtocolIdentitySource,
    InputMinute, LiveInput, MAX_KEY_COUNTS, MonitoringGap, MonitoringGapReason, PhysicalKeyCount,
    SingleInstanceGuard, TrayTransition as ProtocolTrayTransition,
    TrayTransitionKind as ProtocolTrayTransitionKind,
    WindowObservation as ProtocolWindowObservation, WindowTransition as ProtocolWindowTransition,
    WindowTransitionKind as ProtocolWindowTransitionKind, collector_event, current_pipe_name,
    diagnostics, has_elevated_counterpart, new_collector_run_id, run_client_probe,
    trust_peer_directory,
};
use timelens_observer::{
    IdentitySource as ObserverIdentitySource, InputDrain, InputSampleKind, MissedInput,
    MouseButton, TrayPresence, TrayTransition as ObserverTrayTransition,
    TrayTransitionKind as ObserverTrayTransitionKind, WinEventMonitor, WindowObserver,
    WindowTransition as ObserverWindowTransition, WindowTransitionKind,
};
use windows_sys::Win32::System::Time::{
    GetTimeZoneInformation, TIME_ZONE_ID_INVALID, TIME_ZONE_INFORMATION,
};

use crate::{
    delivery::Wake,
    spool::{PendingSpool, is_io_error},
};

const CORE_NAMES: &[&str] = &["timelens.exe", "Timelens.exe"];
const MAX_WINDOW_EVENTS_PER_BATCH: usize = 16;
/// How often, and how far apart, a write to the spool, or dropping its oldest run
/// when it is full, is tried again when it fails for a reason that may pass.
const MAKE_ROOM_RETRIES: u32 = 4;
const MAKE_ROOM_RETRY_INTERVAL: Duration = Duration::from_millis(250);
const RECONCILE_INTERVAL: Duration = Duration::from_secs(30);
const RESET_POLL_INTERVAL: Duration = Duration::from_millis(100);
const RESET_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const MINUTE_MS: i64 = 60_000;
const MAX_INPUT_BUCKETS_PER_MINUTE: usize = 4096;
/// Backward clock steps up to this size, such as routine time-sync corrections, are
/// absorbed by holding the run's clock still. Larger steps start a new run.
const CLOCK_ROLLBACK_TOLERANCE_MS: i64 = 2_000;

fn main() -> Result<()> {
    run().inspect_err(|error| diagnostics::record(&format!("exited with an error: {error:#}")))
}

fn run() -> Result<()> {
    let options = Options::parse(env::args_os().skip(1))?;
    if options.observe_windows_once {
        return observe_windows_once();
    }
    if let Some(duration) = options.observe_window_events {
        return observe_window_events(duration);
    }
    if options.handshake_once {
        let report = probe(&core_pipe_name(&options)?)?;
        println!(
            "core handshake ok: pid={} session={} path={} verification={:?}",
            report.peer_process_id,
            report.peer_session_id,
            report.peer_path.display(),
            report.verification
        );
        return Ok(());
    }

    if !options.isolated() && has_elevated_counterpart()? {
        // For this user the installed collector runs elevated, through its task, and
        // the core accepts no other. Holding the instance would only keep the core
        // from starting that one.
        let data_directory = data_directory::resolve(None)?;
        diagnostics::install(
            data_directory.path().join(diagnostics::COLLECTOR_LOG_FILE),
            "Timelens collector",
        );
        bail!("the collector must be started elevated, through its scheduled task");
    }
    let _instance = SingleInstanceGuard::acquire_collector()
        .context("Timelens collector is already running")?;
    let data_directory = data_directory::resolve(options.data_directory.clone())?;
    // Before the remaining startup checks, so that their failures are recorded.
    diagnostics::install(
        data_directory.path().join(diagnostics::COLLECTOR_LOG_FILE),
        "Timelens collector",
    );
    let pipe_name = core_pipe_name(&options)?;
    collector_loop::CollectorLoop::start(&pipe_name, data_directory.path().to_path_buf())?.run()
}

/// The core's pipe, once the core directory the task names is trusted.
fn core_pipe_name(options: &Options) -> Result<String> {
    let pipe_name = options.pipe_name.clone().unwrap_or(current_pipe_name()?);
    if let Some(core_directory) = &options.core_directory {
        trust_peer_directory(core_directory).with_context(|| {
            format!(
                "Timelens core directory is unavailable: {}",
                core_directory.display()
            )
        })?;
    }
    Ok(pipe_name)
}

#[allow(clippy::too_many_arguments)]
fn publish_collection(
    spool: &Arc<Mutex<PendingSpool>>,
    wake: &mpsc::Sender<Wake>,
    run: &mut Vec<u8>,
    sequence: &mut u64,
    filter: &mut collection::Filter,
    raw: &Arc<Vec<timelens_observer::WindowObservation>>,
    tray: &Arc<Vec<TrayPresence>>,
    now: i64,
    mono: u64,
) -> Result<()> {
    let (windows, tray_events, mut events, tray_changed) = filter.reconcile(
        raw,
        tray,
        now,
        mono,
        local_time_facts(now)?.timezone_offset_minutes,
    );
    if tray_changed {
        save_tray_state(spool, &filter.tray)?;
    }
    events.extend(windows.iter().map(protocol_event));
    events.extend(tray_events.iter().map(protocol_tray_event));
    events.sort_by_key(|e| (e.monotonic_ms, e.observed_at_utc_ms));
    if !events.is_empty() {
        queue_events(
            spool,
            wake,
            run,
            sequence,
            &events,
            CurrentSnapshot {
                windows: &filter.windows,
                tray: &filter.tray,
            },
        )?;
    }
    Ok(())
}
#[derive(Clone, Copy)]
struct CurrentSnapshot<'a> {
    windows: &'a [timelens_observer::WindowObservation],
    tray: &'a [TrayPresence],
}

fn queue_events(
    spool: &Arc<Mutex<PendingSpool>>,
    delivery_wake: &mpsc::Sender<Wake>,
    collector_run_id: &mut Vec<u8>,
    next_sequence: &mut u64,
    events: &[CollectorEvent],
    current: CurrentSnapshot<'_>,
) -> Result<()> {
    for chunk in events.chunks(MAX_WINDOW_EVENTS_PER_BATCH) {
        let batch = EventBatch {
            collector_run_id: collector_run_id.to_vec(),
            first_sequence: *next_sequence,
            events: chunk.to_vec(),
        };
        let last_sequence = batch.last_sequence()?;
        let mut pending = spool
            .lock()
            .map_err(|_| anyhow::anyhow!("collector spool lock poisoned"))?;
        if !push_making_room(&mut pending, &batch)? {
            // Not even older runs are left to drop, so this run starts over.
            let last = chunk.last().expect("chunks are never empty");
            let gap = drop_everything(&mut pending, last.observed_at_utc_ms, last.monotonic_ms)?;
            drop(pending);
            queue_restart_snapshot(
                spool,
                collector_run_id,
                next_sequence,
                gap,
                last.observed_at_utc_ms,
                last.monotonic_ms,
                current,
            )?;
            let _ = delivery_wake.send(Wake::Queued);
            return Ok(());
        }
        *next_sequence = last_sequence
            .checked_add(1)
            .context("collector event sequence overflow")?;
        drop(pending);
        let _ = delivery_wake.send(Wake::Queued);
    }
    Ok(())
}

/// Queues a batch, dropping the oldest runs while the spool is full, so that what
/// is kept is the newest. Returns false when it does not fit even so.
fn push_making_room(pending: &mut PendingSpool, batch: &EventBatch) -> Result<bool> {
    let now = batch
        .events
        .first()
        .map_or(0, |event| event.observed_at_utc_ms);
    let mut retries = MAKE_ROOM_RETRIES;
    loop {
        // Trouble with the file may pass in a moment, and what waits is worth that.
        let trouble = match pending.push(batch) {
            Ok(true) => return Ok(true),
            Ok(false) => match pending.evict_oldest_run(&batch.collector_run_id, now) {
                Ok(true) => {
                    eprintln!("collector spool is full; dropped its oldest run");
                    continue;
                }
                Ok(false) => return Ok(false),
                Err(error) if is_io_error(&error) && retries > 0 => error,
                Err(error) => {
                    eprintln!(
                        "the oldest run of the full collector spool cannot be dropped: {error:#}"
                    );
                    return Ok(false);
                }
            },
            Err(error) if is_io_error(&error) && retries > 0 => error,
            Err(error) => return Err(error),
        };
        eprintln!("the collector spool cannot be written yet: {trouble:#}");
        retries -= 1;
        thread::sleep(MAKE_ROOM_RETRY_INTERVAL);
    }
}

/// Drops all that waits in the spool. Returns the gap over its time, or nothing
/// when there is no telling since when it waited: the core then records the time
/// since the last batch it got as a collector restart.
fn drop_everything(
    pending: &mut PendingSpool,
    observed_at_utc_ms: i64,
    monotonic_ms: u64,
) -> Result<Option<CollectorEvent>> {
    let waiting_since = pending.oldest_observed_at_utc_ms().unwrap_or_else(|error| {
        eprintln!("the full collector spool cannot be read: {error:#}");
        None
    });
    pending.reset()?;
    Ok(waiting_since.map(|started_at_utc_ms| {
        input_gap(
            started_at_utc_ms,
            observed_at_utc_ms,
            monotonic_ms,
            MonitoringGapReason::BufferOverflow,
        )
    }))
}

/// Queues all events of a new run, or returns false when they do not fit.
fn push_new_run(
    pending: &mut PendingSpool,
    collector_run_id: &[u8],
    next_sequence: &mut u64,
    events: &[CollectorEvent],
) -> Result<bool> {
    *next_sequence = 1;
    for chunk in events.chunks(MAX_WINDOW_EVENTS_PER_BATCH) {
        let batch = EventBatch {
            collector_run_id: collector_run_id.to_vec(),
            first_sequence: *next_sequence,
            events: chunk.to_vec(),
        };
        let last_sequence = batch.last_sequence()?;
        if !push_making_room(pending, &batch)? {
            return Ok(false);
        }
        *next_sequence = last_sequence
            .checked_add(1)
            .context("collector event sequence overflow")?;
    }
    Ok(true)
}

/// Start a new run that opens with `opening`, if any, and the current windows and
/// tray applications. After an overflow, `opening` is the gap over what was
/// dropped; without a gap there, the core records any time since the old run's
/// last event as a collector restart.
fn queue_restart_snapshot(
    spool: &Arc<Mutex<PendingSpool>>,
    collector_run_id: &mut Vec<u8>,
    next_sequence: &mut u64,
    opening: Option<CollectorEvent>,
    observed_at_utc_ms: i64,
    monotonic_ms: u64,
    current: CurrentSnapshot<'_>,
) -> Result<()> {
    *collector_run_id = new_collector_run_id().context("failed to rotate collector run ID")?;
    let mut events = Vec::with_capacity(current.windows.len() + current.tray.len() + 1);
    events.extend(opening);
    events.extend(current.windows.iter().map(|window| CollectorEvent {
        observed_at_utc_ms,
        monotonic_ms,
        body: Some(collector_event::Body::WindowTransition(
            ProtocolWindowTransition {
                kind: ProtocolWindowTransitionKind::Opened as i32,
                window: Some(protocol_window(window)),
            },
        )),
    }));
    events.extend(current.tray.iter().map(|presence| CollectorEvent {
        observed_at_utc_ms,
        monotonic_ms,
        body: Some(collector_event::Body::TrayTransition(
            ProtocolTrayTransition {
                kind: ProtocolTrayTransitionKind::Started as i32,
                application_identity: presence.application_identity.clone(),
                process_id: presence.process_id,
                process_started_at_100ns: presence.process_started_at_100ns,
            },
        )),
    }));

    let mut pending = spool
        .lock()
        .map_err(|_| anyhow::anyhow!("collector spool lock poisoned"))?;
    if !push_new_run(&mut pending, collector_run_id, next_sequence, &events)? {
        // The spool is locked, so nothing of the new run has left it yet.
        let gap = drop_everything(&mut pending, observed_at_utc_ms, monotonic_ms)?;
        events.splice(..0, gap);
        if !push_new_run(&mut pending, collector_run_id, next_sequence, &events)? {
            bail!("collector spool cannot fit the restart gap and newest window snapshot");
        }
    }
    eprintln!(
        "collector started a new run; queued {} current windows and {} tray applications",
        current.windows.len(),
        current.tray.len()
    );
    Ok(())
}

fn acknowledge_collector_reset(path: &std::path::Path) -> Result<()> {
    // A link planted at this name is removed itself, never written through.
    let mut file = timelens_ipc::plain_file::create_anew(path)?;
    file.write_all(b"paused")?;
    file.sync_all()?;
    Ok(())
}

fn protocol_event(transition: &ObserverWindowTransition) -> CollectorEvent {
    CollectorEvent {
        observed_at_utc_ms: transition.observed_at_utc_ms,
        monotonic_ms: transition.monotonic_ms,
        body: Some(collector_event::Body::WindowTransition(
            ProtocolWindowTransition {
                kind: protocol_transition_kind(transition.kind) as i32,
                window: Some(protocol_window(&transition.window)),
            },
        )),
    }
}

fn protocol_tray_event(transition: &ObserverTrayTransition) -> CollectorEvent {
    CollectorEvent {
        observed_at_utc_ms: transition.observed_at_utc_ms,
        monotonic_ms: transition.monotonic_ms,
        body: Some(collector_event::Body::TrayTransition(
            ProtocolTrayTransition {
                kind: match transition.kind {
                    ObserverTrayTransitionKind::Started => ProtocolTrayTransitionKind::Started,
                    ObserverTrayTransitionKind::Ended => ProtocolTrayTransitionKind::Ended,
                } as i32,
                application_identity: transition.application_identity.clone(),
                process_id: transition.process_id,
                process_started_at_100ns: transition.process_started_at_100ns,
            },
        )),
    }
}

fn observer_tray_seed(transition: ProtocolTrayTransition) -> Result<TrayPresence> {
    if ProtocolTrayTransitionKind::try_from(transition.kind).ok()
        != Some(ProtocolTrayTransitionKind::Started)
        || transition.application_identity.is_empty()
        || transition.process_id == 0
        || transition.process_started_at_100ns == 0
    {
        bail!("collector tray restart state contains an invalid transition");
    }
    Ok(TrayPresence {
        application_identity: transition.application_identity,
        process_id: transition.process_id,
        process_started_at_100ns: transition.process_started_at_100ns,
    })
}

fn save_tray_state(spool: &Arc<Mutex<PendingSpool>>, presence: &[TrayPresence]) -> Result<()> {
    let transitions = presence
        .iter()
        .map(|presence| ProtocolTrayTransition {
            kind: ProtocolTrayTransitionKind::Started as i32,
            application_identity: presence.application_identity.clone(),
            process_id: presence.process_id,
            process_started_at_100ns: presence.process_started_at_100ns,
        })
        .collect::<Vec<_>>();
    spool
        .lock()
        .map_err(|_| anyhow::anyhow!("collector spool lock poisoned"))?
        .save_tray_state(&transitions)
}

fn protocol_window(window: &timelens_observer::WindowObservation) -> ProtocolWindowObservation {
    ProtocolWindowObservation {
        window_id: window.window_id,
        process_id: window.process_id,
        process_started_at_100ns: window.process_started_at_100ns,
        application_identity: window.application_identity.clone(),
        identity_source: protocol_identity_source(window.identity_source) as i32,
        executable_path: window.executable_path.clone(),
        app_user_model_id: window.app_user_model_id.clone(),
        package_identity: window.package_identity.clone(),
        displayed: window.displayed,
        focused: window.focused,
        on_current_virtual_desktop: window.on_current_virtual_desktop,
        virtual_desktop_id: window.virtual_desktop_id.clone(),
    }
}

fn protocol_transition_kind(kind: WindowTransitionKind) -> ProtocolWindowTransitionKind {
    match kind {
        WindowTransitionKind::Opened => ProtocolWindowTransitionKind::Opened,
        WindowTransitionKind::Updated => ProtocolWindowTransitionKind::Updated,
        WindowTransitionKind::Closed => ProtocolWindowTransitionKind::Closed,
    }
}

fn protocol_identity_source(source: ObserverIdentitySource) -> ProtocolIdentitySource {
    match source {
        ObserverIdentitySource::ExecutablePath => ProtocolIdentitySource::ExecutablePath,
        ObserverIdentitySource::Package => ProtocolIdentitySource::Package,
        ObserverIdentitySource::ProcessAppUserModelId => {
            ProtocolIdentitySource::ProcessAppUserModelId
        }
        ObserverIdentitySource::WindowAppUserModelId => {
            ProtocolIdentitySource::WindowAppUserModelId
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct LocalTimeFacts {
    minute_started_at_utc_ms: i64,
    timezone_offset_minutes: i32,
    year: i32,
    month: u32,
    day: u32,
}

impl LocalTimeFacts {
    fn local_date(self) -> String {
        format!("{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct InputBucketKey {
    local_time: LocalTimeFacts,
    focused_application_identity: Option<Arc<str>>,
    anonymous_only: bool,
}

#[derive(Default)]
struct InputBucketCounts {
    keyboard_count: u64,
    left_click_count: u64,
    middle_click_count: u64,
    right_click_count: u64,
    key_counts: BTreeMap<(u16, u64), u64>,
}

#[derive(Default)]
struct InputAggregator {
    buckets: BTreeMap<InputBucketKey, InputBucketCounts>,
    overflowed: bool,
    overflow_reported: bool,
}

impl InputAggregator {
    #[cfg(test)]
    fn add(&mut self, drain: InputDrain, identities: &HashMap<u64, String>) -> Result<()> {
        self.add_private(
            drain,
            &input_identity::InputIdentities::for_test(identities),
            &timelens_ipc::privacy::Policy::default(),
            false,
        )
    }
    fn add_private(
        &mut self,
        drain: InputDrain,
        identities: &input_identity::InputIdentities,
        policy: &timelens_ipc::privacy::Policy,
        blocked: bool,
    ) -> Result<()> {
        if blocked || policy.paused {
            return Ok(());
        }
        if drain.overflowed {
            self.overflowed = true;
        }
        let mut local_times = HashMap::new();
        let mut resolutions = HashMap::new();
        for sample in drain.samples {
            let local_time =
                if let Some(local_time) = local_times.get(&sample.minute_started_at_utc_ms) {
                    *local_time
                } else {
                    let local_time = local_time_facts(sample.minute_started_at_utc_ms)?;
                    local_times.insert(sample.minute_started_at_utc_ms, local_time);
                    local_time
                };
            let resolved = resolutions
                .entry((sample.window_id, sample.window_process_id, sample.owned))
                .or_insert_with(|| identities.resolve(&sample, policy));
            let key = InputBucketKey {
                local_time,
                focused_application_identity: resolved.identity.cloned(),
                anonymous_only: resolved.anonymous_only,
            };
            let anonymous_only = key.anonymous_only;
            let full = self.buckets.len() >= MAX_INPUT_BUCKETS_PER_MINUTE;
            let counts = match self.buckets.entry(key) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(_) if full => {
                    self.overflowed = true;
                    continue;
                }
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(InputBucketCounts::default())
                }
            };
            match sample.kind {
                InputSampleKind::Keyboard {
                    scan_code,
                    keyboard_layout,
                } => {
                    if anonymous_only {
                        counts.keyboard_count = counts
                            .keyboard_count
                            .saturating_add(u64::from(sample.count));
                        continue;
                    }
                    let physical_key = (scan_code, keyboard_layout);
                    if !counts.key_counts.contains_key(&physical_key)
                        && counts.key_counts.len() >= MAX_KEY_COUNTS
                    {
                        self.overflowed = true;
                        continue;
                    }
                    let key_count = counts.key_counts.entry(physical_key).or_default();
                    *key_count = key_count.saturating_add(u64::from(sample.count));
                    counts.keyboard_count = counts
                        .keyboard_count
                        .saturating_add(u64::from(sample.count));
                }
                InputSampleKind::Mouse(MouseButton::Left) => {
                    counts.left_click_count = counts
                        .left_click_count
                        .saturating_add(u64::from(sample.count));
                }
                InputSampleKind::Mouse(MouseButton::Middle) => {
                    counts.middle_click_count = counts
                        .middle_click_count
                        .saturating_add(u64::from(sample.count));
                }
                InputSampleKind::Mouse(MouseButton::Right) => {
                    counts.right_click_count = counts
                        .right_click_count
                        .saturating_add(u64::from(sample.count));
                }
            }
        }
        Ok(())
    }

    /// The attributed input counted so far in `current`'s minute, with the
    /// keys counted by position alone when `keys` asks for them. Input the
    /// rules keep anonymous is left out, as it is from the statistics this
    /// adds to, so its keys never light either.
    fn live(&self, current: LocalTimeFacts, keys: bool) -> LiveInput {
        let mut totals = [0_u64; 4];
        let mut pressed = BTreeMap::<u16, u64>::new();
        for (key, counts) in &self.buckets {
            if key.anonymous_only
                || key.local_time.minute_started_at_utc_ms != current.minute_started_at_utc_ms
            {
                continue;
            }
            if keys {
                for ((scan_code, _), count) in &counts.key_counts {
                    let total = pressed.entry(*scan_code).or_default();
                    *total = total.saturating_add(*count);
                }
            }
            for (total, count) in totals.iter_mut().zip([
                counts.keyboard_count,
                counts.left_click_count,
                counts.middle_click_count,
                counts.right_click_count,
            ]) {
                *total = total.saturating_add(count);
            }
        }
        let key_counts = pressed
            .into_iter()
            .map(|(scan_code, total)| PhysicalKeyCount {
                scan_code: u32::from(scan_code),
                keyboard_layout: 0,
                count: wire_count(total),
            })
            .collect::<Vec<_>>();
        LiveInput {
            minute_started_at_utc_ms: current.minute_started_at_utc_ms,
            local_date: current.local_date(),
            // With keys, the total is theirs, so the two always agree.
            keyboard_count: if keys {
                key_counts
                    .iter()
                    .fold(0_u32, |sum, key| sum.saturating_add(key.count))
            } else {
                wire_count(totals[0])
            },
            left_click_count: wire_count(totals[1]),
            middle_click_count: wire_count(totals[2]),
            right_click_count: wire_count(totals[3]),
            key_counts,
            probe: false,
        }
    }

    /// Whether all input counted so far has been handed over.
    fn is_empty(&self) -> bool {
        self.buckets.is_empty()
    }

    fn take_new_overflow(&mut self) -> bool {
        if self.overflowed && !self.overflow_reported {
            self.overflow_reported = true;
            true
        } else {
            false
        }
    }

    /// Ends every minute counted so far, the one in progress included, for a run
    /// that stops at `now`. Returns when it stops, and everything still to report.
    ///
    /// The clock may have gone back since the last input was counted. Its minute
    /// then lies after `now`, and the run stops in that minute, which the clock did
    /// show. Only counts from further ahead are lost, and leave a gap.
    fn seal(&mut self, now: i64, monotonic_ms: u64) -> Result<(i64, Vec<CollectorEvent>)> {
        let current = local_time_facts(now)?;
        let newest = self
            .buckets
            .keys()
            .map(|key| key.local_time.minute_started_at_utc_ms)
            .max();
        let at = match newest {
            Some(minute) if minute >= now && minute <= now.saturating_add(MINUTE_MS) => minute + 1,
            _ => now,
        };
        let mut events = Vec::new();
        if self.take_new_overflow() {
            events.push(input_gap(
                current.minute_started_at_utc_ms,
                at,
                monotonic_ms,
                MonitoringGapReason::InputOverflow,
            ));
        }
        if newest.is_some_and(|minute| minute > at) {
            self.buckets
                .retain(|key, _| key.local_time.minute_started_at_utc_ms < at);
            events.push(input_gap(
                current.minute_started_at_utc_ms,
                at,
                monotonic_ms,
                MonitoringGapReason::InputInterrupted,
            ));
        }
        events.extend(self.take_completed(
            at,
            monotonic_ms,
            LocalTimeFacts {
                minute_started_at_utc_ms: i64::MAX,
                ..current
            },
        ));
        Ok((at, events))
    }

    /// The minutes that ended, preceded by the keys pressed in them. The keys go by
    /// date alone: no more than the daily key frequency keeps ever leaves here.
    fn take_completed(
        &mut self,
        observed_at_utc_ms: i64,
        monotonic_ms: u64,
        current_time: LocalTimeFacts,
    ) -> Vec<CollectorEvent> {
        let completed_keys = self
            .buckets
            .keys()
            .filter(|key| {
                key.local_time.minute_started_at_utc_ms < current_time.minute_started_at_utc_ms
            })
            .cloned()
            .collect::<Vec<_>>();
        let mut minutes = Vec::with_capacity(completed_keys.len());
        let mut daily_keys = BTreeMap::<(String, i32), BTreeMap<(u16, u64), u64>>::new();
        for key in completed_keys {
            let counts = self
                .buckets
                .remove(&key)
                .expect("completed input bucket disappeared");
            if !counts.key_counts.is_empty() {
                let day = daily_keys
                    .entry((
                        key.local_time.local_date(),
                        key.local_time.timezone_offset_minutes,
                    ))
                    .or_default();
                for (physical_key, count) in &counts.key_counts {
                    let total = day.entry(*physical_key).or_default();
                    *total = total.saturating_add(*count);
                }
            }
            minutes.push(collector_event::Body::InputMinute(input_minute(
                key, counts,
            )));
        }
        let events = daily_keys
            .into_iter()
            .flat_map(|((local_date, timezone_offset_minutes), keys)| {
                daily_key_counts(&local_date, timezone_offset_minutes, &keys)
            })
            .chain(minutes)
            .map(|body| CollectorEvent {
                observed_at_utc_ms,
                monotonic_ms,
                body: Some(body),
            })
            .collect();
        if self.buckets.keys().all(|key| {
            key.local_time.minute_started_at_utc_ms >= current_time.minute_started_at_utc_ms
        }) {
            self.overflowed = false;
            self.overflow_reported = false;
        }
        events
    }
}

fn input_gap(
    started_at_utc_ms: i64,
    ended_at_utc_ms: i64,
    monotonic_ms: u64,
    reason: MonitoringGapReason,
) -> CollectorEvent {
    CollectorEvent {
        observed_at_utc_ms: ended_at_utc_ms,
        monotonic_ms,
        body: Some(collector_event::Body::MonitoringGap(MonitoringGap {
            started_at_utc_ms: started_at_utc_ms.min(ended_at_utc_ms),
            reason: reason as i32,
            ended_at_utc_ms: None,
        })),
    }
}

/// The span a lost input hook left uncounted, reported at `now`. The clock may
/// have been set since it was measured.
fn missed_input_gap(missed: MissedInput, now: i64, monotonic_ms: u64) -> CollectorEvent {
    let ended_at_utc_ms = missed.ended_at_utc_ms.min(now);
    CollectorEvent {
        observed_at_utc_ms: now,
        monotonic_ms,
        body: Some(collector_event::Body::MonitoringGap(MonitoringGap {
            started_at_utc_ms: missed.started_at_utc_ms.min(ended_at_utc_ms),
            reason: MonitoringGapReason::InputInterrupted as i32,
            ended_at_utc_ms: Some(ended_at_utc_ms),
        })),
    }
}

/// A count as the protocol carries it. Nobody types four billion keys a minute.
fn wire_count(count: u64) -> u32 {
    u32::try_from(count).unwrap_or(u32::MAX)
}

/// The keys of one date, in as many events as their number takes.
fn daily_key_counts(
    local_date: &str,
    timezone_offset_minutes: i32,
    keys: &BTreeMap<(u16, u64), u64>,
) -> Vec<collector_event::Body> {
    let keys = keys
        .iter()
        .map(|((scan_code, keyboard_layout), count)| PhysicalKeyCount {
            scan_code: u32::from(*scan_code),
            keyboard_layout: *keyboard_layout,
            count: wire_count(*count),
        })
        .collect::<Vec<_>>();
    keys.chunks(MAX_KEY_COUNTS)
        .map(|keys| {
            collector_event::Body::DailyKeyCounts(DailyKeyCounts {
                local_date: local_date.to_owned(),
                timezone_offset_minutes,
                key_counts: keys.to_vec(),
            })
        })
        .collect()
}

fn input_minute(key: InputBucketKey, counts: InputBucketCounts) -> InputMinute {
    InputMinute {
        anonymous_only: key.anonymous_only,
        minute_started_at_utc_ms: if key.anonymous_only {
            0
        } else {
            key.local_time.minute_started_at_utc_ms
        },
        timezone_offset_minutes: key.local_time.timezone_offset_minutes,
        local_date: key.local_time.local_date(),
        focused_application_identity: key
            .focused_application_identity
            .map(|identity| identity.to_string()),
        keyboard_count: wire_count(counts.keyboard_count),
        left_click_count: wire_count(counts.left_click_count),
        middle_click_count: wire_count(counts.middle_click_count),
        right_click_count: wire_count(counts.right_click_count),
        key_counts: Vec::new(),
    }
}

fn window_identities(
    windows: &[timelens_observer::WindowObservation],
) -> input_identity::InputIdentities {
    input_identity::InputIdentities::from_windows(windows)
}

fn local_time_facts(utc_ms: i64) -> Result<LocalTimeFacts> {
    let mut information = TIME_ZONE_INFORMATION::default();
    // SAFETY: `information` is a live out value.
    let zone_id = unsafe { GetTimeZoneInformation(&mut information) };
    if zone_id == TIME_ZONE_ID_INVALID {
        bail!("Windows could not resolve the current time-zone offset");
    }
    let seasonal_bias = match zone_id {
        1 => information.StandardBias,
        2 => information.DaylightBias,
        _ => 0,
    };
    let timezone_offset_minutes = information
        .Bias
        .checked_add(seasonal_bias)
        .and_then(|bias| bias.checked_neg())
        .context("Windows time-zone offset overflow")?;
    let local_ms = utc_ms
        .checked_add(i64::from(timezone_offset_minutes) * MINUTE_MS)
        .context("local input timestamp overflow")?;
    let (year, month, day) = civil_from_days(local_ms.div_euclid(86_400_000));
    Ok(LocalTimeFacts {
        minute_started_at_utc_ms: utc_ms.div_euclid(MINUTE_MS) * MINUTE_MS,
        timezone_offset_minutes,
        year,
        month,
        day,
    })
}

fn civil_from_days(days_since_unix_epoch: i64) -> (i32, u32, u32) {
    let shifted = days_since_unix_epoch + 719_468;
    let era = if shifted >= 0 {
        shifted
    } else {
        shifted - 146_096
    } / 146_097;
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    year += i64::from(month <= 2);
    (year as i32, month as u32, day as u32)
}

/// The timestamp to use for the next event of a run whose latest event was at
/// `last_utc_ms`, or `None` when the clock moved back too far to continue the run.
fn continue_run_clock(last_utc_ms: i64, now: i64) -> Option<i64> {
    if now >= last_utc_ms {
        Some(now)
    } else if last_utc_ms - now <= CLOCK_ROLLBACK_TOLERANCE_MS {
        Some(last_utc_ms)
    } else {
        None
    }
}

fn unix_time_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

fn observe_window_events(duration: Duration) -> Result<()> {
    let mut observer = WindowObserver::new().context("failed to initialize window observation")?;
    let monitor = WinEventMonitor::new().context("failed to install Windows event hooks")?;
    let started = Instant::now();
    let mut triggers = 0_u64;
    let mut opened = 0_u64;
    let mut updated = 0_u64;
    let mut closed = 0_u64;

    let initial = observer
        .reconcile_transitions()
        .context("failed to reconcile the initial Windows desktop")?;
    count_transitions(&initial.transitions, &mut opened, &mut updated, &mut closed);

    while let Some(remaining) = duration.checked_sub(started.elapsed()) {
        if remaining.is_zero() {
            break;
        }
        if monitor.wait_for_change(remaining.min(Duration::from_secs(1))) {
            triggers += 1;
            let result = observer
                .reconcile_transitions()
                .context("failed to reconcile a Windows event")?;
            count_transitions(&result.transitions, &mut opened, &mut updated, &mut closed);
        }
    }

    println!(
        "window event observation ok: triggers={triggers} opened={opened} updated={updated} closed={closed}"
    );
    Ok(())
}

fn count_transitions(
    transitions: &[timelens_observer::WindowTransition],
    opened: &mut u64,
    updated: &mut u64,
    closed: &mut u64,
) {
    for transition in transitions {
        match transition.kind {
            WindowTransitionKind::Opened => *opened += 1,
            WindowTransitionKind::Updated => *updated += 1,
            WindowTransitionKind::Closed => *closed += 1,
        }
    }
}

fn observe_windows_once() -> Result<()> {
    let mut observer = WindowObserver::new().context("failed to initialize window observation")?;
    let observations = observer
        .reconcile()
        .context("failed to reconcile the current Windows desktop")?;
    let focused = observations.iter().filter(|window| window.focused).count();
    if focused > 1 {
        bail!("window observation returned {focused} focused windows; Windows allows at most one");
    }
    if observations
        .iter()
        .any(|window| window.application_identity.is_empty())
    {
        bail!("window observation returned an empty application identity");
    }
    let applications = observations
        .iter()
        .map(|window| window.application_identity.as_str())
        .collect::<HashSet<_>>()
        .len();
    let displayed = observations
        .iter()
        .filter(|window| window.displayed)
        .count();
    let background = observations.len() - displayed;
    let virtual_desktop_unknown = observations
        .iter()
        .filter(|window| window.on_current_virtual_desktop.is_none())
        .count();
    println!(
        "window observation ok: windows={} applications={applications} displayed={displayed} focused={focused} background={background} virtual_desktop_unknown={virtual_desktop_unknown}",
        observations.len()
    );
    Ok(())
}

fn probe(pipe_name: &str) -> Result<timelens_ipc::HandshakeReport> {
    run_client_probe(pipe_name, CORE_NAMES)
        .context("collector could not authenticate the Timelens core")
}

#[derive(Default)]
struct Options {
    handshake_once: bool,
    observe_window_events: Option<Duration>,
    observe_windows_once: bool,
    pipe_name: Option<String>,
    data_directory: Option<PathBuf>,
    /// The user-chosen installation directory of the core, set by the collector
    /// task when the collector is installed in its own protected directory.
    core_directory: Option<PathBuf>,
}

impl Options {
    /// Whether this run has its own dataset or pipe, apart from the installed core.
    fn isolated(&self) -> bool {
        self.data_directory.is_some()
            || self.pipe_name.is_some()
            || env::var_os("TIMELENS_DATA_DIR").is_some()
    }

    fn parse(arguments: impl IntoIterator<Item = std::ffi::OsString>) -> Result<Self> {
        let mut options = Self::default();
        let mut arguments = arguments.into_iter();
        while let Some(argument) = arguments.next() {
            match argument.to_string_lossy().as_ref() {
                "--background" => {}
                "--handshake-once" => options.handshake_once = true,
                "--observe-window-events-seconds" => {
                    let seconds = arguments
                        .next()
                        .context("--observe-window-events-seconds requires a value")?
                        .to_string_lossy()
                        .parse::<u64>()
                        .context("--observe-window-events-seconds must be an integer")?;
                    options.observe_window_events = Some(Duration::from_secs(seconds));
                }
                "--observe-windows-once" => options.observe_windows_once = true,
                "--pipe-name" => {
                    options.pipe_name = Some(
                        arguments
                            .next()
                            .context("--pipe-name requires a value")?
                            .to_string_lossy()
                            .into_owned(),
                    );
                }
                "--data-dir" => {
                    options.data_directory = Some(PathBuf::from(
                        arguments.next().context("--data-dir requires a value")?,
                    ));
                }
                "--core-dir" => {
                    let path =
                        PathBuf::from(arguments.next().context("--core-dir requires a value")?);
                    if !path.is_absolute() {
                        bail!("--core-dir must be absolute: {}", path.display());
                    }
                    options.core_directory = Some(path);
                }
                unknown => bail!("unknown argument: {unknown}"),
            }
        }
        Ok(options)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use timelens_observer::{InputSample, WindowObservation};

    #[test]
    fn maps_an_observer_transition_without_content_fields() {
        let transition = ObserverWindowTransition {
            kind: WindowTransitionKind::Opened,
            observed_at_utc_ms: 1_700_000_000_000,
            monotonic_ms: 25,
            window: WindowObservation {
                window_id: 100,
                process_id: 200,
                process_started_at_100ns: 300,
                application_identity: "path:c:\\apps\\sample.exe".to_owned(),
                identity_source: ObserverIdentitySource::ExecutablePath,
                executable_path: Some(r"C:\Apps\Sample.exe".to_owned()),
                app_user_model_id: None,
                package_identity: None,
                displayed: true,
                focused: true,
                on_current_virtual_desktop: Some(true),
                virtual_desktop_id: Some("desktop".to_owned()),
            },
        };

        let event = protocol_event(&transition);
        assert_eq!(event.observed_at_utc_ms, transition.observed_at_utc_ms);
        let Some(collector_event::Body::WindowTransition(mapped)) = event.body else {
            panic!("window transition body was not mapped");
        };
        assert_eq!(mapped.kind, ProtocolWindowTransitionKind::Opened as i32);
        assert_eq!(
            mapped.window.unwrap().application_identity,
            transition.window.application_identity
        );
    }

    #[test]
    fn maps_every_identity_source_explicitly() {
        assert_eq!(
            protocol_identity_source(ObserverIdentitySource::ExecutablePath),
            ProtocolIdentitySource::ExecutablePath
        );
        assert_eq!(
            protocol_identity_source(ObserverIdentitySource::Package),
            ProtocolIdentitySource::Package
        );
        assert_eq!(
            protocol_identity_source(ObserverIdentitySource::ProcessAppUserModelId),
            ProtocolIdentitySource::ProcessAppUserModelId
        );
        assert_eq!(
            protocol_identity_source(ObserverIdentitySource::WindowAppUserModelId),
            ProtocolIdentitySource::WindowAppUserModelId
        );
    }

    #[test]
    fn input_aggregator_seals_only_completed_minutes_with_app_attribution() {
        let minute = local_time_facts(1_700_000_040_000).unwrap();
        let identities = HashMap::from([(42, "path:c:\\apps\\focused.exe".to_owned())]);
        let mut aggregator = InputAggregator::default();
        aggregator
            .add(
                InputDrain {
                    samples: vec![
                        InputSample {
                            minute_started_at_utc_ms: minute.minute_started_at_utc_ms,
                            window_id: 42,
                            window_process_id: 0,
                            owned: false,
                            kind: InputSampleKind::Keyboard {
                                scan_code: 0x1e,
                                keyboard_layout: 0x0804_0804,
                            },
                            count: 3,
                        },
                        InputSample {
                            minute_started_at_utc_ms: minute.minute_started_at_utc_ms,
                            window_id: 42,
                            window_process_id: 0,
                            owned: false,
                            kind: InputSampleKind::Mouse(MouseButton::Left),
                            count: 2,
                        },
                        InputSample {
                            minute_started_at_utc_ms: minute.minute_started_at_utc_ms,
                            window_id: 42,
                            window_process_id: 0,
                            owned: false,
                            kind: InputSampleKind::Mouse(MouseButton::Middle),
                            count: 1,
                        },
                    ],
                    overflowed: false,
                },
                &identities,
            )
            .unwrap();

        assert!(
            aggregator
                .take_completed(1_700_000_070_000, 30_000, minute)
                .is_empty()
        );
        // The open minute previews keys by position, without their layout,
        // only when asked to.
        assert!(aggregator.live(minute, false).key_counts.is_empty());
        let live = aggregator.live(minute, true);
        assert_eq!(
            live.minute_started_at_utc_ms,
            minute.minute_started_at_utc_ms
        );
        assert_eq!(live.local_date, minute.local_date());
        assert_eq!(
            (
                live.keyboard_count,
                live.left_click_count,
                live.middle_click_count
            ),
            (3, 2, 1)
        );
        assert_eq!(
            live.key_counts,
            [PhysicalKeyCount {
                scan_code: 0x1e,
                keyboard_layout: 0,
                count: 3
            }]
        );
        let next_minute = LocalTimeFacts {
            minute_started_at_utc_ms: minute.minute_started_at_utc_ms + MINUTE_MS,
            ..minute
        };
        let events = aggregator.take_completed(1_700_000_100_000, 60_000, next_minute);
        assert_eq!(events.len(), 2);
        // A sealed minute leaves the preview empty.
        let live = aggregator.live(next_minute, true);
        assert_eq!(live.keyboard_count + live.left_click_count, 0);
        assert!(live.key_counts.is_empty());
        // The keys leave without the minute and the application they belong to.
        let Some(collector_event::Body::DailyKeyCounts(keys)) = &events[0].body else {
            panic!("the keys were not emitted");
        };
        assert_eq!(
            keys,
            &DailyKeyCounts {
                local_date: minute.local_date(),
                timezone_offset_minutes: minute.timezone_offset_minutes,
                key_counts: vec![PhysicalKeyCount {
                    scan_code: 0x1e,
                    keyboard_layout: 0x0804_0804,
                    count: 3,
                }],
            }
        );
        let Some(collector_event::Body::InputMinute(bucket)) = &events[1].body else {
            panic!("completed input bucket was not emitted");
        };
        assert_eq!(
            bucket.focused_application_identity.as_deref(),
            Some("path:c:\\apps\\focused.exe")
        );
        assert_eq!(
            bucket.minute_started_at_utc_ms,
            minute.minute_started_at_utc_ms
        );
        assert_eq!(bucket.local_date, minute.local_date());
        assert_eq!(bucket.keyboard_count, 3);
        assert_eq!(bucket.left_click_count, 2);
        assert_eq!(bucket.middle_click_count, 1);
        assert_eq!(bucket.right_click_count, 0);
        assert!(bucket.key_counts.is_empty());
    }

    #[test]
    fn keys_of_all_applications_add_up_by_date_in_events_the_protocol_takes() {
        let minute = local_time_facts(1_700_000_040_000).unwrap();
        let identities =
            HashMap::from([(1, "path:c:\\a.exe".into()), (2, "path:c:\\b.exe".into())]);
        let mut aggregator = InputAggregator::default();
        // Two applications share one key, and together use more than fit one event.
        let samples = (0..700_u64)
            .flat_map(|layout| [(1, layout), (2, layout + 699)])
            .map(|(window_id, keyboard_layout)| InputSample {
                minute_started_at_utc_ms: minute.minute_started_at_utc_ms,
                window_id,
                window_process_id: 0,
                owned: false,
                kind: InputSampleKind::Keyboard {
                    scan_code: 0x1e,
                    keyboard_layout,
                },
                count: 1,
            })
            .collect();
        let drain = InputDrain {
            samples,
            overflowed: false,
        };
        aggregator.add(drain, &identities).unwrap();
        let (_, events) = aggregator.seal(1_700_000_070_000, 1).unwrap();
        let keys = events
            .iter()
            .filter_map(|event| match &event.body {
                Some(collector_event::Body::DailyKeyCounts(keys)) => Some(&keys.key_counts),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            keys.iter().map(|keys| keys.len()).collect::<Vec<_>>(),
            [MAX_KEY_COUNTS, 1399 - MAX_KEY_COUNTS]
        );
        let total = keys.iter().flat_map(|keys| keys.iter());
        assert_eq!(total.map(|key| key.count).sum::<u32>(), 1400);
        assert_eq!(events.len(), 4);
    }

    #[test]
    fn a_run_clock_absorbs_small_backward_steps_and_restarts_on_large_ones() {
        assert_eq!(continue_run_clock(10_000, 12_000), Some(12_000));
        assert_eq!(continue_run_clock(10_000, 10_000), Some(10_000));
        assert_eq!(
            continue_run_clock(10_000, 10_000 - CLOCK_ROLLBACK_TOLERANCE_MS),
            Some(10_000)
        );
        assert_eq!(
            continue_run_clock(10_000, 10_000 - CLOCK_ROLLBACK_TOLERANCE_MS - 1),
            None
        );
    }

    #[test]
    fn input_counted_just_before_the_clock_went_back_is_kept_and_a_loss_is_a_gap() {
        let minute = 1_700_000_040_000;
        let identities = HashMap::from([(42, "path:c:\\apps\\focused.exe".to_owned())]);
        let sealed_at = |now: i64, overflowed: bool| {
            let mut aggregator = InputAggregator::default();
            let click = InputSample {
                minute_started_at_utc_ms: minute,
                window_id: 42,
                window_process_id: 0,
                owned: false,
                kind: InputSampleKind::Mouse(MouseButton::Left),
                count: 1,
            };
            let drain = InputDrain {
                samples: vec![click],
                overflowed,
            };
            aggregator.add(drain, &identities).unwrap();
            let (at, events) = aggregator.seal(now, 90_000).unwrap();
            assert!(aggregator.buckets.is_empty());
            assert!(events.iter().all(|event| event.observed_at_utc_ms == at));
            let told = events
                .iter()
                .map(|event| match &event.body {
                    Some(collector_event::Body::InputMinute(sealed)) => {
                        assert_eq!(sealed.minute_started_at_utc_ms, minute);
                        assert!(minute < at);
                        None
                    }
                    Some(collector_event::Body::MonitoringGap(gap)) => {
                        assert!(gap.started_at_utc_ms <= at);
                        MonitoringGapReason::try_from(gap.reason).ok()
                    }
                    _ => panic!("unexpected event"),
                })
                .collect::<Vec<_>>();
            (at, told)
        };
        // The minute is over, or in progress.
        assert_eq!(
            sealed_at(minute + 70_000, false),
            (minute + 70_000, vec![None])
        );
        assert_eq!(sealed_at(minute + 1, false), (minute + 1, vec![None]));
        // The run last reported just before the minute began, then the clock went back.
        assert_eq!(sealed_at(minute, false), (minute + 1, vec![None]));
        assert_eq!(sealed_at(minute - 900, false), (minute + 1, vec![None]));
        // A clock that was far ahead for a moment does not move the run there.
        let far = minute - 3_600_000;
        assert_eq!(
            sealed_at(far, false),
            (far, vec![Some(MonitoringGapReason::InputInterrupted)])
        );
        // What did not fit the buffers is a gap here too.
        assert_eq!(
            sealed_at(minute + 1, true),
            (
                minute + 1,
                vec![Some(MonitoringGapReason::InputOverflow), None]
            )
        );
    }

    fn system_event(at: i64) -> CollectorEvent {
        CollectorEvent {
            observed_at_utc_ms: at,
            monotonic_ms: at as u64,
            body: Some(collector_event::Body::SystemInterval(
                timelens_ipc::SystemInterval {
                    kind: "active".into(),
                    started_utc_ms: at,
                    duration_ms: 0,
                    timezone_offset_minutes: 0,
                },
            )),
        }
    }

    #[test]
    fn a_full_spool_keeps_the_newest_runs_and_the_current_one_goes_on() {
        let directory = tempfile::tempdir().unwrap();
        let spool = Arc::new(Mutex::new(
            PendingSpool::open_sized(directory.path(), 64 * 1024).unwrap(),
        ));
        let (wake, _woken) = mpsc::channel();
        let current = CurrentSnapshot {
            windows: &[],
            tray: &[],
        };
        let mut runs = Vec::new();
        for run in 0..3_u8 {
            let mut id = vec![run; 16];
            let mut sequence = 1;
            let events = (0..600)
                .map(|event| system_event(1_000_000 * (i64::from(run) + 1) + event))
                .collect::<Vec<_>>();
            queue_events(&spool, &wake, &mut id, &mut sequence, &events, current).unwrap();
            // The run was not replaced: nothing of it was lost.
            assert_eq!((id[0], sequence), (run, 601));
            runs.push(id);
        }
        let mut spool = spool.lock().unwrap();
        let (gap, id) = spool.front().unwrap().unwrap();
        assert_eq!(gap.events.len(), 1);
        let Some(collector_event::Body::MonitoringGap(lost)) = &gap.events[0].body else {
            panic!("the lost time is not a gap");
        };
        assert_eq!(lost.reason, MonitoringGapReason::BufferOverflow as i32);
        assert_eq!(lost.started_at_utc_ms, 1_000_000);
        assert!(spool.pop(id).unwrap());
        // What is left are whole runs, up to the last event of the newest.
        let mut expected = None::<(Vec<u8>, u64)>;
        let mut last = 0;
        while let Some((batch, id)) = spool.front().unwrap() {
            match &expected {
                Some((run, next)) if *run == batch.collector_run_id => {
                    assert_eq!(batch.first_sequence, *next);
                }
                _ => assert_eq!(batch.first_sequence, 1),
            }
            expected = Some((
                batch.collector_run_id.clone(),
                batch.last_sequence().unwrap() + 1,
            ));
            last = batch.events.last().unwrap().observed_at_utc_ms;
            assert!(spool.pop(id).unwrap());
        }
        assert_eq!(expected.unwrap(), (runs[2].clone(), 601));
        assert_eq!(last, 3_000_599);
    }

    #[test]
    fn a_run_that_fills_the_spool_alone_starts_over_with_a_gap() {
        let directory = tempfile::tempdir().unwrap();
        let spool = Arc::new(Mutex::new(
            PendingSpool::open_sized(directory.path(), 16 * 1024).unwrap(),
        ));
        let (wake, _woken) = mpsc::channel();
        let (mut id, mut sequence) = (vec![1; 16], 1);
        for event in 0..1_000 {
            let current = CurrentSnapshot {
                windows: &[],
                tray: &[],
            };
            let event = system_event(1_000 + event);
            queue_events(&spool, &wake, &mut id, &mut sequence, &[event], current).unwrap();
            if id != [1; 16] {
                break;
            }
        }
        assert_ne!(id, [1; 16]);
        let front = spool.lock().unwrap().front().unwrap().unwrap().0;
        let Some(collector_event::Body::MonitoringGap(lost)) = &front.events[0].body else {
            panic!("the lost time is not a gap");
        };
        assert_eq!(lost.started_at_utc_ms, 1_000);
    }

    /// A spool full of old runs, and the events of the last one.
    fn full_spool(directory: &std::path::Path) -> Arc<Mutex<PendingSpool>> {
        let mut spool = PendingSpool::open_sized(directory, 32 * 1024).unwrap();
        for run in 1.. {
            for sequence in 1..=8 {
                let batch = EventBatch {
                    collector_run_id: vec![run; 16],
                    first_sequence: sequence,
                    events: vec![system_event(i64::from(run) * 1_000 + sequence as i64)],
                };
                if !spool.push(&batch).unwrap() {
                    return Arc::new(Mutex::new(spool));
                }
            }
        }
        unreachable!()
    }

    #[test]
    fn a_full_spool_that_cannot_be_read_for_a_moment_loses_one_run_and_not_all() {
        let directory = tempfile::tempdir().unwrap();
        let spool = full_spool(directory.path());
        let waiting = spool.lock().unwrap().len();
        spool.lock().unwrap().failing_reads = MAKE_ROOM_RETRIES;
        let (wake, _woken) = mpsc::channel();
        let nothing = CurrentSnapshot {
            windows: &[],
            tray: &[],
        };
        let (mut id, mut sequence) = (vec![99; 16], 1);
        let event = system_event(900_000);
        queue_events(&spool, &wake, &mut id, &mut sequence, &[event], nothing).unwrap();
        assert_eq!((id, sequence), (vec![99; 16], 2));
        // Eight batches went; one gap and the new batch came.
        assert_eq!(spool.lock().unwrap().len(), waiting - 6);
    }

    #[test]
    fn a_batch_that_cannot_be_written_for_a_moment_is_stored_once() {
        let directory = tempfile::tempdir().unwrap();
        let nothing = CurrentSnapshot {
            windows: &[],
            tray: &[],
        };
        let (wake, _woken) = mpsc::channel();
        let open = || PendingSpool::open_sized(directory.path(), 32 * 1024).unwrap();
        let spool = Arc::new(Mutex::new(open()));
        let (mut id, mut sequence) = (vec![99; 16], 1);
        for (at, failing) in [(1, 0), (2, 1), (3, MAKE_ROOM_RETRIES)] {
            spool.lock().unwrap().failing_commits = failing;
            queue_events(
                &spool,
                &wake,
                &mut id,
                &mut sequence,
                &[system_event(at)],
                nothing,
            )
            .unwrap();
        }
        assert_eq!((id, sequence), (vec![99; 16], 4));
        drop(spool);
        let mut spool = open();
        for sequence in 1..=3 {
            let (batch, front) = spool.front().unwrap().unwrap();
            assert_eq!(batch.first_sequence, sequence);
            assert!(spool.pop(front).unwrap());
        }
        assert!(spool.is_empty());
    }

    #[test]
    fn a_new_run_starts_even_when_a_full_spool_cannot_be_read_at_all() {
        let directory = tempfile::tempdir().unwrap();
        let tray = (1..=40)
            .map(|process_id| TrayPresence {
                application_identity: format!("fixture-{process_id}"),
                process_id,
                process_started_at_100ns: 1,
            })
            .collect::<Vec<_>>();
        let current = CurrentSnapshot {
            windows: &[],
            tray: &tray,
        };
        // Reads fail for good, or work again just as everything is dropped.
        for (failing, gap) in [(u32::MAX, false), (MAKE_ROOM_RETRIES + 1, true)] {
            let spool = full_spool(directory.path());
            spool.lock().unwrap().failing_reads = failing;
            let (mut id, mut sequence) = (vec![99; 16], 7);
            queue_restart_snapshot(&spool, &mut id, &mut sequence, None, 900_000, 1, current)
                .unwrap();
            assert_ne!(id, [99; 16]);
            assert_eq!(sequence, 41 + u64::from(gap));
            let mut pending = spool.lock().unwrap();
            pending.failing_reads = 0;
            let mut next = 1;
            while let Some((batch, front)) = pending.front().unwrap() {
                assert_eq!((&batch.collector_run_id, batch.first_sequence), (&id, next));
                if next == 1 {
                    let first = &batch.events[0].body;
                    assert_eq!(
                        matches!(first, Some(collector_event::Body::MonitoringGap(lost))
                        if lost.started_at_utc_ms == 1_001),
                        gap
                    );
                }
                next = batch.last_sequence().unwrap() + 1;
                assert!(pending.pop(front).unwrap());
            }
            assert_eq!(next, sequence);
            drop(pending);
            // The next round starts from an empty file.
            drop(spool);
            std::fs::remove_file(directory.path().join(spool::SPOOL_FILE_NAME)).unwrap();
        }
    }

    #[test]
    fn a_missed_span_never_reaches_past_its_report() {
        let missed = MissedInput {
            started_at_utc_ms: 5_000,
            ended_at_utc_ms: 8_000,
        };
        for (now, span) in [
            (9_000, (5_000, 8_000)),
            (7_000, (5_000, 7_000)),
            (4_000, (4_000, 4_000)),
        ] {
            let Some(collector_event::Body::MonitoringGap(gap)) =
                missed_input_gap(missed, now, 1).body
            else {
                unreachable!()
            };
            assert_eq!((gap.started_at_utc_ms, gap.ended_at_utc_ms.unwrap()), span);
        }
    }

    #[test]
    fn civil_date_conversion_handles_epoch_leap_day_and_pre_epoch() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_782), (2024, 2, 29));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
    }

    #[test]
    fn batched_resolution_shares_identity_and_rechecks_changed_privacy() {
        let mut ids = HashMap::new();
        ids.insert(10, "path:c:\\fixture\\app.exe".to_owned());
        let identities = input_identity::InputIdentities::for_test(&ids);
        let sample = timelens_observer::InputSample {
            minute_started_at_utc_ms: 60_000,
            window_id: 10,
            window_process_id: 0,
            owned: false,
            kind: InputSampleKind::Keyboard {
                scan_code: 0x1e,
                keyboard_layout: 0x409,
            },
            count: 3,
        };
        let mut input = InputAggregator::default();
        let mut policy = timelens_ipc::privacy::Policy::default();
        let shared = Arc::clone(identities.resolve(&sample, &policy).identity.unwrap());
        input
            .add_private(
                InputDrain {
                    samples: vec![sample; 256],
                    overflowed: false,
                },
                &identities,
                &policy,
                false,
            )
            .unwrap();
        let key = input.buckets.keys().next().unwrap();
        assert!(Arc::ptr_eq(
            &shared,
            key.focused_application_identity.as_ref().unwrap()
        ));
        policy.input.insert(ids[&10].clone());
        input
            .add_private(
                InputDrain {
                    samples: vec![sample],
                    overflowed: false,
                },
                &identities,
                &policy,
                false,
            )
            .unwrap();
        let events = input.take_completed(120_000, 1, local_time_facts(120_000).unwrap());
        let minutes = events
            .iter()
            .filter_map(|event| match &event.body {
                Some(collector_event::Body::InputMinute(minute)) => Some(minute),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            minutes
                .iter()
                .map(|minute| minute.keyboard_count)
                .sum::<u32>(),
            771
        );
        let anonymous = minutes.iter().find(|minute| minute.anonymous_only).unwrap();
        assert_eq!(anonymous.keyboard_count, 3);
        assert!(anonymous.key_counts.is_empty());
        assert!(anonymous.focused_application_identity.is_none());
        let normal = minutes
            .iter()
            .find(|minute| !minute.anonymous_only)
            .unwrap();
        assert_eq!(normal.keyboard_count, 768);
        assert!(normal.key_counts.is_empty());
        // Which keys the excluded application got is never told.
        let keys = events
            .iter()
            .filter_map(|event| match &event.body {
                Some(collector_event::Body::DailyKeyCounts(keys)) => Some(&keys.key_counts),
                _ => None,
            })
            .flatten()
            .map(|key| key.count)
            .collect::<Vec<_>>();
        assert_eq!(keys, [768]);
    }

    #[test]
    fn input_buckets_keep_closed_window_samples_after_identity_cleanup() {
        let old = timelens_observer::WindowObservation {
            window_id: 10,
            process_id: 1,
            process_started_at_100ns: 1,
            identity_source: ObserverIdentitySource::ExecutablePath,
            application_identity: "old".into(),
            executable_path: None,
            app_user_model_id: None,
            package_identity: None,
            displayed: true,
            focused: true,
            on_current_virtual_desktop: Some(true),
            virtual_desktop_id: None,
        };
        let new = timelens_observer::WindowObservation {
            process_id: 2,
            process_started_at_100ns: 2,
            application_identity: "new".into(),
            ..old.clone()
        };
        let mut identities =
            input_identity::InputIdentities::from_windows(std::slice::from_ref(&old));
        identities.apply_transitions(&[
            ObserverWindowTransition {
                kind: WindowTransitionKind::Closed,
                observed_at_utc_ms: 60_000,
                monotonic_ms: 1,
                window: old,
            },
            ObserverWindowTransition {
                kind: WindowTransitionKind::Opened,
                observed_at_utc_ms: 60_000,
                monotonic_ms: 1,
                window: new,
            },
        ]);
        let sample = timelens_observer::InputSample {
            minute_started_at_utc_ms: 60_000,
            window_id: 10,
            window_process_id: 1,
            owned: false,
            kind: InputSampleKind::Mouse(MouseButton::Left),
            count: 3,
        };
        let mut input = InputAggregator::default();
        input
            .add_private(
                InputDrain {
                    samples: vec![
                        sample,
                        timelens_observer::InputSample {
                            window_process_id: 2,
                            owned: false,
                            count: 5,
                            ..sample
                        },
                    ],
                    overflowed: false,
                },
                &identities,
                &timelens_ipc::privacy::Policy::default(),
                false,
            )
            .unwrap();
        identities.settled();
        assert_eq!(identities.identity(&sample), None);
        let events = input.take_completed(120_000, 1, local_time_facts(120_000).unwrap());
        let counts = events
            .iter()
            .filter_map(|event| match &event.body {
                Some(collector_event::Body::InputMinute(minute)) => Some((
                    minute.focused_application_identity.as_deref().unwrap(),
                    minute.left_click_count,
                )),
                _ => None,
            })
            .collect::<BTreeMap<_, _>>();
        assert_eq!(counts, BTreeMap::from([("new", 5), ("old", 3)]));
    }
}
