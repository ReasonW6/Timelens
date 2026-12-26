//! Bounded, memory-only view cache. Durable storage and its encryption are unchanged.
use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    sync::Arc,
};

use timelens_ipc::{EventBatch, collector_event};

use super::{
    Result, Storage, StorageError, Timeline, TimelineApplication, TimelineSnapshot,
    collection::merge_group,
};

#[derive(Default)]
pub(crate) struct TimelineCache {
    changes: u64,
    entries: VecDeque<Cached>,
}

struct Cached {
    snapshot: Arc<TimelineSnapshot>,
    /// The merges the snapshot groups applications by. New windows can add
    /// automatic ones, which regroup applications already shown.
    edges: Vec<(String, String)>,
    projections: HashMap<String, Projection>,
    /// How far the collector had watched, as [`Storage::observed_until`] says.
    observed_until: i64,
    next_boundary: i64,
    dirty: BTreeSet<String>,
    /// Input without an application identity changed only the global counts.
    totals_dirty: bool,
}

/// What of an application goes on past the end of a view: it, its windows by
/// their index with whether each is displayed and focused, and its segments.
/// Time passing alone never moves an index: what goes on ends last already.
#[derive(Default)]
pub(crate) struct Projection {
    pub(crate) opened: bool,
    pub(crate) displayed: bool,
    pub(crate) focused: bool,
    pub(crate) windows: Vec<(usize, (bool, bool))>,
    pub(crate) segments: Vec<usize>,
}

impl TimelineCache {
    pub(crate) fn clear(&mut self, changes: u64) {
        self.entries.clear();
        self.changes = changes;
    }

    pub(crate) fn unchanged_write(&mut self, before: u64, after: u64) {
        if self.changes != before {
            self.entries.clear();
        }
        self.changes = after;
    }

    /// Retention removed only records that end before `cutoff`. A view starting a
    /// minute after it (an input bucket spans one minute) is unaffected.
    pub(crate) fn pruned(&mut self, before: u64, after: u64, cutoff: Option<i64>) {
        if self.changes != before {
            self.entries.clear();
        } else if let Some(cutoff) = cutoff {
            self.entries
                .retain(|c| c.snapshot.range_started_utc_ms >= cutoff.saturating_add(60_000));
        }
        self.changes = after;
    }

    pub(crate) fn ingested(&mut self, before: u64, after: u64, batch: &EventBatch, new_run: bool) {
        if self.changes != before || new_run {
            self.clear(after);
            return;
        }
        let mut dirty = BTreeSet::new();
        let mut totals_dirty = false;
        for event in &batch.events {
            match event.body.as_ref() {
                Some(collector_event::Body::WindowTransition(t)) => {
                    if let Some(w) = &t.window {
                        dirty.insert(w.application_identity.clone());
                    }
                }
                Some(collector_event::Body::TrayTransition(t)) => {
                    dirty.insert(t.application_identity.clone());
                }
                Some(collector_event::Body::InputMinute(m)) => {
                    if let Some(identity) = &m.focused_application_identity {
                        dirty.insert(identity.clone());
                    } else {
                        // Unattributed counts still contribute to the global totals.
                        totals_dirty = true;
                    }
                }
                Some(collector_event::Body::MonitoringGap(_)) => {
                    self.clear(after);
                    return;
                }
                _ => {}
            }
        }
        for entry in &mut self.entries {
            entry.dirty.extend(dirty.iter().cloned());
            entry.totals_dirty |= totals_dirty;
        }
        self.changes = after;
    }
}

pub(crate) fn sort_applications(applications: &mut [TimelineApplication]) {
    applications.sort_by(|a, b| {
        b.focused_ms
            .cmp(&a.focused_ms)
            .then_with(|| b.opened_ms.cmp(&a.opened_ms))
            .then_with(|| a.display_name.cmp(&b.display_name))
    });
}

impl Cached {
    /// Whether moving this view on to `end` only lengthens what goes on in it.
    fn reaches(&self, end: i64, observed_until: i64) -> bool {
        let was = self.snapshot.range_ended_utc_ms;
        if end < was || end >= self.next_boundary {
            return false;
        }
        let was_behind = self.observed_until < was;
        if was_behind && observed_until != self.observed_until {
            // What the collector sent since may begin anywhere after its last word.
            return false;
        }
        // An end already known to lie ahead, as after the clock went back, does not
        // stop where the collector did.
        !(was_behind || observed_until < end) || self.next_boundary == i64::MAX
    }

