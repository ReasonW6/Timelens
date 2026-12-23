use crate::background::with_storage;
use crate::i18n::{tr, trn};
use crate::storage_lock::lock_storage;
use crate::{AppWindow, DataAction, DataState, MovePhase, SnapshotUiState};
use anyhow::{Context, Result, anyhow, bail};
use chrono::TimeZone;
use slint::ComponentHandle;
use std::{
    cell::RefCell,
    fs,
    io::Write,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};
use timelens_ipc::{
    COLLECTOR_RESET_PAUSED_FILE, COLLECTOR_RESET_REQUEST_FILE, SingleInstanceGuard,
};
use timelens_storage::{
    BackupOptions, PreparedRestore, Refusal, RelocationStep, Storage, StorageError,
};

static DATA_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub fn data_generation() -> u64 {
    DATA_GENERATION.load(std::sync::atomic::Ordering::Acquire)
}
pub fn dataset_changed() {
    DATA_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Release);
    crate::snapshot::wake_scheduler();
}

pub fn choose_file(save: bool, extension: &str) -> Result<Option<PathBuf>> {
    choose_named(save, extension, None)
}

/// Like `choose_file`, offering `name` as the file name when saving.
pub fn choose_named(save: bool, extension: &str, name: Option<&str>) -> Result<Option<PathBuf>> {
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
    // SAFETY: `dialog` points at the path, filter, extension and title buffers, which all outlive the call, and `nMaxFile` is the path buffer's length.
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
pub(crate) fn choose_folder(title: &str) -> Result<Option<PathBuf>> {
    use windows::{
        Win32::{
            Foundation::ERROR_CANCELLED,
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
    // SAFETY: `dialog` is a live COM interface on this thread; no owner window is needed.
    if let Err(error) = unsafe { dialog.Show(None) } {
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
/// The directory a move fills: the chosen one when it is empty or new, or a
/// Timelens folder inside it, so any existing folder can be picked.
fn move_target(chosen: &str) -> Result<PathBuf> {
    let chosen = PathBuf::from(chosen.trim().trim_matches('"'));
    if chosen.as_os_str().is_empty() {
        bail!(tr!("请先选择新的数据位置"));
    }
    if !chosen.is_dir() || fs::read_dir(&chosen)?.next().is_none() {
        return Ok(chosen);
    }
    let inner = chosen.join("Timelens");
    if inner.is_dir() && fs::read_dir(&inner)?.next().is_some() {
        bail!(tr!(
            "{} 已存在且不是空文件夹。Timelens 不会合并或覆盖已有数据，请换一个位置",
            inner.display()
        ));
    }
    Ok(inner)
}
fn move_progress(step: RelocationStep, done: u64, total: u64) -> (f32, String) {
    let part = done as f32 / total.max(1) as f32;
    match step {
        RelocationStep::Checking => (0.02, tr!("正在检查当前数据…").to_owned()),
        RelocationStep::Copying => (
            0.04 + part * 0.78,
            tr!(
                "正在复制 {} / {}",
                crate::format_bytes(done),
                crate::format_bytes(total)
            ),
        ),
        RelocationStep::Verifying => (0.82 + part * 0.14, tr!("正在校验快照 {} / {}", done, total)),
        RelocationStep::Switching => (0.96 + part * 0.04, tr!("正在切换到新位置…").to_owned()),
    }
}
pub struct CollectorPause {
    request: PathBuf,
    paused: PathBuf,
    _absent: Option<SingleInstanceGuard>,
}
impl Drop for CollectorPause {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.request);
        let start = Instant::now();
        while self.paused.exists() && start.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}
pub fn pause_collector(directory: &Path) -> Result<CollectorPause> {
    // Owning the collector mutex proves no collector can start during replacement.
    let absent = SingleInstanceGuard::acquire_collector().ok();
    let request = directory.join(COLLECTOR_RESET_REQUEST_FILE);
    let paused = directory.join(COLLECTOR_RESET_PAUSED_FILE);
    let mut f = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&request)
        .context(tr!("另一个数据维护操作正在进行"))?;
    f.write_all(b"replace-dataset")?;
    f.sync_all()?;
    let guard = CollectorPause {
        request,
        paused: paused.clone(),
        _absent: absent,
    };
    if guard._absent.is_none() {
        let start = Instant::now();
        while !paused.exists() {
            if start.elapsed() > Duration::from_secs(10) {
                bail!(tr!("采集器未确认暂停，未替换数据"));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    Ok(guard)
}
enum Update {
    Path(PathBuf),
    Folder(PathBuf),
    Ready(String),
    Done(String),
    Checked(String),
    Failed(String),
    Canceled,
    Progress(f32, String),
    /// The message, and the data location it moved to.
    Moved(String, String),
    MoveFailed(String),
}

/// Where a restore unpacks a backup before it is checked or installed: beside
/// the data directory, which usually has the room, unless its parent takes no
/// new directory (as under Program Files); then the control directory.
fn stage_parent(storage: &Storage) -> PathBuf {
    let parent = storage
        .data_directory()
        .parent()
        .filter(|parent| crate::recovery::accepts_new_directory(parent))
        .map_or_else(
            || storage.control_directory().to_path_buf(),
            Path::to_path_buf,
        );
    remember_work_directory(storage.control_directory(), &parent);
    parent
}

/// The control directory's list of other directories where a restore, a move or a
/// recovery puts a dataset together, so one cut short there is cleaned up too. The
/// name is from when only restores were noted. Deleting all data does not delete it:
/// `remove_unfinished_work` does once every directory is clean, and until then it is
/// the one trace of where a copy may still be.
pub const WORK_DIRECTORIES_FILE: &str = "restore-stage-parents.txt";
/// Where a shorter list is written before it replaces the other.
pub const NEXT_WORK_DIRECTORIES_FILE: &str = "restore-stage-parents.next";

/// Notes that a dataset is about to be put together in `directory`.
pub fn remember_work_directory(control: &Path, directory: &Path) {
    if directory == control {
        return;
    }
    let line = directory.display().to_string();
    let noted = noted_work_directories(control).unwrap_or_default();
    if noted.lines().any(|known| known == line) {
        return;
    }
    // Added at the end, so a list that cannot be read keeps what it has.
    let added = fs::create_dir_all(control)
        .and_then(|()| {
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(control.join(WORK_DIRECTORIES_FILE))
        })
        .and_then(|mut list| list.write_all(format!("{line}\n").as_bytes()));
    if let Err(error) = added {
        eprintln!("work in {line} could not be noted: {error}");
    }
}

/// An error of a list names it, as the user may have to look into it.
fn in_list(list: &Path, error: std::io::Error) -> std::io::Error {
    std::io::Error::new(error.kind(), format!("{}: {error}", list.display()))
}

fn noted_work_directories(control: &Path) -> std::io::Result<String> {
    let list = control.join(WORK_DIRECTORIES_FILE);
    match fs::read_to_string(&list) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        noted => noted.map_err(|error| in_list(&list, error)),
    }
}

/// Makes `left` the list, or removes the list with nothing left in it. Cut short, it
/// is the old list that stays.
fn note_left_directories(control: &Path, left: &str) -> std::io::Result<()> {
    let list = control.join(WORK_DIRECTORIES_FILE);
    if left.is_empty() {
        return match fs::remove_file(&list) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            removed => removed.map_err(|error| in_list(&list, error)),
        };
    }
    let next = control.join(NEXT_WORK_DIRECTORIES_FILE);
    fs::File::create(&next)
        .and_then(|mut file| {
            file.write_all(left.as_bytes())?;
            file.sync_all()
        })
        .map_err(|error| in_list(&next, error))?;
    fs::rename(&next, &list).map_err(|error| in_list(&list, error))
}

/// Removes what a restore, a move or a recovery cut short by the process ending
/// left behind: a whole dataset with its key. It looks in the control directory,
/// in or beside the data directory, and wherever one was noted. A noted directory
/// stays noted until it is clean, also while its disk is not connected. Beside the
/// data directory, where versions without these notes unpacked, there may be
/// another user's work too, so there it only tries. Fails with the first failure,
/// after trying everywhere.
///
/// Returns where a copy may still be all the same: directories on a disk that is not
/// connected, folders that may be a copy or the user's own, and what is still beside
/// the data directory.
pub fn remove_unfinished_work(control: &Path, data: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut unsettled = data
        .parent()
        .map(Storage::try_remove_unfinished_work)
        .unwrap_or_default();
    let mut failed = None;
    // Whether nothing is left in there.
    let mut look_into = |directory: &Path| match Storage::remove_unfinished_work(directory) {
        Ok(left) => {
            let clean = left.is_empty();
            for path in left {
                if !unsettled.contains(&path) {
                    unsettled.push(path);
                }
            }
            clean
        }
        Err(error) => {
            failed.get_or_insert(error);
            false
        }
    };
    look_into(control);
    look_into(data);
    let mut left = String::new();
    let noted = noted_work_directories(control);
    let mut damaged = None;
    for line in noted.as_deref().unwrap_or_default().lines() {
        let directory = Path::new(line);
        if line.is_empty() || (directory.is_absolute() && look_into(directory)) {
            continue;
        }
        if !directory.is_absolute() {
            damaged.get_or_insert_with(|| {
                in_list(
                    &control.join(WORK_DIRECTORIES_FILE),
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("not the full path of a folder: {line:?}"),
                    ),
                )
            });
        }
        left.push_str(line);
        left.push('\n');
    }
    // A list that cannot be read keeps what it has, and nothing passes for clean.
    let written = match noted {
        Ok(noted) if noted == left && !left.is_empty() => Ok(()),
        Ok(_) => note_left_directories(control, &left),
        Err(error) => Err(error),
    };
    match failed.or(damaged).or(written.err()) {
        Some(error) => Err(error),
        None => Ok(unsettled),
    }
}

pub fn install(
    w: &AppWindow,
    storage: Arc<Mutex<Storage>>,
    snapshots: Rc<RefCell<SnapshotUiState>>,
) {
    let stage = Arc::new(Mutex::new(None::<PreparedRestore>));
    // The control directory never changes while Timelens runs.
    let mut control_directory = None;
    if let Ok(s) = lock_storage(&storage) {
        w.global::<DataState>()
            .set_current_directory(s.data_directory().display().to_string().into());
        control_directory = Some(s.control_directory().to_path_buf());
    }
    let (sender, receiver) = mpsc::channel();
    let weak = w.as_weak();
    w.global::<DataState>().on_action(move |action| {
        let Some(w) = weak.upgrade() else {
            return;
        };
        let g = w.global::<DataState>();
        if g.get_busy() {
            return;
        }
        let path = PathBuf::from(g.get_archive().as_str());
        let destination = g.get_destination().to_string();
        // Backups and restores each have their own password field.
        let password = if action == DataAction::CreateBackup {
            if g.get_password() != g.get_password_again() {
                g.set_status(tr!("两次输入的备份密码不一致").into());
                return;
            }
            g.get_password()
        } else {
            g.get_restore_password()
        }
        .to_string();
        let images = g.get_snapshots();
        let confirm = g.get_replace_confirmed();
        let slot = snapshots.borrow().selected_slot_id;
        // An exported snapshot is named after when it was taken.
        let slot_name = snapshots
            .borrow()
            .slots
            .iter()
            .find(|candidate| Some(candidate.id) == slot)
            .and_then(|candidate| {
                chrono::Local
                    .timestamp_millis_opt(
                        candidate
                            .captured_at_utc_ms
                            .unwrap_or(candidate.slot_started_utc_ms),
                    )
                    .single()
            })
            .map(|time| tr!("Timelens 快照 {}", time.format("%Y-%m-%d %H-%M")));
        if action == DataAction::OpenRecoveryTool {
            let result: Result<()> = (|| {
                use std::os::windows::process::CommandExt;
                let control = control_directory.clone().context(tr!("存储锁不可用"))?;
                std::process::Command::new(std::env::current_exe()?)
                    .args(["--recover", "--data-dir"])
                    .arg(control)
                    .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
                    .spawn()?;
                crate::tray::activate_existing(true);
                Ok(())
            })();
            if let Err(e) = result {
                g.set_status(tr!("无法进入恢复：{}", e).into());
            }
            return;
        }
        let storage = storage.clone();
        let sender = sender.clone();
        let wake = w.as_weak();
        let stage = stage.clone();
        g.set_busy(true);
        g.set_status("".into());
        if action == DataAction::Move {
            g.set_move_progress(0.0);
            g.set_move_step(tr!("正在准备…").into());
            g.set_move_phase(MovePhase::Moving);
        }
        std::thread::spawn(move || {
            let result: Result<Update> = (|| {
                let password = if password.is_empty() {
                    None
                } else {
                    Some(password.as_str())
                };
                match action {
                    DataAction::ChooseBackup => {
                        Ok(choose_file(false, "zip")?.map_or(Update::Canceled, Update::Path))
                    }
                    DataAction::ChooseFolder => Ok(choose_folder(tr!("选择数据的新位置"))?
                        .map_or(Update::Canceled, Update::Folder)),
                    DataAction::CreateBackup => {
                        let Some(path) = choose_file(true, "zip")? else {
                            return Ok(Update::Canceled);
                        };
                        crate::snapshot::run_heavy_task(|| {
                            let parent = {
                                let mut s = lock_storage(&storage)?;
                                s.backup().export(
                                    &path,
                                    BackupOptions {
                                        include_snapshots: images,
                                        password,
                                    },
                                )?;
                                stage_parent(&s)
                            };
                            // Read the backup back, as a restore would, before
                            // calling it done; a typo in the password shows now.
                            let info = Storage::prepare_restore(&path, password, &parent)
                                .context(tr!("备份已写出，但回读校验没有通过"))?
                                .info;
                            let bytes = fs::metadata(&path).map_or(0, |m| m.len());
                            Ok(Update::Done(trn!(
                                info.files.len(),
                                "备份已创建并通过校验 · {} 个文件 · {}，已导出到 {}",
                                info.files.len(),
                                crate::format_bytes(bytes),
                                path.display()
                            )))
                        })
                    }
                    DataAction::CheckBackup => crate::snapshot::run_heavy_task(|| {
                        let parent = stage_parent(&*lock_storage(&storage)?);
                        let prepared = Storage::prepare_restore(&path, password, &parent)?;
                        let created = chrono::Local
                            .timestamp_millis_opt(prepared.info.created_utc_ms)
                            .single()
                            .map_or_else(
                                || tr!("时间未知").to_owned(),
                                |t| t.format("%Y-%m-%d %H:%M").to_string(),
                            );
                        let info = trn!(
                            prepared.info.files.len(),
                            "校验通过 · 备份创建于 {} · {} 个文件 · {}。\n来源：{}",
                            created,
                            prepared.info.files.len(),
                            if prepared.info.includes_snapshots {
                                tr!("包含快照")
                            } else {
                                tr!("不含快照；相关槽将显示已省略")
                            },
                            path.display()
                        );
                        *stage.lock().map_err(|_| anyhow!(tr!("恢复锁不可用")))? = Some(prepared);
                        Ok(Update::Ready(info))
                    }),
                    DataAction::Restore => {
                        if !confirm {
                            bail!(tr!("请确认整体替换"));
                        }
                        let prepared = stage
                            .lock()
                            .map_err(|_| anyhow!(tr!("恢复锁不可用")))?
                            .take()
                            .context(tr!("请先重新校验备份"))?;
                        crate::snapshot::run_heavy_task(|| {
                            let directory =
                                lock_storage(&storage)?.control_directory().to_path_buf();
                            let _collector = pause_collector(&directory)?;
                            let replaced = lock_storage(&storage)?.backup().replace(prepared, true);
                            dataset_changed();
                            restored(replaced)
                        })
                    }
                    DataAction::ExportSnapshot => {
                        let id = slot.context(tr!("请先在快照面板选择一张可用图片"))?;
                        let Some(path) = choose_named(true, "webp", slot_name.as_deref())? else {
                            return Ok(Update::Canceled);
                        };
                        crate::snapshot::run_heavy_task(|| {
                            let bytes = lock_storage(&storage)?.snapshots().load_image(id)?.webp;
                            let mut file = fs::OpenOptions::new()
                                .create_new(true)
                                .write(true)
                                .open(&path)?;
                            file.write_all(&bytes)?;
                            file.sync_all()?;
                            Ok(Update::Done(tr!("快照已导出到 {}", path.display())))
                        })
                    }
                    DataAction::VerifyIntegrity => with_storage(&storage, |storage| {
                        storage.maintenance().verify_integrity()?;
                        Ok(Update::Checked(tr!(
                            "上次检查：{} · 通过",
                            chrono::Local::now().format("%H:%M")
                        )))
                    }),
                    DataAction::Move => {
                        let moved = (|| {
                            let target =
                                Storage::validate_data_destination(&move_target(&destination)?)?;
                            crate::snapshot::run_heavy_task(|| {
                                let control =
                                    lock_storage(&storage)?.control_directory().to_path_buf();
                                remember_work_directory(&control, &target);
                                let _collector = pause_collector(&control)?;
                                let mut shown = (-1.0_f32, Instant::now());
                                let mut guard = lock_storage(&storage)?;
                                let remaining = guard.relocate(
                                    &target,
                                    |path| crate::local_config::publish(&control, path),
                                    |step, done, total| {
                                        let (fraction, label) = move_progress(step, done, total);
                                        // A few updates a second are plenty for the bar.
                                        if fraction - shown.0 >= 0.01
                                            || shown.1.elapsed() >= Duration::from_millis(150)
                                        {
                                            shown = (fraction, Instant::now());
                                            let _ = sender.send(Update::Progress(fraction, label));
                                            updates_ready(&wake);
                                        }
                                    },
                                )?;
                                let location = guard.data_directory().display().to_string();
                                let suffix = if remaining == 0 {
                                    tr!("原位置的数据已清理，记录已恢复。").to_owned()
                                } else {
                                    trn!(
                                        remaining,
                                        "原位置有 {} 个文件未能删除，可以稍后手动检查。",
                                        remaining
                                    )
                                };
                                Ok((tr!("数据现在保存在：\n{}\n{}", location, suffix), location))
                            })
                        })();
                        Ok(match moved {
                            Ok((message, location)) => Update::Moved(message, location),
                            Err(error) => Update::MoveFailed(tr!(
                                "{}\n原来的数据没有改动，Timelens 会继续使用原位置。",
                                format!("{error:#}")
                            )),
                        })
                    }
                    DataAction::OpenRecoveryTool => {
                        unreachable!("handled before the worker starts")
                    }
                }
            })();
            let update = result.unwrap_or_else(|e| Update::Failed(e.to_string()));
            let _ = sender.send(update);
            updates_ready(&wake);
        });
    });
    let weak = w.as_weak();
    w.global::<DataState>().on_updates_ready(move || {
        let Some(w) = weak.upgrade() else {
            return;
        };
        let g = w.global::<DataState>();
        while let Ok(update) = receiver.try_recv() {
            if !matches!(update, Update::Progress(..)) {
                g.set_busy(false);
            }
            match update {
                Update::Progress(fraction, label) => {
                    g.set_move_progress(fraction);
                    g.set_move_step(label.into());
                }
                Update::Moved(message, location) => {
                    g.set_move_progress(1.0);
                    g.set_move_message(message.into());
                    g.set_move_phase(MovePhase::Moved);
                    g.set_destination("".into());
                    g.set_current_directory(location.into());
                }
                Update::MoveFailed(message) => {
                    g.set_move_message(message.into());
                    g.set_move_phase(MovePhase::Failed);
                }
                Update::Folder(path) => {
                    g.set_destination(path.to_string_lossy().into_owned().into());
                }
                Update::Path(path) => {
                    g.set_archive(path.to_string_lossy().into_owned().into());
                    g.set_restore_ready(false);
                    g.set_restore_info("".into());
                    // A chosen backup is checked straight away.
                    g.invoke_action(DataAction::CheckBackup);
                }
                Update::Checked(message) => {
                    g.set_integrity(message.into());
                    g.set_status(tr!("完整性与外键检查通过").into());
                }
                Update::Ready(info) => {
                    g.set_restore_info(info.into());
                    g.set_restore_ready(true);
                    g.set_replace_confirmed(false);
                }
                Update::Done(message) => {
                    // A restore replaces the dataset where it is; the location stays.
                    g.set_status(message.into());
                    g.set_restore_ready(false);
                    g.set_password("".into());
                    g.set_password_again("".into());
                    g.set_sensitive_confirmed(false);
                }
                Update::Failed(message) => {
                    g.set_status(tr!("操作失败：{}", message).into());
                    g.set_restore_ready(false);
                }
                Update::Canceled => {}
            }
        }
    });
}

/// What to say about a restore: one that is only waiting for a restart worked.
fn restored(replaced: timelens_storage::Result<()>) -> Result<Update> {
    match replaced {
        Ok(()) => Ok(Update::Done(tr!("数据集已恢复。").into())),
        Err(error @ StorageError::Refused(Refusal::RestoredRulesPending)) => {
            Ok(Update::Done(error.to_string()))
        }
        Err(error) => Err(error.into()),
    }
}

/// Wakes the UI thread to apply what a worker sent.
fn updates_ready(window: &slint::Weak<AppWindow>) {
    let _ = window.upgrade_in_event_loop(|w| w.global::<DataState>().invoke_updates_ready());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_restore_that_waits_for_a_restart_is_not_called_failed() {
        let refused = |refusal| Err(StorageError::Refused(refusal));
        assert!(matches!(
            restored(refused(Refusal::RestoredRulesPending)),
            Ok(Update::Done(_))
        ));
        assert!(restored(refused(Refusal::Quarantined)).is_err());
    }

    #[test]
    fn work_directories_are_noted_once_and_the_control_directory_never() {
        let control = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        remember_work_directory(control.path(), control.path());
        assert!(!control.path().join(WORK_DIRECTORIES_FILE).exists());
        remember_work_directory(control.path(), elsewhere.path());
        remember_work_directory(control.path(), elsewhere.path());
        let noted = fs::read_to_string(control.path().join(WORK_DIRECTORIES_FILE)).unwrap();
        assert_eq!(
            noted.lines().collect::<Vec<_>>(),
            [elsewhere.path().display().to_string()]
        );
    }

    #[test]
    fn unfinished_work_is_removed_wherever_it_was_noted_and_the_users_files_are_not() {
        let root = tempfile::tempdir().unwrap();
        let control = root.path().join("control");
        let data = root.path().join("data");
        let elsewhere = root.path().join("elsewhere");
        let copies = [&control, &data, root.path(), &elsewhere]
            .map(|directory: &Path| directory.join("timelens-restore-a1B2c3"));
        for copy in &copies {
            fs::create_dir_all(copy).unwrap();
            fs::write(copy.join("data-key.dpapi"), b"key").unwrap();
        }
        fs::write(elsewhere.join("notes.txt"), b"mine").unwrap();
        remember_work_directory(&control, &elsewhere);
        remove_unfinished_work(&control, &data).unwrap();
        assert!(copies.iter().all(|copy| !copy.exists()));
        assert!(elsewhere.join("notes.txt").exists());
        assert!(!control.join(WORK_DIRECTORIES_FILE).exists());
    }

    #[test]
    fn unfinished_work_stays_noted_until_every_piece_is_gone() {
        use std::os::windows::fs::OpenOptionsExt;
        let control = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let data = control.path().join("data");
        let stages = [
            control.path().join("timelens-restore-a1B2c3"),
            elsewhere.path().join("timelens-restore-d4E5f6"),
        ];
        let unrelated = elsewhere.path().join("timelens-notes");
        for directory in stages.iter().chain([&unrelated]) {
            fs::create_dir(directory).unwrap();
            fs::write(directory.join("data-key.dpapi"), b"x").unwrap();
        }
        remember_work_directory(control.path(), elsewhere.path());
        let list = control.path().join(WORK_DIRECTORIES_FILE);

        // Another program, such as a virus scanner, still has it open.
        let busy = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(stages[1].join("data-key.dpapi"))
            .unwrap();
        let error = remove_unfinished_work(control.path(), &data).unwrap_err();
        assert!(
            error.to_string().contains(&stages[1].display().to_string()),
            "{error}"
        );
        assert!(!stages[0].exists());
        assert!(list.exists());

        drop(busy);
        remove_unfinished_work(control.path(), &data).unwrap();
        assert!(!stages[1].exists() && !list.exists());
        assert!(unrelated.join("data-key.dpapi").exists());
        remove_unfinished_work(control.path(), &data).unwrap();
    }

    #[test]
    fn a_directory_on_a_disk_that_is_not_connected_stays_noted_and_is_no_failure() {
        let control = tempfile::tempdir().unwrap();
        let missing = (b'D'..=b'Z')
            .rev()
            .map(|letter| format!("{}:\\Timelens", char::from(letter)))
            .find(|path| !Path::new(&path[..3]).exists())
            .unwrap();
        remember_work_directory(control.path(), Path::new(&missing));
        assert_eq!(
            remove_unfinished_work(control.path(), control.path()).unwrap(),
            [PathBuf::from(&missing)]
        );
        assert_eq!(
            noted_work_directories(control.path()).unwrap(),
            format!("{missing}\n")
        );
    }

    #[test]
    fn a_folder_that_may_be_a_copy_is_told_of_and_stays_noted() {
        let root = tempfile::tempdir().unwrap();
        let control = root.path().join("control");
        let elsewhere = root.path().join("elsewhere");
        let clean = root.path().join("clean");
        // What an earlier version left can have a name like one the user chose.
        let copies = [root.path(), &elsewhere].map(|at| at.join("timelens-restore-backup"));
        for copy in &copies {
            fs::create_dir_all(copy).unwrap();
            fs::write(copy.join("data-key.dpapi"), b"key").unwrap();
        }
        fs::create_dir(&clean).unwrap();
        remember_work_directory(&control, &clean);
        remember_work_directory(&control, &elsewhere);
        let mut told = remove_unfinished_work(&control, &control).unwrap();
        told.sort();
        let mut expected = copies.to_vec();
        expected.sort();
        assert_eq!(told, expected);
        assert!(
            copies
                .iter()
                .all(|copy| copy.join("data-key.dpapi").exists())
        );
        assert_eq!(
            noted_work_directories(&control).unwrap(),
            format!("{}\n", elsewhere.display())
        );
        assert!(!control.join(NEXT_WORK_DIRECTORIES_FILE).exists());

        // Once the user has dealt with them there is nothing more to tell.
        for copy in &copies {
            fs::remove_dir_all(copy).unwrap();
        }
        assert_eq!(
            remove_unfinished_work(&control, &control).unwrap(),
            [""; 0].map(PathBuf::from)
        );
        assert!(!control.join(WORK_DIRECTORIES_FILE).exists());
    }

    #[test]
    fn a_copy_beside_the_data_that_cannot_be_removed_is_told_of_and_is_no_failure() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = tempfile::tempdir().unwrap();
        let control = root.path().join("control");
        let copy = root.path().join("timelens-restore-a1B2c3");
        fs::create_dir(&copy).unwrap();
        fs::write(copy.join("data-key.dpapi"), b"key").unwrap();
        let busy = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(copy.join("data-key.dpapi"))
            .unwrap();
        assert_eq!(
            remove_unfinished_work(&control, &control).unwrap(),
            [copy.as_path()]
        );
        drop(busy);
        assert!(
            remove_unfinished_work(&control, &control)
                .unwrap()
                .is_empty()
        );
        assert!(!copy.exists());
    }

    #[test]
    fn a_line_that_is_no_full_path_is_a_damaged_list_and_the_others_are_still_cleaned() {
        let root = tempfile::tempdir().unwrap();
        let control = root.path().join("control");
        let elsewhere = root.path().join("elsewhere");
        let copy = elsewhere.join("timelens-restore-a1B2c3");
        fs::create_dir_all(&copy).unwrap();
        fs::create_dir(&control).unwrap();
        fs::write(copy.join("data-key.dpapi"), b"key").unwrap();
        let list = control.join(WORK_DIRECTORIES_FILE);
        fs::write(&list, format!("lens\\Data\n{}\n", elsewhere.display())).unwrap();
        let error = remove_unfinished_work(&control, &control).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(
            error.to_string().contains(&list.display().to_string()),
            "{error}"
        );
        assert!(!copy.exists());
        assert_eq!(fs::read_to_string(&list).unwrap(), "lens\\Data\n");
    }

    #[test]
    fn a_list_that_cannot_be_replaced_or_removed_is_named_and_stays_whole() {
        use std::os::windows::fs::OpenOptionsExt;
        let control = tempfile::tempdir().unwrap();
        let clean = tempfile::tempdir().unwrap();
        let list = control.path().join(WORK_DIRECTORIES_FILE);
        let missing = (b'D'..=b'Z')
            .rev()
            .map(|letter| format!("{}:\\Timelens", char::from(letter)))
            .find(|path| !Path::new(&path[..3]).exists())
            .unwrap();
        for others in [String::new(), format!("{missing}\n")] {
            let text = format!("{}\n{others}", clean.path().display());
            fs::write(&list, &text).unwrap();
            // Another program reads it and lets nobody replace or remove it.
            let busy = fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(&list)
                .unwrap();
            let error = remove_unfinished_work(control.path(), control.path()).unwrap_err();
            assert!(
                error.to_string().contains(&list.display().to_string()),
                "{error}"
            );
            assert_eq!(fs::read_to_string(&list).unwrap(), text);
            drop(busy);
        }
    }

    #[test]
    fn a_failure_before_the_list_could_not_be_read_is_the_one_reported() {
        use std::os::windows::fs::OpenOptionsExt;
        let control = tempfile::tempdir().unwrap();
        let stage = control.path().join("timelens-restore-a1B2c3");
        fs::create_dir(&stage).unwrap();
        fs::write(stage.join("data-key.dpapi"), b"key").unwrap();
        fs::write(control.path().join(WORK_DIRECTORIES_FILE), b"\xff\n").unwrap();
        let _busy = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(stage.join("data-key.dpapi"))
            .unwrap();
        let error = remove_unfinished_work(control.path(), control.path()).unwrap_err();
        assert!(
            error.to_string().contains(&stage.display().to_string()),
            "{error}"
        );
    }

    #[test]
    fn a_list_that_cannot_be_read_loses_nothing() {
        let control = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let list = control.path().join(WORK_DIRECTORIES_FILE);
        fs::write(&list, b"\xff\xfe\n").unwrap();
        remember_work_directory(control.path(), elsewhere.path());
        let error = remove_unfinished_work(control.path(), control.path()).unwrap_err();
        assert!(
            error.to_string().contains(&list.display().to_string()),
            "{error}"
        );
        let kept = fs::read(&list).unwrap();
        assert!(kept.starts_with(b"\xff\xfe\n"));
        assert!(kept.len() > 3);
    }
}
