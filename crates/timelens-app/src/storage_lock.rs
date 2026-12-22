//! Taking the shared storage lock from the UI and worker threads.

use std::sync::{Arc, Mutex, MutexGuard, TryLockError};

use anyhow::{Result, anyhow, bail};
use timelens_storage::Storage;

use crate::i18n::tr;

/// Lock storage, waiting until any long task that holds it lets go. Worker
/// threads use this, and so does building the main window at startup, before
/// there is anything to freeze; later the UI thread uses `try_lock_storage` or
/// `lock_storage_now` instead.
pub(crate) fn lock_storage(storage: &Arc<Mutex<Storage>>) -> Result<MutexGuard<'_, Storage>> {
    storage.lock().map_err(|_| anyhow!(tr!("存储锁不可用")))
}

/// Lock storage from the UI thread without waiting. `None` means a long task such
/// as a backup, relocation or retention cleanup holds it; the caller skips this
/// round instead of freezing the window.
pub(crate) fn try_lock_storage(
    storage: &Arc<Mutex<Storage>>,
) -> Result<Option<MutexGuard<'_, Storage>>> {
    match storage.try_lock() {
        Ok(guard) => Ok(Some(guard)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Poisoned(_)) => bail!(tr!("存储锁不可用")),
    }
}

/// How long an action on the UI thread waits for storage: enough for a batch
/// of collected events or a quick query to finish, too short to notice.
const UI_LOCK_WAIT: std::time::Duration = std::time::Duration::from_millis(300);

/// Lock storage for an action started on the UI thread. It waits a moment for
/// short holders such as ingesting a batch, but while a long task such as a
/// backup, restore or integrity check holds the lock, the action reports that
/// data is being processed rather than freezing the window until the task ends.
pub(crate) fn lock_storage_now(storage: &Arc<Mutex<Storage>>) -> Result<MutexGuard<'_, Storage>> {
    let started = std::time::Instant::now();
    loop {
        match storage.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(TryLockError::Poisoned(_)) => bail!(tr!("存储锁不可用")),
            Err(TryLockError::WouldBlock) if started.elapsed() < UI_LOCK_WAIT => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(TryLockError::WouldBlock) => bail!(tr!("正在处理数据，请稍后再试")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_action_waits_briefly_then_reports_a_long_holder() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Arc::new(Mutex::new(Storage::open(directory.path()).unwrap()));
        assert!(lock_storage_now(&storage).is_ok());
        // A short holder lets go within the wait.
        let held = Arc::clone(&storage);
        let (locked, release) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _guard = held.lock().unwrap();
            locked.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(50));
        });
        release.recv().unwrap();
        assert!(lock_storage_now(&storage).is_ok());
        holder.join().unwrap();
        // A long holder makes the action give up instead of waiting it out.
        let held = Arc::clone(&storage);
        let (locked, release) = std::sync::mpsc::channel();
        let (done, finish) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _guard = held.lock().unwrap();
            locked.send(()).unwrap();
            let _ = finish.recv();
        });
        release.recv().unwrap();
        let started = std::time::Instant::now();
        assert!(lock_storage_now(&storage).is_err());
        assert!(started.elapsed() >= UI_LOCK_WAIT);
        done.send(()).unwrap();
        holder.join().unwrap();
    }
}
