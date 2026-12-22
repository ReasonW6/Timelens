//! Files and folders that take effect whole or not at all: they are written
//! beside the place they belong and move there only once complete and synced.
//! A [`SideFile`] or [`StageDir`] that a failure leaves unfinished is removed again.
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use tempfile::TempDir;
use windows_sys::Win32::Storage::FileSystem::{
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};

use super::{Result, Storage, faults::fault, keys::is_unfinished_key_file, wide};

// The names of the folders a dataset is put together in, in front of a random
// part. A process that ends midway leaves such a folder behind.

/// A restore's unpacked backup, beside the data directory or in the control
/// directory, until it is checked and installed.
pub(crate) const RESTORE_STAGE_PREFIX: &str = "timelens-restore-";
/// The copy a relocation checks, inside its destination.
pub(crate) const MOVE_STAGE_PREFIX: &str = "timelens-move-";
/// The working copy a recovery reads the damaged dataset from.
pub(crate) const RECOVERY_READ_PREFIX: &str = "timelens-recovery-read-";
/// The dataset a recovery rebuilds, beside its destination.
pub(crate) const RECOVERED_STAGE_PREFIX: &str = "timelens-recovered-";

const STAGE_PREFIXES: &[&str] = &[
    RESTORE_STAGE_PREFIX,
    MOVE_STAGE_PREFIX,
    RECOVERY_READ_PREFIX,
    RECOVERED_STAGE_PREFIX,
];

/// Whether `name` is one of these folders. The parent is often a folder of the
/// user's, so only the exact shape of a name made here counts.
fn is_stage_name(name: &str) -> bool {
    STAGE_PREFIXES.iter().any(|prefix| {
        name.strip_prefix(prefix).is_some_and(|random| {
            random.len() == STAGE_RANDOM_BYTES && random.bytes().all(|b| b.is_ascii_alphanumeric())
        })
    })
}

/// How long the random part of a stage's name is.
const STAGE_RANDOM_BYTES: usize = 6;

impl Storage {
    /// Remove what a process that ended midway left unfinished directly inside
    /// `directory`: folders a restore, a move or a recovery put a dataset together
    /// in, which hold a whole copy with its key, and half-written key files. Only
    /// for when no such work can be running. Returns whether all of it is gone.
    pub fn remove_unfinished_work(directory: &Path) -> bool {
        let entries = match fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) => return error.kind() == io::ErrorKind::NotFound,
        };
        let mut gone = true;
        for entry in entries {
            let Ok(entry) = entry else {
                gone = false;
                continue;
            };
            let name = entry.file_name();
            // Links are neither, so nothing outside the folder is ever followed.
            let (Some(name), Ok(kind)) = (name.to_str(), entry.file_type()) else {
                continue;
            };
            let removed = if kind.is_dir() && is_stage_name(name) {
                fs::remove_dir_all(entry.path())
            } else if kind.is_file() && is_unfinished_key_file(name) {
                fs::remove_file(entry.path())
            } else {
                continue;
            };
            gone &= removed.is_ok();
        }
        gone
    }
}

/// How much is copied at a time. The tests copy small datasets, so theirs is small
/// enough for an interruption after one chunk to leave a file half written.
const COPY_CHUNK_BYTES: usize = if cfg!(test) { 4096 } else { 1 << 20 };

/// A file being written beside the one it will replace.
pub(crate) struct SideFile {
    // Closes before `path` removes it, as fields drop in order.
    file: File,
    path: SyncedFile,
}

/// A side file that is complete and on disk. Dropped before it replaces its
/// destination, it is removed.
pub(crate) struct SyncedFile(PathBuf);

impl SideFile {
    /// Start a side file at `path`, over one an interrupted run left there.
    pub(crate) fn create(path: PathBuf) -> io::Result<Self> {
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)?;
        Ok(Self {
            file,
            path: SyncedFile(path),
        })
    }

    /// Write `bytes` as the file's whole content.
    pub(crate) fn write(mut self, bytes: &[u8]) -> io::Result<SyncedFile> {
        self.file.write_all(bytes)?;
        self.sync()
    }

    fn sync(self) -> io::Result<SyncedFile> {
        fault("side_file_written")?;
        self.file.sync_all()?;
        Ok(self.path)
    }
}

impl SyncedFile {
    /// Move the file over `destination`, flushed to disk before returning. A
    /// failure leaves `destination` as it was.
    pub(crate) fn replace(self, destination: &Path) -> io::Result<()> {
        replace_file(&self.0, destination)
    }
}

