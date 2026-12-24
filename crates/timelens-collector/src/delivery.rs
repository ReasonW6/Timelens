//! The delivery worker: sends spooled batches to the core in order, and reports
//! what only the collection loop can repair.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

use anyhow::Result;
use timelens_ipc::{IpcError, run_client_event_batch};

use crate::{
    CORE_NAMES, RECONCILE_INTERVAL, RESET_POLL_INTERVAL, probe,
    spool::{PendingSpool, is_decryption_failure, is_io_error, is_unreadable},
};

/// The first wait after a failed delivery; each further failure doubles it.
const RETRY_FIRST: Duration = Duration::from_secs(2);
const RETRY_LAST: Duration = Duration::from_secs(30);
/// Enough for real causes; a message that varies must not grow without end.
const MAX_LOGGED_CAUSES: usize = 16;

/// What ends the delivery worker's wait.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Wake {
    /// Another batch is waiting. While the core cannot be reached, that is no
    /// reason to look for it sooner.
    Queued,
    /// The spool was repaired, or the collector is stopping: try at once.
    Now,
}

/// A delivery problem that only the collection loop can repair, because repairing
/// it may start a new collector run.
#[derive(Debug, PartialEq)]
pub enum DeliveryFault {
    /// The oldest spooled batch can no longer be decoded, so nothing behind it can
    /// be replayed in order.
    UnreadableSpool,
    /// The core will never accept the next batch of this run, nor any after it.
    RejectedRun(Vec<u8>),
}

pub type DeliveryFaults = Arc<Mutex<Option<DeliveryFault>>>;

pub fn delivery_fault_pending(faults: &DeliveryFaults) -> bool {
    faults.lock().map_or(true, |fault| fault.is_some())
}

/// Repair the spool for a reported fault and return whether the current run was
/// abandoned. The fault is cleared only while the spool is locked for the repair,
/// so the delivery worker cannot read the same front again and report it twice.
pub fn repair_delivery_fault(
    spool: &Mutex<PendingSpool>,
    faults: &DeliveryFaults,
    collector_run_id: &[u8],
) -> Result<bool> {
    let mut pending = spool
        .lock()
        .map_err(|_| anyhow::anyhow!("collector spool lock poisoned"))?;
    let fault = faults
        .lock()
        .map_err(|_| anyhow::anyhow!("collector delivery fault lock poisoned"))?
        .take();
    match fault {
        None => Ok(false),
        Some(DeliveryFault::UnreadableSpool) => {
            pending.reset()?;
            Ok(true)
        }
        Some(DeliveryFault::RejectedRun(run)) => {
            pending.discard_run(&run)?;
            Ok(run == collector_run_id)
        }
    }
}

fn report_delivery_fault(faults: &DeliveryFaults, fault: DeliveryFault) {
    if let Ok(mut slot) = faults.lock() {
        *slot = Some(fault);
    }
}

pub fn spawn_delivery_worker(
    pipe_name: String,
    spool: Arc<Mutex<PendingSpool>>,
    reset_request_path: PathBuf,
    reset_paused_path: PathBuf,
) -> (mpsc::Sender<Wake>, DeliveryFaults) {
    let (wake_sender, wake_receiver) = mpsc::channel();
    let faults = DeliveryFaults::default();
    let worker_faults = faults.clone();
    thread::spawn(move || {
        delivery_worker(
            &pipe_name,
            &spool,
            &worker_faults,
            &wake_receiver,
            &reset_request_path,
            &reset_paused_path,
        )
    });
    (wake_sender, faults)
}

/// Failures since the last success. Each cause goes into the log once, however
/// often it comes back, so that a core that is away for a day does not push
/// everything else out of the log; and tries grow further apart.
#[derive(Default)]
struct Trouble {
    logged: HashSet<String>,
    attempts: u32,
}

