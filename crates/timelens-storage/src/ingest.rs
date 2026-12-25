//! Accepting collector event batches into the activity tables.
use prost::Message;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use timelens_ipc::{
    CollectorEvent, DailyKeyCounts, EventBatch, IdentitySource, InputMinute, MonitoringGap,
    MonitoringGapReason, PhysicalKeyCount, TrayTransition, TrayTransitionKind, WindowObservation,
    WindowTransitionKind, collector_event,
};

use super::{Ingest, Result, StorageError, collection, unix_time_ms};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowBatchOutcome {
    Stored,
    Duplicate,
}

impl Ingest<'_> {
    pub fn event_batch(&self, batch: &EventBatch) -> Result<WindowBatchOutcome> {
        let before_changes = self.storage.connection.total_changes();
        let last_sequence = batch
            .last_sequence()
            .map_err(|error| StorageError::InvalidBatch(error.to_string()))?;
        let first_event = batch
            .events
            .first()
            .ok_or_else(|| StorageError::InvalidBatch("batch is empty".to_owned()))?;
        validate_event_order(&batch.events)?;
        let batch_checksum = i64::from(crc32fast::hash(&batch.encode_to_vec()));

        let transaction =
            Transaction::new_unchecked(&self.storage.connection, TransactionBehavior::Immediate)?;
        if let Some((stored_last, stored_checksum)) = transaction
            .query_row(
                "SELECT last_sequence, batch_checksum FROM collector_batches
                 WHERE run_id = ?1 AND first_sequence = ?2",
                params![
                    &batch.collector_run_id,
                    to_i64(batch.first_sequence, "sequence")?
                ],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()?
        {
            if stored_last == to_i64(last_sequence, "sequence")?
                && stored_checksum == batch_checksum
            {
                transaction.commit()?;
                return Ok(WindowBatchOutcome::Duplicate);
            }
            return Err(StorageError::InvalidBatch(
                "batch overlaps stored sequence numbers with different content".to_owned(),
            ));
        }

        let prior_run = transaction
            .query_row(
                "SELECT last_sequence, last_observed_utc_ms, last_monotonic_ms
                 FROM collector_runs WHERE run_id = ?1",
                params![&batch.collector_run_id],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                },
            )
            .optional()?;
        match prior_run {
            Some((prior_sequence, prior_utc_ms, prior_monotonic_ms)) => {
                let expected = prior_sequence.checked_add(1).ok_or_else(|| {
                    StorageError::InvalidBatch("stored sequence overflow".to_owned())
                })?;
                if to_i64(batch.first_sequence, "sequence")? != expected {
                    return Err(StorageError::InvalidBatch(format!(
                        "batch sequence is not contiguous; expected {expected}"
                    )));
                }
                if first_event.observed_at_utc_ms < prior_utc_ms
                    || to_i64(first_event.monotonic_ms, "monotonic timestamp")? < prior_monotonic_ms
                {
                    return Err(StorageError::InvalidBatch(
                        "batch timestamps precede the prior durable event".to_owned(),
                    ));
                }
            }
            None => {
                if batch.first_sequence != 1 {
                    return Err(StorageError::InvalidBatch(
                        "a new collector run must begin at sequence 1".to_owned(),
                    ));
                }
                // Only the gap an overflow leaves covers the time since the run before.
                let has_explicit_gap = matches!(
                    &first_event.body,
                    Some(collector_event::Body::MonitoringGap(gap))
                        if gap.reason == MonitoringGapReason::BufferOverflow as i32
                );
                close_stale_runs(
                    &transaction,
                    first_event.observed_at_utc_ms,
                    !has_explicit_gap,
                )?;
                transaction.execute(
                    "INSERT INTO collector_runs (
                        run_id, first_observed_utc_ms, last_observed_utc_ms,
                        last_monotonic_ms, last_sequence
                     ) VALUES (?1, ?2, ?2, ?3, 0)",
                    params![
                        &batch.collector_run_id,
                        first_event.observed_at_utc_ms,
                        to_i64(first_event.monotonic_ms, "monotonic timestamp")?
                    ],
                )?;
            }
        }

        for (offset, event) in batch.events.iter().enumerate() {
            let sequence = batch
                .first_sequence
                .checked_add(offset as u64)
                .ok_or_else(|| StorageError::InvalidBatch("sequence overflow".to_owned()))?;
            ingest_collector_event(&transaction, &batch.collector_run_id, sequence, event)?;
        }

        let last_event = batch.events.last().expect("non-empty batch checked above");
        transaction.execute(
            "UPDATE collector_runs SET
                last_observed_utc_ms = ?2,
                last_monotonic_ms = ?3,
                last_sequence = ?4
             WHERE run_id = ?1",
            params![
                &batch.collector_run_id,
                last_event.observed_at_utc_ms,
                to_i64(last_event.monotonic_ms, "monotonic timestamp")?,
                to_i64(last_sequence, "sequence")?
            ],
        )?;
        transaction.execute(
            "INSERT INTO collector_batches (
                run_id, first_sequence, last_sequence, event_count,
                batch_checksum, persisted_utc_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                &batch.collector_run_id,
                to_i64(batch.first_sequence, "sequence")?,
                to_i64(last_sequence, "sequence")?,
                batch.events.len() as i64,
                batch_checksum,
                unix_time_ms()
            ],
        )?;
        transaction.commit()?;
        self.storage.timeline_cache.borrow_mut().ingested(
            before_changes,
            self.storage.connection.total_changes(),
            batch,
            prior_run.is_none(),
        );
        Ok(WindowBatchOutcome::Stored)
    }
}

fn validate_event_order(events: &[CollectorEvent]) -> Result<()> {
    for event in events {
        if event.observed_at_utc_ms <= 0 || event.monotonic_ms > i64::MAX as u64 {
            return Err(StorageError::InvalidBatch(
                "event timestamp is outside the supported range".to_owned(),
            ));
        }
    }
    if events.windows(2).any(|pair| {
        pair[1].observed_at_utc_ms < pair[0].observed_at_utc_ms
            || pair[1].monotonic_ms < pair[0].monotonic_ms
    }) {
        return Err(StorageError::InvalidBatch(
            "event timestamps are not monotonic within the batch".to_owned(),
        ));
    }
    Ok(())
}

fn close_stale_runs(
    transaction: &Transaction<'_>,
    resumed_at_utc_ms: i64,
    record_restart_gap: bool,
) -> Result<()> {
    // The gap starts where the latest run stopped. After a clock rollback an older
    // run can hold a later timestamp, which would hide a gap behind it.
    let last_reliable = transaction
        .query_row(
            "SELECT last_observed_utc_ms FROM collector_runs ORDER BY rowid DESC LIMIT 1",
            [],
            |row| row.get::<_, i64>(0),
        )
        .optional()?;
    let Some(last_reliable) = last_reliable else {
        return Ok(());
    };

    // Open activity ends at its run's last event. A new run that begins earlier than
    // that means the clock went back; ending the old activity where the new run
    // begins keeps the repeated span from being counted twice.
    const LEFT_OPEN: [(&str, &str, &str); 3] = [
        (
            "SELECT states.state_id, instances.application_identity,
                    states.started_utc_ms, states.started_monotonic_ms,
                    runs.last_observed_utc_ms, runs.last_monotonic_ms
             FROM window_state_intervals AS states
             JOIN window_instances AS instances
               ON instances.instance_id = states.window_instance_id
             JOIN collector_runs AS runs ON runs.run_id = instances.run_id
             WHERE states.ended_utc_ms IS NULL",
            "UPDATE window_state_intervals SET ended_utc_ms = ?2, ended_monotonic_ms = ?3
             WHERE state_id = ?1",
            "DELETE FROM window_state_intervals WHERE state_id = ?1",
        ),
        (
            "SELECT instances.instance_id, instances.application_identity,
                    instances.opened_utc_ms, instances.opened_monotonic_ms,
                    runs.last_observed_utc_ms, runs.last_monotonic_ms
             FROM window_instances AS instances
             JOIN collector_runs AS runs ON runs.run_id = instances.run_id
             WHERE instances.closed_utc_ms IS NULL",
            "UPDATE window_instances SET closed_utc_ms = ?2, closed_monotonic_ms = ?3
             WHERE instance_id = ?1",
            "DELETE FROM window_instances WHERE instance_id = ?1
               AND NOT EXISTS (SELECT 1 FROM window_state_intervals
                   WHERE window_instance_id = window_instances.instance_id)",
        ),
        (
            "SELECT tray.interval_id, tray.application_identity,
                    tray.started_utc_ms, tray.started_monotonic_ms,
                    runs.last_observed_utc_ms, runs.last_monotonic_ms
             FROM tray_background_intervals AS tray
             JOIN collector_runs AS runs ON runs.run_id = tray.start_run_id
             WHERE tray.ended_utc_ms IS NULL",
            "UPDATE tray_background_intervals SET ended_utc_ms = ?2, ended_monotonic_ms = ?3
             WHERE interval_id = ?1",
            "DELETE FROM tray_background_intervals WHERE interval_id = ?1",
        ),
    ];
    for (left_open, end, remove) in LEFT_OPEN {
        let rows = transaction
            .prepare(left_open)?
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (id, identity, started, started_monotonic, observed, observed_monotonic) in rows {
            let reached = observed.min(resumed_at_utc_ms);
            let last = end_before_deletions(transaction, &identity, reached)?;
            // A deletion moved its start past the last event, or takes all of it: as
            // when such a window closes, nothing is left. One that a clock set back
            // leaves without a length stays, as nothing of it was deleted.
            if (started > observed || (last < reached && last < started))
                && transaction.execute(remove, params![id])? == 1
            {
                continue;
            }
            let monotonic = observed_monotonic.saturating_sub(observed.saturating_sub(last));
            transaction.execute(
                end,
                params![id, last.max(started), monotonic.max(started_monotonic)],
            )?;
        }
    }
    if record_restart_gap && resumed_at_utc_ms > last_reliable {
        // Neither windows nor input were watched meanwhile.
        for data_class in ["activity", "input"] {
            transaction.execute(
                "INSERT INTO data_availability (
                    data_class, status, started_utc_ms, ended_utc_ms, reason
                 ) VALUES (?1, 'monitoring_gap', ?2, ?3, 'collector_restart')",
                params![data_class, last_reliable, resumed_at_utc_ms],
            )?;
        }
    }
    Ok(())
}