/// Move the synced file `source` over `destination`, flushed to disk before
/// returning. A failure leaves both as they were.
pub(crate) fn replace_file(source: &Path, destination: &Path) -> io::Result<()> {
    fault("replace_file")?;
    let source = wide(source);
    let target = wide(destination);
    // SAFETY: Both paths are NUL-terminated wide strings that live until the call returns.
    if unsafe {
        MoveFileExW(
            source.as_ptr(),
            target.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

impl Drop for SyncedFile {
    fn drop(&mut self) {
        // Once it replaced its destination, nothing is left under this name.
        let _ = fs::remove_file(&self.0);
    }
}

/// Where a copy is written before it replaces `destination`.
pub(crate) fn partial_path(destination: &Path) -> PathBuf {
    let mut name = destination.as_os_str().to_owned();
    name.push(".partial");
    PathBuf::from(name)
}

/// Copy `source` over `destination` so that `destination` is either untouched or
/// the whole, synced copy.
pub(crate) fn copy_atomically(source: &Path, destination: &Path) -> Result<()> {
    let mut side = SideFile::create(partial_path(destination))?;
    copy_into(source, &mut side.file, &mut |_| {})?;
    side.sync()?.replace(destination)?;
    Ok(())
}

/// Copy `source` to `destination` directly, as into a folder that is itself a
/// stage. `copied` hears of the bytes as they are written.
pub(crate) fn copy_and_sync(
    source: &Path,
    destination: &Path,
    copied: &mut dyn FnMut(u64),
) -> Result<()> {
    let mut target = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(destination)?;
    copy_into(source, &mut target, copied)?;
    target.sync_all()?;
    Ok(())
}

/// Copy in chunks so a large database still reports progress as it goes.
fn copy_into(source: &Path, target: &mut File, copied: &mut dyn FnMut(u64)) -> Result<()> {
    let mut source = File::open(source)?;
    let mut buffer = vec![0_u8; COPY_CHUNK_BYTES];
    loop {
        let read = source.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        target.write_all(&buffer[..read])?;
        copied(read as u64);
        fault("chunk_copied")?;
    }
    Ok(())
}

/// Write a file that must not exist yet, synced to disk. What a failure leaves of
/// it stays, unless it is inside a stage and goes with that.
pub(crate) fn write_new_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

pub(crate) fn remove_file_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// A folder a dataset is put together in before it moves to its place. It is
/// removed when dropped, with whatever it still holds.
pub(crate) struct StageDir(TempDir);

impl StageDir {
    pub(crate) fn new(parent: &Path, prefix: &str) -> Result<Self> {
        Ok(Self(
            tempfile::Builder::new()
                .prefix(prefix)
                .rand_bytes(STAGE_RANDOM_BYTES)
                .tempdir_in(parent)?,
        ))
    }

    pub(crate) fn path(&self) -> &Path {
        self.0.path()
    }

    /// Move everything the stage holds into the existing folder `destination`. A
    /// failed move puts back what had moved so the stage cleans up as one piece.
    pub(crate) fn move_contents_into(&self, destination: &Path) -> Result<()> {
        let stage = self.path();
        let names = fs::read_dir(stage)?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<io::Result<Vec<_>>>()?;
        for (index, name) in names.iter().enumerate() {
            let moved = fault("move_stage_entry")
                .and_then(|()| fs::rename(stage.join(name), destination.join(name)));
            if let Err(error) = moved {
                for moved in names[..index].iter().rev() {
                    let _ = fs::rename(destination.join(moved), stage.join(moved));
                }
                return Err(error.into());
            }
        }
        Ok(())
    }

    /// Turn the stage itself into the folder `destination`, which must not exist.
    pub(crate) fn become_directory(self, destination: &Path) -> Result<()> {
        fault("rename_stage")?;
        fs::rename(self.path(), destination)?;
        // Nothing is left under the stage's own name to remove.
        let _ = self.0.keep();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::faults::{fail_after, fail_at, failed};
    use std::os::windows::fs::OpenOptionsExt;

    fn names(directory: &Path) -> Vec<String> {
        let mut names = fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect::<Vec<_>>();
        names.sort();
        names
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
    fn an_interrupted_replacement_keeps_the_old_file_and_no_side_file() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source");
        let destination = directory.path().join("destination");
        // More than one chunk, so the first interruption is half way through.
        let content = vec![7_u8; COPY_CHUNK_BYTES + 1];
        fs::write(&source, &content).unwrap();
        fs::write(&destination, b"old").unwrap();
        for point in ["chunk_copied", "side_file_written", "replace_file"] {
            fail_at(point);
            assert!(copy_atomically(&source, &destination).is_err(), "{point}");
            assert!(failed(), "{point}");
            assert_eq!(fs::read(&destination).unwrap(), b"old", "{point}");
            assert_eq!(names(directory.path()), ["destination", "source"]);
        }
        // Windows itself refuses while another program holds the destination.
        let held = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&destination)
            .unwrap();
        assert!(copy_atomically(&source, &destination).is_err());
        drop(held);
        assert_eq!(fs::read(&destination).unwrap(), b"old");
        assert_eq!(names(directory.path()), ["destination", "source"]);

        copy_atomically(&source, &destination).unwrap();
        assert_eq!(fs::read(&destination).unwrap(), content);
        assert_eq!(names(directory.path()), ["destination", "source"]);
    }

    #[test]
    fn a_side_file_replaces_a_leftover() {
        let directory = tempfile::tempdir().unwrap();
        let side = directory.path().join("side");
        let destination = directory.path().join("destination");
        fs::write(&side, b"left over and longer").unwrap();
        SideFile::create(side)
            .unwrap()
            .write(b"new")
            .unwrap()
            .replace(&destination)
            .unwrap();
        assert_eq!(fs::read(&destination).unwrap(), b"new");
        assert_eq!(names(directory.path()), ["destination"]);
    }

    #[test]
    fn a_stage_that_cannot_move_whole_is_put_back_and_removed() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("destination");
        fs::create_dir(&destination).unwrap();
        let stage = StageDir::new(directory.path(), "stage-").unwrap();
        for name in ["a", "b", "c"] {
            fs::write(stage.path().join(name), name).unwrap();
        }
        fail_after("move_stage_entry", 2);
        assert!(stage.move_contents_into(&destination).is_err());
        assert!(failed());
        assert_eq!(names(&destination), [""; 0]);
        assert_eq!(names(stage.path()), ["a", "b", "c"]);
        drop(stage);
        assert_eq!(names(directory.path()), ["destination"]);
    }

    #[test]
    fn a_stage_becomes_its_destination_or_is_removed() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("destination");
        let staged = || {
            let stage = StageDir::new(directory.path(), "stage-").unwrap();
            fs::write(stage.path().join("a"), b"a").unwrap();
            stage
        };
        fail_at("rename_stage");
        assert!(staged().become_directory(&destination).is_err());
        assert!(failed());
        assert_eq!(names(directory.path()), [""; 0]);
        staged().become_directory(&destination).unwrap();
        assert_eq!(names(directory.path()), ["destination"]);
        assert_eq!(names(&destination), ["a"]);
    }

    #[test]
    fn unfinished_work_is_removed_and_nothing_that_only_looks_like_it() {
        let directory = tempfile::tempdir().unwrap();
        let make = |name: &str| {
            let folder = directory.path().join(name);
            fs::create_dir(&folder).unwrap();
            fs::write(folder.join("data-key.dpapi"), b"key").unwrap();
        };
        for prefix in STAGE_PREFIXES {
            // Left behind the way a process that ends leaves it.
            let stage = StageDir::new(directory.path(), prefix).unwrap();
            fs::write(stage.path().join("timelens.sqlite3"), b"data").unwrap();
            let _ = stage.0.keep();
        }
        for name in ["data-key.dpapi.new.41", "data-key.dpapi.next.new.41"] {
            fs::write(directory.path().join(name), b"key").unwrap();
        }
        let kept = [
            "data-key.dpapi",
            "data-key.dpapi.new.mine",
            "data-key.dpapi.next",
            "timelens-move-abcdef",
            "timelens-move-my-old-folder",
            "timelens-restore-",
        ];
        for name in kept {
            if name.starts_with("timelens-move-my") || name.ends_with('-') {
                make(name);
            } else {
                // A file named like a stage is not one.
                fs::write(directory.path().join(name), b"kept").unwrap();
            }
        }
        assert!(Storage::remove_unfinished_work(directory.path()));
        assert_eq!(names(directory.path()), kept);
        assert!(Storage::remove_unfinished_work(
            &directory.path().join("missing")
        ));
    }
}
