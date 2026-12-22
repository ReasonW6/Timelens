//! Who is at the other end of the collector pipe. What these checks prove, and
//! what they cannot, is in ADR 0005.

use std::{
    ffi::{OsString, c_void},
    mem::size_of,
    os::windows::ffi::OsStringExt,
    path::{Path, PathBuf},
    ptr::null_mut,
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

use windows_sys::Win32::{
    Globalization::{CSTR_EQUAL, CompareStringOrdinal},
    Security::{
        Authorization::ConvertSidToStringSidW, GetTokenInformation, TOKEN_ELEVATION,
        TOKEN_ELEVATION_TYPE, TOKEN_INFORMATION_CLASS, TOKEN_QUERY, TOKEN_USER, TokenElevation,
        TokenElevationType, TokenElevationTypeLimited, TokenUser,
    },
    Storage::FileSystem::GetLongPathNameW,
    System::{
        RemoteDesktop::ProcessIdToSessionId,
        Threading::{
            OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
            QueryFullProcessImageNameW,
        },
    },
};

use crate::{
    HandshakeReport, IpcError, PeerVerification, Result,
    windows::{LocalAllocation, OwnedHandle, last_os_error, wide},
};

/// The elevated collector lives in a protected directory apart from the
/// user-chosen installation directory; each side learns the other's directory from
/// an administrator-owned task definition.
static TRUSTED_PEER_DIRECTORY: OnceLock<PathBuf> = OnceLock::new();
static ELEVATED_PEER_ONLY: AtomicBool = AtomicBool::new(false);

/// Accept only peers from `directory`, instead of this executable's own
/// directory. Set once at startup, before any handshake.
pub fn trust_peer_directory(directory: &Path) -> Result<()> {
    let directory = without_verbatim_prefix(&directory.canonicalize()?);
    TRUSTED_PEER_DIRECTORY.set(directory).map_err(|_| {
        IpcError::PeerAuthentication("the trusted peer directory is already set".to_owned())
    })
}

/// Whether this process has the ordinary half of an administrator's token pair,
/// so that a task with the highest privileges would run elevated instead.
pub fn has_elevated_counterpart() -> Result<bool> {
    Ok(OwnIdentity::current()?.has_elevated_counterpart)
}

/// Accept only an elevated peer, because its task runs with the highest
/// privileges. That elevates it only for a user who has an elevated token at all:
/// for a standard user the same task runs unelevated, so nothing more is asked of
/// the peer then. Returns whether the requirement applies. Set at startup, before
/// any handshake.
pub fn require_elevated_peer() -> Result<bool> {
    let applies = has_elevated_counterpart()?;
    ELEVATED_PEER_ONLY.store(applies, Ordering::Relaxed);
    Ok(applies)
}

/// What this process compares its peers with. None of it changes while it runs.
pub(crate) struct OwnIdentity {
    pub(crate) session_id: u32,
    pub(crate) sid: String,
    directory: PathBuf,
    /// The user is an administrator whose ordinary token this process has.
    has_elevated_counterpart: bool,
}

impl OwnIdentity {
    pub(crate) fn current() -> Result<&'static Self> {
        static OWN: OnceLock<OwnIdentity> = OnceLock::new();
        if let Some(own) = OWN.get() {
            return Ok(own);
        }
        let process = Process::open(std::process::id())?;
        let own = Self {
            session_id: process.session_id()?,
            sid: process.token()?.user_sid()?,
            directory: parent_of(&process.image()?)?.to_path_buf(),
            has_elevated_counterpart: process.token()?.is_limited()?,
        };
        Ok(OWN.get_or_init(|| own))
    }
}

/// The process at the other end, held open so that its id keeps naming it.
pub(crate) struct Peer {
    _process: Process,
    report: HandshakeReport,
}

