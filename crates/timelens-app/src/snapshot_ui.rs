//! The snapshot page: listing slots, previewing, deleting, capturing now,
//! the capture policy and per-application exclusion.

use std::{
    cell::{Cell, RefCell},
    path::Path,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use anyhow::{Context, Result};
use slint::{ComponentHandle, Image, Model, SharedString, Timer};
use timelens_storage::{SnapshotDisplay, SnapshotPolicy, SnapshotSlot, Storage};

use crate::i18n::{tr, trn};
use crate::state::{ActionStatus, SnapshotUiState, UiState};
use crate::{
    AppWindow, SnapshotRow, SnapshotState, StatsState, clock_label, format_bytes, grouped_count,
    moment_label, snapshot, snapshot_grid, snapshot_policy_label, snapshot_reason_label,
    snapshot_time_label, span_label,
    status_ui::show_status,
    storage_lock::{lock_storage, lock_storage_now, try_lock_storage},
    timeline_ui, tray, ui_model, unix_time_ms, window_chrome,
};

/// Wires the snapshot page's callbacks.
pub(crate) fn install(
    window: &AppWindow,
    storage: &Arc<Mutex<Storage>>,
    data_directory: &Path,
    ui_state: &Rc<RefCell<UiState>>,
    snapshot_state: &Rc<RefCell<SnapshotUiState>>,
    busy: &Arc<AtomicBool>,
    sender: &mpsc::Sender<ActionStatus>,
) {
    install_opened(window, storage, ui_state, snapshot_state);
    install_preview(window, storage, snapshot_state);
    install_delete_selected(window, storage, ui_state, snapshot_state, busy, sender);
    install_grid(window, storage, snapshot_state);
    install_delete_checked(window, storage, snapshot_state, busy, sender);
    install_capture(
        window,
        storage,
        data_directory,
        ui_state,
        snapshot_state,
        busy,
    );
    install_policy(window, storage, busy, sender);
    install_exclusion(window, storage, ui_state, snapshot_state);
}

/// Refreshes the list when the page opens.
fn install_opened(
    window: &AppWindow,
    storage: &Arc<Mutex<Storage>>,
    ui_state: &Rc<RefCell<UiState>>,
    snapshot_state: &Rc<RefCell<SnapshotUiState>>,
) {
    let snapshots = window.global::<SnapshotState>();
    let weak = window.as_weak();
    let storage = Arc::clone(storage);
    let ui_state = Rc::clone(ui_state);
    let snapshot_state = Rc::clone(snapshot_state);
    snapshots.on_opened(move || {
        if let Some(window) = weak.upgrade()
            && let Err(error) =
                refresh_snapshot_panel(&window, &storage, &ui_state, &snapshot_state)
        {
            show_status(&window, tr!("快照列表刷新失败：{}", error));
        }
    });
}

/// Selecting a slot: its preview, decoded off the UI thread, or why it is missing.
fn install_preview(
    window: &AppWindow,
    storage: &Arc<Mutex<Storage>>,
    snapshot_state: &Rc<RefCell<SnapshotUiState>>,
) {
    let snapshots = window.global::<SnapshotState>();
    let storage = Arc::clone(storage);
    let snapshot_state = Rc::clone(snapshot_state);
    let weak_preview = window.as_weak();
    snapshots.on_row_selected(move |index| {
        let weak = weak_preview.clone();
        if index < 0 {
            return;
        }
        let slot = snapshot_state.borrow().slots.get(index as usize).cloned();
        let Some(slot) = slot else {
            return;
        };
        snapshot_state.borrow_mut().selected_slot_id = Some(slot.id);
        let Some(window) = weak.upgrade() else {
            return;
        };
        let snapshots = window.global::<SnapshotState>();
        snapshots.set_selected_index(index);
        snapshot_grid::show_neighbours(&window, &snapshot_state.borrow(), index);
        snapshots.set_deletable(slot.success);
        snapshots.set_selected_time(
            snapshot_time_label(slot.captured_at_utc_ms.unwrap_or(slot.slot_started_utc_ms)).into(),
        );
        let sequence = PREVIEW_SEQUENCE.fetch_add(1, Ordering::AcqRel) + 1;
        if !slot.success {
            let reason = slot
                .missing_reason
                .map_or(tr!("原因未知"), snapshot_reason_label);
            let span = snapshot_state.borrow().spans.get(index as usize).copied();
            snapshots.set_preview(Image::default());
            snapshots.set_detail(
                match span {
                    Some((first, last, count)) if count > 1 => tr!(
                        "{} 期间的 {} 个时段没有拍摄：{}",
                        span_label(first, last),
                        count,
                        reason
                    ),
                    _ => tr!("这个时段没有拍摄：{}", reason),
                }
                .into(),
            );
            return;
        }
        snapshots.set_detail(tr!("正在打开…").into());
        // The image is read and decoded off the UI thread; a later
        // selection makes this one moot.
        let storage = Arc::clone(&storage);
        thread::spawn(move || {
            let pixels = lock_storage(&storage)
                .and_then(|storage| Ok(storage.snapshots().load_image(slot.id)?))
                .and_then(|image| {
                    snapshot::decode_preview_pixels(image.webp, slot.pixel_width, slot.pixel_height)
                })
                .map_err(|error| error.to_string());
            let detail = format!(
                "{} × {} · {}",
                slot.pixel_width,
                slot.pixel_height,
                format_bytes(slot.plaintext_bytes)
            );
            let _ = weak.upgrade_in_event_loop(move |window| {
                if PREVIEW_SEQUENCE.load(Ordering::Acquire) != sequence {
                    return;
                }
                let snapshots = window.global::<SnapshotState>();
                match pixels {
                    Ok(pixels) => {
                        snapshots.set_preview(Image::from_rgba8(pixels));
                        snapshots.set_detail(detail.into());
                    }
                    Err(error) => {
                        snapshots.set_preview(Image::default());
                        snapshots.set_detail(tr!("预览失败：{}", error).into());
                    }
                }
            });
        });
    });
}

thread_local! {
    /// The UI-thread state a finished single deletion updates.
    static DELETE_SELECTED: RefCell<Option<DeleteContext>> = const { RefCell::new(None) };
}

struct DeleteContext {
    storage: Arc<Mutex<Storage>>,
    ui_state: Rc<RefCell<UiState>>,
    snapshot_state: Rc<RefCell<SnapshotUiState>>,
    busy: Arc<AtomicBool>,
}

/// Deleting the selected snapshot off the UI thread, then selecting its
/// neighbour. Rewriting the day's container can take a while, so it waits for
/// other long tasks like the batch deletion does instead of freezing the window.
fn install_delete_selected(
    window: &AppWindow,
    storage: &Arc<Mutex<Storage>>,
    ui_state: &Rc<RefCell<UiState>>,
    snapshot_state: &Rc<RefCell<SnapshotUiState>>,
    busy: &Arc<AtomicBool>,
    sender: &mpsc::Sender<ActionStatus>,
) {
    let snapshots = window.global::<SnapshotState>();
    DELETE_SELECTED.with(|context| {
        *context.borrow_mut() = Some(DeleteContext {
            storage: Arc::clone(storage),
            ui_state: Rc::clone(ui_state),
            snapshot_state: Rc::clone(snapshot_state),
            busy: Arc::clone(busy),
        });
    });
    let weak = window.as_weak();
    let storage = Arc::clone(storage);
    let snapshot_state = Rc::clone(snapshot_state);
    let busy = Arc::clone(busy);
    let sender = sender.clone();
    snapshots.on_delete_selected(move || {
        let Some(slot_id) = snapshot_state.borrow().selected_slot_id else {
            return;
        };
        if busy.swap(true, Ordering::AcqRel) {
            let _ = sender.send(ActionStatus {
                message: tr!("正在处理数据，请稍后再试").to_owned(),
                refresh: false,
            });
            return;
        }
        let storage = Arc::clone(&storage);
        let weak = weak.clone();
        thread::spawn(move || {
            let result = snapshot::run_heavy_task(|| {
                match lock_storage(&storage)?.snapshots().delete(slot_id) {
                    // The slot is deleted; only scrubbing its old data waits for retention.
                    Err(timelens_storage::StorageError::SnapshotCleanupPending(error)) => {
                        Ok((true, Some(error.to_string())))
                    }
                    result => Ok((result?, None)),
                }
            })
            .map_err(|error| error.to_string());
            let _ = weak.upgrade_in_event_loop(move |window| {
                DELETE_SELECTED.with(|context| {
                    if let Some(context) = &*context.borrow() {
                        context.busy.store(false, Ordering::Release);
                        finish_delete_selected(&window, context, slot_id, result);
                    }
                });
            });
        });
    });
}

/// After a single deletion: say how it went and select the neighbour.
fn finish_delete_selected(
    window: &AppWindow,
    context: &DeleteContext,
    slot_id: i64,
    result: std::result::Result<(bool, Option<String>), String>,
) {
    let DeleteContext {
        storage,
        ui_state,
        snapshot_state,
        ..
    } = context;
    match result {
        Ok((true, postponed)) => {
            // Another snapshot chosen while the deletion ran stays chosen.
            let still_selected = snapshot_state.borrow().selected_slot_id == Some(slot_id);
            let next = if !still_selected {
                snapshot_state.borrow().selected_slot_id
            } else {
                let state = snapshot_state.borrow();
                let from = state.slots.iter().position(|slot| slot.id == slot_id);
                from.and_then(|from| {
                    let from = from as i32;
                    snapshot_grid::neighbour(&state, from, 1)
                        .or_else(|| snapshot_grid::neighbour(&state, from, -1))
                })
                .map(|index| state.slots[index].id)
            };
            snapshot_state.borrow_mut().selected_slot_id = next;
            // The old image stays until the neighbour's decodes, so an
            // open viewer moves on instead of closing.
            if still_selected && next.is_none() {
                clear_snapshot_preview(window);
            }
            show_status(
                window,
                match postponed {
                    Some(error) => tr!("已删除所选快照；旧加密数据稍后清理：{}", error),
                    None => tr!("已删除所选快照").to_owned(),
                },
            );
            if let Err(error) = refresh_snapshot_panel(window, storage, ui_state, snapshot_state) {
                show_status(window, tr!("列表刷新失败：{}", error));
            }
            let index = window.global::<SnapshotState>().get_selected_index();
            if still_selected && index >= 0 {
                window.global::<SnapshotState>().invoke_row_selected(index);
            }
        }
        Ok((false, _)) => show_status(window, tr!("所选记录没有可删除的图片")),
        Err(error) => show_status(window, tr!("快照删除失败：{}", error)),
    }
}

/// The grid itself: stepping through the viewer, thumbnails as rows come into view, and ticking images to delete.
fn install_grid(
    window: &AppWindow,
    storage: &Arc<Mutex<Storage>>,
    snapshot_state: &Rc<RefCell<SnapshotUiState>>,
) {
    let snapshots = window.global::<SnapshotState>();
    {
        // The viewer's previous and next: the nearest snapshot with an image.
        let weak = window.as_weak();
        let snapshot_state = Rc::clone(snapshot_state);
        snapshots.on_step(move |from, step| {
            let next = snapshot_grid::neighbour(&snapshot_state.borrow(), from, step);
            match (next, weak.upgrade()) {
                (Some(index), Some(window)) => {
                    window
                        .global::<SnapshotState>()
                        .invoke_row_selected(index as i32);
                    true
                }
                _ => false,
            }
        });
    }
    {
        let weak = window.as_weak();
        let storage = Arc::clone(storage);
        let snapshot_state = Rc::clone(snapshot_state);
        snapshots.on_visible(move |first, last| {
            let mut state = snapshot_state.borrow_mut();
            state.visible = Some((first.max(0) as usize, last.max(0) as usize));
            if let Some(window) = weak.upgrade() {
                snapshot_grid::load_thumbnails(&window, &storage, &state);
            }
        });
    }
    {
        let weak = window.as_weak();
        let snapshot_state = Rc::clone(snapshot_state);
        snapshots.on_check(move |index, span| {
            let mut state = snapshot_state.borrow_mut();
            if index >= 0 {
                snapshot_grid::tick(&mut state, index as usize, span);
            }
            if let Some(window) = weak.upgrade() {
                snapshot_grid::show_ticks(&window, &state);
            }
        });
    }
    {
        let weak = window.as_weak();
        let snapshot_state = Rc::clone(snapshot_state);
        snapshots.on_check_all(move |all| {
            let mut state = snapshot_state.borrow_mut();
            snapshot_grid::tick_all(&mut state, all);
            if let Some(window) = weak.upgrade() {
                snapshot_grid::show_ticks(&window, &state);
            }
        });
    }
}

/// Deleting the ticked snapshots off the UI thread.
fn install_delete_checked(
    window: &AppWindow,
    storage: &Arc<Mutex<Storage>>,
    snapshot_state: &Rc<RefCell<SnapshotUiState>>,
    busy: &Arc<AtomicBool>,
    sender: &mpsc::Sender<ActionStatus>,
) {
    let snapshots = window.global::<SnapshotState>();
    let weak = window.as_weak();
    let storage = Arc::clone(storage);
    let snapshot_state = Rc::clone(snapshot_state);
    let busy = Arc::clone(busy);
    let sender = sender.clone();
    snapshots.on_delete_checked(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let snapshots = window.global::<SnapshotState>();
        let mut state = snapshot_state.borrow_mut();
        let ids = state.checked.iter().copied().collect::<Vec<_>>();
        if ids.is_empty() || busy.swap(true, Ordering::AcqRel) {
            return;
        }
        if state
            .selected_slot_id
            .is_some_and(|id| state.checked.contains(&id))
        {
            state.selected_slot_id = None;
            snapshots.set_selected_index(-1);
            snapshots.set_deletable(false);
            clear_snapshot_preview(&window);
            snapshots.set_detail(tr!("从左侧选择一张快照预览").into());
        }
        snapshot_grid::tick_all(&mut state, false);
        snapshot_grid::show_ticks(&window, &state);
        snapshots.set_selecting(false);
        let storage = Arc::clone(&storage);
        let busy = Arc::clone(&busy);
        let sender = sender.clone();
        thread::spawn(move || {
            let result = snapshot::run_heavy_task(|| {
                Ok(lock_storage(&storage)?.snapshots().delete_many(&ids)?)
            });
            busy.store(false, Ordering::Release);
            let message = match result {
                Ok(deletion) => {
                    let mut message = trn!(
                        deletion.deleted,
                        "已删除 {} 张快照，释放 {}",
                        deletion.deleted,
                        format_bytes(deletion.released_bytes)
                    );
                    if let Some(error) = deletion.cleanup_pending {
                        message.push_str(&tr!("；旧加密数据稍后清理：{}", error));
                    }
                    message
                }
                Err(error) => tr!("批量删除失败：{}", error),
            };
            let _ = sender.send(ActionStatus {
                message,
                refresh: true,
            });
        });
    });
}

