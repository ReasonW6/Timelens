#![cfg(windows)]

mod categories;
mod collection;
mod coverage;
mod crypto;
mod database;
mod faults;
#[cfg(test)]
mod fixtures;
mod ingest;
mod keys;
mod maintenance;
mod migrations;
mod portable;
mod recovery;
mod refusal;
mod relocation;
mod retention_clock;
mod snapshot_container;
mod snapshots;
mod staging;
mod timeline;
mod timeline_cache;
mod timeline_series;
mod timeline_totals;
mod views;
pub use categories::{
    ApplicationCategory, CATEGORY_COLORS, CATEGORY_NAME_LIMIT, Category, CategoryChoice,
    FocusSpans, normalize_folder,
};
pub use portable::{BackupInfo, BackupOptions, ExportFormat, PreparedRestore};
pub use recovery::RecoveryReport;
pub use refusal::{Refusal, SwitchFailure, set_refusal_text};
pub use relocation::RelocationStep;
pub use timeline::{
    ApplicationIconSource, TimelineApplication, TimelineGap, TimelineSegment, TimelineSnapshot,
    TimelineWindow,
};
pub use timeline_series::TimelineSeries;
pub use views::{
    Applications, Backup, Categories, Collection, Ingest, Input, Maintenance, Snapshots, Timeline,
};

pub use coverage::CoverageGap;
pub use database::Quarantine;
pub use ingest::WindowBatchOutcome;
pub use maintenance::{ClearReport, RetainedDays, RetentionPolicy, RetentionReport};
pub use snapshots::{
    SnapshotDeletion, SnapshotDisplay, SnapshotImage, SnapshotMissingReason, SnapshotPolicy,
    SnapshotSlot, SnapshotStoreRequest, SnapshotTrigger,
};

