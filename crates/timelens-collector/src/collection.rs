use std::{
    path::Path,
    sync::{Arc, Weak},
    time::{Duration, Instant, SystemTime},
};
use timelens_ipc::{
    CollectorEvent, MonitoringGap, MonitoringGapReason, SystemInterval, collector_event,
    privacy::{MAX_SYSTEM_INTERVAL_MS, POLICY_FILE, Policy},
};
use timelens_observer::{
    TrayPresence, TrayTransition, TrayTransitionKind, WindowObservation, WindowTransition,
    WindowTransitionKind,
};
use windows_sys::Win32::System::{
    RemoteDesktop::*,
    WindowsProgramming::{QueryInterruptTimePrecise, QueryUnbiasedInterruptTimePrecise},
};

pub struct Filter {
    pub policy: Policy,
    pub windows: Vec<WindowObservation>,
    pub tray: Vec<TrayPresence>,
    /// Input is dropped: a global pause, or the session is locked, disconnected or in an unknown state.
    pub blocked: bool,
    /// Observation has just gone on after sleep or after input was dropped.
    pub resumed: bool,
    /// Windows and tray icons are ended: a global pause, or a session that is
    /// disconnected or in an unknown state.
    /// A locked session keeps its windows as background windows (CONTEXT: Background interval).
    cleared: bool,
    session: Option<&'static str>,
    /// How many times in a row Windows did not say what state the session is in.
    session_failures: u32,
    checked: timelens_observer::PollInterval,
    modified: Option<(SystemTime, u64)>,
    system_kind: String,
    system_start: i64,
    system_mono: u64,
    last_utc: i64,
    last_awake: u64,
    last_interrupt: u64,
    /// None until the first pass.
    last_offset: Option<i32>,
    raw_windows: Weak<Vec<WindowObservation>>,
    raw_tray: Weak<Vec<TrayPresence>>,
    policy_changed: bool,
    activity_kind: &'static str,
}
impl Filter {
    pub fn new(directory: &Path, now: i64, mono: u64) -> Self {
        let policy = Policy::load(directory).unwrap_or_else(|_| Policy {
            paused: true,
            ..Default::default()
        });
        Self {
            policy,
            windows: vec![],
            tray: vec![],
            blocked: false,
            resumed: false,
            cleared: false,
            session: query_session().unwrap_or(Some(SESSION_UNKNOWN)),
            session_failures: 0,
            checked: timelens_observer::PollInterval::new(Duration::from_secs(1)),
            modified: None,
            system_kind: "active".into(),
            system_start: now,
            system_mono: mono,
            last_utc: now,
            last_awake: awake_ms(),
            last_interrupt: interrupt_ms(),
            last_offset: None,
            raw_windows: Weak::new(),
            raw_tray: Weak::new(),
            policy_changed: true,
            activity_kind: "desktop_idle",
        }
    }
    /// The system state still in progress, ended at `now`, for a run that stops here.
    pub fn current_system_interval(&self, now: i64, mono: u64, offset: i32) -> CollectorEvent {
        system(
            &self.system_kind,
            self.system_start.min(now),
            now,
            mono,
            mono.saturating_sub(self.system_mono),
            offset,
        )
    }
    /// The same, for a run that goes on as a new one at `now`.
    pub fn split_system_interval(&mut self, now: i64, mono: u64, offset: i32) -> CollectorEvent {
        let ended = self.current_system_interval(now, mono, offset);
        self.system_start = now;
        self.system_mono = mono;
        ended
    }
    /// Takes over what Windows says about the session. One failed query is no news
    /// about it; only when they go on is its state unknown.
    fn note_session(&mut self, answer: Option<Option<&'static str>>) {
        match answer {
            Some(session) => {
                self.session = session;
                self.session_failures = 0;
            }
            None => {
                self.session_failures = self.session_failures.saturating_add(1);
                if self.session_failures >= SESSION_UNKNOWN_AFTER {
                    self.session = Some(SESSION_UNKNOWN);
                }
            }
        }
    }
    pub fn refresh(&mut self, directory: &Path) -> bool {
        if !self.checked.is_due(Instant::now()) {
            return false;
        }
        self.checked.mark(Instant::now());
        self.note_session(query_session());
        let info = std::fs::metadata(directory.join(POLICY_FILE))
            .ok()
            .and_then(|m| m.modified().ok().map(|t| (t, m.len())));
        if self.modified == info {
            return false;
        }
        self.modified = info;
        let policy = Policy::load(directory).unwrap_or_else(|_| Policy {
            paused: true,
            ..Default::default()
        });
        let changed = policy != self.policy;
        self.policy_changed |= changed;
        self.policy = policy;
        changed
    }
    pub fn reconcile(
        &mut self,
        raw: &Arc<Vec<WindowObservation>>,
        tray: &Arc<Vec<TrayPresence>>,
        now: i64,
        mono: u64,
        offset: i32,
    ) -> (
        Vec<WindowTransition>,
        Vec<TrayTransition>,
        Vec<CollectorEvent>,
        bool,
    ) {
        let awake = awake_ms();
        let interrupt = interrupt_ms();
        let suspended =
            crate::suspend::passed(interrupt.saturating_sub(self.last_interrupt) > SLEEP_MS);
        self.reconcile_at(raw, tray, now, mono, offset, awake, interrupt, suspended)
    }

