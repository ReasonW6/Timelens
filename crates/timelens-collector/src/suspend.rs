//! Notices from Windows that the device is about to be suspended.
//!
//! Comparing the clock that runs through sleep with the one that stands still
//! finds sleep and hibernation. With Modern Standby the device never leaves its
//! working state; Windows pauses desktop programs instead, so that comparison may
//! show nothing. It does announce the pause to programs that ask.

use std::{
    ptr::null_mut,
    sync::atomic::{AtomicU8, Ordering},
};

use windows_sys::Win32::{
    System::Power::{
        DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, HPOWERNOTIFY, PowerRegisterSuspendResumeNotification,
        PowerUnregisterSuspendResumeNotification,
    },
    UI::WindowsAndMessaging::{
        DEVICE_NOTIFY_CALLBACK, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND,
    },
};

const AWAKE: u8 = 0;
const ANNOUNCED: u8 = 1;
const RESUMED: u8 = 2;

static STATE: Suspension = Suspension(AtomicU8::new(AWAKE));

struct Suspension(AtomicU8);

impl Suspension {
    fn notice(&self, event: u32) {
        match event {
            PBT_APMSUSPEND => self.0.store(ANNOUNCED, Ordering::Release),
            PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND => {
                let _ = self.0.compare_exchange(
                    ANNOUNCED,
                    RESUMED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
            }
            _ => {}
        }
    }

    /// Whether the time since the last call was a suspension: one was announced,
    /// and the program did stand still, as `stood_still` says. The announcement
    /// comes seconds before the pause and the resumption any time after it, so an
    /// announcement counts until either shows that it is over.
    fn passed(&self, stood_still: bool) -> bool {
        let state = self.0.load(Ordering::Acquire);
        if state == AWAKE || (state == ANNOUNCED && !stood_still) {
            return false;
        }
        // A new announcement that comes in between stays.
        let _ = self
            .0
            .compare_exchange(state, AWAKE, Ordering::AcqRel, Ordering::Acquire);
        stood_still
    }
}

/// See [`Suspension::passed`].
pub fn passed(stood_still: bool) -> bool {
    STATE.passed(stood_still)
}

/// Keeps the notices coming.
pub struct Notices(HPOWERNOTIFY);

impl Notices {
    /// Without them, sleep is still found by comparing the clocks.
    pub fn listen() -> Option<Self> {
        let recipient = DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
            Callback: Some(suspend_resume_callback),
            Context: null_mut(),
        };
        let mut registration = null_mut();
        // SAFETY: `recipient` is live for the call, which copies it; its callback lives for the whole program and ignores its context; `registration` is a live out value.
        let status = unsafe {
            PowerRegisterSuspendResumeNotification(
                DEVICE_NOTIFY_CALLBACK,
                (&raw const recipient).cast_mut().cast(),
                &mut registration,
            )
        };
        if status != 0 {
            eprintln!("Windows announces no suspensions to the collector (error {status})");
            return None;
        }
        Some(Self(registration as HPOWERNOTIFY))
    }
}

impl Drop for Notices {
    fn drop(&mut self) {
        // SAFETY: The registration came from PowerRegisterSuspendResumeNotification and is removed once.
        unsafe { PowerUnregisterSuspendResumeNotification(self.0) };
    }
}

unsafe extern "system" fn suspend_resume_callback(
    _context: *const core::ffi::c_void,
    event: u32,
    _setting: *const core::ffi::c_void,
) -> u32 {
    STATE.notice(event);
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn awake() -> Suspension {
        Suspension(AtomicU8::new(AWAKE))
    }

    #[test]
    fn a_pause_is_a_suspension_only_when_one_was_announced() {
        let state = awake();
        assert!(!state.passed(true));
        state.notice(PBT_APMSUSPEND);
        // It runs on for a few seconds, and only then stands still.
        assert!(!state.passed(false) && !state.passed(false));
        assert!(state.passed(true));
        // The resumption may come after the collector already went on.
        state.notice(PBT_APMRESUMEAUTOMATIC);
        assert!(!state.passed(true));
    }

    #[test]
    fn a_resumption_ends_the_announcement_whether_or_not_anything_stood_still() {
        let state = awake();
        state.notice(PBT_APMSUSPEND);
        state.notice(PBT_APMRESUMEAUTOMATIC);
        state.notice(PBT_APMRESUMESUSPEND);
        assert!(state.passed(true));
        assert!(!state.passed(true));

        state.notice(PBT_APMSUSPEND);
        state.notice(PBT_APMRESUMEAUTOMATIC);
        assert!(!state.passed(false));
        assert!(!state.passed(true));
    }
}
