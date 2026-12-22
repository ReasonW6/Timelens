//! The core's end of the collector pipe: accepts batches and live input, and
//! reports the collector's health to the window.

use std::{
    path::Path,
    sync::{Arc, Mutex, mpsc},
    thread,
    time::Duration,
};

use timelens_ipc::{
    BatchRejection, COLLECTOR_RESET_PAUSED_FILE, COLLECTOR_RESET_REQUEST_FILE, LiveAnswer,
    PROTOCOL_VERSION, run_server_collector_message,
};
use timelens_storage::Storage;

use crate::{AppWindow, CollectorState, i18n::tr, live_input, storage_lock::lock_storage};

/// The collector's executable names the pipe handshake accepts.
pub(crate) const COLLECTOR_NAMES: &[&str] = &["timelens-collector.exe", "Timelens.Collector.exe"];

/// The outcome of one pipe connection, for the window's collector line.
pub(crate) enum CollectorStatus {
    Connected(String),
    Failed(String),
}

/// Serves the collector pipe on its own thread for as long as the window
/// listens: stores delivered batches, forwards live input to the window while
/// a page wants it, and reports each connection's outcome.
pub(crate) fn spawn(
    storage: Arc<Mutex<Storage>>,
    pipe_name: String,
    window: slint::Weak<AppWindow>,
) -> mpsc::Receiver<CollectorStatus> {
    let (status_sender, status_receiver) = mpsc::channel();
    thread::spawn(move || {
        loop {
            let mut live = false;
            let result = run_server_collector_message(
                &pipe_name,
                COLLECTOR_NAMES,
                |batch| ingest_if_not_resetting(&storage, batch).map_err(batch_rejection),
                |input| {
                    live = true;
                    let wanted = live_input::wanted();
                    if wanted {
                        let input = input.clone();
                        let _ = window.upgrade_in_event_loop(move |window| {
                            live_input::receive(&window, input);
                        });
                    }
                    LiveAnswer {
                        more: wanted,
                        keys: live_input::keys_wanted(),
                    }
                },
            );
            // Live input arrives several times a second while shown; it says
            // nothing about the collector's health that batches do not.
            if live && result.is_ok() {
                continue;
            }
            let status = match result {
                Ok(report) => match lock_storage(&storage).and_then(|storage| {
                    storage
                        .record_component_health(
                            "collector",
                            PROTOCOL_VERSION,
                            Some(report.peer_process_id),
                        )
                        .map_err(Into::into)
                }) {
                    Ok(()) => CollectorStatus::Connected(tr!(
                        "已验证采集器 · PID {} · {}",
                        report.peer_process_id,
                        format!("{:?}", report.verification)
                    )),
                    Err(error) => CollectorStatus::Failed(tr!("数据库状态写入失败：{}", error)),
                },
                Err(error) => CollectorStatus::Failed(error.to_string()),
            };
            // Recreate the pipe at once after a delivered batch so a backlog drains
            // quickly; pause only after a failure to avoid spinning.
            let failed = matches!(status, CollectorStatus::Failed(_));
            if status_sender.send(status).is_err() {
                break;
            }
            if failed {
                thread::sleep(Duration::from_millis(250));
            }
        }
    });
    status_receiver
}

/// Stores a batch, unless clearing all data has paused deliveries.
fn ingest_if_not_resetting(
    storage: &Arc<Mutex<Storage>>,
    batch: &timelens_ipc::EventBatch,
) -> timelens_storage::Result<()> {
    let storage = storage.lock().map_err(|_| {
        timelens_storage::StorageError::Integrity("storage lock poisoned".to_owned())
    })?;
    if collector_reset_active(storage.control_directory()) {
        return Err(timelens_storage::StorageError::Integrity(
            "collector delivery is paused for clear all".to_owned(),
        ));
    }
    storage.ingest().event_batch(batch).map(|_| ())
}

/// A batch that contradicts durable state can never be stored by resending it, so
/// the collector is told to abandon that run instead of retrying it forever.
fn batch_rejection(error: timelens_storage::StorageError) -> BatchRejection {
    if error.contradicts_durable_state() {
        BatchRejection::permanent(error.to_string())
    } else {
        BatchRejection::transient(error.to_string())
    }
}

/// A healthy collector delivers a batch or heartbeat at least every 30 seconds.
const COLLECTOR_SILENCE: Duration = Duration::from_secs(90);

/// How the collector is doing. A maintenance pause is intentional, so it never
/// reads as a failure.
pub(crate) fn collector_state(
    since_start: Duration,
    since_delivery: Option<Duration>,
    resetting: bool,
) -> CollectorState {
    match since_delivery {
        _ if resetting => CollectorState::Delivering,
        Some(elapsed) if elapsed < COLLECTOR_SILENCE => CollectorState::Delivering,
        None if since_start < COLLECTOR_SILENCE => CollectorState::Waiting,
        _ => CollectorState::Silent,
    }
}

/// Whether clearing all data has paused the collector, going by its marker
/// files in the control directory.
pub(crate) fn collector_reset_active(control_directory: &Path) -> bool {
    control_directory
        .join(COLLECTOR_RESET_REQUEST_FILE)
        .exists()
        || control_directory.join(COLLECTOR_RESET_PAUSED_FILE).exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collector_state_waits_then_reports_silence() {
        let second = Duration::from_secs(1);
        assert_eq!(
            collector_state(5 * second, None, false),
            CollectorState::Waiting
        );
        assert_eq!(
            collector_state(120 * second, None, false),
            CollectorState::Silent
        );
        assert_eq!(
            collector_state(120 * second, Some(10 * second), false),
            CollectorState::Delivering
        );
        assert_eq!(
            collector_state(600 * second, Some(100 * second), false),
            CollectorState::Silent
        );
        assert_eq!(
            collector_state(600 * second, None, true),
            CollectorState::Delivering
        );
    }
}
