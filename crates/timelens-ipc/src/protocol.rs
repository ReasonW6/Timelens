use std::io::{Read, Write};

use prost::{Enumeration, Message, Oneof};

use crate::{
    COLLECTOR_RUN_ID_BYTES, IpcError, MAX_APP_USER_MODEL_ID_BYTES, MAX_BATCH_EVENTS,
    MAX_EXECUTABLE_PATH_BYTES, MAX_FRAME_BYTES, MAX_IDENTITY_BYTES, MAX_KEY_COUNTS,
    MAX_PACKAGE_IDENTITY_BYTES, MAX_VIRTUAL_DESKTOP_ID_BYTES, NONCE_BYTES, PROTOCOL_VERSION,
    Result,
};

#[derive(Clone, PartialEq, Message)]
pub struct Envelope {
    #[prost(uint32, tag = "1")]
    pub protocol_version: u32,
    #[prost(oneof = "envelope::Body", tags = "2, 3, 4, 5, 6, 7, 8")]
    pub body: Option<envelope::Body>,
}

pub mod envelope {
    use super::*;

    #[derive(Clone, PartialEq, Oneof)]
    pub enum Body {
        #[prost(message, tag = "2")]
        ClientHello(ClientHello),
        #[prost(message, tag = "3")]
        ServerHello(ServerHello),
        #[prost(message, tag = "4")]
        HandshakeComplete(HandshakeComplete),
        #[prost(message, tag = "5")]
        Heartbeat(Heartbeat),
        #[prost(message, tag = "6")]
        EventBatch(EventBatch),
        #[prost(message, tag = "7")]
        Ack(Ack),
        #[prost(message, tag = "8")]
        LiveInput(LiveInput),
    }
}

