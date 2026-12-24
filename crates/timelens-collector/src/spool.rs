use std::{
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    mem::size_of,
    os::windows::ffi::OsStrExt,
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    ptr::null_mut,
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use prost::Message;
use timelens_ipc::{
    COLLECTOR_QUARANTINE_SUFFIX, COLLECTOR_SPOOL_FILE, COLLECTOR_SPOOL_KEY_FILE,
    COLLECTOR_TRAY_STATE_FILE, CollectorEvent, EventBatch, MonitoringGap, MonitoringGapReason,
    TrayTransition, collector_event, dpapi, new_collector_run_id,
    plain_file::{create_anew, is_plain_file},
};
use windows_sys::Win32::{
    Foundation::{ERROR_INVALID_DATA, ERROR_INVALID_PARAMETER, NTE_BAD_DATA},
    Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom},
    Storage::FileSystem::{
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE, MOVEFILE_REPLACE_EXISTING,
        MOVEFILE_WRITE_THROUGH, MoveFileExW,
    },
};
use zeroize::Zeroizing;

pub const SPOOL_FILE_NAME: &str = COLLECTOR_SPOOL_FILE;
pub const SPOOL_KEY_FILE_NAME: &str = COLLECTOR_SPOOL_KEY_FILE;
pub const TRAY_STATE_FILE_NAME: &str = COLLECTOR_TRAY_STATE_FILE;
pub const SPOOL_FILE_BYTES: u64 = 32 * 1024 * 1024;

const DATA_OFFSET: u64 = 4096;
const HEADER_SLOT_BYTES: usize = 512;
const HEADER_MAGIC: &[u8; 8] = b"TLSPOOL1";
const HEADER_VERSION: u32 = 1;
const HEADER_CRC_OFFSET: usize = 56;
const RECORD_MAGIC: u32 = 0x544C_5243;
const RECORD_HEADER_BYTES: usize = 12;
const KEY_MAGIC: &[u8; 8] = b"TLSPKEY1";
const KEY_BYTES: usize = 32;
const DPAPI_LABEL: &[u8] = b"Timelens collector spool v1";
const TRAY_STATE_MAGIC: &[u8; 8] = b"TLTRAY1\0";
/// How many failed decryptions in a row may still be Windows' momentary trouble
/// rather than the data's.
pub const UNREADABLE_AFTER: u32 = 5;
const OPEN_RETRY_INTERVAL: Duration = Duration::from_secs(1);
/// A run that cannot be delivered goes on as a new one once it takes up this share
/// of the spool. A full spool drops its oldest run, so this is how much is lost at
/// a time.
const RUN_SHARE: u64 = 8;

/// Whether a run should end and go on as a new one.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RunLength {
    Short,
    /// It should, at the next good moment.
    Long,
    /// It should at once.
    Overlong,
}

pub struct PendingSpool {
    file: File,
    key: Zeroizing<Vec<u8>>,
    header: Header,
    active_header_slot: usize,
    data_capacity: u64,
    key_path: PathBuf,
    tray_state_path: PathBuf,
    /// Changes whenever another batch becomes the front.
    front_id: u64,
    /// The run pushed last, and how much of it was pushed since the spool was
    /// last empty.
    newest_run: Vec<u8>,
    newest_run_bytes: u64,
    #[cfg(test)]
    stop_before_the_gap_counts: bool,
    /// How many reads of the front fail from here on.
    #[cfg(test)]
    pub failing_reads: u32,
    /// How many commits are not known to have reached the disk from here on.
    #[cfg(test)]
    pub failing_commits: u32,
}

/// Which batch was at the front, to remove that one and no other.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrontId {
    id: u64,
    total: u64,
}

#[derive(Clone, PartialEq, Message)]
struct PersistedTrayState {
    #[prost(message, repeated, tag = "1")]
    transitions: Vec<TrayTransition>,
    #[prost(uint32, tag = "2")]
    version: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Header {
    generation: u64,
    head: u64,
    tail: u64,
    used: u64,
    count: u64,
}

impl PendingSpool {
    /// Open the spool, or move an unreadable one aside and start empty. I/O errors
    /// are returned unchanged because they may be transient (for example a sharing
    /// violation); only content that can never be decoded is set aside. The core
    /// records the undelivered span as a collector-restart gap.
    ///
    /// Windows failing to decrypt may be momentary as well, right after logon for
    /// example. It counts against the content once it has failed repeatedly while
    /// decrypting anything else works.
    pub fn open_or_quarantine(data_directory: &Path) -> Result<Self> {
        let mut failures = 0;
        let error = loop {
            match Self::open(data_directory) {
                Err(error) if is_decryption_failure(&error) => {
                    failures += 1;
                    if is_unreadable(failures) {
                        break error;
                    }
                    if failures > UNREADABLE_AFTER {
                        return Err(error);
                    }
                    thread::sleep(OPEN_RETRY_INTERVAL);
                }
                Err(error) if !is_io_error(&error) => break error,
                opened => return opened,
            }
        };
        eprintln!(
            "collector spool is unreadable and was moved aside; starting an empty spool: {error:#}"
        );
        // Keep the key and the tray seed when only the spool itself is damaged.
        quarantine_file(&data_directory.join(SPOOL_FILE_NAME))?;
        match Self::open(data_directory) {
            Err(error) if !is_io_error(&error) || is_decryption_failure(&error) => {
                for name in [SPOOL_KEY_FILE_NAME, TRAY_STATE_FILE_NAME] {
                    quarantine_file(&data_directory.join(name))?;
                }
                Self::open(data_directory)
            }
            opened => opened,
        }
    }

    pub fn open(data_directory: &Path) -> Result<Self> {
        fs::create_dir_all(data_directory).with_context(|| {
            format!(
                "failed to create collector data directory {}",
                data_directory.display()
            )
        })?;
        Self::open_paths(
            &data_directory.join(SPOOL_FILE_NAME),
            &data_directory.join(SPOOL_KEY_FILE_NAME),
            SPOOL_FILE_BYTES,
        )
    }

    #[cfg(test)]
    pub fn open_sized(data_directory: &Path, file_bytes: u64) -> Result<Self> {
        Self::open_paths(
            &data_directory.join(SPOOL_FILE_NAME),
            &data_directory.join(SPOOL_KEY_FILE_NAME),
            file_bytes,
        )
    }

