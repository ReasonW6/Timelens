//! Writing files in a directory that another, less trusted process can change.
//! A link planted under a name this process uses must not turn its write into a
//! write to the file the link stands for, which matters most to the elevated
//! collector: it writes where the signed-in user can.

use std::{
    fs::{self, File, OpenOptions},
    io,
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::Path,
};

use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
    GetFileInformationByHandle,
};

/// Whether `file` goes by one name only and is no link itself. Open it with
/// `FILE_FLAG_OPEN_REPARSE_POINT` and without truncating, and ask before writing.
pub fn is_plain_file(file: &File) -> io::Result<bool> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `file` keeps the handle open for the duration of the call, and `info` is a live out value.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0 && info.nNumberOfLinks == 1)
}

/// Creates `path` as a new file. What had that name is removed first, which for
/// a link removes the name alone; losing the name to someone else again fails.
pub fn create_anew(path: &Path) -> io::Result<File> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn a_planted_hard_link_is_told_apart_and_never_written_through() {
        let directory = std::env::temp_dir().join(format!("timelens-plain-{}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        let target = directory.join("target.txt");
        let planted = directory.join("planted.txt");
        fs::write(&target, "kept").unwrap();
        assert!(is_plain_file(&File::open(&target).unwrap()).unwrap());
        fs::hard_link(&target, &planted).unwrap();
        assert!(!is_plain_file(&File::open(&planted).unwrap()).unwrap());

        let mut file = create_anew(&planted).unwrap();
        file.write_all(b"written").unwrap();
        assert!(is_plain_file(&file).unwrap());
        drop(file);
        assert_eq!(fs::read(&target).unwrap(), b"kept");
        assert_eq!(fs::read(&planted).unwrap(), b"written");
        // An ordinary file left from before is replaced as well.
        drop(create_anew(&planted).unwrap());
        assert!(fs::read(&planted).unwrap().is_empty());
        fs::remove_dir_all(&directory).unwrap();
    }
}
