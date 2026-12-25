//! Keeping the dataset within its retention policy, repacking it, checking its
//! integrity and clearing it.
use std::{
    fs::OpenOptions,
    io::Write,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use timelens_ipc::{
    COLLECTOR_QUARANTINE_SUFFIX, COLLECTOR_RESET_PAUSED_FILE, COLLECTOR_RESET_REQUEST_FILE,
    COLLECTOR_SPOOL_FILE, COLLECTOR_SPOOL_KEY_FILE, COLLECTOR_TRAY_STATE_FILE,
};

use super::{
    Maintenance, Refusal, Result, Storage, StorageError,
    database::{
        Quarantine, check_integrity, checkpoint, database_files_bytes, full_check, rekey,
        to_sql_u64,
    },
    faults::fault,
    keys::{
        KEY_FILE, KeyInUse, key_in_use, load_key, pending_key_path, random_key, settle_pending_key,
        store_pending_key,
    },
    retention_clock::Readings,
    snapshot_container::SnapshotWrite,
    staging::remove_file_if_present,
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RetentionReport {
    pub activity_items: u64,
    pub input_items: u64,
    pub snapshot_items: u64,
    pub released_bytes: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RetentionPolicy {
    pub days: Option<u32>,
    pub max_bytes: u64,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            days: Some(30),
            max_bytes: 100 * 1024 * 1024,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClearReport {
    pub deleted_rows: u64,
    /// Whether the collector went back to recording. The data is gone either way.
    pub collector_resumed: bool,
}

/// How many days each kind of record is kept; none keeps it for good.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RetainedDays {
    activity: Option<u32>,
    snapshots: Option<u32>,
}

/// The times one cleanup goes by.
#[derive(Clone, Copy)]
struct RetentionClock {
    /// What the clock says.
    now: i64,
    /// When activity and input kept for some days are that old, and when snapshots
    /// are. A routine cleanup may still be catching up with the clock.
    activity: i64,
    snapshots: i64,
    /// Past anything recorded so far. The space limit takes the oldest there is
    /// whatever the clock says, but nothing after this.
    latest: i64,
}

/// What clearing all data empties, children before their parents.
const CLEARED_TABLES: &[&str] = &[
    "system_intervals",
    "snapshot_slot_days",
    "snapshot_slots",
    "snapshot_container_records",
    "snapshot_containers",
    "snapshot_blobs",
    "window_state_intervals",
    "window_instances",
    "tray_background_intervals",
    "input_minute_buckets",
    "daily_physical_key_frequency",
    "anonymous_daily_input_ledger",
    "application_metadata_revisions",
    "applications",
    "collector_batches",
    "collector_runs",
    "runtime_health",
    "data_availability",
    "deleted_application_stretches",
];

/// What it keeps: the user's settings, and when the last full check ran.
#[cfg(test)]
const KEPT_TABLES: &[&str] = &[
    "application_categories",
    "application_category_assignments",
    "application_category_folders",
    "application_merges",
    "collection_policy",
    "retention_policy",
    "snapshot_exclusions",
    "snapshot_policy",
    "storage_checks",
];

impl Maintenance<'_> {
    pub fn retention_policy(&self) -> Result<RetentionPolicy> {
        self.storage
            .connection
            .query_row(
                "SELECT retention_days, max_detail_bytes
                 FROM retention_policy WHERE singleton_id = 1",
                [],
                |row| {
                    let days = row.get::<_, Option<i64>>(0)?;
                    let max_bytes = row.get::<_, i64>(1)?;
                    Ok(RetentionPolicy {
                        days: days.and_then(|value| u32::try_from(value).ok()),
                        max_bytes: u64::try_from(max_bytes).unwrap_or_default(),
                    })
                },
            )
            .map_err(Into::into)
    }

    pub fn set_retention_policy(&self, policy: RetentionPolicy) -> Result<()> {
        if policy.days.is_some_and(|days| days == 0 || days > 36_500)
            || policy.max_bytes < 1024 * 1024
            || policy.max_bytes > i64::MAX as u64
        {
            return Err(StorageError::Refused(Refusal::RetentionOutOfRange));
        }
        self.storage.connection.execute(
            "UPDATE retention_policy SET retention_days = ?1, max_detail_bytes = ?2
             WHERE singleton_id = 1",
            params![policy.days.map(i64::from), policy.max_bytes as i64],
        )?;
        Ok(())
    }

    /// Apply the retention policies. Space freed by a routine cleanup is left
    /// for reuse until enough of it is free to be worth repacking the database.
    /// A clock found out of step deletes a day's worth, and a day more each hour,
    /// until it has kept to its new time for a day; then all that is past its days
    /// goes at once (see `retention_clock`).
    pub fn apply_retention(&self, now_utc_ms: i64) -> Result<RetentionReport> {
        let clock = self.storage.retention_clock(now_utc_ms, uptime_ms())?;
        self.retention(clock, false)
    }

    /// How long records are kept now, for `apply_changed_retention`.
    pub fn retained_days(&self) -> Result<RetainedDays> {
        Ok(RetainedDays {
            activity: self.retention_policy()?.days,
            snapshots: self.storage.snapshots().policy()?.retention_days,
        })
    }

    /// Apply the retention policies after the user changed them. A kind of record
    /// now kept for fewer days than `before` goes by the clock as it is, as the user
    /// was told what goes at once. All else, such as one kept for longer, goes as in
    /// a routine cleanup: nobody agreed to lose more of it, and the clock may be wrong.
    pub fn apply_changed_retention(
        &self,
        before: RetainedDays,
        now_utc_ms: i64,
    ) -> Result<RetentionReport> {
        let after = self.retained_days()?;
        let mut clock = self.storage.retention_clock(now_utc_ms, uptime_ms())?;
        if shortened(before.activity, after.activity) {
            clock.activity = now_utc_ms;
        }
        if shortened(before.snapshots, after.snapshots) {
            clock.snapshots = now_utc_ms;
        }
        self.retention(clock, false)
    }

    /// Apply the retention policies and, when anything was removed, repack the
    /// database to return the freed space, as when the user runs a cleanup. It goes
    /// by the clock as it is.
    pub fn apply_retention_and_compact(&self, now_utc_ms: i64) -> Result<RetentionReport> {
        let clock = RetentionClock {
            now: now_utc_ms,
            activity: now_utc_ms,
            snapshots: now_utc_ms,
            latest: now_utc_ms,
        };
        self.retention(clock, true)
    }

    fn retention(&self, clock: RetentionClock, repack: bool) -> Result<RetentionReport> {
        let before_changes = self.storage.connection.total_changes();
        let policy = self.retention_policy()?;
        // Fold the WAL back first so the released-bytes figure does not count log
        // pages that any checkpoint would reclaim anyway. This only sharpens that
        // figure, so a read-only (quarantined) database still runs retention as before.
        let _ = self.checkpoint();
        let before_bytes = database_files_bytes(&self.storage.database_path);
        let mut outcome = CleanupOutcome::default();
        let activity_cutoff = policy
            .days
            .map(|days| clock.activity.saturating_sub(i64::from(days) * 86_400_000));
        // Every timeline record removed below ends before the latest cutoff used.
        let mut pruned_before = activity_cutoff;
        let snapshots = self
            .storage
            .apply_snapshot_day_retention(clock.snapshots, clock.now)?;
        outcome.report.snapshot_items = snapshots.snapshot_items;
        outcome.report.released_bytes = snapshots.released_bytes;
        if let Some(cutoff) = activity_cutoff {
            outcome.merge(self.storage.cleanup_before(cutoff, "retention_time")?);
        }
        // What the collector had on its way when history was deleted arrives
        // within moments; a day later nothing more will.
        self.storage.connection.execute(
            "DELETE FROM deleted_application_stretches WHERE ended_utc_ms < ?1",
            params![clock.activity.saturating_sub(86_400_000)],
        )?;

        let mut compacted = false;
        while self
            .storage
            .exceeds_size_limit(policy.max_bytes, &mut compacted, || {
                Ok(oldest_detail_timestamp(&self.storage.connection)?.is_some())
            })?
        {
            let Some(oldest) = oldest_detail_timestamp(&self.storage.connection)? else {
                break;
            };
            let cutoff = oldest.saturating_add(86_400_000).min(clock.latest);
            pruned_before = pruned_before.max(Some(cutoff));
            let removed = self.storage.cleanup_before(cutoff, "retention_space")?;
            if removed.report.activity_items == 0 && removed.report.input_items == 0 {
                break;
            }
            outcome.merge(removed);
            compacted = false;
        }

        // Return the freed pages to the file system, unless the last step already did.
        if !compacted {
            if repack {
                // Asked for, a cleanup also returns space freed earlier.
                if outcome.has_database_cleanup()
                    || self.storage.database_pragma("freelist_count")? > 0
                {
                    self.storage.compact()?;
                }
            } else if outcome.has_database_cleanup() {
                self.storage.compact_if_worthwhile()?;
            }
        }

        if outcome.has_any_cleanup() {
            let released =
                before_bytes.saturating_sub(database_files_bytes(&self.storage.database_path));
            outcome.report.released_bytes = outcome.report.released_bytes.saturating_add(released);
            if let Some(availability_id) = outcome.availability_ids.last() {
                self.storage.connection.execute(
                    "UPDATE data_availability SET released_bytes = COALESCE(released_bytes, 0) + ?2
                     WHERE availability_id = ?1",
                    params![*availability_id, to_sql_u64(released, "released bytes")?],
                )?;
            }
        }
        self.storage.timeline_cache.borrow_mut().pruned(
            before_changes,
            self.storage.connection.total_changes(),
            pruned_before,
        );
        Ok(outcome.report)
    }

    /// The bytes the space limit counts, as `apply_retention` measures them.
    pub fn retained_bytes(&self) -> Result<u64> {
        self.storage.live_database_bytes()
    }

    pub fn clear_all(&self) -> Result<ClearReport> {
        self.storage
            .timeline_cache
            .borrow_mut()
            .clear(self.storage.connection.total_changes());
        self.storage.ensure_writable()?;
        let key_path = self.storage.settled_key_path()?;
        let old_key = load_key(&key_path)?;
        let new_key = random_key()?;
        // Stored before anything is deleted, so a full disk or a folder that
        // takes no new file stops here, with the data still whole.
        store_pending_key(&key_path, &new_key)?;
        let transaction =
            Transaction::new_unchecked(&self.storage.connection, TransactionBehavior::Exclusive)?;
        let mut deleted_rows = 0_u64;
        for table in CLEARED_TABLES {
            deleted_rows += transaction.execute(&format!("DELETE FROM {table}"), [])? as u64;
        }
        transaction.commit()?;
        fault("data_cleared")?;
        // The deletion is on disk before the images nothing refers to any more go.
        // They go before the repack, which on a nearly full disk needs their room.
        if let Err(error) = self.checkpoint() {
            eprintln!("the log of the clearing is not folded in yet: {error}");
        }
        let images = self.storage.remove_all_snapshot_files();
        // The rows are zeroed and the pages about to be encrypted anew, so a repack
        // that fails is no reason to keep the old key.
        if let Err(error) = fault("repack")
            .map_err(StorageError::from)
            .and_then(|()| Ok(self.storage.connection.execute_batch("VACUUM;")?))
        {
            eprintln!("repacking the cleared database failed: {error}");
        }
        self.storage.change_key(&old_key, &new_key)?;
        images?;
        check_integrity(&self.storage.connection)?;
        Ok(ClearReport {
            deleted_rows,
            collector_resumed: true,
        })
    }

    pub fn clear_all_coordinated(&self, timeout: Duration) -> Result<ClearReport> {
        self.storage.ensure_writable()?;
        let request_path = self
            .storage
            .control_directory
            .join(COLLECTOR_RESET_REQUEST_FILE);
        let paused_path = self
            .storage
            .control_directory
            .join(COLLECTOR_RESET_PAUSED_FILE);
        let mut request = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&request_path)?;
        request.write_all(b"clear-all")?;
        request.sync_all()?;
        drop(request);

        let started = Instant::now();
        while !paused_path.exists() && started.elapsed() < timeout {
            thread::sleep(Duration::from_millis(50));
        }
        if !paused_path.exists() {
            remove_file_if_present(&request_path)?;
            let _absent_collector = timelens_ipc::SingleInstanceGuard::acquire_collector()
                .map_err(|_| StorageError::Refused(Refusal::CollectorDidNotPause))?;
            remove_file_if_present(&self.storage.control_directory.join(COLLECTOR_SPOOL_FILE))?;
            remove_file_if_present(
                &self
                    .storage
                    .control_directory
                    .join(COLLECTOR_SPOOL_KEY_FILE),
            )?;
            remove_file_if_present(
                &self
                    .storage
                    .control_directory
                    .join(COLLECTOR_TRAY_STATE_FILE),
            )?;
            remove_quarantined_collector_state(&self.storage.control_directory)?;
            return self.clear_all();
        }

        let clear_result = self.clear_all().and_then(|report| {
            remove_quarantined_collector_state(&self.storage.control_directory)?;
            Ok(report)
        });
        remove_file_if_present(&request_path)?;
        let resumed_at = Instant::now();
        while paused_path.exists() && resumed_at.elapsed() < timeout {
            thread::sleep(Duration::from_millis(50));
        }
        // Whether the collector went on is a detail of a clearing that worked, and
        // never hides why one failed.
        clear_result.map(|report| ClearReport {
            collector_resumed: !paused_path.exists(),
            ..report
        })
    }

    /// Fold the whole WAL back into the database file; an error when a reader
    /// kept it from finishing.
    pub fn checkpoint(&self) -> Result<()> {
        checkpoint(&self.storage.connection)
    }

    /// Gives back memory that only speeds up reading: cached views and
    /// SQLite's page cache. Both fill again on the next read.
    pub fn release_memory(&self) -> Result<()> {
        self.storage
            .timeline_cache
            .borrow_mut()
            .clear(self.storage.connection.total_changes());
        self.storage
            .connection
            .execute_batch("PRAGMA shrink_memory;")?;
        Ok(())
    }

    pub fn verify_integrity(&self) -> Result<()> {
        // Under a key that was not confirmed, sound pages would read as damaged.
        if self.storage.quarantine() == Some(Quarantine::KeyUnconfirmed) {
            return self.storage.ensure_writable();
        }
        let result = full_check(&self.storage.connection);
        if result.is_err() {
            self.storage.connection.quarantine(Quarantine::Damaged);
        }
        result
    }

    pub fn periodic_integrity_check(&self, now: i64) -> Result<()> {
        self.storage.ensure_writable()?;
        let previous: i64 = self.storage.connection.query_row(
            "SELECT last_full_check_utc_ms FROM storage_checks WHERE id=1",
            [],
            |r| r.get(0),
        )?;
        if now.saturating_sub(previous) >= 86_400_000 {
            self.verify_integrity()?;
            self.storage.connection.execute(
                "UPDATE storage_checks SET last_full_check_utc_ms=? WHERE id=1",
                [now],
            )?;
        }
        Ok(())
    }
}

impl Storage {
    /// The times a routine cleanup goes by, with the clock at `now_utc_ms` and the
    /// computer on for `uptime_ms`.
    fn retention_clock(&self, now_utc_ms: i64, uptime_ms: i64) -> Result<RetentionClock> {
        let stored = self.connection.query_row(
            "SELECT retention_clock_utc_ms, retention_doubted_utc_ms
             FROM storage_checks WHERE id = 1",
            [],
            |row| {
                Ok(Readings {
                    trusted: row.get(0)?,
                    doubted: row.get(1)?,
                })
            },
        )?;
        let mut readings = stored;
        let mut watch = self.clock_watch.get();
        let expiry = watch.read(&mut readings, now_utc_ms, uptime_ms);
        if readings != stored {
            let before = self.connection.total_changes();
            self.connection.execute(
                "UPDATE storage_checks
                 SET retention_clock_utc_ms = ?1, retention_doubted_utc_ms = ?2 WHERE id = 1",
                params![readings.trusted, readings.doubted],
            )?;
            self.timeline_cache
                .borrow_mut()
                .unchanged_write(before, self.connection.total_changes());
        }
        self.clock_watch.set(watch);
        Ok(RetentionClock {
            now: now_utc_ms,
            activity: expiry,
            snapshots: expiry,
            latest: readings.trusted.max(Some(now_utc_ms)).unwrap_or(now_utc_ms),
        })
    }

    /// The key file, with no earlier change of the key left unfinished: until that
    /// is over, its pending file may hold the only key that opens the database, and
    /// another change would write over it.
    fn settled_key_path(&self) -> Result<PathBuf> {
        let key_path = self.data_directory.join(KEY_FILE);
        if let Err(error) = settle_pending_key(&key_path, &self.database_path) {
            eprintln!("the change of the data key cannot be settled: {error}");
        }
        if pending_key_path(&key_path).try_exists()? {
            return Err(StorageError::Refused(Refusal::KeyChangeUnsettled));
        }
        self.key_file.replace(key_path.clone());
        Ok(key_path)
    }

    /// Encrypt the database with `new_key`, which must already be stored as the
    /// pending key, and make that the dataset's key.
    fn change_key(&self, old_key: &[u8], new_key: &[u8]) -> Result<()> {
        let key_path = self.key_path();
        {
            // The key file must not change before the database has on disk too.
            let _durable = SnapshotWrite::new(&self.connection)?;
            if let Err(error) = rekey(&self.connection, new_key) {
                // Even when the change fails, SQLCipher goes on writing with the key
                // it was given and would leave pages under both. This sets it back.
                if let Err(restore) = rekey(&self.connection, old_key) {
                    eprintln!("returning to the previous data key failed: {restore}");
                }
                eprintln!("changing the data key failed: {error}");
                let _ = settle_pending_key(&key_path, &self.database_path);
                return Err(StorageError::Refused(Refusal::KeyChangeFailed));
            }
        }
        // A crash here: the new key is only in the log.
        fault("key_changed")?;
        if let Err(error) = checkpoint(&self.connection) {
            eprintln!("the log of the key change is not folded in yet: {error}");
        }
        // SQLCipher does not report a commit that failed, as on a full disk: the file
        // would still have the old key while this connection writes with the new one.
        // So ask the file, and write nothing more unless it answers.
        let changed = fault("confirm_key")
            .map_err(StorageError::from)
            .and_then(|()| key_in_use(&key_path, &self.database_path));
        if !matches!(changed, Ok(KeyInUse::Pending)) {
            eprintln!("the database does not answer to its new data key: {changed:?}");
            self.connection.quarantine(Quarantine::KeyUnconfirmed);
            return Err(StorageError::Refused(Refusal::KeyChangeFailed));
        }
        // The key is changed. Only its file is left, and until that is done too every
        // start finds the right one, so this is no reason to call the clearing failed.
        if let Err(error) = settle_pending_key(&key_path, &self.database_path) {
            eprintln!("the new data key takes its place at the next start: {error}");
            self.key_file.replace(pending_key_path(&key_path));
        }
        Ok(())
    }

    /// Whether the database stays over `max_bytes` once repacked. Deleted rows also
    /// leave pages partly empty, so live pages are only an upper bound until the
    /// database is repacked; it is repacked before that bound alone can delete history.
    /// A database with nothing left to remove is not repacked, because retention runs
    /// often and repacking holds the storage lock.
    fn exceeds_size_limit(
        &self,
        max_bytes: u64,
        compacted: &mut bool,
        removable: impl FnOnce() -> Result<bool>,
    ) -> Result<bool> {
        if self.live_database_bytes()? <= max_bytes {
            return Ok(false);
        }
        if *compacted {
            return Ok(true);
        }
        if !removable()? {
            return Ok(false);
        }
        self.compact()?;
        *compacted = true;
        Ok(self.live_database_bytes()? > max_bytes)
    }

    /// Repack the database and fold the WAL back into it.
    fn compact(&self) -> Result<()> {
        self.connection.execute_batch(
            "PRAGMA wal_checkpoint(TRUNCATE); VACUUM; PRAGMA wal_checkpoint(TRUNCATE);",
        )?;
        Ok(())
    }

    /// After the user deletes history, whose rows `secure_delete` already zeroed:
    /// repack the database and fold back the WAL, so no older copy of them
    /// (versions of rewritten rows, pages freed long ago) stays in the file
    /// either. Only routine retention waits until a repack is worthwhile. The
    /// deletion is already committed, so a repack that fails, as on a nearly
    /// full disk, is reported here rather than as a failed deletion.
    pub(crate) fn scrub_after_user_deletion(&self) {
        if let Err(error) = self
            .compact()
            .and_then(|()| self.maintenance().checkpoint())
        {
            eprintln!("repacking after a deletion failed: {error}");
        }
    }

    /// Repack only once enough pages are free to be worth it. A repack rewrites
    /// the whole database and holds the storage lock meanwhile, so routine
    /// cleanups leave small amounts of free space for SQLite to reuse. Returns
    /// whether it repacked.
    fn compact_if_worthwhile(&self) -> Result<bool> {
        let page_size = self.database_pragma("page_size")?;
        let free = self
            .database_pragma("freelist_count")?
            .saturating_mul(page_size);
        let total = self
            .database_pragma("page_count")?
            .saturating_mul(page_size);
        if free >= COMPACT_MIN_FREE_BYTES
            || (free >= COMPACT_MIN_SHARE_BYTES && free.saturating_mul(4) >= total)
        {
            self.compact()?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Bytes held by pages that still store data, excluding free pages and the WAL.
    pub(crate) fn live_database_bytes(&self) -> Result<u64> {
        let live_pages = self
            .database_pragma("page_count")?
            .saturating_sub(self.database_pragma("freelist_count")?);
        Ok(live_pages.saturating_mul(self.database_pragma("page_size")?))
    }

    /// A numeric pragma of the main database.
    fn database_pragma(&self, name: &str) -> Result<u64> {
        // SQLCipher reports page_size as text, so every value is cast explicitly.
        let value: i64 = self.connection.query_row(
            &format!("SELECT CAST({name} AS INTEGER) FROM pragma_{name}()"),
            [],
            |row| row.get(0),
        )?;
        Ok(value.max(0) as u64)
    }

    fn cleanup_before(&self, cutoff_utc_ms: i64, reason: &str) -> Result<CleanupOutcome> {
        if !matches!(reason, "retention_time" | "retention_space") {
            return Err(StorageError::InvalidRequest(
                "cleanup reason is outside the fixed allowlist",
            ));
        }
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        let activity_started = transaction.query_row(
            "SELECT MIN(value) FROM (
                SELECT MIN(started_utc_ms) AS value FROM window_state_intervals
                 WHERE ended_utc_ms < ?1
                UNION ALL
                SELECT MIN(opened_utc_ms) FROM window_instances WHERE closed_utc_ms < ?1
                UNION ALL
                SELECT MIN(started_utc_ms) FROM tray_background_intervals
                 WHERE ended_utc_ms < ?1
                UNION ALL
                SELECT MIN(started_utc_ms) FROM system_intervals WHERE ended_utc_ms < ?1
             )",
            params![cutoff_utc_ms],
            |row| row.get::<_, Option<i64>>(0),
        )?;
        let input_started = transaction.query_row(
            "SELECT MIN(minute_started_utc_ms) FROM input_minute_buckets
             WHERE minute_started_utc_ms < ?1",
            params![cutoff_utc_ms],
            |row| row.get::<_, Option<i64>>(0),
        )?;

        let mut activity_items = 0_u64;
        activity_items += transaction.execute(
            "DELETE FROM window_state_intervals
             WHERE ended_utc_ms < ?1",
            params![cutoff_utc_ms],
        )? as u64;
        activity_items += transaction.execute(
            "DELETE FROM window_instances
             WHERE closed_utc_ms < ?1
               AND NOT EXISTS (
                   SELECT 1 FROM window_state_intervals
                   WHERE window_instance_id = window_instances.instance_id
               )",
            params![cutoff_utc_ms],
        )? as u64;
        activity_items += transaction.execute(
            "DELETE FROM tray_background_intervals
             WHERE ended_utc_ms < ?1",
            params![cutoff_utc_ms],
        )? as u64;
        // Lock, sleep, exclusion and disconnect periods are activity history too.
        activity_items += transaction.execute(
            "DELETE FROM system_intervals WHERE ended_utc_ms < ?1",
            params![cutoff_utc_ms],
        )? as u64;

        let mut input_items = transaction.execute(
            "DELETE FROM input_minute_buckets WHERE minute_started_utc_ms < ?1",
            params![cutoff_utc_ms],
        )? as u64;
        let cutoff_date = utc_date(cutoff_utc_ms);
        input_items += transaction.execute(
            "DELETE FROM daily_physical_key_frequency WHERE local_date < ?1",
            params![cutoff_date],
        )? as u64;
        transaction.execute(
            "DELETE FROM collector_batches WHERE persisted_utc_ms < ?1",
            params![cutoff_utc_ms],
        )?;

        let mut availability_ids = Vec::new();
        if activity_items > 0 {
            availability_ids.push(record_cleanup(
                &transaction,
                "activity",
                activity_started.unwrap_or(cutoff_utc_ms),
                cutoff_utc_ms,
                reason,
                to_sql_u64(activity_items, "cleaned activity items")?,
            )?);
        }
        if input_items > 0 {
            availability_ids.push(record_cleanup(
                &transaction,
                "input",
                input_started.unwrap_or(cutoff_utc_ms),
                cutoff_utc_ms,
                reason,
                to_sql_u64(input_items, "cleaned input items")?,
            )?);
        }
        transaction.commit()?;
        Ok(CleanupOutcome {
            report: RetentionReport {
                activity_items,
                input_items,
                released_bytes: 0,
                ..RetentionReport::default()
            },
            availability_ids,
        })
    }
}

/// Whether a kind of record is kept for fewer days than before.
fn shortened(before: Option<u32>, after: Option<u32>) -> bool {
    after.is_some_and(|after| before.is_none_or(|before| after < before))
}

/// Milliseconds since the computer started, those it slept included as far as Windows
/// can tell (see `retention_clock`).
fn uptime_ms() -> i64 {
    // SAFETY: takes nothing and cannot fail.
    let uptime = unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() };
    i64::try_from(uptime).unwrap_or(i64::MAX)
}

/// Free space that always makes a repack worthwhile.
const COMPACT_MIN_FREE_BYTES: u64 = 8 * 1024 * 1024;

/// Free space that makes a repack worthwhile once it is a quarter of the file.
const COMPACT_MIN_SHARE_BYTES: u64 = 1024 * 1024;

/// How far apart two retention cleanups of one kind may lie and still be one
/// record. Everything before a cleanup's cutoff is gone, so the stretch between
/// one cleanup's cutoff and the next cleanup's first removed row held nothing.
const CLEANUP_MERGE_GAP_MS: i64 = 86_400_000;

/// Record a retention cleanup. A cleanup that follows the latest one of the same
/// kind within a day extends it, so cleanups as the cutoff moves on each run keep
/// one record rather than one per run. Returns the record's id.
fn record_cleanup(
    transaction: &Transaction<'_>,
    data_class: &str,
    started_utc_ms: i64,
    ended_utc_ms: i64,
    reason: &str,
    items: i64,
) -> Result<i64> {
    let previous = transaction
        .query_row(
            "SELECT availability_id FROM data_availability
             WHERE data_class = ?1 AND status = 'cleaned' AND reason = ?4
               AND ended_utc_ms >= ?2 - ?5 AND started_utc_ms <= ?3
             ORDER BY ended_utc_ms DESC, availability_id DESC LIMIT 1",
            params![
                data_class,
                started_utc_ms,
                ended_utc_ms,
                reason,
                CLEANUP_MERGE_GAP_MS
            ],
            |row| row.get::<_, i64>(0),
        )
        .optional()?;
    if let Some(availability_id) = previous {
        transaction.execute(
            "UPDATE data_availability SET
                started_utc_ms = MIN(started_utc_ms, ?2),
                ended_utc_ms = MAX(ended_utc_ms, ?3),
                item_count = COALESCE(item_count, 0) + ?4
             WHERE availability_id = ?1",
            params![availability_id, started_utc_ms, ended_utc_ms, items],
        )?;
        return Ok(availability_id);
    }
    transaction.execute(
        "INSERT INTO data_availability (
            data_class, status, started_utc_ms, ended_utc_ms, reason,
            item_count, released_bytes
         ) VALUES (?1, 'cleaned', ?2, ?3, ?4, ?5, 0)",
        params![data_class, started_utc_ms, ended_utc_ms, reason, items],
    )?;
    Ok(transaction.last_insert_rowid())
}