    fn open_paths(spool_path: &Path, key_path: &Path, file_bytes: u64) -> Result<Self> {
        if file_bytes <= DATA_OFFSET + RECORD_HEADER_BYTES as u64 {
            bail!("collector spool capacity is too small");
        }
        let spool_existed = spool_path.exists();
        let tray_state_path = spool_path.with_file_name(TRAY_STATE_FILE_NAME);
        if spool_existed && !key_path.exists() {
            bail!(
                "collector spool key is missing for {}",
                spool_path.display()
            );
        }
        let key = load_or_create_key(key_path)?;
        // No delete sharing: while the collector runs, its directory can never be
        // emptied and turned into a junction behind it.
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(spool_path)
            .with_context(|| format!("failed to open collector spool {}", spool_path.display()))?;
        if !is_plain_file(&file)? {
            bail!(
                "collector spool is a link to another file: {}",
                spool_path.display()
            );
        }
        let existing_length = file.metadata()?.len();
        let data_capacity = file_bytes - DATA_OFFSET;

        if !spool_existed || existing_length == 0 {
            file.set_len(file_bytes)?;
            let header = Header {
                generation: 1,
                head: 0,
                tail: 0,
                used: 0,
                count: 0,
            };
            write_header_slot(&mut file, 0, &header)?;
            file.sync_data()?;
            return Ok(Self {
                file,
                key,
                header,
                active_header_slot: 0,
                data_capacity,
                key_path: key_path.to_owned(),
                tray_state_path,
                front_id: 0,
                newest_run: Vec::new(),
                newest_run_bytes: 0,
                #[cfg(test)]
                stop_before_the_gap_counts: false,
                #[cfg(test)]
                failing_reads: 0,
                #[cfg(test)]
                failing_commits: 0,
            });
        }
        if existing_length != file_bytes {
            bail!(
                "collector spool has {} bytes; expected {file_bytes}",
                existing_length
            );
        }

        let candidates = [
            read_header_slot(&mut file, 0, data_capacity)?,
            read_header_slot(&mut file, 1, data_capacity)?,
        ];
        let (active_header_slot, header) = candidates
            .into_iter()
            .enumerate()
            .filter_map(|(slot, header)| header.map(|header| (slot, header)))
            .max_by_key(|(_, header)| header.generation)
            .context("collector spool has no valid header")?;

        let mut spool = Self {
            file,
            key,
            header,
            active_header_slot,
            data_capacity,
            key_path: key_path.to_owned(),
            tray_state_path,
            front_id: 0,
            newest_run: Vec::new(),
            newest_run_bytes: 0,
            #[cfg(test)]
            stop_before_the_gap_counts: false,
            #[cfg(test)]
            failing_reads: 0,
            #[cfg(test)]
            failing_commits: 0,
        };
        spool.validate_records()?;
        Ok(spool)
    }

    #[cfg(test)]
    pub fn len(&self) -> u64 {
        self.header.count
    }

    pub fn is_empty(&self) -> bool {
        self.header.count == 0
    }

    pub fn push(&mut self, batch: &EventBatch) -> Result<bool> {
        batch
            .last_sequence()
            .context("collector spool rejected an empty or overflowing batch")?;
        let record = self.encode_record(batch)?;
        let total = record.len() as u64;
        if total > self.data_capacity {
            bail!("collector event batch is larger than the entire spool");
        }
        if self.data_capacity - self.header.used < total {
            return Ok(false);
        }
        self.write_circular(self.header.tail, &record)?;
        self.file.sync_data()?;

        let before = self.header;
        self.header.tail = (self.header.tail + total) % self.data_capacity;
        self.header.used += total;
        self.header.count += 1;
        if let Err(error) = self.commit_header() {
            // Pushed again, the batch goes where it was.
            self.header = before;
            return Err(error);
        }
        if self.newest_run != batch.collector_run_id {
            self.newest_run.clone_from(&batch.collector_run_id);
            self.newest_run_bytes = 0;
        }
        self.newest_run_bytes += total;
        Ok(true)
    }

    fn encode_record(&self, batch: &EventBatch) -> Result<Vec<u8>> {
        let plain = Zeroizing::new(batch.encode_to_vec());
        let protected = protect_data(&plain, &self.key)?;
        let length = u32::try_from(protected.len())
            .context("collector spool record length overflow")?
            .to_le_bytes();
        let mut record = Vec::with_capacity(RECORD_HEADER_BYTES + protected.len());
        record.extend_from_slice(&RECORD_MAGIC.to_le_bytes());
        record.extend_from_slice(&length);
        record.extend_from_slice(&crc32fast::hash(&protected).to_le_bytes());
        record.extend_from_slice(&protected);
        Ok(record)
    }

    /// The oldest batch, and which one that is for [`Self::pop`].
    pub fn front(&mut self) -> Result<Option<(EventBatch, FrontId)>> {
        let id = self.front_id;
        Ok(self
            .read_front()?
            .map(|(batch, total)| (batch, FrontId { id, total })))
    }

    /// How much of `run_id` has piled up undelivered.
    pub fn run_length(&self, run_id: &[u8]) -> RunLength {
        let waiting = self.newest_run_bytes.min(self.header.used);
        let share = self.data_capacity / RUN_SHARE;
        if self.newest_run != run_id || waiting < share {
            RunLength::Short
        } else if waiting < 2 * share {
            RunLength::Long
        } else {
            RunLength::Overlong
        }
    }

    /// Makes room by dropping the oldest run, whose batches are of no use without
    /// each other, and leaves a gap over its time in its place. `now` ends the gap
    /// when nothing newer is waiting. Returns whether there was a run to drop
    /// besides `current_run`.
    pub fn evict_oldest_run(&mut self, current_run: &[u8], now: i64) -> Result<bool> {
        let before = self.header;
        let evicted = self.skip_oldest_run(current_run);
        let Ok(Some(mut started_at_utc_ms)) = evicted else {
            self.header = before;
            return evicted.map(|_| false);
        };
        let resumed_at_utc_ms = match self.read_front() {
            Ok(front) => front
                .and_then(|(batch, _)| batch.events.first().map(|event| event.observed_at_utc_ms))
                .unwrap_or(now),
            Err(error) => {
                self.header = before;
                return Err(error);
            }
        };
        started_at_utc_ms = started_at_utc_ms.min(resumed_at_utc_ms);
        // The gap is written over what was dropped, so that must be gone for good
        // first. Should the gap not get there, the core still sees one run end and
        // the next begin, and records the time between as a collector restart.
        self.front_moved();
        if let Err(error) = self.commit_header() {
            self.header = before;
            return Err(error);
        }
        self.push_front(&EventBatch {
            collector_run_id: new_collector_run_id()?,
            first_sequence: 1,
            events: vec![CollectorEvent {
                observed_at_utc_ms: resumed_at_utc_ms,
                monotonic_ms: 0,
                body: Some(collector_event::Body::MonitoringGap(MonitoringGap {
                    started_at_utc_ms,
                    reason: MonitoringGapReason::BufferOverflow as i32,
                    ended_at_utc_ms: None,
                })),
            }],
        })?;
        Ok(true)
    }

