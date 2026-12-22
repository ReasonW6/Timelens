use std::{
    fs::{self, File},
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
};

use timelens_ipc::{
    COLLECTOR_RESET_PAUSED_FILE, COLLECTOR_RESET_REQUEST_FILE, COLLECTOR_SPOOL_FILE,
    COLLECTOR_SPOOL_KEY_FILE, COLLECTOR_TRAY_STATE_FILE,
};

use super::{
    Refusal, Result, Storage, StorageError, SwitchFailure,
    database::{DATABASE_FILE, shm_path, wal_path},
    faults::fault,
    keys::{KEY_FILE, PENDING_KEY_FILE, settled_key_file},
    maintenance::remove_quarantined_collector_state,
    migrations::BACKUP_FILE,
    snapshot_container,
    staging::{
        MOVE_STAGE_PREFIX, STAGE_MARKER, StageDir, copy_and_sync, partial_path,
        remove_file_if_present,
    },
    wide,
};

pub fn validate_fixed_directory(path: &Path) -> Result<PathBuf> {
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(StorageError::Refused(Refusal::DestinationNotAbsolute));
    }
    let mut existing = path.to_path_buf();
    while !existing.exists() {
        if !existing.pop() {
            return Err(StorageError::Refused(Refusal::DestinationParentUnavailable));
        }
    }
    for ancestor in existing.ancestors() {
        let metadata = fs::symlink_metadata(ancestor)?;
        if metadata.file_attributes() & 0x400 != 0 {
            return Err(StorageError::Refused(Refusal::DestinationThroughLink));
        }
    }
    if !existing.is_dir() {
        return Err(StorageError::Refused(Refusal::DestinationNotDirectory));
    }
    let canonical = fs::canonicalize(&existing)?;
    let display = canonical.to_string_lossy();
    if display.starts_with(r"\\?\UNC\") {
        return Err(StorageError::Refused(Refusal::DestinationOnNetwork));
    }
    let plain = display.trim_start_matches(r"\\?\");
    let root = plain
        .get(..3)
        .ok_or_else(|| StorageError::Refused(Refusal::DestinationRootInvalid))?;
    // SAFETY: The temporary wide string is NUL-terminated and outlives the call.
    if unsafe { windows_sys::Win32::Storage::FileSystem::GetDriveTypeW(wide(root).as_ptr()) } != 3 {
        return Err(StorageError::Refused(Refusal::DestinationNotFixedDisk));
    }
    for component in path.components() {
        let name = component.as_os_str().to_string_lossy().to_lowercase();
        if name.starts_with("onedrive")
            || name == "dropbox"
            || name == "icloud drive"
            || name == "google drive"
        {
            return Err(StorageError::Refused(Refusal::DestinationInCloudFolder));
        }
    }
    let mut info = [0_u8; 1024];
    let mut returned = 0;
    // SAFETY: The temporary path string outlives the call, and the output buffer and its byte size describe the same live stack value.
    let status = unsafe {
        windows_sys::Win32::Storage::CloudFilters::CfGetSyncRootInfoByPath(
            wide(&existing).as_ptr(),
            windows_sys::Win32::Storage::CloudFilters::CF_SYNC_ROOT_INFO_BASIC,
            info.as_mut_ptr().cast(),
            info.len() as u32,
            &mut returned,
        )
    };
    if status >= 0 || returned > 0 {
        return Err(StorageError::Refused(Refusal::DestinationInCloudRoot));
    }
    Ok(PathBuf::from(plain).join(
        path.strip_prefix(&existing)
            .map_err(|_| StorageError::Refused(Refusal::DestinationUnresolvable))?,
    ))
}
/// What a relocation is doing, for a progress display.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RelocationStep {
    /// Checking the current dataset before anything is copied.
    Checking,
    /// Copying files; the counts are bytes.
    Copying,
    /// Opening the copy and reading every image back; the counts are images.
    Verifying,
    /// Pointing Timelens at the copy and removing the original.
    Switching,
}
pub(crate) fn owned_snapshot_name(name: &str) -> bool {
    name.strip_suffix(".tlsnap")
        .is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
}
impl Storage {
    pub fn control_directory(&self) -> &Path {
        &self.control_directory
    }
    pub fn set_control_directory(&mut self, directory: &Path) -> Result<()> {
        self.control_directory = directory.to_path_buf();
        self.collection().sync_policy()
    }
    pub fn validate_data_destination(path: &Path) -> Result<PathBuf> {
        validate_fixed_directory(path)
    }
    pub fn holds_dataset(directory: &Path) -> bool {
        directory.join(DATABASE_FILE).exists()
    }
    /// Copy authenticated ciphertext, verify every image and database, then publish
    /// the caller's atomic pointer. The collector control directory never migrates.
    pub fn relocate(
        &mut self,
        destination: &Path,
        publish: impl FnOnce(&Path) -> Result<()>,
        mut progress: impl FnMut(RelocationStep, u64, u64),
    ) -> Result<u64> {
        progress(RelocationStep::Checking, 0, 1);
        self.ensure_writable()?;
        let destination = validate_fixed_directory(destination)?;
        let source = fs::canonicalize(&self.data_directory)?;
        let source_text = source
            .to_string_lossy()
            .trim_start_matches(r"\\?\")
            .to_lowercase();
        let target_text = destination
            .to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .to_lowercase();
        if target_text == source_text
            || target_text.starts_with(&(source_text.clone() + "\\"))
            || source_text.starts_with(&(target_text.clone() + "\\"))
        {
            return Err(StorageError::Refused(Refusal::DestinationOverlaps));
        }
        let created = !destination.exists();
        if !created && fs::read_dir(&destination)?.next().is_some() {
            return Err(StorageError::Refused(Refusal::DestinationNotEmpty));
        }
        match fs::create_dir_all(&destination) {
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                return Err(StorageError::Refused(Refusal::DestinationNotWritable));
            }
            result => result?,
        }
        // Staging inside the destination needs write access only to it, so an
        // empty directory prepared under a read-only parent (such as the
        // installer's TimelensData folder) works too.
        let result = self.relocate_into(&destination, publish, &mut progress);
        if result.is_err() && created {
            let _ = fs::remove_dir(&destination);
        }
        result
    }
    fn relocate_into(
        &mut self,
        destination: &Path,
        publish: impl FnOnce(&Path) -> Result<()>,
        progress: &mut dyn FnMut(RelocationStep, u64, u64),
    ) -> Result<u64> {
        // The copy takes the database file and one key file, so everything must be
        // in the one and that must be the key it has.
        self.maintenance().checkpoint()?;
        let key_path = settled_key_file(&self.data_directory.join(KEY_FILE), &self.database_path)?;
        self.key_file.replace(key_path.clone());
        // Only referenced containers are copied and later removed here, so an old
        // file a postponed deletion cleanup still holds would stay behind for good.
        self.settle_snapshot_files()?;
        self.maintenance().verify_integrity()?;
        let stage = StageDir::new(destination, MOVE_STAGE_PREFIX)?;
        let mut names = self.snapshot_container_files()?;
        if !names
            .iter()
            .all(|name| snapshot_container::owned_container_name(name))
        {
            return Err(StorageError::Refused(Refusal::DatasetSnapshotPathInvalid));
        }
        // A stopped format upgrade still reads some images from old per-image
        // files; they move too, and the copy finishes the upgrade when it opens.
        let legacy = self.snapshot_legacy_files()?;
        if !legacy.iter().all(|name| owned_snapshot_name(name)) {
            return Err(StorageError::Refused(Refusal::DatasetSnapshotPathInvalid));
        }
        names.extend(legacy);
        let mut files = vec![
            (self.database_path.clone(), stage.path().join(DATABASE_FILE)),
            (key_path, stage.path().join(KEY_FILE)),
        ];
        files.extend(names.iter().map(|name| {
            (
                self.data_directory.join("snapshots").join(name),
                stage.path().join("snapshots").join(name),
            )
        }));
        let total = files
            .iter()
            .map(|(source, _)| fs::metadata(source).map(|m| m.len()))
            .sum::<std::io::Result<u64>>()?
            .max(1);
        fs::create_dir_all(stage.path().join("snapshots"))?;
        let mut copied = 0_u64;
        progress(RelocationStep::Copying, 0, total);
        for (source, target) in &files {
            copy_and_sync(source, target, &mut |bytes| {
                copied += bytes;
                progress(RelocationStep::Copying, copied.min(total), total);
            })?;
        }
        {
            let staged = Storage::open(stage.path())?;
            staged.maintenance().verify_integrity()?;
            let ids=staged.connection.prepare("SELECT MIN(s.slot_id) FROM snapshot_slots s JOIN snapshot_slot_days d USING(slot_id) WHERE s.blob_id IS NOT NULL GROUP BY d.local_day,s.blob_id")?.query_map([],|r|r.get::<_,i64>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
            let count = ids.len() as u64;
            progress(RelocationStep::Verifying, 0, count.max(1));
            for (index, id) in ids.into_iter().enumerate() {
                staged.snapshots().load_image(id)?;
                progress(RelocationStep::Verifying, index as u64 + 1, count);
            }
            staged.maintenance().checkpoint()?;
        }
        progress(RelocationStep::Switching, 0, 1);
        stage.move_contents_into(destination)?;
        // From here on a whole, checked copy is in the destination, so whatever goes
        // wrong says where it is.
        let switched = (|| {
            let mut replacement = fault("open_moved")
                .map_err(StorageError::from)
                .and_then(|()| Storage::open(destination))
                .map_err(|error| (SwitchFailure::CopyUnusable, error))?;
            replacement
                .set_control_directory(&self.control_directory)
                .and_then(|()| replacement.maintenance().checkpoint())
                .and_then(|()| publish(destination))
                .map_err(|error| (SwitchFailure::of(&error), error))?;
            Ok(replacement)
        })();
        let replacement = switched.map_err(|(cause, error): (_, StorageError)| {
            eprintln!("switching to the moved dataset failed: {error}");
            StorageError::Refused(Refusal::SwitchIncomplete {
                verified_copy: destination.to_path_buf(),
                cause,
            })
        })?;
        let old = std::mem::replace(self, replacement);
        let old_database = old.database_path.clone();
        let old_directory = old.data_directory.clone();
        drop(old);
        // Only known product-owned files are removed. Other files, including user
        // exports in the directory, remain outside Timelens cleanup control.
        let mut residual_files = 0;
        for file in [
            &old_database,
            &wal_path(&old_database),
            &shm_path(&old_database),
            &old_directory.join(KEY_FILE),
            &old_directory.join(PENDING_KEY_FILE),
        ] {
            if remove_file_if_present(file).is_err() {
                residual_files += 1;
            }
        }
        for name in names {
            if remove_file_if_present(&old_directory.join("snapshots").join(name)).is_err() {
                residual_files += 1;
            }
        }
        let _ = fs::remove_dir(old_directory.join("snapshots"));
        if old_directory != self.control_directory {
            if remove_file_if_present(&old_directory.join(timelens_ipc::privacy::POLICY_FILE))
                .is_err()
            {
                residual_files += 1;
            }
            let _ = fs::remove_dir(&old_directory);
        }
        progress(RelocationStep::Switching, 1, 1);
        Ok(residual_files)
    }
    pub fn delete_owned_dataset(directory: &Path) -> Result<()> {
        let directory = validate_fixed_directory(directory)?;
        if !directory.exists() {
            return Ok(());
        }
        // Never recurse into a user-selected directory. Fixed owned files only.
        let snapshots = directory.join("snapshots");
        if snapshots.is_dir() {
            validate_fixed_directory(&snapshots)?;
            for entry in fs::read_dir(&snapshots)? {
                let entry = entry?;
                let name = entry.file_name().to_string_lossy().into_owned();
                let expected = if owned_snapshot_name(&name) {
                    Some(b"TLSNAP\0\x01")
                } else if snapshot_container::owned_container_name(&name) {
                    Some(snapshot_container::MAGIC)
                } else {
                    None
                };
                if let Some(expected) = expected
                    && entry.file_type()?.is_file()
                {
                    let mut file = File::open(entry.path())?;
                    let mut header = [0; 8];
                    use std::io::Read;
                    if file.read_exact(&mut header).is_ok() && &header == expected {
                        drop(file);
                        fs::remove_file(entry.path())?;
                    }
                }
            }
            let _ = fs::remove_dir(&snapshots);
        }
        for name in [
            DATABASE_FILE,
            KEY_FILE,
            PENDING_KEY_FILE,
            BACKUP_FILE,
            "timelens.sqlite3-wal",
            "timelens.sqlite3-shm",
            "timelens.sqlite3-journal",
            timelens_ipc::privacy::POLICY_FILE,
            "collection-policy.next",
            COLLECTOR_SPOOL_FILE,
            COLLECTOR_SPOOL_KEY_FILE,
            COLLECTOR_TRAY_STATE_FILE,
            COLLECTOR_RESET_REQUEST_FILE,
            COLLECTOR_RESET_PAUSED_FILE,
            timelens_ipc::COLLECTOR_STOP_REQUEST_FILE,
            STAGE_MARKER,
        ] {
            remove_file_if_present(&directory.join(name))?;
        }
        for copy in [DATABASE_FILE, BACKUP_FILE] {
            remove_file_if_present(&partial_path(&directory.join(copy)))?;
        }
        remove_quarantined_collector_state(&directory)?;
        Storage::remove_unfinished_work(&directory)?;
        let _ = fs::remove_dir(directory);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        database::open_encrypted,
        faults::{fail_after, failed},
        fixtures,
        keys::load_key,
        staging::tests::{left_stage, open_alone},
    };
    #[test]
    fn failed_pointer_publish_preserves_source_and_verified_destination() {
        let (source, mut storage) = fixtures::storage();
        let parent = tempfile::tempdir().unwrap();
        let target = parent.path().join("new-dataset");
        storage.maintenance().checkpoint().unwrap();
        let key = fs::read(source.path().join(KEY_FILE)).unwrap();
        assert!(
            storage
                .relocate(
                    &target,
                    |_| Err(StorageError::Integrity("publish failed".into())),
                    |_, _, _| {}
                )
                .is_err()
        );
        assert_eq!(storage.data_directory(), source.path());
        assert_eq!(fs::read(source.path().join(KEY_FILE)).unwrap(), key);
        storage.maintenance().verify_integrity().unwrap();
        Storage::open(&target)
            .unwrap()
            .maintenance()
            .verify_integrity()
            .unwrap();
    }
    #[test]
    fn relocation_fills_an_existing_empty_directory_without_leaving_its_stage() {
        let (_source, mut storage) = fixtures::storage();
        let parent = tempfile::tempdir().unwrap();
        let target = parent.path().join("prepared");
        fs::create_dir(&target).unwrap();
        let mut steps = Vec::new();
        assert_eq!(
            storage
                .relocate(
                    &target,
                    |_| Ok(()),
                    |step, done, total| steps.push((step, done, total))
                )
                .unwrap(),
            0
        );
        assert_eq!(storage.data_directory(), target);
        storage.maintenance().verify_integrity().unwrap();
        // Progress starts with the check, copies every byte, and ends switched.
        assert_eq!(steps.first(), Some(&(RelocationStep::Checking, 0, 1)));
        assert!(
            steps
                .iter()
                .any(|(step, done, total)| *step == RelocationStep::Copying
                    && done == total
                    && *total > 0)
        );
        assert_eq!(steps.last(), Some(&(RelocationStep::Switching, 1, 1)));
        let names = fs::read_dir(&target)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert!(names.iter().all(|name| !name.starts_with("timelens-move-")));
        assert!(names.iter().any(|name| name == DATABASE_FILE));
        assert!(Storage::holds_dataset(&target));
    }
    #[test]
    fn relocation_works_in_a_prepared_directory_under_a_read_only_parent() {
        let (_source, mut storage) = fixtures::storage();
        let parent = tempfile::tempdir().unwrap();
        let target = parent.path().join("Data");
        fs::create_dir(&target).unwrap();
        // Like an installation directory: nothing new can be added to the parent.
        let user = format!(
            "{}\\{}",
            std::env::var("USERDOMAIN").unwrap(),
            std::env::var("USERNAME").unwrap()
        );
        let denied = std::process::Command::new("icacls")
            .arg(parent.path())
            .args(["/deny", &format!("{user}:(AD,WD)")])
            .output()
            .unwrap();
        assert!(denied.status.success());
        assert!(fs::create_dir(parent.path().join("probe")).is_err());

        assert_eq!(
            storage.relocate(&target, |_| Ok(()), |_, _, _| {}).unwrap(),
            0
        );
        storage.maintenance().verify_integrity().unwrap();
        let error = storage
            .relocate(&parent.path().join("Other"), |_| Ok(()), |_, _, _| {})
            .unwrap_err();
        assert!(matches!(
            error,
            StorageError::Refused(Refusal::DestinationNotWritable)
        ));
        assert_eq!(storage.data_directory(), target);
    }
    #[test]
    fn relocation_and_uninstall_leave_unrelated_exports_intact() {
        let (source, mut storage) = fixtures::storage();
        let parent = tempfile::tempdir().unwrap();
        let target = parent.path().join("new-dataset");
        fs::write(source.path().join("my-backup.zip"), b"user-owned").unwrap();
        assert_eq!(
            storage.relocate(&target, |_| Ok(()), |_, _, _| {}).unwrap(),
            0
        );
        assert_eq!(storage.data_directory(), target);
        assert!(!source.path().join(DATABASE_FILE).exists());
        assert_eq!(
            fs::read(source.path().join("my-backup.zip")).unwrap(),
            b"user-owned"
        );
        fs::write(target.join("my-report.html"), b"external export").unwrap();
        drop(storage);
        Storage::delete_owned_dataset(&target).unwrap();
        assert!(!target.join(DATABASE_FILE).exists());
        assert_eq!(
            fs::read(target.join("my-report.html")).unwrap(),
            b"external export"
        );
        assert!(validate_fixed_directory(&target.join("..\\other")).is_err());
    }
    #[test]
    fn uninstall_removes_daily_snapshot_containers() {
        let (source, storage) = fixtures::storage();
        storage
            .snapshots()
            .store(&snapshot_container::tests::request(1_700_000_000_000, 10))
            .unwrap();
        drop(storage);
        Storage::delete_owned_dataset(source.path()).unwrap();
        assert!(!source.path().join("snapshots").exists());
    }
    #[test]
    fn relocation_first_finishes_cleanup_a_deletion_postponed() {
        let (source, mut storage) = fixtures::storage();
        let a = snapshot_container::tests::request(1_700_000_000_000, 10);
        let b = snapshot_container::tests::request(a.slot_started_utc_ms + 1000, 20);
        let first = storage.snapshots().store(&a).unwrap();
        storage.snapshots().store(&b).unwrap();
        storage
            .connection
            .execute_batch("PRAGMA busy_timeout=0")
            .unwrap();
        let key = load_key(&storage.key_path()).unwrap();
        let reader = open_encrypted(&storage.database_path, &key, true).unwrap();
        reader
            .execute_batch("BEGIN; SELECT COUNT(*) FROM snapshot_slots;")
            .unwrap();
        assert!(matches!(
            storage.snapshots().delete(first),
            Err(StorageError::SnapshotCleanupPending(_))
        ));
        drop(reader);
        let parent = tempfile::tempdir().unwrap();
        let target = parent.path().join("moved");
        storage.relocate(&target, |_| Ok(()), |_, _, _| {}).unwrap();
        assert!(!source.path().join("snapshots").exists());
        assert_eq!(fs::read_dir(target.join("snapshots")).unwrap().count(), 1);
    }

    #[test]
    fn a_move_that_fails_with_the_copy_in_place_says_where_it_is() {
        let (source, mut storage) = fixtures::storage();
        let parent = tempfile::tempdir().unwrap();
        let target = parent.path().join("new-dataset");
        fail_after("open_moved", 0);
        assert!(matches!(
            storage.relocate(&target, |_| Ok(()), |_, _, _| {}),
            Err(StorageError::Refused(Refusal::SwitchIncomplete {
                verified_copy,
                cause: SwitchFailure::CopyUnusable,
            })) if verified_copy == target
        ));
        assert!(failed());
        assert_eq!(storage.data_directory(), source.path());
        storage.maintenance().verify_integrity().unwrap();
        assert!(Storage::holds_dataset(&target));
    }

    #[test]
    fn a_move_that_cannot_write_beside_its_record_does_not_blame_the_copy() {
        let (_source, mut storage) = fixtures::storage();
        let control = tempfile::tempdir().unwrap();
        storage.set_control_directory(control.path()).unwrap();
        use std::os::windows::fs::OpenOptionsExt;
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(control.path().join(timelens_ipc::privacy::POLICY_FILE))
            .unwrap();
        let parent = tempfile::tempdir().unwrap();
        let target = parent.path().join("new-dataset");
        let refused = storage.relocate(&target, |_| Ok(()), |_, _, _| {});
        drop(held);
        assert!(
            matches!(
                refused,
                Err(StorageError::Refused(Refusal::SwitchIncomplete {
                    cause: SwitchFailure::AccessDenied | SwitchFailure::InUse,
                    ..
                }))
            ),
            "{refused:?}"
        );
        Storage::open(&target).unwrap();
    }

    #[test]
    fn a_move_takes_the_key_in_use_even_while_its_file_cannot_be_put_in_place() {
        use std::os::windows::fs::OpenOptionsExt;
        let (source, mut storage) = fixtures::storage();
        fail_after("replace_file", 1);
        storage.maintenance().clear_all().unwrap();
        assert!(failed());
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(source.path().join(KEY_FILE))
            .unwrap();
        let parent = tempfile::tempdir().unwrap();
        let target = parent.path().join("moved");
        // Only the old key file, which is held, stays behind.
        assert_eq!(
            storage.relocate(&target, |_| Ok(()), |_, _, _| {}).unwrap(),
            1
        );
        drop(held);
        assert!(!source.path().join(PENDING_KEY_FILE).exists());
        assert!(!target.join(PENDING_KEY_FILE).exists());
        storage.maintenance().verify_integrity().unwrap();
        drop(storage);
        Storage::open(&target).unwrap();
    }

    #[test]
    fn an_interrupted_relocation_keeps_the_source_and_leaves_no_copy() {
        let (source, mut storage) = fixtures::storage();
        let parent = tempfile::tempdir().unwrap();
        let target = parent.path().join("new-dataset");
        // Half way through the database, and with one of its files already moved.
        for (point, passes) in [("chunk_copied", 0), ("move_stage_entry", 1)] {
            fail_after(point, passes);
            let published = std::cell::Cell::new(false);
            assert!(
                storage
                    .relocate(
                        &target,
                        |_| {
                            published.set(true);
                            Ok(())
                        },
                        |_, _, _| {}
                    )
                    .is_err(),
                "{point}"
            );
            assert!(failed(), "{point}");
            assert!(!published.get(), "{point}");
            assert!(!target.exists(), "{point}");
            assert_eq!(storage.data_directory(), source.path());
            storage.maintenance().verify_integrity().unwrap();
        }
        assert_eq!(
            storage.relocate(&target, |_| Ok(()), |_, _, _| {}).unwrap(),
            0
        );
        storage.maintenance().verify_integrity().unwrap();
    }

    #[test]
    fn a_move_a_reader_holds_up_is_refused_before_anything_is_copied() {
        let (source, mut storage) = fixtures::storage();
        storage
            .connection
            .execute_batch("PRAGMA busy_timeout=0")
            .unwrap();
        let key = load_key(&storage.key_path()).unwrap();
        let reader = open_encrypted(&storage.database_path, &key, true).unwrap();
        reader
            .execute_batch("BEGIN; SELECT COUNT(*) FROM collector_runs;")
            .unwrap();
        // Only the log has this, and the copy takes the database file alone.
        storage.record_component_health("core", 1, None).unwrap();
        let parent = tempfile::tempdir().unwrap();
        let target = parent.path().join("moved");
        assert!(matches!(
            storage.relocate(&target, |_| Ok(()), |_, _, _| {}),
            Err(StorageError::Refused(Refusal::DatabaseInUse))
        ));
        assert!(!target.exists());
        assert_eq!(storage.data_directory(), source.path());
        drop(reader);
        storage.relocate(&target, |_| Ok(()), |_, _, _| {}).unwrap();
        let health: i64 = storage
            .connection
            .query_row("SELECT COUNT(*) FROM runtime_health", [], |r| r.get(0))
            .unwrap();
        assert_eq!(health, 1);
    }

    #[test]
    fn a_move_takes_the_key_the_database_has_after_an_unfinished_change() {
        let (source, mut storage) = fixtures::storage();
        fail_after("replace_file", 1);
        storage.maintenance().clear_all().unwrap();
        assert!(failed());
        assert!(source.path().join(PENDING_KEY_FILE).exists());
        let parent = tempfile::tempdir().unwrap();
        let target = parent.path().join("moved");
        storage.relocate(&target, |_| Ok(()), |_, _, _| {}).unwrap();
        storage.maintenance().verify_integrity().unwrap();
        assert!(!source.path().join(PENDING_KEY_FILE).exists());
        assert!(!target.join(PENDING_KEY_FILE).exists());
    }

    #[test]
    fn uninstall_removes_every_copy_of_the_data_and_its_keys() {
        let (source, storage) = fixtures::storage();
        drop(storage);
        for name in [
            PENDING_KEY_FILE,
            "data-key.dpapi.new.12",
            BACKUP_FILE,
            "timelens.sqlite3.partial",
            "timelens.sqlite3.migration-backup.partial",
        ] {
            fs::write(source.path().join(name), b"a copy").unwrap();
        }
        let stage = left_stage(source.path(), MOVE_STAGE_PREFIX);
        // Data that is still there must not pass for deleted.
        let held = open_alone(&stage.join(DATABASE_FILE));
        assert!(Storage::delete_owned_dataset(source.path()).is_err());
        drop(held);
        Storage::delete_owned_dataset(source.path()).unwrap();
        assert!(!source.path().exists());
    }
}