impl Peer {
    /// Checks the process that Windows reports for the pipe, before anything it
    /// sent is read.
    pub(crate) fn verify(process_id: u32, expected_names: &[&str]) -> Result<Self> {
        let own = OwnIdentity::current()?;
        let process = Process::open(process_id)?;
        let token = process.token()?;
        let facts = Facts {
            session_id: process.session_id()?,
            sid: token.user_sid()?,
            image: process.image()?,
            elevated: token.is_elevated()?,
        };
        let verification = authorize(
            &facts,
            own,
            &Rules {
                names: expected_names,
                directory: TRUSTED_PEER_DIRECTORY.get().unwrap_or(&own.directory),
                elevated: ELEVATED_PEER_ONLY.load(Ordering::Relaxed),
            },
        )?;
        Ok(Self {
            _process: process,
            report: HandshakeReport {
                peer_process_id: process_id,
                peer_session_id: facts.session_id,
                peer_path: facts.image,
                verification,
            },
        })
    }

    /// Checks what the peer says about itself in its hello.
    pub(crate) fn confirm(&self, process_id: u32, session_id: u32) -> Result<()> {
        if process_id != self.report.peer_process_id {
            return Err(IpcError::PeerAuthentication(format!(
                "peer claimed process {process_id}, but Windows reports {}",
                self.report.peer_process_id
            )));
        }
        if session_id != self.report.peer_session_id {
            return Err(IpcError::PeerAuthentication(format!(
                "peer claimed session {session_id}, but Windows reports {}",
                self.report.peer_session_id
            )));
        }
        Ok(())
    }

    pub(crate) fn into_report(self) -> HandshakeReport {
        self.report
    }
}

/// What Windows says about a peer's process.
struct Facts {
    session_id: u32,
    sid: String,
    image: PathBuf,
    elevated: bool,
}

/// What a peer must be, beyond running in this session as this user.
struct Rules<'a> {
    names: &'a [&'a str],
    directory: &'a Path,
    elevated: bool,
}

fn authorize(peer: &Facts, own: &OwnIdentity, rules: &Rules) -> Result<PeerVerification> {
    let refuse = |reason: String| Err(IpcError::PeerAuthentication(reason));
    if peer.session_id != own.session_id {
        return refuse(format!(
            "peer session {} does not match the current session",
            peer.session_id
        ));
    }
    if peer.sid != own.sid {
        return refuse("peer Windows user SID does not match the current user".to_owned());
    }
    let name = peer
        .image
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or_default();
    if !rules
        .names
        .iter()
        .any(|expected| name.eq_ignore_ascii_case(expected))
    {
        return refuse(format!("unexpected peer executable name {name}"));
    }
    let directory = parent_of(&peer.image)?;
    if !paths_equal_case_insensitive(directory, rules.directory) {
        return refuse("peer executable is not in the Timelens installation directory".to_owned());
    }
    if rules.elevated && !peer.elevated {
        return refuse(
            "the collector task runs elevated, but this collector does not; start it through its task"
                .to_owned(),
        );
    }
    Ok(if paths_equal_case_insensitive(directory, &own.directory) {
        PeerVerification::ProtectedSiblingPath
    } else {
        PeerVerification::RegisteredPeerPath
    })
}

/// One open process. Every question goes to this handle, so all the answers are
/// about the same process.
struct Process {
    id: u32,
    handle: OwnedHandle,
}

impl Process {
    fn open(id: u32) -> Result<Self> {
        // SAFETY: Takes only flags and a process id; `OwnedHandle::new` checks the result.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, id) };
        Ok(Self {
            id,
            handle: OwnedHandle::new(handle)?,
        })
    }

    fn session_id(&self) -> Result<u32> {
        let mut session_id = 0_u32;
        // SAFETY: `session_id` is a live out value. The open handle keeps the id from passing to another process.
        if unsafe { ProcessIdToSessionId(self.id, &mut session_id) } == 0 {
            return Err(last_os_error().into());
        }
        Ok(session_id)
    }