    /// Moves the head past the oldest run, without committing it, and returns when
    /// that run's first waiting event was. A gap left by an earlier eviction goes
    /// with the run behind it, or stays when there is none to drop.
    fn skip_oldest_run(&mut self, current_run: &[u8]) -> Result<Option<i64>> {
        let mut dropping = None::<Vec<u8>>;
        let mut started_at_utc_ms = None;
        let mut has_run = false;
        while let Some((batch, total)) = self.read_front()? {
            if dropping.as_ref() != Some(&batch.collector_run_id) {
                if has_run || batch.collector_run_id == current_run {
                    break;
                }
                dropping = Some(batch.collector_run_id.clone());
            }
            let first = &batch.events[0];
            let gap = match &first.body {
                Some(collector_event::Body::MonitoringGap(gap)) => Some(gap.started_at_utc_ms),
                _ => None,
            };
            started_at_utc_ms.get_or_insert(gap.unwrap_or(first.observed_at_utc_ms));
            has_run |= gap.is_none() || batch.events.len() > 1;
            self.skip(total);
        }
        Ok(started_at_utc_ms.filter(|_| has_run))
    }

    /// Puts a batch before the front, in the space of batches already dropped.
    fn push_front(&mut self, batch: &EventBatch) -> Result<()> {
        let record = self.encode_record(batch)?;
        let total = record.len() as u64;
        if self.data_capacity - self.header.used < total {
            bail!("collector spool has no room before its front");
        }
        let head = (self.header.head + self.data_capacity - total) % self.data_capacity;
        self.write_circular(head, &record)?;
        self.file.sync_data()?;
        #[cfg(test)]
        if self.stop_before_the_gap_counts {
            bail!("stopped before the gap counts");
        }
        self.header.head = head;
        self.header.used += total;
        self.header.count += 1;
        self.front_moved();
        self.commit_header()
    }

    fn skip(&mut self, total: u64) {
        self.header.head = (self.header.head + total) % self.data_capacity;
        self.header.used -= total;
        self.header.count -= 1;
        if self.header.count == 0 {
            self.header.head = self.header.tail;
            self.header.used = 0;
        }
    }

    fn front_moved(&mut self) {
        self.front_id += 1;
        if self.header.count == 0 {
            self.newest_run_bytes = 0;
        }
    }

    pub fn oldest_observed_at_utc_ms(&mut self) -> Result<Option<i64>> {
        Ok(self
            .front()?
            .and_then(|(batch, _)| batch.events.first().map(|event| event.observed_at_utc_ms)))
    }

    /// Removes the batch that [`Self::front`] returned with `front`, unless it is
    /// no longer the front.
    pub fn pop(&mut self, front: FrontId) -> Result<bool> {
        if self.header.count == 0 || front.id != self.front_id {
            return Ok(false);
        }
        self.skip(front.total);
        self.front_moved();
        self.commit_header()?;
        Ok(true)
    }

    /// Drop every batch at the front that belongs to `run_id`. Runs are queued in
    /// order, so this removes exactly the undeliverable remainder of that run.
    pub fn discard_run(&mut self, run_id: &[u8]) -> Result<u64> {
        let mut discarded = 0;
        while let Some((front, total)) = self.read_front()? {
            if front.collector_run_id != run_id {
                break;
            }
            self.skip(total);
            discarded += 1;
        }
        if discarded > 0 {
            self.front_moved();
            self.commit_header()?;
        }
        Ok(discarded)
    }

    pub fn reset(&mut self) -> Result<()> {
        // A spool truncated behind the collector's back gets its full size back.
        self.file.set_len(DATA_OFFSET + self.data_capacity)?;
        self.header.head = self.header.tail;
        self.header.used = 0;
        self.header.count = 0;
        self.front_moved();
        self.commit_header()
    }

    pub fn load_tray_state(&self) -> Result<Vec<TrayTransition>> {
        if !self.tray_state_path.exists() {
            return Ok(Vec::new());
        }
        let bytes = fs::read(&self.tray_state_path)?;
        if bytes.len() < 16 || &bytes[..8] != TRAY_STATE_MAGIC {
            bail!("collector tray state file is invalid");
        }
        let protected_length = u32::from_le_bytes(bytes[8..12].try_into()?) as usize;
        let expected_crc = u32::from_le_bytes(bytes[12..16].try_into()?);
        let protected = &bytes[16..];
        if protected.len() != protected_length || crc32fast::hash(protected) != expected_crc {
            bail!("collector tray state file checksum is invalid");
        }
        let plain = unprotect_data(protected, &self.key)?;
        let state = PersistedTrayState::decode(plain.as_slice())
            .context("collector tray state payload is invalid")?;
        if state.version != 1 {
            bail!("collector tray state version is unsupported");
        }
        Ok(state.transitions)
    }

    pub fn save_tray_state(&self, transitions: &[TrayTransition]) -> Result<()> {
        let plain = Zeroizing::new(
            PersistedTrayState {
                transitions: transitions.to_vec(),
                version: 1,
            }
            .encode_to_vec(),
        );
        let protected = protect_data(&plain, &self.key)?;
        replace_file(
            &self.tray_state_path,
            &[
                TRAY_STATE_MAGIC,
                &(protected.len() as u32).to_le_bytes(),
                &crc32fast::hash(&protected).to_le_bytes(),
                &protected,
            ],
        )
        .context("collector tray state replacement failed")
    }

    pub fn rotate_key(&mut self) -> Result<()> {
        self.reset()?;
        let new_key = random_key()?;
        write_key_file(&self.key_path, &new_key)?;
        self.key = new_key;
        self.save_tray_state(&[])
    }