#[derive(Default)]
struct CleanupOutcome {
    report: RetentionReport,
    availability_ids: Vec<i64>,
}

impl CleanupOutcome {
    fn merge(&mut self, other: Self) {
        self.report.activity_items = self
            .report
            .activity_items
            .saturating_add(other.report.activity_items);
        self.report.input_items = self
            .report
            .input_items
            .saturating_add(other.report.input_items);
        self.report.snapshot_items = self
            .report
            .snapshot_items
            .saturating_add(other.report.snapshot_items);
        self.report.released_bytes = self
            .report
            .released_bytes
            .saturating_add(other.report.released_bytes);
        self.availability_ids.extend(other.availability_ids);
    }

    fn has_database_cleanup(&self) -> bool {
        self.report.activity_items > 0 || self.report.input_items > 0
    }

    fn has_any_cleanup(&self) -> bool {
        self.has_database_cleanup() || self.report.snapshot_items > 0
    }
}

fn oldest_detail_timestamp(connection: &Connection) -> Result<Option<i64>> {
    connection
        .query_row(
            "SELECT MIN(value) FROM (
                SELECT MIN(ended_utc_ms) AS value FROM window_state_intervals
                UNION ALL
                SELECT MIN(closed_utc_ms) FROM window_instances
                UNION ALL
                SELECT MIN(ended_utc_ms) FROM tray_background_intervals
                UNION ALL
                SELECT MIN(minute_started_utc_ms) FROM input_minute_buckets
                UNION ALL
                SELECT MIN(ended_utc_ms) FROM system_intervals
             )",
            [],
            |row| row.get(0),
        )
        .map_err(Into::into)
}