    /// Where Windows itself finds the running image, which never leads through a
    /// link. It is compared as it is: resolving it again would follow whatever
    /// the path leads to by now.
    fn image(&self) -> Result<PathBuf> {
        let mut buffer = vec![0_u16; 32_768];
        let mut length = buffer.len() as u32;
        // SAFETY: The process is open, and `buffer` holds the `length` UTF-16 units the call may write.
        if unsafe { QueryFullProcessImageNameW(self.handle.0, 0, buffer.as_mut_ptr(), &mut length) }
            == 0
        {
            return Err(last_os_error().into());
        }
        buffer.truncate(length as usize);
        Ok(long_path(&PathBuf::from(OsString::from_wide(&buffer))))
    }

    fn token(&self) -> Result<Token> {
        let mut token = null_mut();
        // SAFETY: The process is open and `token` is a live out value.
        if unsafe { OpenProcessToken(self.handle.0, TOKEN_QUERY, &mut token) } == 0 {
            return Err(last_os_error().into());
        }
        Ok(Token(OwnedHandle::new(token)?))
    }
}

struct Token(OwnedHandle);

impl Token {
    fn is_elevated(&self) -> Result<bool> {
        let mut elevation = TOKEN_ELEVATION::default();
        // SAFETY: TokenElevation answers with a TOKEN_ELEVATION.
        unsafe { self.read(TokenElevation, &mut elevation) }?;
        Ok(elevation.TokenIsElevated != 0)
    }

    /// Whether this is the ordinary half of an administrator's token pair.
    fn is_limited(&self) -> Result<bool> {
        let mut kind = TOKEN_ELEVATION_TYPE::default();
        // SAFETY: TokenElevationType answers with a TOKEN_ELEVATION_TYPE.
        unsafe { self.read(TokenElevationType, &mut kind) }?;
        Ok(kind == TokenElevationTypeLimited)
    }

    /// # Safety
    ///
    /// `T` must be the fixed-size type that `class` answers with.
    unsafe fn read<T>(&self, class: TOKEN_INFORMATION_CLASS, value: &mut T) -> Result<()> {
        let mut returned = 0_u32;
        // SAFETY: The token is open, and the output pointer and size describe the same live value, of the type the caller vouches for.
        if unsafe {
            GetTokenInformation(
                self.0.0,
                class,
                std::ptr::from_mut(value).cast(),
                size_of::<T>() as u32,
                &mut returned,
            )
        } == 0
        {
            return Err(last_os_error().into());
        }
        Ok(())
    }

    fn user_sid(&self) -> Result<String> {
        let mut required = 0_u32;
        // SAFETY: A null buffer of size 0 asks only for the required size, written into the live `required`.
        unsafe {
            GetTokenInformation(self.0.0, TokenUser, null_mut(), 0, &mut required);
        }
        if required == 0 {
            return Err(last_os_error().into());
        }
        let word_bytes = size_of::<usize>();
        let mut buffer = vec![0_usize; (required as usize).div_ceil(word_bytes)];
        // SAFETY: `buffer` holds at least `required` bytes, as the call above asked for.
        if unsafe {
            GetTokenInformation(
                self.0.0,
                TokenUser,
                buffer.as_mut_ptr().cast::<c_void>(),
                required,
                &mut required,
            )
        } == 0
        {
            return Err(last_os_error().into());
        }
        // SAFETY: GetTokenInformation filled `buffer` with a TOKEN_USER, and a buffer of `usize` words is aligned for it; `buffer` outlives the reference.
        let token_user = unsafe { &*(buffer.as_ptr().cast::<TOKEN_USER>()) };
        sid_to_string(token_user.User.Sid)
    }
}