#[derive(Clone, PartialEq, Message)]
pub struct ClientHello {
    #[prost(uint32, tag = "1")]
    pub process_id: u32,
    #[prost(uint32, tag = "2")]
    pub session_id: u32,
    #[prost(bytes = "vec", tag = "3")]
    pub nonce: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub struct ServerHello {
    #[prost(uint32, tag = "1")]
    pub process_id: u32,
    #[prost(uint32, tag = "2")]
    pub session_id: u32,
    #[prost(bytes = "vec", tag = "3")]
    pub client_nonce: Vec<u8>,
    #[prost(bytes = "vec", tag = "4")]
    pub server_nonce: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub struct HandshakeComplete {
    #[prost(bytes = "vec", tag = "1")]
    pub server_nonce: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub struct Heartbeat {
    #[prost(uint64, tag = "1")]
    pub sequence: u64,
    #[prost(int64, tag = "2")]
    pub sent_at_unix_ms: i64,
}

#[derive(Clone, PartialEq, Message)]
pub struct EventBatch {
    #[prost(bytes = "vec", tag = "1")]
    pub collector_run_id: Vec<u8>,
    #[prost(uint64, tag = "2")]
    pub first_sequence: u64,
    #[prost(message, repeated, tag = "3")]
    pub events: Vec<CollectorEvent>,
}

#[derive(Clone, PartialEq, Message)]
pub struct CollectorEvent {
    #[prost(int64, tag = "2")]
    pub observed_at_utc_ms: i64,
    #[prost(uint64, tag = "3")]
    pub monotonic_ms: u64,
    #[prost(oneof = "collector_event::Body", tags = "4, 5, 6, 7, 8, 9")]
    pub body: Option<collector_event::Body>,
}

pub mod collector_event {
    use super::*;

    #[derive(Clone, PartialEq, Oneof)]
    pub enum Body {
        #[prost(message, tag = "4")]
        WindowTransition(WindowTransition),
        #[prost(message, tag = "5")]
        MonitoringGap(MonitoringGap),
        #[prost(message, tag = "6")]
        InputMinute(InputMinute),
        #[prost(message, tag = "7")]
        TrayTransition(TrayTransition),
        #[prost(message, tag = "8")]
        SystemInterval(SystemInterval),
        #[prost(message, tag = "9")]
        DailyKeyCounts(DailyKeyCounts),
    }
}

#[derive(Clone, PartialEq, Message)]
pub struct InputMinute {
    #[prost(bool, tag = "10")]
    pub anonymous_only: bool,
    #[prost(int64, tag = "1")]
    pub minute_started_at_utc_ms: i64,
    #[prost(sint32, tag = "2")]
    pub timezone_offset_minutes: i32,
    #[prost(string, tag = "3")]
    pub local_date: String,
    #[prost(string, optional, tag = "4")]
    pub focused_application_identity: Option<String>,
    #[prost(uint32, tag = "5")]
    pub keyboard_count: u32,
    #[prost(uint32, tag = "6")]
    pub left_click_count: u32,
    #[prost(uint32, tag = "7")]
    pub middle_click_count: u32,
    #[prost(uint32, tag = "8")]
    pub right_click_count: u32,
    /// Only collectors before protocol 7 said which keys a minute counted. What
    /// they left in the spool is still accepted, so an update loses nothing; since
    /// then keys arrive apart from the minute, as `DailyKeyCounts`.
    #[prost(message, repeated, tag = "9")]
    pub key_counts: Vec<PhysicalKeyCount>,
}

/// Key presses to add to the daily key frequency of one local date: by physical
/// key, without the minute or the application they were counted in.
#[derive(Clone, PartialEq, Message)]
pub struct DailyKeyCounts {
    #[prost(string, tag = "1")]
    pub local_date: String,
    #[prost(sint32, tag = "2")]
    pub timezone_offset_minutes: i32,
    #[prost(message, repeated, tag = "3")]
    pub key_counts: Vec<PhysicalKeyCount>,
}

/// The attributed input counted so far in the minute the collector has not
/// sealed yet, for the core to show and never store: the minute arrives sealed
/// later as an `InputMinute`. Only while the core shows which keys are pressed
/// does it count them too, by position alone, so every `keyboard_layout` is
/// zero. The core's acknowledgement says whether it wants more of them, and
/// whether with keys. See ticket 20 for what previews may and may not be.
#[derive(Clone, PartialEq, Message)]
pub struct LiveInput {
    #[prost(int64, tag = "1")]
    pub minute_started_at_utc_ms: i64,
    #[prost(string, tag = "2")]
    pub local_date: String,
    #[prost(uint32, tag = "3")]
    pub keyboard_count: u32,
    #[prost(uint32, tag = "4")]
    pub left_click_count: u32,
    #[prost(uint32, tag = "5")]
    pub middle_click_count: u32,
    #[prost(uint32, tag = "6")]
    pub right_click_count: u32,
    #[prost(message, repeated, tag = "7")]
    pub key_counts: Vec<PhysicalKeyCount>,
    /// Only asks whether the core shows previews: it counts nothing, and is not
    /// to be shown.
    #[prost(bool, tag = "8")]
    pub probe: bool,
}

#[derive(Clone, PartialEq, Message)]
pub struct SystemInterval {
    #[prost(string, tag = "1")]
    pub kind: String,
    #[prost(int64, tag = "2")]
    pub started_utc_ms: i64,
    #[prost(uint64, tag = "3")]
    pub duration_ms: u64,
    #[prost(sint32, tag = "4")]
    pub timezone_offset_minutes: i32,
}

#[derive(Clone, PartialEq, Message)]
pub struct PhysicalKeyCount {
    #[prost(uint32, tag = "1")]
    pub scan_code: u32,
    #[prost(uint64, tag = "2")]
    pub keyboard_layout: u64,
    #[prost(uint32, tag = "3")]
    pub count: u32,
}

#[derive(Clone, PartialEq, Message)]
pub struct TrayTransition {
    #[prost(enumeration = "TrayTransitionKind", tag = "1")]
    pub kind: i32,
    #[prost(string, tag = "2")]
    pub application_identity: String,
    #[prost(uint32, tag = "3")]
    pub process_id: u32,
    #[prost(uint64, tag = "4")]
    pub process_started_at_100ns: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Enumeration)]
#[repr(i32)]
pub enum TrayTransitionKind {
    Unspecified = 0,
    Started = 1,
    Ended = 2,
}

#[derive(Clone, PartialEq, Message)]
pub struct MonitoringGap {
    #[prost(int64, tag = "1")]
    pub started_at_utc_ms: i64,
    #[prost(enumeration = "MonitoringGapReason", tag = "2")]
    pub reason: i32,
    /// When it ended, if that was before the event that reports it.
    #[prost(int64, optional, tag = "3")]
    pub ended_at_utc_ms: Option<i64>,
}

#[derive(Clone, PartialEq, Message)]
pub struct WindowTransition {
    #[prost(enumeration = "WindowTransitionKind", tag = "1")]
    pub kind: i32,
    #[prost(message, optional, tag = "2")]
    pub window: Option<WindowObservation>,
}

#[derive(Clone, PartialEq, Message)]
pub struct WindowObservation {
    #[prost(uint64, tag = "1")]
    pub window_id: u64,
    #[prost(uint32, tag = "2")]
    pub process_id: u32,
    #[prost(uint64, tag = "3")]
    pub process_started_at_100ns: u64,
    #[prost(string, tag = "4")]
    pub application_identity: String,
    #[prost(enumeration = "IdentitySource", tag = "5")]
    pub identity_source: i32,
    #[prost(string, optional, tag = "6")]
    pub executable_path: Option<String>,
    #[prost(string, optional, tag = "7")]
    pub app_user_model_id: Option<String>,
    #[prost(string, optional, tag = "8")]
    pub package_identity: Option<String>,
    #[prost(bool, tag = "9")]
    pub displayed: bool,
    #[prost(bool, tag = "10")]
    pub focused: bool,
    #[prost(bool, optional, tag = "11")]
    pub on_current_virtual_desktop: Option<bool>,
    #[prost(string, optional, tag = "12")]
    pub virtual_desktop_id: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Enumeration)]
#[repr(i32)]
pub enum WindowTransitionKind {
    Unspecified = 0,
    Opened = 1,
    Updated = 2,
    Closed = 3,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Enumeration)]
