//! Interruptions the tests cause at named points, to check what a crash or a
//! full disk leaves behind. Outside the tests a point does nothing.
use std::io;

#[cfg(not(test))]
pub(crate) fn fault(_: &'static str) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
thread_local! { static FAILURE: std::cell::Cell<Option<(&'static str, usize)>> = const { std::cell::Cell::new(None) }; }

#[cfg(test)]
pub(crate) fn fault(point: &'static str) -> io::Result<()> {
    match FAILURE.get() {
        Some((failing, 0)) if failing == point => {
            FAILURE.set(None);
            Err(io::Error::other("injected storage interruption"))
        }
        Some((failing, passes)) if failing == point => {
            FAILURE.set(Some((failing, passes - 1)));
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Fail once, the next time this thread reaches `point`.
#[cfg(test)]
pub(crate) fn fail_at(point: &'static str) {
    fail_after(point, 0);
}

/// Fail once at `point`, after it was passed `passes` times.
#[cfg(test)]
pub(crate) fn fail_after(point: &'static str, passes: usize) {
    FAILURE.set(Some((point, passes)));
}

/// Whether the interruption set last has happened, so a test that never
/// reached its point does not pass for the wrong reason.
#[cfg(test)]
pub(crate) fn failed() -> bool {
    FAILURE.get().is_none()
}
