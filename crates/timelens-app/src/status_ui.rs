//! The window's toast and links: how a status reads, the file it names, and
//! pages opened in the browser.

use std::path::PathBuf;

use slint::ComponentHandle;

use crate::{AppWindow, SettingsState, ShellState, i18n};

/// The toast's and the about page's callbacks.
pub(crate) fn install(window: &AppWindow) {
    let settings = window.global::<SettingsState>();
    let shell = window.global::<ShellState>();
    shell.on_status_kind(|message| status_kind(&message));
    shell.on_status_path(|message| {
        status_path(&message)
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default()
            .into()
    });
    shell.on_open_folder(|path| {
        // Explorer opens the folder with the exported file selected.
        let _ = std::process::Command::new("explorer.exe")
            .arg(format!("/select,{path}"))
            .spawn();
    });
    // Timelens itself makes no network requests; the browser looks for updates.
    settings.on_check_updates(|| open_in_browser(RELEASES_URL));
    settings.on_open_project(|| open_in_browser(PROJECT_URL));
}

/// Shows `message` in the toast; an empty one takes the toast away.
pub(crate) fn show_status(window: &AppWindow, message: impl Into<slint::SharedString>) {
    window
        .global::<ShellState>()
        .set_action_status(message.into());
}

/// How the toast treats a status: 0 a result that fades, 1 work still going,
/// 2 a failure that stays until dismissed.
fn status_kind(message: &str) -> i32 {
    if i18n::reads_as_failure(message) {
        2
    } else if message.ends_with('…') {
        1
    } else {
        0
    }
}

/// The file an export status names, when it still exists. Every language puts
/// the path last, so it starts at the first drive or share that leads to it.
fn status_path(message: &str) -> Option<PathBuf> {
    message
        .char_indices()
        .filter(|&(index, _)| {
            let rest = &message.as_bytes()[index..];
            rest.starts_with(br"\\")
                || (rest.len() > 2
                    && rest[0].is_ascii_alphabetic()
                    && rest[1..].starts_with(b":\\"))
        })
        .map(|(index, _)| PathBuf::from(message[index..].trim()))
        .find(|path| path.exists())
}

const PROJECT_URL: &str = "https://github.com/ReasonW6/Timelens";
const RELEASES_URL: &str = "https://github.com/ReasonW6/Timelens/releases";

/// Opens a page in the default browser; the app itself stays offline.
fn open_in_browser(url: &str) {
    let _ = std::process::Command::new("explorer.exe").arg(url).spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_path_finds_the_exported_file_in_any_language() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("Timelens 统计.csv");
        std::fs::write(&file, "").unwrap();
        let path = file.display().to_string();
        for message in [
            format!("统计已导出到 {path}"),
            format!("Statistics exported to {path}"),
            format!("統計のエクスポート先: {path}"),
            format!("Backup created and verified · 3 files · 1.2 MB, exported to {path}"),
        ] {
            assert_eq!(status_path(&message), Some(file.clone()), "{message}");
        }
        assert_eq!(
            status_path(&format!("Statistics exported to {path}.gone")),
            None
        );
        assert_eq!(status_path("正在记录"), None);
    }
}