fn utc_date(utc_ms: i64) -> String {
    let (year, month, day) = civil_from_days(utc_ms.div_euclid(86_400_000));
    format!("{year:04}-{month:02}-{day:02}")
}

fn civil_from_days(days_since_unix_epoch: i64) -> (i32, u32, u32) {
    let shifted = days_since_unix_epoch + 719_468;
    let era = if shifted >= 0 {
        shifted
    } else {
        shifted - 146_096
    } / 146_097;
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    year += if month <= 2 { 1 } else { 0 };
    (year as i32, month as u32, day as u32)
}

/// Remove collector state the collector moved aside after finding it unreadable.
pub(crate) fn remove_quarantined_collector_state(directory: &Path) -> Result<()> {
    for name in [
        COLLECTOR_SPOOL_FILE,
        COLLECTOR_SPOOL_KEY_FILE,
        COLLECTOR_TRAY_STATE_FILE,
    ] {
        remove_file_if_present(&directory.join(format!("{name}{COLLECTOR_QUARANTINE_SUFFIX}")))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        SnapshotPolicy,
        database::open_encrypted,
        faults::{fail_after, fail_at, failed},
        fixtures::{self, event_batch, window_event},
        keys::PENDING_KEY_FILE,
        portable::table_names,
        snapshot_container::tests::{request, store_on_day},
    };
    use chrono::{Local, TimeZone};
    use std::fs;
    use timelens_ipc::{
        CollectorEvent, InputMinute, PhysicalKeyCount, WindowTransitionKind, collector_event,
    };

    #[test]
    fn retention_deletes_detail_but_preserves_the_anonymous_ledger() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        storage
            .maintenance()
            .set_retention_policy(RetentionPolicy {
                days: Some(1),
                max_bytes: 100 * 1024 * 1024,
            })
            .unwrap();
        let base = 1_699_999_980_000;
        storage
            .ingest()
            .event_batch(&event_batch(
                10,
                1,
                vec![
                    window_event(WindowTransitionKind::Opened, base, 10, true, true),
                    window_event(
                        WindowTransitionKind::Closed,
                        base + 1_000,
                        1_010,
                        false,
                        false,
                    ),
                    CollectorEvent {
                        observed_at_utc_ms: base + 1_000,
                        monotonic_ms: 1_010,
                        body: Some(collector_event::Body::SystemInterval(
                            timelens_ipc::SystemInterval {
                                kind: "locked".to_owned(),
                                started_utc_ms: base,
                                duration_ms: 1_000,
                                timezone_offset_minutes: 480,
                            },
                        )),
                    },
                    CollectorEvent {
                        observed_at_utc_ms: base + 60_000,
                        monotonic_ms: 60_010,
                        body: Some(collector_event::Body::InputMinute(InputMinute {
                            anonymous_only: false,
                            minute_started_at_utc_ms: base,
                            timezone_offset_minutes: 480,
                            local_date: "2023-11-15".to_owned(),
                            focused_application_identity: Some(
                                "path:c:\\apps\\private-marker.exe".to_owned(),
                            ),
                            keyboard_count: 1,
                            left_click_count: 0,
                            middle_click_count: 0,
                            right_click_count: 0,
                            key_counts: vec![PhysicalKeyCount {
                                scan_code: 0x1e,
                                keyboard_layout: 1,
                                count: 1,
                            }],
                        })),
                    },
                ],
            ))
            .unwrap();

        let report = storage
            .maintenance()
            .apply_retention(base + 2 * 86_400_000)
            .unwrap();
        assert!(report.activity_items > 0);
        assert!(report.input_items > 0);
        let detailed_input: i64 = storage
            .connection
            .query_row("SELECT COUNT(*) FROM input_minute_buckets", [], |row| {
                row.get(0)
            })
            .unwrap();
        let ledger: i64 = storage
            .connection
            .query_row(
                "SELECT SUM(keyboard_count) FROM anonymous_daily_input_ledger",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let cleanup_records: i64 = storage
            .connection
            .query_row(
                "SELECT COUNT(*) FROM data_availability WHERE status = 'cleaned'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let system_intervals: i64 = storage
            .connection
            .query_row("SELECT COUNT(*) FROM system_intervals", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(detailed_input, 0);
        assert_eq!(ledger, 1);
        assert_eq!(cleanup_records, 2);
        assert_eq!(system_intervals, 0);
    }

    #[test]
    fn retention_each_minute_extends_one_record_and_does_not_repack() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        storage
            .maintenance()
            .set_retention_policy(RetentionPolicy {
                days: Some(1),
                max_bytes: 100 * 1024 * 1024,
            })
            .unwrap();
        let base = 1_699_999_980_000_i64;
        for minute in 0..3 {
            storage
                .connection
                .execute(
                    "INSERT INTO input_minute_buckets(
                        minute_started_utc_ms, timezone_offset_minutes, local_date,
                        focused_application_identity, keyboard_count, left_click_count,
                        middle_click_count, right_click_count
                     ) VALUES (?1, 0, '2023-11-14', NULL, 1, 0, 0, 0)",
                    params![base + minute * 60_000],
                )
                .unwrap();
        }
        let cleaned = || -> (i64, i64) {
            storage
                .connection
                .query_row(
                    "SELECT COUNT(*), COALESCE(SUM(item_count), 0) FROM data_availability
                     WHERE status = 'cleaned' AND data_class = 'input'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap()
        };
        let day = 86_400_000;
        let first = storage
            .maintenance()
            .apply_retention(base + day + 30_000)
            .unwrap();
        assert_eq!(first.input_items, 1);
        assert_eq!(cleaned(), (1, 1));
        // A minute later the cutoff has moved on by one row: the same record grows.
        storage
            .maintenance()
            .apply_retention(base + day + 90_000)
            .unwrap();
        assert_eq!(cleaned(), (1, 2));
        // With nothing past the cutoff, nothing is recorded.
        storage
            .maintenance()
            .apply_retention(base + day + 90_000)
            .unwrap();
        assert_eq!(cleaned(), (1, 2));
        // A small cleanup leaves its free pages for SQLite to reuse.
        assert!(!storage.compact_if_worthwhile().unwrap());
    }

    #[test]
    fn a_cleanup_the_user_runs_returns_free_space_left_by_earlier_ones() {
        let directory = tempfile::tempdir().unwrap();
        let (storage, _) = fragmented_storage(directory.path());
        storage
            .connection
            .execute(
                "DELETE FROM input_minute_buckets WHERE bucket_id % 3 = 0",
                [],
            )
            .unwrap();
        assert!(storage.database_pragma("freelist_count").unwrap() > 0);
        // Routine retention with nothing past its cutoff leaves the pages alone.
        storage
            .maintenance()
            .apply_retention(FRAGMENTED_START)
            .unwrap();
        assert!(storage.database_pragma("freelist_count").unwrap() > 0);
        storage
            .maintenance()
            .apply_retention_and_compact(FRAGMENTED_START)
            .unwrap();
        assert_eq!(storage.database_pragma("freelist_count").unwrap(), 0);
    }

    #[test]
    fn live_bytes_count_only_pages_that_hold_data() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        let live = storage.live_database_bytes().unwrap();
        assert!(live > 0);
        storage.maintenance().checkpoint().unwrap();
        assert!(live <= fs::metadata(storage.database_path()).unwrap().len());
    }

    /// Three days of input minutes with every other row deleted. The rows were
    /// inserted out of time order, so the deletions free almost no whole page: live
    /// pages stay near their old count while a repacked database is about half as large.
    fn fragmented_storage(directory: &Path) -> (Storage, i64) {
        let storage = Storage::open(directory).unwrap();
        let rows = 60_000_i64;
        let transaction = storage.connection.unchecked_transaction().unwrap();
        for row in 0..rows {
            let minute = (row * 7_919) % rows % (3 * 1_440);
            transaction
                .execute(
                    "INSERT INTO input_minute_buckets(
                        minute_started_utc_ms, timezone_offset_minutes, local_date,
                        focused_application_identity, keyboard_count, left_click_count,
                        middle_click_count, right_click_count
                     ) VALUES (?1, 0, '2023-11-14', NULL, ?2, 0, 0, 0)",
                    params![FRAGMENTED_START + minute * 60_000, row],
                )
                .unwrap();
        }
        transaction.commit().unwrap();
        storage
            .connection
            .execute(
                "DELETE FROM input_minute_buckets WHERE bucket_id % 2 = 0",
                [],
            )
            .unwrap();
        let remaining = storage
            .connection
            .query_row("SELECT COUNT(*) FROM input_minute_buckets", [], |row| {
                row.get(0)
            })
            .unwrap();
        (storage, remaining)
    }

    const FRAGMENTED_START: i64 = 1_699_920_000_000;

    #[test]
    fn space_retention_keeps_history_that_fits_once_repacked() {
        let probe_directory = tempfile::tempdir().unwrap();
        let (probe, _) = fragmented_storage(probe_directory.path());
        probe.compact().unwrap();
        let repacked = database_files_bytes(probe.database_path());

        let directory = tempfile::tempdir().unwrap();
        let (storage, remaining) = fragmented_storage(directory.path());
        let live = storage.live_database_bytes().unwrap();
        let max_bytes = ((repacked + live) / 2).max(1024 * 1024);
        assert!(
            repacked + 128 * 1024 < max_bytes && max_bytes < live,
            "repacked={repacked} live={live}"
        );
        storage
            .maintenance()
            .set_retention_policy(RetentionPolicy {
                days: None,
                max_bytes,
            })
            .unwrap();

        storage
            .maintenance()
            .apply_retention(FRAGMENTED_START + 4 * 86_400_000)
            .unwrap();

        let kept: i64 = storage
            .connection
            .query_row("SELECT COUNT(*) FROM input_minute_buckets", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(kept, remaining);
        assert!(database_files_bytes(storage.database_path()) <= max_bytes);
    }

    #[test]
    fn a_database_over_its_limit_with_nothing_to_remove_is_not_repacked() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        let transaction = storage.connection.unchecked_transaction().unwrap();
        for row in 0..40_000_i64 {
            transaction
                .execute(
                    "INSERT INTO applications(
                        identity, identity_source, first_observed_utc_ms, last_observed_utc_ms
                     ) VALUES (?1, 1, 0, 0)",
                    params![format!(r"path:c:\apps\an-application-{row:08}.exe")],
                )
                .unwrap();
        }
        transaction.commit().unwrap();
        storage
            .connection
            .execute("DELETE FROM applications WHERE rowid > 30000", [])
            .unwrap();
        let free_pages = || -> i64 {
            storage
                .connection
                .query_row(
                    "SELECT CAST(freelist_count AS INTEGER) FROM pragma_freelist_count()",
                    [],
                    |row| row.get(0),
                )
                .unwrap()
        };
        assert!(free_pages() > 0);
        assert!(storage.live_database_bytes().unwrap() > 1024 * 1024);
        storage
            .maintenance()
            .set_retention_policy(RetentionPolicy {
                days: None,
                max_bytes: 1024 * 1024,
            })
            .unwrap();

        let report = storage
            .maintenance()
            .apply_retention(1_700_000_000_000)
            .unwrap();

        assert_eq!(report.activity_items + report.input_items, 0);
        assert!(free_pages() > 0);
    }

    #[test]
    fn space_retention_counts_system_intervals_as_the_oldest_detail() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        let day = 86_400_000_i64;
        storage
            .connection
            .execute(
                "INSERT INTO system_intervals(
                    kind, started_utc_ms, ended_utc_ms, duration_ms, timezone_offset_minutes
                 ) VALUES ('locked', ?1, ?2, ?3, 0)",
                params![FRAGMENTED_START, FRAGMENTED_START + 60_000, 60_000],
            )
            .unwrap();
        assert_eq!(
            oldest_detail_timestamp(&storage.connection).unwrap(),
            Some(FRAGMENTED_START + 60_000)
        );
        let removed = storage
            .cleanup_before(FRAGMENTED_START + 60_000 + day, "retention_space")
            .unwrap();
        assert!(removed.report.activity_items > 0);
        assert_eq!(oldest_detail_timestamp(&storage.connection).unwrap(), None);
        // The cleaned range starts where the deleted interval started, not where it ended.
        let cleaned_from: i64 = storage
            .connection
            .query_row(
                "SELECT started_utc_ms FROM data_availability
                 WHERE data_class = 'activity' AND reason = 'retention_space'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(cleaned_from, FRAGMENTED_START);
    }

    #[test]
    fn clear_all_rotates_the_key_and_preserves_retention_settings() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        let policy = RetentionPolicy {
            days: Some(7),
            max_bytes: 50 * 1024 * 1024,
        };
        storage.maintenance().set_retention_policy(policy).unwrap();
        storage.record_component_health("core", 3, None).unwrap();
        let key_path = directory.path().join(KEY_FILE);
        let old_protected_key = fs::read(&key_path).unwrap();

        let report = storage.maintenance().clear_all().unwrap();
        assert!(report.deleted_rows > 0);
        assert_eq!(storage.maintenance().retention_policy().unwrap(), policy);
        assert_ne!(fs::read(&key_path).unwrap(), old_protected_key);
        drop(storage);

        let reopened = Storage::open(directory.path()).unwrap();
        assert_eq!(reopened.maintenance().retention_policy().unwrap(), policy);
        let health_rows: i64 = reopened
            .connection
            .query_row("SELECT COUNT(*) FROM runtime_health", [], |row| row.get(0))
            .unwrap();
        assert_eq!(health_rows, 0);
    }

    #[test]
    fn coordinated_clear_waits_for_collector_and_resumes_it() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        storage.record_component_health("core", 3, None).unwrap();
        let key_path = directory.path().join(KEY_FILE);
        let old_protected_key = fs::read(&key_path).unwrap();
        let request_path = directory.path().join(COLLECTOR_RESET_REQUEST_FILE);
        let paused_path = directory.path().join(COLLECTOR_RESET_PAUSED_FILE);
        let collector_request_path = request_path.clone();
        let collector_paused_path = paused_path.clone();
        let collector = thread::spawn(move || {
            let started = Instant::now();
            while !collector_request_path.exists() && started.elapsed() < Duration::from_secs(2) {
                thread::sleep(Duration::from_millis(5));
            }
            assert!(collector_request_path.exists());
            fs::write(&collector_paused_path, b"paused").unwrap();
            let paused_at = Instant::now();
            while collector_request_path.exists() && paused_at.elapsed() < Duration::from_secs(2) {
                thread::sleep(Duration::from_millis(5));
            }
            assert!(!collector_request_path.exists());
            fs::remove_file(&collector_paused_path).unwrap();
        });

        let report = storage
            .maintenance()
            .clear_all_coordinated(Duration::from_secs(2))
            .unwrap();
        collector.join().unwrap();
        assert!(report.deleted_rows > 0);
        assert!(report.collector_resumed);
        assert!(!request_path.exists());
        assert!(!paused_path.exists());
        assert_ne!(fs::read(key_path).unwrap(), old_protected_key);
    }

    #[test]
    fn coordinated_clear_removes_offline_collector_artifacts() {
        // Clearing takes the collector's mutex; an installed one may hold the real one.
        timelens_ipc::use_instance_scope(&format!("Timelens.Test.{}", std::process::id()));
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        storage.record_component_health("core", 3, None).unwrap();
        let collector_artifacts = [
            directory.path().join(COLLECTOR_SPOOL_FILE),
            directory.path().join(COLLECTOR_SPOOL_KEY_FILE),
            directory.path().join(COLLECTOR_TRAY_STATE_FILE),
        ];
        for artifact in &collector_artifacts {
            fs::write(artifact, b"offline-artifact").unwrap();
        }

        let report = storage
            .maintenance()
            .clear_all_coordinated(Duration::from_millis(10))
            .unwrap();
        assert!(report.deleted_rows > 0);
        assert!(
            collector_artifacts
                .iter()
                .all(|artifact| !artifact.exists())
        );
        assert!(!directory.path().join(COLLECTOR_RESET_REQUEST_FILE).exists());
    }

    fn count(storage: &Storage, table: &str) -> i64 {
        storage
            .connection
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap()
    }

    /// The dataset as a crash at this moment would leave it: the files as they are
    /// now, with nothing closed or folded in.
    fn crashed_copy(source: &Path) -> tempfile::TempDir {
        let copy = tempfile::tempdir().unwrap();
        for entry in fs::read_dir(source).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_file()
                && !entry.path().ends_with("timelens.sqlite3-shm")
            {
                fs::copy(entry.path(), copy.path().join(entry.file_name())).unwrap();
            }
        }
        copy
    }

    #[test]
    fn clearing_decides_about_every_table() {
        let (_directory, storage) = fixtures::storage();
        let mut decided = [CLEARED_TABLES, KEPT_TABLES].concat();
        decided.sort_unstable();
        assert_eq!(table_names(&storage.connection).unwrap(), decided);
    }

    #[test]
    fn clearing_that_cannot_store_its_new_key_deletes_nothing() {
        let (directory, storage) = fixtures::storage();
        let key_path = directory.path().join(KEY_FILE);
        let old_protected_key = fs::read(&key_path).unwrap();
        for point in ["side_file_written", "replace_file"] {
            fail_at(point);
            assert!(matches!(
                storage.maintenance().clear_all(),
                Err(StorageError::Io(_))
            ));
            assert!(failed());
            assert_eq!(fs::read(&key_path).unwrap(), old_protected_key);
            assert_eq!(count(&storage, "window_instances"), 1);
        }
        drop(storage);

        let reopened = Storage::open(directory.path()).unwrap();
        reopened.maintenance().verify_integrity().unwrap();
        assert_eq!(count(&reopened, "window_instances"), 1);
        reopened.maintenance().clear_all().unwrap();
        assert_ne!(fs::read(&key_path).unwrap(), old_protected_key);
    }

    #[test]
    fn a_crash_after_the_data_is_gone_leaves_a_dataset_that_opens() {
        let (directory, storage) = fixtures::storage();
        fail_at("data_cleared");
        assert!(storage.maintenance().clear_all().is_err());
        assert!(failed());
        let crashed = crashed_copy(directory.path());
        assert!(crashed.path().join(PENDING_KEY_FILE).exists());
        let reopened = Storage::open(crashed.path()).unwrap();
        assert_eq!(count(&reopened, "window_instances"), 0);
        reopened.maintenance().verify_integrity().unwrap();
        assert!(!crashed.path().join(PENDING_KEY_FILE).exists());
        // The one that went on is no worse off, and clearing again finishes.
        storage.maintenance().clear_all().unwrap();
        assert!(!directory.path().join(PENDING_KEY_FILE).exists());
    }

    #[test]
    fn a_crash_between_the_database_and_the_key_file_leaves_a_dataset_that_opens() {
        let (directory, storage) = fixtures::storage();
        let key_path = directory.path().join(KEY_FILE);
        let old_protected_key = fs::read(&key_path).unwrap();
        // The first replacement stores the pending key, the second makes it the key.
        fail_after("replace_file", 1);
        storage.maintenance().clear_all().unwrap();
        assert!(failed());
        assert_eq!(fs::read(&key_path).unwrap(), old_protected_key);
        // The data is under the new key, which only the pending file still has.
        let crashed = crashed_copy(directory.path());
        let pending = fs::read(crashed.path().join(PENDING_KEY_FILE)).unwrap();
        let reopened = Storage::open(crashed.path()).unwrap();
        reopened.maintenance().verify_integrity().unwrap();
        assert_eq!(fs::read(crashed.path().join(KEY_FILE)).unwrap(), pending);
        // Starting asks about an upgrade before it opens anything.
        let crashed = crashed_copy(directory.path());
        assert!(Storage::pending_upgrade(crashed.path()).unwrap().is_none());
        assert_eq!(fs::read(crashed.path().join(KEY_FILE)).unwrap(), pending);

        // The process that went on keeps working, and moves or clears as usual.
        storage.record_component_health("core", 3, None).unwrap();
        storage.maintenance().clear_all().unwrap();
        assert!(!directory.path().join(PENDING_KEY_FILE).exists());
        drop(storage);
        Storage::open(directory.path()).unwrap();
    }

    #[test]
    fn a_crash_while_the_new_key_is_only_in_the_log_leaves_a_dataset_that_opens() {
        let (directory, storage) = fixtures::storage();
        fail_at("key_changed");
        assert!(storage.maintenance().clear_all().is_err());
        assert!(failed());
        let crashed = crashed_copy(directory.path());
        assert!(
            crashed
                .path()
                .join("timelens.sqlite3-wal")
                .metadata()
                .unwrap()
                .len()
                > 0
        );
        let reopened = Storage::open(crashed.path()).unwrap();
        assert_eq!(count(&reopened, "window_instances"), 0);
        reopened.maintenance().verify_integrity().unwrap();
        assert!(!crashed.path().join(PENDING_KEY_FILE).exists());
    }

    #[test]
    fn a_key_change_that_cannot_be_confirmed_stops_writing_and_is_not_called_damage() {
        let (directory, storage) = fixtures::storage();
        fail_at("confirm_key");
        assert!(matches!(
            storage.maintenance().clear_all(),
            Err(StorageError::Refused(Refusal::KeyChangeFailed))
        ));
        assert!(failed());
        assert_eq!(storage.quarantine(), Some(Quarantine::KeyUnconfirmed));
        assert!(storage.record_component_health("core", 3, None).is_err());
        for refused in [
            storage.maintenance().clear_all().map(|_| ()),
            storage.maintenance().verify_integrity(),
        ] {
            assert!(matches!(
                refused,
                Err(StorageError::Refused(Refusal::KeyChangeFailed))
            ));
        }
        drop(storage);
        // The next start finds the key and goes on.
        let reopened = Storage::open(directory.path()).unwrap();
        assert_eq!(reopened.quarantine(), None);
        assert_eq!(count(&reopened, "window_instances"), 0);
        reopened.maintenance().clear_all().unwrap();
    }

    #[test]
    fn clearing_never_writes_over_a_pending_key_that_may_be_the_only_one() {
        use std::os::windows::fs::OpenOptionsExt;
        let (directory, storage) = fixtures::storage();
        // The data is under the new key, and its file is not in place yet.
        fail_after("replace_file", 1);
        storage.maintenance().clear_all().unwrap();
        assert!(failed());
        storage.record_component_health("core", 3, None).unwrap();
        let pending = directory.path().join(PENDING_KEY_FILE);
        let key = fs::read(&pending).unwrap();
        // Another program keeps it from being read for a moment.
        let held = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&pending)
            .unwrap();
        assert!(matches!(
            storage.maintenance().clear_all(),
            Err(StorageError::Refused(Refusal::KeyChangeUnsettled))
        ));
        assert_eq!(count(&storage, "runtime_health"), 1);
        drop(held);
        assert_eq!(fs::read(&pending).unwrap(), key);
        storage.maintenance().clear_all().unwrap();
        drop(storage);
        Storage::open(directory.path()).unwrap();
    }

    #[test]
    fn a_disk_with_no_room_to_repack_still_ends_cleared_and_under_a_new_key() {
        let (directory, storage) = fixtures::storage();
        storage
            .snapshots()
            .store(&crate::snapshot_container::tests::request(
                1_700_000_000_000,
                10,
            ))
            .unwrap();
        let old_protected_key = fs::read(directory.path().join(KEY_FILE)).unwrap();
        fail_at("repack");
        storage.maintenance().clear_all().unwrap();
        assert!(failed());
        assert_ne!(
            fs::read(directory.path().join(KEY_FILE)).unwrap(),
            old_protected_key
        );
        let images = fs::read_dir(directory.path().join("snapshots"));
        assert_eq!(images.map_or(0, Iterator::count), 0);
    }

    #[test]
    fn a_key_change_the_database_refuses_leaves_every_page_under_the_old_key() {
        let (directory, storage) = fixtures::storage();
        storage
            .connection
            .execute_batch("PRAGMA busy_timeout=0")
            .unwrap();
        let old_key = load_key(&storage.key_path()).unwrap();
        let new_key = random_key().unwrap();
        store_pending_key(&storage.key_path(), &new_key).unwrap();
        let writer = open_encrypted(&storage.database_path, &old_key, false).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE;").unwrap();
        assert!(matches!(
            storage.change_key(&old_key, &new_key),
            Err(StorageError::Refused(Refusal::KeyChangeFailed))
        ));
        drop(writer);
        assert!(!directory.path().join(PENDING_KEY_FILE).exists());
        // What is written next must still be under the key that is on disk.
        for id in 0..500 {
            storage
                .connection
                .execute(
                    "INSERT INTO applications VALUES(?1, 1, 0, 0)",
                    [format!("path:c:\\apps\\{id}.exe")],
                )
                .unwrap();
        }
        drop(storage);
        let reopened = Storage::open(directory.path()).unwrap();
        reopened.maintenance().verify_integrity().unwrap();
        assert!(count(&reopened, "applications") >= 500);
    }

    #[test]
    fn a_policy_out_of_range_is_refused_and_not_called_damage() {
        let (_directory, storage) = fixtures::storage();
        assert!(matches!(
            storage.maintenance().set_retention_policy(RetentionPolicy {
                days: Some(0),
                ..RetentionPolicy::default()
            }),
            Err(StorageError::Refused(Refusal::RetentionOutOfRange))
        ));
        assert!(matches!(
            storage.snapshots().set_policy(
                SnapshotPolicy {
                    interval_minutes: 7,
                    ..SnapshotPolicy::default()
                },
                0
            ),
            Err(StorageError::Refused(Refusal::SnapshotPolicyOutOfRange))
        ));
    }

    #[test]
    fn a_collector_that_does_not_come_back_is_told_beside_the_clearing() {
        let (directory, storage) = fixtures::storage();
        // It paused, and never takes the note away again.
        fs::write(directory.path().join(COLLECTOR_RESET_PAUSED_FILE), b"").unwrap();
        let report = storage
            .maintenance()
            .clear_all_coordinated(Duration::from_millis(10))
            .unwrap();
        assert!(report.deleted_rows > 0);
        assert!(!report.collector_resumed);
        assert_eq!(count(&storage, "window_instances"), 0);
    }

    #[test]
    fn a_cleanup_is_recorded_from_where_what_it_removed_began() {
        // The editor window is open from 1000 to 6000.
        let (_dir, storage) = fixtures::storage();
        storage
            .maintenance()
            .set_retention_policy(RetentionPolicy {
                days: Some(1),
                ..RetentionPolicy::default()
            })
            .unwrap();
        let end = 86_400_000 + 7_000;
        storage.maintenance().apply_retention(end).unwrap();
        let cleaned: (i64, i64) = storage
            .connection
            .query_row(
                "SELECT started_utc_ms, ended_utc_ms FROM data_availability
                 WHERE status = 'cleaned' AND data_class = 'activity'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(cleaned, (1_000, 7_000));
        // So none of the time it took counts as observed with nothing going on.
        assert_eq!(storage.timeline().coverage(1_000, 6_000).unwrap().0, 0);

        // The same for the states of a window that is still open and stays.
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        storage
            .ingest()
            .event_batch(&event_batch(
                1,
                1,
                vec![
                    window_event(WindowTransitionKind::Opened, 1_000, 10, true, true),
                    window_event(WindowTransitionKind::Updated, 6_000, 5_010, true, false),
                ],
            ))
            .unwrap();
        storage.cleanup_before(7_000, "retention_time").unwrap();
        let started: i64 = storage
            .connection
            .query_row(
                "SELECT started_utc_ms FROM data_availability WHERE status = 'cleaned'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(started, 1_000);
    }

    const DAY: i64 = 86_400_000;
    const FIRST_DAY: i64 = 1_699_999_980_000;

    /// A minute of input on each of thirty days, kept for thirty.
    fn thirty_days(directory: &Path) -> Storage {
        let storage = Storage::open(directory).unwrap();
        storage
            .maintenance()
            .set_retention_policy(RetentionPolicy {
                days: Some(30),
                ..RetentionPolicy::default()
            })
            .unwrap();
        for day in 0..30 {
            storage
                .connection
                .execute(
                    "INSERT INTO input_minute_buckets(
                        minute_started_utc_ms, timezone_offset_minutes, local_date,
                        focused_application_identity, keyboard_count, left_click_count,
                        middle_click_count, right_click_count
                     ) VALUES (?1, 0, '2023-11-14', NULL, 1, 0, 0, 0)",
                    params![FIRST_DAY + day * DAY],
                )
                .unwrap();
        }
        storage
    }

    fn minutes_left(storage: &Storage) -> i64 {
        storage
            .connection
            .query_row("SELECT COUNT(*) FROM input_minute_buckets", [], |row| {
                row.get(0)
            })
            .unwrap()
    }

    /// The time routine cleanups last went by.
    fn recorded_clock(storage: &Storage) -> Option<i64> {
        storage
            .connection
            .query_row(
                "SELECT retention_clock_utc_ms FROM storage_checks",
                [],
                |row| row.get(0),
            )
            .unwrap()
    }

    const HOUR: i64 = 3_600_000;

    /// A routine cleanup with the computer on for `uptime`.
    fn clean(storage: &Storage, now: i64, uptime: i64) -> RetentionReport {
        let clock = storage.retention_clock(now, uptime).unwrap();
        storage.maintenance().retention(clock, false).unwrap()
    }

    #[test]
    fn a_clock_set_far_ahead_does_not_delete_everything_at_once() {
        let directory = tempfile::tempdir().unwrap();
        let storage = thirty_days(directory.path());
        let now = FIRST_DAY + 30 * DAY;
        clean(&storage, now, 0);
        assert_eq!(minutes_left(&storage), 30);
        // A year ahead, by mistake: a day goes, and one more each hour.
        for (hours, left) in [(0, 29), (0, 29), (1, 28), (2, 27)] {
            clean(&storage, now + 365 * DAY + hours * HOUR, hours * HOUR);
            assert_eq!(minutes_left(&storage), left);
        }
        // Jumping again gives it no more.
        clean(&storage, now + 400 * DAY, 2 * HOUR);
        assert_eq!(minutes_left(&storage), 27);
        // Set right, what is left goes when it is that old.
        clean(&storage, now + 3 * HOUR, 3 * HOUR);
        assert_eq!(minutes_left(&storage), 27);
        assert_eq!(recorded_clock(&storage), Some(now + 3 * HOUR));
    }

    #[test]
    fn a_clock_that_held_for_a_day_is_gone_by_after_a_restart_too() {
        let directory = tempfile::tempdir().unwrap();
        let storage = thirty_days(directory.path());
        let now = FIRST_DAY + 30 * DAY;
        clean(&storage, now, 0);
        // Back after ten days, with the app started anew a day later.
        let back = now + 10 * DAY;
        clean(&storage, back, HOUR);
        assert_eq!(minutes_left(&storage), 29);
        drop(storage);
        let storage = Storage::open(directory.path()).unwrap();
        clean(&storage, back + DAY, HOUR);
        assert_eq!(minutes_left(&storage), 19);
        assert_eq!(recorded_clock(&storage), Some(back + DAY));
    }

    #[test]
    fn a_cleanup_while_the_clock_is_behind_changes_nothing_for_later_ones() {
        let directory = tempfile::tempdir().unwrap();
        let storage = thirty_days(directory.path());
        let now = FIRST_DAY + 30 * DAY;
        clean(&storage, now, 0);
        for behind in [now - 365 * DAY, now - DAY] {
            clean(&storage, behind, 0);
            storage
                .maintenance()
                .apply_retention_and_compact(behind)
                .unwrap();
            assert_eq!(minutes_left(&storage), 30);
            assert_eq!(recorded_clock(&storage), Some(now));
        }
        // Set right, it goes by the clock at once.
        clean(&storage, now + DAY, DAY);
        assert_eq!(minutes_left(&storage), 29);
        assert_eq!(recorded_clock(&storage), Some(now + DAY));
    }

    #[test]
    fn the_space_limit_holds_whatever_the_clock_says() {
        // Years behind, and further ahead than a cleanup goes at once.
        for wrong in [-3 * 365 * DAY, 3 * 365 * DAY] {
            let directory = tempfile::tempdir().unwrap();
            let (storage, kept) = fragmented_storage(directory.path());
            let now = FRAGMENTED_START + 4 * DAY;
            storage.maintenance().apply_retention(now).unwrap();
            assert_eq!(minutes_left(&storage), kept);
            let limit = 1024 * 1024;
            storage
                .maintenance()
                .set_retention_policy(RetentionPolicy {
                    days: None,
                    max_bytes: limit,
                })
                .unwrap();
            assert!(storage.live_database_bytes().unwrap() > limit);
            storage.maintenance().apply_retention(now + wrong).unwrap();
            assert!(database_files_bytes(storage.database_path()) <= limit);
        }
    }

    #[test]
    fn only_what_is_kept_for_less_goes_by_the_clock_at_once() {
        // The clock is ten days ahead of the last cleanup: how many days of activity
        // and snapshots were kept and now are, and the days of each left after it.
        let day = Some;
        let month = (day(30), day(30));
        for (kept, (activity, snapshots), minutes, images) in [
            (month, (day(20), day(30)), 10, 29),
            (month, (day(30), day(20)), 29, 10),
            (month, (day(20), day(20)), 10, 10),
            ((None, None), (day(20), None), 10, 30),
            ((None, None), (None, day(20)), 30, 10),
            // Kept as long, longer or for good, nothing more goes at once.
            (month, month, 29, 29),
            (month, (day(31), day(30)), 30, 29),
            (month, (day(30), day(31)), 29, 30),
            (month, (None, day(30)), 30, 29),
            (month, (day(30), None), 29, 30),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let storage = thirty_days(directory.path());
            // Noon, so that a day of time off moves the local day on by one.
            let now = Local
                .with_ymd_and_hms(2023, 12, 14, 12, 0, 0)
                .single()
                .unwrap()
                .timestamp_millis();
            storage
                .connection
                .execute("DELETE FROM input_minute_buckets", [])
                .unwrap();
            let today = Local.timestamp_millis_opt(now).unwrap().date_naive();
            for ago in 0..30_u8 {
                let at = now - i64::from(ago) * DAY;
                storage
                    .connection
                    .execute(
                        "INSERT INTO input_minute_buckets(
                            minute_started_utc_ms, timezone_offset_minutes, local_date,
                            focused_application_identity, keyboard_count, left_click_count,
                            middle_click_count, right_click_count
                         ) VALUES (?1, 0, '2023-11-14', NULL, 1, 0, 0, 0)",
                        params![at - at.rem_euclid(60_000) - 60_000],
                    )
                    .unwrap();
                let day = today - chrono::Days::new(ago.into());
                store_on_day(&storage, &request(at, ago), &day.to_string());
            }
            let set = |activity: Option<u32>, snapshots: Option<u32>| {
                storage
                    .maintenance()
                    .set_retention_policy(RetentionPolicy {
                        days: activity,
                        ..RetentionPolicy::default()
                    })
                    .unwrap();
                let mut policy = storage.snapshots().policy().unwrap();
                policy.retention_days = snapshots;
                storage.snapshots().set_policy(policy, now).unwrap();
            };
            set(kept.0, kept.1);
            storage.maintenance().apply_retention(now).unwrap();
            assert_eq!(minutes_left(&storage), 30);
            let before = storage.maintenance().retained_days().unwrap();
            set(activity, snapshots);
            storage
                .maintenance()
                .apply_changed_retention(before, now + 10 * DAY)
                .unwrap();
            let left: i64 = storage
                .connection
                .query_row(
                    "SELECT COUNT(*) FROM snapshot_slots WHERE result = 'success'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                (minutes_left(&storage), left),
                (minutes, images),
                "{kept:?} to {activity:?} {snapshots:?}"
            );
            // What the user asked for says nothing of whether the clock is right.
            assert_eq!(recorded_clock(&storage), Some(now));
        }
    }

    #[test]
    fn a_window_finds_its_states_through_an_index_when_it_goes() {
        let (_dir, storage) = fixtures::storage();
        fixtures::assert_reads_through(
            &storage,
            "DELETE FROM window_instances
             WHERE closed_utc_ms < ?1 AND NOT EXISTS (
                SELECT 1 FROM window_state_intervals
                WHERE window_instance_id = window_instances.instance_id)",
            &["window_instances_by_end", "window_states_by_instance"],
        );
    }
}
