//! Retention, cleanup and clearing all data from the settings page; each runs
//! off the UI thread and reports through the action status.

use std::time::Duration;

use slint::ComponentHandle;
use timelens_ipc::PROTOCOL_VERSION;
use timelens_storage::{Refusal, StorageError};

use crate::background::Actions;
use crate::i18n::{tr, trn};
use crate::storage_errors::error_text;
use crate::{AppWindow, SettingsState, data_ui, format_bytes, unix_time_ms};

/// The data settings' retention, cleanup and clear-all actions.
pub(crate) fn install(window: &AppWindow, actions: &Actions) {
    install_retention_callback(window, actions);
    install_cleanup_callback(window, actions);
    install_clear_callback(window, actions);
}

fn install_retention_callback(window: &AppWindow, actions: &Actions) {
    let settings = window.global::<SettingsState>();
    settings.on_retention_cutoff(|days| {
        let cutoff = chrono::Local::now() - chrono::Duration::days(i64::from(days.max(0)));
        cutoff.format(tr!("%Y年%-m月%-d日")).to_string().into()
    });
    {
        let actions = actions.clone();
        settings.on_retention_space_selected(move |mib| {
            if mib <= 0 {
                return;
            }
            let Some(action) = actions.begin() else {
                return;
            };
            action.run(
                true,
                move |storage| {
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
                },
                |result| result.map_err(|error| tr!("空间上限保存失败：{}", error_text(&error))),
            );
        });
    }
    let actions = actions.clone();
    settings.on_retention_selected(move |days| {
        let Some(action) = actions.begin() else {
            return;
        };
        action.run(
            true,
            move |storage| {
                let before = storage.maintenance().retained_days()?;
                let mut policy = storage.maintenance().retention_policy()?;
                policy.days = (days > 0).then_some(days as u32);
                storage.maintenance().set_retention_policy(policy)?;
                let report = storage
                    .maintenance()
                    .apply_changed_retention(before, unix_time_ms())?;
                Ok(tr!(
                    "保留策略已更新；清理快照 {} 项、活动 {} 项、输入 {} 项",
                    report.snapshot_items,
                    report.activity_items,
                    report.input_items
                ))
            },
            |result| result.map_err(|error| tr!("保留策略失败：{}", error_text(&error))),
        );
    });
}

fn install_cleanup_callback(window: &AppWindow, actions: &Actions) {
    let settings = window.global::<SettingsState>();
    let actions = actions.clone();
    settings.on_run_cleanup(move || {
        let Some(action) = actions.begin() else {
            return;
        };
        action.run(
            true,
            |storage| {
                Ok(storage
                    .maintenance()
                    .apply_retention_and_compact(unix_time_ms())?)
            },
            |result| match result {
                Ok(report) => Ok(tr!(
                    "清理完成：快照 {} 项、活动 {} 项、输入 {} 项、释放 {}",
                    report.snapshot_items,
                    report.activity_items,
                    report.input_items,
                    format_bytes(report.released_bytes)
                )),
                Err(error) => Err(tr!("清理失败：{}", error_text(&error))),
            },
        );
    });
}

fn clear_failure(error: &anyhow::Error) -> String {
    match error.downcast_ref() {
        // The data is gone, so this one did not fail to clear it.
        Some(StorageError::Refused(Refusal::KeyChangeFailed)) => error.to_string(),
        _ => tr!("清空失败：{}", error_text(error)),
    }
}

fn install_clear_callback(window: &AppWindow, actions: &Actions) {
    let settings = window.global::<SettingsState>();
    let actions = actions.clone();
    settings.on_clear_all(move || {
        let Some(action) = actions.begin() else {
            return;
        };
        action.say(tr!("正在暂停采集器并轮换全部数据密钥…").to_owned());
        action.run(
            true,
            |storage| {
                let report = storage
                    .maintenance()
                    .clear_all_coordinated(Duration::from_secs(12));
                // Even one that did not finish may have removed everything shown.
                data_ui::dataset_changed();
                let report = report?;
                storage.record_component_health("core", PROTOCOL_VERSION, None)?;
                let cleared = trn!(
                    report.deleted_rows,
                    "已清空 {} 行本地数据并轮换数据密钥",
                    report.deleted_rows
                );
                Ok(if report.collector_resumed {
                    Ok(cleared)
                } else {
                    // Cleared, yet nothing is recorded until the user acts.
                    Err(tr!(
                        "{}，但采集器未能恢复记录，请重新启动 Timelens",
                        cleared
                    ))
                })
            },
            |result| result.unwrap_or_else(|error| Err(clear_failure(&error))),
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_that_did_not_change_is_not_called_a_failed_clearing() {
        let refused = |refusal| anyhow::Error::from(StorageError::Refused(refusal));
        let cleared = refused(Refusal::KeyChangeFailed);
        assert_eq!(clear_failure(&cleared), cleared.to_string());
        let kept = refused(Refusal::KeyChangeUnsettled);
        assert_ne!(clear_failure(&kept), kept.to_string());
    }
}
