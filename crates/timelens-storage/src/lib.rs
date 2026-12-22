#![cfg(windows)]

mod categories;
mod collection;
mod coverage;
mod crypto;
mod database;
mod ingest;
mod keys;
mod migrations;
mod portable;
mod recovery;
mod refusal;
mod relocation;
mod snapshot_container;
mod snapshots;
mod timeline;
mod timeline_cache;
mod timeline_series;
mod views;
pub use categories::{
    ApplicationCategory, CATEGORY_COLORS, CATEGORY_NAME_LIMIT, Category, CategoryChoice,
    FocusSpans, normalize_folder,
};
pub use portable::{
    BackupInfo, BackupOptions, ExportFormat, PreparedRestore, RESTORE_STAGE_PREFIX,
};
pub use recovery::RecoveryReport;
pub use refusal::{Refusal, SwitchFailure, set_refusal_text};
pub use relocation::RelocationStep;
pub use timeline_series::TimelineSeries;
pub use views::{
    Applications, Backup, Categories, Collection, Ingest, Input, Maintenance, Snapshots, Timeline,
};

pub use coverage::CoverageGap;
pub use ingest::WindowBatchOutcome;
pub use snapshots::{
    SnapshotDeletion, SnapshotDisplay, SnapshotImage, SnapshotMissingReason, SnapshotPolicy,
    SnapshotSlot, SnapshotStoreRequest, SnapshotTrigger,
};

use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use database::{
    DATABASE_FILE, GuardedConnection, check_integrity, cipher_version, database_files_bytes,
    full_check, nonnegative_u64, open_encrypted, rekey, row_u64, schema_version, shm_path,
    to_sql_u64, wal_path,
};
use keys::{KEY_FILE, load_key, load_or_create_key, random_key, replace_key_file};
use migrations::{
    BACKUP_FILE, LATEST_SCHEMA_VERSION, MIGRATIONS, inspect_database, migrate_database,
    recover_interrupted_migration,
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use timelens_ipc::{
    COLLECTOR_QUARANTINE_SUFFIX, COLLECTOR_RESET_PAUSED_FILE, COLLECTOR_RESET_REQUEST_FILE,
    COLLECTOR_SPOOL_FILE, COLLECTOR_SPOOL_KEY_FILE, COLLECTOR_TRAY_STATE_FILE, CollectorEvent,
    EventBatch, collector_event,
};
use windows_sys::Win32::Storage::FileSystem::{
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};

#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    #[error("portable archive error: {0}")]
    Archive(#[from] zip::result::ZipError),
    #[error("storage I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("encrypted SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("Windows data protection failed with status {0}")]
    DataProtection(i32),
    #[error("the protected data-key file is invalid")]
    InvalidKeyFile,
    #[error("SQLCipher is unavailable in this build")]
    CipherUnavailable,
    #[error("database schema {found} is newer than supported schema {supported}")]
    SchemaTooNew { found: i64, supported: i64 },
    #[error("database integrity check failed: {0}")]
    Integrity(String),
    #[error("migration failed and the encrypted database was restored: {0}")]
    MigrationRolledBack(String),
    #[error("collector event batch is invalid: {0}")]
    InvalidBatch(String),
    /// A request storage turned down for a named reason; the interface words it.
    /// Not every reason is retryable: see [`Refusal`].
    #[error("{0}")]
    Refused(Refusal),
    /// The deletion is committed; a later cleanup pass removes its old encrypted data.
    #[error("snapshot deleted, but removing its old encrypted data is postponed: {0}")]
    SnapshotCleanupPending(String),
}

pub type Result<T> = std::result::Result<T, StorageError>;

impl StorageError {
    /// True when an ingest failure is deterministic for this batch and the stored
    /// state, so resending the same batch can never succeed.
    pub fn contradicts_durable_state(&self) -> bool {
        match self {
            Self::InvalidBatch(_) => true,
            Self::Sqlite(error) => {
                error.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation)
            }
            _ => false,
        }
    }
}

