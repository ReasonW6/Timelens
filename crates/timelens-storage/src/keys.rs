//! The dataset's data key: made at random and kept on disk only under Windows
//! data protection, so only the same Windows user can read it.
//!
//! Changing the key touches two files, the database and the key file, and no
//! rename makes both take effect at once. So the new key is stored beside the
//! current one first ([`store_pending_key`]), then the database changes to it,
//! and only then does it become the key file. Cut short anywhere, the database
//! still opens with one of the two; [`settle_pending_key`] finds out which.
use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    ptr::null_mut,
};

use timelens_ipc::dpapi;
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
};
use zeroize::Zeroizing;

use super::{
    Result, StorageError,
    database::opens_with,
    staging::{SideFile, remove_file_if_present, replace_file},
};

pub(crate) const KEY_FILE: &str = "data-key.dpapi";

/// The next key's file while the key changes.
pub(crate) const PENDING_KEY_FILE: &str = "data-key.dpapi.next";

const KEY_MAGIC: &[u8; 8] = b"TLKEY\0\0\x01";

const KEY_BYTES: usize = 32;

const DPAPI_ENTROPY: &[u8] = b"Timelens local data key v1";

pub(crate) fn load_or_create_key(path: &Path) -> Result<Zeroizing<Vec<u8>>> {
    if path.exists() {
        return load_key(path);
    }

    let key = random_key()?;
    write_key_file(path, &key)?;
    Ok(key)
}

pub(crate) fn load_key(path: &Path) -> Result<Zeroizing<Vec<u8>>> {
    let bytes = fs::read(path)?;
    if bytes.len() < KEY_MAGIC.len() + size_of::<u32>() || &bytes[..KEY_MAGIC.len()] != KEY_MAGIC {
        return Err(StorageError::InvalidKeyFile);
    }
    let length_offset = KEY_MAGIC.len();
    let protected_length = u32::from_le_bytes(
        bytes[length_offset..length_offset + 4]
            .try_into()
            .map_err(|_| StorageError::InvalidKeyFile)?,
    ) as usize;
    let protected = &bytes[length_offset + 4..];
    if protected.len() != protected_length {
        return Err(StorageError::InvalidKeyFile);
    }
    let key = dpapi::unprotect(protected, DPAPI_ENTROPY).map_err(protection_error)?;
    if key.len() != KEY_BYTES {
        return Err(StorageError::InvalidKeyFile);
    }
    Ok(key)
}

