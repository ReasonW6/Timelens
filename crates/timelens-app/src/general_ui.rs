use crate::i18n::tr;
use crate::{AppWindow, SettingsState, startup};
use slint::ComponentHandle;
use std::{
    cell::Cell,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
};

struct Update {
    state: Result<startup::StartupState, String>,
    message: Option<String>,
}

fn request(
    window: &AppWindow,
    task: &Option<String>,
    enabled: Option<bool>,
    busy: &Arc<AtomicBool>,
    sender: &mpsc::Sender<Update>,
) {
    let Some(task) = task.clone() else {
        return;
    };
    let settings = window.global::<SettingsState>();
    if busy.swap(true, Ordering::AcqRel) {
        return;
    }
    // Opening the page re-reads the setting each time. Once a state is shown it
    // stays put meanwhile, so the switch and its status line do not flicker.
    if enabled.is_some() || settings.get_startup_status().is_empty() {
        settings.set_startup_busy(true);
        settings.set_startup_status(
            if enabled.is_some() {
                tr!("等待管理员确认…")
            } else {
                tr!("正在读取启动设置…")
            }
            .into(),
        );
    }
    let sender = sender.clone();
    let weak = window.as_weak();
    thread::spawn(move || {
        let message = enabled.map(|enabled| match startup::set(&task, enabled) {
            Ok(()) => if enabled {
                tr!("已开启开机自启动")
            } else {
                // The page's note already says recording goes on; the same
                // words as a later re-read keep the line from changing.
                tr!("已关闭开机自启动")
            }
            .to_owned(),
            Err(error) => format!("{error:#}"),
        });
        let state = startup::read(&task).map_err(|error| format!("{error:#}"));
        let _ = sender.send(Update { state, message });
        let _ = weak.upgrade_in_event_loop(|window| {
            window.global::<SettingsState>().invoke_startup_ready();
        });
    });
}

pub fn install(window: &AppWindow, task: Option<String>) {
    let settings = window.global::<SettingsState>();
    let (sender, receiver) = mpsc::channel::<Update>();
    let busy = Arc::new(AtomicBool::new(false));
    if task.is_none() {
        settings.set_startup_status(tr!("开机自启动仅在安装版中可用").into());
    }
    let weak = window.as_weak();
    let read_task = task.clone();
    let read_busy = Arc::clone(&busy);
    let read_sender = sender.clone();
    settings.on_general_opened(move || {
        if let Some(window) = weak.upgrade() {
            request(&window, &read_task, None, &read_busy, &read_sender);
        }
    });
    // A change asked for while a re-read runs waits for it instead of being lost.
    let pending = Rc::new(Cell::new(None));
    let weak = window.as_weak();
    let change_task = task.clone();
    let change_busy = Arc::clone(&busy);
    let change_sender = sender.clone();
    let change_pending = Rc::clone(&pending);
    settings.on_startup_changed(move |enabled| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let settings = window.global::<SettingsState>();
        if settings.get_startup_available() {
            if change_busy.load(Ordering::Acquire) {
                change_pending.set(Some(enabled));
                settings.set_startup_busy(true);
                settings.set_startup_status(tr!("等待管理员确认…").into());
                return;
            }
            request(
                &window,
                &change_task,
                Some(enabled),
                &change_busy,
                &change_sender,
            );
        }
    });
    request(window, &task, None, &busy, &sender);
    let weak = window.as_weak();
    settings.on_startup_ready(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let settings = window.global::<SettingsState>();
        for update in receiver.try_iter() {
            busy.store(false, Ordering::Release);
            settings.set_startup_busy(false);
            match update.state {
                Ok(state)
                    if pending
                        .get()
                        .is_some_and(|enabled| enabled != state.enabled) =>
                {
                    pending.set(None);
                    settings.set_startup_enabled(state.enabled);
                    settings.set_startup_available(true);
                    request(&window, &task, Some(!state.enabled), &busy, &sender);
                }
                Ok(state) => {
                    pending.set(None);
                    settings.set_startup_enabled(state.enabled);
                    settings.set_startup_available(true);
                    let message = update.message.unwrap_or_else(|| {
                        if !state.consistent {
                            tr!("主程序与采集器的自启动状态不一致，请开启开关同步设置")
                        } else if state.enabled {
                            tr!("已开启开机自启动")
                        } else {
                            tr!("已关闭开机自启动")
                        }
                        .to_owned()
                    });
                    settings.set_startup_status(message.into());
                }
                Err(error) => {
                    pending.set(None);
                    settings.set_startup_available(false);
                    settings.set_startup_status(error.into());
                }
            }
        }
    });
}
