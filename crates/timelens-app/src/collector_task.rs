//! Restarts the elevated collector through its scheduled task.
//!
//! The collector task only triggers at logon. After the tray's Quit, a crash that
//! outlasts the task's restart budget, or a core opened later from the Start menu,
//! nothing else would start it again and the timeline would silently stop growing.
//! The task already carries the elevation, so running it needs no UAC prompt.

use std::{
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::Duration,
};

use timelens_ipc::SingleInstanceGuard;
use windows::{
    Win32::{
        Foundation::{E_FAIL, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND},
        System::{
            Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx},
            TaskScheduler::{
                IExecAction, IRegisteredTask, ITaskService, TASK_RUNLEVEL_HIGHEST,
                TASK_RUNLEVEL_TYPE, TASK_STATE_QUEUED, TASK_STATE_RUNNING, TaskScheduler,
            },
            Variant::VARIANT,
        },
    },
    core::{BSTR, HRESULT, Interface},
};

pub const DEFAULT_TASK: &str = r"\Timelens\Collector";
/// A logon starts the core and collector tasks together; give the collector time
/// to take its mutex before treating it as missing.
const STARTUP_GRACE: Duration = Duration::from_secs(15);
const CHECK_INTERVAL: Duration = Duration::from_secs(60);
const MAX_BACKOFF_DOUBLINGS: u32 = 5;

static SUSPENDED: AtomicBool = AtomicBool::new(false);

/// Stop restarting the collector while the core is shutting it down on purpose.
pub fn suspend() {
    SUSPENDED.store(true, Ordering::Release);
}

pub fn resume() {
    SUSPENDED.store(false, Ordering::Release);
}

/// Accept only the product's own collector tasks, including isolated acceptance
/// installs such as `\Timelens-Acceptance-<id>\Collector`.
pub fn valid_task_path(path: &str) -> bool {
    path == DEFAULT_TASK
        || path
            .strip_prefix(r"\Timelens-Acceptance-")
            .and_then(|path| path.strip_suffix(r"\Collector"))
            .is_some_and(|id| {
                !id.is_empty()
                    && id
                        .bytes()
                        .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
            })
}

pub fn spawn_watchdog(task_path: String) {
    let spawned = thread::Builder::new()
        .name("timelens-collector-watchdog".to_owned())
        .spawn(move || watchdog(&task_path));
    if let Err(error) = spawned {
        eprintln!("collector watchdog could not start: {error}");
    }
}

fn watchdog(task_path: &str) {
    // SAFETY: Initializes COM for this watchdog thread, which lives for the rest of the process.
    if let Err(error) = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok() {
        eprintln!("collector watchdog could not initialize COM: {error}");
        return;
    }
    let mut consecutive_starts = 0_u32;
    let mut reported_missing_task = false;
    thread::sleep(STARTUP_GRACE);
    loop {
        if !SUSPENDED.load(Ordering::Acquire) {
            match SingleInstanceGuard::collector_running() {
                Ok(true) => consecutive_starts = 0,
                Ok(false) => {
                    consecutive_starts = consecutive_starts.saturating_add(1);
                    match start_task(task_path) {
                        Ok(()) => println!("started the collector task {task_path}"),
                        Err(error) if task_missing(&error) => {
                            if !reported_missing_task {
                                eprintln!("collector task {task_path} is not registered");
                                reported_missing_task = true;
                            }
                        }
                        Err(error) => {
                            eprintln!("collector task {task_path} did not start: {error}")
                        }
                    }
                }
                Err(error) => {
                    eprintln!("collector watchdog could not check the collector: {error}")
                }
            }
        }
        // A collector that keeps exiting, or a task that cannot start, is retried
        // with exponential backoff instead of once a minute forever.
        let doublings = consecutive_starts
            .saturating_sub(1)
            .min(MAX_BACKOFF_DOUBLINGS);
        thread::sleep(CHECK_INTERVAL * (1 << doublings));
    }
}

/// A missing task reports file-not-found, and a missing task folder path-not-found.
fn task_missing(error: &windows::core::Error) -> bool {
    [ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND]
        .iter()
        .any(|status| error.code() == HRESULT::from_win32(status.0))
}