#[repr(i32)]
pub enum IdentitySource {
    Unspecified = 0,
    ExecutablePath = 1,
    Package = 2,
    ProcessAppUserModelId = 3,
    WindowAppUserModelId = 4,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Enumeration)]
#[repr(i32)]
pub enum MonitoringGapReason {
    Unspecified = 0,
    BufferOverflow = 1,
    InputOverflow = 2,
    /// Input reached Windows that the collector's hooks did not see.
    InputInterrupted = 3,
    /// Windows did not say whether the session was locked or connected.
    SessionUnknown = 4,
}

#[derive(Clone, PartialEq, Message)]
pub struct Ack {
    #[prost(uint64, tag = "1")]
    pub through_sequence: u64,
    #[prost(bool, tag = "2")]
    pub accepted: bool,
    /// Set with `accepted = false` when resending the same batch can never succeed.
    #[prost(bool, tag = "3")]
    pub permanent: bool,
    /// Answering live input: whether the next previews should say which keys.
    #[prost(bool, tag = "4")]
    pub keys: bool,
}

impl Envelope {
    pub fn new(body: envelope::Body) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            body: Some(body),
        }
    }

    fn validate(&self) -> Result<()> {
        if self.protocol_version != PROTOCOL_VERSION {
            return Err(IpcError::InvalidMessage(format!(
                "protocol version {} is unsupported; expected {}",
                self.protocol_version, PROTOCOL_VERSION
            )));
        }

        let body = self
            .body
            .as_ref()
            .ok_or_else(|| IpcError::InvalidMessage("message body is missing".to_owned()))?;
        match body {
            envelope::Body::ClientHello(message) => validate_nonce(&message.nonce, "client"),
            envelope::Body::ServerHello(message) => {
                validate_nonce(&message.client_nonce, "echoed client")?;
                validate_nonce(&message.server_nonce, "server")
            }
            envelope::Body::HandshakeComplete(message) => {
                validate_nonce(&message.server_nonce, "echoed server")
            }
            envelope::Body::EventBatch(batch) => validate_event_batch(batch),
            envelope::Body::LiveInput(input) => validate_live_input(input),
            envelope::Body::Heartbeat(_) | envelope::Body::Ack(_) => Ok(()),
        }
    }
}

impl EventBatch {
    pub fn last_sequence(&self) -> Result<u64> {
        let event_offset = self
            .events
            .len()
            .checked_sub(1)
            .ok_or_else(|| IpcError::InvalidMessage("event batch is empty".to_owned()))?;
        self.first_sequence
            .checked_add(event_offset as u64)
            .ok_or_else(|| IpcError::InvalidMessage("event batch sequence overflow".to_owned()))
    }
}

fn validate_event_batch(batch: &EventBatch) -> Result<()> {
    if batch.collector_run_id.len() != COLLECTOR_RUN_ID_BYTES {
        return Err(IpcError::InvalidMessage(format!(
            "collector run ID has {} bytes; expected {COLLECTOR_RUN_ID_BYTES}",
            batch.collector_run_id.len()
        )));
    }
    if batch.first_sequence == 0 {
        return Err(IpcError::InvalidMessage(
            "event batch sequence must start at one or greater".to_owned(),
        ));
    }
    if batch.events.is_empty() || batch.events.len() > MAX_BATCH_EVENTS {
        return Err(IpcError::InvalidMessage(format!(
            "event batch contains {} events; expected 1..={MAX_BATCH_EVENTS}",
            batch.events.len()
        )));
    }
    batch.last_sequence()?;

    for event in &batch.events {
        if event.observed_at_utc_ms <= 0 || event.monotonic_ms > i64::MAX as u64 {
            return Err(IpcError::InvalidMessage(
                "event timestamp is outside the supported range".to_owned(),
            ));
        }
        match event.body.as_ref() {
            Some(collector_event::Body::SystemInterval(interval)) => {
                if !crate::privacy::SYSTEM_KINDS.contains(&interval.kind.as_str())
                    || interval.started_utc_ms <= 0
                    || interval.started_utc_ms > event.observed_at_utc_ms
                    || interval.duration_ms > crate::privacy::MAX_SYSTEM_INTERVAL_MS
                    || !(-1440..=1440).contains(&interval.timezone_offset_minutes)
                {
                    return Err(IpcError::InvalidMessage("invalid system interval".into()));
                }
            }
            Some(collector_event::Body::WindowTransition(transition)) => {
                validate_window_transition(transition)?;
            }
            Some(collector_event::Body::MonitoringGap(gap)) => {
                validate_monitoring_gap(gap, event.observed_at_utc_ms)?;
            }
            Some(collector_event::Body::InputMinute(minute)) => {
                validate_input_minute(minute, event.observed_at_utc_ms)?;
            }
            Some(collector_event::Body::TrayTransition(transition)) => {
                validate_tray_transition(transition)?;
            }
            Some(collector_event::Body::DailyKeyCounts(keys)) => {
                validate_daily_key_counts(keys)?;
            }
            None => {
                return Err(IpcError::InvalidMessage(
                    "collector event body is missing".to_owned(),
                ));
            }
        }
    }
    Ok(())
}