    fn advance(&mut self, end: i64, observed_until: i64) {
        let snapshot = Arc::make_mut(&mut self.snapshot);
        let reached = end.min(observed_until);
        let delta = super::timeline::duration_ms(
            snapshot.range_ended_utc_ms.min(self.observed_until),
            reached,
        );
        self.observed_until = observed_until;
        snapshot.range_ended_utc_ms = end;
        if delta == 0 {
            return;
        }
        for app in &mut snapshot.applications {
            let Some(p) = self.projections.get(&app.identity) else {
                continue;
            };
            app.opened_ms += if p.opened { delta } else { 0 };
            app.displayed_ms += if p.displayed { delta } else { 0 };
            app.focused_ms += if p.focused { delta } else { 0 };
            app.background_ms = app.opened_ms.saturating_sub(app.displayed_ms);
            for &(index, (visible, focused)) in &p.windows {
                let window = &mut app.windows[index];
                window.ended_utc_ms = reached;
                window.opened_ms += delta;
                window.displayed_ms += if visible { delta } else { 0 };
                window.focused_ms += if focused { delta } else { 0 };
                window.background_ms = window.opened_ms.saturating_sub(window.displayed_ms);
            }
            for &index in &p.segments {
                app.segments[index].ended_utc_ms = reached;
            }
        }
        sort_applications(&mut snapshot.applications);
    }
}

/// When the next thing already recorded begins or ends, at ?1 or later. Each
/// branch is one step into an index; an interval that begins then also ends no
/// earlier, so those are found by their end as well.
const NEXT_BOUNDARY_QUERY: &str = "SELECT MIN(t) FROM (
    SELECT MIN(opened_utc_ms) AS t FROM window_instances WHERE opened_utc_ms >= ?1
    UNION ALL
    SELECT MIN(closed_utc_ms) FROM window_instances WHERE closed_utc_ms >= ?1
    UNION ALL
    SELECT MIN(started_utc_ms) FROM window_state_intervals
     WHERE ended_utc_ms >= ?1 AND started_utc_ms >= ?1
    UNION ALL
    SELECT MIN(started_utc_ms) FROM window_state_intervals
     WHERE ended_utc_ms IS NULL AND started_utc_ms >= ?1
    UNION ALL
    SELECT MIN(ended_utc_ms) FROM window_state_intervals WHERE ended_utc_ms >= ?1
    UNION ALL
    SELECT MIN(started_utc_ms) FROM tray_background_intervals
     WHERE ended_utc_ms >= ?1 AND started_utc_ms >= ?1
    UNION ALL
    SELECT MIN(started_utc_ms) FROM tray_background_intervals
     WHERE ended_utc_ms IS NULL AND started_utc_ms >= ?1
    UNION ALL
    SELECT MIN(ended_utc_ms) FROM tray_background_intervals WHERE ended_utc_ms >= ?1
    UNION ALL
    SELECT MIN(minute_started_utc_ms) FROM input_minute_buckets
     WHERE minute_started_utc_ms >= ?1
    UNION ALL
    SELECT MIN(minute_started_utc_ms) + 60000 FROM input_minute_buckets
     WHERE minute_started_utc_ms >= ?1 - 60000
    UNION ALL
    SELECT MIN(started_utc_ms) FROM data_availability WHERE started_utc_ms >= ?1
    UNION ALL
    SELECT MIN(ended_utc_ms) FROM data_availability WHERE ended_utc_ms >= ?1
 )";

impl Storage {
    fn timeline_next_boundary(&self, end: i64) -> Result<i64> {
        Ok(self
            .connection
            .query_row(NEXT_BOUNDARY_QUERY, [end], |r| r.get::<_, Option<i64>>(0))?
            .unwrap_or(i64::MAX))
    }
}