/// Capturing now, out of its own way, and showing what was taken.
fn install_capture(
    window: &AppWindow,
    storage: &Arc<Mutex<Storage>>,
    data_directory: &Path,
    ui_state: &Rc<RefCell<UiState>>,
    snapshot_state: &Rc<RefCell<SnapshotUiState>>,
    busy: &Arc<AtomicBool>,
) {
    let snapshots = window.global::<SnapshotState>();
    let weak = window.as_weak();
    let capture_storage = Arc::clone(storage);
    let data_directory = data_directory.to_path_buf();
    let busy = Arc::clone(busy);
    let restore = Rc::new(Cell::new(false));
    let restore_after = Rc::clone(&restore);
    snapshots.on_capture_now(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if busy.swap(true, Ordering::AcqRel) {
            return;
        }
        // Timelens would otherwise photograph itself: step aside, let the
        // minimize animation finish, then capture.
        let shown = window.window().is_visible() && !window.window().is_minimized();
        restore.set(shown);
        if shown {
            window.window().set_minimized(true);
        }
        let storage = Arc::clone(&capture_storage);
        let data_directory = data_directory.clone();
        let busy = Arc::clone(&busy);
        let weak = window.as_weak();
        Timer::single_shot(
            Duration::from_millis(if shown { 450 } else { 0 }),
            move || {
                thread::spawn(move || {
                    let result = snapshot::capture_now(&storage, &data_directory);
                    busy.store(false, Ordering::Release);
                    let (message, slot) = match result {
                        Ok(summary) => (capture_message(&summary), summary.slot_utc_ms),
                        Err(error) => (tr!("拍摄失败：{}", error), 0),
                    };
                    let _ = weak.upgrade_in_event_loop(move |window| {
                        window
                            .global::<SnapshotState>()
                            .invoke_captured(message.into(), slot.to_string().into());
                    });
                });
            },
        );
    });
    let weak = window.as_weak();
    let storage = Arc::clone(storage);
    let ui_state = Rc::clone(ui_state);
    let snapshot_state = Rc::clone(snapshot_state);
    snapshots.on_captured(move |message, slot| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if restore_after.take() {
            let _ = window_chrome::show_and_activate(&window);
        } else if !window.window().is_visible() {
            // Taken from the tray: the hidden window cannot show the result.
            tray::show_message(
                tr!("Timelens 快照"),
                message.to_string(),
                slot.as_str() != "0",
            );
        }
        show_status(&window, message);
        let Ok(slot) = slot.parse::<i64>() else {
            return;
        };
        if slot > 0 {
            // Show the new snapshot, in today's list if the range is elsewhere.
            let outside = {
                let state = ui_state.borrow();
                slot < state.range_started_utc_ms || slot >= timeline_ui::chosen_end(&state)
            };
            if outside {
                let mut next = timeline_ui::today_state();
                next.selected_identity = ui_state.borrow().selected_identity.clone();
                *ui_state.borrow_mut() = next;
                timeline_ui::refresh(&window, &storage, &ui_state);
            }
            snapshot_state.borrow_mut().pending_select = Some(slot);
        }
        if let Err(error) = refresh_snapshot_panel(&window, &storage, &ui_state, &snapshot_state) {
            show_status(&window, tr!("快照列表刷新失败：{}", error));
        }
    });
}

