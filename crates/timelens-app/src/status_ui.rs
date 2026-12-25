//! The window's toast and links: how a status reads, the file it names, and
//! pages opened in the browser.

use std::{path::PathBuf, sync::Mutex};

use slint::{ComponentHandle, SharedString};
use timelens_storage::Storage;

use crate::{AppWindow, DataState, SettingsState, ShellState, StatusKind};

/// The toast's and the about page's callbacks.
pub(crate) fn install(window: &AppWindow) {
    let settings = window.global::<SettingsState>();
    let shell = window.global::<ShellState>();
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

/// Says in the toast how something went; it fades by itself.
pub(crate) fn show_result(window: &AppWindow, message: impl Into<SharedString>) {
    show(window, StatusKind::Result, message);
}

/// Says in the toast what is still going on, until something replaces it.
pub(crate) fn show_progress(window: &AppWindow, message: impl Into<SharedString>) {
    show(window, StatusKind::Progress, message);
}

/// Says in the toast what failed or cannot be done; it stays until dismissed.
pub(crate) fn show_failure(window: &AppWindow, message: impl Into<SharedString>) {
    show(window, StatusKind::Failure, message);
}

/// Whether the window is where the user can see it.
pub(crate) fn seen(window: &AppWindow) -> bool {
    window.window().is_visible() && !window.window().is_minimized()
}

/// Says what failed also by the tray icon while the window is out of sight.
pub(crate) fn show_failure_anywhere(window: &AppWindow, message: String) {
    if !seen(window) {
        crate::tray::show_message("Timelens", message.clone(), false);
    }
    show_failure(window, message);
}

/// Says that reading something to show failed, unless the dataset has stopped:
/// until the restart or recovery the user was told to do reading may fail, and
/// saying so every time would only cover that up.
pub(crate) fn show_read_failure(
    window: &AppWindow,
    storage: &Mutex<Storage>,
    message: impl Into<SharedString>,
) {
    let stopped = match storage.try_lock() {
        Ok(storage) => storage.quarantine().is_some(),
        Err(_) => window.global::<DataState>().get_recovery_needed(),
    };
    if !stopped {
        show_failure(window, message);
    }
}

/// Takes the toast away.
pub(crate) fn clear(window: &AppWindow) {
    show(window, StatusKind::Result, "");
}

/// Shows a status of a kind known only as it comes in.
pub(crate) fn show(window: &AppWindow, kind: StatusKind, message: impl Into<SharedString>) {
    let shell = window.global::<ShellState>();
    // The kind first: the toast decides whether to fade as the words change.
    shell.set_status_kind(kind);
    shell.set_action_status(message.into());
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
    fn a_failed_read_does_not_cover_what_a_stopped_dataset_asks_for() {
        let drawn = crate::window_tests::Drawn::new();
        let window = &drawn.window;
        let directory = tempfile::tempdir().unwrap();
        let storage = Mutex::new(Storage::open(directory.path()).unwrap());
        let said = || window.global::<ShellState>().get_action_status();
        show_read_failure(window, &storage, "unread");
        assert_eq!(said(), "unread");
        show_failure(window, "recover");
        // Told to recover, while a long task holds the storage.
        window.global::<DataState>().set_recovery_needed(true);
        let held = storage.lock().unwrap();
        show_read_failure(window, &storage, "unread");
        assert_eq!(said(), "recover");
        drop(held);
        // Recovered since: failures count again.
        show_read_failure(window, &storage, "unread");
        assert_eq!(said(), "unread");
    }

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
