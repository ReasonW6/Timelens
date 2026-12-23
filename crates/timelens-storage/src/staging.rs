//! Files and folders that take effect whole or not at all: they are written
//! beside the place they belong and move there only once complete and synced.
//! A [`SideFile`] or [`StageDir`] that a failure leaves unfinished is removed again.
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

use windows_sys::Win32::Storage::FileSystem::{
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};

use super::{
    Result, Storage,
    database::DATABASE_FILE,
    faults::fault,
    keys::{KEY_FILE, is_unfinished_key_file},
    relocation::owned_snapshot_name,
    snapshot_container::owned_container_name,
    wide,
};

// The names of the folders a dataset is put together in, in front of a random
// part. A process that ends midway leaves such a folder behind, and its
// `STAGE_MARKER` tells it from one the user made.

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

/// How long the random part of a stage's name is.
const STAGE_RANDOM_BYTES: usize = 6;

/// The random part of `name` when it has the shape of a stage's.
fn stage_random<'a>(name: &'a str, prefix: &str) -> Option<&'a str> {
    name.strip_prefix(prefix).filter(|random| {
        random.len() == STAGE_RANDOM_BYTES && random.bytes().all(|b| b.is_ascii_alphanumeric())
    })
}

/// The file in every stage that says it is one. The stage keeps it open for itself
/// alone, so nobody takes work that is still going on for left over, such as that
/// of another Windows user whose data is in the same folder.
pub(crate) const STAGE_MARKER: &str = "timelens-unfinished.txt";

/// What the marker says. It names its stage, so a folder renamed to be kept, or
/// one that has become a dataset, is no stage any more.
fn marker_text(stage: &str) -> String {
    format!("Timelens unfinished work v1\n{stage}\n")
}

fn open_marker(path: &Path, options: &mut OpenOptions) -> io::Result<File> {
    options.share_mode(0).open(path.join(STAGE_MARKER))
}

/// Remove the folder `stage` if it is a stage nobody works in any more. The
/// folders around it are the user's, so one that cannot be told for sure stays;
/// `false` means that it did, though it may be a copy of the data.
fn remove_left_stage(stage: &Path, name: &str) -> io::Result<bool> {
    let marker = match open_marker(stage, OpenOptions::new().read(true)) {
        Ok(marker) => marker,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // One that cannot be read may be a copy too.
            let may_be_a_copy = match stage_random(name, RESTORE_STAGE_PREFIX) {
                Some(random) if looks_random(random) => {
                    if holds_only_a_restore(stage)? {
                        fs::remove_dir_all(stage)?;
                        eprintln!("removed what an earlier version left: {}", stage.display());
                    }
                    false
                }
                // Somebody may have named it, so only they can tell.
                Some(_) => holds_only_a_restore(stage).unwrap_or(true),
                // Nor did a move or a recovery of an earlier version leave a marker.
                None => holds_a_dataset(stage).unwrap_or(true),
            };
            if may_be_a_copy {
                eprintln!(
                    "this may be a copy of the data that an earlier version left, and is not removed: {}",
                    stage.display()
                );
                return Ok(false);
            }
            return Ok(true);
        }
        Err(error) => return Err(error),
    };
    let mut text = String::new();
    // Read as text, anything else is somebody's own file.
    if (&marker).take(1024).read_to_string(&mut text).is_err() || text != marker_text(name) {
        return Ok(true);
    }
    clear_stage(stage)?;
    drop(marker);
    fs::remove_file(stage.join(STAGE_MARKER))?;
    fs::remove_dir(stage)?;
    eprintln!("removed unfinished work: {}", stage.display());
    Ok(true)
}

/// Remove everything in `stage` but its marker, which goes last: a stage that can
/// only be removed in part is still one.
fn clear_stage(stage: &Path) -> io::Result<()> {
    let mut result = Ok(());
    for entry in fs::read_dir(stage)? {
        let entry = entry?;
        if entry.file_name() == STAGE_MARKER {
            continue;
        }
        result = result.and(if entry.file_type()?.is_dir() {
            fs::remove_dir_all(entry.path())
        } else {
            fs::remove_file(entry.path())
        });
    }
    result
}

/// Whether six letters and digits read as made at random and not as a word, a
/// year and month or a numbered name. About a quarter of the random ones do not
/// either; those stay, and the log says where.
fn looks_random(random: &str) -> bool {
    let changes = random
        .as_bytes()
        .windows(2)
        .filter(|pair| {
            pair[0].is_ascii_digit() != pair[1].is_ascii_digit()
                || (pair[0].is_ascii_lowercase() && pair[1].is_ascii_uppercase())
        })
        .count();
    changes >= 2
}

