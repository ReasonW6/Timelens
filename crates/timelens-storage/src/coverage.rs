//! How much of a range was observed, and where data is missing.

use rusqlite::params;

use super::{Result, Timeline};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CoverageGap {
    pub data_class: String,
    pub started_utc_ms: i64,
    pub ended_utc_ms: i64,
    pub reason: String,
}

impl Timeline<'_> {
    /// How much of the range was observed, and every interval with missing data.
    pub fn coverage(&self, start: i64, end: i64) -> Result<(u64, Vec<CoverageGap>)> {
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
        let mut gaps = self.storage.connection.prepare("SELECT data_class,started_utc_ms,ended_utc_ms,reason FROM data_availability WHERE started_utc_ms<?2 AND ended_utc_ms>?1")?;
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
        let mut system=self.storage.connection.prepare("SELECT kind,started_utc_ms,ended_utc_ms FROM system_intervals WHERE kind IN ('global_pause','privacy_exclusion','session_disconnected','secure_desktop','clock_discontinuity') AND started_utc_ms<?2 AND ended_utc_ms>?1")?;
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
            .filter(|g| g.data_class == "activity")
            .map(|g| (g.started_utc_ms, g.ended_utc_ms))
            .collect::<Vec<_>>();
        Ok((
            (end - start) as u64
                - super::timeline::union_duration_ms(&uncovered).min((end - start) as u64),
            missing,
        ))
    }
}
