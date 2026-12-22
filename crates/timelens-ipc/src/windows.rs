use std::{
    ffi::{OsStr, c_void},
    io,
    os::windows::ffi::OsStrExt,
    path::PathBuf,
    ptr::{null, null_mut},
    sync::OnceLock,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, HANDLE,
        INVALID_HANDLE_VALUE, LocalFree,
    },
    Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom},
    System::Threading::{CreateMutexW, OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE},
};

use crate::{
    Ack, COLLECTOR_RUN_ID_BYTES, ClientHello, Envelope, EventBatch, HandshakeComplete, Heartbeat,
    IpcError, LiveInput, NONCE_BYTES, PROTOCOL_VERSION, Result, ServerHello, envelope,
    peer::{OwnIdentity, Peer},
    pipe::Pipe,
    protocol,
};

/// How long the collector looks for a core that listens and is free.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// The whole handshake, and then the one message or a quick answer to it.
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(5);
/// The core answers a batch once it is stored, which waits for a running backup
/// or cleanup. A batch sent again after giving up is stored only once.
const STORED_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PeerVerification {
    ProtectedSiblingPath,
    RegisteredPeerPath,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HandshakeReport {
    pub peer_process_id: u32,
    pub peer_session_id: u32,
    pub peer_path: PathBuf,
    pub verification: PeerVerification,
}

/// Stands in for "Timelens" in the names of the single-instance mutexes.
static INSTANCE_SCOPE: OnceLock<String> = OnceLock::new();

/// Gives this process its own single-instance mutexes, so that a test neither
/// waits for nor stands in for an installed Timelens. The first scope stays.
pub fn use_instance_scope(scope: &str) {
    INSTANCE_SCOPE.get_or_init(|| scope.to_owned());
}

pub struct SingleInstanceGuard {
    handle: OwnedHandle,
}

impl SingleInstanceGuard {
    pub fn acquire_core() -> Result<Self> {
        Self::acquire("Core")
    }

    pub fn acquire_collector() -> Result<Self> {
        Self::acquire("Collector")
    }

    /// Whether a collector holds its single-instance mutex in this user session.
    /// The mutex is only opened, never created, so checking cannot make a collector
    /// that is starting at the same moment believe another one is running.
    pub fn collector_running() -> Result<bool> {
        let name = instance_mutex_name("Collector")?;
        // SAFETY: `name` is a NUL-terminated wide string that outlives the call.
        let handle = unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, 0, name.as_ptr()) };
        if !handle.is_null() {
            // SAFETY: `handle` was just opened, is not null, and is closed once here.
            unsafe { CloseHandle(handle) };
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error().map(|code| code as u32) {
            Some(ERROR_FILE_NOT_FOUND) => Ok(false),
            // An elevated collector's mutex denies this process, which still proves
            // that it exists.
            Some(ERROR_ACCESS_DENIED) => Ok(true),
            _ => Err(error.into()),
        }
    }

    fn acquire(component: &str) -> Result<Self> {
        let name = instance_mutex_name(component)?;
        // SAFETY: `name` is a NUL-terminated wide string that outlives the call, and null attributes give the default security.
        let handle = unsafe { CreateMutexW(null(), 0, name.as_ptr()) };
        let handle = OwnedHandle::new(handle)?;
        // CreateMutexW sets ERROR_ALREADY_EXISTS even when it succeeds, if the mutex was there.
        if io::Error::last_os_error().raw_os_error() == Some(ERROR_ALREADY_EXISTS as i32) {
            return Err(IpcError::PeerAuthentication(format!(
                "another Timelens {} already owns this user session",
                component.to_ascii_lowercase()
            )));
        }
        Ok(Self { handle })
    }

    pub fn raw_handle(&self) -> HANDLE {
        self.handle.0
    }
}

fn instance_mutex_name(component: &str) -> Result<Vec<u16>> {
    let OwnIdentity {
        sid, session_id, ..
    } = OwnIdentity::current()?;
    let scope = INSTANCE_SCOPE.get().map_or("Timelens", String::as_str);
    Ok(wide(format!(
        "Local\\{scope}.{component}.{sid}.{session_id}.v1"
    )))
}

pub fn current_pipe_name() -> Result<String> {
    let OwnIdentity {
        sid, session_id, ..
    } = OwnIdentity::current()?;
    Ok(format!(
        r"\\.\pipe\Timelens.{sid}.{session_id}.collector.v{PROTOCOL_VERSION}"
    ))
}