/// Excluding or allowing the selected application in snapshots.
fn install_exclusion(
    window: &AppWindow,
    storage: &Arc<Mutex<Storage>>,
    ui_state: &Rc<RefCell<UiState>>,
    snapshot_state: &Rc<RefCell<SnapshotUiState>>,
) {
    let snapshots = window.global::<SnapshotState>();
    let weak = window.as_weak();
    let storage = Arc::clone(storage);
    let ui_state = Rc::clone(ui_state);
    let snapshot_state = Rc::clone(snapshot_state);
    snapshots.on_toggle_exclusion(move || {
        let identity = ui_state.borrow().selected_identity.clone();
        let result = (|| -> Result<String> {
            let identity = identity.context(tr!("请先在主界面选择一个应用"))?;
            let storage = lock_storage_now(&storage)?;
            let excluded = storage
                .snapshots()
                .exclusions()?
                .iter()
                .any(|candidate| candidate == &identity);
            storage
                .snapshots()
                .set_excluded(&identity, !excluded, unix_time_ms())?;
            Ok(if excluded {
                tr!("已从快照排除名单恢复所选应用").to_owned()
            } else {
                tr!("已将所选应用加入独立快照排除名单").to_owned()
            })
        })();
        if let Some(window) = weak.upgrade() {
            show_status(
                &window,
                result
                    .as_ref()
                    .map_or_else(|error| tr!("排除设置失败：{}", error), Clone::clone),
            );
            if result.is_ok()
                && let Err(error) =
                    refresh_snapshot_panel(&window, &storage, &ui_state, &snapshot_state)
            {
                show_status(&window, tr!("快照设置刷新失败：{}", error));
            }
        }
    });
}

