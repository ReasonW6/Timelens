#![cfg(windows)]

pub mod diagnostics;
pub mod dpapi;
mod peer;
mod pipe;
pub mod plain_file;
pub mod privacy;
mod protocol;
mod system_component;
mod windows;

pub use peer::{has_elevated_counterpart, require_elevated_peer, trust_peer_directory};
pub use protocol::{
    Ack, ClientHello, CollectorEvent, DailyKeyCounts, Envelope, EventBatch, HandshakeComplete,
    Heartbeat, IdentitySource, InputMinute, LiveInput, MonitoringGap, MonitoringGapReason,
    PhysicalKeyCount, ServerHello, SystemInterval, TrayTransition, TrayTransitionKind,
    WindowObservation, WindowTransition, WindowTransitionKind, collector_event, envelope,
};
pub use system_component::is_system_component;
pub use windows::{
    BatchRejection, CollectorServer, HandshakeReport, LiveAnswer, PeerVerification,
    SingleInstanceGuard, current_pipe_name, new_collector_run_id, run_client_event_batch,
    run_client_live_input, run_client_probe, run_server_probe, use_instance_scope,
};

pub const PROTOCOL_VERSION: u32 = 7;
pub const MAX_FRAME_BYTES: usize = 64 * 1024;
pub const MAX_BATCH_EVENTS: usize = 512;
pub const MAX_EXECUTABLE_PATH_BYTES: usize = 1024;
pub const MAX_IDENTITY_BYTES: usize = 512;
pub const MAX_APP_USER_MODEL_ID_BYTES: usize = 512;
pub const MAX_PACKAGE_IDENTITY_BYTES: usize = 512;
pub const MAX_VIRTUAL_DESKTOP_ID_BYTES: usize = 128;
/// The most keys one event or preview counts.
pub const MAX_KEY_COUNTS: usize = 1024;
pub const NONCE_BYTES: usize = 32;
pub const COLLECTOR_RUN_ID_BYTES: usize = 16;
pub const COLLECTOR_RESET_REQUEST_FILE: &str = "collector-reset.request";
pub const COLLECTOR_RESET_PAUSED_FILE: &str = "collector-reset.paused";
/// The core writes this to ask the collector to finish its run and exit.
pub const COLLECTOR_STOP_REQUEST_FILE: &str = "collector-stop.request";
/// Stop request contents: Windows is shutting down or restarting, so the run ends with a system end marker.
pub const COLLECTOR_STOP_SHUTDOWN: &[u8] = b"shutdown";
/// Stop request contents: Timelens is quitting while Windows keeps running; no system end marker.
pub const COLLECTOR_STOP_QUIT: &[u8] = b"stop";
pub const COLLECTOR_SPOOL_FILE: &str = "collector.spool";
pub const COLLECTOR_SPOOL_KEY_FILE: &str = "collector-spool-key.dpapi";
pub const COLLECTOR_TRAY_STATE_FILE: &str = "collector-tray-state.dpapi";
/// Appended to the spool, spool key and tray state when the collector finds them
/// unreadable at startup and moves them aside. Clearing data removes these copies.
pub const COLLECTOR_QUARANTINE_SUFFIX: &str = ".corrupt";

#[derive(Debug, thiserror::Error)]
pub enum IpcError {
    #[error("Windows IPC error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid IPC message: {0}")]
    InvalidMessage(String),
    #[error("failed to encode IPC message: {0}")]
    Encode(#[from] prost::EncodeError),
    #[error("failed to decode IPC message: {0}")]
    Decode(#[from] prost::DecodeError),
    #[error("peer authentication failed: {0}")]
    PeerAuthentication(String),
    #[error("authenticated event batch was rejected: {0}")]
    BatchRejected(String),
    #[error("authenticated event batch can never be persisted: {0}")]
    BatchRejectedPermanently(String),
}

pub type Result<T> = std::result::Result<T, IpcError>;