/// Waits for one collector message, without storing or showing anything.
pub fn run_server_probe(pipe_name: &str, expected_peer_names: &[&str]) -> Result<HandshakeReport> {
    CollectorServer::bind(pipe_name)?.serve(
        expected_peer_names,
        |_| Err(BatchRejection::transient("this core only checks the pipe")),
        |_| LiveAnswer::default(),
    )
}

pub fn run_client_probe(pipe_name: &str, expected_peer_names: &[&str]) -> Result<HandshakeReport> {
    let (mut pipe, report) = connect_authenticated_client(pipe_name, expected_peer_names)?;
    protocol::write_frame(
        &mut pipe,
        &Envelope::new(envelope::Body::Heartbeat(Heartbeat {
            sequence: 1,
            sent_at_unix_ms: unix_time_ms(),
        })),
    )?;
    let ack = protocol::read_frame(&mut pipe)?;
    match ack.body {
        Some(envelope::Body::Ack(Ack {
            through_sequence: 1,
            accepted: true,
            ..
        })) => Ok(report),
        _ => Err(IpcError::InvalidMessage(
            "server did not acknowledge the heartbeat".to_owned(),
        )),
    }
}

/// Why the core did not persist an authenticated batch.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BatchRejection {
    pub message: String,
    /// The batch contradicts durable state, so resending it can never succeed.
    pub permanent: bool,
}

impl BatchRejection {
    pub fn transient(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            permanent: false,
        }
    }

    pub fn permanent(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            permanent: true,
        }
    }
}

/// The core's end of the collector pipe.
pub struct CollectorServer {
    pipe: Pipe,
    /// For the handshake, and again for the message.
    timeout: Duration,
}

impl CollectorServer {
    /// Fails while another process has a pipe of this name.
    pub fn bind(pipe_name: &str) -> Result<Self> {
        Ok(Self {
            pipe: Pipe::listen(pipe_name)?,
            timeout: EXCHANGE_TIMEOUT,
        })
    }

    /// Waits for a collector and serves its one message: a heartbeat, an event
    /// batch for `persist`, or a live input preview for `show`, which answers
    /// whether it wants more. After an error the next call serves the next one.
    pub fn serve<F, L>(
        &mut self,
        expected_peer_names: &[&str],
        persist: F,
        show: L,
    ) -> Result<HandshakeReport>
    where
        F: FnOnce(&EventBatch) -> std::result::Result<(), BatchRejection>,
        L: FnOnce(&LiveInput) -> LiveAnswer,
    {
        let served = match self.pipe.accept() {
            Ok(()) => self.serve_connected(expected_peer_names, persist, show),
            Err(error) => Err(error.into()),
        };
        let answered = matches!(served, Ok(_) | Err(IpcError::BatchRejected(_)));
        let disconnected = self.pipe.disconnect(answered);
        let report = served?;
        disconnected?;
        Ok(report)
    }

    fn serve_connected<F, L>(
        &mut self,
        expected_peer_names: &[&str],
        persist: F,
        show: L,
    ) -> Result<HandshakeReport>
    where
        F: FnOnce(&EventBatch) -> std::result::Result<(), BatchRejection>,
        L: FnOnce(&LiveInput) -> LiveAnswer,
    {
        let pipe = &mut self.pipe;
        pipe.set_timeout(self.timeout);
        let peer = authenticate_client(pipe, expected_peer_names)?;
        pipe.set_timeout(self.timeout);
        let mut rejected = None;
        let ack = match protocol::read_frame(pipe)?.body {
            Some(envelope::Body::Heartbeat(Heartbeat { sequence, .. })) => Ack {
                through_sequence: sequence,
                accepted: true,
                permanent: false,
                keys: false,
            },
            Some(envelope::Body::LiveInput(input)) => {
                let answer = show(&input);
                Ack {
                    through_sequence: 0,
                    accepted: answer.more,
                    permanent: false,
                    keys: answer.keys,
                }
            }
            Some(envelope::Body::EventBatch(batch)) => {
                let through_sequence = batch.last_sequence()?;
                rejected = persist(&batch).err();
                Ack {
                    through_sequence,
                    accepted: rejected.is_none(),
                    permanent: rejected.as_ref().is_some_and(|reason| reason.permanent),
                    keys: false,
                }
            }
            _ => {
                return Err(IpcError::InvalidMessage(
                    "the first post-handshake message must be Heartbeat, EventBatch or LiveInput"
                        .to_owned(),
                ));
            }
        };
        // Storing the batch may have taken longer than any timeout.
        pipe.set_timeout(self.timeout);
        protocol::write_frame(pipe, &Envelope::new(envelope::Body::Ack(ack)))?;
        match rejected {
            Some(reason) => Err(IpcError::BatchRejected(reason.message)),
            None => Ok(peer.into_report()),
        }
    }
}