impl Trouble {
    /// Notes a failed attempt and returns how long to wait before the next.
    fn failed(&mut self, cause: String) -> Duration {
        let wait = RETRY_FIRST
            .saturating_mul(1 << self.attempts.min(8))
            .min(RETRY_LAST);
        self.attempts = self.attempts.saturating_add(1);
        if self.logged.len() < MAX_LOGGED_CAUSES && !self.logged.contains(&cause) {
            eprintln!("{cause}; trying again without logging it each time");
            self.logged.insert(cause);
        }
        wait
    }

    fn over(&mut self) {
        if self.attempts > 0 {
            eprintln!(
                "delivery to the core works again after {} failed attempts",
                self.attempts
            );
            *self = Self::default();
        }
    }
}

/// Waits for `timeout`, or less when woken with [`Wake::Now`].
fn hold_off(wake: &mpsc::Receiver<Wake>, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while let Ok(Wake::Queued) =
        wake.recv_timeout(deadline.saturating_duration_since(Instant::now()))
    {}
}

fn delivery_worker(
    pipe_name: &str,
    spool: &Arc<Mutex<PendingSpool>>,
    faults: &DeliveryFaults,
    wake_receiver: &mpsc::Receiver<Wake>,
    reset_request_path: &Path,
    reset_paused_path: &Path,
) {
    let mut trouble = Trouble::default();
    let mut undecryptable = 0;
    let mut last_probe = Instant::now()
        .checked_sub(RECONCILE_INTERVAL)
        .unwrap_or_else(Instant::now);
    loop {
        // While a fault waits for the collection loop, the spool front is known to
        // be undeliverable, so resending it would only repeat the failure.
        if reset_request_path.exists()
            || reset_paused_path.exists()
            || delivery_fault_pending(faults)
        {
            let _ = wake_receiver.recv_timeout(RESET_POLL_INTERVAL);
            continue;
        }
        let front = match spool.lock() {
            Ok(mut pending) => pending.front(),
            Err(_) => {
                eprintln!("collector spool replay failed: lock poisoned");
                return;
            }
        };
        let front = match front {
            Ok(front) => front,
            Err(error) if is_io_error(&error) => {
                if is_decryption_failure(&error) {
                    undecryptable += 1;
                    if is_unreadable(undecryptable) {
                        eprintln!(
                            "collector spool front stayed unreadable; discarding the spool: {error:#}"
                        );
                        undecryptable = 0;
                        report_delivery_fault(faults, DeliveryFault::UnreadableSpool);
                        continue;
                    }
                }
                let wait = trouble.failed(format!("collector spool replay deferred: {error:#}"));
                hold_off(wake_receiver, wait);
                continue;
            }
            Err(error) => {
                eprintln!("collector spool front is unreadable; discarding the spool: {error:#}");
                report_delivery_fault(faults, DeliveryFault::UnreadableSpool);
                continue;
            }
        };
        undecryptable = 0;

        if let Some((batch, id)) = front {
            let Ok(last_sequence) = batch.last_sequence() else {
                // `front` already validated the range; treat a failure as corruption.
                report_delivery_fault(faults, DeliveryFault::UnreadableSpool);
                continue;
            };
            if reset_request_path.exists() || reset_paused_path.exists() {
                continue;
            }
            match run_client_event_batch(pipe_name, CORE_NAMES, &batch) {
                Ok(report) => {
                    trouble.over();
                    let removed = spool
                        .lock()
                        .ok()
                        .and_then(|mut pending| pending.pop(id).ok())
                        .unwrap_or(false);
                    if removed {
                        println!(
                            "collector event batch acknowledged: first={} last={} core_pid={}",
                            batch.first_sequence, last_sequence, report.peer_process_id
                        );
                    }
                }
                Err(IpcError::BatchRejectedPermanently(reason)) => {
                    eprintln!(
                        "core can never accept collector event batch first={} last={}; abandoning the rest of its run: {reason}",
                        batch.first_sequence, last_sequence
                    );
                    report_delivery_fault(
                        faults,
                        DeliveryFault::RejectedRun(batch.collector_run_id),
                    );
                    let _ = wake_receiver.recv_timeout(RESET_POLL_INTERVAL);
                }
                Err(error) => {
                    let wait =
                        trouble.failed(format!("collector event batch delivery deferred: {error}"));
                    hold_off(wake_receiver, wait);
                }
            }
            continue;
        }

        let elapsed = last_probe.elapsed();
        if elapsed >= RECONCILE_INTERVAL {
            match probe(pipe_name) {
                Ok(report) => {
                    trouble.over();
                    println!(
                        "core heartbeat acknowledged by pid {}",
                        report.peer_process_id
                    );
                }
                Err(error) => {
                    trouble.failed(format!("core heartbeat deferred: {error:#}"));
                }
            }
            last_probe = Instant::now();
        }
        let wait = RECONCILE_INTERVAL.saturating_sub(last_probe.elapsed());
        let _ = wake_receiver.recv_timeout(wait.max(Duration::from_millis(100)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use timelens_ipc::{CollectorEvent, EventBatch, collector_event};

    #[test]
    fn a_core_that_stays_away_is_tried_less_often_and_logged_once() {
        let mut trouble = Trouble::default();
        let waits = (0..6)
            .map(|_| trouble.failed("absent".to_owned()).as_secs())
            .collect::<Vec<_>>();
        assert_eq!(waits, [2, 4, 8, 16, 30, 30]);
        // Causes that take turns are each logged once as well.
        trouble.failed("busy".to_owned());
        trouble.failed("absent".to_owned());
        assert_eq!(trouble.logged.len(), 2);
        trouble.over();
        assert!(trouble.logged.is_empty());
        assert_eq!(trouble.failed("absent".to_owned()), RETRY_FIRST);
    }

    #[test]
    fn new_batches_do_not_shorten_the_wait_but_a_stop_does() {
        let (sender, receiver) = mpsc::channel();
        for _ in 0..3 {
            sender.send(Wake::Queued).unwrap();
        }
        let started = Instant::now();
        hold_off(&receiver, Duration::from_millis(80));
        assert!(started.elapsed() >= Duration::from_millis(80));

        sender.send(Wake::Queued).unwrap();
        sender.send(Wake::Now).unwrap();
        let started = Instant::now();
        hold_off(&receiver, Duration::from_secs(20));
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_delivery_fault_is_cleared_together_with_its_repair() {
        let directory = tempfile::tempdir().unwrap();
        let spool = Mutex::new(PendingSpool::open(directory.path()).unwrap());
        let faults = DeliveryFaults::default();
        let batch = |run: u8| EventBatch {
            collector_run_id: vec![run; 16],
            first_sequence: 1,
            events: vec![CollectorEvent {
                observed_at_utc_ms: 1_700_000_000_000,
                monotonic_ms: 1,
                body: Some(collector_event::Body::SystemInterval(
                    timelens_ipc::SystemInterval {
                        kind: "system_end".into(),
                        started_utc_ms: 1_700_000_000_000,
                        duration_ms: 0,
                        timezone_offset_minutes: 0,
                    },
                )),
            }],
        };
        for run in [1, 2] {
            assert!(spool.lock().unwrap().push(&batch(run)).unwrap());
        }

        report_delivery_fault(&faults, DeliveryFault::RejectedRun(vec![1; 16]));
        assert!(!repair_delivery_fault(&spool, &faults, &[2; 16]).unwrap());
        assert!(!delivery_fault_pending(&faults));
        assert_eq!(spool.lock().unwrap().front().unwrap().unwrap().0, batch(2));

        report_delivery_fault(&faults, DeliveryFault::RejectedRun(vec![2; 16]));
        assert!(repair_delivery_fault(&spool, &faults, &[2; 16]).unwrap());
        assert!(spool.lock().unwrap().is_empty());

        assert!(spool.lock().unwrap().push(&batch(3)).unwrap());
        report_delivery_fault(&faults, DeliveryFault::UnreadableSpool);
        assert!(repair_delivery_fault(&spool, &faults, &[3; 16]).unwrap());
        assert!(spool.lock().unwrap().is_empty());
        assert!(!repair_delivery_fault(&spool, &faults, &[3; 16]).unwrap());
    }
}