fn ingest_collector_event(
    transaction: &Transaction<'_>,
    run_id: &[u8],
    sequence: u64,
    event: &CollectorEvent,
) -> Result<()> {
    let transition = match event.body.as_ref() {
        Some(collector_event::Body::SystemInterval(interval)) => {
            return collection::ingest_system_interval(transaction, event, interval);
        }
        Some(collector_event::Body::WindowTransition(transition)) => transition,
        Some(collector_event::Body::MonitoringGap(gap)) => {
            return ingest_monitoring_gap(transaction, event, gap);
        }
        Some(collector_event::Body::InputMinute(minute)) => {
            return ingest_input_minute(transaction, event, minute);
        }
        Some(collector_event::Body::DailyKeyCounts(keys)) => {
            return ingest_daily_key_counts(transaction, keys);
        }
        Some(collector_event::Body::TrayTransition(transition)) => {
            return ingest_tray_transition(transaction, run_id, sequence, event, transition);
        }
        None => {
            return Err(StorageError::InvalidBatch(
                "collector event body is missing".to_owned(),
            ));
        }
    };
    let kind = WindowTransitionKind::try_from(transition.kind)
        .map_err(|_| StorageError::InvalidBatch("window transition kind is invalid".to_owned()))?;
    if kind == WindowTransitionKind::Unspecified {
        return Err(StorageError::InvalidBatch(
            "window transition kind is unspecified".to_owned(),
        ));
    }
    let window = transition.window.as_ref().ok_or_else(|| {
        StorageError::InvalidBatch("window transition facts are missing".to_owned())
    })?;
    upsert_application(transaction, run_id, sequence, event, window)?;

    match kind {
        WindowTransitionKind::Opened => {
            open_window_instance(transaction, run_id, sequence, event, window)
        }
        WindowTransitionKind::Updated => {
            update_window_instance(transaction, run_id, sequence, event, window)
        }
        WindowTransitionKind::Closed => {
            close_window_instance(transaction, run_id, sequence, event, window)
        }
        WindowTransitionKind::Unspecified => unreachable!("checked above"),
    }
}

fn ingest_tray_transition(
    transaction: &Transaction<'_>,
    run_id: &[u8],
    sequence: u64,
    event: &CollectorEvent,
    transition: &TrayTransition,
) -> Result<()> {
    let kind = TrayTransitionKind::try_from(transition.kind)
        .map_err(|_| StorageError::InvalidBatch("tray transition kind is invalid".to_owned()))?;
    if kind == TrayTransitionKind::Unspecified
        || transition.process_id == 0
        || transition.process_started_at_100ns == 0
    {
        return Err(StorageError::InvalidBatch(
            "tray transition facts are invalid".to_owned(),
        ));
    }
    let application_exists = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM applications WHERE identity = ?1)",
        params![&transition.application_identity],
        |row| row.get::<_, bool>(0),
    )?;
    if !application_exists {
        let identity_source = if transition.application_identity.starts_with("aumid:") {
            IdentitySource::ProcessAppUserModelId
        } else if transition.application_identity.starts_with("package:") {
            IdentitySource::Package
        } else if transition.application_identity.starts_with("path:") {
            IdentitySource::ExecutablePath
        } else {
            return Err(StorageError::InvalidBatch(
                "tray transition refers to an unknown application identity type".to_owned(),
            ));
        };
        transaction.execute(
            "INSERT INTO applications (
                identity, identity_source, first_observed_utc_ms, last_observed_utc_ms
             ) VALUES (?1, ?2, ?3, ?3)",
            params![
                &transition.application_identity,
                identity_source as i32,
                event.observed_at_utc_ms
            ],
        )?;
    }
    let open_interval = transaction
        .query_row(
            "SELECT interval_id FROM tray_background_intervals
             WHERE application_identity = ?1 AND process_id = ?2
               AND process_started_at_100ns = ?3 AND ended_utc_ms IS NULL",
            params![
                &transition.application_identity,
                i64::from(transition.process_id),
                to_i64(transition.process_started_at_100ns, "process start time")?
            ],
            |row| row.get::<_, i64>(0),
        )
        .optional()?;
    match (kind, open_interval) {
        (TrayTransitionKind::Started, None) => {
            let (started, monotonic) =
                start_of_event(transaction, &transition.application_identity, event)?;
            transaction.execute(
                "INSERT INTO tray_background_intervals (
                    application_identity, process_id, process_started_at_100ns,
                    started_utc_ms, started_monotonic_ms, start_run_id, start_sequence
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    &transition.application_identity,
                    i64::from(transition.process_id),
                    to_i64(transition.process_started_at_100ns, "process start time")?,
                    started,
                    monotonic,
                    run_id,
                    to_i64(sequence, "sequence")?
                ],
            )?;
        }
        (TrayTransitionKind::Ended, Some(interval_id)) => {
            let (ended, monotonic) =
                end_of_event(transaction, &transition.application_identity, event)?;
            // Ending before it starts, it lies wholly in deleted history.
            if transaction.execute(
                "DELETE FROM tray_background_intervals
                 WHERE interval_id = ?1 AND started_utc_ms > ?2",
                params![interval_id, ended],
            )? == 1
            {
                return Ok(());
            }
            transaction.execute(
                "UPDATE tray_background_intervals SET
                    ended_utc_ms = ?2, ended_monotonic_ms = ?3,
                    end_run_id = ?4, end_sequence = ?5
                 WHERE interval_id = ?1",
                params![
                    interval_id,
                    ended,
                    monotonic,
                    run_id,
                    to_i64(sequence, "sequence")?
                ],
            )?;
        }
        (TrayTransitionKind::Started, Some(_)) => {
            return Err(StorageError::InvalidBatch(
                "tray background started while already open".to_owned(),
            ));
        }
        (TrayTransitionKind::Ended, None) => {
            return Err(StorageError::InvalidBatch(
                "tray background ended without an open interval".to_owned(),
            ));
        }
        (TrayTransitionKind::Unspecified, _) => unreachable!("checked above"),
    }
    Ok(())
}