pub fn run_client_event_batch(
    pipe_name: &str,
    expected_peer_names: &[&str],
    batch: &EventBatch,
) -> Result<HandshakeReport> {
    let (mut pipe, report) = connect_authenticated_client(pipe_name, expected_peer_names)?;
    let through_sequence = batch.last_sequence()?;
    protocol::write_frame(
        &mut pipe,
        &Envelope::new(envelope::Body::EventBatch(batch.clone())),
    )?;
    pipe.set_timeout(STORED_TIMEOUT);
    let ack = protocol::read_frame(&mut pipe)?;
    match ack.body {
        Some(envelope::Body::Ack(Ack {
            through_sequence: acknowledged,
            accepted: true,
            ..
        })) if acknowledged == through_sequence => Ok(report),
        Some(envelope::Body::Ack(Ack {
            through_sequence: acknowledged,
            accepted: false,
            permanent: true,
            ..
        })) if acknowledged == through_sequence => Err(IpcError::BatchRejectedPermanently(
            "the Timelens core can never persist the batch".to_owned(),
        )),
        Some(envelope::Body::Ack(Ack {
            through_sequence: acknowledged,
            accepted: false,
            permanent: false,
            ..
        })) if acknowledged == through_sequence => Err(IpcError::BatchRejected(
            "the Timelens core did not persist the batch".to_owned(),
        )),
        _ => Err(IpcError::InvalidMessage(
            "server did not acknowledge the event batch sequence".to_owned(),
        )),
    }
}

/// What the core answers a live input preview.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LiveAnswer {
    /// Whether it wants more previews.
    pub more: bool,
    /// Whether they should say which keys are pressed: only while the core
    /// shows that, not just the totals.
    pub keys: bool,
}

/// Sends a live input preview and returns the core's answer.
pub fn run_client_live_input(
    pipe_name: &str,
    expected_peer_names: &[&str],
    input: &LiveInput,
) -> Result<LiveAnswer> {
    let (mut pipe, _) = connect_authenticated_client(pipe_name, expected_peer_names)?;
    protocol::write_frame(
        &mut pipe,
        &Envelope::new(envelope::Body::LiveInput(input.clone())),
    )?;
    match protocol::read_frame(&mut pipe)?.body {
        Some(envelope::Body::Ack(Ack {
            through_sequence: 0,
            accepted,
            keys,
            ..
        })) => Ok(LiveAnswer {
            more: accepted,
            keys,
        }),
        _ => Err(IpcError::InvalidMessage(
            "server did not acknowledge the live input".to_owned(),
        )),
    }
}

pub fn new_collector_run_id() -> Result<Vec<u8>> {
    random_bytes(COLLECTOR_RUN_ID_BYTES)
}

fn authenticate_client(pipe: &mut Pipe, expected_peer_names: &[&str]) -> Result<Peer> {
    let peer = Peer::verify(pipe.client_process_id()?, expected_peer_names)?;
    let client = match protocol::read_frame(pipe)?.body {
        Some(envelope::Body::ClientHello(client)) => client,
        _ => {
            return Err(IpcError::InvalidMessage(
                "the first client message must be ClientHello".to_owned(),
            ));
        }
    };
    peer.confirm(client.process_id, client.session_id)?;
    let server_nonce = random_nonce()?;
    protocol::write_frame(
        pipe,
        &Envelope::new(envelope::Body::ServerHello(ServerHello {
            process_id: std::process::id(),
            session_id: OwnIdentity::current()?.session_id,
            client_nonce: client.nonce,
            server_nonce: server_nonce.clone(),
        })),
    )?;
    match protocol::read_frame(pipe)?.body {
        Some(envelope::Body::HandshakeComplete(HandshakeComplete {
            server_nonce: echoed_nonce,
        })) if echoed_nonce == server_nonce => Ok(peer),
        _ => Err(IpcError::PeerAuthentication(
            "client did not return the server nonce".to_owned(),
        )),
    }
}