pub struct Storage {
    timeline_cache: std::cell::RefCell<timeline_cache::TimelineCache>,
    /// No image key or file is left over from a deletion; retention skips cleanup.
    snapshot_files_settled: std::cell::Cell<bool>,
    connection: GuardedConnection,
    data_directory: PathBuf,
    control_directory: PathBuf,
    key_path: PathBuf,
    database_path: PathBuf,
    cipher_version: String,
}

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

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ClearReport {
    pub deleted_rows: u64,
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

impl Storage {
    pub fn open(data_directory: impl AsRef<Path>) -> Result<Self> {
        let data_directory = data_directory.as_ref();
        fs::create_dir_all(data_directory)?;
        let key_path = data_directory.join(KEY_FILE);
        let database_path = data_directory.join(DATABASE_FILE);
        let backup_path = data_directory.join(BACKUP_FILE);
        if database_path.exists() && !key_path.exists() {
            return Err(StorageError::InvalidKeyFile);
        }
        let key = load_or_create_key(&key_path)?;

        recover_interrupted_migration(&database_path, &backup_path, &key)?;
        // Detect damaged existing data before opening a writable connection.
        if database_path.metadata().is_ok_and(|m| m.len() > 0) {
            inspect_database(&database_path, &key)?;
        }
        let connection = migrate_database(&database_path, &backup_path, &key, MIGRATIONS)?;
        let cipher_version = cipher_version(&connection)?;

        let storage = Self {
            timeline_cache: Default::default(),
            snapshot_files_settled: Default::default(),
            connection: connection.into(),
            data_directory: data_directory.to_owned(),
            control_directory: data_directory.to_owned(),
            key_path,
            database_path,
            cipher_version,
        };
        // A damaged image container must not take the whole dataset offline. Its
        // originals stay untouched; reads of that day fail and the next open retries.
        if let Err(error) = storage.reconcile_snapshot_files() {
            eprintln!("snapshot storage reconciliation failed; originals retained: {error}");
        }
        storage.collection().sync_policy()?;
        Ok(storage)
    }

    pub fn schema_version(&self) -> Result<i64> {
        schema_version(&self.connection)
    }

    pub fn cipher_version(&self) -> &str {
        &self.cipher_version
    }

    pub fn database_path(&self) -> &Path {
        &self.database_path
    }

    pub fn record_component_health(
        &self,
        component: &str,
        protocol_version: u32,
        peer_process_id: Option<u32>,
    ) -> Result<()> {
        if !matches!(component, "core" | "collector") {
            return Err(StorageError::Integrity(
                "runtime health component is outside the fixed allowlist".to_owned(),
            ));
        }
        let before = self.connection.total_changes();
        self.connection.execute(
            "INSERT INTO runtime_health (
                component, last_healthy_utc_ms, protocol_version, peer_process_id
             ) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(component) DO UPDATE SET
                last_healthy_utc_ms = excluded.last_healthy_utc_ms,
                protocol_version = excluded.protocol_version,
                peer_process_id = excluded.peer_process_id",
            params![
                component,
                unix_time_ms(),
                i64::from(protocol_version),
                peer_process_id.map(i64::from)
            ],
        )?;
        self.timeline_cache
            .borrow_mut()
            .unchanged_write(before, self.connection.total_changes());
        Ok(())
    }

    /// Windows' own surfaces recorded before they were left out. Their history
    /// stays but is not shown, as they are not applications.
    fn system_component_identities(&self) -> Result<std::collections::BTreeSet<String>> {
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
        if let Err(error) = self.compact() {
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
    fn live_database_bytes(&self) -> Result<u64> {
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
            return Err(StorageError::Integrity(
                "cleanup reason is outside the fixed allowlist".to_owned(),
            ));
        }
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        let activity_started = transaction.query_row(
            "SELECT MIN(value) FROM (
                SELECT ended_utc_ms AS value FROM window_state_intervals
                 WHERE ended_utc_ms IS NOT NULL AND ended_utc_ms < ?1
                UNION ALL
                SELECT closed_utc_ms FROM window_instances
                 WHERE closed_utc_ms IS NOT NULL AND closed_utc_ms < ?1
                UNION ALL
                SELECT ended_utc_ms FROM tray_background_intervals
                 WHERE ended_utc_ms IS NOT NULL AND ended_utc_ms < ?1
                UNION ALL
                SELECT started_utc_ms FROM system_intervals WHERE ended_utc_ms < ?1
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
             WHERE ended_utc_ms IS NOT NULL AND ended_utc_ms < ?1",
            params![cutoff_utc_ms],
        )? as u64;
        activity_items += transaction.execute(
            "DELETE FROM window_instances
             WHERE closed_utc_ms IS NOT NULL AND closed_utc_ms < ?1
               AND NOT EXISTS (
                   SELECT 1 FROM window_state_intervals
                   WHERE window_instance_id = window_instances.instance_id
               )",
            params![cutoff_utc_ms],
        )? as u64;
        activity_items += transaction.execute(
            "DELETE FROM tray_background_intervals
             WHERE ended_utc_ms IS NOT NULL AND ended_utc_ms < ?1",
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
struct WorkingApplication {
    open_intervals: Vec<(i64, i64)>,
    displayed_intervals: Vec<(i64, i64)>,
    focused_intervals: Vec<(i64, i64)>,
    windows: BTreeMap<i64, WorkingWindow>,
    segments: Vec<TimelineSegment>,
    keyboard_count: u64,
    left_click_count: u64,
    middle_click_count: u64,
    right_click_count: u64,
}

#[derive(Default)]
struct WorkingWindow {
    opened_utc_ms: i64,
    ended_utc_ms: i64,
    displayed_intervals: Vec<(i64, i64)>,
    focused_intervals: Vec<(i64, i64)>,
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

fn clipped_interval(started: i64, ended: i64, range_start: i64, range_end: i64) -> (i64, i64) {
    (started.max(range_start), ended.min(range_end))
}

fn duration_ms(started: i64, ended: i64) -> u64 {
    ended
        .checked_sub(started)
        .and_then(|duration| u64::try_from(duration).ok())
        .unwrap_or_default()
}

fn union_duration_ms(intervals: &[(i64, i64)]) -> u64 {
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

fn oldest_detail_timestamp(connection: &Connection) -> Result<Option<i64>> {
    connection
        .query_row(
            "SELECT MIN(value) FROM (
                SELECT ended_utc_ms AS value FROM window_state_intervals
                 WHERE ended_utc_ms IS NOT NULL
                UNION ALL
                SELECT closed_utc_ms FROM window_instances
                 WHERE closed_utc_ms IS NOT NULL
                UNION ALL
                SELECT ended_utc_ms FROM tray_background_intervals
                 WHERE ended_utc_ms IS NOT NULL
                UNION ALL
                SELECT minute_started_utc_ms FROM input_minute_buckets
                UNION ALL
                SELECT ended_utc_ms FROM system_intervals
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

fn copy_and_sync(source: &Path, destination: &Path) -> Result<()> {
    let mut source = File::open(source)?;
    let mut destination = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(destination)?;
    io::copy(&mut source, &mut destination)?;
    destination.sync_all()?;
    Ok(())
}

/// Where a copy is written before it replaces `destination`.
fn partial_path(destination: &Path) -> PathBuf {
    let mut name = destination.as_os_str().to_owned();
    name.push(".partial");
    PathBuf::from(name)
}

/// Copy `source` over `destination` so that `destination` is either untouched or
/// the whole, synced copy: the copy goes to a side file that replaces it only
/// once complete. A copy cut short leaves only the side file, which is removed.
fn copy_atomically(source: &Path, destination: &Path) -> Result<()> {
    let partial = partial_path(destination);
    let copied = copy_and_sync(source, &partial).and_then(|()| replace_file(&partial, destination));
    if copied.is_err() {
        let _ = fs::remove_file(&partial);
    }
    copied
}

/// Move `from` over `to`, flushed to disk before returning.
fn replace_file(from: &Path, to: &Path) -> Result<()> {
    let source = wide(from);
    let destination = wide(to);
    // SAFETY: Both paths are NUL-terminated wide strings that live until the call returns.
    if unsafe {
        MoveFileExW(
            source.as_ptr(),
            destination.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    } == 0
    {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

fn remove_file_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Remove collector state the collector moved aside after finding it unreadable.
fn remove_quarantined_collector_state(directory: &Path) -> Result<()> {
    for name in [
        COLLECTOR_SPOOL_FILE,
        COLLECTOR_SPOOL_KEY_FILE,
        COLLECTOR_TRAY_STATE_FILE,
    ] {
        remove_file_if_present(&directory.join(format!("{name}{COLLECTOR_QUARANTINE_SUFFIX}")))?;
    }
    Ok(())
}

fn unix_time_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
    value
        .as_ref()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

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
            return Err(StorageError::Integrity(
                "retention policy is outside supported bounds".to_owned(),
            ));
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
    pub fn apply_retention(&self, now_utc_ms: i64) -> Result<RetentionReport> {
        self.retention(now_utc_ms, false)
    }

    /// Apply the retention policies and, when anything was removed, repack the
    /// database to return the freed space, as when the user runs a cleanup.
    pub fn apply_retention_and_compact(&self, now_utc_ms: i64) -> Result<RetentionReport> {
        self.retention(now_utc_ms, true)
    }

    fn retention(&self, now_utc_ms: i64, repack: bool) -> Result<RetentionReport> {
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
            .map(|days| now_utc_ms.saturating_sub(i64::from(days) * 86_400_000));
        // Every timeline record removed below ends before the latest cutoff used.
        let mut pruned_before = activity_cutoff;
        let snapshots = self.storage.apply_snapshot_day_retention(now_utc_ms)?;
        outcome.report.snapshot_items = snapshots.snapshot_items;
        outcome.report.released_bytes = snapshots.released_bytes;
        if let Some(cutoff) = activity_cutoff {
            outcome.merge(self.storage.cleanup_before(cutoff, "retention_time")?);
        }
        // What the collector had on its way when history was deleted arrives
        // within moments; a day later nothing more will.
        self.storage.connection.execute(
            "DELETE FROM deleted_application_stretches WHERE ended_utc_ms < ?1",
            params![now_utc_ms.saturating_sub(86_400_000)],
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
            let cutoff = oldest.saturating_add(86_400_000).min(now_utc_ms);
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
        let old_key = load_key(&self.storage.key_path)?;
        let new_key = random_key()?;
        let transaction =
            Transaction::new_unchecked(&self.storage.connection, TransactionBehavior::Exclusive)?;
        let tables = [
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
        let mut deleted_rows = 0_u64;
        for table in tables {
            deleted_rows += transaction.execute(&format!("DELETE FROM {table}"), [])? as u64;
        }
        transaction.commit()?;
        self.storage
            .connection
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE); VACUUM;")?;

        rekey(&self.storage.connection, &new_key)?;
        if let Err(error) = replace_key_file(&self.storage.key_path, &new_key) {
            let _ = rekey(&self.storage.connection, &old_key);
            return Err(error);
        }
        self.storage.remove_all_snapshot_files()?;
        check_integrity(&self.storage.connection)?;
        Ok(ClearReport { deleted_rows })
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
                .map_err(|_| StorageError::Integrity(
                    "collector did not acknowledge pause; original data and offline buffer were preserved".into()))?;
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
        if paused_path.exists() {
            return Err(StorageError::Integrity(
                "collector did not resume after clear all".to_owned(),
            ));
        }
        clear_result
    }

    pub fn checkpoint(&self) -> Result<()> {
        self.storage
            .connection
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        Ok(())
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
}

#[cfg(test)]
mod tests {
    use super::fixtures::{contains_bytes, event_batch, window_event};
    use super::*;
    use timelens_ipc::{
        IdentitySource, InputMinute, PhysicalKeyCount, TrayTransition, TrayTransitionKind,
        WindowTransitionKind,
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
    fn creates_reopens_and_encrypts_the_database() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        assert_eq!(storage.schema_version().unwrap(), LATEST_SCHEMA_VERSION);
        assert!(!storage.cipher_version().is_empty());
        storage.record_component_health("core", 1, None).unwrap();
        storage
            .connection
            .execute(
                "INSERT OR REPLACE INTO runtime_health (
                    component, last_healthy_utc_ms, protocol_version, peer_process_id
                 ) VALUES ('collector', 4242424242, 1, 123)",
                [],
            )
            .unwrap();
        storage.maintenance().checkpoint().unwrap();
        let database_path = storage.database_path().to_owned();
        drop(storage);

        let bytes = fs::read(&database_path).unwrap();
        assert!(!bytes.starts_with(b"SQLite format 3"));
        assert!(!contains_bytes(&bytes, b"collector"));
        assert!(!contains_bytes(&bytes, b"4242424242"));

        let reopened = Storage::open(directory.path()).unwrap();
        let count: i64 = reopened
            .connection
            .query_row("SELECT COUNT(*) FROM runtime_health", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 2);
    }

    #[test]
    fn copies_replace_their_destination_only_when_complete() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source");
        let destination = directory.path().join("destination");
        fs::write(&destination, b"old").unwrap();
        assert!(copy_atomically(&directory.path().join("missing"), &destination).is_err());
        assert_eq!(fs::read(&destination).unwrap(), b"old");
        assert!(!partial_path(&destination).exists());
        fs::write(&source, b"new").unwrap();
        copy_atomically(&source, &destination).unwrap();
        assert_eq!(fs::read(&destination).unwrap(), b"new");
        assert!(!partial_path(&destination).exists());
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
        assert!(!request_path.exists());
        assert!(!paused_path.exists());
        assert_ne!(fs::read(key_path).unwrap(), old_protected_key);
    }

    #[test]
    fn coordinated_clear_removes_offline_collector_artifacts() {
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
}

#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;
    use timelens_ipc::{IdentitySource, WindowObservation, WindowTransition, WindowTransitionKind};
    /// A dataset holding one editor window open from 1000 to 6000.
    pub(crate) fn storage() -> (tempfile::TempDir, Storage) {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open(dir.path()).unwrap();
        let event = |time, kind| CollectorEvent {
            observed_at_utc_ms: time,
            monotonic_ms: time as u64,
            body: Some(collector_event::Body::WindowTransition(WindowTransition {
                kind: kind as i32,
                window: Some(WindowObservation {
                    window_id: 1,
                    process_id: 2,
                    process_started_at_100ns: 3,
                    application_identity: "path:c:\\private\\editor.exe".into(),
                    identity_source: IdentitySource::ExecutablePath as i32,
                    executable_path: Some("C:\\private\\editor.exe".into()),
                    app_user_model_id: None,
                    package_identity: None,
                    displayed: true,
                    focused: true,
                    on_current_virtual_desktop: Some(true),
                    virtual_desktop_id: None,
                }),
            })),
        };
        storage
            .ingest()
            .event_batch(&EventBatch {
                collector_run_id: vec![1; 16],
                first_sequence: 1,
                events: vec![
                    event(1000, WindowTransitionKind::Opened),
                    event(6000, WindowTransitionKind::Closed),
                ],
            })
            .unwrap();
        (dir, storage)
    }

    pub(crate) fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
        haystack
            .windows(needle.len())
            .any(|window| window == needle)
    }

    pub(crate) fn window_event(
        kind: WindowTransitionKind,
        observed_at_utc_ms: i64,
        monotonic_ms: u64,
        displayed: bool,
        focused: bool,
    ) -> CollectorEvent {
        CollectorEvent {
            observed_at_utc_ms,
            monotonic_ms,
            body: Some(collector_event::Body::WindowTransition(WindowTransition {
                kind: kind as i32,
                window: Some(WindowObservation {
                    window_id: 100,
                    process_id: 200,
                    process_started_at_100ns: 300,
                    application_identity: "path:c:\\apps\\private-marker.exe".to_owned(),
                    identity_source: IdentitySource::ExecutablePath as i32,
                    executable_path: Some(r"C:\Apps\private-marker.exe".to_owned()),
                    app_user_model_id: None,
                    package_identity: None,
                    displayed,
                    focused,
                    on_current_virtual_desktop: Some(true),
                    virtual_desktop_id: Some("desktop-one".to_owned()),
                }),
            })),
        }
    }

    pub(crate) fn event_batch(
        run_byte: u8,
        first_sequence: u64,
        events: Vec<CollectorEvent>,
    ) -> EventBatch {
        EventBatch {
            collector_run_id: vec![run_byte; 16],
            first_sequence,
            events,
        }
    }
}