fn ingest_monitoring_gap(
    transaction: &Transaction<'_>,
    event: &CollectorEvent,
    gap: &MonitoringGap,
) -> Result<()> {
    let ended_at_utc_ms = gap.ended_at_utc_ms.unwrap_or(event.observed_at_utc_ms);
    if gap.started_at_utc_ms <= 0
        || gap.started_at_utc_ms > ended_at_utc_ms
        || ended_at_utc_ms > event.observed_at_utc_ms
    {
        return Err(StorageError::InvalidBatch(
            "monitoring gap range is invalid".to_owned(),
        ));
    }
    let (reason, data_classes): (&str, &[&str]) = match MonitoringGapReason::try_from(gap.reason)
        .map_err(|_| StorageError::InvalidBatch("monitoring gap reason is invalid".to_owned()))?
    {
        MonitoringGapReason::BufferOverflow => ("buffer_overflow", &["activity", "input"]),
        // The schema has no reason of its own for the last two, so each is stored
        // as the known one closest to it.
        MonitoringGapReason::InputOverflow | MonitoringGapReason::InputInterrupted => {
            ("input_overflow", &["input"])
        }
        MonitoringGapReason::SessionUnknown => ("collector_restart", &["activity", "input"]),
        MonitoringGapReason::Unspecified => {
            return Err(StorageError::InvalidBatch(
                "monitoring gap reason is unspecified".to_owned(),
            ));
        }
    };
    for data_class in data_classes {
        // The collector reports a gap that lasts piece by piece. What goes on where
        // the last one of its kind ended, or overlaps it, is the same gap.
        let joined = transaction.execute(
            "UPDATE data_availability SET
                started_utc_ms = MIN(started_utc_ms, ?2),
                ended_utc_ms = MAX(ended_utc_ms, ?3)
             WHERE availability_id = (
                    SELECT MAX(availability_id) FROM data_availability
                    WHERE data_class = ?1 AND status = 'monitoring_gap' AND reason = ?4
                )
               AND started_utc_ms <= ?3 AND ended_utc_ms >= ?2",
            params![data_class, gap.started_at_utc_ms, ended_at_utc_ms, reason],
        )?;
        if joined > 0 {
            continue;
        }
        transaction.execute(
            "INSERT INTO data_availability (
                data_class, status, started_utc_ms, ended_utc_ms, reason
             ) VALUES (?1, 'monitoring_gap', ?2, ?3, ?4)",
            params![data_class, gap.started_at_utc_ms, ended_at_utc_ms, reason],
        )?;
    }
    Ok(())
}

fn ingest_input_minute(
    transaction: &Transaction<'_>,
    event: &CollectorEvent,
    minute: &InputMinute,
) -> Result<()> {
    validate_input_minute(event, minute)?;
    // A minute the user has deleted of its application since stays deleted;
    // the daily counts never lose it, as they do not on deletion either. So does
    // a minute of an application whose whole history the user just deleted,
    // which took the application with it: it must not reject the collector's
    // run. An application missing for any other reason still rejects the batch.
    let deleted = match &minute.focused_application_identity {
        Some(identity) => {
            let started = minute.minute_started_at_utc_ms;
            start_after_deletions(transaction, identity, started)? >= started + 60_000
                || transaction.query_row(
                    "SELECT NOT EXISTS(SELECT 1 FROM applications WHERE identity = ?1)
                     AND EXISTS(SELECT 1 FROM deleted_application_stretches
                         WHERE application_identity = ?1)",
                    params![identity],
                    |row| row.get::<_, bool>(0),
                )?
        }
        None => false,
    };
    if !minute.anonymous_only {
        if !deleted {
            let existing_bucket = transaction
                .query_row(
                    "SELECT bucket_id FROM input_minute_buckets
                 WHERE minute_started_utc_ms = ?1
                   AND timezone_offset_minutes = ?2
                   AND focused_application_identity IS ?3",
                    params![
                        minute.minute_started_at_utc_ms,
                        minute.timezone_offset_minutes,
                        &minute.focused_application_identity
                    ],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?;
            if let Some(bucket_id) = existing_bucket {
                transaction.execute(
                    "UPDATE input_minute_buckets SET
                    keyboard_count = keyboard_count + ?2,
                    left_click_count = left_click_count + ?3,
                    middle_click_count = middle_click_count + ?4,
                    right_click_count = right_click_count + ?5
                 WHERE bucket_id = ?1",
                    params![
                        bucket_id,
                        i64::from(minute.keyboard_count),
                        i64::from(minute.left_click_count),
                        i64::from(minute.middle_click_count),
                        i64::from(minute.right_click_count)
                    ],
                )?;
            } else {
                transaction.execute(
                    "INSERT INTO input_minute_buckets (
                    minute_started_utc_ms, timezone_offset_minutes, local_date,
                    focused_application_identity, keyboard_count, left_click_count,
                    middle_click_count, right_click_count
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        minute.minute_started_at_utc_ms,
                        minute.timezone_offset_minutes,
                        &minute.local_date,
                        &minute.focused_application_identity,
                        i64::from(minute.keyboard_count),
                        i64::from(minute.left_click_count),
                        i64::from(minute.middle_click_count),
                        i64::from(minute.right_click_count)
                    ],
                )?;
            }
        }

        add_key_counts(
            transaction,
            &minute.local_date,
            minute.timezone_offset_minutes,
            &minute.key_counts,
        )?;
    }
    transaction.execute(
        "INSERT INTO anonymous_daily_input_ledger (
            local_date, timezone_offset_minutes, keyboard_count,
            left_click_count, middle_click_count, right_click_count
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (local_date, timezone_offset_minutes) DO UPDATE SET
            keyboard_count = keyboard_count + excluded.keyboard_count,
            left_click_count = left_click_count + excluded.left_click_count,
            middle_click_count = middle_click_count + excluded.middle_click_count,
            right_click_count = right_click_count + excluded.right_click_count",
        params![
            &minute.local_date,
            minute.timezone_offset_minutes,
            i64::from(minute.keyboard_count),
            i64::from(minute.left_click_count),
            i64::from(minute.middle_click_count),
            i64::from(minute.right_click_count)
        ],
    )?;
    Ok(())
}

fn ingest_daily_key_counts(transaction: &Transaction<'_>, keys: &DailyKeyCounts) -> Result<()> {
    if keys.key_counts.is_empty()
        || !(-1_440..=1_440).contains(&keys.timezone_offset_minutes)
        || !valid_local_date(&keys.local_date)
    {
        return Err(StorageError::InvalidBatch(
            "daily key counts are incomplete".to_owned(),
        ));
    }
    validate_key_counts(&keys.key_counts)?;
    add_key_counts(
        transaction,
        &keys.local_date,
        keys.timezone_offset_minutes,
        &keys.key_counts,
    )
}

fn add_key_counts(
    transaction: &Transaction<'_>,
    local_date: &str,
    timezone_offset_minutes: i32,
    keys: &[PhysicalKeyCount],
) -> Result<()> {
    for key in keys {
        transaction.execute(
            "INSERT INTO daily_physical_key_frequency (
                local_date, timezone_offset_minutes, scan_code,
                keyboard_layout, key_count
             ) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (
                local_date, timezone_offset_minutes, scan_code, keyboard_layout
             ) DO UPDATE SET key_count = key_count + excluded.key_count",
            params![
                local_date,
                timezone_offset_minutes,
                i64::from(key.scan_code),
                to_i64(key.keyboard_layout, "keyboard layout")?,
                i64::from(key.count)
            ],
        )?;
    }
    Ok(())
}

fn valid_local_date(date: &str) -> bool {
    let date = date.as_bytes();
    date.len() == 10
        && date[4] == b'-'
        && date[7] == b'-'
        && date
            .iter()
            .enumerate()
            .all(|(index, byte)| matches!(index, 4 | 7) || byte.is_ascii_digit())
}

/// Checks that every key is counted once, and returns the key presses in all.
fn validate_key_counts(keys: &[PhysicalKeyCount]) -> Result<u64> {
    let mut seen = std::collections::HashSet::with_capacity(keys.len());
    let mut total = 0_u64;
    for key in keys {
        if key.scan_code > 0x1ff
            || key.count == 0
            || !seen.insert((key.scan_code, key.keyboard_layout))
        {
            return Err(StorageError::InvalidBatch(
                "input key counts are invalid".to_owned(),
            ));
        }
        total = total
            .checked_add(u64::from(key.count))
            .ok_or_else(|| StorageError::InvalidBatch("input count overflow".to_owned()))?;
    }
    Ok(total)
}

fn validate_input_minute(event: &CollectorEvent, minute: &InputMinute) -> Result<()> {
    if minute.anonymous_only
        && (minute.focused_application_identity.is_some() || !minute.key_counts.is_empty())
    {
        return Err(StorageError::InvalidBatch(
            "anonymous input contains detail".into(),
        ));
    }
    if (!minute.anonymous_only && minute.minute_started_at_utc_ms <= 0)
        || minute.minute_started_at_utc_ms % 60_000 != 0
        || minute.minute_started_at_utc_ms >= event.observed_at_utc_ms
        || !(-1_440..=1_440).contains(&minute.timezone_offset_minutes)
        || !valid_local_date(&minute.local_date)
    {
        return Err(StorageError::InvalidBatch(
            "input minute boundaries are invalid".to_owned(),
        ));
    }
    // Only collectors before protocol 7 say which keys a minute counted.
    let keyboard_total = validate_key_counts(&minute.key_counts)?;
    if (!minute.key_counts.is_empty() && keyboard_total != u64::from(minute.keyboard_count))
        || minute
            .keyboard_count
            .saturating_add(minute.left_click_count)
            .saturating_add(minute.middle_click_count)
            .saturating_add(minute.right_click_count)
            == 0
    {
        return Err(StorageError::InvalidBatch(
            "input minute totals are inconsistent".to_owned(),
        ));
    }
    Ok(())
}

