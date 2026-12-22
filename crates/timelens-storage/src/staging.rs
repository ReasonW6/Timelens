//! Files and folders that take effect whole or not at all: they are written
//! beside the place they belong and move there only once complete and synced.
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};

use windows_sys::Win32::Storage::FileSystem::{
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};

use super::{Result, wide};

pub(crate) fn copy_and_sync(source: &Path, destination: &Path) -> Result<()> {
    let mut source = File::open(source)?;
    let mut destination = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(destination)?;
    io::copy(&mut source, &mut destination)?;
    destination.sync_all()?;
    Ok(())
}

/// Where a copy is written before it replaces `destination`.
pub(crate) fn partial_path(destination: &Path) -> PathBuf {
    let mut name = destination.as_os_str().to_owned();
    name.push(".partial");
    PathBuf::from(name)
}

/// Copy `source` over `destination` so that `destination` is either untouched or
/// the whole, synced copy: the copy goes to a side file that replaces it only
/// once complete. A copy cut short leaves only the side file, which is removed.
pub(crate) fn copy_atomically(source: &Path, destination: &Path) -> Result<()> {
    let partial = partial_path(destination);
    let copied = copy_and_sync(source, &partial).and_then(|()| replace_file(&partial, destination));
    if copied.is_err() {
        let _ = fs::remove_file(&partial);
    }
    copied
}

/// Move `from` over `to`, flushed to disk before returning.
pub(crate) fn replace_file(from: &Path, to: &Path) -> Result<()> {
    let source = wide(from);
    let destination = wide(to);
    // SAFETY: Both paths are NUL-terminated wide strings that live until the call returns.
    if unsafe {
        MoveFileExW(
            source.as_ptr(),
            destination.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    } == 0
    {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

pub(crate) fn remove_file_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn write_new_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

/// Copy in chunks so a large database still reports progress as it goes.
pub(crate) fn copy_counted(
    source: &Path,
    destination: &Path,
    copied: &mut dyn FnMut(u64),
) -> Result<()> {
    use std::io::{Read, Write};
    let mut source = File::open(source)?;
    let mut target = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(destination)?;
    let mut buffer = vec![0_u8; 1 << 20];
    loop {
        let read = source.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        target.write_all(&buffer[..read])?;
        copied(read as u64);
    }
    target.sync_all()?;
    Ok(())
}

/// Move the verified copy out of its staging folder into the destination. A
/// failed move puts back what had moved so the stage cleans up as one piece.
pub(crate) fn adopt_stage(stage: &Path, destination: &Path) -> Result<()> {
    let names = fs::read_dir(stage)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<std::io::Result<Vec<_>>>()?;
    for (index, name) in names.iter().enumerate() {
        if let Err(error) = fs::rename(stage.join(name), destination.join(name)) {
            for moved in names[..index].iter().rev() {
                let _ = fs::rename(destination.join(moved), stage.join(moved));
            }
            return Err(error.into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