    #[allow(clippy::too_many_arguments)]
    fn reconcile_at(
        &mut self,
        raw: &Arc<Vec<WindowObservation>>,
        tray: &Arc<Vec<TrayPresence>>,
        now: i64,
        mono: u64,
        offset: i32,
        awake: u64,
        interrupt: u64,
        suspended: bool,
    ) -> (
        Vec<WindowTransition>,
        Vec<TrayTransition>,
        Vec<CollectorEvent>,
        bool,
    ) {
        let (slept, clock_changed) = clock_gap(
            now.saturating_sub(self.last_utc),
            interrupt.saturating_sub(self.last_interrupt),
            awake.saturating_sub(self.last_awake),
        );
        let sleeping = slept || suspended;
        let discontinuity = clock_changed || self.last_offset.is_some_and(|last| last != offset);
        let session = self.session;
        let previously_blocked = self.blocked;
        let previously_cleared = self.cleared;
        self.blocked = self.policy.paused || session.is_some();
        self.cleared =
            self.policy.paused || matches!(session, Some(SESSION_DISCONNECTED | SESSION_UNKNOWN));
        self.resumed |= sleeping || previously_blocked && !self.blocked;
        // Locked: windows stay open but nothing is shown or focused.
        let hidden = self.blocked && !self.cleared;
        let raw_windows = Arc::downgrade(raw);
        let raw_tray = Arc::downgrade(tray);
        let windows_changed = self.policy_changed || !self.raw_windows.ptr_eq(&raw_windows);
        let tray_changed = self.policy_changed || !self.raw_tray.ptr_eq(&raw_tray);
        if windows_changed {
            self.activity_kind = if raw
                .iter()
                .any(|w| w.displayed && self.policy.activity.contains(&w.application_identity))
            {
                "privacy_exclusion"
            } else if raw.iter().any(|w| w.displayed) {
                "active"
            } else {
                "desktop_idle"
            };
        }
        let kind = if self.policy.paused {
            "global_pause"
        } else if let Some(kind) = session {
            kind
        } else {
            self.activity_kind
        };
        let mut systems = vec![];
        if (sleeping || discontinuity) && self.system_kind != "active" {
            // The state so far ends with the last pass; nothing else says what the
            // time since its last report was. Windows tell that of an active one.
            let ended = self.last_utc.min(now);
            let started = self.system_start.min(ended);
            systems.push(system(
                &self.system_kind,
                started,
                ended,
                mono,
                ended.saturating_sub(started) as u64,
                offset,
            ));
        }
        if sleeping || discontinuity {
            systems.push(system(
                if sleeping {
                    "sleep"
                } else {
                    "clock_discontinuity"
                },
                self.last_utc.min(now),
                now,
                mono,
                now.saturating_sub(self.last_utc).max(0) as u64,
                offset,
            ));
        }
        if kind != self.system_kind
            || now.saturating_sub(self.system_start) >= 30000
            || sleeping
            || discontinuity
        {
            if !sleeping && !discontinuity {
                systems.push(system(
                    &self.system_kind,
                    self.system_start.min(now),
                    now,
                    mono,
                    mono.saturating_sub(self.system_mono),
                    offset,
                ));
            }
            self.system_kind = kind.into();
            self.system_start = now;
            self.system_mono = mono;
        }
        let refilter = previously_blocked != self.blocked
            || previously_cleared != self.cleared
            || sleeping
            || discontinuity;
        let mut transitions = vec![];
        let mut tray_transitions = vec![];
        if windows_changed || refilter {
            let windows = if self.cleared {
                vec![]
            } else {
                raw.iter()
                    .filter(|w| !self.policy.activity.contains(&w.application_identity))
                    .map(|w| {
                        let mut w = w.clone();
                        if hidden {
                            w.displayed = false;
                            w.focused = false;
                        }
                        w
                    })
                    .collect::<Vec<_>>()
            };
            for old in &self.windows {
                if sleeping || discontinuity || !windows.iter().any(|w| same_window(w, old)) {
                    transitions.push(WindowTransition {
                        kind: WindowTransitionKind::Closed,
                        window: old.clone(),
                        observed_at_utc_ms: if sleeping { self.last_utc } else { now },
                        monotonic_ms: mono,
                    });
                }
            }
            for w in &windows {
                let old = if sleeping || discontinuity {
                    None
                } else {
                    self.windows.iter().find(|old| same_window(w, old))
                };
                if old != Some(w) {
                    transitions.push(WindowTransition {
                        kind: if old.is_some() {
                            WindowTransitionKind::Updated
                        } else {
                            WindowTransitionKind::Opened
                        },
                        window: w.clone(),
                        observed_at_utc_ms: now,
                        monotonic_ms: mono,
                    });
                }
            }
            self.windows = windows;
        }
        let mut tray_state_changed = false;
        if tray_changed || refilter {
            let tray = if self.cleared {
                vec![]
            } else {
                tray.iter()
                    .filter(|w| !self.policy.activity.contains(&w.application_identity))
                    .cloned()
                    .collect::<Vec<_>>()
            };
            for old in &self.tray {
                if !tray.contains(old) || sleeping || discontinuity {
                    tray_transitions.push(TrayTransition {
                        kind: TrayTransitionKind::Ended,
                        observed_at_utc_ms: if sleeping { self.last_utc } else { now },
                        monotonic_ms: mono,
                        application_identity: old.application_identity.clone(),
                        process_id: old.process_id,
                        process_started_at_100ns: old.process_started_at_100ns,
                    });
                }
            }
            for w in &tray {
                if !self.tray.contains(w) || sleeping || discontinuity {
                    tray_transitions.push(TrayTransition {
                        kind: TrayTransitionKind::Started,
                        observed_at_utc_ms: now,
                        monotonic_ms: mono,
                        application_identity: w.application_identity.clone(),
                        process_id: w.process_id,
                        process_started_at_100ns: w.process_started_at_100ns,
                    });
                }
            }
            tray_state_changed = self.tray != tray;
            self.tray = tray;
        }
        self.raw_windows = raw_windows;
        self.raw_tray = raw_tray;
        self.policy_changed = false;
        self.last_utc = now;
        self.last_awake = awake;
        self.last_interrupt = interrupt;
        self.last_offset = Some(offset);
        (transitions, tray_transitions, systems, tray_state_changed)
    }
}
fn same_window(a: &WindowObservation, b: &WindowObservation) -> bool {
    a.window_id == b.window_id
        && a.process_id == b.process_id
        && a.process_started_at_100ns == b.process_started_at_100ns
        && a.application_identity == b.application_identity
}
fn system(
    kind: &str,
    start: i64,
    end: i64,
    mono: u64,
    duration: u64,
    offset: i32,
) -> CollectorEvent {
    let body = if kind == SESSION_UNKNOWN {
        collector_event::Body::MonitoringGap(MonitoringGap {
            started_at_utc_ms: start,
            reason: MonitoringGapReason::SessionUnknown as i32,
            ended_at_utc_ms: None,
        })
    } else {
        collector_event::Body::SystemInterval(SystemInterval {
            kind: kind.into(),
            started_utc_ms: start,
            duration_ms: duration.min(MAX_SYSTEM_INTERVAL_MS),
            timezone_offset_minutes: offset,
        })
    };
    CollectorEvent {
        observed_at_utc_ms: end,
        monotonic_ms: mono,
        body: Some(body),
    }
}
fn awake_ms() -> u64 {
    let mut n = 0;
    // SAFETY: `n` is a live local the call writes once.
    unsafe { QueryUnbiasedInterruptTimePrecise(&mut n) };
    n / 10000
}
fn interrupt_ms() -> u64 {
    let mut n = 0;
    // SAFETY: `n` is a live local the call writes once.
    unsafe { QueryInterruptTimePrecise(&mut n) };
    n / 10000
}
fn clock_gap(utc_elapsed: i64, interrupt_elapsed: u64, awake_elapsed: u64) -> (bool, bool) {
    (
        interrupt_elapsed.saturating_sub(awake_elapsed) > SLEEP_MS,
        utc_elapsed
            .saturating_sub(interrupt_elapsed.min(i64::MAX as u64) as i64)
            .unsigned_abs()
            > 2000,
    )
}
/// A shorter standstill is not told apart from a busy device.
const SLEEP_MS: u64 = 5000;
const SESSION_DISCONNECTED: &str = "session_disconnected";
/// Not a system interval but a monitoring gap: nothing is known about that time.
const SESSION_UNKNOWN: &str = "session_unknown";
/// Failed queries, a second apart, until the session's state counts as unknown.
const SESSION_UNKNOWN_AFTER: u32 = 3;

