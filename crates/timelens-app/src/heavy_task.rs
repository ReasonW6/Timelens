//! One heavy task at a time: backups, restores, cleaning up, deleting and
//! captures each use much memory or disk, so they take turns.

use std::{
    sync::{Condvar, Mutex, MutexGuard},
    time::Duration,
};

use anyhow::Result;

/// The turn every heavy task of this process takes.
pub(crate) static TURN: Turn = Turn::new();

pub(crate) struct Turn {
    taken: Mutex<bool>,
    freed: Condvar,
}

/// A turn taken; dropping it, also while panicking, lets the next task start.
pub(crate) struct Taken<'a>(&'a Turn);

impl Turn {
    const fn new() -> Self {
        Self {
            taken: Mutex::new(false),
            freed: Condvar::new(),
        }
    }

    fn state(&self) -> MutexGuard<'_, bool> {
        self.taken.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Waits for the turn, however long the task before takes.
    pub(crate) fn take(&self) -> Taken<'_> {
        let mut taken = self
            .freed
            .wait_while(self.state(), |taken| *taken)
            .unwrap_or_else(|e| e.into_inner());
        *taken = true;
        Taken(self)
    }

    /// Waits for the turn, but no longer than `patience`.
    pub(crate) fn take_within(&self, patience: Duration) -> Option<Taken<'_>> {
        let (mut taken, _) = self
            .freed
            .wait_timeout_while(self.state(), patience, |taken| *taken)
            .unwrap_or_else(|e| e.into_inner());
        if *taken {
            return None;
        }
        *taken = true;
        Some(Taken(self))
    }
}

impl Drop for Taken<'_> {
    fn drop(&mut self) {
        *self.0.state() = false;
        self.0.freed.notify_one();
    }
}

/// Runs `work` in its turn, waiting for the task before it. For worker threads
/// only.
pub(crate) fn run<T>(work: impl FnOnce() -> Result<T>) -> Result<T> {
    let _turn = TURN.take();
    work()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{thread, time::Instant};

    #[test]
    fn a_task_waits_only_as_long_as_it_can() {
        let turn = Turn::new();
        let first = turn.take();
        assert!(turn.take_within(Duration::from_millis(20)).is_none());
        thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(50));
                drop(first);
            });
            let waited = Instant::now();
            assert!(turn.take_within(Duration::from_secs(30)).is_some());
            assert!(waited.elapsed() < Duration::from_secs(20));
        });
        assert!(turn.take_within(Duration::ZERO).is_some());
    }

    #[test]
    fn a_task_that_panics_gives_its_turn_back() {
        let turn = Turn::new();
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _turn = turn.take();
            panic!("broken");
        }));
        assert!(panicked.is_err());
        assert!(turn.take_within(Duration::ZERO).is_some());
    }
}