fn validate_tray_transition(transition: &TrayTransition) -> Result<()> {
    let kind = TrayTransitionKind::try_from(transition.kind)
        .map_err(|_| IpcError::InvalidMessage("tray transition kind is invalid".to_owned()))?;
    if kind == TrayTransitionKind::Unspecified
        || transition.process_id == 0
        || transition.process_started_at_100ns == 0
        || transition.process_started_at_100ns > i64::MAX as u64
    {
        return Err(IpcError::InvalidMessage(
            "tray transition facts are invalid".to_owned(),
        ));
    }
    validate_required_string(
        &transition.application_identity,
        MAX_IDENTITY_BYTES,
        "tray application identity",
    )
}

fn validate_input_minute(minute: &InputMinute, observed_at_utc_ms: i64) -> Result<()> {
    if minute.anonymous_only
        && (minute.focused_application_identity.is_some() || !minute.key_counts.is_empty())
    {
        return Err(IpcError::InvalidMessage(
            "anonymous input contains detail".into(),
        ));
    }
    if (!minute.anonymous_only && minute.minute_started_at_utc_ms <= 0)
        || minute.minute_started_at_utc_ms % 60_000 != 0
        || minute.minute_started_at_utc_ms >= observed_at_utc_ms
    {
        return Err(IpcError::InvalidMessage(
            "input minute boundary is invalid".to_owned(),
        ));
    }
    if !(-1_440..=1_440).contains(&minute.timezone_offset_minutes)
        || !valid_local_date(&minute.local_date)
    {
        return Err(IpcError::InvalidMessage(
            "input minute local-time facts are invalid".to_owned(),
        ));
    }
    if let Some(identity) = &minute.focused_application_identity {
        validate_required_string(identity, MAX_IDENTITY_BYTES, "focused application identity")?;
    }
    let keyboard_total = validate_key_counts(&minute.key_counts)?;
    if (!minute.key_counts.is_empty() && keyboard_total != u64::from(minute.keyboard_count))
        || minute
            .keyboard_count
            .saturating_add(minute.left_click_count)
            .saturating_add(minute.middle_click_count)
            .saturating_add(minute.right_click_count)
            == 0
    {
        return Err(IpcError::InvalidMessage(
            "input minute totals are inconsistent".to_owned(),
        ));
    }
    Ok(())
}

fn validate_daily_key_counts(keys: &DailyKeyCounts) -> Result<()> {
    if keys.key_counts.is_empty()
        || !(-1_440..=1_440).contains(&keys.timezone_offset_minutes)
        || !valid_local_date(&keys.local_date)
    {
        return Err(IpcError::InvalidMessage(
            "daily key counts are incomplete".to_owned(),
        ));
    }
    validate_key_counts(&keys.key_counts).map(|_| ())
}

/// Checks that every key is counted once, and returns the key presses in all.
fn validate_key_counts(keys: &[PhysicalKeyCount]) -> Result<u64> {
    if keys.len() > MAX_KEY_COUNTS {
        return Err(IpcError::InvalidMessage(
            "input contains too many physical key counts".to_owned(),
        ));
    }
    let mut seen = std::collections::HashSet::with_capacity(keys.len());
    let mut total = 0_u64;
    for key in keys {
        if key.scan_code > 0x1ff
            || key.count == 0
            || !seen.insert((key.scan_code, key.keyboard_layout))
        {
            return Err(IpcError::InvalidMessage(
                "input physical key counts are invalid".to_owned(),
            ));
        }
        // At most MAX_KEY_COUNTS u32 values, which cannot overflow a u64.
        total += u64::from(key.count);
    }
    Ok(total)
}

