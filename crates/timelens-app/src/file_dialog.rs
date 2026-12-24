//! The system's file and folder pickers. They wait for the user, so they run on
//! worker threads; each belongs to the window it was opened from, which keeps
//! it in front of that window and the window out of reach until it closes.

use std::{
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
};

use anyhow::{Context, Result, bail};

use crate::{i18n::tr, window_chrome};

/// The window a picker belongs to, taken on the UI thread for a worker.
#[derive(Clone, Copy)]
pub(crate) struct Owner(isize);

impl Owner {
    /// `window`, or no window while it has no native one.
    pub(crate) fn of(window: &slint::Window) -> Self {
        Self(window_chrome::native_id(window).unwrap_or(0))
    }
}

/// Whether a picker is up. A second one, asked for before the first had time to
/// take its window out of reach, counts as cancelled.
static OPEN: AtomicBool = AtomicBool::new(false);

struct Open;

impl Open {
    fn begin() -> Option<Self> {
        // Not `then_some`: an `Open` made in vain would free it when dropped.
        (!OPEN.swap(true, Ordering::AcqRel)).then(|| Self)
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        OPEN.store(false, Ordering::Release);
    }
}

/// Asks for a file to open, or, with `save`, where to save one.
pub(crate) fn choose_file(owner: Owner, save: bool, extension: &str) -> Result<Option<PathBuf>> {
    choose_named(owner, save, extension, None)
}

/// Like `choose_file`, offering `name` as the file name when saving.
pub(crate) fn choose_named(
    owner: Owner,
    save: bool,
    extension: &str,
    name: Option<&str>,
) -> Result<Option<PathBuf>> {
    let Some(_open) = Open::begin() else {
        return Ok(None);
    };
    use windows_sys::Win32::UI::Controls::Dialogs::*;
    let mut path = vec![0_u16; 32768];
    let (kind, open_title, save_title, default_name) = match extension {
        "exe" => (tr!("应用程序"), tr!("选择要设置规则的应用程序"), "", ""),
        "zip" => (
            tr!("Timelens 备份"),
            tr!("选择 Timelens 备份"),
            tr!("保存备份"),
            tr!("Timelens 备份"),
        ),
        "webp" => (
            tr!("WebP 图片"),
            tr!("选择图片"),
            tr!("导出快照"),
            tr!("Timelens 快照"),
        ),
        "json" => (
            tr!("JSON 文件"),
            tr!("选择文件"),
            tr!("导出统计"),
            tr!("Timelens 统计"),
        ),
        "csv" => (
            tr!("CSV 表格"),
            tr!("选择文件"),
            tr!("导出统计"),
            tr!("Timelens 统计"),
        ),
        _ => (
            tr!("Timelens 文件"),
            tr!("选择文件"),
            tr!("导出 Timelens 文件"),
            "Timelens",
        ),
    };
    if save {
        let name = name.map_or_else(
            || {
                format!(
                    "{default_name} {}",
                    chrono::Local::now().format("%Y-%m-%d %H-%M")
                )
            },
            str::to_owned,
        );
        for (index, c) in format!("{name}.{extension}").encode_utf16().enumerate() {
            path[index] = c;
        }
    }
    let filter: Vec<u16> = format!("{kind} (*.{extension})\0*.{extension}\0\0")
        .encode_utf16()
        .collect();
    let ext: Vec<u16> = extension.encode_utf16().chain(Some(0)).collect();
    let title: Vec<u16> = if save { save_title } else { open_title }
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let mut dialog = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner.0 as _,
        lpstrFile: path.as_mut_ptr(),
        nMaxFile: path.len() as u32,
        lpstrFilter: filter.as_ptr(),
        lpstrDefExt: ext.as_ptr(),
        lpstrTitle: title.as_ptr(),
        Flags: OFN_NOCHANGEDIR
            | OFN_PATHMUSTEXIST
            | OFN_EXPLORER
            | if save { 0 } else { OFN_FILEMUSTEXIST },
        ..Default::default()
    };
    // SAFETY: `dialog` points at the path, filter, extension and title buffers, which all outlive the call, and `nMaxFile` is the path buffer's length. The owner is a window handle passed by value.
    let okay = unsafe {
        if save {
            GetSaveFileNameW(&mut dialog)
        } else {
            GetOpenFileNameW(&mut dialog)
        }
    };
    if okay == 0 {
        // SAFETY: Takes no arguments and returns the last common-dialog error code.
        let code = unsafe { CommDlgExtendedError() };
        if code != 0 {
            bail!(tr!("文件选择窗口失败：{}", code));
        }
        return Ok(None);
    }
    let chosen = PathBuf::from(String::from_utf16(
        &path[..path.iter().position(|c| *c == 0).unwrap_or(path.len())],
    )?);
    // Exports never overwrite: a name already taken gets a number instead.
    if save && chosen.exists() {
        let stem = chosen
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default();
        let free = (2..1000)
            .map(|number| chosen.with_file_name(format!("{stem} ({number}).{extension}")))
            .find(|candidate| !candidate.exists())
            .context(tr!("同名文件太多，请换一个文件名"))?;
        return Ok(Some(free));
    }
    Ok(Some(chosen))
}
/// Ask for a folder with the system folder picker, titled `title`.
pub(crate) fn choose_folder(owner: Owner, title: &str) -> Result<Option<PathBuf>> {
    let Some(_open) = Open::begin() else {
        return Ok(None);
    };
    use windows::{
        Win32::{
            Foundation::{ERROR_CANCELLED, HWND},
            System::Com::{
                CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
                CoTaskMemFree,
            },
            UI::Shell::{
                FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, FileOpenDialog,
                IFileOpenDialog, SIGDN_FILESYSPATH,
            },
        },
        core::{HRESULT, HSTRING},
    };
    // SAFETY: Initializes COM for this dialog thread; an existing initialization is fine.
    let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    // SAFETY: COM is initialized on this thread and the CLSID is a static GUID.
    let dialog: IFileOpenDialog =
        unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER) }
            .context(tr!("无法打开文件夹选择窗口"))?;
    // SAFETY: `dialog` is a live COM interface on this thread; the options are plain flags.
    unsafe {
        dialog.SetOptions(
            dialog.GetOptions()? | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST,
        )?;
        dialog.SetTitle(&HSTRING::from(title))?;
    }
    let owner = (owner.0 != 0).then_some(HWND(owner.0 as *mut _));
    // SAFETY: `dialog` is a live COM interface on this thread; the owner is a window handle passed by value.
    if let Err(error) = unsafe { dialog.Show(owner) } {
        if error.code() == HRESULT::from_win32(ERROR_CANCELLED.0) {
            return Ok(None);
        }
        bail!(tr!("文件夹选择窗口失败：{}", error));
    }
    // SAFETY: `dialog` is a live COM interface whose Show succeeded, so it has a result.
    let name = unsafe { dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)? };
    // SAFETY: GetDisplayName returned a NUL-terminated string that stays allocated until the free below.
    let text = unsafe { name.to_string() };
    // SAFETY: `name` was allocated with CoTaskMemAlloc, is freed once and not used again.
    unsafe { CoTaskMemFree(Some(name.0.cast())) };
    Ok(Some(PathBuf::from(text?)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_picker_is_up_at_a_time() {
        let first = Open::begin().unwrap();
        assert!(Open::begin().is_none());
        // Cancelled at once, without a picker.
        assert!(
            choose_file(Owner(0), false, "zip").unwrap().is_none()
                && choose_folder(Owner(0), "").unwrap().is_none()
        );
        drop(first);
        assert!(Open::begin().is_some());
    }
}