    fn read_front(&mut self) -> Result<Option<(EventBatch, u64)>> {
        if self.header.count == 0 {
            return Ok(None);
        }
        #[cfg(test)]
        if self.failing_reads > 0 {
            self.failing_reads -= 1;
            return Err(DecryptionFailure(io::Error::other("injected")).into());
        }
        let (protected, total) = self.read_record(self.header.head, self.header.used)?;
        let plain = unprotect_data(&protected, &self.key)?;
        let batch = EventBatch::decode(plain.as_slice())
            .context("collector spool contains an invalid event batch")?;
        batch
            .last_sequence()
            .context("collector spool contains an empty or overflowing batch")?;
        Ok(Some((batch, total)))
    }

    fn read_record(&mut self, position: u64, available: u64) -> Result<(Vec<u8>, u64)> {
        if available < RECORD_HEADER_BYTES as u64 {
            bail!("collector spool record header is truncated");
        }
        let header = self.read_circular(position, RECORD_HEADER_BYTES)?;
        let magic = u32::from_le_bytes(header[0..4].try_into()?);
        if magic != RECORD_MAGIC {
            bail!("collector spool record magic is invalid");
        }
        let protected_length = u32::from_le_bytes(header[4..8].try_into()?) as usize;
        let expected_crc = u32::from_le_bytes(header[8..12].try_into()?);
        let total = RECORD_HEADER_BYTES
            .checked_add(protected_length)
            .context("collector spool record length overflow")? as u64;
        if total > available || total > self.data_capacity {
            bail!("collector spool record length is invalid");
        }
        let protected = self.read_circular(
            (position + RECORD_HEADER_BYTES as u64) % self.data_capacity,
            protected_length,
        )?;
        if crc32fast::hash(&protected) != expected_crc {
            bail!("collector spool record checksum does not match");
        }
        Ok((protected, total))
    }

    fn validate_records(&mut self) -> Result<()> {
        let mut position = self.header.head;
        let mut remaining = self.header.used;
        for _ in 0..self.header.count {
            let (_, total) = self.read_record(position, remaining)?;
            position = (position + total) % self.data_capacity;
            remaining -= total;
        }
        if remaining != 0 || position != self.header.tail {
            bail!("collector spool header does not match its records");
        }
        Ok(())
    }

    fn read_circular(&mut self, position: u64, length: usize) -> Result<Vec<u8>> {
        let first = length.min((self.data_capacity - position) as usize);
        let mut bytes = vec![0_u8; length];
        read_exact_at(&mut self.file, DATA_OFFSET + position, &mut bytes[..first])?;
        if first < length {
            read_exact_at(&mut self.file, DATA_OFFSET, &mut bytes[first..])?;
        }
        Ok(bytes)
    }

    fn write_circular(&mut self, position: u64, bytes: &[u8]) -> Result<()> {
        let first = bytes.len().min((self.data_capacity - position) as usize);
        write_all_at(&mut self.file, DATA_OFFSET + position, &bytes[..first])?;
        if first < bytes.len() {
            write_all_at(&mut self.file, DATA_OFFSET, &bytes[first..])?;
        }
        Ok(())
    }

    fn commit_header(&mut self) -> Result<()> {
        self.header.generation = self
            .header
            .generation
            .checked_add(1)
            .context("collector spool header generation overflow")?;
        let next_slot = 1 - self.active_header_slot;
        write_header_slot(&mut self.file, next_slot, &self.header)?;
        #[cfg(test)]
        if self.failing_commits > 0 {
            self.failing_commits -= 1;
            return Err(io::Error::other("injected").into());
        }
        self.file.sync_data()?;
        self.active_header_slot = next_slot;
        Ok(())
    }
}

/// I/O failures may clear on retry; anything else means the stored bytes are unusable.
/// Running out of bytes is not transient: the file is shorter than its header says.
pub fn is_io_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() != std::io::ErrorKind::UnexpectedEof)
    })
}

/// Windows refused to decrypt for a reason that does not blame the data, so the
/// same bytes may well be read later.
#[derive(Debug)]
struct DecryptionFailure(io::Error);

impl std::fmt::Display for DecryptionFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("collector spool decryption failed")
    }
}

impl std::error::Error for DecryptionFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

pub fn is_decryption_failure(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.downcast_ref::<DecryptionFailure>().is_some())
}

/// Whether data that failed to decrypt `failures` times in a row, for reasons
/// that do not blame it, is beyond reading after all: Windows still decrypts
/// what it encrypts now.
pub fn is_unreadable(failures: u32) -> bool {
    failures >= UNREADABLE_AFTER
        && dpapi::protect(KEY_MAGIC, None, DPAPI_LABEL)
            .and_then(|protected| dpapi::unprotect(&protected, DPAPI_LABEL))
            .is_ok()
}

/// What CryptUnprotectData reports for bytes that it did not make, or that
/// changed since.
fn blames_the_data(error: &io::Error) -> bool {
    error.raw_os_error().is_some_and(|code| {
        [
            ERROR_INVALID_DATA as i32,
            ERROR_INVALID_PARAMETER as i32,
            NTE_BAD_DATA,
        ]
        .contains(&code)
    })
}

fn quarantine_file(path: &Path) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let mut target = path.as_os_str().to_owned();
    target.push(COLLECTOR_QUARANTINE_SUFFIX);
    fs::rename(path, &target).with_context(|| {
        format!(
            "failed to move unreadable collector state aside: {}",
            path.display()
        )
    })
}

fn write_header_slot(file: &mut File, slot: usize, header: &Header) -> Result<()> {
    let mut bytes = [0_u8; HEADER_SLOT_BYTES];
    bytes[0..8].copy_from_slice(HEADER_MAGIC);
    bytes[8..12].copy_from_slice(&HEADER_VERSION.to_le_bytes());
    bytes[16..24].copy_from_slice(&header.generation.to_le_bytes());
    bytes[24..32].copy_from_slice(&header.head.to_le_bytes());
    bytes[32..40].copy_from_slice(&header.tail.to_le_bytes());
    bytes[40..48].copy_from_slice(&header.used.to_le_bytes());
    bytes[48..56].copy_from_slice(&header.count.to_le_bytes());
    let checksum = crc32fast::hash(&bytes[..HEADER_CRC_OFFSET]);
    bytes[HEADER_CRC_OFFSET..HEADER_CRC_OFFSET + 4].copy_from_slice(&checksum.to_le_bytes());
    write_all_at(file, (slot * HEADER_SLOT_BYTES) as u64, &bytes)
}

