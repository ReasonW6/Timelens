//! Long work on the dataset, off the UI thread. The UI thread draws and
//! answers clicks, so whatever may wait for storage or takes longer than a
//! quick query goes through here.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
};

use anyhow::Result;
use slint::Weak;
use timelens_storage::Storage;

use crate::i18n::tr;
use crate::state::ActionStatus;
use crate::storage_errors::error_text;
use crate::{AppWindow, StatusKind, heavy_task, storage_lock::lock_storage};

/// Runs `work` on the storage as a heavy task: one at a time, waiting for
/// whatever holds the lock. For worker threads only.
pub(crate) fn with_storage<T>(
    storage: &Arc<Mutex<Storage>>,
    work: impl FnOnce(&mut Storage) -> Result<T>,
) -> Result<T> {
    heavy_task::run(|| work(&mut *lock_storage(storage)?))
}

/// The long actions a click starts, such as cleaning up or deleting snapshots.
/// One runs at a time; how it went is reported through the action status.
#[derive(Clone)]
pub(crate) struct Actions {
    storage: Arc<Mutex<Storage>>,
    running: Arc<AtomicBool>,
    sender: mpsc::Sender<ActionStatus>,
}

impl Actions {
    pub(crate) fn new(storage: Arc<Mutex<Storage>>, sender: mpsc::Sender<ActionStatus>) -> Self {
        Self {
            storage,
            running: Arc::new(AtomicBool::new(false)),
            sender,
        }
    }

    /// Whether an action is running, which the pages' controls wait out.
    pub(crate) fn running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    /// Starts an action, or `None` while another one runs.
    pub(crate) fn begin(&self) -> Option<Action> {
        if self.running.swap(true, Ordering::AcqRel) {
            return None;
        }
        Some(Action {
            running: Running(Arc::clone(&self.running)),
            storage: Arc::clone(&self.storage),
            sender: self.sender.clone(),
        })
    }

    /// Like `begin`, but says that data is being processed while another action
    /// runs, for controls that stay enabled meanwhile.
    pub(crate) fn begin_or_report(&self) -> Option<Action> {
        let action = self.begin();
        if action.is_none() {
            let _ = self.sender.send(ActionStatus {
                kind: StatusKind::Result,
                message: tr!("正在处理数据，请稍后再试").to_owned(),
                refresh: false,
            });
        }
        action
    }
}

/// Lets the next action start once dropped.
struct Running(Arc<AtomicBool>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// An action under way. The next one can start once it is finished or dropped.
pub(crate) struct Action {
    running: Running,
    storage: Arc<Mutex<Storage>>,
    sender: mpsc::Sender<ActionStatus>,
}

impl Action {
    /// Shows a status while the action goes on.
    pub(crate) fn say(&self, message: String) {
        let _ = self.sender.send(ActionStatus {
            kind: StatusKind::Progress,
            message,
            refresh: false,
        });
    }

    /// Does `work` on a worker thread, then reports what `describe` makes of
    /// the result: how it went, or what the user has to know went wrong.
    /// `refresh` has the pages read the dataset again.
    pub(crate) fn run<T>(
        self,
        refresh: bool,
        work: impl FnOnce(&mut Storage) -> Result<T> + Send + 'static,
        describe: impl FnOnce(Result<T>) -> std::result::Result<String, String> + Send + 'static,
    ) {
        thread::spawn(move || {
            let result = with_storage(&self.storage, work);
            let Self {
                running, sender, ..
            } = self;
            // Over before it is reported, so the refresh the report asks for
            // finds the controls enabled again.
            drop(running);
            let (kind, message) = match describe(result) {
                Ok(message) => (StatusKind::Result, message),
                Err(message) => (StatusKind::Failure, message),
            };
            let _ = sender.send(ActionStatus {
                kind,
                message,
                refresh,
            });
        });
    }

    /// Does `work` on a worker thread, then hands the result to `finish` on
    /// the UI thread, where the action ends.
    pub(crate) fn run_then<T: Send + 'static>(
        self,
        window: Weak<AppWindow>,
        work: impl FnOnce(&mut Storage) -> Result<T> + Send + 'static,
        finish: impl FnOnce(AppWindow, std::result::Result<T, String>) + Send + 'static,
    ) {
        thread::spawn(move || {
            let result = with_storage(&self.storage, work).map_err(|error| error_text(&error));
            let _ = window.upgrade_in_event_loop(move |window| {
                drop(self);
                finish(window, result);
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn actions() -> (tempfile::TempDir, Actions, mpsc::Receiver<ActionStatus>) {
        let directory = tempfile::tempdir().unwrap();
        let storage = Arc::new(Mutex::new(Storage::open(directory.path()).unwrap()));
        let (sender, receiver) = mpsc::channel();
        (directory, Actions::new(storage, sender), receiver)
    }

    #[test]
    fn one_action_runs_at_a_time_and_ends_before_it_reports() {
        let (_directory, actions, statuses) = actions();
        let action = actions.begin().unwrap();
        assert!(actions.running());
        assert!(actions.begin().is_none());
        assert!(statuses.try_recv().is_err());
        assert!(actions.begin_or_report().is_none());
        let refused = statuses.try_recv().unwrap();
        assert_eq!(refused.message, "正在处理数据，请稍后再试");
        assert_eq!(refused.kind, StatusKind::Result);
        assert!(!refused.refresh);

        let later = actions.clone();
        action.run(
            true,
            |storage| Ok(storage.schema_version()?),
            move |version| {
                assert!(!later.running());
                Ok(format!("{}", version.unwrap()))
            },
        );
        let done = statuses.recv().unwrap();
        assert!(done.refresh);
        assert_eq!(done.kind, StatusKind::Result);
        assert!(done.message.parse::<i64>().unwrap() > 0);
        assert!(actions.begin().is_some());
    }

    #[test]
    fn a_failed_action_reports_why_and_lets_the_next_one_start() {
        let (_directory, actions, statuses) = actions();
        actions.begin().unwrap().run(
            false,
            |_| anyhow::bail!("full"),
            |result: Result<()>| Err(result.unwrap_err().to_string()),
        );
        let failed = statuses.recv().unwrap();
        assert_eq!(failed.message, "full");
        assert_eq!(failed.kind, StatusKind::Failure);
        assert!(!failed.refresh);
        assert!(!actions.running());
        drop(actions.begin().unwrap());
        assert!(!actions.running());
    }
}
