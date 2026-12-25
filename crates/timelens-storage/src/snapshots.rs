use std::{fs, path::PathBuf};

use rusqlite::{OptionalExtension, params};

use super::{
    Refusal, Result, Snapshots, Storage, StorageError,
    crypto::sha256,
    database::{row_u64, to_sql_u64},
    snapshot_container::FileKey,
};

const SNAPSHOT_DIRECTORY: &str = "snapshots";
const VALID_INTERVALS: &[u32] = &[1, 3, 5, 10, 15, 30, 60];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SnapshotPolicy {
    pub enabled: bool,
    pub interval_minutes: u32,
    pub capture_all_displays: bool,
    pub cycle_started_utc_ms: i64,
    pub retention_days: Option<u32>,
    pub max_bytes: u64,
}

impl Default for SnapshotPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_minutes: 5,
            capture_all_displays: false,
            cycle_started_utc_ms: 0,
            retention_days: Some(7),
            max_bytes: 1024 * 1024 * 1024,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotDisplay {
    pub key: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub orientation_degrees: u16,
}

impl SnapshotDisplay {
    pub fn session() -> Self {
        Self {
            key: SESSION_DISPLAY.to_owned(),
            x: 0,
            y: 0,
            width: 0,
            height: 0,
            orientation_degrees: 0,
        }
    }
}

/// Stands for the display where an omission belongs to no one display.
pub(crate) const SESSION_DISPLAY: &str = "session";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SnapshotTrigger {
    Scheduled,
    Manual,
}

impl SnapshotTrigger {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Scheduled => "scheduled",
            Self::Manual => "manual",
        }
    }

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "scheduled" => Ok(Self::Scheduled),
            "manual" => Ok(Self::Manual),
            _ => Err(StorageError::Integrity(format!(
                "unknown snapshot trigger: {value}"
            ))),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SnapshotMissingReason {
    DesktopIdle,
    GlobalPause,
    Locked,
    Sleep,
    SecureDesktop,
    SessionDisconnected,
    RemoteSession,
    PrivacyExclusion,
    CaptureFailed,
    LowDisk,
    RetentionCleaned,
    UserDeleted,
    BackupOmitted,
    RecoveryCorruption,
}

