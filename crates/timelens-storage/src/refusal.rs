//! Requests storage turns down, each for a named reason.
//!
//! Most reasons are about the request itself (an empty name, a folder that
//! isn't empty, a wrong backup password): the person can change it and try
//! again. Some report damage instead (failed integrity checks, a quarantined
//! dataset, a corrupt backup file): retrying the same request won't help, and
//! the way forward is recovery or another backup. Nothing branches on this
//! split today; check the variant before treating a refusal as retryable.
//!
//! Storage names the reason; the interface words it in the current language
//! through [`set_refusal_text`]. Without a translator (storage's own tests and
//! examples), a refusal reads as its variant, so the wording lives in one place.

use std::{fmt, path::PathBuf, sync::OnceLock};

/// Why storage turned down a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// Choose two different apps.
    DistinctApplicationsRequired,
    /// This category cannot take that name.
    CategoryNameUnavailable,
    /// No folder was given.
    FolderRequired,
    /// The category name is empty or too long.
    CategoryNameInvalid,
    /// Damaged data detected; writing has stopped. Open recovery, keep the original, then recover to a new folder.
    Quarantined,
    /// Another program is reading the database, so its log cannot be folded in; try again shortly.
    DatabaseInUse,
    /// The retention period or the space limit is outside the supported range.
    RetentionOutOfRange,
    /// The snapshot interval, retention period or space limit is outside the supported range.
    SnapshotPolicyOutOfRange,
    /// The collector did not pause, so nothing was cleared.
    CollectorDidNotPause,
    /// The data is cleared but still under the old data key; restart and clear again.
    KeyChangeFailed,
    /// The backup is restored, but the collector still goes by the rules from before; restart.
    RestoredRulesPending,
    /// An earlier change of the data key could not be finished, so nothing was cleared.
    KeyChangeUnsettled,
    /// Database integrity check failed.
    DatabaseIntegrityFailed,
    /// Database referential integrity check failed.
    DatabaseReferencesFailed,
    /// Invalid backup database version.
    BackupSchemaVersionInvalid,
    /// The backup has an unknown or modified database schema.
    BackupSchemaUnknown,
    /// The password can't be empty or longer than 1024 bytes.
    BackupPasswordInvalid,
    /// The file already exists; choose a new name.
    DestinationFileExists,
    /// The backup path is invalid.
    BackupPathInvalid,
    /// The ZIP has too many files.
    ArchiveTooManyFiles,
    /// The ZIP has duplicate, out-of-bounds or unknown paths.
    ArchiveUnexpectedPath,
    /// The ZIP size overflows.
    ArchiveSizeOverflow,
    /// The ZIP unpacks to more than the limit.
    ArchiveTooLarge,
    /// The backup has a password, and this is not it.
    BackupPasswordWrong,
    /// Invalid backup manifest, or the password is wrong.
    BackupManifestUnreadable,
    /// Incompatible backup format version.
    BackupFormatIncompatible,
    /// The manifest doesn't match the ZIP contents.
    BackupManifestMismatch,
    /// The database version doesn't match the backup manifest.
    BackupSchemaMismatch,
    /// Image count doesn't match the database.
    BackupImageCountMismatch,
    /// Snapshot pixels exceed the size limit.
    SnapshotPixelsTooLarge,
    /// Snapshot pixel verification failed.
    SnapshotPixelsCorrupt,
    /// Invalid image hash.
    ImageHashInvalid,
    /// Replacing a dataset that has data needs confirmation; you can export a safety backup first.
    ReplaceNeedsConfirmation,
    /// The restored snapshot containers are incomplete.
    RestoreCopyIncomplete,
    /// A backup file exceeds the size limit.
    BackupFileTooLarge,
    /// The database is larger than a backup can restore, so an export would be unrestorable.
    BackupDatabaseTooLarge,
    /// A backup file unpacks to more than the limit.
    BackupFileExpandsTooFar,
    /// The backup is missing a required file.
    BackupFileMissing,
    /// Backup file verification failed.
    BackupFileCorrupt,
    /// The recovery folder must be separate from the original data folder.
    RecoveryDirectoryOverlaps,
    /// Choose a new, empty recovery folder.
    RecoveryDirectoryNotEmpty,
    /// Invalid recovery folder.
    RecoveryDirectoryInvalid,
    /// Cannot read the original database schema.
    SourceSchemaUnreadable,
    /// Recovery references include an unknown table.
    RecoveryUnknownTable,
    /// Cannot locate the damaged reference records.
    RecoveryReferenceNotFound,
    /// Recovery references cannot be repaired.
    RecoveryReferenceUnrepairable,
    /// Invalid snapshot record.
    SnapshotRecordInvalid,
    /// Invalid snapshot hash.
    SnapshotHashInvalid,
    /// Snapshot pixels cannot be verified.
    SnapshotPixelsUnverifiable,
    /// Choose an absolute path on a local fixed disk.
    DestinationNotAbsolute,
    /// Target parent folder unavailable.
    DestinationParentUnavailable,
    /// The data location can't go through symbolic links, junctions or cloud placeholder folders.
    DestinationThroughLink,
    /// The data location must be a folder.
    DestinationNotDirectory,
    /// Network data folders are not supported.
    DestinationOnNetwork,
    /// Invalid disk root path.
    DestinationRootInvalid,
    /// The data folder must be on a local fixed disk.
    DestinationNotFixedDisk,
    /// The data folder can't be in a cloud-synced folder.
    DestinationInCloudFolder,
    /// The target is inside a registered cloud sync root.
    DestinationInCloudRoot,
    /// The data path cannot be normalized.
    DestinationUnresolvable,
    /// The old and new data folders can't be the same or contain each other.
    DestinationOverlaps,
    /// The target folder must be empty; V1 doesn't merge datasets.
    DestinationNotEmpty,
    /// Cannot create a folder here. Choose a location you can write to, or create an empty folder first and then move.
    DestinationNotWritable,
    /// Invalid dataset snapshot path.
    DatasetSnapshotPathInvalid,
    /// Switching to the moved dataset did not finish, so the original stays in
    /// use. The verified copy remains at `verified_copy`.
    SwitchIncomplete {
        verified_copy: PathBuf,
        cause: SwitchFailure,
    },
}