/// A connection to the core, authenticated both ways and ready for one message
/// that is sent and answered within `EXCHANGE_TIMEOUT` unless the caller allows
/// more.
fn connect_authenticated_client(
    pipe_name: &str,
    expected_peer_names: &[&str],
) -> Result<(Pipe, HandshakeReport)> {
    let mut pipe = Pipe::connect(pipe_name, CONNECT_TIMEOUT)?;
    pipe.set_timeout(EXCHANGE_TIMEOUT);
    let peer = authenticate_server(&mut pipe, expected_peer_names)?;
    pipe.set_timeout(EXCHANGE_TIMEOUT);
    Ok((pipe, peer.into_report()))
}

fn authenticate_server(pipe: &mut Pipe, expected_peer_names: &[&str]) -> Result<Peer> {
    let peer = Peer::verify(pipe.server_process_id()?, expected_peer_names)?;
    let nonce = random_nonce()?;
    protocol::write_frame(
        pipe,
        &Envelope::new(envelope::Body::ClientHello(ClientHello {
            process_id: std::process::id(),
            session_id: OwnIdentity::current()?.session_id,
            nonce: nonce.clone(),
        })),
    )?;
    let server = match protocol::read_frame(pipe)?.body {
        Some(envelope::Body::ServerHello(server)) => server,
        _ => {
            return Err(IpcError::InvalidMessage(
                "the first server message must be ServerHello".to_owned(),
            ));
        }
    };
    peer.confirm(server.process_id, server.session_id)?;
    if server.client_nonce != nonce {
        return Err(IpcError::PeerAuthentication(
            "server did not return the client nonce".to_owned(),
        ));
    }
    protocol::write_frame(
        pipe,
        &Envelope::new(envelope::Body::HandshakeComplete(HandshakeComplete {
            server_nonce: server.server_nonce,
        })),
    )?;
    Ok(peer)
}

fn random_nonce() -> Result<Vec<u8>> {
    random_bytes(NONCE_BYTES)
}

fn random_bytes(length: usize) -> Result<Vec<u8>> {
    let mut bytes = vec![0_u8; length];
    // SAFETY: `bytes` is a live buffer and the length passed is exactly its size.
    let status = unsafe {
        BCryptGenRandom(
            null_mut(),
            bytes.as_mut_ptr(),
            bytes.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status < 0 {
        return Err(IpcError::Io(io::Error::from_raw_os_error(status)));
    }
    Ok(bytes)
}

fn unix_time_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

pub(crate) fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
    value
        .as_ref()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

pub(crate) fn last_os_error() -> io::Error {
    io::Error::last_os_error()
}

pub(crate) struct LocalAllocation(pub(crate) *mut c_void);

impl Drop for LocalAllocation {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: The pointer came from a LocalAlloc-based API, is not null, and this owner frees it once.
            unsafe {
                LocalFree(self.0);
            }
        }
    }
}

pub(crate) struct OwnedHandle(pub(crate) HANDLE);