/// Whether a folder without a marker holds what a restore of an earlier version
/// unpacked and nothing else. A dataset that was ever opened, and so a copy
/// somebody made of one, also has its collection policy.
fn holds_only_a_restore(stage: &Path) -> io::Result<bool> {
    let mut any = false;
    for entry in fs::read_dir(stage)? {
        let entry = entry?;
        let (name, kind) = (entry.file_name(), entry.file_type()?);
        let ours = match name.to_str() {
            Some("snapshots") if kind.is_dir() => {
                let mut images = fs::read_dir(entry.path())?;
                images.try_fold(true, |ours, image| {
                    let image = image?;
                    let file = image.file_type()?.is_file();
                    Ok::<_, io::Error>(
                        ours && file
                            && image.file_name().to_str().is_some_and(|name| {
                                owned_snapshot_name(name) || owned_container_name(name)
                            }),
                    )
                })?
            }
            Some(name) if kind.is_file() => {
                name == KEY_FILE
                    || name
                        .strip_prefix(DATABASE_FILE)
                        .is_some_and(|rest| matches!(rest, "" | "-wal" | "-shm" | "-journal"))
            }
            _ => false,
        };
        if !ours {
            return Ok(false);
        }
        any = true;
    }
    Ok(any)
}

/// Whether a folder has any part of a dataset in it, however far its copy got.
fn holds_a_dataset(stage: &Path) -> io::Result<bool> {
    for entry in fs::read_dir(stage)? {
        let name = entry?.file_name();
        if name == DATABASE_FILE || name == KEY_FILE || name == "snapshots" {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the disk or share the full path `path` is on is there just now.
fn disk_is_connected(path: &Path) -> bool {
    path.ancestors().last().is_some_and(Path::exists)
}

impl Storage {
    /// Remove what a process that ended midway left unfinished directly inside
    /// `directory`: folders a restore, a move or a recovery put a dataset together
    /// in, which hold a whole copy with its key, and half-written key files. Work
    /// that is still going on is left alone. An error names the first thing that could
    /// not be removed, after trying all of them.
    ///
    /// Returns where a copy of the data may still be, which only the user can look
    /// into: folders that may be one of these or their own, or `directory` itself while
    /// its disk is not connected.
    pub fn remove_unfinished_work(directory: &Path) -> io::Result<Vec<PathBuf>> {
        let (left, failed) = clean_directory(directory);
        match failed.into_iter().next() {
            Some((path, error)) => Err(io::Error::new(
                error.kind(),
                format!("{}: {error}", path.display()),
            )),
            None => Ok(left),
        }
    }

    /// Like `remove_unfinished_work`, in a directory that others use too: what cannot
    /// be removed there is no failure, but among what it returns.
    pub fn try_remove_unfinished_work(directory: &Path) -> Vec<PathBuf> {
        let (mut left, failed) = clean_directory(directory);
        left.extend(failed.into_iter().map(|(path, _)| path));
        left
    }
}

/// What `Storage::remove_unfinished_work` does: where a copy may still be, and what
/// could not be removed or looked into.
fn clean_directory(directory: &Path) -> (Vec<PathBuf>, Vec<(PathBuf, io::Error)>) {
    let mut left = Vec::new();
    let mut failed = Vec::new();
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if !disk_is_connected(directory) => {
            eprintln!("{} is not connected: {error}", directory.display());
            left.push(directory.to_owned());
            return (left, failed);
        }
        Err(error) => {
            if error.kind() != io::ErrorKind::NotFound {
                failed.push((directory.to_owned(), error));
            }
            return (left, failed);
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            // Windows could answer every further read the same way.
            Err(error) => {
                failed.push((directory.to_owned(), error));
                break;
            }
        };
        let name = entry.file_name();
        // Links are neither, so nothing outside the folder is ever followed.
        let (Some(name), Ok(kind)) = (name.to_str(), entry.file_type()) else {
            continue;
        };
        let removed = if kind.is_dir()
            && STAGE_PREFIXES
                .iter()
                .any(|prefix| stage_random(name, prefix).is_some())
        {
            remove_left_stage(&entry.path(), name).map(|settled| {
                if !settled {
                    left.push(entry.path());
                }
            })
        } else if kind.is_file() && is_unfinished_key_file(name) {
            fs::remove_file(entry.path())
        } else {
            continue;
        };
        if let Err(error) = removed {
            failed.push((entry.path(), error));
        }
    }
    (left, failed)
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
pub(crate) struct StageDir {
    path: PathBuf,
    /// Open for as long as the folder is a stage.
    marker: Option<File>,
}

impl StageDir {
    pub(crate) fn new(parent: &Path, prefix: &str) -> Result<Self> {
        let folder = tempfile::Builder::new()
            .prefix(prefix)
            .rand_bytes(STAGE_RANDOM_BYTES)
            .tempdir_in(parent)?;
        let name = folder.path().file_name().unwrap_or_default();
        let text = marker_text(&name.to_string_lossy());
        let mut marker = open_marker(
            folder.path(),
            OpenOptions::new().write(true).create_new(true),
        )?;
        marker.write_all(text.as_bytes())?;
        marker.sync_all()?;
        Ok(Self {
            path: folder.keep(),
            marker: Some(marker),
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Move everything the stage holds into the existing folder `destination`. A
    /// failed move puts back what had moved so the stage cleans up as one piece.
    pub(crate) fn move_contents_into(&self, destination: &Path) -> Result<()> {
        let stage = self.path();
        let names = fs::read_dir(stage)?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .filter(|name| !matches!(name, Ok(name) if name == STAGE_MARKER))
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
    pub(crate) fn become_directory(mut self, destination: &Path) -> Result<()> {
        fault("rename_stage")?;
        // Windows renames no folder with an open file in it. Closed, the marker still
        // names the stage, so it says nothing about the folder under its new name.
        self.marker = None;
        fs::rename(&self.path, destination)?;
        let _ = fs::remove_file(destination.join(STAGE_MARKER));
        Ok(())
    }
}

impl Drop for StageDir {
    fn drop(&mut self) {
        // What cannot be removed now keeps its marker, and the next start tries again.
        if clear_stage(&self.path).is_ok() {
            self.marker = None;
            let _ = fs::remove_file(self.path.join(STAGE_MARKER));
            let _ = fs::remove_dir(&self.path);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::faults::{fail_after, fail_at, failed};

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
        assert_eq!(names(stage.path()), ["a", "b", "c", STAGE_MARKER]);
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

    /// A stage as a process that ends midway leaves it, with a dataset in it.
    pub(crate) fn left_stage(parent: &Path, prefix: &str) -> PathBuf {
        let mut stage = StageDir::new(parent, prefix).unwrap();
        fs::write(stage.path().join(DATABASE_FILE), b"data").unwrap();
        fs::create_dir(stage.path().join("snapshots")).unwrap();
        stage.marker = None;
        let path = stage.path.clone();
        std::mem::forget(stage);
        path
    }

    fn sorted(mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
        paths.sort();
        paths
    }

    /// Open the file at `path` as a program does that shares it with nobody.
    pub(crate) fn open_alone(path: &Path) -> File {
        OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(path)
            .unwrap()
    }

    #[test]
    fn unfinished_work_is_removed_and_nothing_that_only_looks_like_it() {
        let directory = tempfile::tempdir().unwrap();
        for prefix in STAGE_PREFIXES {
            left_stage(directory.path(), prefix);
        }
        for name in ["data-key.dpapi.new.41", "data-key.dpapi.next.new.41"] {
            fs::write(directory.path().join(name), b"key").unwrap();
        }
        // Folders of the user's own, whose names fit by chance or by design.
        for name in [
            "timelens-move-202612",
            "timelens-move-a1B2c3",
            "timelens-move-my-old-folder",
            "timelens-recovered-backup",
            "timelens-restore-",
        ] {
            fs::create_dir(directory.path().join(name)).unwrap();
            fs::write(directory.path().join(name).join(KEY_FILE), b"key").unwrap();
        }
        // A stage somebody renamed to keep.
        fs::rename(
            left_stage(directory.path(), RESTORE_STAGE_PREFIX),
            directory.path().join("timelens-restore-k3Ep1t"),
        )
        .unwrap();
        for name in [
            "data-key.dpapi",
            "data-key.dpapi.new.mine",
            "data-key.dpapi.next",
            "timelens-move-abcdef",
        ] {
            fs::write(directory.path().join(name), b"kept").unwrap();
        }
        // Three could be from an earlier version, which left no marker in them.
        fs::create_dir(directory.path().join("timelens-move-d4E5f6")).unwrap();
        assert_eq!(
            sorted(Storage::remove_unfinished_work(directory.path()).unwrap()),
            [
                "timelens-move-202612",
                "timelens-move-a1B2c3",
                "timelens-recovered-backup"
            ]
            .map(|name| directory.path().join(name))
        );
        fs::remove_dir(directory.path().join("timelens-move-d4E5f6")).unwrap();
        assert_eq!(
            names(directory.path()),
            [
                "data-key.dpapi",
                "data-key.dpapi.new.mine",
                "data-key.dpapi.next",
                "timelens-move-202612",
                "timelens-move-a1B2c3",
                "timelens-move-abcdef",
                "timelens-move-my-old-folder",
                "timelens-recovered-backup",
                "timelens-restore-",
                "timelens-restore-k3Ep1t",
            ]
        );
        assert_eq!(
            Storage::remove_unfinished_work(&directory.path().join("missing")).unwrap(),
            [""; 0].map(PathBuf::from)
        );
    }

    #[test]
    fn a_restore_an_earlier_version_left_is_removed_and_a_copy_of_a_dataset_is_not() {
        let directory = tempfile::tempdir().unwrap();
        let make = |name: &str, extra: Option<&str>| {
            let folder = directory.path().join(name);
            fs::create_dir_all(folder.join("snapshots")).unwrap();
            for file in [
                DATABASE_FILE,
                "timelens.sqlite3-wal",
                KEY_FILE,
                "snapshots/0123456789abcdef0123456789abcdef.tlsday",
            ]
            .into_iter()
            .chain(extra)
            {
                fs::write(folder.join(file), b"data").unwrap();
            }
        };
        make("timelens-restore-a1B2c3", None);
        let kept = [
            // Names a person gives, whatever is inside.
            ("timelens-restore-202612", None),
            ("timelens-restore-Monday", None),
            ("timelens-restore-backup", None),
            ("timelens-restore-data01", None),
            // Anything a restore never unpacked.
            (
                "timelens-restore-x9Yz1a",
                Some(timelens_ipc::privacy::POLICY_FILE),
            ),
            ("timelens-restore-x9Yz1b", Some("notes.txt")),
            ("timelens-restore-x9Yz1c", Some("snapshots/holiday.png")),
        ];
        for (name, extra) in kept {
            make(name, extra);
        }
        // The first four hold what a restore does, so the user hears of them.
        assert_eq!(
            sorted(Storage::remove_unfinished_work(directory.path()).unwrap()),
            [0, 1, 2, 3].map(|kept_as| directory.path().join(kept[kept_as].0))
        );
        assert_eq!(names(directory.path()), kept.map(|(name, _)| name));
        for (name, _) in kept {
            assert!(directory.path().join(name).join(DATABASE_FILE).exists());
        }
    }

    #[test]
    fn a_folder_without_a_marker_that_cannot_be_read_may_be_a_copy() {
        let directory = tempfile::tempdir().unwrap();
        let folders = ["timelens-recovered-a1B2c3", "timelens-restore-backup"]
            .map(|name| directory.path().join(name));
        for folder in &folders {
            fs::create_dir_all(folder.join("snapshots")).unwrap();
        }
        // FILE_FLAG_BACKUP_SEMANTICS, which opens a folder.
        let _held = [&folders[0], &folders[1].join("snapshots")].map(|folder| {
            OpenOptions::new()
                .read(true)
                .share_mode(0)
                .custom_flags(0x0200_0000)
                .open(folder)
                .unwrap()
        });
        assert_eq!(
            sorted(Storage::try_remove_unfinished_work(directory.path())),
            folders
        );
    }

    #[test]
    fn work_that_is_still_going_on_is_left_alone() {
        let directory = tempfile::tempdir().unwrap();
        let stage = StageDir::new(directory.path(), RESTORE_STAGE_PREFIX).unwrap();
        fs::write(stage.path().join(DATABASE_FILE), b"data").unwrap();
        assert!(Storage::remove_unfinished_work(directory.path()).is_err());
        assert!(stage.path().join(DATABASE_FILE).exists());
        drop(stage);
        assert_eq!(names(directory.path()), [""; 0]);
    }

    #[test]
    fn a_stage_that_can_only_be_removed_in_part_is_removed_later() {
        let directory = tempfile::tempdir().unwrap();
        let path = left_stage(directory.path(), RECOVERED_STAGE_PREFIX);
        let held = open_alone(&path.join(DATABASE_FILE));
        assert!(Storage::remove_unfinished_work(directory.path()).is_err());
        assert_eq!(names(&path), [STAGE_MARKER, DATABASE_FILE]);
        drop(held);
        assert!(
            Storage::remove_unfinished_work(directory.path())
                .unwrap()
                .is_empty()
        );
        assert_eq!(names(directory.path()), [""; 0]);
    }

    #[test]
    fn a_disk_that_is_not_connected_is_not_taken_for_clean() {
        let missing = (b'D'..=b'Z')
            .rev()
            .map(|letter| format!("{}:\\", char::from(letter)))
            .find(|root| !Path::new(root).exists())
            .unwrap();
        for directory in [missing.clone(), format!("{missing}Timelens")] {
            assert_eq!(
                Storage::remove_unfinished_work(Path::new(&directory)).unwrap(),
                [PathBuf::from(&directory)]
            );
        }
    }
}