/// Why the data-location record could not be switched to the moved dataset,
/// in categories the interface can word in every language.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchFailure {
    /// Windows denied writing the record in the control directory.
    AccessDenied,
    /// Another program had the record open.
    InUse,
    /// The disk holding the control directory is full.
    DiskFull,
    /// The copy could not be opened in its new place.
    CopyUnusable,
    /// Anything else.
    Other,
}

impl SwitchFailure {
    /// The category of a failed write of the data-location record.
    pub fn of(error: &crate::StorageError) -> Self {
        // ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION, ERROR_DISK_FULL,
        // ERROR_HANDLE_DISK_FULL.
        const SHARING: i32 = 32;
        const LOCK: i32 = 33;
        const DISK_FULL: i32 = 112;
        const HANDLE_DISK_FULL: i32 = 39;
        let crate::StorageError::Io(error) = error else {
            return Self::Other;
        };
        match (error.kind(), error.raw_os_error()) {
            (std::io::ErrorKind::PermissionDenied, _) => Self::AccessDenied,
            (_, Some(SHARING | LOCK)) => Self::InUse,
            (std::io::ErrorKind::StorageFull, _) | (_, Some(DISK_FULL | HANDLE_DISK_FULL)) => {
                Self::DiskFull
            }
            _ => Self::Other,
        }
    }
}

static TRANSLATOR: OnceLock<fn(&Refusal) -> String> = OnceLock::new();

/// Words every refusal from now on with `translate`. Only the first call counts.
pub fn set_refusal_text(translate: fn(&Refusal) -> String) {
    let _ = TRANSLATOR.set(translate);
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match TRANSLATOR.get() {
            Some(translate) => f.write_str(&translate(self)),
            None => write!(f, "{self:?}"),
        }
    }
}
