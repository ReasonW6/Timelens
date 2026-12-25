//! Errors as the user reads them: storage refusals in the interface language,
//! and why something failed down to its cause.

use timelens_storage::{Refusal, SwitchFailure};

use crate::i18n::tr;

/// Installed once at startup, so storage errors read in the current language
/// wherever they are shown.
pub(crate) fn install() {
    timelens_storage::set_refusal_text(text);
}

/// What `refusal` says, in the current language.
pub(crate) fn text(refusal: &Refusal) -> String {
    match refusal {
        Refusal::DistinctApplicationsRequired => tr!("请选择两个不同应用").to_owned(),
        Refusal::CategoryNameUnavailable => tr!("这个分类不能使用这个名称").to_owned(),
        Refusal::FolderRequired => tr!("目录不能为空").to_owned(),
        Refusal::CategoryNameInvalid => tr!("分类名称不能为空或过长").to_owned(),
        Refusal::Quarantined => {
            tr!("检测到数据损坏，已停止写入。请进入恢复界面，保留原件后恢复到新目录。").to_owned()
        }
        Refusal::DatabaseInUse => {
            tr!("数据库正被其他程序读取，这次没有完成。请稍后再试").to_owned()
        }
        Refusal::RetentionOutOfRange => tr!("保留天数或空间上限超出支持的范围").to_owned(),
        Refusal::SnapshotPolicyOutOfRange => {
            tr!("快照间隔、保留天数或空间上限超出支持的范围").to_owned()
        }
        Refusal::CollectorDidNotPause => {
            tr!("采集器没有确认暂停，没有清空任何数据。请稍后再试").to_owned()
        }
        Refusal::KeyChangeFailed => {
            tr!("数据已经清空，但数据密钥没有换成。请重新启动 Timelens，再清空一次").to_owned()
        }
        Refusal::RestoredRulesPending => tr!(
            "数据已经恢复，但排除规则还没有更新，采集器仍按原来的规则记录。请重新启动 Timelens"
        )
        .to_owned(),
        Refusal::KeyChangeUnsettled => tr!(
            "上一次更换的数据密钥还没有存到位，没有清空任何数据。请确认数据目录里的密钥文件不是只读、也没有被其他程序占用，重新启动 Timelens 后再试"
        )
        .to_owned(),
        Refusal::DatabaseIntegrityFailed => tr!("数据库完整性检查失败").to_owned(),
        Refusal::DatabaseReferencesFailed => tr!("数据库引用完整性检查失败").to_owned(),
        Refusal::BackupSchemaVersionInvalid => tr!("备份数据库版本无效").to_owned(),
        Refusal::BackupSchemaUnknown => tr!("备份包含未知或被修改的数据库结构").to_owned(),
        Refusal::BackupPasswordInvalid => tr!("独立密码不能为空或超过 1024 字节").to_owned(),
        Refusal::DestinationFileExists => tr!("目标文件已存在，请选择新文件名").to_owned(),
        Refusal::BackupPathInvalid => tr!("备份路径无效").to_owned(),
        Refusal::ArchiveTooManyFiles => tr!("ZIP 文件数量超出限制").to_owned(),
        Refusal::ArchiveUnexpectedPath => tr!("ZIP 包含重复、越界或未知路径").to_owned(),
        Refusal::ArchiveSizeOverflow => tr!("ZIP 容量溢出").to_owned(),
        Refusal::ArchiveTooLarge => tr!("ZIP 解压大小超出限制").to_owned(),
        Refusal::BackupPasswordWrong => tr!("这个备份设有密码，输入的密码不正确").to_owned(),
        Refusal::BackupManifestUnreadable => tr!("备份清单无效或密码错误").to_owned(),
        Refusal::BackupFormatIncompatible => tr!("不兼容的备份格式版本").to_owned(),
        Refusal::BackupManifestMismatch => tr!("清单与 ZIP 内容不一致").to_owned(),
        Refusal::BackupSchemaMismatch => tr!("数据库版本与备份清单不一致").to_owned(),
        Refusal::BackupImageCountMismatch => tr!("图片数量与数据库不一致").to_owned(),
        Refusal::SnapshotPixelsTooLarge => tr!("快照像素大小超出限制").to_owned(),
        Refusal::SnapshotPixelsCorrupt => tr!("快照像素校验失败").to_owned(),
        Refusal::ImageHashInvalid => tr!("图片哈希无效").to_owned(),
        Refusal::ReplaceNeedsConfirmation => {
            tr!("替换非空数据集需要确认；可先主动导出安全备份").to_owned()
        }
        Refusal::RestoreCopyIncomplete => tr!("恢复快照容器复制不完整").to_owned(),
        Refusal::BackupFileTooLarge => tr!("备份文件大小超出限制").to_owned(),
        Refusal::BackupDatabaseTooLarge => tr!(
            "数据库超过备份能恢复的大小（512 MiB），导出的备份将无法恢复。请先清理旧数据或缩短保留期后再导出"
        )
        .to_owned(),
        Refusal::BackupFileExpandsTooFar => tr!("备份文件解压超出限制").to_owned(),
        Refusal::BackupFileMissing => tr!("备份缺少必要文件").to_owned(),
        Refusal::BackupFileCorrupt => tr!("备份文件校验失败").to_owned(),
        Refusal::RecoveryDirectoryOverlaps => tr!("恢复目录必须与原数据目录分开").to_owned(),
        Refusal::RecoveryDirectoryNotEmpty => tr!("请选择一个新的空恢复目录").to_owned(),
        Refusal::RecoveryDirectoryInvalid => tr!("恢复目录无效").to_owned(),
        Refusal::SourceSchemaUnreadable => tr!("无法读取原数据库的数据结构").to_owned(),
        Refusal::RecoveryUnknownTable => tr!("恢复引用包含未知表").to_owned(),
        Refusal::RecoveryReferenceNotFound => tr!("无法定位损坏的引用记录").to_owned(),
        Refusal::RecoveryReferenceUnrepairable => tr!("恢复引用无法修复").to_owned(),
        Refusal::SnapshotRecordInvalid => tr!("快照记录无效").to_owned(),
        Refusal::SnapshotHashInvalid => tr!("快照哈希无效").to_owned(),
        Refusal::SnapshotPixelsUnverifiable => tr!("快照像素无法校验").to_owned(),
        Refusal::DestinationNotAbsolute => tr!("请选择本地固定磁盘的绝对路径").to_owned(),
        Refusal::DestinationParentUnavailable => tr!("目标父目录不可用").to_owned(),
        Refusal::DestinationThroughLink => {
            tr!("数据位置不能经过符号链接、联接或云占位目录").to_owned()
        }
        Refusal::DestinationNotDirectory => tr!("数据位置必须是目录").to_owned(),
        Refusal::DestinationOnNetwork => tr!("不支持网络数据目录").to_owned(),
        Refusal::DestinationRootInvalid => tr!("磁盘根路径无效").to_owned(),
        Refusal::DestinationNotFixedDisk => tr!("数据目录必须位于本地固定磁盘").to_owned(),
        Refusal::DestinationInCloudFolder => tr!("数据目录不能放在云同步目录").to_owned(),
        Refusal::DestinationInCloudRoot => tr!("目标位于已注册的云同步根目录").to_owned(),
        Refusal::DestinationUnresolvable => tr!("数据路径无法规范化").to_owned(),
        Refusal::DestinationOverlaps => tr!("新旧数据目录不能相同或互相包含").to_owned(),
        Refusal::DestinationNotEmpty => tr!("目标目录必须为空；Timelens 不会合并数据").to_owned(),
        Refusal::DestinationNotWritable => {
            tr!("无法在这个位置创建目录。请选择有写入权限的位置，或先建好一个空目录再迁移")
                .to_owned()
        }
        Refusal::DatasetSnapshotPathInvalid => tr!("数据集快照路径无效").to_owned(),
        Refusal::SwitchIncomplete {
            verified_copy,
            cause,
        } => tr!(
            "切换未完成，原数据仍使用；已验证的副本位于 {}。{}",
            verified_copy.display(),
            switch_failure(*cause)
        ),
    }
}