fn read_header_slot(file: &mut File, slot: usize, data_capacity: u64) -> Result<Option<Header>> {
    let mut bytes = [0_u8; HEADER_SLOT_BYTES];
    read_exact_at(file, (slot * HEADER_SLOT_BYTES) as u64, &mut bytes)?;
    if bytes.iter().all(|byte| *byte == 0) {
        return Ok(None);
    }
    if &bytes[0..8] != HEADER_MAGIC
        || u32::from_le_bytes(bytes[8..12].try_into()?) != HEADER_VERSION
    {
        return Ok(None);
    }
    let stored_crc =
        u32::from_le_bytes(bytes[HEADER_CRC_OFFSET..HEADER_CRC_OFFSET + 4].try_into()?);
    if crc32fast::hash(&bytes[..HEADER_CRC_OFFSET]) != stored_crc {
        return Ok(None);
    }
    let header = Header {
        generation: u64::from_le_bytes(bytes[16..24].try_into()?),
        head: u64::from_le_bytes(bytes[24..32].try_into()?),
        tail: u64::from_le_bytes(bytes[32..40].try_into()?),
        used: u64::from_le_bytes(bytes[40..48].try_into()?),
        count: u64::from_le_bytes(bytes[48..56].try_into()?),
    };
    if header.head >= data_capacity
        || header.tail >= data_capacity
        || header.used > data_capacity
        || header.count > data_capacity / RECORD_HEADER_BYTES as u64
        || (header.count == 0 && header.used != 0)
    {
        return Ok(None);
    }
    Ok(Some(header))
}

fn read_exact_at(file: &mut File, offset: u64, bytes: &mut [u8]) -> Result<()> {
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(bytes)?;
    Ok(())
}

fn write_all_at(file: &mut File, offset: u64, bytes: &[u8]) -> Result<()> {
    file.seek(SeekFrom::Start(offset))?;
    file.write_all(bytes)?;
    Ok(())
}

fn load_or_create_key(path: &Path) -> Result<Zeroizing<Vec<u8>>> {
    if path.exists() {
        return load_key(path);
    }
    let key = random_key()?;
    write_key_file(path, &key)?;
    Ok(key)
}

fn write_key_file(path: &Path, key: &[u8]) -> Result<()> {
    let protected = protect_data(key, DPAPI_LABEL)?;
    replace_file(
        path,
        &[
            KEY_MAGIC,
            &(protected.len() as u32).to_le_bytes(),
            &protected,
        ],
    )
    .context("collector spool key replacement failed")
}