impl OwnedHandle {
    pub(crate) fn new(handle: HANDLE) -> io::Result<Self> {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            Err(last_os_error())
        } else {
            Ok(Self(handle))
        }
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: `OwnedHandle::new` only accepts valid handles, and this owner closes it once.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        sync::atomic::{AtomicU32, Ordering},
        thread,
        time::Instant,
    };

    use super::*;
    use crate::{
        CollectorEvent, IdentitySource, WindowObservation, WindowTransition, WindowTransitionKind,
        collector_event,
    };

    static PIPE_COUNTER: AtomicU32 = AtomicU32::new(1);

    fn current_executable_name() -> String {
        std::env::current_exe()
            .unwrap()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned()
    }

    fn test_pipe_name() -> String {
        format!(
            r"\\.\pipe\Timelens.test.{}.{}",
            std::process::id(),
            PIPE_COUNTER.fetch_add(1, Ordering::Relaxed)
        )
    }

    fn test_batch() -> EventBatch {
        EventBatch {
            collector_run_id: vec![9; COLLECTOR_RUN_ID_BYTES],
            first_sequence: 1,
            events: vec![CollectorEvent {
                observed_at_utc_ms: 1_700_000_000_000,
                monotonic_ms: 10,
                body: Some(collector_event::Body::WindowTransition(WindowTransition {
                    kind: WindowTransitionKind::Opened as i32,
                    window: Some(WindowObservation {
                        window_id: 1,
                        process_id: std::process::id(),
                        process_started_at_100ns: 2,
                        application_identity: "path:c:\\timelens-test.exe".to_owned(),
                        identity_source: IdentitySource::ExecutablePath as i32,
                        executable_path: Some(r"C:\timelens-test.exe".to_owned()),
                        app_user_model_id: None,
                        package_identity: None,
                        displayed: true,
                        focused: false,
                        on_current_virtual_desktop: Some(true),
                        virtual_desktop_id: Some("desktop".to_owned()),
                    }),
                })),
            }],
        }
    }

    #[test]
    fn the_pipe_name_carries_the_protocol_version() {
        let name = current_pipe_name().unwrap();
        assert!(name.ends_with(&format!(".collector.v{PROTOCOL_VERSION}")));
    }

    /// A core for `connections` clients whose exchanges time out after `timeout`.
    fn heartbeat_server(
        pipe_name: &str,
        timeout: Duration,
        connections: usize,
    ) -> thread::JoinHandle<Vec<Result<HandshakeReport>>> {
        let pipe_name = pipe_name.to_owned();
        let (listening, bound) = std::sync::mpsc::channel();
        let server = thread::spawn(move || {
            let mut server = CollectorServer::bind(&pipe_name).unwrap();
            server.timeout = timeout;
            listening.send(()).unwrap();
            (0..connections)
                .map(|_| {
                    server.serve(
                        &[current_executable_name().as_str()],
                        |_| panic!("a heartbeat must not invoke event persistence"),
                        |_| panic!("a heartbeat must not show live input"),
                    )
                })
                .collect()
        });
        bound.recv().unwrap();
        server
    }

    #[test]
    fn both_ends_authenticate_each_other() {
        let current_name = current_executable_name();
        let pipe_name = test_pipe_name();
        let server = heartbeat_server(&pipe_name, EXCHANGE_TIMEOUT, 1);

        let client = run_client_probe(&pipe_name, &[current_name.as_str()]).unwrap();
        let server = server.join().unwrap().remove(0).unwrap();

        assert_eq!(client.peer_process_id, std::process::id());
        assert_eq!(server.peer_process_id, std::process::id());
        assert_eq!(client.verification, PeerVerification::ProtectedSiblingPath);
    }

    #[test]
    fn one_pipe_serves_one_client_after_another() {
        let current_name = current_executable_name();
        let pipe_name = test_pipe_name();
        let server = heartbeat_server(&pipe_name, EXCHANGE_TIMEOUT, 100);
        for _ in 0..100 {
            run_client_probe(&pipe_name, &[current_name.as_str()]).unwrap();
        }
        for served in server.join().unwrap() {
            served.unwrap();
        }
    }

    #[test]
    fn a_silent_client_is_dropped_and_the_next_one_served() {
        let current_name = current_executable_name();
        let pipe_name = test_pipe_name();
        let started = Instant::now();
        let server = heartbeat_server(&pipe_name, Duration::from_millis(500), 3);

        let mut silent = Pipe::connect(&pipe_name, CONNECT_TIMEOUT).unwrap();
        // Half a frame is no better than none.
        let mut stalled = Pipe::connect(&pipe_name, CONNECT_TIMEOUT).unwrap();
        stalled.set_timeout(EXCHANGE_TIMEOUT);
        stalled.write_all(&[200, 0]).unwrap();
        run_client_probe(&pipe_name, &[current_name.as_str()]).unwrap();

        let served = server.join().unwrap();
        for dropped in &served[..2] {
            assert!(matches!(
                dropped,
                Err(IpcError::Io(error)) if error.kind() == io::ErrorKind::TimedOut
            ));
        }
        assert!(served[2].is_ok());
        assert!(started.elapsed() < Duration::from_secs(5));
        // The core ended these connections, not the clients.
        silent.set_timeout(EXCHANGE_TIMEOUT);
        assert_ne!(
            silent.read(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
    }

    #[test]
    fn a_client_that_leaves_early_does_not_stop_the_core() {
        let current_name = current_executable_name();
        let pipe_name = test_pipe_name();
        let server = heartbeat_server(&pipe_name, EXCHANGE_TIMEOUT, 2);
        drop(Pipe::connect(&pipe_name, CONNECT_TIMEOUT).unwrap());
        run_client_probe(&pipe_name, &[current_name.as_str()]).unwrap();
        let served = server.join().unwrap();
        assert!(served[0].is_err());
        assert!(served[1].is_ok());
    }

    #[test]
    fn an_unexpected_client_or_core_is_refused_before_it_is_read() {
        let pipe_name = test_pipe_name();
        let server_pipe = pipe_name.clone();
        let server = thread::spawn(move || {
            CollectorServer::bind(&server_pipe)
                .unwrap()
                .serve(
                    &["Timelens.Collector.exe"],
                    |_| panic!("a refused client must not deliver"),
                    |_| panic!("a refused client must not show live input"),
                )
                .unwrap_err()
        });
        // It sends nothing, so waiting for its hello would end in a timeout.
        let _quiet = Pipe::connect(&pipe_name, CONNECT_TIMEOUT).unwrap();
        assert!(matches!(
            server.join().unwrap(),
            IpcError::PeerAuthentication(_)
        ));

        let silent = Pipe::listen(&pipe_name).unwrap();
        let core = thread::spawn({
            let pipe_name = pipe_name.clone();
            move || run_client_probe(&pipe_name, &["Timelens.exe"]).unwrap_err()
        });
        // The client may have come and gone before this looks.
        let _ = silent.accept();
        assert!(matches!(
            core.join().unwrap(),
            IpcError::PeerAuthentication(_)
        ));
    }

    #[test]
    fn a_batch_that_takes_long_to_store_is_still_acknowledged() {
        let current_name = current_executable_name();
        let pipe_name = test_pipe_name();
        let server_pipe = pipe_name.clone();
        let server = thread::spawn(move || {
            let mut server = CollectorServer::bind(&server_pipe).unwrap();
            server.timeout = Duration::from_millis(500);
            server.serve(
                &[current_executable_name().as_str()],
                |_| {
                    thread::sleep(Duration::from_millis(800));
                    Ok(())
                },
                |_| panic!("a batch must not show live input"),
            )
        });
        run_client_event_batch(&pipe_name, &[current_name.as_str()], &test_batch()).unwrap();
        server.join().unwrap().unwrap();
    }

    #[test]
    fn a_silent_core_does_not_hold_the_collector() {
        let pipe_name = test_pipe_name();
        let silent = Pipe::listen(&pipe_name).unwrap();
        let collector = thread::spawn(move || {
            let mut pipe = Pipe::connect(&pipe_name, CONNECT_TIMEOUT).unwrap();
            pipe.set_timeout(Duration::from_millis(200));
            authenticate_server(&mut pipe, &[current_executable_name().as_str()])
                .err()
                .unwrap()
        });
        silent.accept().unwrap();
        assert!(matches!(
            collector.join().unwrap(),
            IpcError::Io(error) if error.kind() == io::ErrorKind::TimedOut
        ));
    }

    #[test]
    fn a_name_that_is_taken_cannot_be_served() {
        let pipe_name = test_pipe_name();
        let _taken = Pipe::listen(&pipe_name).unwrap();
        assert!(CollectorServer::bind(&pipe_name).is_err());
    }

    #[test]
    fn a_missing_core_is_reported_after_the_timeout() {
        let started = Instant::now();
        assert!(Pipe::connect(&test_pipe_name(), Duration::from_millis(300)).is_err());
        assert!(started.elapsed() >= Duration::from_millis(300));
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn collector_server_accepts_an_idle_heartbeat() {
        let current_name = current_executable_name();
        let pipe_name = test_pipe_name();
        let server_pipe = pipe_name.clone();
        let server_name = current_name.clone();
        let server = thread::spawn(move || {
            CollectorServer::bind(&server_pipe)?.serve(
                &[server_name.as_str()],
                |_| -> std::result::Result<(), BatchRejection> {
                    panic!("a heartbeat must not invoke event persistence")
                },
                |_| panic!("a heartbeat must not show live input"),
            )
        });

        run_client_probe(&pipe_name, &[current_name.as_str()]).unwrap();
        server.join().unwrap().unwrap();
    }

    #[test]
    fn live_input_is_shown_and_answered_without_persistence() {
        let current_name = current_executable_name();
        let pipe_name = test_pipe_name();
        let server_pipe = pipe_name.clone();
        let server_name = current_name.clone();
        let server = thread::spawn(move || {
            CollectorServer::bind(&server_pipe)?.serve(
                &[server_name.as_str()],
                |_| panic!("live input must not be persisted"),
                |input| LiveAnswer {
                    more: input.keyboard_count == 2,
                    keys: input.key_counts.len() == 1,
                },
            )
        });
        let input = LiveInput {
            minute_started_at_utc_ms: 1_700_000_040_000,
            local_date: "2023-11-15".into(),
            keyboard_count: 2,
            left_click_count: 1,
            key_counts: vec![crate::PhysicalKeyCount {
                scan_code: 0x1e,
                keyboard_layout: 0,
                count: 2,
            }],
            ..Default::default()
        };

        assert_eq!(
            run_client_live_input(&pipe_name, &[current_name.as_str()], &input).unwrap(),
            LiveAnswer {
                more: true,
                keys: true
            }
        );
        server.join().unwrap().unwrap();
    }

    #[test]
    fn authenticated_event_batch_is_acknowledged_after_persistence() {
        let current_name = current_executable_name();
        let pipe_name = test_pipe_name();
        let server_pipe = pipe_name.clone();
        let server_name = current_name.clone();
        let server = thread::spawn(move || {
            CollectorServer::bind(&server_pipe)?.serve(
                &[server_name.as_str()],
                |batch| {
                    assert_eq!(batch.first_sequence, 1);
                    Ok(())
                },
                |_| LiveAnswer::default(),
            )
        });

        let client =
            run_client_event_batch(&pipe_name, &[current_name.as_str()], &test_batch()).unwrap();
        let server = server.join().unwrap().unwrap();

        assert_eq!(client.peer_process_id, std::process::id());
        assert_eq!(server.peer_process_id, std::process::id());
    }

    #[test]
    fn rejected_event_batch_is_not_acknowledged_as_accepted() {
        let current_name = current_executable_name();
        let pipe_name = test_pipe_name();
        let server_pipe = pipe_name.clone();
        let server_name = current_name.clone();
        let server = thread::spawn(move || {
            CollectorServer::bind(&server_pipe)?.serve(
                &[server_name.as_str()],
                |_| Err(BatchRejection::transient("storage unavailable")),
                |_| LiveAnswer::default(),
            )
        });

        let client_error =
            run_client_event_batch(&pipe_name, &[current_name.as_str()], &test_batch())
                .unwrap_err();
        let server_error = server.join().unwrap().unwrap_err();

        assert!(matches!(client_error, IpcError::BatchRejected(_)));
        assert!(client_error.to_string().contains("did not persist"));
        assert!(server_error.to_string().contains("storage unavailable"));
    }

    #[test]
    fn permanently_rejected_event_batch_is_reported_as_unrecoverable() {
        let current_name = current_executable_name();
        let pipe_name = test_pipe_name();
        let server_pipe = pipe_name.clone();
        let server_name = current_name.clone();
        let server = thread::spawn(move || {
            CollectorServer::bind(&server_pipe)?.serve(
                &[server_name.as_str()],
                |_| Err(BatchRejection::permanent("sequence is not contiguous")),
                |_| LiveAnswer::default(),
            )
        });

        let client_error =
            run_client_event_batch(&pipe_name, &[current_name.as_str()], &test_batch())
                .unwrap_err();
        let server_error = server.join().unwrap().unwrap_err();

        assert!(matches!(
            client_error,
            IpcError::BatchRejectedPermanently(_)
        ));
        assert!(server_error.to_string().contains("not contiguous"));
    }

    #[test]
    fn collector_running_reflects_the_instance_mutex_without_creating_it() {
        // Not the mutex of an installed collector, which may be running.
        use_instance_scope(&format!("Timelens.Test.{}", std::process::id()));
        let guard = SingleInstanceGuard::acquire_collector().unwrap();
        assert!(SingleInstanceGuard::collector_running().unwrap());
        drop(guard);
        assert!(!SingleInstanceGuard::collector_running().unwrap());
        // Checking must not leave a mutex behind that blocks a starting collector.
        drop(SingleInstanceGuard::acquire_collector().unwrap());
    }

    #[test]
    fn collector_run_ids_use_the_fixed_random_length() {
        let first = new_collector_run_id().unwrap();
        let second = new_collector_run_id().unwrap();
        assert_eq!(first.len(), COLLECTOR_RUN_ID_BYTES);
        assert_ne!(first, second);
    }

    #[test]
    fn refuses_remote_or_arbitrary_pipe_names() {
        let error = run_client_probe(r"\\server\pipe\Timelens.bad", &["anything.exe"]).unwrap_err();
        assert!(error.to_string().contains("local Timelens pipe"));
    }
}