fn sid_to_string(sid: *mut c_void) -> Result<String> {
    let mut value = null_mut();
    // SAFETY: `sid` points into a TOKEN_USER buffer that the caller keeps alive, and `value` is a live out pointer owned by `LocalAllocation` below.
    if unsafe { ConvertSidToStringSidW(sid, &mut value) } == 0 {
        return Err(last_os_error().into());
    }
    let value = LocalAllocation(value.cast());
    let mut length = 0_usize;
    let pointer = value.0.cast::<u16>();
    // SAFETY: ConvertSidToStringSidW returned a NUL-terminated string, so every index up to the terminator is in bounds.
    while unsafe { *pointer.add(length) } != 0 {
        length += 1;
    }
    // SAFETY: The `length` units before the terminator were just read, and `value` keeps them allocated while the slice is used.
    let slice = unsafe { std::slice::from_raw_parts(pointer, length) };
    Ok(String::from_utf16_lossy(slice))
}

/// The same path with 8.3 names written out. Unlike `canonicalize` this follows
/// no links. A path that cannot be looked up stays as it is.
fn long_path(path: &Path) -> PathBuf {
    let name = wide(path);
    let mut buffer = vec![0_u16; 32_768];
    // SAFETY: `name` is NUL-terminated, and the length passed is exactly the size of the live `buffer`.
    let length =
        unsafe { GetLongPathNameW(name.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32) }
            as usize;
    if length == 0 || length >= buffer.len() {
        return path.to_path_buf();
    }
    PathBuf::from(OsString::from_wide(&buffer[..length]))
}

