//! Reading recorded activity back as a timeline.
use std::{collections::BTreeMap, ffi::OsStr, path::Path};

use rusqlite::{OptionalExtension, params};

use super::{
    Result, Storage, StorageError, Timeline, TimelineSeries, database::nonnegative_u64,
    unix_time_ms,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TimelineSnapshot {
    pub range_started_utc_ms: i64,
    pub range_ended_utc_ms: i64,
    pub applications: Vec<TimelineApplication>,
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

impl Timeline<'_> {
    pub fn between(
        &self,
        range_started_utc_ms: i64,
        range_ended_utc_ms: i64,
    ) -> Result<TimelineSnapshot> {
        self.storage
            .timeline_snapshot_selected(range_started_utc_ms, range_ended_utc_ms, None)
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

    pub(crate) fn timeline_snapshot_selected(
        &self,
        range_started_utc_ms: i64,
        range_ended_utc_ms: i64,
        source_filter: Option<&str>,
    ) -> Result<TimelineSnapshot> {
        if range_started_utc_ms <= 0 || range_ended_utc_ms <= range_started_utc_ms {
            return Err(StorageError::Integrity(
                "timeline range is invalid".to_owned(),
            ));
        }
        let mut applications = BTreeMap::<String, WorkingApplication>::new();
        {
            let mut statement = self.connection.prepare(
                "SELECT instance_id, application_identity, opened_utc_ms,
                        COALESCE(closed_utc_ms, ?2)
                 FROM window_instances
                 WHERE opened_utc_ms < ?2
                   AND COALESCE(closed_utc_ms, ?2) > ?1
                   AND (?3 IS NULL OR application_identity IN (SELECT value FROM json_each(?3)))
                 ORDER BY opened_utc_ms, instance_id",
            )?;
            let rows = statement.query_map(
                params![range_started_utc_ms, range_ended_utc_ms, source_filter],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                },
            )?;
            for row in rows {
                let (instance_id, identity, opened, ended) = row?;
                let interval =
                    clipped_interval(opened, ended, range_started_utc_ms, range_ended_utc_ms);
                let application = applications.entry(identity).or_default();
                application.open_intervals.push(interval);
                application.windows.insert(
                    instance_id,
                    WorkingWindow {
                        opened_utc_ms: interval.0,
                        ended_utc_ms: interval.1,
                        ..WorkingWindow::default()
                    },
                );
            }
        }
        {
            // The window receiving input is on screen, so focused time is always
            // displayed time even when the collector saw it before the restore.
            let mut statement = self.connection.prepare(
                "SELECT states.window_instance_id, instances.application_identity,
                        states.started_utc_ms, COALESCE(states.ended_utc_ms, ?2),
                        states.displayed OR states.focused, states.focused
                 FROM window_state_intervals AS states
                 JOIN window_instances AS instances
                   ON instances.instance_id = states.window_instance_id
                 WHERE states.started_utc_ms < ?2
                   AND COALESCE(states.ended_utc_ms, ?2) > ?1
                   AND (?3 IS NULL OR instances.application_identity IN (SELECT value FROM json_each(?3)))",
            )?;
            let rows = statement.query_map(
                params![range_started_utc_ms, range_ended_utc_ms, source_filter],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, bool>(4)?,
                        row.get::<_, bool>(5)?,
                    ))
                },
            )?;
            for row in rows {
                let (instance_id, identity, started, ended, displayed, focused) = row?;
                let interval =
                    clipped_interval(started, ended, range_started_utc_ms, range_ended_utc_ms);
                let application = applications.entry(identity).or_default();
                if displayed {
                    application.displayed_intervals.push(interval);
                }
                if focused {
                    application.focused_intervals.push(interval);
                }
                application.segments.push(TimelineSegment {
                    started_utc_ms: interval.0,
                    ended_utc_ms: interval.1,
                    displayed,
                    focused,
                    inferred_tray: false,
                });
                if let Some(window) = application.windows.get_mut(&instance_id) {
                    if displayed {
                        window.displayed_intervals.push(interval);
                    }
                    if focused {
                        window.focused_intervals.push(interval);
                    }
                }
            }
        }
        {
            let mut statement = self.connection.prepare(
                "SELECT application_identity, started_utc_ms,
                        COALESCE(ended_utc_ms, ?2)
                 FROM tray_background_intervals
                 WHERE started_utc_ms < ?2
                   AND COALESCE(ended_utc_ms, ?2) > ?1
                   AND (?3 IS NULL OR application_identity IN (SELECT value FROM json_each(?3)))",
            )?;
            let rows = statement.query_map(
                params![range_started_utc_ms, range_ended_utc_ms, source_filter],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                },
            )?;
            for row in rows {
                let (identity, started, ended) = row?;
                let interval =
                    clipped_interval(started, ended, range_started_utc_ms, range_ended_utc_ms);
                let application = applications.entry(identity).or_default();
                application.open_intervals.push(interval);
                application.segments.push(TimelineSegment {
                    started_utc_ms: interval.0,
                    ended_utc_ms: interval.1,
                    displayed: false,
                    focused: false,
                    inferred_tray: true,
                });
            }
        }
        {
            let mut statement = self.connection.prepare(
                "SELECT focused_application_identity,
                        SUM(keyboard_count), SUM(left_click_count),
                        SUM(middle_click_count), SUM(right_click_count)
                 FROM input_minute_buckets
                 WHERE minute_started_utc_ms < ?2
                   AND minute_started_utc_ms + 60000 > ?1
                   AND (?3 IS NULL OR focused_application_identity IN (SELECT value FROM json_each(?3)))
                 GROUP BY focused_application_identity",
            )?;
            let rows = statement.query_map(
                params![range_started_utc_ms, range_ended_utc_ms, source_filter],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, i64>(4)?,
                    ))
                },
            )?;
            for row in rows {
                let (Some(identity), keyboard, left, middle, right) = row? else {
                    continue;
                };
                let application = applications.entry(identity).or_default();
                application.keyboard_count = nonnegative_u64(keyboard);
                application.left_click_count = nonnegative_u64(left);
                application.middle_click_count = nonnegative_u64(middle);
                application.right_click_count = nonnegative_u64(right);
            }
        }

        let hidden = self.system_component_identities()?;
        applications.retain(|identity, _| !hidden.contains(identity));
        let mut timeline_applications = Vec::with_capacity(applications.len());
        for (identity, mut working) in self.merge_working_applications(applications)? {
            working
                .segments
                .sort_unstable_by_key(|segment| (segment.started_utc_ms, segment.ended_utc_ms));
            let opened_ms = union_duration_ms(&working.open_intervals);
            let displayed_ms = union_duration_ms(&working.displayed_intervals);
            let focused_ms = union_duration_ms(&working.focused_intervals);
            let mut windows = working.windows.into_iter().collect::<Vec<_>>();
            windows
                .sort_unstable_by_key(|(instance_id, window)| (window.opened_utc_ms, *instance_id));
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
                segments: working.segments.into(),
            });
        }
        timeline_applications.sort_by(|left, right| {
            right
                .focused_ms
                .cmp(&left.focused_ms)
                .then_with(|| right.opened_ms.cmp(&left.opened_ms))
                .then_with(|| left.display_name.cmp(&right.display_name))
        });

        let input_totals = self.connection.query_row(
            "SELECT COALESCE(SUM(keyboard_count), 0),
                    COALESCE(SUM(left_click_count), 0),
                    COALESCE(SUM(middle_click_count), 0),
                    COALESCE(SUM(right_click_count), 0)
             FROM input_minute_buckets
             WHERE minute_started_utc_ms < ?2
               AND minute_started_utc_ms + 60000 > ?1",
            params![range_started_utc_ms, range_ended_utc_ms],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            },
        )?;
        let mut gap_statement = self.connection.prepare(
            "SELECT data_class, started_utc_ms, ended_utc_ms, reason
             FROM data_availability
             WHERE status = 'monitoring_gap' AND started_utc_ms < ?2 AND ended_utc_ms > ?1
             ORDER BY started_utc_ms",
        )?;
        let gaps = gap_statement
            .query_map(params![range_started_utc_ms, range_ended_utc_ms], |row| {
                Ok(TimelineGap {
                    data_class: row.get(0)?,
                    started_utc_ms: row.get(1)?,
                    ended_utc_ms: row.get(2)?,
                    reason: row.get(3)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        Ok(TimelineSnapshot {
            range_started_utc_ms,
            range_ended_utc_ms,
            applications: timeline_applications,
            keyboard_count: nonnegative_u64(input_totals.0),
            left_click_count: nonnegative_u64(input_totals.1),
            middle_click_count: nonnegative_u64(input_totals.2),
            right_click_count: nonnegative_u64(input_totals.3),
            recent_input_minutes: self.input().stored_minutes_near(unix_time_ms())?,
            monitoring_gaps: gaps,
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
    pub(crate) segments: Vec<TimelineSegment>,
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
    use crate::fixtures::{event_batch, window_event};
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
    fn icon_sources_are_read_through_indexes_without_scanning_history() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        let plan = storage
            .connection
            .prepare(&format!("EXPLAIN QUERY PLAN {ICON_SOURCES_QUERY}"))
            .unwrap()
            .query_map([], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(
            plan.iter().all(|step| !step.starts_with("SCAN")),
            "{plan:?}"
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
