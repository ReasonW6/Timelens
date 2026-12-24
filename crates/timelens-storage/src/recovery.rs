//! Repair operates on an encrypted working copy and only publishes a new directory.
//! Original database, WAL, keys and images are never rewritten or deleted here.
use std::{collections::BTreeSet, fs, path::Path};

use rusqlite::{TransactionBehavior, params, params_from_iter, types::Value};

use super::{
    Refusal, Result, Storage, StorageError, crypto,
    database::{
        DATABASE_FILE, check_integrity, checkpoint, cipher_version, open_encrypted, schema_version,
    },
    keys::{
        KEY_FILE, PENDING_KEY_FILE, load_key, load_or_create_key, random_key, settled_key_file,
    },
    migrations::{
        BACKUP_FILE, LATEST_SCHEMA_VERSION, MIGRATIONS, migrate_database,
        recover_interrupted_migration,
    },
    portable::{quoted, sanitize, table_names},
    relocation,
    snapshot_container::{self, FileKey},
    snapshots::snapshot_pixel_hash,
    staging::{
        RECOVERED_STAGE_PREFIX, RECOVERY_READ_PREFIX, StageDir, copy_and_sync, write_new_file,
    },
    unix_time_ms,
};

#[derive(Debug, Default)]
pub struct RecoveryReport {
    pub copied_rows: u64,
    pub discarded_rows: u64,
    pub unreadable_tables: u64,
    pub unavailable_images: u64,
    /// How long to keep history could not be read, so all of it is kept until the
    /// user chooses again.
    pub retention_unknown: bool,
}

/// Tables the migrations fill with rows the user may delete later. A
/// recovery copies the original's rows over a freshly migrated database, so
/// without clearing these first a deleted row would come back.
const SEEDED_TABLES: &[&str] = &["application_categories"];

/// Settings the migrations fill with defaults. When the original's cannot be
/// read, those would have the first cleanup delete the history just recovered.
const RETENTION_TABLES: &[&str] = &["retention_policy", "snapshot_policy"];

impl Storage {
    /// Keep everything where the tables in `unread` should have said for how long:
    /// no limit in days, and room for as much again as there is now.
    fn keep_recovered_history(&self, unread: &BTreeSet<&str>, now_utc_ms: i64) -> Result<()> {
        if unread.contains("retention_policy") {
            let mut policy = self.maintenance().retention_policy()?;
            policy.days = None;
            policy.max_bytes = policy
                .max_bytes
                .max(self.live_database_bytes()?.saturating_mul(2));
            self.maintenance().set_retention_policy(policy)?;
        }
        if unread.contains("snapshot_policy") {
            let mut policy = self.snapshots().policy()?;
            policy.retention_days = None;
            policy.max_bytes = policy
                .max_bytes
                .max(self.snapshot_live_bytes()?.saturating_mul(2));
            self.snapshots().set_policy(policy, now_utc_ms)?;
        }
        Ok(())
    }

    /// The schema version a dataset has and the one it would be upgraded to,
    /// when the upgrade needs the user's consent first.
    pub fn pending_upgrade(directory: &Path) -> Result<Option<(i64, i64)>> {
        let database = directory.join(DATABASE_FILE);
        let backup = directory.join(BACKUP_FILE);
        if !database.exists() && !backup.exists() {
            return Ok(None);
        }
        let key = load_key(&settled_key_file(&directory.join(KEY_FILE), &database)?)?;
        // A previous interrupted upgrade must roll back before deciding whether
        // another schema upgrade needs consent in the recovery window.
        recover_interrupted_migration(&database, &backup, &key)?;
        // `open` checks the whole file; this needs only its version, unless the
        // file is about to be offered for an upgrade.
        let connection = open_encrypted(&database, &key, true)?;
        let current = schema_version(&connection)?;
        if current > LATEST_SCHEMA_VERSION {
            return Err(StorageError::SchemaTooNew {
                found: current,
                supported: LATEST_SCHEMA_VERSION,
            });
        }
        if !(9..12).contains(&current) {
            return Ok(None);
        }
        check_integrity(&connection)?;
        Ok(Some((current, LATEST_SCHEMA_VERSION)))
    }