/// `canonicalize` answers `\\?\C:\…`, while Windows reports images as `C:\…`.
fn without_verbatim_prefix(path: &Path) -> PathBuf {
    match path.to_str().and_then(|text| text.strip_prefix(r"\\?\")) {
        Some(plain) if !plain.starts_with(r"UNC\") => PathBuf::from(plain),
        _ => path.to_path_buf(),
    }
}

fn parent_of(image: &Path) -> Result<&Path> {
    image
        .parent()
        .ok_or_else(|| IpcError::PeerAuthentication("an executable has no directory".to_owned()))
}

/// Compares as the file system does, which ignores case beyond ASCII too.
fn paths_equal_case_insensitive(left: &Path, right: &Path) -> bool {
    let (left, right) = (wide(left), wide(right));
    // SAFETY: Both strings are NUL-terminated and outlive the call; a length of -1 reads up to the terminator.
    unsafe { CompareStringOrdinal(left.as_ptr(), -1, right.as_ptr(), -1, 1) == CSTR_EQUAL }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIRECTORY: &str = r"C:\Program Files\Timelens";

    fn own() -> OwnIdentity {
        OwnIdentity {
            session_id: 1,
            sid: "S-1-5-21-1-2-3-1001".to_owned(),
            directory: PathBuf::from(DIRECTORY),
            has_elevated_counterpart: true,
        }
    }

    fn collector() -> Facts {
        Facts {
            session_id: 1,
            sid: own().sid,
            image: Path::new(DIRECTORY).join("Timelens.Collector.exe"),
            elevated: true,
        }
    }

    fn rules() -> Rules<'static> {
        Rules {
            names: &["Timelens.Collector.exe"],
            directory: Path::new(DIRECTORY),
            elevated: true,
        }
    }

    fn refusal(peer: &Facts, rules: &Rules) -> String {
        match authorize(peer, &own(), rules) {
            Err(IpcError::PeerAuthentication(reason)) => reason,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn the_installed_collector_is_accepted_whatever_the_case_of_its_path() {
        assert_eq!(
            authorize(&collector(), &own(), &rules()).unwrap(),
            PeerVerification::ProtectedSiblingPath
        );
        let peer = Facts {
            image: PathBuf::from(r"c:\program files\timelens\timelens.collector.EXE"),
            ..collector()
        };
        assert!(authorize(&peer, &own(), &rules()).is_ok());
    }

    #[test]
    fn paths_ignore_case_as_the_file_system_does() {
        let equal = |left: &str, right: &str| {
            paths_equal_case_insensitive(Path::new(left), Path::new(right))
        };
        assert!(equal(r"D:\Программы\Élan", r"d:\ПРОГРАММЫ\éLAN"));
        assert!(equal(r"D:\应用\Timelens", r"D:\应用\timelens"));
        // Folders the file system tells apart: ß and ss, K and the Kelvin sign.
        assert!(!equal(r"D:\Maß", r"D:\Mass"));
        assert!(!equal(r"D:\K", "D:\\\u{212a}"));
        assert!(!equal(r"D:\Apps", r"D:\Apps2"));
    }

    #[test]
    fn a_registered_directory_replaces_the_own_one() {
        let rules = Rules {
            directory: Path::new(r"D:\Apps\Timelens"),
            ..rules()
        };
        let registered = Facts {
            image: PathBuf::from(r"D:\Apps\Timelens\Timelens.Collector.exe"),
            ..collector()
        };
        assert_eq!(
            authorize(&registered, &own(), &rules).unwrap(),
            PeerVerification::RegisteredPeerPath
        );
        assert!(refusal(&collector(), &rules).contains("installation directory"));
    }

    #[test]
    fn another_session_user_name_or_directory_is_refused() {
        let other_session = Facts {
            session_id: 2,
            ..collector()
        };
        assert!(refusal(&other_session, &rules()).contains("session 2"));
        let other_user = Facts {
            sid: "S-1-5-21-1-2-3-1002".to_owned(),
            ..collector()
        };
        assert!(refusal(&other_user, &rules()).contains("SID"));
        let other_name = Facts {
            image: Path::new(DIRECTORY).join("Timelens.exe"),
            ..collector()
        };
        assert!(refusal(&other_name, &rules()).contains("unexpected peer executable name"));
        for image in [
            r"C:\Users\Public\Timelens.Collector.exe",
            r"C:\Program Files\Timelens\internal\Timelens.Collector.exe",
            r"C:\Program Files\Timelens.Collector.exe",
            "Timelens.Collector.exe",
        ] {
            let elsewhere = Facts {
                image: PathBuf::from(image),
                ..collector()
            };
            assert!(refusal(&elsewhere, &rules()).contains("installation directory"));
        }
    }

    #[test]
    fn an_unelevated_collector_is_refused_only_where_its_task_elevates_it() {
        let unelevated = Facts {
            elevated: false,
            ..collector()
        };
        assert!(refusal(&unelevated, &rules()).contains("elevated"));
        // A standard user's highest privileges are ordinary ones.
        let rules = Rules {
            elevated: false,
            ..rules()
        };
        assert!(authorize(&unelevated, &own(), &rules).is_ok());
    }

    #[test]
    fn hello_claims_must_match_what_windows_reports() {
        let current = std::env::current_exe().unwrap();
        let name = current.file_name().unwrap().to_str().unwrap();
        let peer = Peer::verify(std::process::id(), &[name]).unwrap();
        let session = OwnIdentity::current().unwrap().session_id;
        peer.confirm(std::process::id(), session).unwrap();
        assert!(peer.confirm(std::process::id() + 4, session).is_err());
        assert!(peer.confirm(std::process::id(), session + 1).is_err());
    }

    #[test]
    fn a_process_that_does_not_exist_is_an_error() {
        // Windows gives out process ids from the bottom, so none is this large. A
        // process that just ended may stay open elsewhere and still be found.
        assert!(matches!(
            Peer::verify(u32::MAX - 3, &["Timelens.Collector.exe"]),
            Err(IpcError::Io(_))
        ));
    }

    #[test]
    fn only_a_plain_verbatim_prefix_is_removed() {
        for (path, expected) in [
            (r"\\?\C:\Timelens", r"C:\Timelens"),
            (r"C:\Timelens", r"C:\Timelens"),
            (r"\\?\UNC\server\share", r"\\?\UNC\server\share"),
        ] {
            assert_eq!(
                without_verbatim_prefix(Path::new(path)),
                Path::new(expected)
            );
        }
    }
}
