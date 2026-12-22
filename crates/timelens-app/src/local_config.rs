use crate::i18n::tr;
use anyhow::{Context, Result, bail};
use std::{
    fs,
    io::{Read, Write},
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
};
use timelens_ipc::diagnostics;
use timelens_storage::{Refusal, StorageError};

const LOCATION: &str = "data-location.txt";
const NEXT_LOCATION: &str = "data-location.next";
pub fn control_directory() -> Result<PathBuf> {
    Ok(
        PathBuf::from(std::env::var_os("LOCALAPPDATA").context("LOCALAPPDATA is unavailable")?)
            .join("Timelens"),
    )
}
pub fn resolve(control: &Path) -> Result<PathBuf> {
    let path = control.join(LOCATION);
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(control.to_path_buf()),
        Err(e) => return Err(e.into()),
    };
    let mut text = String::new();
    Read::by_ref(&mut file)
        .take(65537)
        .read_to_string(&mut text)?;
    if text.len() > 65536 {
        bail!(tr!("数据位置设置过大"));
    }
    let target = text
        .strip_prefix("Timelens data location v1\n")
        .context(tr!("数据位置设置格式无效"))?;
    let target = timelens_storage::Storage::validate_data_destination(Path::new(target))?;
    if !target.is_dir() {
        bail!(tr!(
            "已设置的数据位置不可用：{}。请连接原磁盘或进入恢复界面。",
            target.display()
        ));
    }
    Ok(target)
}
pub fn publish(control: &Path, destination: &Path) -> timelens_storage::Result<()> {
    fs::create_dir_all(control)?;
    let mut file = fs::File::create(control.join(NEXT_LOCATION))?;
    file.write_all(format!("Timelens data location v1\n{}", destination.display()).as_bytes())?;
    file.sync_all()?;
    drop(file);
    let wide = |p: PathBuf| {
        p.as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>()
    };
    let a = wide(control.join(NEXT_LOCATION));
    let b = wide(control.join(LOCATION));
    // SAFETY: Both paths are NUL-terminated wide strings that live until the call returns.
    if unsafe {
        windows_sys::Win32::Storage::FileSystem::MoveFileExW(
            a.as_ptr(),
            b.as_ptr(),
            windows_sys::Win32::Storage::FileSystem::MOVEFILE_REPLACE_EXISTING
                | windows_sys::Win32::Storage::FileSystem::MOVEFILE_WRITE_THROUGH,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}
/// Point a new user's dataset at the empty directory chosen at setup. A user who
/// already has a dataset or a chosen location keeps it. This runs with the user's
/// own rights: the installer prepares only the folder inside the installation
/// directory, where the user may not create one, and any other is created here.
pub fn adopt_initial(control: &Path, destination: &Path) -> Result<bool> {
    if control.join(LOCATION).exists() || timelens_storage::Storage::holds_dataset(control) {
        return Ok(false);
    }
    let target = timelens_storage::Storage::validate_data_destination(destination)?;
    // A folder this user cannot write to must not become the data location.
    if fs::create_dir_all(&target).is_err() || !crate::recovery::accepts_new_directory(&target) {
        return Err(StorageError::Refused(Refusal::DestinationNotWritable).into());
    }
    if fs::read_dir(&target)?.next().is_some() {
        bail!(tr!(
            "安装器准备的数据目录不存在或不为空：{}",
            target.display()
        ));
    }
    publish(control, &target)?;
    Ok(true)
}

/// Every file Timelens keeps in the control directory besides the dataset's and
/// the collector's own, which `Storage::delete_owned_dataset` knows. Add a new
/// setting or note here too, or deleting the data at uninstall leaves it behind. Only
/// `data_ui::WORK_DIRECTORIES_FILE` is not among them, and goes on its own terms.
const CONTROL_FILES: &[&str] = &[
    LOCATION,
    NEXT_LOCATION,
    crate::appearance::FILE,
    crate::i18n::FILE,
    crate::pause::FILE,
    crate::short_apps::FILE,
    crate::tray::EXPLAINED_FILE,
    crate::ui_scale::FILE,
    diagnostics::CORE_LOG_FILE,
    diagnostics::COLLECTOR_LOG_FILE,
];

/// Deletes those files, and the control directory once nothing else is in it.
/// They live only there: a moved dataset may have unrelated files of these names
/// beside it.
pub fn delete_all(control: &Path) -> Result<()> {
    for name in CONTROL_FILES {
        match fs::remove_file(control.join(name)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    let _ = fs::remove_dir(control);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_user_adopts_the_prepared_directory_and_an_existing_one_keeps_theirs() {
        let root = tempfile::tempdir().unwrap();
        let control = root.path().join("control");
        let prepared = root.path().join("Data");
        fs::create_dir(&prepared).unwrap();
        assert!(adopt_initial(&control, &prepared).unwrap());
        assert_eq!(resolve(&control).unwrap(), prepared);

        let other = root.path().join("Other");
        fs::create_dir(&other).unwrap();
        assert!(!adopt_initial(&control, &other).unwrap());
        assert_eq!(resolve(&control).unwrap(), prepared);
    }

    #[test]
    fn a_chosen_directory_that_does_not_exist_yet_is_created() {
        let root = tempfile::tempdir().unwrap();
        let control = root.path().join("control");
        let chosen = root.path().join("Records").join("Timelens");
        assert!(adopt_initial(&control, &chosen).unwrap());
        assert_eq!(resolve(&control).unwrap(), chosen);
        assert_eq!(fs::read_dir(&chosen).unwrap().count(), 0);
    }

    #[test]
    fn a_non_empty_directory_is_not_adopted() {
        let root = tempfile::tempdir().unwrap();
        let control = root.path().join("control");
        let prepared = root.path().join("Data");
        fs::create_dir(&prepared).unwrap();
        fs::write(prepared.join("notes.txt"), b"x").unwrap();
        assert!(adopt_initial(&control, &prepared).is_err());
        assert!(!control.join(LOCATION).exists());
    }

    #[test]
    fn deleting_all_settings_empties_the_control_directory() {
        let root = tempfile::tempdir().unwrap();
        let control = root.path().join("control");
        fs::create_dir(&control).unwrap();
        for name in CONTROL_FILES {
            fs::write(control.join(name), b"x").unwrap();
        }
        delete_all(&control).unwrap();
        assert!(!control.exists());

        // Anything else in it is not Timelens' to delete.
        fs::create_dir(&control).unwrap();
        fs::write(control.join("notes.txt"), b"x").unwrap();
        delete_all(&control).unwrap();
        assert!(control.join("notes.txt").exists());
    }

    #[test]
    fn where_a_copy_may_still_be_outlives_the_data_until_its_disk_is_back() {
        let root = tempfile::tempdir().unwrap();
        let control = root.path().join("control");
        let missing = (b'D'..=b'Z')
            .rev()
            .map(|letter| format!("{}:\\Timelens", char::from(letter)))
            .find(|path| !Path::new(&path[..3]).exists())
            .unwrap();
        let back = root.path().join("back");
        let delete = || {
            crate::data_ui::remove_unfinished_work(&control, &control).unwrap();
            delete_all(&control).unwrap();
        };
        crate::data_ui::remember_work_directory(&control, Path::new(&missing));
        crate::data_ui::remember_work_directory(&control, &back);
        fs::write(control.join(LOCATION), b"x").unwrap();
        delete();
        let left = fs::read_dir(&control)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(left, [crate::data_ui::WORK_DIRECTORIES_FILE]);
        let list = control.join(crate::data_ui::WORK_DIRECTORIES_FILE);
        assert_eq!(fs::read_to_string(&list).unwrap(), format!("{missing}\n"));

        // With every directory there to look into, nothing is left at all.
        fs::write(&list, format!("{}\n", back.display())).unwrap();
        delete();
        assert!(!control.exists());
    }

    /// Each setting names its file in a constant ending in `FILE`.
    #[test]
    fn every_file_a_setting_is_kept_in_is_deleted_with_the_data() {
        let sources = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut found = 0;
        for entry in fs::read_dir(sources).unwrap() {
            let code = fs::read_to_string(entry.unwrap().path()).unwrap();
            for (_, value) in code
                .lines()
                .filter_map(|line| line.split_once("FILE: &str = \""))
            {
                let name = value.trim_end_matches("\";");
                assert!(
                    CONTROL_FILES.contains(&name) || name == crate::data_ui::WORK_DIRECTORIES_FILE,
                    "{name} is left behind"
                );
                found += 1;
            }
        }
        assert!(found >= 7, "only {found} settings files found");
    }
}
