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
//! through [`set_refusal_text`]. Without a translator, a refusal reads in English.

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
        cause: String,
    },
}

static TRANSLATOR: OnceLock<fn(&Refusal) -> String> = OnceLock::new();

/// Words every refusal from now on with `translate`. Only the first call counts.
pub fn set_refusal_text(translate: fn(&Refusal) -> String) {
    let _ = TRANSLATOR.set(translate);
}

impl Refusal {
    /// The refusal in English, as it reads without a translator.
    pub fn english(&self) -> String {
        let text = match self {
            Self::DistinctApplicationsRequired => "Choose two different apps",
            Self::CategoryNameUnavailable => "This category cannot take that name",
            Self::FolderRequired => "Enter a folder",
            Self::CategoryNameInvalid => "The category name is empty or too long",
            Self::Quarantined => {
                "Damaged data detected; writing has stopped. Open recovery, keep the original, then recover to a new folder."
            }
            Self::DatabaseIntegrityFailed => "Database integrity check failed",
            Self::DatabaseReferencesFailed => "Database referential integrity check failed",
            Self::BackupSchemaVersionInvalid => "Invalid backup database version",
            Self::BackupSchemaUnknown => "The backup has an unknown or modified database schema",
            Self::BackupPasswordInvalid => "The password can't be empty or longer than 1024 bytes",
            Self::DestinationFileExists => "The file already exists; choose a new name",
            Self::BackupPathInvalid => "The backup path is invalid",
            Self::ArchiveTooManyFiles => "The ZIP has too many files",
            Self::ArchiveUnexpectedPath => "The ZIP has duplicate, out-of-bounds or unknown paths",
            Self::ArchiveSizeOverflow => "The ZIP size overflows",
            Self::ArchiveTooLarge => "The ZIP unpacks to more than the limit",
            Self::BackupManifestUnreadable => "Invalid backup manifest, or the password is wrong",
            Self::BackupFormatIncompatible => "Incompatible backup format version",
            Self::BackupManifestMismatch => "The manifest doesn't match the ZIP contents",
            Self::BackupSchemaMismatch => "The database version doesn't match the backup manifest",
            Self::BackupImageCountMismatch => "Image count doesn't match the database",
            Self::SnapshotPixelsTooLarge => "Snapshot pixels exceed the size limit",
            Self::SnapshotPixelsCorrupt => "Snapshot pixel verification failed",
            Self::ImageHashInvalid => "Invalid image hash",
            Self::ReplaceNeedsConfirmation => {
                "Replacing a dataset that has data needs confirmation; you can export a safety backup first"
            }
            Self::RestoreCopyIncomplete => "The restored snapshot containers are incomplete",
            Self::BackupFileTooLarge => "A backup file exceeds the size limit",
            Self::BackupFileExpandsTooFar => "A backup file unpacks to more than the limit",
            Self::BackupFileMissing => "The backup is missing a required file",
            Self::BackupFileCorrupt => "Backup file verification failed",
            Self::RecoveryDirectoryOverlaps => {
                "The recovery folder must be separate from the original data folder"
            }
            Self::RecoveryDirectoryNotEmpty => "Choose a new, empty recovery folder",
            Self::RecoveryDirectoryInvalid => "Invalid recovery folder",
            Self::SourceSchemaUnreadable => "Cannot read the original database schema",
            Self::RecoveryUnknownTable => "Recovery references include an unknown table",
            Self::RecoveryReferenceNotFound => "Cannot locate the damaged reference records",
            Self::RecoveryReferenceUnrepairable => "Recovery references cannot be repaired",
            Self::SnapshotRecordInvalid => "Invalid snapshot record",
            Self::SnapshotHashInvalid => "Invalid snapshot hash",
            Self::SnapshotPixelsUnverifiable => "Snapshot pixels cannot be verified",
            Self::DestinationNotAbsolute => "Choose an absolute path on a local fixed disk",
            Self::DestinationParentUnavailable => "Target parent folder unavailable",
            Self::DestinationThroughLink => {
                "The data location can't go through symbolic links, junctions or cloud placeholder folders"
            }
            Self::DestinationNotDirectory => "The data location must be a folder",
            Self::DestinationOnNetwork => "Network data folders are not supported",
            Self::DestinationRootInvalid => "Invalid disk root path",
            Self::DestinationNotFixedDisk => "The data folder must be on a local fixed disk",
            Self::DestinationInCloudFolder => "The data folder can't be in a cloud-synced folder",
            Self::DestinationInCloudRoot => "The target is inside a registered cloud sync root",
            Self::DestinationUnresolvable => "The data path cannot be normalized",
            Self::DestinationOverlaps => {
                "The old and new data folders can't be the same or contain each other"
            }
            Self::DestinationNotEmpty => {
                "The target folder must be empty; V1 doesn't merge datasets"
            }
            Self::DestinationNotWritable => {
                "Cannot create a folder here. Choose a location you can write to, or create an empty folder first and then move"
            }
            Self::DatasetSnapshotPathInvalid => "Invalid dataset snapshot path",
            Self::SwitchIncomplete {
                verified_copy,
                cause,
            } => {
                return format!(
                    "Switch incomplete; the original data stays in use. The verified copy is at {}. {cause}",
                    verified_copy.display()
                );
            }
        };
        text.to_owned()
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match TRANSLATOR.get() {
            Some(translate) => f.write_str(&translate(self)),
            None => f.write_str(&self.english()),
        }
    }
}
