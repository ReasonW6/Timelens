//! Reading recorded activity back as a timeline.
use std::{
    collections::{BTreeMap, HashMap},
    ffi::OsStr,
    path::Path,
};

use rusqlite::{OptionalExtension, params};

use super::{
    Result, Storage, StorageError, Timeline, TimelineSeries,
    database::nonnegative_u64,
    timeline_cache::{Projection, sort_applications},
    unix_time_ms,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TimelineSnapshot {
    pub range_started_utc_ms: i64,
    pub range_ended_utc_ms: i64,
    pub applications: Vec<TimelineApplication>,
    /// The focus time of all applications together, where segments were joined
    /// and so cover more than was focused. Otherwise the segments tell it.
    pub joined_focus_ms: Option<u64>,
    pub keyboard_count: u64,
    pub left_click_count: u64,
    pub middle_click_count: u64,
    pub right_click_count: u64,
    /// The minutes near the time of the query whose input is stored, by their
    /// start: live previews of those are already counted.
    pub recent_input_minutes: std::collections::BTreeSet<i64>,
    pub monitoring_gaps: Vec<TimelineGap>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TimelineApplication {
    pub identity: String,
    pub display_name: String,
    pub opened_ms: u64,
    pub displayed_ms: u64,
    pub focused_ms: u64,
    pub background_ms: u64,
    pub window_count: usize,
    pub keyboard_count: u64,
    pub left_click_count: u64,
    pub middle_click_count: u64,
    pub right_click_count: u64,
    pub windows: TimelineSeries<TimelineWindow>,
    pub segments: TimelineSeries<TimelineSegment>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApplicationIconSource {
    pub identity: String,
    pub executable_path: Option<String>,
    pub app_user_model_id: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TimelineWindow {
    pub number: usize,
    pub opened_utc_ms: i64,
    pub ended_utc_ms: i64,
    pub opened_ms: u64,
    pub displayed_ms: u64,
    pub focused_ms: u64,
    pub background_ms: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TimelineSegment {
    pub started_utc_ms: i64,
    pub ended_utc_ms: i64,
    pub displayed: bool,
    pub focused: bool,
    pub inferred_tray: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TimelineGap {
    pub data_class: String,
    pub started_utc_ms: i64,
    pub ended_utc_ms: i64,
    pub reason: String,
}

// The timeline reads this on every refresh, so each AUMID application costs one
// index lookup instead of a pass over all metadata history. The range is the
// `aumid:` prefix; LIKE would ignore case and could not use the primary key.
const ICON_SOURCES_QUERY: &str =
    "SELECT r.application_identity, r.executable_path, r.app_user_model_id
     FROM applications a
     JOIN application_metadata_revisions r ON r.revision_id = (
         SELECT revision_id FROM application_metadata_revisions
         WHERE application_identity = a.identity
         ORDER BY revision_id DESC LIMIT 1)
     WHERE a.identity >= 'aumid:' AND a.identity < 'aumid;'";

/// How long after its last event a run is still taken to be watching. The
/// collector reports every 30 seconds; the rest is for batches on their way.
pub(crate) const OBSERVATION_GRACE_MS: i64 = 90_000;

// What overlaps the range ?1..?2: the closed intervals ending after it starts,
// and the open ones. Both are read by when they end, so a view costs what it
// shows, not the history before it. The unary `+` keeps the other bound from
// picking an index led by the start, which would visit all of that history.
pub(crate) const WINDOWS_QUERY: &str =
    "SELECT instance_id, application_identity, opened_utc_ms, closed_utc_ms
     FROM window_instances
     WHERE closed_utc_ms > ?1 AND +opened_utc_ms < ?2
       AND (?3 IS NULL OR application_identity IN (SELECT value FROM json_each(?3)))
     UNION ALL
     SELECT instance_id, application_identity, opened_utc_ms, NULL
     FROM window_instances
     WHERE closed_utc_ms IS NULL AND +opened_utc_ms < ?2
       AND (?3 IS NULL OR application_identity IN (SELECT value FROM json_each(?3)))";

// The window receiving input is on screen, so focused time is always displayed
// time even when the collector saw it before the restore.
pub(crate) const STATES_QUERY: &str =
    "SELECT states.window_instance_id, instances.application_identity,
            states.started_utc_ms, states.ended_utc_ms,
            states.displayed OR states.focused, states.focused
     FROM window_state_intervals AS states
     CROSS JOIN window_instances AS instances
       ON instances.instance_id = states.window_instance_id
     WHERE states.ended_utc_ms > ?1 AND +states.started_utc_ms < ?2
       AND (?3 IS NULL OR instances.application_identity IN (SELECT value FROM json_each(?3)))
     UNION ALL
     SELECT states.window_instance_id, instances.application_identity,
            states.started_utc_ms, NULL,
            states.displayed OR states.focused, states.focused
     FROM window_state_intervals AS states
     CROSS JOIN window_instances AS instances
       ON instances.instance_id = states.window_instance_id
     WHERE states.ended_utc_ms IS NULL AND +states.started_utc_ms < ?2
       AND (?3 IS NULL OR instances.application_identity IN (SELECT value FROM json_each(?3)))";

pub(crate) const TRAY_QUERY: &str = "SELECT application_identity, started_utc_ms, ended_utc_ms
     FROM tray_background_intervals
     WHERE ended_utc_ms > ?1 AND started_utc_ms < ?2
       AND (?3 IS NULL OR application_identity IN (SELECT value FROM json_each(?3)))
     UNION ALL
     SELECT application_identity, started_utc_ms, NULL
     FROM tray_background_intervals
     WHERE ended_utc_ms IS NULL AND started_utc_ms < ?2
       AND (?3 IS NULL OR application_identity IN (SELECT value FROM json_each(?3)))";

// A bucket spans one minute.
const APPLICATION_INPUT_QUERY: &str = "SELECT focused_application_identity,
            SUM(keyboard_count), SUM(left_click_count),
            SUM(middle_click_count), SUM(right_click_count)
     FROM input_minute_buckets
     WHERE minute_started_utc_ms > ?1 - 60000 AND minute_started_utc_ms < ?2
       AND (?3 IS NULL OR focused_application_identity IN (SELECT value FROM json_each(?3)))
     GROUP BY focused_application_identity";

const INPUT_TOTALS_QUERY: &str = "SELECT COALESCE(SUM(keyboard_count), 0),
            COALESCE(SUM(left_click_count), 0),
            COALESCE(SUM(middle_click_count), 0),
            COALESCE(SUM(right_click_count), 0)
     FROM input_minute_buckets
     WHERE minute_started_utc_ms > ?1 - 60000 AND minute_started_utc_ms < ?2";

const GAPS_QUERY: &str = "SELECT data_class, started_utc_ms, ended_utc_ms, reason
     FROM data_availability
     WHERE status = 'monitoring_gap' AND ended_utc_ms > ?1 AND +started_utc_ms < ?2
     ORDER BY +started_utc_ms";

fn input_counts(row: &rusqlite::Row<'_>, first: usize) -> rusqlite::Result<[u64; 4]> {
    let mut counts = [0; 4];
    for (index, count) in counts.iter_mut().enumerate() {
        *count = nonnegative_u64(row.get(first + index)?);
    }
    Ok(counts)
}

/// A view of a range, and what of it goes on as time passes.
pub(crate) struct TimelineView {
    pub(crate) snapshot: TimelineSnapshot,
    /// By the identity the snapshot lists an application under.
    pub(crate) projections: HashMap<String, Projection>,
    pub(crate) observed_until: i64,
}

/// A range, and how far of it was watched.
pub(crate) struct Reach {
    pub(crate) start: i64,
    pub(crate) end: i64,
    pub(crate) observed: i64,
}

impl Reach {
    /// The part of an interval inside the range, and whether it goes on past the
    /// end of it. One without an end goes on as far as the collector watched.
    pub(crate) fn clip(&self, started: i64, ended: Option<i64>) -> Option<((i64, i64), bool)> {
        let ongoing = ended.is_none_or(|ended| ended > self.end);
        let reached = ended.unwrap_or_else(|| self.observed.max(started));
        if reached <= self.start && !(ongoing && started >= self.start) {
            return None;
        }
        Some((
            clipped_interval(started, reached, self.start, self.end),
            ongoing,
        ))
    }
}

impl Timeline<'_> {
    pub fn between(
        &self,
        range_started_utc_ms: i64,
        range_ended_utc_ms: i64,
    ) -> Result<TimelineSnapshot> {
        self.storage
            .timeline_view(range_started_utc_ms, range_ended_utc_ms, None)
            .map(|view| view.snapshot)
    }

    /// When the earliest retained application window opened, if any.
    pub fn earliest_activity_utc_ms(&self) -> Result<Option<i64>> {
        Ok(self.storage.connection.query_row(
            "SELECT MIN(opened_utc_ms) FROM window_instances",
            [],
            |row| row.get(0),
        )?)
    }

    /// Latest recorded sources for AUMIDs that may not be registered in AppsFolder.
    pub fn icon_sources(&self) -> Result<Vec<ApplicationIconSource>> {
        let mut statement = self.storage.connection.prepare(ICON_SOURCES_QUERY)?;
        statement
            .query_map([], |row| {
                Ok(ApplicationIconSource {
                    identity: row.get(0)?,
                    executable_path: row.get(1)?,
                    app_user_model_id: row.get(2)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }
}

impl Storage {
    /// Windows' own surfaces recorded before they were left out. Their history
    /// stays but is not shown, as they are not applications.
    pub(crate) fn system_component_identities(&self) -> Result<std::collections::BTreeSet<String>> {
        let mut statement = self.connection.prepare(
            "SELECT DISTINCT application_identity, executable_path
             FROM application_metadata_revisions
             WHERE executable_path IS NOT NULL",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut hidden = std::collections::BTreeSet::new();
        for row in rows {
            let (identity, path) = row?;
            if timelens_ipc::is_system_component(&path) {
                hidden.insert(identity);
            }
        }
        Ok(hidden)
    }

    /// How far the collector is known to have watched: a little past its last
    /// event, as it reports at least every 30 seconds. What is still open counts
    /// up to here and no further, so a collector that stopped does not go on
    /// making up activity. Without any run nothing is open.
    pub(crate) fn observed_until(&self) -> Result<i64> {
        // Starting a run ends everything earlier ones left open, so all that is
        // open belongs to the latest one.
        Ok(self
            .connection
            .query_row(
                "SELECT last_observed_utc_ms FROM collector_runs ORDER BY rowid DESC LIMIT 1",
                [],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
            .map_or(i64::MAX, |last| last.saturating_add(OBSERVATION_GRACE_MS)))
    }

    /// The activity within a range. `source_filter` is a JSON array of the only
    /// identities to read; the totals of the whole range come with any filter.
    pub(crate) fn timeline_view(
        &self,
        range_started_utc_ms: i64,
        range_ended_utc_ms: i64,
        source_filter: Option<&str>,
    ) -> Result<TimelineView> {
        if range_started_utc_ms <= 0 || range_ended_utc_ms <= range_started_utc_ms {
            return Err(StorageError::InvalidRequest("timeline range is invalid"));
        }
        let observed_until = self.observed_until()?;
        let reach = Reach {
            start: range_started_utc_ms,
            end: range_ended_utc_ms,
            observed: observed_until,
        };
        let range = params![range_started_utc_ms, range_ended_utc_ms, source_filter];
        let mut applications = BTreeMap::<String, WorkingApplication>::new();
        {
            let mut statement = self.connection.prepare(WINDOWS_QUERY)?;
            let rows = statement.query_map(range, |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                ))
            })?;
            for row in rows {
                let (instance_id, identity, opened, closed) = row?;
                let Some((interval, ongoing)) = reach.clip(opened, closed) else {
                    continue;
                };
                let application = applications.entry(identity).or_default();
                application.open_intervals.push(interval);
                application.live.opened |= ongoing;
                application.windows.insert(
                    instance_id,
                    WorkingWindow {
                        opened_utc_ms: interval.0,
                        ended_utc_ms: interval.1,
                        ongoing,
                        ..WorkingWindow::default()
                    },
                );
            }
        }
        {
            let mut statement = self.connection.prepare(STATES_QUERY)?;
            let rows = statement.query_map(range, |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                    row.get::<_, bool>(4)?,
                    row.get::<_, bool>(5)?,
                ))
            })?;
            for row in rows {
                let (instance_id, identity, started, ended, displayed, focused) = row?;
                let Some((interval, ongoing)) = reach.clip(started, ended) else {
                    continue;
                };
                let application = applications.entry(identity).or_default();
                if displayed {
                    application.displayed_intervals.push(interval);
                    application.live.displayed |= ongoing;
                }
                if focused {
                    application.focused_intervals.push(interval);
                    application.live.focused |= ongoing;
                }
                application.segments.push(WorkingSegment {
                    segment: TimelineSegment {
                        started_utc_ms: interval.0,
                        ended_utc_ms: interval.1,
                        displayed,
                        focused,
                        inferred_tray: false,
                    },
                    ongoing,
                });
                if let Some(window) = application.windows.get_mut(&instance_id) {
                    if displayed {
                        window.displayed_intervals.push(interval);
                        window.displayed |= ongoing;
                    }
                    if focused {
                        window.focused_intervals.push(interval);
                        window.focused |= ongoing;
                    }
                }
            }
        }
        {
            let mut statement = self.connection.prepare(TRAY_QUERY)?;
            let rows = statement.query_map(range, |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                ))
            })?;
            for row in rows {
                let (identity, started, ended) = row?;
                let Some((interval, ongoing)) = reach.clip(started, ended) else {
                    continue;
                };
                let application = applications.entry(identity).or_default();
                application.open_intervals.push(interval);
                application.live.opened |= ongoing;
                application.segments.push(WorkingSegment {
                    segment: TimelineSegment {
                        started_utc_ms: interval.0,
                        ended_utc_ms: interval.1,
                        displayed: false,
                        focused: false,
                        inferred_tray: true,
                    },
                    ongoing,
                });
            }
        }
        for (identity, [keyboard, left, middle, right]) in
            self.application_input(range_started_utc_ms, range_ended_utc_ms, source_filter)?
        {
            let application = applications.entry(identity).or_default();
            application.keyboard_count = keyboard;
            application.left_click_count = left;
            application.middle_click_count = middle;
            application.right_click_count = right;
        }

        let hidden = self.system_component_identities()?;
        applications.retain(|identity, _| !hidden.contains(identity));
        let mut timeline_applications = Vec::with_capacity(applications.len());
        let mut projections = HashMap::with_capacity(applications.len());
        for (identity, mut working) in self.merge_working_applications(applications)? {
            let mut live = std::mem::take(&mut working.live);
            working.segments.sort_unstable_by_key(|working| {
                (working.segment.started_utc_ms, working.segment.ended_utc_ms)
            });
            live.segments = working
                .segments
                .iter()
                .enumerate()
                .filter_map(|(index, working)| working.ongoing.then_some(index))
                .collect();
            let opened_ms = union_duration_ms(&working.open_intervals);
            let displayed_ms = union_duration_ms(&working.displayed_intervals);
            let focused_ms = union_duration_ms(&working.focused_intervals);
            let mut windows = working.windows.into_iter().collect::<Vec<_>>();
            windows
                .sort_unstable_by_key(|(instance_id, window)| (window.opened_utc_ms, *instance_id));
            live.windows = windows
                .iter()
                .enumerate()
                .filter_map(|(index, (_, window))| {
                    window
                        .ongoing
                        .then_some((index, (window.displayed, window.focused)))
                })
                .collect();
            let windows = windows
                .into_iter()
                .enumerate()
                .map(|(index, (_, window))| {
                    let opened_ms = duration_ms(window.opened_utc_ms, window.ended_utc_ms);
                    let displayed_ms = union_duration_ms(&window.displayed_intervals);
                    let focused_ms = union_duration_ms(&window.focused_intervals);
                    TimelineWindow {
                        number: index + 1,
                        opened_utc_ms: window.opened_utc_ms,
                        ended_utc_ms: window.ended_utc_ms,
                        opened_ms,
                        displayed_ms,
                        focused_ms,
                        background_ms: opened_ms.saturating_sub(displayed_ms),
                    }
                })
                .collect::<Vec<_>>();
            projections.insert(identity.clone(), live);
            timeline_applications.push(TimelineApplication {
                display_name: self.application_display_name(&identity)?,
                identity,
                opened_ms,
                displayed_ms,
                focused_ms,
                background_ms: opened_ms.saturating_sub(displayed_ms),
                window_count: windows.len(),
                keyboard_count: working.keyboard_count,
                left_click_count: working.left_click_count,
                middle_click_count: working.middle_click_count,
                right_click_count: working.right_click_count,
                windows: windows.into(),
                segments: working
                    .segments
                    .into_iter()
                    .map(|working| working.segment)
                    .collect(),
            });
        }
        Ok(TimelineView {
            snapshot: self.snapshot_of(
                range_started_utc_ms,
                range_ended_utc_ms,
                timeline_applications,
            )?,
            projections,
            observed_until,
        })
    }

    /// Input by the application it went to: keyboard, left, middle and right.
    pub(crate) fn application_input(
        &self,
        range_started_utc_ms: i64,
        range_ended_utc_ms: i64,
        source_filter: Option<&str>,
    ) -> Result<Vec<(String, [u64; 4])>> {
        let mut statement = self.connection.prepare(APPLICATION_INPUT_QUERY)?;
        let rows = statement.query_map(
            params![range_started_utc_ms, range_ended_utc_ms, source_filter],
            |row| Ok((row.get::<_, Option<String>>(0)?, input_counts(row, 1)?)),
        )?;
        let mut applications = Vec::new();
        for row in rows {
            if let (Some(identity), counts) = row? {
                applications.push((identity, counts));
            }
        }
        Ok(applications)
    }

    /// `applications` in the order views list them, with what belongs to the
    /// range rather than to any of them.
    pub(crate) fn snapshot_of(
        &self,
        range_started_utc_ms: i64,
        range_ended_utc_ms: i64,
        mut applications: Vec<TimelineApplication>,
    ) -> Result<TimelineSnapshot> {
        sort_applications(&mut applications);
        let [keyboard, left, middle, right] = self.connection.query_row(
            INPUT_TOTALS_QUERY,
            params![range_started_utc_ms, range_ended_utc_ms],
            |row| input_counts(row, 0),
        )?;
        let monitoring_gaps = self
            .connection
            .prepare(GAPS_QUERY)?
            .query_map(params![range_started_utc_ms, range_ended_utc_ms], |row| {
                Ok(TimelineGap {
                    data_class: row.get(0)?,
                    started_utc_ms: row.get(1)?,
                    ended_utc_ms: row.get(2)?,
                    reason: row.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(TimelineSnapshot {
            range_started_utc_ms,
            range_ended_utc_ms,
            applications,
            joined_focus_ms: None,
            keyboard_count: keyboard,
            left_click_count: left,
            middle_click_count: middle,
            right_click_count: right,
            recent_input_minutes: self.input().stored_minutes_near(unix_time_ms())?,
            monitoring_gaps,
        })
    }

    pub(crate) fn application_display_name(&self, identity: &str) -> Result<String> {
        let metadata = self
            .connection
            .query_row(
                "SELECT executable_path, app_user_model_id, package_identity
                 FROM application_metadata_revisions
                 WHERE application_identity = ?1
                 ORDER BY effective_utc_ms DESC, revision_id DESC LIMIT 1",
                params![identity],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .optional()?;
        if let Some((Some(path), _, _)) = &metadata
            && let Some(name) = Path::new(path).file_stem().and_then(OsStr::to_str)
            && !name.is_empty()
        {
            return Ok(name.to_owned());
        }
        if let Some((_, Some(app_user_model_id), _)) = &metadata {
            return Ok(app_user_model_id.clone());
        }
        if let Some((_, _, Some(package_identity))) = metadata {
            return Ok(package_identity);
        }
        if let Some(path) = identity.strip_prefix("path:")
            && let Some(name) = Path::new(path).file_stem().and_then(OsStr::to_str)
            && !name.is_empty()
        {
            return Ok(name.to_owned());
        }
        Ok(identity
            .split_once(':')
            .map_or(identity, |(_, value)| value)
            .to_owned())
    }
}

#[derive(Default)]
pub(crate) struct WorkingApplication {
    pub(crate) open_intervals: Vec<(i64, i64)>,
    pub(crate) displayed_intervals: Vec<(i64, i64)>,
    pub(crate) focused_intervals: Vec<(i64, i64)>,
    pub(crate) windows: BTreeMap<i64, WorkingWindow>,
    pub(crate) segments: Vec<WorkingSegment>,
    /// Whether it goes on; the rows are told once all of them are in order.
    pub(crate) live: Projection,
    pub(crate) keyboard_count: u64,
    pub(crate) left_click_count: u64,
    pub(crate) middle_click_count: u64,
    pub(crate) right_click_count: u64,
}

#[derive(Default)]
pub(crate) struct WorkingWindow {
    pub(crate) opened_utc_ms: i64,
    pub(crate) ended_utc_ms: i64,
    pub(crate) displayed_intervals: Vec<(i64, i64)>,
    pub(crate) focused_intervals: Vec<(i64, i64)>,
    /// Whether it goes on past the range, and is displayed and focused then.
    pub(crate) ongoing: bool,
    pub(crate) displayed: bool,
    pub(crate) focused: bool,
}

pub(crate) struct WorkingSegment {
    pub(crate) segment: TimelineSegment,
    pub(crate) ongoing: bool,
}

pub(crate) fn clipped_interval(
    started: i64,
    ended: i64,
    range_start: i64,
    range_end: i64,
) -> (i64, i64) {
    (started.max(range_start), ended.min(range_end))
}

pub(crate) fn duration_ms(started: i64, ended: i64) -> u64 {
    ended
        .checked_sub(started)
        .and_then(|duration| u64::try_from(duration).ok())
        .unwrap_or_default()
}

pub(crate) fn union_duration_ms(intervals: &[(i64, i64)]) -> u64 {
    let mut intervals = intervals.to_vec();
    intervals.sort_unstable();
    let mut total = 0_u64;
    let mut current: Option<(i64, i64)> = None;
    for (started, ended) in intervals {
        if ended <= started {
            continue;
        }
        match current {
            Some((current_start, current_end)) if started <= current_end => {
                current = Some((current_start, current_end.max(ended)));
            }
            Some((current_start, current_end)) => {
                total = total.saturating_add(duration_ms(current_start, current_end));
                current = Some((started, ended));
            }
            None => current = Some((started, ended)),
        }
    }
    if let Some((started, ended)) = current {
        total = total.saturating_add(duration_ms(started, ended));
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{assert_reads_through, event_batch, window_event};
    use timelens_ipc::{
        CollectorEvent, IdentitySource, TrayTransition, TrayTransitionKind, WindowTransitionKind,
        collector_event,
    };

    #[test]
    fn icon_sources_keep_latest_executable_and_original_app_id_case() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        let identity = "aumid:example.desktop.app";
        let app_id = "Example.Desktop.App";
        let base = 1_700_000_000_000;
        let app_event = |kind, offset, executable: &str| {
            let mut event = window_event(kind, base + offset, offset as u64 + 10, true, true);
            let Some(collector_event::Body::WindowTransition(transition)) = &mut event.body else {
                unreachable!()
            };
            let window = transition.window.as_mut().unwrap();
            window.window_id += 1;
            window.process_id += 1;
            window.application_identity = identity.into();
            window.identity_source = IdentitySource::ProcessAppUserModelId as i32;
            window.app_user_model_id = Some(app_id.into());
            window.executable_path = Some(executable.into());
            event
        };
        storage
            .ingest()
            .event_batch(&event_batch(
                1,
                1,
                vec![
                    window_event(WindowTransitionKind::Opened, base, 10, true, true),
                    app_event(WindowTransitionKind::Opened, 1, r"C:\Apps\v1\app.exe"),
                    app_event(WindowTransitionKind::Updated, 2, r"C:\Apps\v2\app.exe"),
                ],
            ))
            .unwrap();
        assert_eq!(
            storage.timeline().icon_sources().unwrap(),
            vec![ApplicationIconSource {
                identity: identity.into(),
                executable_path: Some(r"C:\Apps\v2\app.exe".into()),
                app_user_model_id: Some(app_id.into()),
            }]
        );
    }

    #[test]
    fn views_are_read_through_indexes_without_scanning_history() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        for (query, indexes) in [
            (ICON_SOURCES_QUERY, &["application_metadata_latest"][..]),
            // Both what ended within the range and what is still open.
            (
                WINDOWS_QUERY,
                &[
                    "window_instances_by_end (closed_utc_ms>?)",
                    "window_instances_by_end (closed_utc_ms=?",
                ],
            ),
            (
                STATES_QUERY,
                &[
                    "window_states_by_end (ended_utc_ms>?)",
                    "window_states_by_end (ended_utc_ms=?",
                ],
            ),
            (
                TRAY_QUERY,
                &[
                    "tray_intervals_by_end (ended_utc_ms>?)",
                    "tray_intervals_by_end (ended_utc_ms=?",
                ],
            ),
            (
                APPLICATION_INPUT_QUERY,
                &["input_minute_time_app (minute_started_utc_ms>? AND minute_started_utc_ms<?)"],
            ),
            (
                INPUT_TOTALS_QUERY,
                &["input_minute_time_app (minute_started_utc_ms>? AND minute_started_utc_ms<?)"],
            ),
            (GAPS_QUERY, &["data_availability_by_end (ended_utc_ms>?)"]),
        ] {
            assert_reads_through(&storage, query, indexes);
        }
    }

    #[test]
    fn what_is_open_counts_no_further_than_the_collector_watched() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        let base = 1_700_000_200_000;
        let event =
            |kind, offset: i64| window_event(kind, base + offset, offset as u64 + 10, true, true);
        storage
            .ingest()
            .event_batch(&event_batch(
                1,
                1,
                vec![event(WindowTransitionKind::Opened, 0)],
            ))
            .unwrap();
        let focused = |started, ended| {
            storage
                .timeline()
                .between(base + started, base + ended)
                .unwrap()
                .applications
                .first()
                .map(|app| (app.opened_ms, app.displayed_ms, app.focused_ms))
        };
        // Up to now while its reports come in, and no more once they stop.
        assert_eq!(focused(0, 60_000), Some((60_000, 60_000, 60_000)));
        assert_eq!(focused(0, 3_600_000), Some((90_000, 90_000, 90_000)));
        let view = storage.timeline().between(base, base + 3_600_000).unwrap();
        assert_eq!(
            view.applications[0].windows[0].ended_utc_ms,
            base + OBSERVATION_GRACE_MS
        );
        // Later than that nothing is known, so nothing is shown.
        assert_eq!(focused(600_000, 3_600_000), None);
        assert_eq!(
            storage
                .categories()
                .focused_spans(base, base + 3_600_000)
                .unwrap()
                .into_values()
                .collect::<Vec<_>>(),
            [vec![(base, base + OBSERVATION_GRACE_MS)]]
        );
        // Its reports arriving late after all fill that time in.
        storage
            .ingest()
            .event_batch(&event_batch(
                1,
                2,
                vec![event(WindowTransitionKind::Closed, 1_800_000)],
            ))
            .unwrap();
        assert_eq!(
            focused(0, 3_600_000),
            Some((1_800_000, 1_800_000, 1_800_000))
        );
    }

    #[test]
    fn timeline_uses_application_interval_unions_and_numbered_windows() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        let base = 1_700_000_200_000;
        let mut second_open =
            window_event(WindowTransitionKind::Opened, base + 100, 110, true, false);
        let Some(collector_event::Body::WindowTransition(transition)) = second_open.body.as_mut()
        else {
            unreachable!()
        };
        transition.window.as_mut().unwrap().window_id = 101;
        let mut second_close =
            window_event(WindowTransitionKind::Closed, base + 300, 310, false, false);
        let Some(collector_event::Body::WindowTransition(transition)) = second_close.body.as_mut()
        else {
            unreachable!()
        };
        transition.window.as_mut().unwrap().window_id = 101;
        let tray = |kind, utc_ms, monotonic_ms| CollectorEvent {
            observed_at_utc_ms: utc_ms,
            monotonic_ms,
            body: Some(collector_event::Body::TrayTransition(TrayTransition {
                kind: kind as i32,
                application_identity: "path:c:\\apps\\private-marker.exe".to_owned(),
                process_id: 200,
                process_started_at_100ns: 300,
            })),
        };
        storage
            .ingest()
            .event_batch(&event_batch(
                9,
                1,
                vec![
                    window_event(WindowTransitionKind::Opened, base, 10, true, true),
                    second_open,
                    window_event(WindowTransitionKind::Updated, base + 200, 210, false, false),
                    second_close,
                    window_event(WindowTransitionKind::Closed, base + 400, 410, false, false),
                    tray(TrayTransitionKind::Started, base + 400, 410),
                    tray(TrayTransitionKind::Ended, base + 600, 610),
                ],
            ))
            .unwrap();

        let timeline = storage.timeline().between(base, base + 700).unwrap();
        assert_eq!(timeline.applications.len(), 1);
        let application = &timeline.applications[0];
        assert_eq!(application.display_name, "private-marker");
        assert_eq!(application.window_count, 2);
        assert_eq!(application.opened_ms, 600);
        assert_eq!(application.displayed_ms, 300);
        assert_eq!(application.focused_ms, 200);
        assert_eq!(application.background_ms, 300);
        assert_eq!(
            application
                .windows
                .iter()
                .map(|window| window.number)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert!(
            application
                .segments
                .iter()
                .any(|segment| segment.inferred_tray)
        );
    }
}