/// Writes `parts` beside `path` and then puts that file in its place.
fn replace_file(path: &Path, parts: &[&[u8]]) -> io::Result<()> {
    let temporary = path.with_extension(format!("dpapi.new.{}", std::process::id()));
    let mut file = create_anew(&temporary)?;
    for part in parts {
        file.write_all(part)?;
    }
    file.sync_all()?;
    drop(file);
    let source = wide(&temporary);
    let destination = wide(path);
    // SAFETY: Both paths are NUL-terminated wide strings that live until the call returns.
    if unsafe {
        MoveFileExW(
            source.as_ptr(),
            destination.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    } == 0
    {
        let error = io::Error::last_os_error();
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    Ok(())
}

fn load_key(path: &Path) -> Result<Zeroizing<Vec<u8>>> {
    let bytes = fs::read(path)?;
    if bytes.len() < KEY_MAGIC.len() + size_of::<u32>() || &bytes[..KEY_MAGIC.len()] != KEY_MAGIC {
        bail!("collector spool key file is invalid");
    }
    let length_offset = KEY_MAGIC.len();
    let protected_length =
        u32::from_le_bytes(bytes[length_offset..length_offset + 4].try_into()?) as usize;
    let protected = &bytes[length_offset + 4..];
    if protected.len() != protected_length {
        bail!("collector spool key file length is invalid");
    }
    let key = unprotect_data(protected, DPAPI_LABEL)?;
    if key.len() != KEY_BYTES {
        bail!("collector spool key has an invalid length");
    }
    Ok(key)
}

fn random_key() -> Result<Zeroizing<Vec<u8>>> {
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
        bail!("collector spool key generation failed with status {status}");
    }
    Ok(key)
}

fn protect_data(plain: &[u8], entropy: &[u8]) -> Result<Vec<u8>> {
    match dpapi::protect(plain, Some("Timelens collector spool record"), entropy) {
        Ok(protected) if protected.is_empty() => {
            bail!("collector spool data-protection output is empty")
        }
        Ok(protected) => Ok(protected),
        // Only the text goes on: a refusal by DPAPI is not an I/O error that a
        // later try may clear, see `is_io_error`.
        Err(error) => bail!("collector spool encryption failed: {error}"),
    }
}

fn unprotect_data(protected: &[u8], entropy: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    match dpapi::unprotect(protected, entropy) {
        Ok(plain) if plain.is_empty() => {
            bail!("collector spool data-protection output is empty")
        }
        Ok(plain) => Ok(plain),
        Err(error) if blames_the_data(&error) => {
            bail!("collector spool decryption failed: {error}")
        }
        Err(error) => Err(DecryptionFailure(error).into()),
    }
}

fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain(Some(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use timelens_ipc::{
        CollectorEvent, IdentitySource, TrayTransitionKind, WindowObservation, WindowTransition,
        WindowTransitionKind, collector_event,
    };

    fn batch(sequence: u64, marker: &str) -> EventBatch {
        EventBatch {
            collector_run_id: vec![7; 16],
            first_sequence: sequence,
            events: vec![CollectorEvent {
                observed_at_utc_ms: 1_700_000_000_000 + sequence as i64,
                monotonic_ms: sequence,
                body: Some(collector_event::Body::WindowTransition(WindowTransition {
                    kind: WindowTransitionKind::Opened as i32,
                    window: Some(WindowObservation {
                        window_id: sequence,
                        process_id: 2,
                        process_started_at_100ns: 3,
                        application_identity: format!("path:c:\\{marker}.exe"),
                        identity_source: IdentitySource::ExecutablePath as i32,
                        executable_path: Some(format!(r"C:\{marker}.exe")),
                        app_user_model_id: None,
                        package_identity: None,
                        displayed: true,
                        focused: false,
                        on_current_virtual_desktop: Some(true),
                        virtual_desktop_id: None,
                    }),
                })),
            }],
        }
    }

    fn front(spool: &mut PendingSpool) -> Option<EventBatch> {
        spool.front().unwrap().map(|(batch, _)| batch)
    }

    fn pop(spool: &mut PendingSpool) {
        let (_, id) = spool.front().unwrap().unwrap();
        assert!(spool.pop(id).unwrap());
    }

    #[test]
    fn survives_reopen_and_never_writes_plain_facts() {
        let directory = tempfile::tempdir().unwrap();
        let spool_path = directory.path().join(SPOOL_FILE_NAME);
        let key_path = directory.path().join(SPOOL_KEY_FILE_NAME);
        let first = batch(1, "private-spool-marker");
        let second = batch(2, "second-marker");
        let mut spool = PendingSpool::open_paths(&spool_path, &key_path, 64 * 1024).unwrap();
        assert!(spool.push(&first).unwrap());
        assert!(spool.push(&second).unwrap());
        assert_eq!(spool.len(), 2);
        drop(spool);

        let bytes = fs::read(&spool_path).unwrap();
        assert!(!contains_bytes(&bytes, b"private-spool-marker"));
        let mut reopened = PendingSpool::open_paths(&spool_path, &key_path, 64 * 1024).unwrap();
        assert_eq!(front(&mut reopened), Some(first.clone()));
        pop(&mut reopened);
        assert_eq!(front(&mut reopened), Some(second.clone()));
        pop(&mut reopened);
        assert!(reopened.is_empty());
    }

    #[test]
    fn reports_full_without_discarding_the_oldest_batch() {
        let directory = tempfile::tempdir().unwrap();
        let spool_path = directory.path().join(SPOOL_FILE_NAME);
        let key_path = directory.path().join(SPOOL_KEY_FILE_NAME);
        let first = batch(1, &"a".repeat(900));
        let second = batch(2, &"b".repeat(900));
        let mut spool =
            PendingSpool::open_paths(&spool_path, &key_path, DATA_OFFSET + 4096).unwrap();
        assert!(spool.push(&first).unwrap());
        assert!(!spool.push(&second).unwrap());
        assert_eq!(spool.len(), 1);
        assert_eq!(front(&mut spool), Some(first));
    }

    #[test]
    fn tray_restart_seed_is_encrypted_and_survives_reopen() {
        let directory = tempfile::tempdir().unwrap();
        let spool_path = directory.path().join(SPOOL_FILE_NAME);
        let key_path = directory.path().join(SPOOL_KEY_FILE_NAME);
        let marker = "path:c:\\private-tray-marker.exe";
        let transition = TrayTransition {
            kind: TrayTransitionKind::Started as i32,
            application_identity: marker.to_owned(),
            process_id: 20,
            process_started_at_100ns: 30,
        };
        let spool = PendingSpool::open_paths(&spool_path, &key_path, 64 * 1024).unwrap();
        spool
            .save_tray_state(std::slice::from_ref(&transition))
            .unwrap();
        let state_bytes = fs::read(directory.path().join(TRAY_STATE_FILE_NAME)).unwrap();
        assert!(!contains_bytes(&state_bytes, marker.as_bytes()));
        drop(spool);

        let reopened = PendingSpool::open_paths(&spool_path, &key_path, 64 * 1024).unwrap();
        assert_eq!(reopened.load_tray_state().unwrap(), vec![transition]);
    }

    #[test]
    fn key_rotation_cryptographically_invalidates_pending_records_and_tray_state() {
        let directory = tempfile::tempdir().unwrap();
        let spool_path = directory.path().join(SPOOL_FILE_NAME);
        let key_path = directory.path().join(SPOOL_KEY_FILE_NAME);
        let mut spool = PendingSpool::open_paths(&spool_path, &key_path, 64 * 1024).unwrap();
        spool.push(&batch(1, "clear-marker")).unwrap();
        let old_key = fs::read(&key_path).unwrap();
        spool
            .save_tray_state(&[TrayTransition {
                kind: TrayTransitionKind::Started as i32,
                application_identity: "path:c:\\clear-tray-marker.exe".to_owned(),
                process_id: 20,
                process_started_at_100ns: 30,
            }])
            .unwrap();

        spool.rotate_key().unwrap();
        assert!(spool.is_empty());
        assert!(spool.load_tray_state().unwrap().is_empty());
        assert_ne!(fs::read(&key_path).unwrap(), old_key);
        drop(spool);
        let reopened = PendingSpool::open_paths(&spool_path, &key_path, 64 * 1024).unwrap();
        assert!(reopened.is_empty());
    }

    #[test]
    fn discarding_a_run_keeps_later_runs_in_order() {
        let directory = tempfile::tempdir().unwrap();
        let spool_path = directory.path().join(SPOOL_FILE_NAME);
        let key_path = directory.path().join(SPOOL_KEY_FILE_NAME);
        let mut spool = PendingSpool::open_paths(&spool_path, &key_path, 64 * 1024).unwrap();
        let rejected = [batch(1, "rejected-one"), batch(2, "rejected-two")];
        let mut next_run = batch(1, "next-run");
        next_run.collector_run_id = vec![8; 16];
        for item in rejected.iter().chain(std::iter::once(&next_run)) {
            assert!(spool.push(item).unwrap());
        }

        assert_eq!(spool.discard_run(&[7; 16]).unwrap(), 2);
        assert_eq!(spool.discard_run(&[7; 16]).unwrap(), 0);
        assert_eq!(front(&mut spool), Some(next_run.clone()));
        drop(spool);
        let mut reopened = PendingSpool::open_paths(&spool_path, &key_path, 64 * 1024).unwrap();
        assert_eq!(reopened.len(), 1);
        assert_eq!(front(&mut reopened), Some(next_run));
    }

    #[test]
    fn an_undecodable_spool_is_moved_aside_instead_of_blocking_startup() {
        let directory = tempfile::tempdir().unwrap();
        let mut spool = PendingSpool::open(directory.path()).unwrap();
        assert!(spool.push(&batch(1, "lost-marker")).unwrap());
        drop(spool);
        fs::remove_file(directory.path().join(SPOOL_KEY_FILE_NAME)).unwrap();
        assert!(PendingSpool::open(directory.path()).is_err());

        let recovered = PendingSpool::open_or_quarantine(directory.path()).unwrap();
        assert!(recovered.is_empty());
        let mut moved_aside = directory.path().join(SPOOL_FILE_NAME).into_os_string();
        moved_aside.push(COLLECTOR_QUARANTINE_SUFFIX);
        assert!(Path::new(&moved_aside).is_file());
    }

    #[test]
    fn a_damaged_spool_is_moved_aside_without_losing_the_tray_seed() {
        let directory = tempfile::tempdir().unwrap();
        let transition = TrayTransition {
            kind: TrayTransitionKind::Started as i32,
            application_identity: "path:c:\\tray.exe".to_owned(),
            process_id: 20,
            process_started_at_100ns: 30,
        };
        let mut spool = PendingSpool::open(directory.path()).unwrap();
        assert!(spool.push(&batch(1, "damaged-marker")).unwrap());
        spool
            .save_tray_state(std::slice::from_ref(&transition))
            .unwrap();
        drop(spool);
        let spool_path = directory.path().join(SPOOL_FILE_NAME);
        let mut bytes = fs::read(&spool_path).unwrap();
        bytes[..2 * HEADER_SLOT_BYTES].fill(0xA5);
        fs::write(&spool_path, bytes).unwrap();

        let recovered = PendingSpool::open_or_quarantine(directory.path()).unwrap();
        assert!(recovered.is_empty());
        assert_eq!(recovered.load_tray_state().unwrap(), vec![transition]);
    }

    #[test]
    fn a_later_corruption_replaces_the_earlier_quarantine() {
        let directory = tempfile::tempdir().unwrap();
        let mut moved_aside = directory.path().join(SPOOL_FILE_NAME).into_os_string();
        moved_aside.push(COLLECTOR_QUARANTINE_SUFFIX);
        for marker in ["first-marker", "second-marker"] {
            let mut spool = PendingSpool::open_or_quarantine(directory.path()).unwrap();
            assert!(spool.push(&batch(1, marker)).unwrap());
            drop(spool);
            let corrupted = fs::read(directory.path().join(SPOOL_FILE_NAME)).unwrap();
            fs::remove_file(directory.path().join(SPOOL_KEY_FILE_NAME)).unwrap();

            let recovered = PendingSpool::open_or_quarantine(directory.path()).unwrap();
            assert!(recovered.is_empty());
            assert_eq!(fs::read(&moved_aside).unwrap(), corrupted);
        }
    }

    #[test]
    fn a_spool_truncated_while_open_is_unreadable_and_recovers_on_reset() {
        let directory = tempfile::tempdir().unwrap();
        let mut spool = PendingSpool::open(directory.path()).unwrap();
        assert!(spool.push(&batch(1, "truncated-marker")).unwrap());
        OpenOptions::new()
            .write(true)
            .open(directory.path().join(SPOOL_FILE_NAME))
            .unwrap()
            .set_len(DATA_OFFSET)
            .unwrap();

        let error = spool.front().unwrap_err();
        assert!(!is_io_error(&error), "{error:#}");

        spool.reset().unwrap();
        let next = batch(2, "after-reset");
        assert!(spool.push(&next).unwrap());
        drop(spool);
        let mut reopened = PendingSpool::open(directory.path()).unwrap();
        assert_eq!(front(&mut reopened), Some(next));
    }

    fn small_spool(directory: &Path) -> PendingSpool {
        PendingSpool::open_sized(directory, DATA_OFFSET + 16 * 1024).unwrap()
    }

    fn run_batch(run: u8, sequence: u64, at: i64) -> EventBatch {
        let mut batch = batch(sequence, &"x".repeat(300));
        batch.collector_run_id = vec![run; 16];
        batch.events[0].observed_at_utc_ms = at;
        batch
    }

    fn gap(batch: &EventBatch) -> Option<(i64, i64)> {
        match &batch.events[..] {
            [
                CollectorEvent {
                    observed_at_utc_ms,
                    body: Some(collector_event::Body::MonitoringGap(gap)),
                    ..
                },
            ] => Some((gap.started_at_utc_ms, *observed_at_utc_ms)),
            _ => None,
        }
    }

    /// Fills the spool with runs of three batches, `run` minutes into the hour.
    fn fill_with_runs(spool: &mut PendingSpool) -> u8 {
        for run in 1.. {
            for sequence in 1..=3 {
                let at = i64::from(run) * 60_000 + sequence as i64;
                if !spool.push(&run_batch(run, sequence, at)).unwrap() {
                    return run;
                }
            }
        }
        unreachable!()
    }

    #[test]
    fn a_full_spool_drops_its_oldest_run_and_says_so() {
        let directory = tempfile::tempdir().unwrap();
        let mut spool = small_spool(directory.path());
        let current = fill_with_runs(&mut spool);
        assert!(current > 4, "{current}");
        let waiting = spool.len();

        assert!(spool.evict_oldest_run(&[current; 16], 0).unwrap());
        // Three batches went, one gap came: from the first of them to run 2.
        assert_eq!(spool.len(), waiting - 2);
        assert_eq!(gap(&front(&mut spool).unwrap()), Some((60_001, 120_001)));

        // The next one swallows that gap, so there is still one gap over both.
        assert!(spool.evict_oldest_run(&[current; 16], 0).unwrap());
        assert_eq!(spool.len(), waiting - 5);
        assert_eq!(gap(&front(&mut spool).unwrap()), Some((60_001, 180_001)));

        // All of it is there after a restart, newest runs complete and in order.
        drop(spool);
        let mut spool = small_spool(directory.path());
        assert_eq!(spool.len(), waiting - 5);
        pop(&mut spool);
        assert_eq!(front(&mut spool), Some(run_batch(3, 1, 180_001)));
    }

    #[test]
    fn an_eviction_cut_short_loses_only_the_run_it_dropped() {
        let directory = tempfile::tempdir().unwrap();
        let mut spool = small_spool(directory.path());
        let current = fill_with_runs(&mut spool);
        let waiting = spool.len();
        spool.stop_before_the_gap_counts = true;
        assert!(spool.evict_oldest_run(&[current; 16], 0).is_err());
        drop(spool);

        let mut spool = small_spool(directory.path());
        assert_eq!(spool.len(), waiting - 3);
        assert_eq!(front(&mut spool), Some(run_batch(2, 1, 120_001)));
    }

    #[test]
    fn an_eviction_that_cannot_be_committed_drops_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let mut spool = small_spool(directory.path());
        let current = fill_with_runs(&mut spool);
        let waiting = spool.len();
        spool.failing_commits = 1;
        assert!(spool.evict_oldest_run(&[current; 16], 0).is_err());
        assert_eq!(spool.len(), waiting);
        assert_eq!(front(&mut spool), Some(run_batch(1, 1, 60_001)));
        // Tried again, it drops that run and no other.
        assert!(spool.evict_oldest_run(&[current; 16], 0).unwrap());
        assert_eq!(spool.len(), waiting - 2);
        drop(spool);
        let mut spool = small_spool(directory.path());
        assert_eq!(gap(&front(&mut spool).unwrap()), Some((60_001, 120_001)));
    }

    #[test]
    fn eviction_never_drops_the_current_run_or_a_gap_for_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let mut spool = small_spool(directory.path());
        let (old, current) = (run_batch(1, 1, 60_000), run_batch(2, 1, 120_000));
        for batch in [&old, &current] {
            assert!(spool.push(batch).unwrap());
        }
        assert!(spool.evict_oldest_run(&[2; 16], 0).unwrap());
        assert!(!spool.evict_oldest_run(&[2; 16], 0).unwrap());
        assert_eq!(gap(&front(&mut spool).unwrap()), Some((60_000, 120_000)));
        pop(&mut spool);
        assert!(!spool.evict_oldest_run(&[2; 16], 0).unwrap());
        assert_eq!(front(&mut spool), Some(current));
        pop(&mut spool);
        assert!(!spool.evict_oldest_run(&[2; 16], 0).unwrap());

        // With nothing newer waiting yet, the gap ends now.
        assert!(spool.push(&old).unwrap());
        assert!(spool.evict_oldest_run(&[2; 16], 90_000).unwrap());
        assert_eq!(gap(&front(&mut spool).unwrap()), Some((60_000, 90_000)));
        drop(spool);
        assert_eq!(small_spool(directory.path()).len(), 1);
    }

    #[test]
    fn a_delivered_batch_is_removed_only_while_it_is_the_front() {
        let directory = tempfile::tempdir().unwrap();
        let mut spool = small_spool(directory.path());
        for batch in [run_batch(1, 1, 1), run_batch(2, 1, 2)] {
            assert!(spool.push(&batch).unwrap());
        }
        let (_, delivered) = spool.front().unwrap().unwrap();
        // Pushing leaves the front alone; dropping it does not.
        assert!(spool.push(&run_batch(2, 2, 3)).unwrap());
        assert_eq!(spool.front().unwrap().unwrap().1, delivered);
        assert!(spool.evict_oldest_run(&[2; 16], 0).unwrap());
        assert!(!spool.pop(delivered).unwrap());
        assert_eq!(spool.len(), 3);
        pop(&mut spool);
        assert_eq!(spool.len(), 2);
        spool.reset().unwrap();
        assert!(!spool.pop(delivered).unwrap());
    }

    #[test]
    fn a_run_is_long_once_it_piles_up_undelivered() {
        let directory = tempfile::tempdir().unwrap();
        let mut spool = small_spool(directory.path());
        let mut sequence = 0;
        while spool.run_length(&[1; 16]) == RunLength::Short {
            sequence += 1;
            assert!(sequence < 20);
            assert!(spool.push(&run_batch(1, sequence, 1)).unwrap());
        }
        assert!(sequence > 1);
        assert_eq!(spool.run_length(&[1; 16]), RunLength::Long);
        assert_eq!(spool.run_length(&[2; 16]), RunLength::Short);
        while spool.run_length(&[1; 16]) == RunLength::Long {
            sequence += 1;
            assert!(sequence < 40);
            assert!(spool.push(&run_batch(1, sequence, 1)).unwrap());
        }
        assert_eq!(spool.run_length(&[1; 16]), RunLength::Overlong);
        // Delivery catching up makes it short again, and an empty spool starts over.
        for _ in 0..sequence {
            pop(&mut spool);
        }
        assert_eq!(spool.run_length(&[1; 16]), RunLength::Short);
        assert!(spool.push(&run_batch(1, sequence + 1, 1)).unwrap());
        assert_eq!(spool.run_length(&[1; 16]), RunLength::Short);
    }

    #[test]
    fn a_spool_that_links_to_another_file_is_not_written_to() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("target.bin");
        fs::write(&target, b"").unwrap();
        fs::hard_link(&target, directory.path().join(SPOOL_FILE_NAME)).unwrap();
        // A spool with no key is refused before it is opened.
        write_key_file(&directory.path().join(SPOOL_KEY_FILE_NAME), &[1; KEY_BYTES]).unwrap();

        let mut spool = PendingSpool::open_or_quarantine(directory.path()).unwrap();
        assert!(spool.push(&batch(1, "elsewhere")).unwrap());
        assert!(fs::read(&target).unwrap().is_empty());
    }

    #[test]
    fn only_errors_that_blame_the_data_make_it_unreadable_at_once() {
        for code in [
            ERROR_INVALID_DATA as i32,
            ERROR_INVALID_PARAMETER as i32,
            NTE_BAD_DATA,
        ] {
            assert!(blames_the_data(&io::Error::from_raw_os_error(code)));
        }
        // RPC_S_SERVER_UNAVAILABLE, as when the local security service is busy.
        let busy = io::Error::from_raw_os_error(1722);
        assert!(!blames_the_data(&busy));
        let busy = anyhow::Error::from(DecryptionFailure(busy)).context("reading the front");
        assert!(is_decryption_failure(&busy) && is_io_error(&busy));
        // It is up to the data only once decrypting anything else works.
        assert!(!is_unreadable(UNREADABLE_AFTER - 1));
        assert!(is_unreadable(UNREADABLE_AFTER));

        let error = unprotect_data(b"not protected data", DPAPI_LABEL).unwrap_err();
        assert!(!is_decryption_failure(&error), "{error:#}");
        assert!(!is_io_error(&error), "{error:#}");
    }

    fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
        haystack
            .windows(needle.len())
            .any(|window| window == needle)
    }
}
