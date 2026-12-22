#![cfg(windows)]

mod categories;
mod collection;
mod coverage;
mod crypto;
mod database;
mod ingest;
mod keys;
mod maintenance;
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
pub use maintenance::{ClearReport, RetentionPolicy, RetentionReport};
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
    time::{SystemTime, UNIX_EPOCH},
};

use database::{
    DATABASE_FILE, GuardedConnection, check_integrity, cipher_version, database_files_bytes,
    full_check, nonnegative_u64, open_encrypted, rekey, row_u64, schema_version, shm_path,
    to_sql_u64, wal_path,
};
use keys::{KEY_FILE, load_key, load_or_create_key, random_key, replace_key_file};
use maintenance::remove_quarantined_collector_state;
use migrations::{
    BACKUP_FILE, LATEST_SCHEMA_VERSION, MIGRATIONS, inspect_database, migrate_database,
    recover_interrupted_migration,
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use timelens_ipc::{
    COLLECTOR_RESET_PAUSED_FILE, COLLECTOR_RESET_REQUEST_FILE, COLLECTOR_SPOOL_FILE,
    COLLECTOR_SPOOL_KEY_FILE, COLLECTOR_TRAY_STATE_FILE, CollectorEvent, EventBatch,
    collector_event,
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

#[cfg(test)]
mod tests {
    use super::fixtures::{contains_bytes, event_batch, window_event};
    use super::*;
    use timelens_ipc::{IdentitySource, TrayTransition, TrayTransitionKind, WindowTransitionKind};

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
