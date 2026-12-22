//! Retention, cleanup and clearing all data from the settings page; each runs
//! off the UI thread and reports through the action status.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use anyhow::Result;
use slint::ComponentHandle;
use timelens_ipc::PROTOCOL_VERSION;
use timelens_storage::Storage;

use crate::i18n::{tr, trn};
use crate::state::ActionStatus;
use crate::{
    AppWindow, SettingsState, data_ui, format_bytes, snapshot, storage_lock::lock_storage,
    unix_time_ms,
};

/// The data settings' retention, cleanup and clear-all actions.
pub(crate) fn install(
    window: &AppWindow,
    storage: Arc<Mutex<Storage>>,
    busy: Arc<AtomicBool>,
    sender: mpsc::Sender<ActionStatus>,
) {
    install_retention_callback(
        window,
        Arc::clone(&storage),
        Arc::clone(&busy),
        sender.clone(),
    );
    install_cleanup_callback(
        window,
        Arc::clone(&storage),
        Arc::clone(&busy),
        sender.clone(),
    );
    install_clear_callback(window, storage, busy, sender);
}

fn install_retention_callback(
    window: &AppWindow,
    storage: Arc<Mutex<Storage>>,
    busy: Arc<AtomicBool>,
    sender: mpsc::Sender<ActionStatus>,
) {
    let settings = window.global::<SettingsState>();
    settings.on_retention_cutoff(|days| {
        let cutoff = chrono::Local::now() - chrono::Duration::days(i64::from(days.max(0)));
        cutoff.format(tr!("%Y年%-m月%-d日")).to_string().into()
    });
    {
        let storage = Arc::clone(&storage);
        let busy = Arc::clone(&busy);
        let sender = sender.clone();
        settings.on_retention_space_selected(move |mib| {
            if mib <= 0 || busy.swap(true, Ordering::AcqRel) {
                return;
            }
            let storage = Arc::clone(&storage);
            let busy = Arc::clone(&busy);
            let sender = sender.clone();
            thread::spawn(move || {
                let result = snapshot::run_heavy_task(|| -> Result<String> {
                    let storage = lock_storage(&storage)?;
                    let mut policy = storage.maintenance().retention_policy()?;
                    policy.max_bytes = u64::try_from(mib)? * 1024 * 1024;
                    storage.maintenance().set_retention_policy(policy)?;
                    let report = storage.maintenance().apply_retention(unix_time_ms())?;
                    Ok(if report.activity_items + report.input_items == 0 {
                        tr!("空间上限已改为 {}", format_bytes(policy.max_bytes))
                    } else {
                        tr!(
                            "空间上限已改为 {}；清理活动 {} 项、输入 {} 项",
                            format_bytes(policy.max_bytes),
                            report.activity_items,
                            report.input_items
                        )
                    })
                });
                busy.store(false, Ordering::Release);
                let _ = sender.send(ActionStatus {
                    message: result.unwrap_or_else(|error| tr!("空间上限保存失败：{}", error)),
                    refresh: true,
                });
            });
        });
    }
    settings.on_retention_selected(move |days| {
        if busy.swap(true, Ordering::AcqRel) {
            return;
        }
        let storage = Arc::clone(&storage);
        let busy = Arc::clone(&busy);
        let sender = sender.clone();
        thread::spawn(move || {
            let result = snapshot::run_heavy_task(|| -> Result<String> {
                let storage = lock_storage(&storage)?;
                let mut policy = storage.maintenance().retention_policy()?;
                policy.days = (days > 0).then_some(days as u32);
                storage.maintenance().set_retention_policy(policy)?;
                let report = storage.maintenance().apply_retention(unix_time_ms())?;
                Ok(tr!(
                    "保留策略已更新；清理快照 {} 项、活动 {} 项、输入 {} 项",
                    report.snapshot_items,
                    report.activity_items,
                    report.input_items
                ))
            });
            busy.store(false, Ordering::Release);
            let _ = sender.send(ActionStatus {
                message: result.unwrap_or_else(|error| tr!("保留策略失败：{}", error)),
                refresh: true,
            });
        });
    });
}

fn install_cleanup_callback(
    window: &AppWindow,
    storage: Arc<Mutex<Storage>>,
    busy: Arc<AtomicBool>,
    sender: mpsc::Sender<ActionStatus>,
) {
    let settings = window.global::<SettingsState>();
    settings.on_run_cleanup(move || {
        if busy.swap(true, Ordering::AcqRel) {
            return;
        }
        let storage = Arc::clone(&storage);
        let busy = Arc::clone(&busy);
        let sender = sender.clone();
        thread::spawn(move || {
            let result = snapshot::run_heavy_task(|| {
                lock_storage(&storage).and_then(|storage| {
                    storage
                        .maintenance()
                        .apply_retention_and_compact(unix_time_ms())
                        .map_err(Into::into)
                })
            });
            busy.store(false, Ordering::Release);
            let message = match result {
                Ok(report) => tr!(
                    "清理完成：快照 {} 项、活动 {} 项、输入 {} 项、释放 {}",
                    report.snapshot_items,
                    report.activity_items,
                    report.input_items,
                    format_bytes(report.released_bytes)
                ),
                Err(error) => tr!("清理失败：{}", error),
            };
            let _ = sender.send(ActionStatus {
                message,
                refresh: true,
            });
        });
    });
}

fn install_clear_callback(
    window: &AppWindow,
    storage: Arc<Mutex<Storage>>,
    busy: Arc<AtomicBool>,
    sender: mpsc::Sender<ActionStatus>,
) {
    let settings = window.global::<SettingsState>();
    settings.on_clear_all(move || {
        if busy.swap(true, Ordering::AcqRel) {
            return;
        }
        let storage = Arc::clone(&storage);
        let busy = Arc::clone(&busy);
        let sender = sender.clone();
        let _ = sender.send(ActionStatus {
            message: tr!("正在暂停采集器并轮换全部数据密钥…").to_owned(),
            refresh: false,
        });
        thread::spawn(move || {
            let result = snapshot::run_heavy_task(|| -> Result<String> {
                let storage = lock_storage(&storage)?;
                let report = storage
                    .maintenance()
                    .clear_all_coordinated(Duration::from_secs(12))?;
                data_ui::dataset_changed();
                storage.record_component_health("core", PROTOCOL_VERSION, None)?;
                Ok(trn!(
                    report.deleted_rows,
                    "已清空 {} 行本地数据并轮换数据密钥",
                    report.deleted_rows
                ))
            });
            busy.store(false, Ordering::Release);
            let _ = sender.send(ActionStatus {
                message: result.unwrap_or_else(|error| tr!("清空失败：{}", error)),
                refresh: true,
            });
        });
    });
}
