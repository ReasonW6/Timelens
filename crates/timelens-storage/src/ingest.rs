//! Accepting collector event batches into the activity tables.
use super::*;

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
                let has_explicit_gap = matches!(
                    first_event.body,
                    Some(collector_event::Body::MonitoringGap(_))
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
