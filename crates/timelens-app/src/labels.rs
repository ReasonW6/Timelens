//! Times, durations, sizes and reasons in the words the window shows.

use crate::i18n::{tr, trn};
use chrono::TimeZone;
use std::time::{SystemTime, UNIX_EPOCH};
use timelens_storage::{RetentionPolicy, SnapshotMissingReason, SnapshotPolicy};

pub(crate) fn unix_time_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

/// A moment in words: the time alone today, with the date otherwise.
pub(crate) fn moment_label(timestamp: i64) -> String {
    let Some(value) = chrono::Local.timestamp_millis_opt(timestamp).single() else {
        return tr!("时间不可用").to_owned();
    };
    if value.date_naive() == chrono::Local::now().date_naive() {
        value.format("%H:%M").to_string()
    } else {
        snapshot_time_label(timestamp)
    }
}

/// A stretch in words, with the date where it is not today.
pub(crate) fn span_label(start: i64, end: i64) -> String {
    let date = |timestamp: i64| {
        chrono::Local
            .timestamp_millis_opt(timestamp)
            .single()
            .map(|value| value.date_naive())
    };
    let end_text = if date(start) == date(end - 1) {
        clock_label(end)
    } else {
        moment_label(end)
    };
    format!("{} – {end_text}", moment_label(start))
}

pub(crate) fn clock_label(timestamp: i64) -> String {
    chrono::Local
        .timestamp_millis_opt(timestamp)
        .single()
        .map_or_else(String::new, |value| value.format("%H:%M").to_string())
}

pub(crate) fn snapshot_time_label(timestamp_utc_ms: i64) -> String {
    use chrono::Datelike;
    chrono::DateTime::from_timestamp_millis(timestamp_utc_ms)
        .map(|value| {
            let value = value.with_timezone(&chrono::Local);
            let format = if value.year() == chrono::Local::now().year() {
                tr!("%-m月%-d日 %H:%M")
            } else {
                tr!("%Y年%-m月%-d日 %H:%M")
            };
            value.format(format).to_string()
        })
        .unwrap_or_else(|| tr!("时间不可用").to_owned())
}

pub(crate) fn grouped_count(value: u64) -> String {
    let digits = value.to_string();
    digits
        .chars()
        .enumerate()
        .fold(String::new(), |mut output, (index, digit)| {
            if index > 0 && (digits.len() - index).is_multiple_of(3) {
                output.push(',');
            }
            output.push(digit);
            output
        })
}

pub(crate) fn ratio(value_ms: u64, range_ms: f64) -> f32 {
    (value_ms as f64 / range_ms).clamp(0.0, 1.0) as f32
}

pub(crate) fn format_duration(milliseconds: u64) -> String {
    let seconds = milliseconds / 1_000;
    let hours = seconds / 3_600;
    let minutes = seconds % 3_600 / 60;
    let seconds = seconds % 60;
    if hours > 0 {
        if minutes == 0 {
            tr!("{}小时", hours)
        } else {
            tr!("{}小时{}分", hours, minutes)
        }
    } else if minutes > 0 {
        if seconds == 0 {
            tr!("{}分", minutes)
        } else {
            tr!("{}分{}秒", minutes, seconds)
        }
    } else {
        tr!("{}秒", seconds)
    }
}

pub(crate) fn format_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.1} GiB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

pub(crate) fn retention_label(policy: RetentionPolicy) -> String {
    let time = policy.days.map_or_else(
        || tr!("永久保留").to_owned(),
        |days| trn!(days, "保留 {} 天", days),
    );
    tr!(
        "{}。数据库超过 {} 时，从最早的一天开始清理。",
        time,
        format_bytes(policy.max_bytes)
    )
}

pub(crate) fn snapshot_policy_label(policy: SnapshotPolicy) -> String {
    let enabled = if policy.enabled {
        tr!("已启用")
    } else {
        tr!("已停用")
    };
    let target = if policy.capture_all_displays {
        tr!("全部显示器")
    } else {
        tr!("当前显示器")
    };
    let days = policy
        .retention_days
        .map_or_else(|| tr!("永久").to_owned(), |days| trn!(days, "{} 天", days));
    tr!(
        "{} · 每 {} 分钟 · {} · {} / {}",
        enabled,
        policy.interval_minutes,
        target,
        days,
        format_bytes(policy.max_bytes)
    )
}

pub(crate) fn snapshot_reason_label(reason: SnapshotMissingReason) -> &'static str {
    match reason {
        SnapshotMissingReason::DesktopIdle => tr!("桌面空闲"),
        SnapshotMissingReason::GlobalPause => tr!("已暂停记录"),
        SnapshotMissingReason::Locked => tr!("锁屏"),
        SnapshotMissingReason::Sleep => tr!("睡眠/恢复"),
        SnapshotMissingReason::SecureDesktop => tr!("安全桌面/UAC"),
        SnapshotMissingReason::SessionDisconnected => tr!("会话断开"),
        SnapshotMissingReason::RemoteSession => tr!("远程会话"),
        SnapshotMissingReason::PrivacyExclusion => tr!("隐私排除"),
        SnapshotMissingReason::CaptureFailed => tr!("捕获失败"),
        SnapshotMissingReason::LowDisk => tr!("可用空间低于 2 GB"),
        SnapshotMissingReason::RetentionCleaned => tr!("保留策略已清理"),
        SnapshotMissingReason::UserDeleted => tr!("用户已删除"),
        SnapshotMissingReason::BackupOmitted => tr!("备份未包含图片"),
        SnapshotMissingReason::RecoveryCorruption => tr!("图片损坏，无法恢复"),
    }
}

/// What a gap in the data stands for.
pub(crate) fn gap_reason_label(reason: &str) -> &str {
    match reason {
        "unobserved" => tr!("采集器没有运行记录"),
        "collector_restart" => tr!("采集器重启"),
        "buffer_overflow" => tr!("记录过多，部分丢失"),
        "input_overflow" => tr!("部分输入没有计入"),
        "clock_discontinuity" => tr!("系统时间跳变"),
        "retention_time" => tr!("超过保留期，已清理"),
        "retention_space" => tr!("超过空间上限，已清理"),
        "user_deleted" => tr!("已手动删除"),
        "recovery_corruption" => tr!("损坏恢复时丢失"),
        "global_pause" => tr!("已暂停记录"),
        "privacy_exclusion" => tr!("不记录的应用"),
        "session_disconnected" => tr!("会话断开"),
        "secure_desktop" => tr!("安全桌面"),
        _ => reason,
    }
}