fn upsert_application(
    transaction: &Transaction<'_>,
    run_id: &[u8],
    sequence: u64,
    event: &CollectorEvent,
    window: &WindowObservation,
) -> Result<()> {
    let identity_source = IdentitySource::try_from(window.identity_source).map_err(|_| {
        StorageError::InvalidBatch("application identity source is invalid".to_owned())
    })?;
    if identity_source == IdentitySource::Unspecified {
        return Err(StorageError::InvalidBatch(
            "application identity source is unspecified".to_owned(),
        ));
    }
    transaction.execute(
        "INSERT INTO applications (
            identity, identity_source, first_observed_utc_ms, last_observed_utc_ms
         ) VALUES (?1, ?2, ?3, ?3)
         ON CONFLICT(identity) DO UPDATE SET
            identity_source = MAX(identity_source, excluded.identity_source),
            last_observed_utc_ms = MAX(last_observed_utc_ms, excluded.last_observed_utc_ms)",
        params![
            &window.application_identity,
            identity_source as i32,
            event.observed_at_utc_ms
        ],
    )?;

    let latest = transaction
        .query_row(
            "SELECT executable_path, app_user_model_id, package_identity
             FROM application_metadata_revisions
             WHERE application_identity = ?1
             ORDER BY revision_id DESC LIMIT 1",
            params![&window.application_identity],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()?;
    let current = (
        window.executable_path.clone(),
        window.app_user_model_id.clone(),
        window.package_identity.clone(),
    );
    if latest.as_ref() != Some(&current) {
        transaction.execute(
            "INSERT INTO application_metadata_revisions (
                application_identity, effective_utc_ms, run_id, sequence,
                executable_path, app_user_model_id, package_identity
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                &window.application_identity,
                event.observed_at_utc_ms,
                run_id,
                to_i64(sequence, "sequence")?,
                &window.executable_path,
                &window.app_user_model_id,
                &window.package_identity
            ],
        )?;
    }
    Ok(())
}

struct OpenWindowInstance {
    instance_id: i64,
    process_id: i64,
    process_started_at_100ns: i64,
    application_identity: String,
}

fn find_open_window_instance(
    transaction: &Transaction<'_>,
    run_id: &[u8],
    sensor_window_id: u64,
) -> Result<Option<OpenWindowInstance>> {
    transaction
        .query_row(
            "SELECT instance_id, process_id, process_started_at_100ns, application_identity
             FROM window_instances
             WHERE run_id = ?1 AND sensor_window_id = ?2 AND closed_utc_ms IS NULL",
            params![run_id, to_i64(sensor_window_id, "window ID")?],
            |row| {
                Ok(OpenWindowInstance {
                    instance_id: row.get(0)?,
                    process_id: row.get(1)?,
                    process_started_at_100ns: row.get(2)?,
                    application_identity: row.get(3)?,
                })
            },
        )
        .optional()
        .map_err(Into::into)
}

fn validate_open_window(window: &WindowObservation, open: &OpenWindowInstance) -> Result<()> {
    if open.process_id != i64::from(window.process_id)
        || open.process_started_at_100ns
            != to_i64(window.process_started_at_100ns, "process start time")?
        || open.application_identity != window.application_identity
    {
        return Err(StorageError::InvalidBatch(
            "window transition does not match the open instance".to_owned(),
        ));
    }
    Ok(())
}

fn open_window_instance(
    transaction: &Transaction<'_>,
    run_id: &[u8],
    sequence: u64,
    event: &CollectorEvent,
    window: &WindowObservation,
) -> Result<()> {
    if find_open_window_instance(transaction, run_id, window.window_id)?.is_some() {
        return Err(StorageError::InvalidBatch(
            "window opened while the same sensor handle is already open".to_owned(),
        ));
    }
    let (opened, monotonic) = start_of_event(transaction, &window.application_identity, event)?;
    transaction.execute(
        "INSERT INTO window_instances (
            run_id, sensor_window_id, process_id, process_started_at_100ns,
            application_identity, opened_utc_ms, opened_monotonic_ms, open_sequence
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            run_id,
            to_i64(window.window_id, "window ID")?,
            i64::from(window.process_id),
            to_i64(window.process_started_at_100ns, "process start time")?,
            &window.application_identity,
            opened,
            monotonic,
            to_i64(sequence, "sequence")?
        ],
    )?;
    insert_window_state(
        transaction,
        transaction.last_insert_rowid(),
        run_id,
        sequence,
        event,
        window,
    )
}

fn update_window_instance(
    transaction: &Transaction<'_>,
    run_id: &[u8],
    sequence: u64,
    event: &CollectorEvent,
    window: &WindowObservation,
) -> Result<()> {
    let open =
        find_open_window_instance(transaction, run_id, window.window_id)?.ok_or_else(|| {
            StorageError::InvalidBatch("window update has no open instance".to_owned())
        })?;
    validate_open_window(window, &open)?;
    let previous = transaction.query_row(
        "SELECT displayed, focused, on_current_virtual_desktop, virtual_desktop_id
         FROM window_state_intervals
         WHERE window_instance_id = ?1 AND ended_utc_ms IS NULL",
        params![open.instance_id],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        },
    )?;
    let current = (
        bool_i64(window.displayed),
        bool_i64(window.focused),
        window.on_current_virtual_desktop.map(bool_i64),
        window.virtual_desktop_id.clone(),
    );
    if previous != current {
        let (ended, monotonic) = end_of_event(transaction, &window.application_identity, event)?;
        close_window_state(transaction, open.instance_id, ended, monotonic)?;
        insert_window_state(
            transaction,
            open.instance_id,
            run_id,
            sequence,
            event,
            window,
        )?;
    }
    Ok(())
}

fn close_window_instance(
    transaction: &Transaction<'_>,
    run_id: &[u8],
    sequence: u64,
    event: &CollectorEvent,
    window: &WindowObservation,
) -> Result<()> {
    let open =
        find_open_window_instance(transaction, run_id, window.window_id)?.ok_or_else(|| {
            StorageError::InvalidBatch("window close has no open instance".to_owned())
        })?;
    validate_open_window(window, &open)?;
    let (closed, monotonic) = end_of_event(transaction, &window.application_identity, event)?;
    close_window_state(transaction, open.instance_id, closed, monotonic)?;
    // Closing before it opens, it lies wholly in deleted history.
    if transaction.execute(
        "DELETE FROM window_instances
         WHERE instance_id = ?1 AND opened_utc_ms > ?2
           AND NOT EXISTS (SELECT 1 FROM window_state_intervals
               WHERE window_instance_id = window_instances.instance_id)",
        params![open.instance_id, closed],
    )? == 1
    {
        return Ok(());
    }
    let changed = transaction.execute(
        "UPDATE window_instances SET
            closed_utc_ms = MAX(opened_utc_ms, ?2),
            closed_monotonic_ms = MAX(opened_monotonic_ms, ?3),
            close_sequence = ?4
         WHERE instance_id = ?1 AND closed_utc_ms IS NULL",
        params![
            open.instance_id,
            closed,
            monotonic,
            to_i64(sequence, "sequence")?
        ],
    )?;
    if changed != 1 {
        return Err(StorageError::InvalidBatch(
            "window instance was already closed".to_owned(),
        ));
    }
    Ok(())
}

fn insert_window_state(
    transaction: &Transaction<'_>,
    instance_id: i64,
    run_id: &[u8],
    sequence: u64,
    event: &CollectorEvent,
    window: &WindowObservation,
) -> Result<()> {
    let (started, monotonic) = start_of_event(transaction, &window.application_identity, event)?;
    transaction.execute(
        "INSERT INTO window_state_intervals (
            window_instance_id, started_utc_ms, started_monotonic_ms,
            start_run_id, start_sequence, displayed, focused,
            on_current_virtual_desktop, virtual_desktop_id
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            instance_id,
            started,
            monotonic,
            run_id,
            to_i64(sequence, "sequence")?,
            bool_i64(window.displayed),
            bool_i64(window.focused),
            window.on_current_virtual_desktop.map(bool_i64),
            &window.virtual_desktop_id
        ],
    )?;
    Ok(())
}

fn close_window_state(
    transaction: &Transaction<'_>,
    instance_id: i64,
    ended_utc_ms: i64,
    ended_monotonic_ms: i64,
) -> Result<()> {
    // Ending before it starts, it lies wholly in deleted history.
    let deleted = transaction.execute(
        "DELETE FROM window_state_intervals
         WHERE window_instance_id = ?1 AND ended_utc_ms IS NULL AND started_utc_ms > ?2",
        params![instance_id, ended_utc_ms],
    )?;
    let changed = deleted
        + transaction.execute(
            "UPDATE window_state_intervals SET ended_utc_ms = ?2, ended_monotonic_ms = ?3
             WHERE window_instance_id = ?1 AND ended_utc_ms IS NULL",
            params![instance_id, ended_utc_ms, ended_monotonic_ms],
        )?;
    if changed != 1 {
        return Err(StorageError::InvalidBatch(
            "window has no open state interval".to_owned(),
        ));
    }
    Ok(())
}

