//! The collection loop: observe windows and input, turn them into events, and queue
//! them in the spool for the delivery worker.

use std::{
    fs,
    path::PathBuf,
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

use anyhow::Result;
use timelens_ipc::{
    COLLECTOR_RESET_PAUSED_FILE, COLLECTOR_RESET_REQUEST_FILE, COLLECTOR_STOP_REQUEST_FILE,
    COLLECTOR_STOP_SHUTDOWN, CollectorEvent, MonitoringGapReason, SingleInstanceGuard,
    TrayTransition as ProtocolTrayTransition, TrayTransitionKind as ProtocolTrayTransitionKind,
    WindowTransition as ProtocolWindowTransition,
    WindowTransitionKind as ProtocolWindowTransitionKind, collector_event, new_collector_run_id,
};
use timelens_observer::{InputMonitor, TrayPresence, WinEventMonitor, WindowObservation};

use crate::{
    CORE_NAMES, CurrentSnapshot, InputAggregator, MINUTE_MS, RECONCILE_INTERVAL,
    RESET_POLL_INTERVAL, RESET_REQUEST_TIMEOUT, acknowledge_collector_reset, collection,
    continue_run_clock,
    delivery::{
        DeliveryFaults, Wake, delivery_fault_pending, repair_delivery_fault, spawn_delivery_worker,
    },
    event_wait, input_gap, input_identity, live, local_time_facts, missed_input_gap,
    observer_tray_seed, protocol_window, publish_collection, queue_events, queue_restart_snapshot,
    save_tray_state,
    spool::{PendingSpool, RunLength},
    suspend, unix_time_ms, window_identities,
};

/// How long a stopping collector waits for the core to take what is still spooled.
const STOP_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

/// Which open windows and tray applications a new run starts from, should queuing
/// overflow the spool.
#[derive(Clone, Copy)]
enum Snapshot {
    /// What collection currently shows.
    Current,
    /// Nothing: the run is ending, or it has not observed anything yet.
    Empty,
}

/// Everything the collection loop keeps between steps. Each step of a pass is one
/// method; [`CollectorLoop::run`] only puts them in order.
pub(crate) struct CollectorLoop {
    data_directory: PathBuf,
    reset_request_path: PathBuf,
    reset_paused_path: PathBuf,
    spool: Arc<Mutex<PendingSpool>>,
    delivery_wake: mpsc::Sender<Wake>,
    delivery_faults: DeliveryFaults,
    live: live::LivePreview,
    collector_run_id: Vec<u8>,
    next_sequence: u64,
    /// What the observer last reported, before the collection policy applies.
    raw: Arc<Vec<WindowObservation>>,
    raw_tray: Arc<Vec<TrayPresence>>,
    /// The latest time this run has reported; its timestamps never go backwards.
    last_now: i64,
    filter: collection::Filter,
    input: InputAggregator,
    identities: input_identity::InputIdentities,
    last_reconcile: timelens_observer::PollInterval,
    _suspend_notices: Option<suspend::Notices>,
    // Fields drop in declaration order. These three come last, in the reverse of
    // the order they were created, so that the observer's COM apartment is the
    // last thing released, as it was when they were locals of one function.
    input_monitor: InputMonitor,
    monitor: WinEventMonitor,
    observer: timelens_observer::WindowObserver,
}

impl CollectorLoop {
    /// Opens the observers and the spool, starts delivery, and queues the windows
    /// and tray applications open at start.
    pub(crate) fn start(pipe_name: &str, data_directory: PathBuf) -> Result<Self> {
        let mut observer = timelens_observer::WindowObserver::new()?;
        let monitor = WinEventMonitor::new()?;
        let input_monitor = InputMonitor::new()?;
        let reset_request_path = data_directory.join(COLLECTOR_RESET_REQUEST_FILE);
        let reset_paused_path = data_directory.join(COLLECTOR_RESET_PAUSED_FILE);
        if reset_paused_path.exists() && !reset_request_path.exists() {
            fs::remove_file(&reset_paused_path)?;
        }
        let pending = PendingSpool::open_or_quarantine(&data_directory)?;
        // Same fallback as `Filter`: an unreadable policy collects nothing rather than
        // stopping the collector.
        let policy = timelens_ipc::privacy::Policy::load(&data_directory).unwrap_or_else(|error| {
            eprintln!("collection policy is unreadable; collection stays paused: {error:#}");
            timelens_ipc::privacy::Policy {
                paused: true,
                ..Default::default()
            }
        });
        let saved_tray = pending.load_tray_state().unwrap_or_else(|error| {
            eprintln!("collector tray restart state is unreadable; starting without it: {error:#}");
            Vec::new()
        });
        let seeds = saved_tray
            .into_iter()
            .filter(|t| !policy.paused && !policy.activity.contains(&t.application_identity))
            .filter_map(|transition| {
                observer_tray_seed(transition)
                    .inspect_err(|error| eprintln!("skipping a saved tray application: {error:#}"))
                    .ok()
            });
        observer.seed_tray_presence(seeds);
        let spool = Arc::new(Mutex::new(pending));
        let (delivery_wake, delivery_faults) = spawn_delivery_worker(
            pipe_name.to_owned(),
            spool.clone(),
            reset_request_path.clone(),
            reset_paused_path.clone(),
        );
        let live = live::LivePreview::spawn(pipe_name.to_owned(), CORE_NAMES);
        let collector_run_id = new_collector_run_id()?;
        let raw = observer.reconcile_transitions()?.current;
        let raw_tray = observer.current_tray_presence();
        let (now, mono) = observer.timestamp();
        let filter = collection::Filter::new(&data_directory, now, mono);
        let identities = window_identities(&raw);
        let mut collector = Self {
            data_directory,
            reset_request_path,
            reset_paused_path,
            observer,
            monitor,
            input_monitor,
            spool,
            delivery_wake,
            delivery_faults,
            live,
            collector_run_id,
            next_sequence: 1,
            raw,
            raw_tray,
            last_now: now,
            filter,
            input: InputAggregator::default(),
            identities,
            last_reconcile: timelens_observer::PollInterval::new(RECONCILE_INTERVAL),
            _suspend_notices: suspend::Notices::listen(),
        };
        collector.publish(now, mono)?;
        Ok(collector)
    }

    /// Collects until the core asks the collector to stop.
    pub(crate) fn run(mut self) -> Result<()> {
        loop {
            self.repair_delivery()?;
            if let Some(shutdown) = self.take_stop_request()? {
                return self.stop(shutdown);
            }
            if self.reset_request_path.exists() {
                self.pause_for_reset()?;
                continue;
            }
            let (observed_now, mono) = self.wait_and_observe()?;
            let now = self.follow_clock(observed_now, mono)?;
            self.last_now = now;
            self.publish(now, mono)?;
            self.count_input(now, mono)?;
            self.split_long_run(now, mono)?;
        }
    }

    /// Repairs a fault the delivery worker reported, starting a new run if the
    /// current one was abandoned.
    fn repair_delivery(&mut self) -> Result<()> {
        if !delivery_fault_pending(&self.delivery_faults) {
            return Ok(());
        }
        if repair_delivery_fault(&self.spool, &self.delivery_faults, &self.collector_run_id)? {
            // The core closes the abandoned run and records the missing span as a
            // collector-restart gap when the new run's first batch arrives.
            let (now, mono) = self.observer.timestamp();
            self.last_now = now;
            queue_restart_snapshot(
                &self.spool,
                &mut self.collector_run_id,
                &mut self.next_sequence,
                None,
                now,
                mono,
                CurrentSnapshot {
                    windows: &self.filter.windows,
                    tray: &self.filter.tray,
                },
            )?;
        }
        let _ = self.delivery_wake.send(Wake::Now);
        Ok(())
    }

    /// Goes on as a new run, without a gap, once the current one has piled up
    /// undelivered. A full spool can only drop whole runs, so this decides how
    /// much of the oldest history it drops at a time.
    fn split_long_run(&mut self, now: i64, mono: u64) -> Result<()> {
        let length = lock(&self.spool)?.run_length(&self.collector_run_id);
        if !should_split(length, self.input.is_empty()) {
            return Ok(());
        }
        let offset = local_time_facts(now)?.timezone_offset_minutes;
        let ended = self.filter.split_system_interval(now, mono, offset);
        self.queue(&[ended], Snapshot::Current)?;
        // The new run has to begin when the old one ended even with nothing open.
        let opening = system_interval("active", now, mono)?;
        queue_restart_snapshot(
            &self.spool,
            &mut self.collector_run_id,
            &mut self.next_sequence,
            Some(opening),
            now,
            mono,
            CurrentSnapshot {
                windows: &self.filter.windows,
                tray: &self.filter.tray,
            },
        )
    }

    /// Whether the core asked the collector to stop, and whether that is because
    /// Windows is shutting down; the request is consumed.
    fn take_stop_request(&self) -> Result<Option<bool>> {
        let stop = self.data_directory.join(COLLECTOR_STOP_REQUEST_FILE);
        if !stop.is_file() {
            return Ok(None);
        }
        // An unreadable request is still a stop, but never claims a system end.
        let shutdown = fs::read(&stop).is_ok_and(|reason| is_shutdown_request(&reason));
        fs::remove_file(stop)?;
        Ok(Some(shutdown))
    }

    /// Ends the run: counts the last input, closes every open window and tray
    /// application, then gives delivery a moment to empty the spool. Only a
    /// Windows shutdown or restart records a system end marker; any other stop
    /// leaves the next run to record a collector restart gap.
    fn stop(mut self, shutdown: bool) -> Result<()> {
        self.drain_input()?;
        let missed = self.input_monitor.settle(self.last_now);
        // Nothing after this point is counted, so release the input hooks now.
        drop(self.input_monitor);
        let (now, mono) = self.observer.timestamp();
        // The final batch still belongs to this run, so it must not go backwards.
        let (now, mut events) = self.input.seal(now.max(self.last_now), mono)?;
        events.extend(
            missed
                .into_iter()
                .map(|missed| missed_input_gap(missed, now, mono)),
        );
        events.extend(self.filter.windows.iter().map(|w| CollectorEvent {
            observed_at_utc_ms: now,
            monotonic_ms: mono,
            body: Some(collector_event::Body::WindowTransition(
                ProtocolWindowTransition {
                    kind: ProtocolWindowTransitionKind::Closed as i32,
                    window: Some(protocol_window(w)),
                },
            )),
        }));
        events.extend(self.filter.tray.iter().map(|p| CollectorEvent {
            observed_at_utc_ms: now,
            monotonic_ms: mono,
            body: Some(collector_event::Body::TrayTransition(
                ProtocolTrayTransition {
                    kind: ProtocolTrayTransitionKind::Ended as i32,
                    application_identity: p.application_identity.clone(),
                    process_id: p.process_id,
                    process_started_at_100ns: p.process_started_at_100ns,
                },
            )),
        }));
        // Close the system state in progress so the time up to the stop stays observed.
        events.push(self.filter.current_system_interval(
            now,
            mono,
            local_time_facts(now)?.timezone_offset_minutes,
        ));
        if shutdown {
            events.push(system_interval("system_end", now, mono)?);
        }
        queue_events(
            &self.spool,
            &self.delivery_wake,
            &mut self.collector_run_id,
            &mut self.next_sequence,
            &events,
            CurrentSnapshot {
                windows: &[],
                tray: &[],
            },
        )?;
        save_tray_state(&self.spool, &[])?;
        // However long the core has been away, this is the last chance to reach it.
        let _ = self.delivery_wake.send(Wake::Now);
        let stopping = Instant::now();
        while stopping.elapsed() < STOP_DRAIN_TIMEOUT && !lock(&self.spool)?.is_empty() {
            thread::sleep(Duration::from_millis(50));
        }
        Ok(())
    }

    /// Holds still while the core clears data, then starts over with a new spool key
    /// and a new run from what is open now.
    fn pause_for_reset(&mut self) -> Result<()> {
        acknowledge_collector_reset(&self.reset_paused_path)?;
        let start = Instant::now();
        while self.reset_request_path.exists() {
            self.monitor.wait_for_change(RESET_POLL_INTERVAL);
            let _ = self.input_monitor.drain();
            // A core that went away mid-reset can no longer withdraw its request.
            if start.elapsed() >= RESET_REQUEST_TIMEOUT
                && let Ok(_absent_core) = SingleInstanceGuard::acquire_core()
            {
                fs::remove_file(&self.reset_request_path)?;
                break;
            }
        }
        lock(&self.spool)?.rotate_key()?;
        self.start_run()?;
        self.input = InputAggregator::default();
        self.raw = self.observer.reconcile_transitions()?.current;
        self.raw_tray = self.observer.current_tray_presence();
        self.identities = window_identities(&self.raw);
        let (now, mono) = self.observer.timestamp();
        self.last_now = now;
        self.filter = collection::Filter::new(&self.data_directory, now, mono);
        self.publish(now, mono)?;
        fs::remove_file(&self.reset_paused_path)?;
        self.last_reconcile.mark(Instant::now());
        Ok(())
    }

    /// Waits for window events, the next minute, a due reconcile or the live
    /// preview's next frame, then updates what the observer shows. Returns the
    /// observer's time afterwards.
    fn wait_and_observe(&mut self) -> Result<(i64, u64)> {
        let now = unix_time_ms();
        let until_minute =
            Duration::from_millis((MINUTE_MS - now.rem_euclid(MINUTE_MS)).max(1) as u64);
        let waiting_at = Instant::now();
        let tick = if self.live.wanted() {
            live::WAKE_INTERVAL
        } else {
            Duration::from_secs(1)
        };
        let deadline = waiting_at
            + until_minute
                .min(self.last_reconcile.remaining(waiting_at))
                .min(tick);
        let monitor = &self.monitor;
        let changes = event_wait::until(deadline, |remaining| monitor.wait_for_events(remaining));
        if changes.desktop_switched {
            self.input_monitor.interrupted();
        }
        self.filter.refresh(&self.data_directory);
        if changes.reconcile || self.last_reconcile.is_due(Instant::now()) {
            self.raw = self.observer.reconcile_transitions()?.current;
            self.raw_tray = self.observer.current_tray_presence();
            self.identities.reconcile(&self.raw);
            self.last_reconcile.mark(Instant::now());
        } else if !changes.events.is_empty() {
            let result = self.observer.apply_window_events(changes)?;
            self.identities.apply_transitions(&result.transitions);
            self.raw = result.current;
            self.raw_tray = self.observer.current_tray_presence();
        }
        Ok(self.observer.timestamp())
    }

    /// The time this pass reports at. A clock that moved back too far starts a new
    /// run, since the core rejects a run whose timestamps go backwards.
    fn follow_clock(&mut self, observed_now: i64, mono: u64) -> Result<i64> {
        if let Some(now) = continue_run_clock(self.last_now, observed_now) {
            return Ok(now);
        }
        eprintln!(
            "system clock moved back {} ms; starting a new collector run",
            self.last_now - observed_now
        );
        // Input counted so far is sealed into the old run first, at the last time
        // that run reported.
        self.drain_input()?;
        let (last_now, mut sealed) = self.input.seal(self.last_now, mono)?;
        // End the old run where it last observed, even with no input pending,
        // so the core does not count the rest of that run as unobserved.
        sealed.push(self.filter.current_system_interval(
            last_now,
            mono,
            local_time_facts(last_now)?.timezone_offset_minutes,
        ));
        self.queue(&sealed, Snapshot::Current)?;
        self.input = InputAggregator::default();
        self.start_run()?;
        self.filter = collection::Filter::new(&self.data_directory, observed_now, mono);
        self.queue(
            &[system_interval("clock_discontinuity", observed_now, mono)?],
            Snapshot::Empty,
        )?;
        Ok(observed_now)
    }

    /// Counts the input since the last pass, queues the minutes that ended and any
    /// overflow gap, and feeds the live preview.
    fn count_input(&mut self, now: i64, mono: u64) -> Result<()> {
        let local = local_time_facts(now)?;
        let mut missed = Vec::new();
        if std::mem::take(&mut self.filter.resumed) {
            missed = self.input_monitor.resume(now);
        }
        self.drain_input()?;
        self.identities.settled();
        if self.input.take_new_overflow() {
            let started = local.minute_started_at_utc_ms;
            let gap = input_gap(started, now, mono, MonitoringGapReason::InputOverflow);
            self.queue(&[gap], Snapshot::Current)?;
        }
        if self.filter.blocked {
            // Nothing is counted now, so there is nothing more to miss.
            missed.extend(self.input_monitor.settle(now));
            self.input_monitor.interrupted();
        } else {
            missed.extend(self.input_monitor.check_hooks(now));
        }
        for missed in missed {
            eprintln!("an input hook had stopped working; a new one has taken over");
            let gap = missed_input_gap(missed, now, mono);
            self.queue(&[gap], Snapshot::Current)?;
        }
        let completed = self.input.take_completed(now, mono, local);
        if self.live.due() {
            self.live.offer(self.input.live(local, self.live.keys()));
        }
        if !completed.is_empty() {
            self.queue(&completed, Snapshot::Current)?;
            self.identities = window_identities(&self.raw);
        }
        Ok(())
    }

    /// Adds the input counted since the last drain, under the current policy.
    fn drain_input(&mut self) -> Result<()> {
        self.input.add_private(
            self.input_monitor.drain(),
            &self.identities,
            &self.filter.policy,
            self.filter.blocked,
        )
    }

    /// Queues the window and tray changes the current policy allows.
    fn publish(&mut self, now: i64, mono: u64) -> Result<()> {
        publish_collection(
            &self.spool,
            &self.delivery_wake,
            &mut self.collector_run_id,
            &mut self.next_sequence,
            &mut self.filter,
            &self.raw,
            &self.raw_tray,
            now,
            mono,
        )
    }

    fn queue(&mut self, events: &[CollectorEvent], snapshot: Snapshot) -> Result<()> {
        let current = match snapshot {
            Snapshot::Current => CurrentSnapshot {
                windows: &self.filter.windows,
                tray: &self.filter.tray,
            },
            Snapshot::Empty => CurrentSnapshot {
                windows: &[],
                tray: &[],
            },
        };
        queue_events(
            &self.spool,
            &self.delivery_wake,
            &mut self.collector_run_id,
            &mut self.next_sequence,
            events,
            current,
        )
    }

    fn start_run(&mut self) -> Result<()> {
        self.collector_run_id = new_collector_run_id()?;
        self.next_sequence = 1;
        Ok(())
    }
}

fn lock(spool: &Mutex<PendingSpool>) -> Result<std::sync::MutexGuard<'_, PendingSpool>> {
    spool
        .lock()
        .map_err(|_| anyhow::anyhow!("spool lock poisoned"))
}

