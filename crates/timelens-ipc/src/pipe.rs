//! One end of the collector pipe, with a deadline on everything but waiting for
//! a collector to connect, so a peer that stops answering cannot hold a thread.

use std::{
    ffi::c_void,
    io::{self, Read, Write},
    mem::size_of,
    ptr::{null, null_mut},
    thread,
    time::{Duration, Instant},
};

use windows_sys::Win32::{
    Foundation::{
        ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING, ERROR_OPERATION_ABORTED, ERROR_PIPE_BUSY,
        ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
    },
    Security::{
        Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1},
        PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
    },
    Storage::FileSystem::{
        CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, OPEN_EXISTING,
        PIPE_ACCESS_DUPLEX, ReadFile, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, WriteFile,
    },
    System::{
        IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
        Pipes::{
            ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
            GetNamedPipeServerProcessId, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_TYPE_BYTE, PIPE_WAIT, WaitNamedPipeW,
        },
        Threading::{CreateEventW, INFINITE, WaitForSingleObject},
    },
};

use crate::{
    IpcError, MAX_FRAME_BYTES, Result,
    peer::OwnIdentity,
    windows::{LocalAllocation, OwnedHandle, last_os_error, wide},
};

/// How long the core waits for a client to close its end after the last answer.
const LINGER: Duration = Duration::from_secs(1);
/// A pipe that does not exist means no core is running, so looking for it slows
/// down from the first interval to the second.
const ABSENT_RETRY_FIRST: Duration = Duration::from_millis(25);
const ABSENT_RETRY_LAST: Duration = Duration::from_millis(800);

pub(crate) struct Pipe {
    handle: OwnedHandle,
    /// Signalled when the one operation in progress completes.
    event: OwnedHandle,
    /// Reads and writes fail once this has passed.
    deadline: Instant,
}

impl Pipe {
    fn new(handle: OwnedHandle) -> io::Result<Self> {
        // SAFETY: Null attributes and name ask for an unnamed manual-reset event with default security.
        let event = OwnedHandle::new(unsafe { CreateEventW(null(), 1, 0, null()) })?;
        Ok(Self {
            handle,
            event,
            deadline: Instant::now(),
        })
    }