    pub fn recover_to_new_directory(
        source: &Path,
        destination: &Path,
    ) -> Result<(Self, RecoveryReport)> {
        let source = relocation::validate_fixed_directory(source)?;
        let destination = relocation::validate_fixed_directory(destination)?;
        if source == destination
            || destination.starts_with(&source)
            || source.starts_with(&destination)
        {
            return Err(StorageError::Refused(Refusal::RecoveryDirectoryOverlaps));
        }
        if destination.exists() && fs::read_dir(&destination)?.next().is_some() {
            return Err(StorageError::Refused(Refusal::RecoveryDirectoryNotEmpty));
        }
        let parent = destination
            .parent()
            .ok_or_else(|| StorageError::Refused(Refusal::RecoveryDirectoryInvalid))?;
        fs::create_dir_all(parent)?;
        let working = StageDir::new(parent, RECOVERY_READ_PREFIX)?;
        for name in [
            DATABASE_FILE,
            KEY_FILE,
            PENDING_KEY_FILE,
            "timelens.sqlite3-wal",
        ] {
            let original = source.join(name);
            if original.exists() {
                copy_and_sync(&original, &working.path().join(name), &mut |_| {})?;
            }
        }
        // The original keeps its key files as they are; only this copy settles. When
        // damage keeps that from being decided, the current key is the one to try.
        let original_key_path = working.path().join(KEY_FILE);
        let original_key_path =
            settled_key_file(&original_key_path, &working.path().join(DATABASE_FILE))
                .unwrap_or(original_key_path);
        let original_key = load_key(&original_key_path)?;
        let original = open_encrypted(&working.path().join(DATABASE_FILE), &original_key, false)?;
        original.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON;")?;
        let version = schema_version(&original)?;
        if version < 1 {
            return Err(StorageError::Refused(Refusal::SourceSchemaUnreadable));
        }
        if version > LATEST_SCHEMA_VERSION {
            return Err(StorageError::SchemaTooNew {
                found: version,
                supported: LATEST_SCHEMA_VERSION,
            });
        }
        let stage = StageDir::new(parent, RECOVERED_STAGE_PREFIX)?;
        let key_path = stage.path().join(KEY_FILE);
        let key = load_or_create_key(&key_path)?;
        let database = stage.path().join(DATABASE_FILE);
        let migrations = MIGRATIONS
            .iter()
            .take_while(|m| m.version <= version)
            .count();
        let mut recovered = migrate_database(
            &database,
            &stage.path().join(BACKUP_FILE),
            &key,
            &MIGRATIONS[..migrations],
        )?;
        recovered.execute_batch("PRAGMA foreign_keys=OFF;")?;
        let mut report = RecoveryReport::default();
        let mut unread_retention = BTreeSet::new();
        {
            let tx = recovered.transaction_with_behavior(TransactionBehavior::Exclusive)?;
            let tables = table_names(&tx)?;
            unread_retention.extend(
                RETENTION_TABLES
                    .iter()
                    .copied()
                    .filter(|table| tables.iter().any(|name| name == table)),
            );
            for name in &tables {
                // Column names and tables come exclusively from our known schema.
                // No SQL stored in a damaged or foreign database is executed.
                let columns = tx
                    .prepare(&format!("PRAGMA table_info({})", quoted(name)))?
                    .query_map([], |r| r.get::<_, String>(1))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let select = format!(
                    "SELECT {} FROM {}",
                    columns
                        .iter()
                        .map(|c| quoted(c))
                        .collect::<Vec<_>>()
                        .join(","),
                    quoted(name)
                );
                let mut source_rows = match original.prepare(&select) {
                    Ok(s) => s,
                    Err(_) => {
                        report.unreadable_tables += 1;
                        continue;
                    }
                };
                let mut rows = match source_rows.query([]) {
                    Ok(r) => r,
                    Err(_) => {
                        report.unreadable_tables += 1;
                        continue;
                    }
                };
                let insert = format!(
                    "INSERT OR REPLACE INTO {} ({}) VALUES({})",
                    quoted(name),
                    columns
                        .iter()
                        .map(|c| quoted(c))
                        .collect::<Vec<_>>()
                        .join(","),
                    vec!["?"; columns.len()].join(",")
                );
                let mut insert = tx.prepare(&insert)?;
                // Rows the migrations seed, such as the preset categories, are
                // the original's to keep or to have deleted: once its table
                // reads, the seeded rows give way to what it holds.
                let mut seeded = SEEDED_TABLES.contains(&name.as_str());
                loop {
                    let next = rows.next();
                    if seeded && next.is_ok() {
                        tx.execute(&format!("DELETE FROM {}", quoted(name)), [])?;
                        seeded = false;
                    }
                    let row = match next {
                        Ok(Some(row)) => row,
                        Ok(None) => break,
                        Err(_) => {
                            report.unreadable_tables += 1;
                            break;
                        }
                    };
                    let values = (0..columns.len())
                        .map(|i| row.get::<_, Value>(i))
                        .collect::<rusqlite::Result<Vec<_>>>();
                    match values.and_then(|v| insert.execute(params_from_iter(v))) {
                        Ok(n) => {
                            report.copied_rows += n as u64;
                            if n > 0 {
                                unread_retention.remove(name.as_str());
                            }
                        }
                        Err(_) => report.discarded_rows += 1,
                    }
                }
            }
            // A recovered child row without its parent is not a valid fact. Remove
            // only such rows, iterating through cascades without inventing parents.
            for _ in 0..=tables.len() {
                let broken = tx
                    .prepare("PRAGMA foreign_key_check")?
                    .query_map([], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                if broken.is_empty() {
                    break;
                }
                let mut removed = 0;
                for (table, row) in broken {
                    if !tables.contains(&table) {
                        return Err(StorageError::Refused(Refusal::RecoveryUnknownTable));
                    }
                    let row = row
                        .ok_or_else(|| StorageError::Refused(Refusal::RecoveryReferenceNotFound))?;
                    removed += tx.execute(
                        &format!("DELETE FROM {} WHERE rowid=?", quoted(&table)),
                        [row],
                    )?;
                }
                report.discarded_rows += removed as u64;
                if removed == 0 {
                    return Err(StorageError::Refused(
                        Refusal::RecoveryReferenceUnrepairable,
                    ));
                }
            }
            tx.commit()?;
        }
        recovered.execute_batch("PRAGMA foreign_keys=ON;")?;
        checkpoint(&recovered)?;
        drop(recovered);
        let connection =
            migrate_database(&database, &stage.path().join(BACKUP_FILE), &key, MIGRATIONS)?;
        let repaired = Self {
            timeline_cache: Default::default(),
            snapshot_files_settled: Default::default(),
            retention_step: Default::default(),
            cipher_version: cipher_version(&connection)?,
            connection: connection.into(),
            data_directory: stage.path().into(),
            control_directory: stage.path().into(),
            key_file: key_path.into(),
            database_path: database,
        };
        fs::create_dir_all(stage.path().join("snapshots"))?;
        let image_key = random_key()?;
        let blobs = repaired.connection.prepare("SELECT blob_id,file_name,content_sha256,plaintext_bytes,pixel_width,pixel_height FROM snapshot_blobs")?
            .query_map([],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,String>(1)?,r.get::<_,Vec<u8>>(2)?,r.get::<_,i64>(3)? as u64,r.get::<_,u32>(4)?,r.get::<_,u32>(5)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (id, name, hash, size, width, height) in blobs {
            let restore_image: Result<()> = (|| {
                if !relocation::owned_snapshot_name(&name)
                    || size > 4 * 1024 * 1024
                    || u64::from(width) * u64::from(height) > 33_554_432
                {
                    return Err(StorageError::Refused(Refusal::SnapshotRecordInvalid));
                }
                let directory = relocation::validate_fixed_directory(&source.join("snapshots"))?;
                let hash: [u8; 32] = hash
                    .try_into()
                    .map_err(|_| StorageError::Refused(Refusal::SnapshotHashInvalid))?;
                // Each day keeps its own copy of a shared image, and any authenticated
                // copy restores it. The blob-wide read stays as the final attempt.
                let days = repaired.connection.prepare("SELECT MIN(s.slot_id) FROM snapshot_slots s JOIN snapshot_slot_days d USING(slot_id) WHERE s.blob_id=? GROUP BY d.local_day ORDER BY d.local_day")?
                    .query_map([id], |r| r.get::<_, i64>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let mut plain = Err(StorageError::Refused(Refusal::SnapshotRecordInvalid));
                for slot in days.into_iter().map(Some).chain([None]) {
                    plain = snapshot_container::read_payload(
                        &repaired.connection,
                        &directory,
                        FileKey::Dataset(&original_key_path),
                        id,
                        slot,
                    );
                    if plain.is_ok() {
                        break;
                    }
                }
                // A stopped format upgrade may still keep the image in its old file.
                if plain.is_err() {
                    plain = snapshot_container::read_legacy_payload(
                        &repaired.connection,
                        &directory,
                        FileKey::Dataset(&original_key_path),
                        id,
                    )
                    .or(plain);
                }
                let plain = plain?;
                if plain.len() as u64 != size || snapshot_pixel_hash(&plain, width, height)? != hash
                {
                    return Err(StorageError::Refused(Refusal::SnapshotPixelsUnverifiable));
                }
                let name = crypto::random_snapshot_file_name()?;
                let bytes = crypto::encrypt_snapshot(&image_key, &plain, &hash)?;
                write_new_file(&stage.path().join("snapshots").join(&name), &bytes)?;
                repaired.connection.execute(
                    "UPDATE snapshot_blobs SET file_name=?,encrypted_bytes=? WHERE blob_id=?",
                    params![name, bytes.len() as i64, id],
                )?;
                Ok(())
            })();
            if restore_image.is_err() {
                repaired.connection.execute("UPDATE snapshot_slots SET blob_id=NULL,result='missing',missing_reason='recovery_corruption' WHERE blob_id=?",[id])?;
                repaired
                    .connection
                    .execute("DELETE FROM snapshot_blobs WHERE blob_id=?", [id])?;
                report.unavailable_images += 1;
            }
        }
        repaired.connection.execute_batch("DELETE FROM snapshot_container_records; DELETE FROM snapshot_containers; DELETE FROM snapshot_slot_days WHERE slot_id IN(SELECT slot_id FROM snapshot_slots WHERE result<>'success');")?;
        repaired.adopt_snapshot_files(&image_key)?;
        repaired.verify_snapshot_containers()?;
        sanitize(&repaired.connection, "main", true)?;
        let now = unix_time_ms();
        let earliest: Option<i64> = repaired.connection.query_row(
            "SELECT MIN(first_observed_utc_ms) FROM collector_runs",
            [],
            |r| r.get(0),
        )?;
        for category in ["activity", "input"] {
            repaired.connection.execute("INSERT INTO data_availability(data_class,status,started_utc_ms,ended_utc_ms,reason,item_count) VALUES(?,'monitoring_gap',?,?,'recovery_corruption',?)",params![category,earliest.unwrap_or(now).min(now),now,report.discarded_rows as i64])?;
        }
        // Exclusions may have been on an unreadable page. Review them before any
        // collection resumes.
        let mut policy = repaired.collection().policy()?;
        policy.paused = true;
        repaired.collection().set_policy(policy)?;
        let mut snapshots = repaired.snapshots().policy()?;
        snapshots.enabled = false;
        repaired.snapshots().set_policy(snapshots, now)?;
        repaired.keep_recovered_history(&unread_retention, now)?;
        report.retention_unknown = !unread_retention.is_empty();
        repaired.maintenance().verify_integrity()?;
        repaired.maintenance().checkpoint()?;
        drop(repaired);
        if destination.exists() {
            fs::remove_dir(&destination)?;
        }
        stage.become_directory(&destination)?;
        Ok((Storage::open(&destination)?, report))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        faults::{fail_after, fail_at, failed},
        fixtures,
    };
    #[test]
    fn any_sqlite_corruption_error_latches_read_only_before_next_operation() {
        let (source, s) = fixtures::storage();
        let damaged = source.path().join("synthetic-damaged.sqlite3");
        fs::write(&damaged, b"not a database").unwrap();
        assert!(
            s.connection
                .execute(
                    "ATTACH DATABASE ?1 AS damaged",
                    [damaged.to_string_lossy().as_ref()]
                )
                .is_err()
        );
        assert!(s.is_quarantined());
        assert!(
            s.connection
                .execute("DELETE FROM system_intervals", [])
                .is_err()
        );
        assert!(s.ensure_writable().is_err());
        s.timeline().between(1000, 6000).unwrap();
    }
    #[test]
    fn recovery_keeps_original_and_removes_orphans_without_inventing_parents() {
        let (source, s) = fixtures::storage();
        s.connection
            .execute_batch(
                "PRAGMA foreign_keys=OFF; DELETE FROM window_instances; PRAGMA foreign_keys=ON;",
            )
            .unwrap();
        s.maintenance().checkpoint().unwrap();
        let before = fs::read(s.database_path()).unwrap();
        let key = fs::read(source.path().join(KEY_FILE)).unwrap();
        drop(s);
        let parent = tempfile::tempdir().unwrap();
        let dest = parent.path().join("recovered");
        let (repaired, report) = Storage::recover_to_new_directory(source.path(), &dest).unwrap();
        assert!(report.discarded_rows > 0);
        repaired.maintenance().verify_integrity().unwrap();
        assert!(repaired.collection().policy().unwrap().paused);
        assert!(!repaired.snapshots().policy().unwrap().enabled);
        assert_eq!(fs::read(source.path().join(DATABASE_FILE)).unwrap(), before);
        assert_eq!(fs::read(source.path().join(KEY_FILE)).unwrap(), key);
        assert_ne!(fs::read(dest.join(KEY_FILE)).unwrap(), key);
        assert_eq!(
            repaired
                .connection
                .query_row(
                    "SELECT COUNT(*) FROM data_availability WHERE reason='recovery_corruption'",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
            2
        );
    }
    #[test]
    fn recovery_restores_an_image_from_a_later_day_when_the_first_copy_is_damaged() {
        use snapshot_container::tests::{request, store_on_day};
        let (source, s) = fixtures::storage();
        let a = request(1_700_000_000_000, 10);
        let first = store_on_day(&s, &a, "2023-11-14");
        let mut later = a.clone();
        later.slot_started_utc_ms += 86_400_000;
        later.captured_at_utc_ms += 86_400_000;
        let second = store_on_day(&s, &later, "2023-11-15");
        let name: String = s
            .connection
            .query_row(
                "SELECT file_name FROM snapshot_containers WHERE local_day='2023-11-14'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        s.maintenance().checkpoint().unwrap();
        drop(s);
        let damaged = source.path().join("snapshots").join(name);
        let mut bytes = fs::read(&damaged).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        fs::write(&damaged, bytes).unwrap();
        let parent = tempfile::tempdir().unwrap();
        let (repaired, report) =
            Storage::recover_to_new_directory(source.path(), &parent.path().join("recovered"))
                .unwrap();
        assert_eq!(report.unavailable_images, 0);
        assert_eq!(repaired.snapshots().load_image(first).unwrap().webp, a.webp);
        assert_eq!(
            repaired.snapshots().load_image(second).unwrap().webp,
            a.webp
        );
    }
    #[test]
    fn unreadable_header_does_not_replace_original_or_publish_target() {
        let (source, s) = fixtures::storage();
        drop(s);
        let database = source.path().join(DATABASE_FILE);
        fs::write(&database, b"damaged encrypted database").unwrap();
        let parent = tempfile::tempdir().unwrap();
        let dest = parent.path().join("new");
        assert!(Storage::recover_to_new_directory(source.path(), &dest).is_err());
        assert_eq!(fs::read(&database).unwrap(), b"damaged encrypted database");
        assert!(!dest.exists());
    }

    #[test]
    fn startup_recovers_interrupted_upgrade_before_inspecting_pending_upgrade() {
        let (source, s) = fixtures::storage();
        s.maintenance().checkpoint().unwrap();
        drop(s);
        let db = source.path().join(DATABASE_FILE);
        let backup = source.path().join(BACKUP_FILE);
        fs::copy(&db, &backup).unwrap();
        fs::write(&db, b"interrupted upgrade").unwrap();
        assert!(Storage::pending_upgrade(source.path()).unwrap().is_none());
        assert!(!backup.exists());
        Storage::open(source.path())
            .unwrap()
            .maintenance()
            .verify_integrity()
            .unwrap();
    }

    #[test]
    fn an_interrupted_recovery_leaves_neither_a_dataset_nor_its_stages() {
        let (source, s) = fixtures::storage();
        s.maintenance().checkpoint().unwrap();
        drop(s);
        let before = fs::read(source.path().join(DATABASE_FILE)).unwrap();
        let parent = tempfile::tempdir().unwrap();
        let dest = parent.path().join("recovered");
        // While reading the original, storing the new key, and at the very end.
        for point in ["chunk_copied", "replace_file", "rename_stage"] {
            fail_at(point);
            assert!(
                Storage::recover_to_new_directory(source.path(), &dest).is_err(),
                "{point}"
            );
            assert!(failed(), "{point}");
            assert_eq!(fs::read_dir(parent.path()).unwrap().count(), 0, "{point}");
            assert_eq!(fs::read(source.path().join(DATABASE_FILE)).unwrap(), before);
        }
        let (repaired, _) = Storage::recover_to_new_directory(source.path(), &dest).unwrap();
        repaired.maintenance().verify_integrity().unwrap();
        assert_eq!(fs::read_dir(parent.path()).unwrap().count(), 1);
    }

    fn retention_after_recovery(damage: &str) -> (Storage, tempfile::TempDir, RecoveryReport) {
        let (source, s) = fixtures::storage();
        s.maintenance()
            .set_retention_policy(crate::RetentionPolicy {
                days: Some(90),
                max_bytes: 500 * 1024 * 1024,
            })
            .unwrap();
        s.connection.execute_batch(damage).unwrap();
        s.maintenance().checkpoint().unwrap();
        drop(s);
        let parent = tempfile::tempdir().unwrap();
        let (repaired, report) =
            Storage::recover_to_new_directory(source.path(), &parent.path().join("recovered"))
                .unwrap();
        (repaired, parent, report)
    }

    #[test]
    fn a_recovery_that_cannot_read_the_retention_settings_deletes_nothing() {
        // A dropped table reads like one on a damaged page: not at all.
        let (repaired, _parent, report) =
            retention_after_recovery("DROP TABLE retention_policy; DELETE FROM snapshot_policy;");
        assert!(report.retention_unknown);
        assert_eq!(
            repaired.maintenance().retention_policy().unwrap().days,
            None
        );
        assert_eq!(repaired.snapshots().policy().unwrap().retention_days, None);
        assert!(!repaired.snapshots().policy().unwrap().enabled);
        // The recovered history is from 1970, long past any limit in days.
        let removed = repaired
            .maintenance()
            .apply_retention(unix_time_ms())
            .unwrap();
        assert_eq!(removed.activity_items, 0);
        assert_eq!(
            repaired
                .timeline()
                .between(1000, 6000)
                .unwrap()
                .applications
                .len(),
            1
        );
    }

    #[test]
    fn history_kept_after_a_recovery_has_room_under_the_space_limit() {
        let (_directory, s) = fixtures::storage();
        s.connection
            .execute_batch(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<20000)
                 INSERT INTO applications SELECT 'path:c:\\apps\\an-application-'||i||'.exe',1,0,0 FROM n;",
            )
            .unwrap();
        s.maintenance()
            .set_retention_policy(crate::RetentionPolicy {
                days: Some(1),
                max_bytes: 1024 * 1024,
            })
            .unwrap();
        let live = s.live_database_bytes().unwrap();
        assert!(live > 1024 * 1024);
        s.keep_recovered_history(&BTreeSet::from(["retention_policy"]), 0)
            .unwrap();
        let policy = s.maintenance().retention_policy().unwrap();
        assert_eq!(policy.days, None);
        assert!(policy.max_bytes >= live * 2);
    }

    #[test]
    fn a_recovery_keeps_the_retention_settings_it_can_read() {
        let (repaired, _parent, report) = retention_after_recovery("");
        assert!(!report.retention_unknown);
        let policy = repaired.maintenance().retention_policy().unwrap();
        assert_eq!(policy.days, Some(90));
        assert_eq!(policy.max_bytes, 500 * 1024 * 1024);
        assert_eq!(
            repaired.snapshots().policy().unwrap().retention_days,
            crate::SnapshotPolicy::default().retention_days
        );
    }

    #[test]
    fn recovery_reads_a_dataset_whose_key_change_had_not_finished() {
        let (source, s) = fixtures::storage();
        fail_after("replace_file", 1);
        s.maintenance().clear_all().unwrap();
        assert!(failed());
        s.record_component_health("core", 1, None).unwrap();
        drop(s);
        let files =
            || [KEY_FILE, PENDING_KEY_FILE].map(|name| fs::read(source.path().join(name)).unwrap());
        let before = files();
        let parent = tempfile::tempdir().unwrap();
        let (repaired, _) =
            Storage::recover_to_new_directory(source.path(), &parent.path().join("recovered"))
                .unwrap();
        repaired.maintenance().verify_integrity().unwrap();
        // The original stays exactly as it was found.
        assert_eq!(files(), before);
    }
}