/// An error with every cause under it, so "cannot open the file" also says that
/// access was denied. A cause an outer message already quotes is not repeated.
pub(crate) fn error_text(error: &anyhow::Error) -> String {
    let mut text = error.to_string();
    for cause in error.chain().skip(1) {
        let cause = cause.to_string();
        if !cause.is_empty() && !text.contains(&cause) {
            text = tr!("{}：{}", text, cause);
        }
    }
    text
}

fn switch_failure(cause: SwitchFailure) -> &'static str {
    match cause {
        SwitchFailure::AccessDenied => tr!("没有权限写入数据位置记录。"),
        SwitchFailure::InUse => tr!("数据位置记录正被其他程序占用。"),
        SwitchFailure::DiskFull => tr!("磁盘空间不足。"),
        SwitchFailure::CopyUnusable => tr!("新位置的副本打不开。"),
        SwitchFailure::Other => tr!("无法更新数据位置记录。"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;

    #[test]
    fn an_error_names_each_cause_once() {
        let denied = || std::io::Error::other("access denied");
        assert_eq!(error_text(&denied().into()), "access denied");
        let wrapped = Err::<(), _>(denied()).context("cannot open").unwrap_err();
        assert_eq!(error_text(&wrapped), "cannot open：access denied");
        // Storage errors already quote what caused them.
        let storage = timelens_storage::StorageError::Io(denied());
        let quoted = storage.to_string();
        assert!(quoted.contains("access denied"));
        let outer = anyhow::Error::from(storage).context("cannot save");
        assert_eq!(error_text(&outer), format!("cannot save：{quoted}"));
    }
}