use std::{
    ffi::OsStr,
    fs, io,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use database::{DATABASE_FILE, GuardedConnection, cipher_version, open_encrypted, schema_version};
use keys::{KEY_FILE, key_file_in_use, load_key, load_or_create_key, settled_key_file};
use migrations::{
    BACKUP_FILE, LATEST_SCHEMA_VERSION, MIGRATIONS, inspect_database, migrate_database,
    recover_interrupted_migration,
};
use rusqlite::params;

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
    #[error(
        "database schema {found} is older than {expected}; open it in Timelens to upgrade it first"
    )]
    SchemaTooOld { found: i64, expected: i64 },
    /// What is stored is damaged or contradicts itself. Never for a request that
    /// was wrong or came at a bad moment.
    #[error("database integrity check failed: {0}")]
    Integrity(String),
    /// A caller asked for something storage does not do: a mistake in the program,
    /// not in the data. What a person can get wrong is a [`Refusal`].
    #[error("invalid storage request: {0}")]
    InvalidRequest(&'static str),
    /// The dataset cannot be used just now; the same call can work later.
    #[error("the dataset is unavailable: {0}")]
    Unavailable(&'static str),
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
    /// How the clock behaved since the app started, for routine cleanups.
    clock_watch: std::cell::Cell<retention_clock::Watch>,
    connection: GuardedConnection,
    data_directory: PathBuf,
    control_directory: PathBuf,
    /// The file that holds the data key: the pending one while a finished change of
    /// the key could not put it in its place yet.
    key_file: std::cell::RefCell<PathBuf>,
    database_path: PathBuf,
    cipher_version: String,
}

impl Storage {
    pub fn open(data_directory: impl AsRef<Path>) -> Result<Self> {
        let data_directory = data_directory.as_ref();
        fs::create_dir_all(data_directory)?;
        let database_path = data_directory.join(DATABASE_FILE);
        let backup_path = data_directory.join(BACKUP_FILE);
        // First of all: until this is done, the key may not be the database's.
        let key_path = settled_key_file(&data_directory.join(KEY_FILE), &database_path)?;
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
            clock_watch: Default::default(),
            connection: connection.into(),
            data_directory: data_directory.to_owned(),
            control_directory: data_directory.to_owned(),
            key_file: key_path.into(),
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

    /// Open a dataset only to look at it: nothing in it is created, migrated, settled
    /// or cleaned up, and writing fails. Only SQLite's own `-shm` and an empty `-wal`
    /// may appear beside the database. It must already have this version's schema.
    pub fn open_read_only(data_directory: impl AsRef<Path>) -> Result<Self> {
        let data_directory = data_directory.as_ref();
        let database_path = data_directory.join(DATABASE_FILE);
        let key_path = key_file_in_use(&data_directory.join(KEY_FILE), &database_path)?;
        let key = load_key(&key_path)?;
        let connection = open_encrypted(&database_path, &key, true)?;
        connection.execute_batch("PRAGMA query_only = ON;")?;
        let found = schema_version(&connection)?;
        if found > LATEST_SCHEMA_VERSION {
            return Err(StorageError::SchemaTooNew {
                found,
                supported: LATEST_SCHEMA_VERSION,
            });
        }
        if found < LATEST_SCHEMA_VERSION {
            return Err(StorageError::SchemaTooOld {
                found,
                expected: LATEST_SCHEMA_VERSION,
            });
        }
        Ok(Self {
            timeline_cache: Default::default(),
            snapshot_files_settled: Default::default(),
            clock_watch: Default::default(),
            cipher_version: cipher_version(&connection)?,
            connection: connection.into(),
            data_directory: data_directory.to_owned(),
            control_directory: data_directory.to_owned(),
            key_file: key_path.into(),
            database_path,
        })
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

    /// The file that holds the key the database is encrypted with.
    pub(crate) fn key_path(&self) -> PathBuf {
        self.key_file.borrow().clone()
    }

    pub fn record_component_health(
        &self,
        component: &str,
        protocol_version: u32,
        peer_process_id: Option<u32>,
    ) -> Result<()> {
        if !matches!(component, "core" | "collector") {
            return Err(StorageError::InvalidRequest(
                "runtime health component is outside the fixed allowlist",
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
    use super::*;
    use crate::{
        faults::{fail_after, failed},
        fixtures::contains_bytes,
        keys::PENDING_KEY_FILE,
    };
    use std::os::windows::fs::OpenOptionsExt;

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

    /// Every file of a dataset and its content, but for SQLite's shared index.
    fn contents(directory: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut files = Vec::new();
        for entry in fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                files.extend(contents(&path));
            } else if !path.to_string_lossy().ends_with("-shm") {
                let bytes = fs::read(&path).unwrap();
                if !(bytes.is_empty() && path.to_string_lossy().ends_with("-wal")) {
                    files.push((path, bytes));
                }
            }
        }
        files.sort();
        files
    }

    #[test]
    fn looking_at_a_dataset_changes_nothing_in_it() {
        let (directory, storage) = crate::fixtures::storage();
        let expected = storage.timeline().between(1000, 6000).unwrap();
        storage.maintenance().checkpoint().unwrap();
        drop(storage);
        // The next `open` would write the first two again and clear away the third.
        fs::remove_file(directory.path().join(timelens_ipc::privacy::POLICY_FILE)).unwrap();
        fs::create_dir_all(directory.path().join("snapshots")).unwrap();
        fs::write(
            directory
                .path()
                .join("snapshots/0123456789abcdef0123456789abcdef.tlsday"),
            b"not referred to",
        )
        .unwrap();
        let before = contents(directory.path());
        let looked = Storage::open_read_only(directory.path()).unwrap();
        assert_eq!(
            looked.timeline().between(1000, 6000).unwrap().applications,
            expected.applications
        );
        assert_eq!(looked.schema_version().unwrap(), LATEST_SCHEMA_VERSION);
        assert!(looked.record_component_health("core", 1, None).is_err());
        drop(looked);
        assert_eq!(contents(directory.path()), before);
    }

    #[test]
    fn looking_reads_what_is_only_in_the_log_and_leaves_it_there() {
        let (directory, storage) = crate::fixtures::storage();
        let expected = storage.timeline().between(1000, 6000).unwrap();
        // The files as they are while the log is not folded in yet.
        let copy = tempfile::tempdir().unwrap();
        for (path, bytes) in contents(directory.path()) {
            let name = path.strip_prefix(directory.path()).unwrap();
            fs::create_dir_all(copy.path().join(name).parent().unwrap()).unwrap();
            fs::write(copy.path().join(name), bytes).unwrap();
        }
        let before = contents(copy.path());
        assert!(before.iter().any(|(path, bytes)| {
            path.to_string_lossy().ends_with("-wal") && !bytes.is_empty()
        }));
        let looked = Storage::open_read_only(copy.path()).unwrap();
        assert_eq!(
            looked.timeline().between(1000, 6000).unwrap().applications,
            expected.applications
        );
        drop(looked);
        assert_eq!(contents(copy.path()), before);
    }

    #[test]
    fn a_key_file_that_cannot_be_replaced_does_not_keep_the_dataset_from_opening() {
        let (directory, storage) = crate::fixtures::storage();
        // The change of the key is done but for the last step, putting its file in place.
        fail_after("replace_file", 1);
        storage.maintenance().clear_all().unwrap();
        assert!(failed());
        drop(storage);
        // Another program holds the old key file, start after start.
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(directory.path().join(KEY_FILE))
            .unwrap();
        let request = crate::snapshot_container::tests::request(1_700_000_000_000, 10);
        for _ in 0..2 {
            assert!(
                Storage::pending_upgrade(directory.path())
                    .unwrap()
                    .is_none()
            );
            let storage = Storage::open(directory.path()).unwrap();
            assert!(directory.path().join(PENDING_KEY_FILE).exists());
            storage.record_component_health("core", 1, None).unwrap();
            storage.snapshots().store(&request).unwrap();
        }
        drop(held);
        let storage = Storage::open(directory.path()).unwrap();
        assert!(!directory.path().join(PENDING_KEY_FILE).exists());
        // What was stored meanwhile is under the key that is the dataset's now.
        let slot = storage
            .connection
            .query_row("SELECT MIN(slot_id) FROM snapshot_slots", [], |row| {
                row.get(0)
            })
            .unwrap();
        storage.snapshots().load_image(slot).unwrap();
    }

    #[test]
    fn looking_creates_no_dataset_and_upgrades_none() {
        let directory = tempfile::tempdir().unwrap();
        assert!(Storage::open_read_only(directory.path()).is_err());
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);

        let storage = Storage::open(directory.path()).unwrap();
        storage
            .connection
            .pragma_update(None, "user_version", LATEST_SCHEMA_VERSION - 1)
            .unwrap();
        drop(storage);
        assert!(matches!(
            Storage::open_read_only(directory.path()),
            Err(StorageError::SchemaTooOld { .. })
        ));
    }
}