/// The capture policy: on or off, interval, which displays and how long
/// images are kept.
fn install_policy(
    window: &AppWindow,
    storage: &Arc<Mutex<Storage>>,
    busy: &Arc<AtomicBool>,
    sender: &mpsc::Sender<ActionStatus>,
) {
    let snapshots = window.global::<SnapshotState>();
    let change = |update: fn(&mut SnapshotPolicy, i32)| {
        let storage = Arc::clone(storage);
        let busy = Arc::clone(busy);
        let sender = sender.clone();
        move |value: i32| update_snapshot_policy(&storage, &busy, &sender, update, value)
    };
    let toggle_enabled = change(|policy, _| policy.enabled = !policy.enabled);
    snapshots.on_toggle_enabled(move || toggle_enabled(0));
    snapshots.on_interval_selected(change(|policy, minutes| {
        policy.interval_minutes = minutes as u32;
    }));
    let toggle_target = change(|policy, _| {
        policy.capture_all_displays = !policy.capture_all_displays;
    });
    snapshots.on_toggle_target(move || toggle_target(0));
    snapshots.on_retention_selected(change(|policy, days| {
        policy.retention_days = (days > 0).then_some(days as u32);
    }));
}

/// Saves a policy change off the UI thread. Shortening how long images are kept
/// deletes the older days' containers, which can take a while, so it waits for
/// other long tasks there and reports through the action status.
fn update_snapshot_policy(
    storage: &Arc<Mutex<Storage>>,
    busy: &Arc<AtomicBool>,
    sender: &mpsc::Sender<ActionStatus>,
    update: fn(&mut SnapshotPolicy, i32),
    value: i32,
) {
    if busy.swap(true, Ordering::AcqRel) {
        // The controls show the saved policy, which has not changed.
        let _ = sender.send(ActionStatus {
            message: tr!("正在处理数据，请稍后再试").to_owned(),
            refresh: false,
        });
        return;
    }
    let storage = Arc::clone(storage);
    let busy = Arc::clone(busy);
    let sender = sender.clone();
    thread::spawn(move || {
        let result = snapshot::run_heavy_task(|| -> Result<()> {
            let storage = lock_storage(&storage)?;
            let mut policy = storage.snapshots().policy()?;
            update(&mut policy, value);
            storage.snapshots().set_policy(policy, unix_time_ms())?;
            snapshot::wake_scheduler();
            storage.maintenance().apply_retention(unix_time_ms())?;
            Ok(())
        });
        busy.store(false, Ordering::Release);
        let _ = sender.send(ActionStatus {
            message: match result {
                Ok(()) => tr!("快照策略已更新；固定周期从现在重新开始").to_owned(),
                Err(error) => tr!("快照策略失败：{}", error),
            },
            refresh: true,
        });
    });
}

