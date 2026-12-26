//! Every record at once: the same totals the timeline gives, read as one stream
//! so that memory follows the applications and windows, not the history.
use std::collections::{HashMap, hash_map::Entry};

use rusqlite::params;

use super::{
    Result, StorageError, Timeline, TimelineApplication, TimelineSegment, TimelineSnapshot,
    TimelineWindow,
    collection::merge_group,
    timeline::{Reach, TRAY_QUERY, WINDOWS_QUERY, duration_ms, union_duration_ms},
};

/// The first moment anything can be recorded at.
const FIRST_UTC_MS: i64 = 1;

/// Stretches of one kind closer than this share of all time join into one. The
/// statistics draw their bar in 400 cells, so what joins is a third of a cell
/// at most, and an application keeps no more than one stretch of a kind per share.
const SEGMENT_SHARES: i64 = 1_200;

// Newest end first, which the index gives without sorting.
pub(crate) const CLOSED_STATES_QUERY: &str =
    "SELECT window_instance_id, started_utc_ms, ended_utc_ms, displayed OR focused, focused
     FROM window_state_intervals
     WHERE ended_utc_ms > ?1 AND +started_utc_ms < ?2
     ORDER BY ended_utc_ms DESC";
const OPEN_STATES_QUERY: &str =
    "SELECT window_instance_id, started_utc_ms, displayed OR focused, focused
     FROM window_state_intervals
     WHERE ended_utc_ms IS NULL AND +started_utc_ms < ?1";

/// The union of intervals that come newest end first.
#[derive(Default)]
struct Union {
    total_ms: u64,
    current: Option<(i64, i64)>,
}

impl Union {
    fn add(&mut self, (started, ended): (i64, i64)) {
        if ended <= started {
            return;
        }
        match &mut self.current {
            Some(current) if ended >= current.0 => current.0 = current.0.min(started),
            current => {
                let done = current.replace((started, ended));
                self.total_ms = self.total_ms.saturating_add(length(done));
            }
        }
    }

    fn total(self) -> u64 {
        self.total_ms.saturating_add(length(self.current))
    }
}

fn length(interval: Option<(i64, i64)>) -> u64 {
    interval.map_or(0, |(started, ended)| duration_ms(started, ended))
}

/// Stretches of one kind that come newest end first, those less than `gap` apart
/// joined into one.
#[derive(Default)]
struct Stretches(Vec<(i64, i64)>);

impl Stretches {
    fn add(&mut self, (started, ended): (i64, i64), gap: i64) {
        if ended <= started {
            return;
        }
        match self.0.last_mut() {
            Some(last) if last.0.saturating_sub(ended) < gap => last.0 = last.0.min(started),
            _ => self.0.push((started, ended)),
        }
    }
}

#[derive(Default)]
struct Totals {
    open_intervals: Vec<(i64, i64)>,
    displayed: Union,
    focused: Union,
    /// By whether they are focused, only displayed, or neither.
    stretches: [Stretches; 3],
    tray: Vec<(i64, i64)>,
    windows: Vec<(i64, TimelineWindow)>,
    input: [u64; 4],
}