    /// The core's end. It stays open across connections: closing it would let
    /// another process take the name before the next one, and would fail to
    /// reopen it while the last client still holds its end.
    pub(crate) fn listen(pipe_name: &str) -> Result<Self> {
        validate_pipe_name(pipe_name)?;
        let sid = &OwnIdentity::current()?.sid;
        let sddl = wide(format!("D:P(A;;GA;;;SY)(A;;GA;;;{sid})"));
        let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
        // SAFETY: `sddl` is NUL-terminated and outlives the call; the descriptor it allocates is owned by `LocalAllocation` below.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            )
        } == 0
        {
            return Err(last_os_error().into());
        }
        let descriptor = LocalAllocation(descriptor.cast());
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: 0,
        };
        let name = wide(pipe_name);
        // SAFETY: `name` and `attributes` outlive the call, and `descriptor` keeps the security descriptor allocated until after it.
        let handle = unsafe {
            CreateNamedPipeW(
                name.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                (MAX_FRAME_BYTES + 4) as u32,
                (MAX_FRAME_BYTES + 4) as u32,
                1_000,
                &attributes,
            )
        };
        Ok(Self::new(OwnedHandle::new(handle)?)?)
    }

    /// Waits, for as long as it takes, for a client to connect.
    pub(crate) fn accept(&self) -> io::Result<()> {
        let connected = self.overlapped(None, |handle, overlapped| {
            // SAFETY: `handle` is an open pipe end, and `overlapped` outlives the operation, as `overlapped` waits for it.
            unsafe { ConnectNamedPipe(handle, overlapped) }
        });
        match connected {
            Err(error) if is(&error, ERROR_PIPE_CONNECTED) => Ok(()),
            result => result.map(|_| ()),
        }
    }

    /// Ends the connection so that the next client can be accepted.
    /// Disconnecting drops what the client has not read, so after an answer it
    /// gets a moment to read it and close its end.
    pub(crate) fn disconnect(&mut self, answered: bool) -> io::Result<()> {
        if answered {
            self.set_timeout(LINGER);
            // Whether it closed, sent more or stayed, the connection is over.
            let _ = self.read(&mut [0]);
        }
        // SAFETY: The handle is the open server end of the pipe.
        if unsafe { DisconnectNamedPipe(self.handle.0) } == 0 {
            return Err(last_os_error());
        }
        Ok(())
    }

    /// The collector's end, once the core listens and is free.
    pub(crate) fn connect(pipe_name: &str, timeout: Duration) -> Result<Self> {
        validate_pipe_name(pipe_name)?;
        let name = wide(pipe_name);
        let deadline = Instant::now() + timeout;
        let mut absent_retry = ABSENT_RETRY_FIRST;
        loop {
            // SAFETY: `name` is a NUL-terminated wide string that outlives the call; the other arguments are flags or null.
            let handle = unsafe {
                CreateFileW(
                    name.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    null(),
                    OPEN_EXISTING,
                    // Never let the pipe server act as this process beyond identifying it.
                    SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION | FILE_FLAG_OVERLAPPED,
                    null_mut(),
                )
            };
            if handle != INVALID_HANDLE_VALUE {
                return Ok(Self::new(OwnedHandle::new(handle)?)?);
            }
            let error = last_os_error();
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(error.into());
            }
            if is(&error, ERROR_PIPE_BUSY) {
                // Returns as soon as the core is free. The timeout is never 0, which
                // would mean the pipe's own default.
                // SAFETY: `name` is a NUL-terminated wide string that outlives the call.
                unsafe { WaitNamedPipeW(name.as_ptr(), milliseconds(remaining)) };
            } else if is(&error, ERROR_FILE_NOT_FOUND) {
                thread::sleep(absent_retry.min(remaining));
                absent_retry = (absent_retry * 2).min(ABSENT_RETRY_LAST);
            } else {
                return Err(error.into());
            }
        }
    }

    /// Gives all further reads and writes together this long.
    pub(crate) fn set_timeout(&mut self, timeout: Duration) {
        self.deadline = Instant::now() + timeout;
    }

    pub(crate) fn client_process_id(&self) -> Result<u32> {
        let mut process_id = 0_u32;
        // SAFETY: The handle is an open pipe end and `process_id` is a live out value.
        if unsafe { GetNamedPipeClientProcessId(self.handle.0, &mut process_id) } == 0 {
            return Err(last_os_error().into());
        }
        Ok(process_id)
    }

    pub(crate) fn server_process_id(&self) -> Result<u32> {
        let mut process_id = 0_u32;
        // SAFETY: The handle is an open pipe end and `process_id` is a live out value.
        if unsafe { GetNamedPipeServerProcessId(self.handle.0, &mut process_id) } == 0 {
            return Err(last_os_error().into());
        }
        Ok(process_id)
    }

    /// Runs one operation to its end, or cancels it at `deadline`. Either way it
    /// is over when this returns, so the caller's buffer is no longer in use.
    fn overlapped(
        &self,
        deadline: Option<Instant>,
        start: impl FnOnce(*mut c_void, *mut OVERLAPPED) -> i32,
    ) -> io::Result<u32> {
        let wait = match deadline {
            None => INFINITE,
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(timed_out());
                }
                milliseconds(remaining)
            }
        };
        let mut overlapped = OVERLAPPED {
            hEvent: self.event.0,
            ..Default::default()
        };
        if start(self.handle.0, &mut overlapped) == 0 {
            let error = last_os_error();
            if !is(&error, ERROR_IO_PENDING) {
                return Err(error);
            }
        }
        // SAFETY: The event is open; the operation signals it when it completes.
        let expired = unsafe { WaitForSingleObject(self.event.0, wait) } != WAIT_OBJECT_0;
        if expired {
            // SAFETY: The handle is open and `overlapped` is the operation started above. One that just completed is left as it is.
            unsafe { CancelIoEx(self.handle.0, &overlapped) };
        }
        let mut transferred = 0_u32;
        // SAFETY: `overlapped` is the operation started above on this open handle. Waiting here, also after a cancel, keeps it and the caller's buffer alive until the operation is over.
        if unsafe { GetOverlappedResult(self.handle.0, &overlapped, &mut transferred, 1) } == 0 {
            let error = last_os_error();
            return Err(if expired && is(&error, ERROR_OPERATION_ABORTED) {
                timed_out()
            } else {
                error
            });
        }
        Ok(transferred)
    }
}

impl Read for Pipe {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let length = buffer.len().min(u32::MAX as usize) as u32;
        let read = self.overlapped(Some(self.deadline), |handle, overlapped| {
            // SAFETY: The handle is open, `buffer` has at least `length` writable bytes, and both outlive the operation, as `overlapped` waits for it.
            unsafe { ReadFile(handle, buffer.as_mut_ptr(), length, null_mut(), overlapped) }
        })?;
        Ok(read as usize)
    }
}

impl Write for Pipe {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let length = buffer.len().min(u32::MAX as usize) as u32;
        let written = self.overlapped(Some(self.deadline), |handle, overlapped| {
            // SAFETY: The handle is open, `buffer` has at least `length` readable bytes, and both outlive the operation, as `overlapped` waits for it.
            unsafe { WriteFile(handle, buffer.as_ptr(), length, null_mut(), overlapped) }
        })?;
        Ok(written as usize)
    }

    /// Nothing is buffered on this side. FlushFileBuffers would wait without a
    /// limit for the peer to read; `disconnect` waits for that with one.
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn validate_pipe_name(pipe_name: &str) -> Result<()> {
    if !pipe_name.starts_with(r"\\.\pipe\Timelens.") || pipe_name.len() > 256 {
        return Err(IpcError::InvalidMessage(
            "pipe name must be a local Timelens pipe with at most 256 characters".to_owned(),
        ));
    }
    Ok(())
}

fn is(error: &io::Error, code: u32) -> bool {
    error.raw_os_error() == Some(code as i32)
}

fn timed_out() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "the other end of the pipe did not answer in time",
    )
}

/// Rounded up, so that a wait never ends just before its deadline, and never INFINITE.
fn milliseconds(duration: Duration) -> u32 {
    duration
        .as_millis()
        .saturating_add(1)
        .min(u128::from(INFINITE - 1)) as u32
}
