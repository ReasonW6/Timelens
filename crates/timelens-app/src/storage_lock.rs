//! Taking the shared storage lock from the UI and worker threads.

use std::sync::{Arc, Mutex, MutexGuard, TryLockError};

use anyhow::{Result, anyhow, bail};
use timelens_storage::Storage;

use crate::i18n::tr;

/// Lock storage, waiting until any long task that holds it lets go. Worker
/// threads use this, and so do a few one-off UI actions; the UI thread's
/// periodic refresh uses `try_lock_storage` instead.
pub(crate) fn lock_storage(storage: &Arc<Mutex<Storage>>) -> Result<MutexGuard<'_, Storage>> {
    storage.lock().map_err(|_| anyhow!("storage lock poisoned"))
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
        Err(TryLockError::Poisoned(_)) => bail!("storage lock poisoned"),
    }
}

/// Lock storage for an action started on the UI thread, without waiting. While
/// a long task such as a backup, restore or integrity check holds the lock, the
/// action reports that data is being processed rather than freezing the window
/// until the task ends.
pub(crate) fn lock_storage_now(storage: &Arc<Mutex<Storage>>) -> Result<MutexGuard<'_, Storage>> {
    try_lock_storage(storage)?.ok_or_else(|| anyhow!(tr!("正在处理数据，请稍后再试")))
}