impl SnapshotMissingReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DesktopIdle => "desktop_idle",
            Self::GlobalPause => "global_pause",
            Self::Locked => "locked",
            Self::Sleep => "sleep",
            Self::SecureDesktop => "secure_desktop",
            Self::SessionDisconnected => "session_disconnected",
            Self::RemoteSession => "remote_session",
            Self::PrivacyExclusion => "privacy_exclusion",
            Self::CaptureFailed => "capture_failed",
            Self::LowDisk => "low_disk",
            Self::RetentionCleaned => "retention_cleaned",
            Self::UserDeleted => "user_deleted",
            Self::BackupOmitted => "backup_omitted",
            Self::RecoveryCorruption => "recovery_corruption",
        }
    }

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "desktop_idle" => Ok(Self::DesktopIdle),
            "global_pause" => Ok(Self::GlobalPause),
            "locked" => Ok(Self::Locked),
            "sleep" => Ok(Self::Sleep),
            "secure_desktop" => Ok(Self::SecureDesktop),
            "session_disconnected" => Ok(Self::SessionDisconnected),
            "remote_session" => Ok(Self::RemoteSession),
            "privacy_exclusion" => Ok(Self::PrivacyExclusion),
            "capture_failed" => Ok(Self::CaptureFailed),
            "low_disk" => Ok(Self::LowDisk),
            "retention_cleaned" => Ok(Self::RetentionCleaned),
            "user_deleted" => Ok(Self::UserDeleted),
            "backup_omitted" => Ok(Self::BackupOmitted),
            "recovery_corruption" => Ok(Self::RecoveryCorruption),
            _ => Err(StorageError::Integrity(format!(
                "unknown snapshot missing reason: {value}"
            ))),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotStoreRequest {
    pub slot_started_utc_ms: i64,
    pub captured_at_utc_ms: i64,
    pub display: SnapshotDisplay,
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub trigger: SnapshotTrigger,
    pub webp: Vec<u8>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotSlot {
    pub id: i64,
    pub slot_started_utc_ms: i64,
    pub captured_at_utc_ms: Option<i64>,
    pub display: SnapshotDisplay,
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub trigger: SnapshotTrigger,
    pub success: bool,
    pub missing_reason: Option<SnapshotMissingReason>,
    pub plaintext_bytes: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotImage {
    pub slot: SnapshotSlot,
    pub webp: Vec<u8>,
}

/// The outcome of deleting several snapshot images at once.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SnapshotDeletion {
    pub deleted: u64,
    pub released_bytes: u64,
    /// The images are deleted; only scrubbing their old data waits for the next cleanup.
    pub cleanup_pending: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct SnapshotRetentionOutcome {
    pub snapshot_items: u64,
    pub released_bytes: u64,
}

impl Storage {
    pub(crate) fn remove_all_snapshot_files(&self) -> Result<()> {
        let directory = self.snapshot_directory();
        let Ok(entries) = fs::read_dir(&directory) else {
            return Ok(());
        };
        for entry in entries {
            let path = entry?.path();
            if path.is_file() {
                fs::remove_file(path)?;
            }
        }
        Ok(())
    }

    pub(crate) fn reconcile_snapshot_files(&self) -> Result<()> {
        self.reconcile_snapshot_containers(FileKey::Dataset(&self.key_path()))
    }

    /// Take in images a restore or a recovery wrote as single files encrypted with
    /// `file_key`, a key made for that one time.
    pub(crate) fn adopt_snapshot_files(&self, file_key: &[u8]) -> Result<()> {
        self.reconcile_snapshot_containers(FileKey::Once(file_key))
    }

    pub(crate) fn snapshot_directory(&self) -> PathBuf {
        self.data_directory.join(SNAPSHOT_DIRECTORY)
    }

    /// The slot already recorded, unless as slept through: an image taken for it
    /// now shows that the clock was ahead when that was recorded, and takes its
    /// place. Any other omission tells what happened then and stays.
    fn stored_slot_id(
        &self,
        slot_started_utc_ms: i64,
        display_key: &str,
        trigger: SnapshotTrigger,
    ) -> Result<Option<i64>> {
        self.connection
            .query_row(
                "SELECT slot_id FROM snapshot_slots
                 WHERE slot_started_utc_ms = ?1 AND display_key = ?2 AND trigger = ?3
                   AND NOT (result = 'missing' AND missing_reason = 'sleep')",
                params![slot_started_utc_ms, display_key, trigger.as_str()],
                |row| row.get(0),
            )
            .optional()
            .map_err(Into::into)
    }
}

fn validate_policy(policy: SnapshotPolicy) -> Result<()> {
    if !VALID_INTERVALS.contains(&policy.interval_minutes)
        || policy
            .retention_days
            .is_some_and(|days| days == 0 || days > 36_500)
        || policy.max_bytes < 1024 * 1024
        || policy.max_bytes > i64::MAX as u64
    {
        return Err(StorageError::Refused(Refusal::SnapshotPolicyOutOfRange));
    }
    Ok(())
}

fn validate_slot(
    slot_started_utc_ms: i64,
    display: &SnapshotDisplay,
    _trigger: SnapshotTrigger,
) -> Result<()> {
    if slot_started_utc_ms <= 0
        || display.key.is_empty()
        || display.key.len() > 128
        || !matches!(display.orientation_degrees, 0 | 90 | 180 | 270)
        || display.width > i32::MAX as u32
        || display.height > i32::MAX as u32
    {
        return Err(StorageError::InvalidRequest(
            "snapshot slot is outside supported bounds",
        ));
    }
    Ok(())
}

fn snapshot_slot_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SnapshotSlot> {
    let trigger = row.get::<_, String>(11)?;
    let result = row.get::<_, String>(12)?;
    let missing_reason = row.get::<_, Option<String>>(13)?;
    let parse_error = |message: String| {
        rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Text,
            Box::new(StorageError::Integrity(message)),
        )
    };
    Ok(SnapshotSlot {
        id: row.get(0)?,
        slot_started_utc_ms: row.get(1)?,
        captured_at_utc_ms: row.get(2)?,
        display: SnapshotDisplay {
            key: row.get(3)?,
            x: row.get(4)?,
            y: row.get(5)?,
            width: row.get(6)?,
            height: row.get(7)?,
            orientation_degrees: row.get(8)?,
        },
        pixel_width: row.get(9)?,
        pixel_height: row.get(10)?,
        trigger: SnapshotTrigger::from_str(&trigger)
            .map_err(|error| parse_error(error.to_string()))?,
        success: result == "success",
        missing_reason: missing_reason
            .map(|reason| {
                SnapshotMissingReason::from_str(&reason)
                    .map_err(|error| parse_error(error.to_string()))
            })
            .transpose()?,
        plaintext_bytes: row_u64(row, 14)?,
    })
}

fn is_webp(bytes: &[u8]) -> bool {
    bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP"
}

pub(crate) fn snapshot_pixel_hash(webp: &[u8], width: u32, height: u32) -> Result<[u8; 32]> {
    let pixels = image::load_from_memory_with_format(webp, image::ImageFormat::WebP)
        .map_err(|error| {
            StorageError::Integrity(format!("snapshot WebP decoding failed: {error}"))
        })?
        .to_rgba8();
    if pixels.dimensions() != (width, height) {
        return Err(StorageError::Integrity(
            "snapshot WebP dimensions do not match its metadata".to_owned(),
        ));
    }
    sha256(pixels.as_raw())
}

impl Snapshots<'_> {
    pub fn policy(&self) -> Result<SnapshotPolicy> {
        self.storage
            .connection
            .query_row(
                "SELECT enabled, interval_minutes, capture_all_displays,
                        cycle_started_utc_ms, retention_days, max_snapshot_bytes
                 FROM snapshot_policy WHERE singleton_id = 1",
                [],
                |row| {
                    Ok(SnapshotPolicy {
                        enabled: row.get::<_, i64>(0)? != 0,
                        interval_minutes: row.get::<_, u32>(1)?,
                        capture_all_displays: row.get::<_, i64>(2)? != 0,
                        cycle_started_utc_ms: row.get(3)?,
                        retention_days: row.get(4)?,
                        max_bytes: row_u64(row, 5)?,
                    })
                },
            )
            .map_err(Into::into)
    }

    pub fn set_policy(&self, mut policy: SnapshotPolicy, now_utc_ms: i64) -> Result<()> {
        validate_policy(policy)?;
        let current = self.policy()?;
        if policy.enabled != current.enabled
            || policy.interval_minutes != current.interval_minutes
            || policy.capture_all_displays != current.capture_all_displays
        {
            policy.cycle_started_utc_ms = now_utc_ms;
        } else {
            policy.cycle_started_utc_ms = current.cycle_started_utc_ms;
        }
        self.storage.connection.execute(
            "UPDATE snapshot_policy SET
                enabled = ?1,
                interval_minutes = ?2,
                capture_all_displays = ?3,
                cycle_started_utc_ms = ?4,
                retention_days = ?5,
                max_snapshot_bytes = ?6
             WHERE singleton_id = 1",
            params![
                i64::from(policy.enabled),
                policy.interval_minutes,
                i64::from(policy.capture_all_displays),
                policy.cycle_started_utc_ms,
                policy.retention_days,
                to_sql_u64(policy.max_bytes, "snapshot retention bytes")?,
            ],
        )?;
        Ok(())
    }

    pub fn exclusions(&self) -> Result<Vec<String>> {
        let mut statement = self.storage.connection.prepare(
            "SELECT application_identity FROM snapshot_exclusions
             ORDER BY application_identity",
        )?;
        statement
            .query_map([], |row| row.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn set_excluded(
        &self,
        application_identity: &str,
        excluded: bool,
        now_utc_ms: i64,
    ) -> Result<()> {
        if application_identity.is_empty() || application_identity.len() > 4096 {
            return Err(StorageError::InvalidRequest(
                "snapshot exclusion identity is outside supported bounds",
            ));
        }
        if excluded {
            self.storage.connection.execute(
                "INSERT INTO snapshot_exclusions (application_identity, added_utc_ms)
                 VALUES (?1, ?2)
                 ON CONFLICT(application_identity) DO NOTHING",
                params![application_identity, now_utc_ms],
            )?;
        } else {
            self.storage.connection.execute(
                "DELETE FROM snapshot_exclusions WHERE application_identity = ?1",
                params![application_identity],
            )?;
        }
        Ok(())
    }

    pub fn record_missing(
        &self,
        slot_started_utc_ms: i64,
        display: &SnapshotDisplay,
        trigger: SnapshotTrigger,
        reason: SnapshotMissingReason,
    ) -> Result<Option<i64>> {
        validate_slot(slot_started_utc_ms, display, trigger)?;
        let inserted = self.storage.connection.execute(
            "INSERT INTO snapshot_slots (
                slot_started_utc_ms, captured_at_utc_ms, display_key,
                display_x, display_y, display_width, display_height,
                orientation_degrees, pixel_width, pixel_height, blob_id,
                trigger, capture_method, result, missing_reason,
                timeline_started_utc_ms, timeline_ended_utc_ms
             ) VALUES (
                ?1, NULL, ?2, ?3, ?4, ?5, ?6, ?7, 0, 0, NULL,
                ?8, 'none', 'missing', ?9, ?1, ?10
             )
             ON CONFLICT(slot_started_utc_ms, display_key, trigger) DO NOTHING",
            params![
                slot_started_utc_ms,
                display.key,
                display.x,
                display.y,
                display.width,
                display.height,
                display.orientation_degrees,
                trigger.as_str(),
                reason.as_str(),
                slot_started_utc_ms.saturating_add(1),
            ],
        )?;
        Ok((inserted == 1).then(|| self.storage.connection.last_insert_rowid()))
    }

    /// Forgets scheduled omissions put down to sleep that start after `after`, up
    /// to and including `until`: the clock was ahead when they were recorded.
    pub fn forget_sleep_omissions(&self, after: i64, until: i64) -> Result<()> {
        self.storage.ensure_writable()?;
        self.storage.connection.execute(
            "DELETE FROM snapshot_slots
             WHERE slot_started_utc_ms > ?1 AND slot_started_utc_ms <= ?2
               AND trigger = 'scheduled' AND result = 'missing' AND missing_reason = 'sleep'",
            params![after, until],
        )?;
        Ok(())
    }

    /// Records an omission of every slot on every display, all of them or none.
    /// Returns how many were not recorded yet.
    pub fn record_missing_slots(
        &self,
        slots_started_utc_ms: &[i64],
        displays: &[SnapshotDisplay],
        trigger: SnapshotTrigger,
        reason: SnapshotMissingReason,
    ) -> Result<usize> {
        let transaction = self.storage.connection.unchecked_transaction()?;
        let mut recorded = 0;
        for slot in slots_started_utc_ms {
            for display in displays {
                if self
                    .record_missing(*slot, display, trigger, reason)?
                    .is_some()
                {
                    recorded += 1;
                }
            }
        }
        transaction.commit()?;
        Ok(recorded)
    }

    pub fn store(&self, request: &SnapshotStoreRequest) -> Result<i64> {
        validate_slot(
            request.slot_started_utc_ms,
            &request.display,
            request.trigger,
        )?;
        if request.captured_at_utc_ms < request.slot_started_utc_ms
            || request.pixel_width == 0
            || request.pixel_height == 0
            || request.webp.len() > u32::MAX as usize
            || !is_webp(&request.webp)
        {
            return Err(StorageError::InvalidRequest(
                "snapshot image request is invalid",
            ));
        }
        if let Some(existing) = self.storage.stored_slot_id(
            request.slot_started_utc_ms,
            &request.display.key,
            request.trigger,
        )? {
            return Ok(existing);
        }

        let content_sha256 =
            snapshot_pixel_hash(&request.webp, request.pixel_width, request.pixel_height)?;
        self.storage.append_snapshot(request, &content_sha256)
    }

    /// Snapshots saved and stretches without one in `start..end`.
    pub fn count_slots(&self, start: i64, end: i64) -> Result<(u64, u64)> {
        Ok(self.storage.connection.query_row(
            "SELECT COALESCE(SUM(result = 'success'), 0), COALESCE(SUM(result != 'success'), 0)
             FROM snapshot_slots WHERE slot_started_utc_ms >= ?1 AND slot_started_utc_ms < ?2",
            params![start, end],
            |row| Ok((row_u64(row, 0)?, row_u64(row, 1)?)),
        )?)
    }

    pub fn list_slots(
        &self,
        range_started_utc_ms: i64,
        range_ended_utc_ms: i64,
        limit: usize,
    ) -> Result<Vec<SnapshotSlot>> {
        if range_ended_utc_ms <= range_started_utc_ms || limit == 0 || limit > 10_000 {
            return Err(StorageError::InvalidRequest(
                "snapshot list range or limit is invalid",
            ));
        }
        let mut statement = self.storage.connection.prepare(
            "SELECT slots.slot_id, slots.slot_started_utc_ms, slots.captured_at_utc_ms,
                    slots.display_key, slots.display_x, slots.display_y,
                    slots.display_width, slots.display_height, slots.orientation_degrees,
                    slots.pixel_width, slots.pixel_height, slots.trigger,
                    slots.result, slots.missing_reason,
                    COALESCE(blobs.plaintext_bytes, 0)
             FROM snapshot_slots AS slots
             LEFT JOIN snapshot_blobs AS blobs ON blobs.blob_id = slots.blob_id
             WHERE slots.slot_started_utc_ms >= ?1
               AND slots.slot_started_utc_ms < ?2
             ORDER BY slots.slot_started_utc_ms DESC, slots.display_key
             LIMIT ?3",
        )?;
        statement
            .query_map(
                params![range_started_utc_ms, range_ended_utc_ms, limit as i64],
                snapshot_slot_from_row,
            )?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn load_image(&self, slot_id: i64) -> Result<SnapshotImage> {
        let (slot, blob_id, expected_hash, expected_bytes) = self.storage.connection.query_row(
            "SELECT slots.slot_id, slots.slot_started_utc_ms, slots.captured_at_utc_ms,
                    slots.display_key, slots.display_x, slots.display_y,
                    slots.display_width, slots.display_height, slots.orientation_degrees,
                    slots.pixel_width, slots.pixel_height, slots.trigger,
                    slots.result, slots.missing_reason, blobs.plaintext_bytes,
                    blobs.blob_id, blobs.content_sha256, blobs.plaintext_bytes
             FROM snapshot_slots AS slots
             JOIN snapshot_blobs AS blobs ON blobs.blob_id = slots.blob_id
             WHERE slots.slot_id = ?1 AND slots.result = 'success'",
            params![slot_id],
            |row| {
                Ok((
                    snapshot_slot_from_row(row)?,
                    row.get::<_, i64>(15)?,
                    row.get::<_, Vec<u8>>(16)?,
                    row_u64(row, 17)?,
                ))
            },
        )?;
        if expected_hash.len() != 32 {
            return Err(StorageError::Integrity(
                "snapshot hash has an invalid length".to_owned(),
            ));
        }
        let mut hash = [0_u8; 32];
        hash.copy_from_slice(&expected_hash);
        let webp = self.storage.read_snapshot_payload(blob_id, Some(slot_id))?;
        if webp.len() as u64 != expected_bytes
            || snapshot_pixel_hash(&webp, slot.pixel_width, slot.pixel_height)? != hash
        {
            return Err(StorageError::Integrity(
                "snapshot image failed integrity verification".to_owned(),
            ));
        }
        Ok(SnapshotImage { slot, webp })
    }

    pub fn delete_many(&self, slot_ids: &[i64]) -> Result<SnapshotDeletion> {
        self.storage
            .delete_snapshots_from_containers(slot_ids, SnapshotMissingReason::UserDeleted)
    }

    pub fn delete(&self, slot_id: i64) -> Result<bool> {
        self.storage
            .delete_snapshot_from_container(slot_id, SnapshotMissingReason::UserDeleted)
            .map(|outcome| outcome.is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::ImageEncoder;

    fn test_webp(width: u32, height: u32, marker: u8) -> Vec<u8> {
        let pixels = (0..width * height)
            .flat_map(|index| {
                let value = marker.wrapping_add(index as u8);
                [value, value.wrapping_mul(3), value.wrapping_mul(7), 255]
            })
            .collect::<Vec<_>>();
        let mut webp = Vec::new();
        image::codecs::webp::WebPEncoder::new_lossless(&mut webp)
            .write_image(&pixels, width, height, image::ExtendedColorType::Rgba8)
            .unwrap();
        webp
    }

    fn noisy_webp(width: u32, height: u32) -> Vec<u8> {
        let mut state = 0x7a31_9d2b_u32;
        let pixels = (0..width * height)
            .flat_map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                [state as u8, (state >> 8) as u8, (state >> 16) as u8, 255]
            })
            .collect::<Vec<_>>();
        let mut webp = Vec::new();
        image::codecs::webp::WebPEncoder::new_lossless(&mut webp)
            .write_image(&pixels, width, height, image::ExtendedColorType::Rgba8)
            .unwrap();
        webp
    }

    fn display() -> SnapshotDisplay {
        SnapshotDisplay {
            key: r"\\.\DISPLAY1".to_owned(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            orientation_degrees: 0,
        }
    }

    #[test]
    fn snapshot_defaults_match_the_five_minute_active_display_contract() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        let policy = storage.snapshots().policy().unwrap();
        assert_eq!(policy, SnapshotPolicy::default());
        assert!(policy.enabled);
        assert_eq!(policy.interval_minutes, 5);
        assert!(!policy.capture_all_displays);
        assert_eq!(policy.retention_days, Some(7));
        assert_eq!(policy.max_bytes, 1024 * 1024 * 1024);
    }

    #[test]
    fn an_image_takes_the_place_of_an_omission_but_of_no_image() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        let snapshots = storage.snapshots();
        let slot = 1_700_000_100_000;
        let request = |marker| SnapshotStoreRequest {
            slot_started_utc_ms: slot,
            captured_at_utc_ms: slot + 10,
            display: display(),
            pixel_width: 32,
            pixel_height: 24,
            trigger: SnapshotTrigger::Scheduled,
            webp: test_webp(32, 24, marker),
        };
        // Recorded while the clock was ahead, before the slot's time came.
        snapshots
            .record_missing_slots(
                &[slot, slot + 60_000],
                &[display()],
                SnapshotTrigger::Scheduled,
                SnapshotMissingReason::Sleep,
            )
            .unwrap();
        let stored = snapshots.store(&request(1)).unwrap();
        let slots = snapshots.list_slots(slot, slot + 120_000, 10).unwrap();
        assert_eq!(slots.len(), 2);
        assert_eq!(slots.iter().filter(|slot| slot.success).count(), 1);
        let image = snapshots.load_image(stored).unwrap();
        assert_eq!(snapshots.store(&request(2)).unwrap(), stored);
        assert_eq!(snapshots.load_image(stored).unwrap().webp, image.webp);
        assert_eq!(snapshots.count_slots(slot, slot + 120_000).unwrap(), (1, 1));
    }

    #[test]
    fn an_image_replaces_only_what_was_put_down_to_sleep() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        let snapshots = storage.snapshots();
        let slot = 1_700_000_100_000;
        let minute = 60_000;
        let store = |slot| {
            snapshots
                .store(&SnapshotStoreRequest {
                    slot_started_utc_ms: slot,
                    captured_at_utc_ms: slot + 10,
                    display: display(),
                    pixel_width: 32,
                    pixel_height: 24,
                    trigger: SnapshotTrigger::Scheduled,
                    webp: test_webp(32, 24, 1),
                })
                .unwrap()
        };
        let record = |slot, display: &SnapshotDisplay, reason| {
            snapshots
                .record_missing(slot, display, SnapshotTrigger::Scheduled, reason)
                .unwrap()
                .unwrap()
        };
        let count = |slot| snapshots.count_slots(slot, slot + 1).unwrap();

        // Recorded for no one display, as is usual, and for another one.
        let other = SnapshotDisplay {
            key: r"\\.\DISPLAY2".to_owned(),
            ..display()
        };
        let session = SnapshotDisplay::session();
        record(slot, &session, SnapshotMissingReason::Sleep);
        record(slot, &other, SnapshotMissingReason::Sleep);
        store(slot);
        assert_eq!(count(slot), (1, 1));

        // Any other reason stays, for the display and for none.
        for (step, reason) in [
            SnapshotMissingReason::PrivacyExclusion,
            SnapshotMissingReason::BackupOmitted,
            SnapshotMissingReason::RecoveryCorruption,
            SnapshotMissingReason::CaptureFailed,
        ]
        .into_iter()
        .enumerate()
        {
            let slot = slot + (step as i64 + 1) * minute;
            let there = record(slot, &display(), reason);
            assert_eq!(store(slot), there);
            assert_eq!(count(slot), (0, 1), "{reason:?}");
            let slot = slot + 10 * minute;
            record(slot, &session, reason);
            store(slot);
            assert_eq!(count(slot), (1, 1), "{reason:?}");
        }
    }

    #[test]
    fn missing_slots_are_recorded_once_each_and_all_or_none() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        let snapshots = storage.snapshots();
        let first = 1_700_000_100_000;
        let record = |slots: &[i64]| {
            snapshots.record_missing_slots(
                slots,
                &[display()],
                SnapshotTrigger::Scheduled,
                SnapshotMissingReason::Sleep,
            )
        };
        let listed = || {
            snapshots
                .list_slots(first - 1, first + 1_000_000, 100)
                .unwrap()
                .len()
        };
        assert_eq!(record(&[first, first + 300_000]).unwrap(), 2);
        assert_eq!(record(&[first + 300_000, first + 600_000]).unwrap(), 1);
        assert_eq!(listed(), 3);
        // One that is no slot takes the others back with it.
        assert!(record(&[first + 900_000, -1]).is_err());
        assert_eq!(listed(), 3);
    }

    #[test]
    fn snapshot_images_are_encrypted_deduplicated_previewed_and_deleted() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        let webp = test_webp(32, 24, 19);
        let first = storage
            .snapshots()
            .store(&SnapshotStoreRequest {
                slot_started_utc_ms: 1_700_000_000_000,
                captured_at_utc_ms: 1_700_000_000_010,
                display: display(),
                pixel_width: 32,
                pixel_height: 24,
                trigger: SnapshotTrigger::Manual,
                webp: webp.clone(),
            })
            .unwrap();
        let second = storage
            .snapshots()
            .store(&SnapshotStoreRequest {
                slot_started_utc_ms: 1_700_000_001_000,
                captured_at_utc_ms: 1_700_000_001_010,
                display: display(),
                pixel_width: 32,
                pixel_height: 24,
                trigger: SnapshotTrigger::Manual,
                webp: webp.clone(),
            })
            .unwrap();
        let blob_count: i64 = storage
            .connection
            .query_row("SELECT COUNT(*) FROM snapshot_blobs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(blob_count, 1);
        let encrypted_path = storage
            .connection
            .query_row("SELECT file_name FROM snapshot_containers", [], |row| {
                row.get::<_, String>(0)
            })
            .map(|name| storage.snapshot_directory().join(name))
            .unwrap();
        let encrypted = fs::read(&encrypted_path).unwrap();
        assert!(!is_webp(&encrypted));
        assert!(!contains_bytes(&encrypted, &webp));
        assert_eq!(storage.snapshots().load_image(first).unwrap().webp, webp);
        assert!(storage.snapshots().delete(first).unwrap());
        assert!(encrypted_path.exists());
        assert!(storage.snapshots().delete(second).unwrap());
        assert!(!encrypted_path.exists());
    }

    #[test]
    fn snapshot_retention_marks_slots_and_keeps_settings_and_exclusions() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        storage
            .snapshots()
            .set_excluded("path:c:\\private.exe", true, 1_700_000_000_000)
            .unwrap();
        let mut policy = storage.snapshots().policy().unwrap();
        policy.enabled = true;
        policy.retention_days = Some(1);
        storage
            .snapshots()
            .set_policy(policy, 1_700_000_000_000)
            .unwrap();
        storage
            .snapshots()
            .store(&SnapshotStoreRequest {
                slot_started_utc_ms: 1_700_000_000_000,
                captured_at_utc_ms: 1_700_000_000_010,
                display: display(),
                pixel_width: 10,
                pixel_height: 10,
                trigger: SnapshotTrigger::Scheduled,
                webp: test_webp(10, 10, 7),
            })
            .unwrap();
        let outcome = storage
            .apply_snapshot_day_retention(1_700_172_800_000, 1_700_172_800_000)
            .unwrap();
        assert_eq!(outcome.snapshot_items, 1);
        assert_eq!(
            storage.snapshots().exclusions().unwrap(),
            vec!["path:c:\\private.exe"]
        );
        assert!(storage.snapshots().policy().unwrap().enabled);
        let slots = storage
            .snapshots()
            .list_slots(1_699_999_000_000, 1_700_001_000_000, 10)
            .unwrap();
        assert_eq!(
            slots[0].missing_reason,
            Some(SnapshotMissingReason::RetentionCleaned)
        );
    }

    #[test]
    fn snapshot_byte_cap_cleans_the_oldest_live_blob_automatically() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        let mut policy = storage.snapshots().policy().unwrap();
        policy.retention_days = None;
        policy.max_bytes = 1024 * 1024;
        storage
            .snapshots()
            .set_policy(policy, 1_700_000_000_000)
            .unwrap();
        storage
            .snapshots()
            .store(&SnapshotStoreRequest {
                slot_started_utc_ms: 1_700_000_000_000,
                captured_at_utc_ms: 1_700_000_000_010,
                display: display(),
                pixel_width: 1024,
                pixel_height: 768,
                trigger: SnapshotTrigger::Scheduled,
                webp: noisy_webp(1024, 768),
            })
            .unwrap();
        assert!(storage.snapshot_live_bytes().unwrap() > policy.max_bytes);

        // Capacity cleanup never removes the current local day.
        let now = 1_700_000_000_020 + 2 * 86_400_000;
        let outcome = storage.apply_snapshot_day_retention(now, now).unwrap();
        assert_eq!(outcome.snapshot_items, 1);
        assert!(storage.snapshot_live_bytes().unwrap() <= policy.max_bytes);
        let slots = storage
            .snapshots()
            .list_slots(1_699_999_000_000, 1_700_001_000_000, 10)
            .unwrap();
        assert_eq!(
            slots[0].missing_reason,
            Some(SnapshotMissingReason::RetentionCleaned)
        );
    }

    #[test]
    fn snapshot_file_reconciliation_recovers_staged_deletes_and_marks_missing_blobs() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        let slot_id = storage
            .snapshots()
            .store(&SnapshotStoreRequest {
                slot_started_utc_ms: 1_700_000_000_000,
                captured_at_utc_ms: 1_700_000_000_010,
                display: display(),
                pixel_width: 8,
                pixel_height: 8,
                trigger: SnapshotTrigger::Manual,
                webp: test_webp(8, 8, 31),
            })
            .unwrap();
        let file_name = storage
            .connection
            .query_row("SELECT file_name FROM snapshot_containers", [], |row| {
                row.get::<_, String>(0)
            })
            .unwrap();
        let original = storage.snapshot_directory().join(&file_name);
        let staged = storage
            .snapshot_directory()
            .join(format!("{file_name}.deleting"));
        fs::rename(&original, &staged).unwrap();
        fs::write(
            storage
                .snapshot_directory()
                .join("00000000000000000000000000000000.tlsnap"),
            b"orphan",
        )
        .unwrap();
        drop(storage);

        let recovered = Storage::open(directory.path()).unwrap();
        assert!(original.exists());
        assert!(!staged.exists());
        assert!(
            recovered
                .snapshots()
                .load_image(slot_id)
                .unwrap()
                .slot
                .success
        );
        assert!(
            !recovered
                .snapshot_directory()
                .join("00000000000000000000000000000000.tlsnap")
                .exists()
        );
        fs::remove_file(&original).unwrap();
        drop(recovered);

        let repaired = Storage::open(directory.path()).unwrap();
        let slots = repaired
            .snapshots()
            .list_slots(1_699_999_000_000, 1_700_001_000_000, 10)
            .unwrap();
        assert_eq!(slots.len(), 1);
        assert_eq!(
            slots[0].missing_reason,
            Some(SnapshotMissingReason::CaptureFailed)
        );
        assert_eq!(
            repaired
                .connection
                .query_row("SELECT COUNT(*) FROM snapshot_blobs", [], |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap(),
            0
        );
    }

    fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
        haystack
            .windows(needle.len())
            .any(|window| window == needle)
    }
}