/// Only the core's shutdown request (sent on WM_ENDSESSION) is a system end.
fn is_shutdown_request(contents: &[u8]) -> bool {
    contents.trim_ascii() == COLLECTOR_STOP_SHUTDOWN
}

/// Whether a run ends here. Input still being counted may be of an application
/// whose window has closed, which the next run then knows nothing of: should this
/// run be dropped, the core would reject the next one for it. A minute without
/// such input comes soon; only a run that got none for very long goes on without.
fn should_split(length: RunLength, input_counted: bool) -> bool {
    match length {
        RunLength::Short => false,
        RunLength::Long => input_counted,
        RunLength::Overlong => true,
    }
}

/// A zero-length system interval of `kind` at `now`.
fn system_interval(kind: &str, now: i64, mono: u64) -> Result<CollectorEvent> {
    Ok(CollectorEvent {
        observed_at_utc_ms: now,
        monotonic_ms: mono,
        body: Some(collector_event::Body::SystemInterval(
            timelens_ipc::SystemInterval {
                kind: kind.into(),
                started_utc_ms: now,
                duration_ms: 0,
                timezone_offset_minutes: local_time_facts(now)?.timezone_offset_minutes,
            },
        )),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_run_ends_between_minutes_of_input_unless_there_are_none() {
        assert!(!should_split(RunLength::Short, true));
        assert!(!should_split(RunLength::Long, false));
        assert!(should_split(RunLength::Long, true));
        assert!(should_split(RunLength::Overlong, false));
    }

    #[test]
    fn only_a_shutdown_request_is_a_system_end() {
        assert!(is_shutdown_request(COLLECTOR_STOP_SHUTDOWN));
        assert!(is_shutdown_request(b"shutdown\r\n"));
        assert!(!is_shutdown_request(timelens_ipc::COLLECTOR_STOP_QUIT));
        assert!(!is_shutdown_request(b""));
        assert!(!is_shutdown_request(b"garbage"));
    }
}