impl Timeline<'_> {
    /// Everything recorded up to `end`, with the totals [`Timeline::between`]
    /// would give. Only the segments differ: those of one kind too close together
    /// to tell apart across the whole history are joined, so there are never more
    /// than a few thousand of an application. What they covered before that is in
    /// [`TimelineSnapshot::joined_focus_ms`].
    pub fn all_until(&self, end: i64) -> Result<TimelineSnapshot> {
        self.totals_between(FIRST_UTC_MS, end)
    }

    /// The same for the part of the records within a range.
    pub(crate) fn totals_between(&self, start: i64, end: i64) -> Result<TimelineSnapshot> {
        if start < FIRST_UTC_MS || end <= start {
            return Err(StorageError::InvalidRequest("timeline range is invalid"));
        }
        let storage = self.storage;
        let reach = Reach {
            start,
            end,
            observed: storage.observed_until()?,
        };
        let mut groups = Groups {
            hidden: storage.system_component_identities()?,
            edges: storage.merge_edges()?,
            by_identity: HashMap::new(),
            totals: Vec::new(),
        };
        let everything = params![start, end, None::<&str>];

        let mut earliest = end;
        // Which application each window belongs to, and where it is in its list.
        let mut owners = HashMap::<i64, (usize, usize)>::new();
        let mut windows = storage.connection.prepare(WINDOWS_QUERY)?;
        for row in windows.query_map(everything, |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<i64>>(3)?,
            ))
        })? {
            let (instance, identity, opened, closed) = row?;
            let Some((interval, _)) = reach.clip(opened, closed) else {
                continue;
            };
            let Some(group) = groups.index(identity) else {
                continue;
            };
            earliest = earliest.min(interval.0);
            let totals = &mut groups.totals[group].1;
            owners.insert(instance, (group, totals.windows.len()));
            totals.open_intervals.push(interval);
            totals.windows.push((
                instance,
                TimelineWindow {
                    number: 0,
                    opened_utc_ms: interval.0,
                    ended_utc_ms: interval.1,
                    opened_ms: duration_ms(interval.0, interval.1),
                    displayed_ms: 0,
                    focused_ms: 0,
                    background_ms: 0,
                },
            ));
        }
        let mut tray = storage.connection.prepare(TRAY_QUERY)?;
        for row in tray.query_map(everything, |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<i64>>(2)?,
            ))
        })? {
            let (identity, started, ended) = row?;
            let Some((interval, _)) = reach.clip(started, ended) else {
                continue;
            };
            let Some(group) = groups.index(identity) else {
                continue;
            };
            earliest = earliest.min(interval.0);
            let totals = &mut groups.totals[group].1;
            totals.open_intervals.push(interval);
            totals.tray.push(interval);
        }
        for (identity, input) in storage.application_input(start, end, None)? {
            if let Some(group) = groups.index(identity) {
                for (sum, count) in groups.totals[group].1.input.iter_mut().zip(input) {
                    *sum = sum.saturating_add(count);
                }
            }
        }

        let gap = (end - earliest) / SEGMENT_SHARES;
        let mut focused_at_all = Union::default();
        let mut add = |instance: i64, interval: (i64, i64), displayed: bool, focused: bool| {
            // A state never outlives its window, so one without it is hidden.
            let Some(&(group, window)) = owners.get(&instance) else {
                return;
            };
            let totals = &mut groups.totals[group].1;
            // The states of one window follow each other, so their lengths add up.
            let window = &mut totals.windows[window].1;
            let ms = duration_ms(interval.0, interval.1);
            if displayed {
                window.displayed_ms = window.displayed_ms.saturating_add(ms);
                totals.displayed.add(interval);
            }
            if focused {
                window.focused_ms = window.focused_ms.saturating_add(ms);
                totals.focused.add(interval);
                focused_at_all.add(interval);
            }
            let kind = if focused {
                0
            } else if displayed {
                1
            } else {
                2
            };
            totals.stretches[kind].add(interval, gap);
        };
        // The few states still open, in the same order, to weave in among the
        // closed ones: after the clock went back they need not be the newest.
        let mut open = storage
            .connection
            .prepare(OPEN_STATES_QUERY)?
            .query_map([end], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, bool>(2)?,
                    row.get::<_, bool>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .filter_map(|(instance, started, displayed, focused)| {
                let (interval, _) = reach.clip(started, None)?;
                Some((instance, interval, displayed, focused))
            })
            .collect::<Vec<_>>();
        open.sort_unstable_by_key(|(_, interval, ..)| interval.1);
        let mut closed = storage.connection.prepare(CLOSED_STATES_QUERY)?;
        for row in closed.query_map(params![start, end], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, bool>(3)?,
                row.get::<_, bool>(4)?,
            ))
        })? {
            let (instance, started, ended, displayed, focused) = row?;
            let Some((interval, _)) = reach.clip(started, Some(ended)) else {
                continue;
            };
            while let Some(&(instance, newer, displayed, focused)) = open.last()
                && newer.1 >= interval.1
            {
                add(instance, newer, displayed, focused);
                open.pop();
            }
            add(instance, interval, displayed, focused);
        }
        for (instance, interval, displayed, focused) in open.into_iter().rev() {
            add(instance, interval, displayed, focused);
        }

        let applications = groups
            .totals
            .into_iter()
            .map(|(identity, totals)| {
                totals.finish(storage.application_display_name(&identity)?, identity)
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(TimelineSnapshot {
            joined_focus_ms: Some(focused_at_all.total()),
            ..storage.snapshot_of(start, end, applications)?
        })
    }
}

/// Totals by merge group; hidden identities have none.
struct Groups {
    hidden: std::collections::BTreeSet<String>,
    edges: Vec<(String, String)>,
    by_identity: HashMap<String, Option<usize>>,
    /// Each with the group's root, as the timeline names it.
    totals: Vec<(String, Totals)>,
}

impl Groups {
    fn index(&mut self, identity: String) -> Option<usize> {
        let entry = match self.by_identity.entry(identity) {
            Entry::Occupied(known) => return *known.get(),
            Entry::Vacant(entry) => entry,
        };
        if self.hidden.contains(entry.key()) {
            return *entry.insert(None);
        }
        let root = merge_group(entry.key(), &self.edges)
            .pop_first()
            .unwrap_or_else(|| entry.key().clone());
        let index = self
            .totals
            .iter()
            .position(|(known, _)| *known == root)
            .unwrap_or_else(|| {
                self.totals.push((root, Totals::default()));
                self.totals.len() - 1
            });
        *entry.insert(Some(index))
    }
}