pub(crate) fn refresh_snapshot_panel(
    window: &AppWindow,
    storage: &Arc<Mutex<Storage>>,
    ui_state: &Rc<RefCell<UiState>>,
    snapshot_state: &Rc<RefCell<SnapshotUiState>>,
) -> Result<bool> {
    let snapshots = window.global::<SnapshotState>();
    let (range_started, range_ended, selected_identity) = {
        let state = ui_state.borrow();
        (
            state.range_started_utc_ms,
            state.range_ended_utc_ms,
            state.selected_identity.clone(),
        )
    };
    let (policy, exclusions, listed, (saved, unsaved)) = {
        let Some(storage) = try_lock_storage(storage)? else {
            return Ok(false);
        };
        (
            storage.snapshots().policy()?,
            storage.snapshots().exclusions()?,
            storage
                .snapshots()
                .list_slots(range_started, range_ended, SNAPSHOTS_LISTED)?,
            storage
                .snapshots()
                .count_slots(range_started, range_ended)?,
        )
    };
    let truncated = listed.len() >= SNAPSHOTS_LISTED;
    // Omissions repeat every interval while locked or asleep; a run of the
    // same reason on the same display is one tile. With several displays the
    // rows interleave by time, so each display keeps its own open run.
    let mut slots = Vec::<SnapshotSlot>::new();
    let mut spans = Vec::<(i64, i64, usize)>::new();
    let mut runs = std::collections::HashMap::<String, usize>::new();
    for slot in listed {
        let key = slot.display.key.clone();
        if !slot.success
            && let Some(&index) = runs.get(&key)
            && slots[index].missing_reason == slot.missing_reason
        {
            spans[index].0 = slot.slot_started_utc_ms;
            spans[index].2 += 1;
            continue;
        }
        if slot.success {
            runs.remove(&key);
        } else {
            runs.insert(key, slots.len());
        }
        spans.push((slot.slot_started_utc_ms, slot.slot_started_utc_ms, 1));
        slots.push(slot);
    }
    // A display that only has omissions still gets a number; an omission for
    // the whole session belongs to none.
    let session = SnapshotDisplay::session().key;
    let displays = slots
        .iter()
        .filter(|slot| slot.display.key != session)
        .map(|slot| slot.display.key.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    let display_numbers = displays
        .iter()
        .enumerate()
        .map(|(index, key)| (key.to_string(), index + 1))
        .collect::<std::collections::HashMap<_, _>>();
    let several_displays = display_numbers.len() > 1;
    {
        // A different range ends selecting; its ticks would no longer show.
        let mut state = snapshot_state.borrow_mut();
        if state
            .range
            .is_some_and(|range| range != (range_started, range_ended))
        {
            state.checked.clear();
            state.anchor = None;
            snapshots.set_selecting(false);
        }
        state.range = Some((range_started, range_ended));
    }
    snapshot_state
        .borrow_mut()
        .checked
        .retain(|id| slots.iter().any(|slot| slot.id == *id && slot.success));
    // Thumbnails already decoded stay; the grid asks for the rest it shows.
    let thumbs = snapshots
        .get_snapshots()
        .iter()
        .filter(|row| row.thumb.size().width > 0)
        .map(|row| (row.identity, row.thumb))
        .collect::<std::collections::HashMap<_, _>>();
    // Missing slots stay listed with their reason, so an empty-looking range
    // still explains why nothing was saved.
    let rows = slots
        .iter()
        .zip(&spans)
        .map(|(slot, &(first, last, count))| SnapshotRow {
            identity: slot.id.to_string().into(),
            success: slot.success,
            thumb: thumbs
                .get(slot.id.to_string().as_str())
                .cloned()
                .unwrap_or_default(),
            checked: snapshot_state.borrow().checked.contains(&slot.id),
            time: if count > 1 {
                format!("{}–{}", moment_label(first), clock_label(last))
            } else {
                snapshot_time_label(slot.slot_started_utc_ms)
            }
            .into(),
            note: if slot.success {
                SharedString::new()
            } else {
                let reason = slot
                    .missing_reason
                    .map_or(tr!("原因未知"), snapshot_reason_label);
                if count > 1 {
                    tr!("{} · {} 次", reason, count).into()
                } else {
                    reason.into()
                }
            },
            badge: display_numbers
                .get(&slot.display.key)
                .filter(|_| several_displays)
                .map_or_else(SharedString::new, |number| tr!("屏 {}", number).into()),
            display: slot
                .display
                .key
                .trim_start_matches(r"\\.\")
                .to_owned()
                .into(),
            result: if slot.success {
                tr!("已保存 · {}", format_bytes(slot.plaintext_bytes)).into()
            } else {
                tr!(
                    "缺失 · {}",
                    slot.missing_reason
                        .map(snapshot_reason_label)
                        .unwrap_or(tr!("未知原因"))
                )
                .into()
            },
        })
        .collect::<Vec<_>>();
    // A slot just captured is selected once it is listed, preferring a display
    // that was saved over one omitted at the same time.
    let pending = snapshot_state.borrow_mut().pending_select.take();
    if let Some(slot_ms) = pending {
        let captured = slots
            .iter()
            .filter(|slot| slot.slot_started_utc_ms == slot_ms);
        match captured
            .clone()
            .find(|slot| slot.success)
            .or_else(|| captured.clone().next())
        {
            Some(slot) => snapshot_state.borrow_mut().selected_slot_id = Some(slot.id),
            None => snapshot_state.borrow_mut().pending_select = Some(slot_ms),
        }
    }
    let selected_index = snapshot_state
        .borrow()
        .selected_slot_id
        .and_then(|id| slots.iter().position(|slot| slot.id == id))
        .map_or(-1, |index| index as i32);
    let newly_selected = pending.is_some() && selected_index >= 0;
    {
        let mut state = snapshot_state.borrow_mut();
        state.slots = slots;
        state.spans = spans;
        if selected_index < 0 {
            state.selected_slot_id = None;
        }
    }
    snapshots.set_summary(
        if saved == 0 && unsaved == 0 {
            tr!("这段时间没有快照").to_owned()
        } else {
            let mut summary = trn!(saved, "{} 张快照", grouped_count(saved));
            if unsaved > 0 {
                summary.push_str(&trn!(
                    unsaved,
                    " · {} 个时段没有拍摄",
                    grouped_count(unsaved)
                ));
            }
            if truncated {
                summary.push_str(&tr!(" · 显示最近 {} 条", SNAPSHOTS_LISTED));
            }
            summary
        }
        .into(),
    );
    snapshots.set_truncated(truncated);
    snapshots.set_snapshots(ui_model::sync(snapshots.get_snapshots(), rows, |a, b| {
        a.identity == b.identity
    }));
    if snapshot_state.borrow().slots.is_empty() {
        snapshots.set_selecting(false);
    }
    snapshots.set_checked_count(snapshot_state.borrow().checked.len() as i32);
    snapshot_grid::load_thumbnails(window, storage, &snapshot_state.borrow());
    snapshots.set_selected_index(selected_index);
    snapshot_grid::show_neighbours(window, &snapshot_state.borrow(), selected_index);
    if selected_index < 0 {
        clear_snapshot_preview(window);
        snapshots.set_detail(tr!("从左侧选择一张快照预览").into());
    } else if newly_selected {
        snapshots.invoke_row_selected(selected_index);
    }
    snapshots.set_policy_label(snapshot_policy_label(policy).into());
    snapshots.set_enabled(policy.enabled);
    snapshots.set_interval_minutes(policy.interval_minutes as i32);
    snapshots.set_retention_days(policy.retention_days.unwrap_or(0) as i32);
    snapshots.set_capacity(format_bytes(policy.max_bytes).into());
    snapshots.set_all_displays(policy.capture_all_displays);
    snapshots.set_deletable(
        selected_index >= 0
            && snapshot_state
                .borrow()
                .slots
                .get(selected_index as usize)
                .is_some_and(|slot| slot.success),
    );
    let exclusion_label = match selected_identity {
        Some(identity) if exclusions.iter().any(|candidate| candidate == &identity) => {
            tr!(
                "{} · 当前已排除",
                window.global::<StatsState>().get_selected_name()
            )
        }
        Some(_) => tr!(
            "{} · 当前允许",
            window.global::<StatsState>().get_selected_name()
        ),
        None => tr!("先在主界面选择应用").to_owned(),
    };
    snapshots.set_exclusion_label(exclusion_label.into());
    Ok(true)
}

/// Slots listed at most; the list says when a range holds more.
const SNAPSHOTS_LISTED: usize = 500;

/// Bumped on every snapshot selection, so a slower preview never replaces a
/// newer one.
static PREVIEW_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Clears the preview and voids any decode still under way, so a deleted or
/// no longer listed image cannot come back when it finishes.
pub(crate) fn clear_snapshot_preview(window: &AppWindow) {
    PREVIEW_SEQUENCE.fetch_add(1, Ordering::AcqRel);
    window
        .global::<SnapshotState>()
        .set_preview(Image::default());
}

/// What a capture did, in words.
pub(crate) fn capture_message(summary: &snapshot::CaptureSummary) -> String {
    let when = clock_label(summary.slot_utc_ms);
    let reason = summary
        .reason
        .map_or(tr!("原因未知"), snapshot_reason_label);
    match (summary.stored, summary.missing) {
        (0, _) => tr!("没有拍摄：{}", reason),
        (1, 0) => tr!("已拍摄 {} 的快照", when),
        (stored, 0) => tr!("已拍摄 {} 的快照，共 {} 张", when, stored),
        (stored, missing) => {
            trn!(
                missing,
                "已拍摄 {} 的快照 {} 张；{} 块屏幕没有拍摄：{}",
                when,
                stored,
                missing,
                reason
            )
        }
    }
}