/// Where what `event` observed of `identity` starts: at the event, unless the
/// user has deleted that time of its history since. Then it starts where the
/// deletion ends, its monotonic time moved by as much, and what ends before
/// that is dropped as it ends.
fn start_of_event(
    transaction: &Transaction<'_>,
    identity: &str,
    event: &CollectorEvent,
) -> Result<(i64, i64)> {
    let at = event.observed_at_utc_ms;
    let monotonic = to_i64(event.monotonic_ms, "monotonic timestamp")?;
    let start = start_after_deletions(transaction, identity, at)?;
    Ok((start, monotonic.saturating_add(start - at)))
}

/// Where what `event` saw end of `identity` ends: at the event, unless that time
/// has been deleted since. Then it ends where the deletion starts, as what was
/// recorded before the deletion was cut back to there.
fn end_of_event(
    transaction: &Transaction<'_>,
    identity: &str,
    event: &CollectorEvent,
) -> Result<(i64, i64)> {
    let at = event.observed_at_utc_ms;
    let monotonic = to_i64(event.monotonic_ms, "monotonic timestamp")?;
    let end = end_before_deletions(transaction, identity, at)?;
    Ok((end, monotonic.saturating_sub(at - end).max(0)))
}

/// The first moment from `at` on that is not in history the user deleted of
/// `identity`. Deletions one after another, or overlapping, count as one.
fn start_after_deletions(transaction: &Transaction<'_>, identity: &str, at: i64) -> Result<i64> {
    let mut statement = transaction.prepare(
        "SELECT MAX(ended_utc_ms) FROM deleted_application_stretches
         WHERE application_identity = ?1 AND started_utc_ms <= ?2 AND ended_utc_ms > ?2",
    )?;
    let mut start = at;
    while let Some(end) =
        statement.query_row(params![identity, start], |row| row.get::<_, Option<i64>>(0))?
    {
        start = end;
    }
    Ok(start)
}

/// The latest moment up to `at` that what happened before it was not deleted, the
/// counterpart of [`start_after_deletions`].
fn end_before_deletions(transaction: &Transaction<'_>, identity: &str, at: i64) -> Result<i64> {
    let mut statement = transaction.prepare(
        "SELECT MIN(started_utc_ms) FROM deleted_application_stretches
         WHERE application_identity = ?1 AND started_utc_ms < ?2 AND ended_utc_ms >= ?2",
    )?;
    let mut end = at;
    while let Some(start) =
        statement.query_row(params![identity, end], |row| row.get::<_, Option<i64>>(0))?
    {
        end = start;
    }
    Ok(end)
}

fn bool_i64(value: bool) -> i64 {
    i64::from(value)
}