pub(crate) fn random_key() -> Result<Zeroizing<Vec<u8>>> {
    let mut key = Zeroizing::new(vec![0_u8; KEY_BYTES]);
    // SAFETY: `key` is a live buffer and the length passed is exactly its size.
    let status = unsafe {
        BCryptGenRandom(
            null_mut(),
            key.as_mut_ptr(),
            key.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status < 0 {
        return Err(StorageError::DataProtection(status));
    }
    Ok(key)
}

/// Which of the stored keys the database opens with.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum KeyInUse {
    Current,
    Pending,
    /// The database is missing, empty or damaged, so nothing can be told.
    Neither,
}

/// Where the next key waits while the database changes to it.
pub(crate) fn pending_key_path(key_path: &Path) -> PathBuf {
    key_path.with_file_name(PENDING_KEY_FILE)
}

/// Store `key`, which the database is about to change to, beside the current key.
pub(crate) fn store_pending_key(key_path: &Path, key: &[u8]) -> Result<()> {
    write_key_file(&pending_key_path(key_path), key)
}

/// Finish or undo a key change that was cut short, by which key the database
/// opens with. Where that cannot tell, both files stay as they are. Until the
/// pending file is gone, [`key_file_in_use`] says which of the two counts.
pub(crate) fn settle_pending_key(key_path: &Path, database_path: &Path) -> Result<()> {
    let pending = pending_key_path(key_path);
    if !pending.try_exists()? {
        return Ok(());
    }
    match key_in_use(key_path, database_path)? {
        KeyInUse::Current => remove_file_if_present(&pending),
        KeyInUse::Pending => Ok(replace_file(&pending, key_path)?),
        KeyInUse::Neither => Ok(()),
    }
}

/// The file that holds the key the database opens with, without settling
/// anything on disk. Where nothing can be told, it is the current key's.
pub(crate) fn key_file_in_use(key_path: &Path, database_path: &Path) -> Result<PathBuf> {
    let pending = pending_key_path(key_path);
    if pending.try_exists()? && key_in_use(key_path, database_path)? == KeyInUse::Pending {
        return Ok(pending);
    }
    Ok(key_path.to_owned())
}

/// Settle a key change that was cut short, then say which file holds the key.
/// Settling only tidies up: a key file that is read-only or held by another
/// program can stop it, and the database opens all the same.
pub(crate) fn settled_key_file(key_path: &Path, database_path: &Path) -> Result<PathBuf> {
    if let Err(error) = settle_pending_key(key_path, database_path) {
        eprintln!("the change of the data key is not settled yet: {error}");
    }
    key_file_in_use(key_path, database_path)
}

/// Which stored key the database opens with.
pub(crate) fn key_in_use(key_path: &Path, database_path: &Path) -> Result<KeyInUse> {
    if !database_path.metadata().is_ok_and(|file| file.len() > 0) {
        return Ok(KeyInUse::Neither);
    }
    let mut unread = None;
    for (path, answer) in [
        (key_path.to_owned(), KeyInUse::Current),
        (pending_key_path(key_path), KeyInUse::Pending),
    ] {
        match load_key(&path) {
            Ok(key) => {
                if opens_with(database_path, &key)? {
                    return Ok(answer);
                }
            }
            // A file that is missing or torn opens nothing.
            Err(StorageError::InvalidKeyFile) => {}
            Err(StorageError::Io(error)) if error.kind() == ErrorKind::NotFound => {}
            // One that cannot be read just now may be the very key in use, so
            // nobody may take it for useless.
            Err(error) => unread = Some(error),
        }
    }
    match unread {
        Some(error) => Err(error),
        None => Ok(KeyInUse::Neither),
    }
}

fn write_key_file(path: &Path, key: &[u8]) -> Result<()> {
    let content = key_file_content(key)?;
    SideFile::create(new_key_path(path))?
        .write(&content)?
        .replace(path)?;
    Ok(())
}

/// Where a key file is written before it takes effect.
fn new_key_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".new.{}", std::process::id()));
    PathBuf::from(name)
}

/// Whether `name` is a key file that was being written when the process ended.
pub(crate) fn is_unfinished_key_file(name: &str) -> bool {
    name.strip_prefix(KEY_FILE)
        .map(|rest| rest.strip_prefix(".next").unwrap_or(rest))
        .and_then(|rest| rest.strip_prefix(".new."))
        .is_some_and(|process| !process.is_empty() && process.bytes().all(|b| b.is_ascii_digit()))
}

fn key_file_content(key: &[u8]) -> Result<Vec<u8>> {
    let protected = dpapi::protect(key, Some("Timelens local data key"), DPAPI_ENTROPY)
        .map_err(protection_error)?;
    let mut content = KEY_MAGIC.to_vec();
    content.extend_from_slice(&(protected.len() as u32).to_le_bytes());
    content.extend_from_slice(&protected);
    Ok(content)
}