fn validate_live_input(input: &LiveInput) -> Result<()> {
    if input.minute_started_at_utc_ms <= 0
        || input.minute_started_at_utc_ms % 60_000 != 0
        || !valid_local_date(&input.local_date)
        || input.key_counts.len() > MAX_KEY_COUNTS
        || (input.probe
            && (!input.key_counts.is_empty()
                || input.keyboard_count > 0
                || input.left_click_count > 0
                || input.middle_click_count > 0
                || input.right_click_count > 0))
    {
        return Err(IpcError::InvalidMessage("live input is invalid".to_owned()));
    }
    if input.key_counts.is_empty() {
        return Ok(());
    }
    let mut seen = std::collections::HashSet::with_capacity(input.key_counts.len());
    let mut keyboard_total = 0_u64;
    for key in &input.key_counts {
        if key.scan_code > 0x1ff
            || key.keyboard_layout != 0
            || key.count == 0
            || !seen.insert(key.scan_code)
        {
            return Err(IpcError::InvalidMessage(
                "live input physical key counts are invalid".to_owned(),
            ));
        }
        keyboard_total += u64::from(key.count);
    }
    // Keys, once counted, account for every key press.
    if keyboard_total != u64::from(input.keyboard_count) {
        return Err(IpcError::InvalidMessage(
            "live input totals are inconsistent".to_owned(),
        ));
    }
    Ok(())
}

fn valid_local_date(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| matches!(index, 4 | 7) || byte.is_ascii_digit())
}

fn validate_window_transition(transition: &WindowTransition) -> Result<()> {
    let kind = WindowTransitionKind::try_from(transition.kind)
        .map_err(|_| IpcError::InvalidMessage("window transition kind is invalid".to_owned()))?;
    if kind == WindowTransitionKind::Unspecified {
        return Err(IpcError::InvalidMessage(
            "window transition kind is unspecified".to_owned(),
        ));
    }
    let window = transition.window.as_ref().ok_or_else(|| {
        IpcError::InvalidMessage("window transition facts are missing".to_owned())
    })?;
    validate_window(window)
}

fn validate_monitoring_gap(gap: &MonitoringGap, observed_at_utc_ms: i64) -> Result<()> {
    let ended_at_utc_ms = gap.ended_at_utc_ms.unwrap_or(observed_at_utc_ms);
    if gap.started_at_utc_ms <= 0
        || gap.started_at_utc_ms > ended_at_utc_ms
        || ended_at_utc_ms > observed_at_utc_ms
    {
        return Err(IpcError::InvalidMessage(
            "monitoring gap range is invalid".to_owned(),
        ));
    }
    let reason = MonitoringGapReason::try_from(gap.reason)
        .map_err(|_| IpcError::InvalidMessage("monitoring gap reason is invalid".to_owned()))?;
    if reason == MonitoringGapReason::Unspecified {
        return Err(IpcError::InvalidMessage(
            "monitoring gap reason is unspecified".to_owned(),
        ));
    }
    Ok(())
}

fn validate_window(window: &WindowObservation) -> Result<()> {
    if window.window_id == 0 || window.window_id > i64::MAX as u64 {
        return Err(IpcError::InvalidMessage(
            "window ID is outside the supported range".to_owned(),
        ));
    }
    if window.process_id == 0 || window.process_started_at_100ns == 0 {
        return Err(IpcError::InvalidMessage(
            "window process identity is incomplete".to_owned(),
        ));
    }
    validate_required_string(
        &window.application_identity,
        MAX_IDENTITY_BYTES,
        "application identity",
    )?;
    validate_optional_string(
        window.executable_path.as_deref(),
        MAX_EXECUTABLE_PATH_BYTES,
        "executable path",
    )?;
    validate_optional_string(
        window.app_user_model_id.as_deref(),
        MAX_APP_USER_MODEL_ID_BYTES,
        "AppUserModelID",
    )?;
    validate_optional_string(
        window.package_identity.as_deref(),
        MAX_PACKAGE_IDENTITY_BYTES,
        "package identity",
    )?;
    validate_optional_string(
        window.virtual_desktop_id.as_deref(),
        MAX_VIRTUAL_DESKTOP_ID_BYTES,
        "virtual desktop ID",
    )?;

    let source = IdentitySource::try_from(window.identity_source).map_err(|_| {
        IpcError::InvalidMessage("application identity source is invalid".to_owned())
    })?;
    let expected_prefix = match source {
        IdentitySource::Unspecified => {
            return Err(IpcError::InvalidMessage(
                "application identity source is unspecified".to_owned(),
            ));
        }
        IdentitySource::ExecutablePath => {
            if window.executable_path.is_none() {
                return Err(IpcError::InvalidMessage(
                    "path identity is missing its executable path".to_owned(),
                ));
            }
            "path:"
        }
        IdentitySource::Package => "package:",
        IdentitySource::ProcessAppUserModelId | IdentitySource::WindowAppUserModelId => "aumid:",
    };
    if !window.application_identity.starts_with(expected_prefix) {
        return Err(IpcError::InvalidMessage(
            "application identity does not match its declared source".to_owned(),
        ));
    }
    Ok(())
}

fn validate_required_string(value: &str, maximum: usize, label: &str) -> Result<()> {
    if value.is_empty() || value.len() > maximum || value.contains('\0') {
        return Err(IpcError::InvalidMessage(format!(
            "{label} is outside the protocol limit"
        )));
    }
    Ok(())
}