impl Timeline<'_> {
    /// Reuse completed application statistics, replacing only changed applications
    /// and extending ongoing intervals. Late batches invalidate their identities.
    pub fn cached(&self, start: i64, end: i64) -> Result<Arc<TimelineSnapshot>> {
        let changes = self.storage.connection.total_changes();
        let observed_until = self.storage.observed_until()?;
        let cached = {
            let mut cache = self.storage.timeline_cache.borrow_mut();
            if cache.changes != changes {
                // Any write outside ingestion, including delete/merge/restore or
                // retention, invalidates the view rather than guessing its effect.
                cache.clear(changes);
            }
            cache
                .entries
                .iter()
                .position(|c| {
                    c.snapshot.range_started_utc_ms == start && c.reaches(end, observed_until)
                })
                .and_then(|i| cache.entries.remove(i))
        };
        // Merges change only with the data, so they are read again only then.
        let cached = match cached {
            Some(cached) if !cached.dirty.is_empty() || cached.totals_dirty => {
                let edges = self.storage.merge_edges()?;
                (edges == cached.edges).then_some((cached, edges))
            }
            Some(cached) => {
                let edges = cached.edges.clone();
                Some((cached, edges))
            }
            None => None,
        };
        let cached = if let Some((mut cached, edges)) = cached {
            cached.advance(end, observed_until);
            // With no dirty application the filtered query returns only the totals.
            if !cached.dirty.is_empty() || cached.totals_dirty {
                let mut roots = BTreeSet::new();
                let mut sources = BTreeSet::new();
                for id in &cached.dirty {
                    let group = merge_group(id, &edges);
                    roots.extend(group.first().cloned());
                    sources.extend(group);
                }
                let filter = serde_json::to_string(&sources)
                    .map_err(|e| StorageError::Integrity(e.to_string()))?;
                let view = self.storage.timeline_view(start, end, Some(&filter))?;
                let refreshed = view.snapshot;
                cached
                    .projections
                    .retain(|identity, _| !roots.contains(identity));
                cached.projections.extend(view.projections);
                let snapshot = Arc::make_mut(&mut cached.snapshot);
                snapshot
                    .applications
                    .retain(|a| !roots.contains(&a.identity));
                snapshot.applications.extend(refreshed.applications);
                snapshot.keyboard_count = refreshed.keyboard_count;
                snapshot.left_click_count = refreshed.left_click_count;
                snapshot.middle_click_count = refreshed.middle_click_count;
                snapshot.right_click_count = refreshed.right_click_count;
                snapshot.recent_input_minutes = refreshed.recent_input_minutes;
                snapshot.monitoring_gaps = refreshed.monitoring_gaps;
                sort_applications(&mut snapshot.applications);
                cached.dirty.clear();
                cached.totals_dirty = false;
                cached.next_boundary = self.storage.timeline_next_boundary(end)?;
            }
            cached
        } else {
            // Regrouped applications are read whole again, as a first view is.
            let view = self.storage.timeline_view(start, end, None)?;
            Cached {
                edges: self.storage.merge_edges()?,
                projections: view.projections,
                observed_until: view.observed_until,
                next_boundary: self.storage.timeline_next_boundary(end)?,
                snapshot: Arc::new(view.snapshot),
                dirty: BTreeSet::new(),
                totals_dirty: false,
            }
        };
        let result = cached.snapshot.clone();
        let mut cache = self.storage.timeline_cache.borrow_mut();
        cache.changes = changes;
        cache.entries.push_back(cached);
        while cache.entries.len() > 3 {
            cache.entries.pop_front();
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        RetentionPolicy,
        database::{DATABASE_FILE, cipher_version, open_encrypted},
        keys::{KEY_FILE, load_key},
        unix_time_ms,
    };
    use rusqlite::params;
    use std::{fs, path::PathBuf, time::Instant};
    use timelens_ipc::{
        CollectorEvent, IdentitySource, WindowObservation, WindowTransition, WindowTransitionKind,
    };
    const BASE: i64 = 1_700_000_000_000;

    #[test]
    #[ignore = "Manual, read-only benchmark of an explicitly supplied encrypted dataset"]
    fn read_only_dataset_cache_matches_full_queries_and_measures_cpu() {
        let directory = PathBuf::from(
            std::env::var_os("TIMELENS_CPU_DATA").expect("TIMELENS_CPU_DATA required"),
        );
        let output = PathBuf::from(
            std::env::var_os("TIMELENS_CPU_OUTPUT").expect("TIMELENS_CPU_OUTPUT required"),
        );
        let key_path = directory.join(KEY_FILE);
        let database_path = directory.join(DATABASE_FILE);
        let key = load_key(&key_path).unwrap();
        let connection = open_encrypted(&database_path, &key, true).unwrap();
        connection
            .execute_batch("PRAGMA query_only=ON; BEGIN;")
            .unwrap();
        let s = Storage {
            cipher_version: cipher_version(&connection).unwrap(),
            connection: connection.into(),
            timeline_cache: Default::default(),
            snapshot_files_settled: Default::default(),
            clock_watch: Default::default(),
            data_directory: directory.clone(),
            control_directory: directory,
            key_file: key_path.into(),
            database_path,
        };
        let end = unix_time_ms();
        let local = chrono::DateTime::from_timestamp_millis(end)
            .unwrap()
            .with_timezone(&chrono::Local);
        let start = local
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_local_timezone(chrono::Local)
            .earliest()
            .unwrap()
            .timestamp_millis();
        let mut full_ms = 0.0;
        let mut cached_ms = 0.0;
        let mut full_cpu = 0.0;
        let mut cached_cpu = 0.0;
        let mut app_count = 0;
        for index in 0..100 {
            let at = end + index * 2000;
            let cpu = process_cpu_seconds();
            let time = Instant::now();
            let full = s.timeline().between(start, at).unwrap();
            full_ms += time.elapsed().as_secs_f64() * 1000.0;
            full_cpu += process_cpu_seconds() - cpu;
            let cpu = process_cpu_seconds();
            let time = Instant::now();
            let cached = s.timeline().cached(start, at).unwrap();
            cached_ms += time.elapsed().as_secs_f64() * 1000.0;
            cached_cpu += process_cpu_seconds() - cpu;
            app_count = full.applications.len();
            assert!(*cached == full, "incremental frame {index} differs");
        }
        s.connection.execute_batch("ROLLBACK;").unwrap();
        let policy = s.snapshots().policy().unwrap();
        let collection = s.collection().policy().unwrap();
        fs::write(
            output,
            serde_json::to_vec_pretty(&serde_json::json!({
                "ComparedFrames":100, "DifferentFrames":0, "Applications":app_count,
                "FullQueryMilliseconds":full_ms, "CachedQueryMilliseconds":cached_ms,
                "FullQueryCpuSeconds":full_cpu, "CachedQueryCpuSeconds":cached_cpu,
                "ReadOnly":true, "StartupMigrationOrWritesPerformed":false,
                "Schema":s.schema_version().unwrap(),
                "SnapshotPolicy":{
                    "Enabled":policy.enabled, "IntervalMinutes":policy.interval_minutes,
                    "AllDisplays":policy.capture_all_displays, "RetentionDays":policy.retention_days,
                    "MaxBytes":policy.max_bytes, "CycleStartedUtcMs":policy.cycle_started_utc_ms
                },
                "CollectionPaused":collection.paused,
                "CollectionRevision":collection.revision,
                "CollectionPolicySha256":hex::encode(crate::crypto::sha256(&serde_json::to_vec(&collection).unwrap()).unwrap()),
                "CollectorBatches":s.connection.query_row("SELECT COUNT(*) FROM collector_batches",[],|r|r.get::<_,i64>(0)).unwrap(),
                "SnapshotSlots":s.connection.query_row("SELECT COUNT(*) FROM snapshot_slots WHERE result='success'",[],|r|r.get::<_,i64>(0)).unwrap(),
                "LastScheduledSlotUtcMs":s.connection.query_row("SELECT MAX(slot_started_utc_ms) FROM snapshot_slots WHERE trigger='scheduled'",[],|r|r.get::<_,Option<i64>>(0)).unwrap(),
                "LastScheduledCaptureUtcMs":s.connection.query_row("SELECT MAX(captured_at_utc_ms) FROM snapshot_slots WHERE trigger='scheduled' AND result='success'",[],|r|r.get::<_,Option<i64>>(0)).unwrap()
            }))
            .unwrap(),
        )
        .unwrap();
    }

    fn process_cpu_seconds() -> f64 {
        use windows_sys::Win32::Foundation::FILETIME;
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
        let mut created = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut exited = created;
        let mut kernel = created;
        let mut user = created;
        assert_ne!(
            // SAFETY: The current-process pseudo handle needs no closing, and all four out pointers are live locals.
            unsafe {
                GetProcessTimes(
                    GetCurrentProcess(),
                    &mut created,
                    &mut exited,
                    &mut kernel,
                    &mut user,
                )
            },
            0
        );
        let ticks = |t: FILETIME| ((t.dwHighDateTime as u64) << 32) | t.dwLowDateTime as u64;
        (ticks(kernel) + ticks(user)) as f64 / 10_000_000.0
    }

    fn window(
        id: u64,
        name: &str,
        at: i64,
        kind: WindowTransitionKind,
        visible: bool,
        focused: bool,
    ) -> CollectorEvent {
        CollectorEvent {
            observed_at_utc_ms: BASE + at,
            monotonic_ms: at.max(0) as u64 + 1,
            body: Some(collector_event::Body::WindowTransition(WindowTransition {
                kind: kind as i32,
                window: Some(WindowObservation {
                    window_id: id,
                    process_id: id as u32,
                    process_started_at_100ns: 100,
                    application_identity: format!("path:c:\\apps\\{name}.exe"),
                    identity_source: IdentitySource::ExecutablePath as i32,
                    executable_path: Some(format!("C:\\Apps\\{name}.exe")),
                    displayed: visible,
                    focused,
                    on_current_virtual_desktop: Some(true),
                    ..Default::default()
                }),
            })),
        }
    }
    fn ingest(s: &Storage, sequence: u64, events: Vec<CollectorEvent>) {
        s.ingest()
            .event_batch(&EventBatch {
                collector_run_id: vec![1; 16],
                first_sequence: sequence,
                events,
            })
            .unwrap();
    }
    fn check(s: &Storage, start: i64, end: i64) -> Arc<TimelineSnapshot> {
        let cached = s.timeline().cached(BASE + start, BASE + end).unwrap();
        assert_eq!(
            *cached,
            s.timeline().between(BASE + start, BASE + end).unwrap()
        );
        cached
    }
    fn fixture() -> (tempfile::TempDir, Storage) {
        let dir = tempfile::tempdir().unwrap();
        let s = Storage::open(dir.path()).unwrap();
        (dir, s)
    }

    #[test]
    fn focused_time_always_counts_as_displayed() {
        let (_dir, s) = fixture();
        // A full-screen game can take the foreground before it is seen restored.
        ingest(
            &s,
            1,
            vec![
                window(1, "game", 0, WindowTransitionKind::Opened, false, true),
                window(1, "game", 100, WindowTransitionKind::Updated, true, true),
            ],
        );
        for end in [100, 200, 300] {
            let view = check(&s, -1, end);
            let (app, window) = (&view.applications[0], &view.applications[0].windows[0]);
            assert_eq!(app.displayed_ms, app.focused_ms);
            assert_eq!(window.displayed_ms, window.focused_ms);
            assert!(app.segments.iter().all(|segment| segment.displayed));
        }
    }

    #[test]
    fn ongoing_union_and_per_window_durations_match_full_queries() {
        let (_dir, s) = fixture();
        ingest(
            &s,
            1,
            vec![
                window(1, "a", 0, WindowTransitionKind::Opened, true, true),
                window(2, "a", 0, WindowTransitionKind::Opened, false, false),
            ],
        );
        for end in [100, 101, 500, 1000] {
            let view = check(&s, -1, end);
            assert_eq!(view.applications[0].opened_ms, end as u64);
            assert_eq!(view.applications[0].window_count, 2);
        }
    }

    #[test]
    fn late_focus_transitions_replace_only_the_affected_applications() {
        let (_dir, s) = fixture();
        ingest(
            &s,
            1,
            vec![
                window(1, "a", 0, WindowTransitionKind::Opened, true, true),
                window(1, "a", 100, WindowTransitionKind::Closed, false, false),
                window(2, "b", 120, WindowTransitionKind::Opened, true, true),
            ],
        );
        check(&s, -1, 200);
        ingest(
            &s,
            4,
            vec![window(
                2,
                "b",
                150,
                WindowTransitionKind::Updated,
                true,
                false,
            )],
        );
        let cache = s.timeline_cache.borrow();
        assert_eq!(
            cache.entries[0].dirty,
            BTreeSet::from(["path:c:\\apps\\b.exe".to_owned()])
        );
        drop(cache);
        check(&s, -1, 300);
        ingest(
            &s,
            5,
            vec![window(
                3,
                "c",
                310,
                WindowTransitionKind::Opened,
                true,
                true,
            )],
        );
        check(&s, -1, 400);
    }

    #[test]
    fn merges_deletes_and_clear_discard_cached_statistics() {
        let (_dir, s) = fixture();
        ingest(
            &s,
            1,
            vec![
                window(1, "a", 0, WindowTransitionKind::Opened, true, true),
                window(2, "b", 0, WindowTransitionKind::Opened, true, false),
            ],
        );
        check(&s, -1, 100);
        let a = "path:c:\\apps\\a.exe";
        let b = "path:c:\\apps\\b.exe";
        s.applications().set_merge(a, b, true).unwrap();
        assert_eq!(check(&s, -1, 200).applications.len(), 1);
        s.applications().set_merge(a, b, false).unwrap();
        check(&s, -1, 300);
        s.applications().delete_history(a).unwrap();
        assert!(s.timeline_cache.borrow().entries.is_empty());
        assert_eq!(check(&s, -1, 400).applications.len(), 1);
        s.maintenance().clear_all().unwrap();
        assert!(s.timeline_cache.borrow().entries.is_empty());
        assert!(check(&s, -1, 700).applications.is_empty());
    }

    #[test]
    fn an_automatic_merge_appearing_later_regroups_cached_applications() {
        let (_dir, s) = fixture();
        // Steam's store window first, without an AppUserModelID.
        ingest(
            &s,
            1,
            vec![window(
                1,
                "steam",
                0,
                WindowTransitionKind::Opened,
                true,
                true,
            )],
        );
        assert_eq!(check(&s, -1, 100).applications.len(), 1);
        // Then its main window, labeled with one.
        let mut labeled = window(2, "steam", 150, WindowTransitionKind::Opened, true, false);
        let Some(collector_event::Body::WindowTransition(transition)) = labeled.body.as_mut()
        else {
            unreachable!()
        };
        let observation = transition.window.as_mut().unwrap();
        observation.application_identity = "aumid:valve.steam.client".into();
        observation.identity_source = IdentitySource::WindowAppUserModelId as i32;
        observation.app_user_model_id = Some("Valve.Steam.Client".into());
        ingest(&s, 2, vec![labeled]);
        let view = check(&s, -1, 200);
        assert_eq!(view.applications.len(), 1);
        assert_eq!(view.applications[0].window_count, 2);
        assert_eq!(check(&s, -1, 300).applications.len(), 1);
    }

    #[test]
    fn retention_keeps_views_after_its_cutoff_and_discards_overlapping_ones() {
        let (_dir, s) = fixture();
        s.maintenance()
            .set_retention_policy(RetentionPolicy {
                days: Some(1),
                ..s.maintenance().retention_policy().unwrap()
            })
            .unwrap();
        ingest(
            &s,
            1,
            vec![window(1, "a", 0, WindowTransitionKind::Opened, true, true)],
        );
        let day = 86_400_000;
        for (ago, date) in [(3 * day, "2023-11-11"), (day * 3 / 2, "2023-11-13")] {
            let minute = BASE - ago - (BASE - ago).rem_euclid(60_000);
            s.connection
                .execute(
                    "INSERT INTO input_minute_buckets (
                        minute_started_utc_ms, timezone_offset_minutes, local_date,
                        focused_application_identity, keyboard_count,
                        left_click_count, middle_click_count, right_click_count
                     ) VALUES (?1, 0, ?2, NULL, 5, 0, 0, 0)",
                    params![minute, date],
                )
                .unwrap();
        }
        check(&s, -1, 100);
        assert_eq!(check(&s, -2 * day, 100).keyboard_count, 5);
        // The cleanup deletes rows every minute; only views reaching its cutoff are stale.
        s.maintenance().apply_retention(BASE + 200).unwrap();
        let cache = s.timeline_cache.borrow();
        assert_eq!(cache.entries.len(), 1);
        assert_eq!(cache.entries[0].snapshot.range_started_utc_ms, BASE - 1);
        drop(cache);
        check(&s, -1, 300);
        assert_eq!(check(&s, -2 * day, 300).keyboard_count, 0);
    }

    #[test]
    fn unattributed_input_keeps_cached_applications_and_refreshes_global_counts() {
        let (_dir, s) = fixture();
        ingest(
            &s,
            1,
            vec![window(1, "a", 0, WindowTransitionKind::Opened, true, true)],
        );
        check(&s, -60_000, 70_000);
        let minute = BASE - BASE.rem_euclid(60_000);
        ingest(
            &s,
            2,
            vec![CollectorEvent {
                observed_at_utc_ms: BASE + 60_000,
                monotonic_ms: 60_001,
                body: Some(collector_event::Body::InputMinute(
                    timelens_ipc::InputMinute {
                        minute_started_at_utc_ms: minute,
                        timezone_offset_minutes: 0,
                        local_date: chrono::DateTime::from_timestamp_millis(minute)
                            .unwrap()
                            .format("%Y-%m-%d")
                            .to_string(),
                        // Clicks on the taskbar or desktop have no tracked application.
                        focused_application_identity: None,
                        left_click_count: 4,
                        ..Default::default()
                    },
                )),
            }],
        );
        let cache = s.timeline_cache.borrow();
        assert_eq!(cache.entries.len(), 1);
        assert!(cache.entries[0].dirty.is_empty());
        drop(cache);
        let result = check(&s, -60_000, 80_000);
        assert_eq!(result.left_click_count, 4);
        assert_eq!(result.applications[0].left_click_count, 0);
    }

    #[test]
    fn future_boundaries_backwards_ranges_and_new_runs_match_the_uncached_view() {
        let (_dir, s) = fixture();
        ingest(
            &s,
            1,
            vec![
                window(1, "a", 0, WindowTransitionKind::Opened, true, true),
                window(1, "a", 100, WindowTransitionKind::Closed, false, false),
            ],
        );
        for end in [0, 1, 50, 100, 101, 70, 150] {
            check(&s, -1, end);
        }
        s.ingest()
            .event_batch(&EventBatch {
                collector_run_id: vec![2; 16],
                first_sequence: 1,
                events: vec![window(
                    2,
                    "b",
                    200,
                    WindowTransitionKind::Opened,
                    true,
                    true,
                )],
            })
            .unwrap();
        assert!(s.timeline_cache.borrow().entries.is_empty());
        check(&s, -1, 250);
    }

    #[test]
    fn unrelated_health_writes_reuse_the_cache_and_unknown_writes_invalidate_it() {
        let (_dir, s) = fixture();
        ingest(
            &s,
            1,
            vec![window(1, "a", 0, WindowTransitionKind::Opened, true, true)],
        );
        check(&s, -1, 100);
        s.record_component_health("collector", 1, Some(1)).unwrap();
        assert_eq!(s.timeline_cache.borrow().entries.len(), 1);
        check(&s, -1, 200);
        s.connection
            .execute("UPDATE window_state_intervals SET focused=0", [])
            .unwrap();
        assert_eq!(check(&s, -1, 300).applications[0].focused_ms, 0);
        for start in -10..-1 {
            check(&s, start, 400);
        }
        assert!(s.timeline_cache.borrow().entries.len() <= 3);
    }

    #[test]
    fn delayed_input_updates_the_application_and_global_counts() {
        let (_dir, s) = fixture();
        ingest(
            &s,
            1,
            vec![window(1, "a", 0, WindowTransitionKind::Opened, true, true)],
        );
        check(&s, -60_000, 70_000);
        let minute = BASE - BASE.rem_euclid(60_000);
        ingest(
            &s,
            2,
            vec![CollectorEvent {
                observed_at_utc_ms: BASE + 60_000,
                monotonic_ms: 60_001,
                body: Some(collector_event::Body::InputMinute(
                    timelens_ipc::InputMinute {
                        minute_started_at_utc_ms: minute,
                        timezone_offset_minutes: 0,
                        local_date: chrono::DateTime::from_timestamp_millis(minute)
                            .unwrap()
                            .format("%Y-%m-%d")
                            .to_string(),
                        focused_application_identity: Some("path:c:\\apps\\a.exe".into()),
                        left_click_count: 3,
                        middle_click_count: 1,
                        right_click_count: 2,
                        ..Default::default()
                    },
                )),
            }],
        );
        let result = check(&s, -60_000, 80_000);
        assert_eq!(result.left_click_count, 3);
        assert_eq!(result.applications[0].middle_click_count, 1);
    }

    #[test]
    fn inferred_tray_time_extends_without_recounting_closed_window_history() {
        let (_dir, s) = fixture();
        let tray = |kind, at| CollectorEvent {
            observed_at_utc_ms: BASE + at,
            monotonic_ms: at as u64 + 1,
            body: Some(collector_event::Body::TrayTransition(
                timelens_ipc::TrayTransition {
                    kind: kind as i32,
                    application_identity: "path:c:\\apps\\a.exe".into(),
                    process_id: 1,
                    process_started_at_100ns: 100,
                },
            )),
        };
        ingest(
            &s,
            1,
            vec![
                window(1, "a", 0, WindowTransitionKind::Opened, true, true),
                window(1, "a", 100, WindowTransitionKind::Closed, false, false),
                tray(timelens_ipc::TrayTransitionKind::Started, 100),
            ],
        );
        for end in [200, 300, 500] {
            assert_eq!(
                check(&s, -1, end).applications[0].background_ms,
                (end - 100) as u64
            );
        }
        ingest(
            &s,
            4,
            vec![tray(timelens_ipc::TrayTransitionKind::Ended, 600)],
        );
        check(&s, -1, 700);
    }

    #[test]
    fn the_next_boundary_is_found_through_indexes() {
        let (_dir, s) = fixture();
        crate::fixtures::assert_reads_through(
            &s,
            NEXT_BOUNDARY_QUERY,
            &[
                "window_instances_by_start",
                "window_instances_by_end",
                "window_states_by_end",
                "tray_intervals_by_end",
                "input_minute_time_app",
                "data_availability_by_start",
                "data_availability_by_end",
            ],
        );
    }

    #[test]
    fn a_collector_that_stops_reporting_freezes_what_is_open_until_it_is_back() {
        let (_dir, s) = fixture();
        ingest(
            &s,
            1,
            vec![window(1, "a", 0, WindowTransitionKind::Opened, true, true)],
        );
        // Across the moment it is no longer taken to be watching, and after it.
        for end in [1_000, 89_000, 95_000, 200_000] {
            let view = check(&s, -1, end);
            assert_eq!(view.applications[0].focused_ms, end.min(90_000) as u64);
        }
        ingest(
            &s,
            2,
            vec![window(
                1,
                "a",
                150_000,
                WindowTransitionKind::Updated,
                true,
                false,
            )],
        );
        let view = check(&s, -1, 210_000);
        assert_eq!(view.applications[0].focused_ms, 150_000);
        assert_eq!(view.applications[0].opened_ms, 210_000);
    }

    #[test]
    fn what_a_deletion_cut_past_the_last_report_counts_only_from_there() {
        let (_dir, s) = fixture();
        ingest(
            &s,
            1,
            vec![
                window(2, "b", 0, WindowTransitionKind::Opened, true, false),
                window(1, "a", 60_000, WindowTransitionKind::Opened, true, true),
            ],
        );
        // Deleted while the collector is behind, the open window of the first
        // begins later than anything it has reported.
        let a = "path:c:\\apps\\a.exe";
        s.applications()
            .delete_activity_between(a, BASE + 50_000, BASE + 300_000)
            .unwrap();
        assert_eq!(check(&s, -1, 400_000).applications.len(), 2);
        ingest(
            &s,
            3,
            vec![window(
                2,
                "b",
                350_000,
                WindowTransitionKind::Updated,
                false,
                false,
            )],
        );
        let view = check(&s, -1, 410_000);
        let cut = view.applications.iter().find(|app| app.identity == a);
        assert_eq!(cut.unwrap().focused_ms, 110_000);
    }

    #[test]
    fn a_windows_surface_merged_with_an_application_stays_out_of_its_live_view() {
        let (_dir, s) = fixture();
        // Recorded as an application by an older collector, and open all along.
        let mut surface = window(9, "shell", 0, WindowTransitionKind::Opened, true, true);
        let Some(collector_event::Body::WindowTransition(transition)) = surface.body.as_mut()
        else {
            unreachable!()
        };
        let observation = transition.window.as_mut().unwrap();
        observation.executable_path =
            Some(r"C:\Windows\SystemApps\Microsoft.LockApp_cw5n1h2txyewy\LockApp.exe".into());
        let hidden = observation.application_identity.clone();
        ingest(
            &s,
            1,
            vec![
                surface,
                window(1, "a", 10, WindowTransitionKind::Opened, true, false),
            ],
        );
        s.applications()
            .set_merge("path:c:\\apps\\a.exe", &hidden, true)
            .unwrap();
        for end in [100, 200, 300] {
            let view = check(&s, -1, end);
            assert_eq!(view.applications.len(), 1);
            assert_eq!(view.applications[0].window_count, 1);
            assert_eq!(view.applications[0].focused_ms, 0);
        }
        let all = s.timeline().all_until(BASE + 300).unwrap();
        assert_eq!(all.applications.len(), 1);
        assert_eq!(all.applications[0].window_count, 1);
        assert_eq!(all.applications[0].focused_ms, 0);
    }

    /// The time any application was focused, by its segments.
    fn focus_ms(view: &TimelineSnapshot) -> u64 {
        let focused = view
            .applications
            .iter()
            .flat_map(|app| app.segments.iter())
            .filter(|segment| segment.focused)
            .map(|segment| (segment.started_utc_ms, segment.ended_utc_ms))
            .collect::<Vec<_>>();
        crate::timeline::union_duration_ms(&focused)
    }

    /// Every way of reading the same records agrees, whatever happened and in
    /// whatever order it was looked at.
    #[test]
    fn views_agree_over_a_long_random_history() {
        for seed in 1..=4_u64 {
            let (_dir, s) = fixture();
            let mut state = seed;
            let mut random = |below: i64| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                ((state >> 33) as i64).rem_euclid(below)
            };
            let name = |id: u64| ["a", "b", "c"][id as usize % 3];
            let mut open = BTreeSet::<u64>::new();
            let (mut run, mut sequence, mut at) = (1_u8, 1_u64, 0_i64);
            for _ in 0..250 {
                // Now and then the collector is not heard of for minutes.
                at += if random(12) == 0 {
                    200_000 + random(100_000)
                } else {
                    random(40_000)
                };
                let id = 1 + random(7) as u64;
                let (visible, focused) = (random(3) > 0, random(3) == 0);
                let kind = if !open.contains(&id) {
                    open.insert(id);
                    WindowTransitionKind::Opened
                } else if random(4) == 0 {
                    open.remove(&id);
                    WindowTransitionKind::Closed
                } else {
                    WindowTransitionKind::Updated
                };
                if kind == WindowTransitionKind::Opened && random(15) == 0 {
                    run += 1;
                    sequence = 1;
                    open = BTreeSet::from([id]);
                }
                s.ingest()
                    .event_batch(&EventBatch {
                        collector_run_id: vec![run; 16],
                        first_sequence: sequence,
                        events: vec![window(id, name(id), at, kind, visible, focused)],
                    })
                    .unwrap();
                sequence += 1;
                match random(25) {
                    0 => {
                        let app = format!("path:c:\\apps\\{}.exe", name(id));
                        let start = BASE + (at - random(300_000)).max(0);
                        s.applications()
                            .delete_activity_between(&app, start, start + random(200_000))
                            .unwrap();
                    }
                    1 => {
                        s.maintenance()
                            .apply_retention_and_compact(BASE + at)
                            .unwrap();
                    }
                    _ => {}
                }
                let end = at
                    + if random(5) == 0 {
                        random(400_000)
                    } else {
                        random(3_000)
                    };
                check(&s, -1, end.max(1));
                check(&s, at / 600_000 * 600_000, end.max(at) + 1);
                let mut all = s.timeline().all_until(BASE + end + 1).unwrap();
                let mut between = s.timeline().between(1, BASE + end + 1).unwrap();
                assert_eq!(all.joined_focus_ms.take(), Some(focus_ms(&between)));
                for app in all.applications.iter_mut().chain(&mut between.applications) {
                    app.segments = Vec::new().into();
                }
                assert_eq!(all, between, "seed {seed}");
                let from = BASE + random(end + 1);
                let mut totals = s.timeline().totals_between(from, BASE + end + 1).unwrap();
                let mut between = s.timeline().between(from, BASE + end + 1).unwrap();
                assert_eq!(totals.joined_focus_ms.take(), Some(focus_ms(&between)));
                for app in totals
                    .applications
                    .iter_mut()
                    .chain(&mut between.applications)
                {
                    app.segments = Vec::new().into();
                }
                assert_eq!(totals, between, "seed {seed}");
            }
        }
    }
}