fn protection_error(error: std::io::Error) -> StorageError {
    StorageError::DataProtection(error.raw_os_error().unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        database::open_encrypted,
        faults::{fail_at, failed},
        fixtures::contains_bytes,
    };
    use std::{fs::OpenOptions, os::windows::fs::OpenOptionsExt};

    #[test]
    fn the_key_file_does_not_show_the_key() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(KEY_FILE);
        let key = load_or_create_key(&path).unwrap();
        assert!(!contains_bytes(&fs::read(&path).unwrap(), &key));
        assert_eq!(*load_key(&path).unwrap(), *key);
    }

    /// A database that has `changed` to the second key or not yet, with both stored.
    fn changing(directory: &Path, changed: bool) -> (PathBuf, PathBuf, [Zeroizing<Vec<u8>>; 2]) {
        let key_path = directory.join(KEY_FILE);
        let database_path = directory.join("timelens.sqlite3");
        let keys = [
            load_or_create_key(&key_path).unwrap(),
            random_key().unwrap(),
        ];
        open_encrypted(&database_path, &keys[usize::from(changed)], false)
            .unwrap()
            .execute_batch("CREATE TABLE marker(id INTEGER) STRICT;")
            .unwrap();
        store_pending_key(&key_path, &keys[1]).unwrap();
        (key_path, database_path, keys)
    }

    #[test]
    fn the_key_the_database_opens_with_is_the_one_that_stays() {
        for changed in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let (key_path, database_path, keys) = changing(directory.path(), changed);
            let expected = &keys[usize::from(changed)];
            // Looking does not settle anything.
            let file = key_file_in_use(&key_path, &database_path).unwrap();
            assert_eq!(*load_key(&file).unwrap(), **expected);
            assert!(pending_key_path(&key_path).exists());
            settle_pending_key(&key_path, &database_path).unwrap();
            assert_eq!(*load_key(&key_path).unwrap(), **expected);
            assert!(!pending_key_path(&key_path).exists());
        }
    }

    #[test]
    fn a_pending_key_outlives_every_failure_to_adopt_it() {
        let directory = tempfile::tempdir().unwrap();
        let (key_path, database_path, keys) = changing(directory.path(), true);
        fail_at("replace_file");
        assert!(settle_pending_key(&key_path, &database_path).is_err());
        assert!(failed());
        assert_eq!(*load_key(&pending_key_path(&key_path)).unwrap(), *keys[1]);
        // Even with the current key file unreadable, the pending one is found.
        fs::write(&key_path, b"torn").unwrap();
        settle_pending_key(&key_path, &database_path).unwrap();
        assert_eq!(*load_key(&key_path).unwrap(), *keys[1]);
    }

    #[test]
    fn a_pending_key_that_cannot_be_read_just_now_is_not_taken_for_useless() {
        let directory = tempfile::tempdir().unwrap();
        let (key_path, database_path, keys) = changing(directory.path(), true);
        let pending = pending_key_path(&key_path);
        let held = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&pending)
            .unwrap();
        assert!(key_in_use(&key_path, &database_path).is_err());
        assert!(settle_pending_key(&key_path, &database_path).is_err());
        drop(held);
        assert_eq!(
            settled_key_file(&key_path, &database_path).unwrap(),
            key_path
        );
        assert_eq!(*load_key(&key_path).unwrap(), *keys[1]);
    }

    #[test]
    fn a_database_that_opens_with_neither_key_keeps_both() {
        let directory = tempfile::tempdir().unwrap();
        let (key_path, database_path, keys) = changing(directory.path(), false);
        for content in [&b"damaged beyond recognition"[..], b""] {
            fs::write(&database_path, content).unwrap();
            settle_pending_key(&key_path, &database_path).unwrap();
            assert_eq!(*load_key(&key_path).unwrap(), *keys[0]);
            assert_eq!(*load_key(&pending_key_path(&key_path)).unwrap(), *keys[1]);
        }
    }

    #[test]
    fn a_leftover_with_this_process_number_does_not_block_the_first_key() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(KEY_FILE);
        fs::write(new_key_path(&path), b"left by an earlier process").unwrap();
        let key = load_or_create_key(&path).unwrap();
        assert_eq!(*load_key(&path).unwrap(), *key);
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn an_interrupted_first_key_leaves_nothing_and_the_next_try_works() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(KEY_FILE);
        for point in ["side_file_written", "replace_file"] {
            fail_at(point);
            assert!(load_or_create_key(&path).is_err(), "{point}");
            assert!(failed(), "{point}");
            assert_eq!(
                fs::read_dir(directory.path()).unwrap().count(),
                0,
                "{point}"
            );
        }
        let key = load_or_create_key(&path).unwrap();
        assert_eq!(*load_key(&path).unwrap(), *key);
    }

    #[test]
    fn a_pending_key_that_cannot_be_stored_leaves_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(KEY_FILE);
        let old = load_or_create_key(&path).unwrap();
        for point in ["side_file_written", "replace_file"] {
            fail_at(point);
            assert!(matches!(
                store_pending_key(&path, &random_key().unwrap()),
                Err(StorageError::Io(_))
            ));
            assert!(failed(), "{point}");
            assert_eq!(*load_key(&path).unwrap(), *old, "{point}");
            assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
        }
    }

    #[test]
    fn only_half_written_key_files_look_unfinished() {
        for name in ["data-key.dpapi.new.7", "data-key.dpapi.next.new.1234"] {
            assert!(is_unfinished_key_file(name), "{name}");
        }
        for name in [
            KEY_FILE,
            PENDING_KEY_FILE,
            "data-key.dpapi.new.",
            "data-key.dpapi.new.old",
            "my-data-key.dpapi.new.7",
        ] {
            assert!(!is_unfinished_key_file(name), "{name}");
        }
    }
}