fn validate_optional_string(value: Option<&str>, maximum: usize, label: &str) -> Result<()> {
    if let Some(value) = value {
        validate_required_string(value, maximum, label)?;
    }
    Ok(())
}

fn validate_nonce(nonce: &[u8], label: &str) -> Result<()> {
    if nonce.len() != NONCE_BYTES {
        return Err(IpcError::InvalidMessage(format!(
            "{label} nonce has {} bytes; expected {NONCE_BYTES}",
            nonce.len()
        )));
    }
    Ok(())
}

pub(crate) fn write_frame(writer: &mut impl Write, message: &Envelope) -> Result<()> {
    message.validate()?;
    let encoded_len = message.encoded_len();
    if encoded_len == 0 || encoded_len > MAX_FRAME_BYTES {
        return Err(IpcError::InvalidMessage(format!(
            "encoded frame length {encoded_len} is outside 1..={MAX_FRAME_BYTES}"
        )));
    }

    let mut buffer = Vec::with_capacity(encoded_len);
    message.encode(&mut buffer)?;
    writer.write_all(&(buffer.len() as u32).to_le_bytes())?;
    writer.write_all(&buffer)?;
    writer.flush()?;
    Ok(())
}

pub(crate) fn read_frame(reader: &mut impl Read) -> Result<Envelope> {
    let mut length_bytes = [0_u8; 4];
    reader.read_exact(&mut length_bytes)?;
    let length = u32::from_le_bytes(length_bytes) as usize;
    if length == 0 || length > MAX_FRAME_BYTES {
        return Err(IpcError::InvalidMessage(format!(
            "frame length {length} is outside 1..={MAX_FRAME_BYTES}"
        )));
    }

    let mut buffer = vec![0_u8; length];
    reader.read_exact(&mut buffer)?;
    let message = Envelope::decode(buffer.as_slice())?;
    message.validate()?;
    Ok(message)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_batch() -> EventBatch {
        EventBatch {
            collector_run_id: vec![7; COLLECTOR_RUN_ID_BYTES],
            first_sequence: 1,
            events: vec![CollectorEvent {
                observed_at_utc_ms: 1_700_000_000_000,
                monotonic_ms: 25,
                body: Some(collector_event::Body::WindowTransition(WindowTransition {
                    kind: WindowTransitionKind::Opened as i32,
                    window: Some(WindowObservation {
                        window_id: 100,
                        process_id: 200,
                        process_started_at_100ns: 300,
                        application_identity: "path:c:\\apps\\sample.exe".to_owned(),
                        identity_source: IdentitySource::ExecutablePath as i32,
                        executable_path: Some(r"C:\Apps\Sample.exe".to_owned()),
                        app_user_model_id: None,
                        package_identity: None,
                        displayed: true,
                        focused: true,
                        on_current_virtual_desktop: Some(true),
                        virtual_desktop_id: Some("desktop".to_owned()),
                    }),
                })),
            }],
        }
    }

    #[test]
    fn round_trips_a_valid_heartbeat() {
        let message = Envelope::new(envelope::Body::Heartbeat(Heartbeat {
            sequence: 7,
            sent_at_unix_ms: 1234,
        }));
        let mut bytes = Vec::new();

        write_frame(&mut bytes, &message).unwrap();
        let decoded = read_frame(&mut bytes.as_slice()).unwrap();

        assert_eq!(decoded, message);
    }

    #[test]
    fn live_input_round_trips_with_or_without_keys_by_position_only() {
        let input = LiveInput {
            minute_started_at_utc_ms: 1_700_000_040_000,
            local_date: "2023-11-15".into(),
            keyboard_count: 3,
            right_click_count: 1,
            key_counts: vec![
                PhysicalKeyCount {
                    scan_code: 0x1e,
                    keyboard_layout: 0,
                    count: 2,
                },
                PhysicalKeyCount {
                    scan_code: 0x11c,
                    keyboard_layout: 0,
                    count: 1,
                },
            ],
            ..Default::default()
        };
        let message = Envelope::new(envelope::Body::LiveInput(input.clone()));
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &message).unwrap();
        assert_eq!(read_frame(&mut bytes.as_slice()).unwrap(), message);
        // Totals alone, while the core does not show which keys.
        write_frame(
            &mut Vec::new(),
            &Envelope::new(envelope::Body::LiveInput(LiveInput {
                key_counts: Vec::new(),
                ..input.clone()
            })),
        )
        .unwrap();
        // A question whether the core shows previews counts nothing.
        for (probe, valid) in [
            (
                LiveInput {
                    minute_started_at_utc_ms: input.minute_started_at_utc_ms,
                    local_date: input.local_date.clone(),
                    probe: true,
                    ..Default::default()
                },
                true,
            ),
            (
                LiveInput {
                    probe: true,
                    ..input.clone()
                },
                false,
            ),
        ] {
            let probe = Envelope::new(envelope::Body::LiveInput(probe));
            assert_eq!(write_frame(&mut Vec::new(), &probe).is_ok(), valid);
        }
        // An empty minute says the previous one was sealed.
        let empty = LiveInput {
            keyboard_count: 0,
            right_click_count: 0,
            key_counts: Vec::new(),
            ..input.clone()
        };
        write_frame(
            &mut Vec::new(),
            &Envelope::new(envelope::Body::LiveInput(empty)),
        )
        .unwrap();

        for broken in [
            // Keys that do not add up to the total.
            LiveInput {
                keyboard_count: 2,
                ..input.clone()
            },
            LiveInput {
                minute_started_at_utc_ms: 1_700_000_041_000,
                ..input.clone()
            },
            LiveInput {
                local_date: "2023-1-15".into(),
                ..input.clone()
            },
            // A layout says more than the position.
            LiveInput {
                key_counts: vec![PhysicalKeyCount {
                    scan_code: 0x1e,
                    keyboard_layout: 0x0409_0409,
                    count: 3,
                }],
                ..input.clone()
            },
            // The same key twice.
            LiveInput {
                key_counts: vec![
                    PhysicalKeyCount {
                        scan_code: 0x1e,
                        keyboard_layout: 0,
                        count: 2,
                    },
                    PhysicalKeyCount {
                        scan_code: 0x1e,
                        keyboard_layout: 0,
                        count: 1,
                    },
                ],
                ..input.clone()
            },
        ] {
            let message = Envelope::new(envelope::Body::LiveInput(broken));
            assert!(write_frame(&mut Vec::new(), &message).is_err());
        }
    }

    #[test]
    fn rejects_an_unsupported_protocol_version() {
        let message = Envelope {
            protocol_version: PROTOCOL_VERSION + 1,
            body: Some(envelope::Body::Heartbeat(Heartbeat {
                sequence: 1,
                sent_at_unix_ms: 0,
            })),
        };

        let error = write_frame(&mut Vec::new(), &message).unwrap_err();
        assert!(error.to_string().contains("unsupported"));
    }

    #[test]
    fn rejects_an_oversized_executable_path() {
        let mut batch = valid_batch();
        let Some(collector_event::Body::WindowTransition(transition)) =
            batch.events[0].body.as_mut()
        else {
            unreachable!()
        };
        transition.window.as_mut().unwrap().executable_path =
            Some("x".repeat(MAX_EXECUTABLE_PATH_BYTES + 1));
        let message = Envelope::new(envelope::Body::EventBatch(batch));

        let error = write_frame(&mut Vec::new(), &message).unwrap_err();
        assert!(error.to_string().contains("executable path"));
    }

    #[test]
    fn round_trips_a_valid_window_batch() {
        let message = Envelope::new(envelope::Body::EventBatch(valid_batch()));
        let mut bytes = Vec::new();

        write_frame(&mut bytes, &message).unwrap();
        let decoded = read_frame(&mut bytes.as_slice()).unwrap();

        assert_eq!(decoded, message);
    }

    #[test]
    fn round_trips_and_validates_a_monitoring_gap() {
        let mut batch = valid_batch();
        batch.events[0].body = Some(collector_event::Body::MonitoringGap(MonitoringGap {
            started_at_utc_ms: 1_699_999_999_000,
            reason: MonitoringGapReason::BufferOverflow as i32,
            ended_at_utc_ms: None,
        }));
        let message = Envelope::new(envelope::Body::EventBatch(batch.clone()));
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &message).unwrap();
        assert_eq!(read_frame(&mut bytes.as_slice()).unwrap(), message);

        let Some(collector_event::Body::MonitoringGap(gap)) = batch.events[0].body.as_mut() else {
            unreachable!()
        };
        let (started, observed) = (gap.started_at_utc_ms, 1_700_000_000_000);
        for (started, ended, valid) in [
            (observed + 1, None, false),
            (started, Some(started), true),
            (started, Some(observed), true),
            (started, Some(observed + 1), false),
            (started, Some(started - 1), false),
        ] {
            let mut gap = gap.clone();
            gap.started_at_utc_ms = started;
            gap.ended_at_utc_ms = ended;
            assert_eq!(
                validate_monitoring_gap(&gap, observed).is_ok(),
                valid,
                "{started} {ended:?}"
            );
        }
    }

    #[test]
    fn round_trips_and_validates_an_input_minute() {
        let mut batch = valid_batch();
        batch.events[0].observed_at_utc_ms = 1_700_000_040_000;
        batch.events[0].body = Some(collector_event::Body::InputMinute(InputMinute {
            anonymous_only: false,
            minute_started_at_utc_ms: 1_699_999_980_000,
            timezone_offset_minutes: 480,
            local_date: "2023-11-15".to_owned(),
            focused_application_identity: Some("path:c:\\apps\\sample.exe".to_owned()),
            keyboard_count: 2,
            left_click_count: 1,
            middle_click_count: 0,
            right_click_count: 0,
            key_counts: vec![PhysicalKeyCount {
                scan_code: 0x1e,
                keyboard_layout: 0x0804_0804,
                count: 2,
            }],
        }));
        let message = Envelope::new(envelope::Body::EventBatch(batch.clone()));
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &message).unwrap();
        assert_eq!(read_frame(&mut bytes.as_slice()).unwrap(), message);

        let Some(collector_event::Body::InputMinute(minute)) = batch.events[0].body.as_mut() else {
            unreachable!()
        };
        minute.keyboard_count = 3;
        let error = write_frame(
            &mut Vec::new(),
            &Envelope::new(envelope::Body::EventBatch(batch)),
        )
        .unwrap_err();
        assert!(error.to_string().contains("totals"));
    }

    #[test]
    fn keys_travel_by_date_apart_from_the_minute_that_counted_them() {
        let mut batch = valid_batch();
        batch.events[0].observed_at_utc_ms = 1_700_000_040_000;
        let minute = InputMinute {
            minute_started_at_utc_ms: 1_699_999_980_000,
            timezone_offset_minutes: 480,
            local_date: "2023-11-15".to_owned(),
            keyboard_count: 2,
            ..Default::default()
        };
        let keys = DailyKeyCounts {
            local_date: "2023-11-15".to_owned(),
            timezone_offset_minutes: 480,
            key_counts: vec![PhysicalKeyCount {
                scan_code: 0x1e,
                keyboard_layout: 0x0804_0804,
                count: 2,
            }],
        };
        batch.events[0].body = Some(collector_event::Body::DailyKeyCounts(keys.clone()));
        batch.events.push(CollectorEvent {
            body: Some(collector_event::Body::InputMinute(minute)),
            ..batch.events[0].clone()
        });
        let message = Envelope::new(envelope::Body::EventBatch(batch.clone()));
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &message).unwrap();
        assert_eq!(read_frame(&mut bytes.as_slice()).unwrap(), message);

        for broken in [
            DailyKeyCounts {
                key_counts: Vec::new(),
                ..keys.clone()
            },
            DailyKeyCounts {
                local_date: "2023-1-15".to_owned(),
                ..keys.clone()
            },
            DailyKeyCounts {
                key_counts: vec![keys.key_counts[0].clone(); 2],
                ..keys.clone()
            },
        ] {
            batch.events[0].body = Some(collector_event::Body::DailyKeyCounts(broken));
            let message = Envelope::new(envelope::Body::EventBatch(batch.clone()));
            assert!(write_frame(&mut Vec::new(), &message).is_err());
        }
    }

    #[test]
    fn round_trips_and_validates_a_tray_transition() {
        let mut batch = valid_batch();
        batch.events[0].body = Some(collector_event::Body::TrayTransition(TrayTransition {
            kind: TrayTransitionKind::Started as i32,
            application_identity: "path:c:\\apps\\sample.exe".to_owned(),
            process_id: 200,
            process_started_at_100ns: 300,
        }));
        let message = Envelope::new(envelope::Body::EventBatch(batch.clone()));
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &message).unwrap();
        assert_eq!(read_frame(&mut bytes.as_slice()).unwrap(), message);

        let Some(collector_event::Body::TrayTransition(transition)) = batch.events[0].body.as_mut()
        else {
            unreachable!()
        };
        transition.process_id = 0;
        let error = write_frame(
            &mut Vec::new(),
            &Envelope::new(envelope::Body::EventBatch(batch)),
        )
        .unwrap_err();
        assert!(error.to_string().contains("tray transition facts"));
    }

    #[test]
    fn rejects_invalid_run_ids_and_identity_sources() {
        let mut batch = valid_batch();
        batch.collector_run_id.pop();
        let error = write_frame(
            &mut Vec::new(),
            &Envelope::new(envelope::Body::EventBatch(batch)),
        )
        .unwrap_err();
        assert!(error.to_string().contains("run ID"));

        let mut batch = valid_batch();
        let Some(collector_event::Body::WindowTransition(transition)) =
            batch.events[0].body.as_mut()
        else {
            unreachable!()
        };
        transition.window.as_mut().unwrap().application_identity = "aumid:wrong".to_owned();
        let error = write_frame(
            &mut Vec::new(),
            &Envelope::new(envelope::Body::EventBatch(batch)),
        )
        .unwrap_err();
        assert!(error.to_string().contains("declared source"));
    }

    #[test]
    fn rejects_a_frame_length_before_allocating_it() {
        let mut bytes = ((MAX_FRAME_BYTES + 1) as u32).to_le_bytes().to_vec();
        bytes.extend_from_slice(&[0_u8; 8]);

        let error = read_frame(&mut bytes.as_slice()).unwrap_err();
        assert!(error.to_string().contains("frame length"));
    }
}