/// The collector that a task runs.
#[derive(Debug, PartialEq, Eq)]
pub struct RegisteredCollector {
    pub directory: PathBuf,
    /// The task runs with the highest privileges its user has.
    pub highest_privileges: bool,
}

/// The collector that the task runs. The task definition is writable only by
/// administrators, so it may place the elevated collector in a protected
/// directory apart from the user-chosen installation, and say that it is
/// elevated. A missing task yields `None`.
pub fn registered_collector(task_path: &str) -> windows::core::Result<Option<RegisteredCollector>> {
    let task_path = task_path.to_owned();
    // COM is initialized on a short-lived thread so the UI thread keeps its own
    // apartment model.
    thread::spawn(move || {
        // SAFETY: Initializes COM for this thread before the Task Scheduler calls below.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok()?;
        let task = match open_task(&task_path) {
            Ok(task) => task,
            Err(error) if task_missing(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        // SAFETY: COM is initialized on this thread and `task` is a live Task Scheduler interface; `count` is a live out value.
        unsafe {
            let definition = task.Definition()?;
            let actions = definition.Actions()?;
            let mut count = 0;
            actions.Count(&mut count)?;
            if count != 1 {
                return Ok(None);
            }
            let mut path = BSTR::new();
            actions
                .get_Item(1)?
                .cast::<IExecAction>()?
                .Path(&mut path)?;
            let mut run_level = TASK_RUNLEVEL_TYPE::default();
            definition.Principal()?.RunLevel(&mut run_level)?;
            Ok(PathBuf::from(path.to_string())
                .parent()
                .map(|directory| RegisteredCollector {
                    directory: directory.to_path_buf(),
                    highest_privileges: run_level == TASK_RUNLEVEL_HIGHEST,
                }))
        }
    })
    .join()
    .unwrap_or_else(|_| Err(windows::core::Error::from_hresult(E_FAIL)))
}

pub(crate) fn open_task(task_path: &str) -> windows::core::Result<IRegisteredTask> {
    let (folder, name) = task_path
        .rsplit_once('\\')
        .filter(|(folder, _)| !folder.is_empty())
        .ok_or_else(|| {
            windows::core::Error::from_hresult(HRESULT::from_win32(ERROR_FILE_NOT_FOUND.0))
        })?;
    // SAFETY: COM is initialized on this thread; the CLSID is a static GUID and the empty VARIANTs mean the local machine and current user.
    unsafe {
        let service: ITaskService = CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)?;
        let local = VARIANT::default();
        service.Connect(&local, &local, &local, &local)?;
        service
            .GetFolder(&BSTR::from(folder))?
            .GetTask(&BSTR::from(name))
    }
}

fn start_task(task_path: &str) -> windows::core::Result<()> {
    let task = open_task(task_path)?;
    // SAFETY: COM is initialized on this thread and `task` is a live Task Scheduler interface.
    unsafe {
        let state = task.State()?;
        if state == TASK_STATE_RUNNING || state == TASK_STATE_QUEUED {
            return Ok(());
        }
        task.Run(&VARIANT::default())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_product_collector_tasks_are_accepted() {
        assert!(valid_task_path(DEFAULT_TASK));
        assert!(valid_task_path(
            r"\Timelens-Acceptance-0f87369f-a4e5\Collector"
        ));
        assert!(!valid_task_path(r"\Timelens\Core"));
        assert!(!valid_task_path(r"\Microsoft\Windows\Collector"));
        assert!(!valid_task_path(r"\Timelens\Nested\Collector"));
        assert!(!valid_task_path(r"\Timelens-Other\Collector"));
        assert!(!valid_task_path(r"\Timelens-Acceptance-invalid\Collector"));
        assert!(!valid_task_path(r"\Timelens-Acceptance-\Collector"));
    }

    #[test]
    fn a_missing_task_registers_no_collector() {
        let collector =
            registered_collector(r"\Timelens-Acceptance-00000000-0000\Collector").unwrap();
        assert_eq!(collector, None);
    }
}