fn to_i64(value: u64, label: &str) -> Result<i64> {
    i64::try_from(value)
        .map_err(|_| StorageError::InvalidBatch(format!("{label} exceeds SQLite range")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Storage,
        fixtures::{contains_bytes, event_batch, window_event},
    };
    use std::fs;
    use timelens_ipc::PhysicalKeyCount;

    #[test]
    fn window_batches_are_idempotent_and_close_state_intervals() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        let opened = event_batch(
            1,
            1,
            vec![window_event(
                WindowTransitionKind::Opened,
                1_700_000_000_000,
                10,
                true,
                true,
            )],
        );
        assert_eq!(
            storage.ingest().event_batch(&opened).unwrap(),
            WindowBatchOutcome::Stored
        );
        assert_eq!(
            storage.ingest().event_batch(&opened).unwrap(),
            WindowBatchOutcome::Duplicate
        );
        let mut conflicting = opened.clone();
        let Some(collector_event::Body::WindowTransition(transition)) =
            conflicting.events[0].body.as_mut()
        else {
            unreachable!()
        };
        transition.window.as_mut().unwrap().focused = false;
        let error = storage.ingest().event_batch(&conflicting).unwrap_err();
        assert!(error.to_string().contains("different content"));
        storage
            .ingest()
            .event_batch(&event_batch(
                1,
                2,
                vec![window_event(
                    WindowTransitionKind::Updated,
                    1_700_000_000_100,
                    110,
                    false,
                    false,
                )],
            ))
            .unwrap();
        storage
            .ingest()
            .event_batch(&event_batch(
                1,
                3,
                vec![window_event(
                    WindowTransitionKind::Closed,
                    1_700_000_000_200,
                    210,
                    false,
                    false,
                )],
            ))
            .unwrap();

        let instances: i64 = storage
            .connection
            .query_row("SELECT COUNT(*) FROM window_instances", [], |row| {
                row.get(0)
            })
            .unwrap();
        let states: i64 = storage
            .connection
            .query_row("SELECT COUNT(*) FROM window_state_intervals", [], |row| {
                row.get(0)
            })
            .unwrap();
        let open_states: i64 = storage
            .connection
            .query_row(
                "SELECT COUNT(*) FROM window_state_intervals WHERE ended_utc_ms IS NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let batches: i64 = storage
            .connection
            .query_row("SELECT COUNT(*) FROM collector_batches", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(instances, 1);
        assert_eq!(states, 2);
        assert_eq!(open_states, 0);
        assert_eq!(batches, 3);

        storage.maintenance().checkpoint().unwrap();
        let database_path = storage.database_path().to_owned();
        drop(storage);
        let bytes = fs::read(database_path).unwrap();
        assert!(!contains_bytes(&bytes, b"private-marker"));
        assert!(!contains_bytes(&bytes, b"desktop-one"));
    }

    #[test]
    fn a_run_that_goes_backwards_is_permanently_rejected_but_a_new_run_is_not() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        let opened = window_event(
            WindowTransitionKind::Opened,
            1_700_000_100_000,
            10,
            true,
            true,
        );
        storage
            .ingest()
            .event_batch(&event_batch(1, 1, vec![opened.clone()]))
            .unwrap();

        let rolled_back = window_event(
            WindowTransitionKind::Updated,
            1_700_000_000_000,
            20,
            true,
            false,
        );
        let error = storage
            .ingest()
            .event_batch(&event_batch(1, 2, vec![rolled_back]))
            .unwrap_err();
        assert!(error.contradicts_durable_state());
        let skipped = storage
            .ingest()
            .event_batch(&event_batch(1, 3, vec![opened.clone()]))
            .unwrap_err();
        assert!(skipped.contradicts_durable_state());
        assert!(!StorageError::Integrity("paused".into()).contradicts_durable_state());

        let mut restarted = opened;
        restarted.observed_at_utc_ms = 1_700_000_000_000;
        storage
            .ingest()
            .event_batch(&event_batch(2, 1, vec![restarted]))
            .unwrap();
    }

    #[test]
    fn a_run_after_a_clock_rollback_ends_the_previous_runs_activity_where_it_begins() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        storage
            .ingest()
            .event_batch(&event_batch(
                1,
                1,
                vec![
                    window_event(
                        WindowTransitionKind::Opened,
                        1_700_000_000_000,
                        10,
                        true,
                        true,
                    ),
                    window_event(
                        WindowTransitionKind::Updated,
                        1_700_000_100_000,
                        100_010,
                        true,
                        false,
                    ),
                ],
            ))
            .unwrap();

        // The clock went back 50 seconds before the next run started.
        storage
            .ingest()
            .event_batch(&event_batch(
                2,
                1,
                vec![window_event(
                    WindowTransitionKind::Opened,
                    1_700_000_050_000,
                    100_020,
                    true,
                    true,
                )],
            ))
            .unwrap();

        let (closed, closed_monotonic): (i64, i64) = storage
            .connection
            .query_row(
                "SELECT closed_utc_ms, closed_monotonic_ms FROM window_instances
                 WHERE run_id = ?1",
                params![vec![1_u8; 16]],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((closed, closed_monotonic), (1_700_000_050_000, 50_010));
        // The state that began after the new run's start is left with no length.
        let last_state: (i64, i64) = storage
            .connection
            .query_row(
                "SELECT states.started_utc_ms, states.ended_utc_ms
                 FROM window_state_intervals AS states
                 JOIN window_instances AS instances
                   ON instances.instance_id = states.window_instance_id
                 WHERE instances.run_id = ?1
                 ORDER BY states.started_utc_ms DESC LIMIT 1",
                params![vec![1_u8; 16]],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(last_state, (1_700_000_100_000, 1_700_000_100_000));
    }

    #[test]
    fn a_restart_leaves_nothing_of_open_activity_that_was_deleted_whole() {
        let id = "path:c:\\apps\\private-marker.exe";
        // Deleted up to after the last event; the same, with the clock then back before
        // the deleted time; and deleted up to a moment the clock went back behind.
        for (last_event, deleted_until, resumed) in [
            (5_000, 9_000, 10_000),
            (5_000, 9_000, 300),
            (8_000, 5_000, 3_000),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let storage = Storage::open(directory.path()).unwrap();
            let event = |kind, at: i64| window_event(kind, at, at as u64, true, true);
            storage
                .ingest()
                .event_batch(&event_batch(
                    1,
                    1,
                    vec![
                        event(WindowTransitionKind::Opened, 1_000),
                        event(WindowTransitionKind::Updated, last_event),
                    ],
                ))
                .unwrap();
            storage
                .connection
                .execute(
                    "INSERT INTO tray_background_intervals(
                        application_identity, process_id, process_started_at_100ns,
                        started_utc_ms, started_monotonic_ms, start_run_id, start_sequence)
                     VALUES (?1, 1, 1, 1000, 1000, ?2, 90)",
                    params![id, vec![1_u8; 16]],
                )
                .unwrap();
            storage
                .applications()
                .delete_activity_between(id, 500, deleted_until)
                .unwrap();
            storage
                .ingest()
                .event_batch(&event_batch(
                    2,
                    1,
                    vec![event(WindowTransitionKind::Opened, resumed)],
                ))
                .unwrap();
            let left = |sql: &str| {
                storage
                    .connection
                    .query_row(sql, params![vec![1_u8; 16]], |row| row.get::<_, i64>(0))
                    .unwrap()
            };
            assert_eq!(
                left("SELECT COUNT(*) FROM tray_background_intervals WHERE start_run_id = ?1"),
                0,
                "resumed at {resumed}"
            );
            assert_eq!(
                left(
                    "SELECT COUNT(*) FROM window_state_intervals AS states
                     JOIN window_instances AS instances
                       ON instances.instance_id = states.window_instance_id
                     WHERE instances.run_id = ?1"
                ),
                0,
                "resumed at {resumed}"
            );
            assert_eq!(
                left("SELECT COUNT(*) FROM window_instances WHERE run_id = ?1"),
                0,
                "resumed at {resumed}"
            );
            storage.maintenance().verify_integrity().unwrap();
        }
    }

    #[test]
    fn a_restart_after_a_clock_rollback_still_records_its_gap() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        let opened = |at: i64, monotonic: u64| {
            window_event(WindowTransitionKind::Opened, at, monotonic, true, true)
        };
        storage
            .ingest()
            .event_batch(&event_batch(1, 1, vec![opened(1_700_000_100_000, 10)]))
            .unwrap();
        // The clock went back, then that run stopped before reaching the old time.
        storage
            .ingest()
            .event_batch(&event_batch(2, 1, vec![opened(1_700_000_050_000, 20)]))
            .unwrap();
        storage
            .ingest()
            .event_batch(&event_batch(
                2,
                2,
                vec![window_event(
                    WindowTransitionKind::Updated,
                    1_700_000_060_000,
                    10_020,
                    true,
                    false,
                )],
            ))
            .unwrap();
        storage
            .ingest()
            .event_batch(&event_batch(3, 1, vec![opened(1_700_000_070_000, 30)]))
            .unwrap();

        let gaps = storage
            .connection
            .prepare(
                "SELECT data_class, started_utc_ms, ended_utc_ms FROM data_availability
                 WHERE reason = 'collector_restart' ORDER BY data_class",
            )
            .unwrap()
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        // Neither activity nor input was watched in between.
        assert_eq!(
            gaps,
            ["activity", "input"].map(|class| (
                class.to_owned(),
                1_700_000_060_000,
                1_700_000_070_000
            ))
        );
    }

    #[test]
    fn an_active_state_ending_a_run_keeps_a_small_rollback_from_looking_like_a_gap() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        let ended = CollectorEvent {
            observed_at_utc_ms: 1_700_000_020_000,
            monotonic_ms: 20_010,
            body: Some(collector_event::Body::SystemInterval(
                timelens_ipc::SystemInterval {
                    kind: "active".into(),
                    started_utc_ms: 1_700_000_000_000,
                    duration_ms: 20_000,
                    timezone_offset_minutes: 0,
                },
            )),
        };
        storage
            .ingest()
            .event_batch(&event_batch(
                1,
                1,
                vec![
                    window_event(
                        WindowTransitionKind::Opened,
                        1_700_000_000_000,
                        10,
                        true,
                        true,
                    ),
                    ended,
                ],
            ))
            .unwrap();
        // The clock went back three seconds after the run's last event.
        storage
            .ingest()
            .event_batch(&event_batch(
                2,
                1,
                vec![window_event(
                    WindowTransitionKind::Opened,
                    1_700_000_017_000,
                    20_020,
                    true,
                    true,
                )],
            ))
            .unwrap();

        let gaps: i64 = storage
            .connection
            .query_row(
                "SELECT COUNT(*) FROM data_availability WHERE reason = 'collector_restart'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(gaps, 0);
        let closed: i64 = storage
            .connection
            .query_row(
                "SELECT closed_utc_ms FROM window_instances WHERE run_id = ?1",
                params![vec![1_u8; 16]],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(closed, 1_700_000_017_000);
    }

    #[test]
    fn current_window_state_lookup_uses_the_partial_index() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        let detail: String = storage
            .connection
            .query_row(
                "EXPLAIN QUERY PLAN
                 SELECT displayed, focused, on_current_virtual_desktop, virtual_desktop_id
                 FROM window_state_intervals
                 WHERE window_instance_id = ?1 AND ended_utc_ms IS NULL",
                params![1],
                |row| row.get(3),
            )
            .unwrap();
        assert!(
            detail.contains("one_open_state_per_window_instance"),
            "{detail}"
        );
    }

    #[test]
    fn rejects_sequence_gaps_without_partial_writes() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        storage
            .ingest()
            .event_batch(&event_batch(
                2,
                1,
                vec![window_event(
                    WindowTransitionKind::Opened,
                    1_700_000_001_000,
                    10,
                    true,
                    false,
                )],
            ))
            .unwrap();
        let error = storage
            .ingest()
            .event_batch(&event_batch(
                2,
                3,
                vec![window_event(
                    WindowTransitionKind::Updated,
                    1_700_000_001_100,
                    110,
                    false,
                    false,
                )],
            ))
            .unwrap_err();
        assert!(error.to_string().contains("contiguous"));
        let batches: i64 = storage
            .connection
            .query_row("SELECT COUNT(*) FROM collector_batches", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(batches, 1);
    }

    #[test]
    fn a_new_collector_run_closes_old_facts_and_records_a_gap() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        storage
            .ingest()
            .event_batch(&event_batch(
                3,
                1,
                vec![window_event(
                    WindowTransitionKind::Opened,
                    1_700_000_002_000,
                    10,
                    true,
                    false,
                )],
            ))
            .unwrap();
        storage
            .ingest()
            .event_batch(&event_batch(
                4,
                1,
                vec![window_event(
                    WindowTransitionKind::Opened,
                    1_700_000_003_000,
                    5,
                    true,
                    false,
                )],
            ))
            .unwrap();

        let old_close: i64 = storage
            .connection
            .query_row(
                "SELECT closed_utc_ms FROM window_instances WHERE run_id = ?1",
                params![vec![3_u8; 16]],
                |row| row.get(0),
            )
            .unwrap();
        let gap: (i64, i64) = storage
            .connection
            .query_row(
                "SELECT started_utc_ms, ended_utc_ms FROM data_availability",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(old_close, 1_700_000_002_000);
        assert_eq!(gap, (1_700_000_002_000, 1_700_000_003_000));
    }

    #[test]
    fn an_explicit_buffer_gap_replaces_the_generic_restart_gap() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        storage
            .ingest()
            .event_batch(&event_batch(
                5,
                1,
                vec![window_event(
                    WindowTransitionKind::Opened,
                    1_700_000_004_000,
                    10,
                    true,
                    false,
                )],
            ))
            .unwrap();
        storage
            .ingest()
            .event_batch(&event_batch(
                6,
                1,
                vec![CollectorEvent {
                    observed_at_utc_ms: 1_700_000_006_000,
                    monotonic_ms: 5,
                    body: Some(collector_event::Body::MonitoringGap(MonitoringGap {
                        started_at_utc_ms: 1_700_000_004_500,
                        reason: MonitoringGapReason::BufferOverflow as i32,
                        ended_at_utc_ms: None,
                    })),
                }],
            ))
            .unwrap();

        let gaps: i64 = storage
            .connection
            .query_row(
                "SELECT COUNT(*) FROM data_availability
                 WHERE reason = 'buffer_overflow'
                   AND started_utc_ms = 1700000004500
                   AND ended_utc_ms = 1700000006000",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(gaps, 2);
    }

    #[test]
    fn input_minutes_update_buckets_key_frequency_and_anonymous_ledger() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        storage
            .ingest()
            .event_batch(&event_batch(
                7,
                1,
                vec![window_event(
                    WindowTransitionKind::Opened,
                    1_699_999_980_000,
                    10,
                    true,
                    true,
                )],
            ))
            .unwrap();
        let input = CollectorEvent {
            observed_at_utc_ms: 1_700_000_040_000,
            monotonic_ms: 60_010,
            body: Some(collector_event::Body::InputMinute(InputMinute {
                anonymous_only: false,
                minute_started_at_utc_ms: 1_699_999_980_000,
                timezone_offset_minutes: 480,
                local_date: "2023-11-15".to_owned(),
                focused_application_identity: Some("path:c:\\apps\\private-marker.exe".to_owned()),
                keyboard_count: 3,
                left_click_count: 2,
                middle_click_count: 1,
                right_click_count: 0,
                key_counts: vec![
                    PhysicalKeyCount {
                        scan_code: 0x1e,
                        keyboard_layout: 0x0804_0804,
                        count: 2,
                    },
                    PhysicalKeyCount {
                        scan_code: 0x11d,
                        keyboard_layout: 0x0804_0804,
                        count: 1,
                    },
                ],
            })),
        };
        storage
            .ingest()
            .event_batch(&event_batch(7, 2, vec![input]))
            .unwrap();

        let bucket: (i64, i64, i64, i64) = storage
            .connection
            .query_row(
                "SELECT keyboard_count, left_click_count,
                        middle_click_count, right_click_count
                 FROM input_minute_buckets",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(bucket, (3, 2, 1, 0));
        let key_total: i64 = storage
            .connection
            .query_row(
                "SELECT SUM(key_count) FROM daily_physical_key_frequency",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let ledger: (i64, i64, i64, i64) = storage
            .connection
            .query_row(
                "SELECT keyboard_count, left_click_count,
                        middle_click_count, right_click_count
                 FROM anonymous_daily_input_ledger",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(key_total, 3);
        assert_eq!(ledger, bucket);
    }

    #[test]
    fn keys_sent_apart_from_their_minutes_add_up_by_date() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        let keys = |observed_at_utc_ms, count| CollectorEvent {
            observed_at_utc_ms,
            monotonic_ms: 60_010,
            body: Some(collector_event::Body::DailyKeyCounts(DailyKeyCounts {
                local_date: "2023-11-15".to_owned(),
                timezone_offset_minutes: 480,
                key_counts: vec![PhysicalKeyCount {
                    scan_code: 0x1e,
                    keyboard_layout: 0x0804_0804,
                    count,
                }],
            })),
        };
        let minute = CollectorEvent {
            observed_at_utc_ms: 1_700_000_040_000,
            monotonic_ms: 60_010,
            body: Some(collector_event::Body::InputMinute(InputMinute {
                minute_started_at_utc_ms: 1_699_999_980_000,
                timezone_offset_minutes: 480,
                local_date: "2023-11-15".to_owned(),
                keyboard_count: 3,
                ..Default::default()
            })),
        };
        let batch = event_batch(7, 1, vec![keys(1_700_000_040_000, 3), minute]);
        storage.ingest().event_batch(&batch).unwrap();
        // A batch sent again counts once.
        storage.ingest().event_batch(&batch).unwrap();
        storage
            .ingest()
            .event_batch(&event_batch(7, 3, vec![keys(1_700_000_100_000, 2)]))
            .unwrap();

        let count = |sql: &str| -> i64 {
            storage
                .connection
                .query_row(sql, [], |row| row.get(0))
                .unwrap()
        };
        assert_eq!(
            count("SELECT SUM(key_count) FROM daily_physical_key_frequency"),
            5
        );
        // The keys add nothing to the totals the minutes already carry.
        assert_eq!(
            count("SELECT SUM(keyboard_count) FROM input_minute_buckets"),
            3
        );
        assert_eq!(
            count("SELECT SUM(keyboard_count) FROM anonymous_daily_input_ledger"),
            3
        );
    }

    #[test]
    fn a_run_that_opens_with_a_gap_of_its_own_still_follows_a_restart() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        let start = 1_700_000_000_000;
        let gap = |at, reason: MonitoringGapReason| CollectorEvent {
            observed_at_utc_ms: at,
            monotonic_ms: 0,
            body: Some(collector_event::Body::MonitoringGap(MonitoringGap {
                started_at_utc_ms: at - 10,
                reason: reason as i32,
                ended_at_utc_ms: None,
            })),
        };
        // The time between two runs is missing of both classes.
        let restarted = ["activity", "input"]
            .map(|data_class| (data_class.to_owned(), start, start + 60_000))
            .to_vec();
        for (run, at, reason, restarts) in [
            (1, start, MonitoringGapReason::InputOverflow, vec![]),
            (
                2,
                start + 60_000,
                MonitoringGapReason::InputInterrupted,
                restarted.clone(),
            ),
            (
                3,
                start + 120_000,
                MonitoringGapReason::BufferOverflow,
                restarted,
            ),
        ] {
            storage
                .ingest()
                .event_batch(&event_batch(run, 1, vec![gap(at, reason)]))
                .unwrap();
            assert_eq!(restart_gaps(&storage), restarts, "{reason:?}");
        }
    }

    /// The gaps recorded as restarts: class, start and end.
    fn restart_gaps(storage: &Storage) -> Vec<(String, i64, i64)> {
        storage
            .connection
            .prepare(
                "SELECT data_class, started_utc_ms, ended_utc_ms FROM data_availability
                 WHERE reason = 'collector_restart' ORDER BY data_class, started_utc_ms",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn a_session_unknown_since_a_restart_is_one_gap_of_each_class_with_it() {
        use MonitoringGapReason::{InputOverflow, SessionUnknown};
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        let start = 1_700_000_000_000;
        // The new run begins at 60 seconds and first reports at 90: the time taken
        // for the restart overlaps what that report covers.
        for (run, sequence, from, at, reason) in [
            (1, 1, start, start, InputOverflow),
            (2, 1, start + 60_000, start + 90_000, SessionUnknown),
            (2, 2, start + 90_000, start + 120_000, SessionUnknown),
        ] {
            let gap = CollectorEvent {
                observed_at_utc_ms: at,
                monotonic_ms: 0,
                body: Some(collector_event::Body::MonitoringGap(MonitoringGap {
                    started_at_utc_ms: from,
                    reason: reason as i32,
                    ended_at_utc_ms: None,
                })),
            };
            storage
                .ingest()
                .event_batch(&event_batch(run, sequence, vec![gap]))
                .unwrap();
        }
        assert_eq!(
            restart_gaps(&storage),
            ["activity", "input"].map(|class| (class.to_owned(), start, start + 120_000))
        );
    }

    #[test]
    fn a_gap_reported_in_pieces_is_stored_as_one() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        let base = 1_700_000_000_000;
        let gap =
            |start: i64, end: Option<i64>, at: i64, reason: MonitoringGapReason| CollectorEvent {
                observed_at_utc_ms: base + at,
                monotonic_ms: at as u64,
                body: Some(collector_event::Body::MonitoringGap(MonitoringGap {
                    started_at_utc_ms: base + start,
                    reason: reason as i32,
                    ended_at_utc_ms: end.map(|end| base + end),
                })),
            };
        use MonitoringGapReason::{InputInterrupted, SessionUnknown};
        let events = vec![
            gap(0, None, 30_000, SessionUnknown),
            gap(30_000, None, 60_000, SessionUnknown),
            // The other hook was lost earlier, and found out later.
            gap(50_000, Some(55_000), 70_000, InputInterrupted),
            gap(60_000, None, 90_000, SessionUnknown),
            gap(20_000, Some(52_000), 100_000, InputInterrupted),
            gap(100_000, None, 110_000, SessionUnknown),
        ];
        storage
            .ingest()
            .event_batch(&event_batch(7, 1, events))
            .unwrap();
        let rows = storage
            .connection
            .prepare(
                "SELECT data_class, reason, started_utc_ms - ?1, ended_utc_ms - ?1
                 FROM data_availability ORDER BY data_class, reason, started_utc_ms",
            )
            .unwrap()
            .query_map([base], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            })
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        let expected = [
            ("activity", "collector_restart", 0, 90_000),
            ("activity", "collector_restart", 100_000, 110_000),
            ("input", "collector_restart", 0, 90_000),
            ("input", "collector_restart", 100_000, 110_000),
            ("input", "input_overflow", 20_000, 55_000),
        ]
        .map(|(class, reason, start, end)| (class.to_owned(), reason.to_owned(), start, end));
        assert_eq!(rows, expected);
    }

    #[test]
    fn every_gap_reason_the_collector_sends_can_be_stored() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        for (sequence, (reason, stored)) in [
            (MonitoringGapReason::BufferOverflow, 2),
            (MonitoringGapReason::InputOverflow, 1),
            (MonitoringGapReason::InputInterrupted, 1),
            (MonitoringGapReason::SessionUnknown, 2),
        ]
        .into_iter()
        .enumerate()
        {
            let at = 1_700_000_000_000 + sequence as i64 * 1_000;
            let gap = CollectorEvent {
                observed_at_utc_ms: at,
                monotonic_ms: sequence as u64,
                body: Some(collector_event::Body::MonitoringGap(MonitoringGap {
                    started_at_utc_ms: at - 500,
                    reason: reason as i32,
                    ended_at_utc_ms: None,
                })),
            };
            storage
                .ingest()
                .event_batch(&event_batch(7, sequence as u64 + 1, vec![gap]))
                .unwrap();
            let rows: i64 = storage
                .connection
                .query_row(
                    "SELECT COUNT(*) FROM data_availability WHERE ended_utc_ms = ?1",
                    [at],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(rows, stored, "{reason:?}");
        }
    }

    #[test]
    fn tray_background_is_an_application_interval_not_a_window_instance() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        storage
            .ingest()
            .event_batch(&event_batch(
                8,
                1,
                vec![window_event(
                    WindowTransitionKind::Opened,
                    1_700_000_100_000,
                    10,
                    true,
                    true,
                )],
            ))
            .unwrap();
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
                8,
                2,
                vec![
                    window_event(
                        WindowTransitionKind::Closed,
                        1_700_000_100_100,
                        110,
                        false,
                        false,
                    ),
                    tray(TrayTransitionKind::Started, 1_700_000_100_100, 110),
                ],
            ))
            .unwrap();
        storage
            .ingest()
            .event_batch(&event_batch(
                8,
                4,
                vec![tray(TrayTransitionKind::Ended, 1_700_000_100_500, 510)],
            ))
            .unwrap();

        let interval: (i64, i64) = storage
            .connection
            .query_row(
                "SELECT started_utc_ms, ended_utc_ms FROM tray_background_intervals",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let windows: i64 = storage
            .connection
            .query_row("SELECT COUNT(*) FROM window_instances", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(interval, (1_700_000_100_100, 1_700_000_100_500));
        assert_eq!(windows, 1);
    }

    #[test]
    fn tray_snapshot_can_recreate_an_application_after_clear() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        let base = 1_700_000_500_000;
        storage
            .ingest()
            .event_batch(&event_batch(
                11,
                1,
                vec![CollectorEvent {
                    observed_at_utc_ms: base,
                    monotonic_ms: 10,
                    body: Some(collector_event::Body::TrayTransition(TrayTransition {
                        kind: TrayTransitionKind::Started as i32,
                        application_identity: "path:c:\\apps\\tray-only.exe".to_owned(),
                        process_id: 400,
                        process_started_at_100ns: 500,
                    })),
                }],
            ))
            .unwrap();

        let timeline = storage.timeline().between(base, base + 1_000).unwrap();
        assert_eq!(timeline.applications.len(), 1);
        assert_eq!(timeline.applications[0].display_name, "tray-only");
        assert_eq!(timeline.applications[0].opened_ms, 1_000);
        assert_eq!(timeline.applications[0].background_ms, 1_000);
        assert!(timeline.applications[0].segments[0].inferred_tray);
    }

    /// The window of [`window_event`]: its states and itself, as from and until when.
    fn recorded(storage: &Storage) -> Vec<(i64, Option<i64>)> {
        storage
            .connection
            .prepare(
                "SELECT started_utc_ms, ended_utc_ms FROM (
                    SELECT 0 AS kind, started_utc_ms, ended_utc_ms FROM window_state_intervals
                    UNION ALL
                    SELECT 1, opened_utc_ms, closed_utc_ms FROM window_instances
                 ) ORDER BY kind, started_utc_ms",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    }

    #[test]
    fn what_ends_late_inside_deleted_history_ends_where_the_deletion_starts() {
        let app = "path:c:\\apps\\private-marker.exe";
        let base = 1_700_000_000_000;
        let event = |kind, offset: i64, focused| {
            window_event(kind, base + offset, offset as u64 + 10, true, focused)
        };
        let open_until_deleted = || {
            let directory = tempfile::tempdir().unwrap();
            let storage = Storage::open(directory.path()).unwrap();
            storage
                .ingest()
                .event_batch(&event_batch(
                    1,
                    1,
                    vec![
                        event(WindowTransitionKind::Opened, 0, true),
                        event(WindowTransitionKind::Updated, 1_000, false),
                    ],
                ))
                .unwrap();
            // Two deletions one after the other, while the window is still open.
            for (from, to) in [(5_000, 7_000), (7_000, 9_000)] {
                storage
                    .connection
                    .execute(
                        "INSERT INTO deleted_application_stretches VALUES (?1, ?2, ?3)",
                        params![app, base + from, base + to],
                    )
                    .unwrap();
            }
            (directory, storage)
        };

        // It closed within the later one.
        let (_directory, storage) = open_until_deleted();
        storage
            .ingest()
            .event_batch(&event_batch(
                1,
                3,
                vec![event(WindowTransitionKind::Closed, 8_000, false)],
            ))
            .unwrap();
        assert_eq!(
            recorded(&storage),
            [
                (base, Some(base + 1_000)),
                (base + 1_000, Some(base + 5_000)),
                (base, Some(base + 5_000)),
            ]
        );
        let monotonic: i64 = storage
            .connection
            .query_row(
                "SELECT closed_monotonic_ms FROM window_instances",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(monotonic, 5_010);

        // It changed within the earlier one: what follows starts after both.
        let (_directory, storage) = open_until_deleted();
        storage
            .ingest()
            .event_batch(&event_batch(
                1,
                3,
                vec![event(WindowTransitionKind::Updated, 6_000, true)],
            ))
            .unwrap();
        assert_eq!(
            recorded(&storage),
            [
                (base, Some(base + 1_000)),
                (base + 1_000, Some(base + 5_000)),
                (base + 9_000, None),
                (base, None),
            ]
        );

        // The collector stopped within them, and the next run ends what it left.
        let (_directory, storage) = open_until_deleted();
        storage
            .connection
            .execute(
                "UPDATE collector_runs SET last_observed_utc_ms = ?1, last_monotonic_ms = 8010",
                [base + 8_000],
            )
            .unwrap();
        let mut next = event(WindowTransitionKind::Opened, 20_000, true);
        let Some(collector_event::Body::WindowTransition(transition)) = next.body.as_mut() else {
            unreachable!()
        };
        let other = transition.window.as_mut().unwrap();
        other.application_identity = "path:c:\\apps\\other.exe".into();
        storage
            .ingest()
            .event_batch(&event_batch(2, 1, vec![next]))
            .unwrap();
        assert_eq!(
            recorded(&storage),
            [
                (base, Some(base + 1_000)),
                (base + 1_000, Some(base + 5_000)),
                (base + 20_000, None),
                (base, Some(base + 5_000)),
                (base + 20_000, None),
            ]
        );
    }

    #[test]
    fn a_minute_deleted_in_two_parts_stays_deleted() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        let app = "path:c:\\apps\\private-marker.exe";
        let minute = 1_699_999_980_000;
        storage
            .ingest()
            .event_batch(&event_batch(
                1,
                1,
                vec![window_event(
                    WindowTransitionKind::Opened,
                    minute,
                    10,
                    true,
                    true,
                )],
            ))
            .unwrap();
        for (from, to) in [(0, 30_000), (30_000, 60_000)] {
            storage
                .connection
                .execute(
                    "INSERT INTO deleted_application_stretches VALUES (?1, ?2, ?3)",
                    params![app, minute + from, minute + to],
                )
                .unwrap();
        }
        let input = |started: i64| CollectorEvent {
            observed_at_utc_ms: minute + 120_500,
            monotonic_ms: 120_510,
            body: Some(collector_event::Body::InputMinute(InputMinute {
                minute_started_at_utc_ms: started,
                local_date: "2023-11-14".into(),
                focused_application_identity: Some(app.into()),
                left_click_count: 1,
                ..Default::default()
            })),
        };
        storage
            .ingest()
            .event_batch(&event_batch(
                1,
                2,
                vec![input(minute), input(minute + 60_000)],
            ))
            .unwrap();
        let kept: Vec<i64> = storage
            .connection
            .prepare("SELECT minute_started_utc_ms FROM input_minute_buckets")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(kept, [minute + 60_000]);
    }
}