impl Totals {
    fn finish(mut self, display_name: String, identity: String) -> Result<TimelineApplication> {
        self.windows
            .sort_unstable_by_key(|(instance, window)| (window.opened_utc_ms, *instance));
        let windows = self
            .windows
            .into_iter()
            .enumerate()
            .map(|(index, (_, window))| TimelineWindow {
                number: index + 1,
                background_ms: window.opened_ms.saturating_sub(window.displayed_ms),
                ..window
            })
            .collect::<Vec<_>>();
        let opened_ms = union_duration_ms(&self.open_intervals);
        let displayed_ms = self.displayed.total();
        let [focused, displayed, hidden] = self.stretches;
        let kinds = [
            (focused.0, true, true, false),
            (displayed.0, true, false, false),
            (hidden.0, false, false, false),
            (self.tray, false, false, true),
        ];
        let mut segments = kinds
            .into_iter()
            .flat_map(|(stretches, displayed, focused, inferred_tray)| {
                stretches
                    .into_iter()
                    .map(move |(started_utc_ms, ended_utc_ms)| TimelineSegment {
                        started_utc_ms,
                        ended_utc_ms,
                        displayed,
                        focused,
                        inferred_tray,
                    })
            })
            .collect::<Vec<_>>();
        segments.sort_unstable_by_key(|segment| (segment.started_utc_ms, segment.ended_utc_ms));
        let [
            keyboard_count,
            left_click_count,
            middle_click_count,
            right_click_count,
        ] = self.input;
        Ok(TimelineApplication {
            identity,
            display_name,
            opened_ms,
            displayed_ms,
            focused_ms: self.focused.total(),
            background_ms: opened_ms.saturating_sub(displayed_ms),
            window_count: windows.len(),
            keyboard_count,
            left_click_count,
            middle_click_count,
            right_click_count,
            windows: windows.into(),
            segments: segments.into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures;

    #[test]
    fn closed_states_come_in_order_from_the_index() {
        let (_dir, s) = fixtures::storage();
        fixtures::assert_reads_through(
            &s,
            CLOSED_STATES_QUERY,
            &["window_states_by_end (ended_utc_ms>?)"],
        );
        fixtures::assert_reads_through(
            &s,
            OPEN_STATES_QUERY,
            &["window_states_by_end (ended_utc_ms=?"],
        );
    }

    #[test]
    fn a_long_history_keeps_few_segments_without_losing_time() {
        let (_dir, s) = fixtures::storage();
        // Ten thousand changes of focus in a window open for ten million seconds,
        // but for a pause of a tenth of that in the middle.
        s.connection
            .execute_batch(
                "DELETE FROM window_state_intervals;
                 UPDATE window_instances SET opened_utc_ms = 1000, closed_utc_ms = 10000001000;
                 WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 9999)
                 INSERT INTO window_state_intervals(
                    window_instance_id, started_utc_ms, started_monotonic_ms, start_run_id,
                    start_sequence, ended_utc_ms, ended_monotonic_ms, displayed, focused)
                 SELECT 1, 1000 + i * 1000000, 0, run_id, 100 + i, 1001000 + i * 1000000, 0,
                        i NOT BETWEEN 4500 AND 5499, i NOT BETWEEN 4500 AND 5499 AND i % 2
                 FROM n, collector_runs;",
            )
            .unwrap();
        let end = 10_000_001_000;
        let all = s.timeline().all_until(end).unwrap();
        let app = &all.applications[0];
        assert_eq!(app.opened_ms, 10_000_000_000);
        assert_eq!(app.displayed_ms, 9_000_000_000);
        assert_eq!(app.focused_ms, 4_500_000_000);
        assert_eq!(app.windows[0].focused_ms, 4_500_000_000);
        assert_eq!(all.joined_focus_ms, Some(4_500_000_000));
        assert!(app.segments.len() < 10, "{}", app.segments.len());
        // The pause is still there, and so is where the history starts.
        assert!(app.segments.iter().any(|segment| !segment.displayed
            && segment.started_utc_ms == 1000 + 4_500 * 1_000_000
            && segment.ended_utc_ms == 1000 + 5_500 * 1_000_000));
        assert_eq!(app.segments[0].started_utc_ms, 1000);
        assert_eq!(app.segments[app.segments.len() - 1].ended_utc_ms, end);
        assert!(s.timeline().all_until(1).is_err());
    }
}