/// Why the session is not observed, `Some(None)` for a session in use, or `None`
/// when Windows does not say.
fn query_session() -> Option<Option<&'static str>> {
    // SAFETY: The query uses the current server and session; `data` is only read when it holds at least one `WTSINFOEXW` (read unaligned, since WTS does not promise alignment) and is released with WTSFreeMemory.
    unsafe {
        let mut data = std::ptr::null_mut();
        let mut len = 0;
        if WTSQuerySessionInformationW(
            std::ptr::null_mut(),
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &mut data,
            &mut len,
        ) == 0
        {
            return None;
        }
        let result = if len as usize >= std::mem::size_of::<WTSINFOEXW>() {
            let info = std::ptr::read_unaligned(data.cast::<WTSINFOEXW>());
            if info.Level == 1 {
                let s = info.Data.WTSInfoExLevel1;
                if s.SessionState != WTSActive {
                    Some(Some(SESSION_DISCONNECTED))
                } else if s.SessionFlags == WTS_SESSIONSTATE_LOCK as i32 {
                    Some(Some("locked"))
                } else {
                    Some(None)
                }
            } else {
                None
            }
        } else {
            None
        };
        WTSFreeMemory(data.cast());
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window() -> WindowObservation {
        WindowObservation {
            window_id: 10,
            process_id: 20,
            process_started_at_100ns: 30,
            application_identity: "fixture-app".into(),
            identity_source: timelens_observer::IdentitySource::ExecutablePath,
            executable_path: Some("C:\\Fixture\\app.exe".into()),
            app_user_model_id: None,
            package_identity: None,
            displayed: true,
            focused: true,
            on_current_virtual_desktop: Some(true),
            virtual_desktop_id: None,
        }
    }

    fn filter(directory: &Path) -> Filter {
        let mut filter = Filter::new(directory, 0, 0);
        filter.session = None;
        filter.last_awake = 0;
        filter.last_interrupt = 0;
        filter
    }

    #[test]
    fn unchanged_sources_reuse_filtered_storage_and_keep_system_heartbeats() {
        let directory = tempfile::tempdir().unwrap();
        let mut filter = filter(directory.path());
        let raw = Arc::new(vec![window()]);
        let tray = Arc::new(vec![TrayPresence {
            application_identity: "fixture-tray".into(),
            process_id: 21,
            process_started_at_100ns: 31,
        }]);
        let first = filter.reconcile_at(&raw, &tray, 0, 0, 60, 0, 0, false);
        assert_eq!((first.0.len(), first.1.len(), first.3), (1, 1, true));
        let window_buffer = filter.windows.as_ptr();
        let identity_buffer = filter.windows[0].application_identity.as_ptr();
        let tray_buffer = filter.tray.as_ptr();
        for now in [1_000, 29_999, 30_000, 31_000] {
            let (windows, tray_events, systems, changed) = filter.reconcile_at(
                &raw, &tray, now, now as u64, 60, now as u64, now as u64, false,
            );
            assert!(windows.is_empty() && tray_events.is_empty() && !changed);
            assert_eq!(systems.len(), usize::from(now == 30_000));
            assert_eq!(filter.windows.as_ptr(), window_buffer);
            assert_eq!(
                filter.windows[0].application_identity.as_ptr(),
                identity_buffer
            );
            assert_eq!(filter.tray.as_ptr(), tray_buffer);
        }
        assert_eq!(Arc::strong_count(&raw), 1);
        assert_eq!(Arc::strong_count(&tray), 1);
    }

    #[test]
    fn encrypted_policy_refresh_and_unreadable_policy_invalidate_cached_results() {
        let directory = tempfile::tempdir().unwrap();
        let mut filter = filter(directory.path());
        let raw = Arc::new(vec![window()]);
        let tray = Arc::new(vec![]);
        filter.reconcile_at(&raw, &tray, 0, 0, 60, 0, 0, false);
        let mut policy = Policy::default();
        policy.activity.insert("fixture-app".into());
        policy.save(directory.path()).unwrap();
        filter.checked.reset();
        assert!(filter.refresh(directory.path()));
        filter.session = None;
        assert_eq!(
            filter
                .reconcile_at(&raw, &tray, 1_000, 1_000, 60, 1_000, 1_000, false)
                .0[0]
                .kind,
            WindowTransitionKind::Closed
        );
        std::fs::write(directory.path().join(POLICY_FILE), b"unreadable").unwrap();
        filter.checked.reset();
        assert!(filter.refresh(directory.path()));
        filter.reconcile_at(&raw, &tray, 2_000, 2_000, 60, 2_000, 2_000, false);
        assert!(filter.policy.paused && filter.blocked);
        assert!(filter.windows.is_empty());
        assert_eq!(filter.system_kind, "global_pause");
    }

    #[test]
    fn policy_and_session_changes_invalidate_unchanged_sources() {
        let directory = tempfile::tempdir().unwrap();
        let mut filter = filter(directory.path());
        let raw = Arc::new(vec![window()]);
        let tray = Arc::new(vec![]);
        filter.reconcile_at(&raw, &tray, 0, 0, 60, 0, 0, false);
        filter.policy.activity.insert("fixture-app".into());
        filter.policy_changed = true;
        let result = filter.reconcile_at(&raw, &tray, 1_000, 1_000, 60, 1_000, 1_000, false);
        assert_eq!(result.0[0].kind, WindowTransitionKind::Closed);
        assert_eq!(filter.system_kind, "privacy_exclusion");
        assert!(filter.windows.is_empty());
        filter.policy.activity.clear();
        filter.policy_changed = true;
        assert_eq!(
            filter
                .reconcile_at(&raw, &tray, 2_000, 2_000, 60, 2_000, 2_000, false)
                .0[0]
                .kind,
            WindowTransitionKind::Opened
        );
        // A locked session keeps the window as a background window.
        filter.session = Some("locked");
        let locked = filter.reconcile_at(&raw, &tray, 3_000, 3_000, 60, 3_000, 3_000, false);
        assert_eq!(locked.0.len(), 1);
        assert_eq!(locked.0[0].kind, WindowTransitionKind::Updated);
        assert!(!locked.0[0].window.displayed && !locked.0[0].window.focused);
        assert!(filter.blocked && !filter.cleared);
        assert_eq!(filter.windows.len(), 1);
        filter.session = None;
        let unlocked = filter.reconcile_at(&raw, &tray, 4_000, 4_000, 60, 4_000, 4_000, false);
        assert_eq!(unlocked.0.len(), 1);
        assert_eq!(unlocked.0[0].kind, WindowTransitionKind::Updated);
        assert!(unlocked.0[0].window.displayed && unlocked.0[0].window.focused);
        assert!(!filter.blocked);
        // A disconnected session ends the window.
        filter.session = Some(SESSION_DISCONNECTED);
        assert_eq!(
            filter
                .reconcile_at(&raw, &tray, 5_000, 5_000, 60, 5_000, 5_000, false)
                .0[0]
                .kind,
            WindowTransitionKind::Closed
        );
        assert!(filter.blocked && filter.cleared);
        filter.session = None;
        assert_eq!(
            filter
                .reconcile_at(&raw, &tray, 6_000, 6_000, 60, 6_000, 6_000, false)
                .0[0]
                .kind,
            WindowTransitionKind::Opened
        );
    }

    #[test]
    fn changed_sources_and_clock_gaps_still_publish_transitions() {
        let directory = tempfile::tempdir().unwrap();
        let mut filter = filter(directory.path());
        let raw = Arc::new(vec![window()]);
        let tray = Arc::new(vec![]);
        filter.reconcile_at(&raw, &tray, 0, 0, 60, 0, 0, false);
        let updated = Arc::new(vec![WindowObservation {
            focused: false,
            ..window()
        }]);
        assert_eq!(
            filter
                .reconcile_at(&updated, &tray, 1_000, 1_000, 60, 1_000, 1_000, false)
                .0[0]
                .kind,
            WindowTransitionKind::Updated
        );
        let result = filter.reconcile_at(&updated, &tray, 21_000, 21_000, 60, 2_000, 21_000, false);
        assert_eq!(result.0.len(), 2);
        assert_eq!(result.0[0].kind, WindowTransitionKind::Closed);
        assert_eq!(result.0[0].observed_at_utc_ms, 1_000);
        assert_eq!(result.0[1].kind, WindowTransitionKind::Opened);
        assert!(matches!(&result.2[0].body,
            Some(collector_event::Body::SystemInterval(interval)) if interval.kind == "sleep"));
        let result =
            filter.reconcile_at(&updated, &tray, 22_000, 22_000, 120, 3_000, 22_000, false);
        assert_eq!(result.0.len(), 2);
        assert!(matches!(&result.2[0].body,
            Some(collector_event::Body::SystemInterval(interval)) if interval.kind == "clock_discontinuity"));
    }

    fn kinds(systems: &[CollectorEvent]) -> Vec<String> {
        systems
            .iter()
            .map(|event| match &event.body {
                Some(collector_event::Body::SystemInterval(interval)) => interval.kind.clone(),
                Some(collector_event::Body::MonitoringGap(gap)) => format!("gap {}", gap.reason),
                _ => panic!("unexpected event"),
            })
            .collect()
    }

    #[test]
    fn a_time_zone_change_to_or_from_utc_is_a_discontinuity() {
        for (before, after) in [(0, 60), (60, 0)] {
            let directory = tempfile::tempdir().unwrap();
            let mut filter = filter(directory.path());
            let (raw, tray) = (Arc::new(vec![window()]), Arc::new(vec![]));
            // The first pass has nothing to compare with.
            let first = filter.reconcile_at(&raw, &tray, 0, 0, before, 0, 0, false);
            assert!(first.2.is_empty());
            let changed =
                filter.reconcile_at(&raw, &tray, 1_000, 1_000, after, 1_000, 1_000, false);
            assert_eq!(kinds(&changed.2), ["clock_discontinuity"]);
        }
    }

    #[test]
    fn an_announced_suspension_is_sleep_even_if_no_clock_stood_still() {
        let directory = tempfile::tempdir().unwrap();
        let mut filter = filter(directory.path());
        let (raw, tray) = (Arc::new(vec![window()]), Arc::new(vec![]));
        filter.reconcile_at(&raw, &tray, 0, 0, 60, 0, 0, false);
        assert!(!filter.resumed);
        let hour = 3_600_000;
        let result = filter.reconcile_at(
            &raw,
            &tray,
            hour,
            hour as u64,
            60,
            hour as u64,
            hour as u64,
            true,
        );
        assert_eq!(kinds(&result.2), ["sleep"]);
        assert_eq!(result.0.len(), 2);
        assert_eq!(result.0[0].kind, WindowTransitionKind::Closed);
        assert_eq!(result.0[0].observed_at_utc_ms, 0);
        assert!(filter.resumed);
    }

    #[test]
    fn a_session_windows_says_nothing_about_becomes_a_gap_not_a_state() {
        let directory = tempfile::tempdir().unwrap();
        let mut filter = filter(directory.path());
        let (raw, tray) = (Arc::new(vec![window()]), Arc::new(vec![]));
        filter.reconcile_at(&raw, &tray, 1_000, 0, 60, 0, 0, false);
        // A query or two that fail change nothing.
        filter.note_session(None);
        filter.note_session(None);
        assert_eq!(filter.session, None);
        filter.note_session(Some(None));
        filter.note_session(None);
        filter.note_session(None);
        assert_eq!(filter.session, None);

        filter.note_session(None);
        let unknown = filter.reconcile_at(&raw, &tray, 2_000, 1_000, 60, 1_000, 1_000, false);
        assert_eq!(kinds(&unknown.2), ["active"]);
        assert_eq!(unknown.0[0].kind, WindowTransitionKind::Closed);
        assert!(filter.blocked && filter.windows.is_empty() && !filter.resumed);

        filter.note_session(Some(None));
        let known = filter.reconcile_at(&raw, &tray, 5_000, 4_000, 60, 4_000, 4_000, false);
        let reason = MonitoringGapReason::SessionUnknown as i32;
        assert_eq!(kinds(&known.2), [format!("gap {reason}")]);
        let Some(collector_event::Body::MonitoringGap(gap)) = &known.2[0].body else {
            unreachable!()
        };
        assert_eq!(
            (gap.started_at_utc_ms, known.2[0].observed_at_utc_ms),
            (2_000, 5_000)
        );
        assert_eq!(known.0[0].kind, WindowTransitionKind::Opened);
        assert!(!filter.blocked && filter.resumed);
    }

    #[test]
    fn a_state_that_sleep_or_the_clock_cuts_short_is_reported_up_to_there() {
        let directory = tempfile::tempdir().unwrap();
        let (raw, tray) = (Arc::new(vec![window()]), Arc::new(vec![]));
        let gap = format!("gap {}", MonitoringGapReason::SessionUnknown as i32);
        for (state, reported) in [(SESSION_UNKNOWN, gap.as_str()), ("locked", "locked")] {
            // Sleep, and then a changed time zone.
            for (awake, offset, cut) in [(21_000, 60, "sleep"), (61_000, 0, "clock_discontinuity")]
            {
                let mut filter = filter(directory.path());
                filter.session = Some(state);
                filter.reconcile_at(&raw, &tray, 1_000, 1_000, 60, 1_000, 1_000, false);
                filter.reconcile_at(&raw, &tray, 21_000, 21_000, 60, 21_000, 21_000, false);
                let result =
                    filter.reconcile_at(&raw, &tray, 61_000, 61_000, offset, awake, 61_000, false);
                assert_eq!(kinds(&result.2), [reported, cut]);
                assert_eq!(result.2[0].observed_at_utc_ms, 21_000);
                match &result.2[0].body {
                    Some(collector_event::Body::MonitoringGap(gap)) => {
                        assert_eq!(gap.started_at_utc_ms, 1_000);
                    }
                    Some(collector_event::Body::SystemInterval(interval)) => {
                        assert_eq!(
                            (interval.started_utc_ms, interval.duration_ms),
                            (1_000, 20_000)
                        );
                    }
                    _ => unreachable!(),
                }
            }
        }
    }

    #[test]
    fn months_of_sleep_still_make_a_batch_the_core_takes() {
        let directory = tempfile::tempdir().unwrap();
        let mut filter = filter(directory.path());
        let (raw, tray) = (Arc::new(vec![window()]), Arc::new(vec![]));
        let start = 1_700_000_000_000;
        filter.last_utc = start;
        filter.reconcile_at(&raw, &tray, start, 0, 60, 0, 0, false);
        let slept = 90 * 86_400_000_i64;
        let result = filter.reconcile_at(
            &raw,
            &tray,
            start + slept,
            1_000,
            60,
            1_000,
            slept as u64,
            false,
        );
        assert_eq!(kinds(&result.2), ["sleep"]);
        let Some(collector_event::Body::SystemInterval(interval)) = &result.2[0].body else {
            unreachable!()
        };
        assert_eq!(interval.duration_ms, slept as u64);
        assert!(interval.duration_ms < MAX_SYSTEM_INTERVAL_MS);
    }

    #[test]
    fn a_split_run_goes_on_from_where_it_ended() {
        let directory = tempfile::tempdir().unwrap();
        let mut filter = Filter::new(directory.path(), 1_000, 5);
        filter.system_kind = "locked".into();
        let ended = filter.split_system_interval(9_000, 8_005, 60);
        assert_eq!(kinds(std::slice::from_ref(&ended)), ["locked"]);
        assert_eq!(ended.observed_at_utc_ms, 9_000);
        let next = filter.current_system_interval(12_000, 11_005, 60);
        let Some(collector_event::Body::SystemInterval(interval)) = next.body else {
            unreachable!()
        };
        assert_eq!(
            (interval.started_utc_ms, interval.duration_ms),
            (9_000, 3_000)
        );
    }

    #[test]
    fn cached_sources_do_not_keep_retired_window_payloads_alive() {
        let directory = tempfile::tempdir().unwrap();
        let mut filter = filter(directory.path());
        let raw = Arc::new(vec![window()]);
        let tray = Arc::new(vec![]);
        filter.reconcile_at(&raw, &tray, 0, 0, 60, 0, 0, false);
        let retired = Arc::downgrade(&raw);
        drop(raw);
        assert!(retired.upgrade().is_none());
        let reused = Arc::new(vec![WindowObservation {
            process_started_at_100ns: 40,
            ..window()
        }]);
        let result = filter.reconcile_at(&reused, &tray, 1_000, 1_000, 60, 1_000, 1_000, false);
        assert_eq!(result.0.len(), 2);
        assert_eq!(filter.windows[0].process_started_at_100ns, 40);
    }
    #[test]
    fn the_system_state_in_progress_can_end_a_run() {
        let directory = tempfile::tempdir().unwrap();
        let filter = Filter::new(directory.path(), 1_000, 5);
        let event = filter.current_system_interval(21_000, 25, 60);
        assert_eq!((event.observed_at_utc_ms, event.monotonic_ms), (21_000, 25));
        let Some(collector_event::Body::SystemInterval(interval)) = event.body else {
            panic!("expected a system interval");
        };
        assert_eq!(interval.kind, "active");
        assert_eq!(interval.started_utc_ms, 1_000);
        assert_eq!(interval.duration_ms, 20);
        assert_eq!(interval.timezone_offset_minutes, 60);
    }
    #[test]
    fn wall_clock_edits_are_distinct_from_measured_suspend_time() {
        assert_eq!(clock_gap(21_000, 1_000, 1_000), (false, true));
        assert_eq!(clock_gap(-19_000, 1_000, 1_000), (false, true));
        assert_eq!(clock_gap(21_000, 21_000, 1_000), (true, false));
        assert_eq!(clock_gap(41_000, 21_000, 1_000), (true, true));
        assert_eq!(clock_gap(1_000, 1_000, 1_000), (false, false));
    }
    #[test]
    fn typed_exclusions_do_not_leak_other_rule_categories() {
        let mut p = Policy::default();
        p.activity.insert("private-app".into());
        assert!(!p.input.contains("private-app"));
        assert!(!p.paused);
        assert!(p.validate().is_ok());
    }
}
