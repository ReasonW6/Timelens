//! How much of a range was observed, and where data is missing.

use rusqlite::params;

use super::{Result, StorageError, Timeline};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CoverageGap {
    pub data_class: String,
    pub started_utc_ms: i64,
    pub ended_utc_ms: i64,
    pub reason: String,
}

const MISSING_DATA_QUERY: &str = "SELECT data_class, started_utc_ms, ended_utc_ms, reason
     FROM data_availability WHERE ended_utc_ms > ?1 AND +started_utc_ms < ?2";
const UNOBSERVED_SYSTEM_QUERY: &str = "SELECT kind, started_utc_ms, ended_utc_ms
     FROM system_intervals
     WHERE kind IN ('global_pause', 'privacy_exclusion', 'session_disconnected',
                    'secure_desktop', 'clock_discontinuity')
       AND ended_utc_ms > ?1 AND +started_utc_ms < ?2";

impl Timeline<'_> {
    /// How much of the range was observed, and every interval with missing data.
    /// What the user deleted of one application is listed, but the range counts as
    /// observed: the others' records of that time are all there, and which one it
    /// was is not kept.
    pub fn coverage(&self, start: i64, end: i64) -> Result<(u64, Vec<CoverageGap>)> {
        if end <= start {
            return Err(StorageError::InvalidRequest("coverage range is invalid"));
        }
        let mut observed = self.storage.connection.prepare("SELECT first_observed_utc_ms,last_observed_utc_ms FROM collector_runs WHERE first_observed_utc_ms<?2 AND last_observed_utc_ms>?1")?;
        let mut intervals = observed
            .query_map(params![start, end], |r| {
                Ok((r.get::<_, i64>(0)?.max(start), r.get::<_, i64>(1)?.min(end)))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        intervals.sort_unstable();
        let mut union = Vec::<(i64, i64)>::new();
        for (s, e) in intervals {
            if let Some(last) = union.last_mut()
                && s <= last.1
            {
                last.1 = last.1.max(e);
            } else {
                union.push((s, e));
            }
        }
        let mut missing = vec![];
        let mut cursor = start;
        for (s, e) in &union {
            if *s > cursor {
                missing.push(CoverageGap {
                    started_utc_ms: cursor,
                    ended_utc_ms: *s,
                    data_class: "activity".into(),
                    reason: "unobserved".into(),
                });
            }
            cursor = cursor.max(*e);
        }
        if cursor < end {
            missing.push(CoverageGap {
                started_utc_ms: cursor,
                ended_utc_ms: end,
                data_class: "activity".into(),
                reason: "unobserved".into(),
            });
        }
        let mut gaps = self.storage.connection.prepare(MISSING_DATA_QUERY)?;
        for row in gaps.query_map(params![start, end], |r| {
            Ok(CoverageGap {
                data_class: r.get(0)?,
                started_utc_ms: r.get::<_, i64>(1)?.max(start),
                ended_utc_ms: r.get::<_, i64>(2)?.min(end),
                reason: r.get(3)?,
            })
        })? {
            missing.push(row?);
        }
        let mut system = self.storage.connection.prepare(UNOBSERVED_SYSTEM_QUERY)?;
        for row in system.query_map(params![start, end], |r| {
            Ok(CoverageGap {
                data_class: "activity".into(),
                reason: r.get(0)?,
                started_utc_ms: r.get::<_, i64>(1)?.max(start),
                ended_utc_ms: r.get::<_, i64>(2)?.min(end),
            })
        })? {
            missing.push(row?);
        }
        let uncovered = missing
            .iter()
            .filter(|g| g.data_class == "activity" && g.reason != "user_deleted")
            .map(|g| (g.started_utc_ms, g.ended_utc_ms))
            .collect::<Vec<_>>();
        Ok((
            (end - start) as u64
                - super::timeline::union_duration_ms(&uncovered).min((end - start) as u64),
            missing,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures;

    #[test]
    fn a_range_that_ends_before_it_starts_is_turned_down() {
        let (_dir, s) = fixtures::storage();
        for end in [2_000, 1_000] {
            assert!(matches!(
                s.timeline().coverage(2_000, end),
                Err(StorageError::InvalidRequest(_))
            ));
        }
    }

    #[test]
    fn missing_data_is_read_by_when_it_ends() {
        let (_dir, s) = fixtures::storage();
        fixtures::assert_reads_through(
            &s,
            MISSING_DATA_QUERY,
            &["data_availability_by_end (ended_utc_ms>?)"],
        );
        fixtures::assert_reads_through(
            &s,
            UNOBSERVED_SYSTEM_QUERY,
            &["system_intervals_by_end (ended_utc_ms>?)"],
        );
    }
}
