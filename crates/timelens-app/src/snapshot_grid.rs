//! The snapshot grid: thumbnails for the snapshots in view, and ticking
//! snapshots to delete several at once.
use std::{
    collections::BTreeSet,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    thread,
};

use slint::{ComponentHandle, Image, Model};
use timelens_storage::Storage;

use crate::{AppWindow, SnapshotState, SnapshotUiState, snapshot, storage_lock::lock_storage};

/// Bumped whenever the view moves, so decoding for snapshots no longer in view stops.
static THUMBNAIL_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Until the grid reports what it shows, assume its first screenful.
const FIRST_SCREEN: (usize, usize) = (0, 23);

/// Decodes thumbnails for the visible snapshots off the UI thread and drops
/// those more than a screen away, so memory follows the view, not the list.
pub(crate) fn load_thumbnails(
    window: &AppWindow,
    storage: &Arc<Mutex<Storage>>,
    state: &SnapshotUiState,
) {
    let (first, last) = state
        .visible
        // A list that got shorter leaves nothing to show there.
        .filter(|(first, _)| *first < state.slots.len())
        .unwrap_or(FIRST_SCREEN);
    let screen = last.saturating_sub(first) + 1;
    let kept = first.saturating_sub(screen)..=last.saturating_add(screen);
    let rows = window.global::<SnapshotState>().get_snapshots();
    let mut wanted = Vec::new();
    for (index, slot) in state.slots.iter().enumerate() {
        let Some(mut row) = rows.row_data(index) else {
            break;
        };
        let shown = row.thumb.size().width > 0;
        if shown && !kept.contains(&index) {
            row.thumb = Image::default();
            rows.set_row_data(index, row);
        } else if !shown && slot.success && (first..=last).contains(&index) {
            wanted.push(slot.id);
        }
    }
    let generation = THUMBNAIL_GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
    if wanted.is_empty() {
        return;
    }
    let storage = Arc::clone(storage);
    let window = window.as_weak();
    thread::spawn(move || {
        let current = || THUMBNAIL_GENERATION.load(Ordering::Acquire) == generation;
        for slot_id in wanted {
            // A newer view took over.
            if !current() {
                return;
            }
            // Small and one at a time, so a capture or a cleanup need not wait
            // for a screenful of these, nor these for a backup to finish.
            let image = lock_storage(&storage).and_then(|storage| {
                // The view may have moved on while a long task held the storage.
                current()
                    .then(|| storage.snapshots().load_image(slot_id))
                    .transpose()
                    .map_err(Into::into)
            });
            let pixels = match image {
                Ok(None) => return,
                Ok(Some(image)) => snapshot::decode_thumbnail(&image.webp),
                Err(error) => Err(error),
            };
            // Without them the tile keeps its placeholder; opening it reports
            // the error.
            let Ok(pixels) = pixels else {
                continue;
            };
            let identity = slot_id.to_string();
            let _ = window.upgrade_in_event_loop(move |window| {
                let rows = window.global::<SnapshotState>().get_snapshots();
                if let Some((index, mut row)) = rows
                    .iter()
                    .enumerate()
                    .find(|(_, row)| row.identity == identity)
                {
                    row.thumb = Image::from_rgb8(pixels);
                    rows.set_row_data(index, row);
                }
            });
        }
    });
}

/// Ticks or unticks one snapshot. With `span`, ticks every image between the
/// snapshot ticked last and this one instead.
pub(crate) fn tick(state: &mut SnapshotUiState, index: usize, span: bool) {
    let Some(slot) = state.slots.get(index).filter(|slot| slot.success) else {
        return;
    };
    let id = slot.id;
    let anchor = state
        .anchor
        .filter(|_| span)
        .and_then(|anchor| state.slots.iter().position(|slot| slot.id == anchor));
    match anchor {
        Some(anchor) => state.checked.extend(
            state.slots[anchor.min(index)..=anchor.max(index)]
                .iter()
                .filter(|slot| slot.success)
                .map(|slot| slot.id),
        ),
        None => {
            if !state.checked.remove(&id) {
                state.checked.insert(id);
            }
        }
    }
    state.anchor = Some(id);
}

pub(crate) fn tick_all(state: &mut SnapshotUiState, all: bool) {
    state.checked = if all {
        state
            .slots
            .iter()
            .filter(|slot| slot.success)
            .map(|slot| slot.id)
            .collect()
    } else {
        BTreeSet::new()
    };
    state.anchor = None;
}

/// The nearest snapshot with an image before (`step` < 0) or after `from`, so
/// the viewer steps over slots that have none. `from` may be -1 when nothing
/// is selected.
pub(crate) fn neighbour(state: &SnapshotUiState, from: i32, step: i32) -> Option<usize> {
    let mut index = i64::from(from);
    loop {
        index += i64::from(step.signum());
        let slot = state.slots.get(usize::try_from(index).ok()?)?;
        if step == 0 || slot.success {
            return (step != 0).then_some(index as usize);
        }
    }
}

/// Whether the viewer can step to an image on either side of `index`.
pub(crate) fn show_neighbours(window: &AppWindow, state: &SnapshotUiState, index: i32) {
    let snapshots = window.global::<SnapshotState>();
    snapshots.set_can_previous(index >= 0 && neighbour(state, index, -1).is_some());
    snapshots.set_can_next(index >= 0 && neighbour(state, index, 1).is_some());
    snapshots.set_position(position(state, index).into());
}

/// Where the snapshot at `index` falls among those with images, as the viewer
/// counts them: "3 / 40".
fn position(state: &SnapshotUiState, index: i32) -> String {
    let Some(index) = usize::try_from(index)
        .ok()
        .filter(|&index| index < state.slots.len())
    else {
        return String::new();
    };
    let images =
        |slots: &[timelens_storage::SnapshotSlot]| slots.iter().filter(|slot| slot.success).count();
    format!(
        "{} / {}",
        images(&state.slots[..index]) + 1,
        images(&state.slots)
    )
}

/// Shows the ticks on the grid.
pub(crate) fn show_ticks(window: &AppWindow, state: &SnapshotUiState) {
    let snapshots = window.global::<SnapshotState>();
    let rows = snapshots.get_snapshots();
    for (index, slot) in state.slots.iter().enumerate() {
        let Some(mut row) = rows.row_data(index) else {
            break;
        };
        let checked = state.checked.contains(&slot.id);
        if row.checked != checked {
            row.checked = checked;
            rows.set_row_data(index, row);
        }
    }
    snapshots.set_checked_count(state.checked.len() as i32);
}

#[cfg(test)]
mod tests {
    use super::*;
    use timelens_storage::{SnapshotDisplay, SnapshotSlot, SnapshotTrigger};

    fn state(success: &[bool]) -> SnapshotUiState {
        SnapshotUiState {
            slots: success
                .iter()
                .enumerate()
                .map(|(index, &success)| SnapshotSlot {
                    id: index as i64 + 1,
                    slot_started_utc_ms: index as i64 * 60_000,
                    captured_at_utc_ms: None,
                    display: SnapshotDisplay::session(),
                    pixel_width: 0,
                    pixel_height: 0,
                    trigger: SnapshotTrigger::Scheduled,
                    success,
                    missing_reason: None,
                    plaintext_bytes: 0,
                })
                .collect(),
            ..Default::default()
        }
    }

    fn ticked(state: &SnapshotUiState) -> Vec<i64> {
        state.checked.iter().copied().collect()
    }

    #[test]
    fn a_click_toggles_and_shift_ticks_the_span_in_either_direction() {
        let mut state = state(&[true, true, false, true, true, true]);
        tick(&mut state, 1, false);
        tick(&mut state, 4, true);
        // The missing slot in between has no image to delete.
        assert_eq!(ticked(&state), [2, 4, 5]);
        tick(&mut state, 4, false);
        assert_eq!(ticked(&state), [2, 4]);
        tick(&mut state, 0, true);
        assert_eq!(ticked(&state), [1, 2, 4, 5]);
    }

    #[test]
    fn stepping_skips_slots_without_images_and_stops_at_the_ends() {
        let state = state(&[true, false, false, true, false]);
        assert_eq!(neighbour(&state, 0, 1), Some(3));
        assert_eq!(neighbour(&state, 3, -1), Some(0));
        assert_eq!(neighbour(&state, 3, 1), None);
        assert_eq!(neighbour(&state, 0, -1), None);
        // From a deleted slot, the next image on either side.
        assert_eq!(neighbour(&state, 1, 1), Some(3));
        assert_eq!(neighbour(&state, 1, -1), Some(0));
        assert_eq!(neighbour(&state, -1, 1), Some(0));
        assert_eq!(neighbour(&state, 0, 0), None);
    }

    #[test]
    fn the_viewer_counts_only_snapshots_with_images() {
        let state = state(&[true, false, false, true, false]);
        assert_eq!(position(&state, 0), "1 / 2");
        assert_eq!(position(&state, 3), "2 / 2");
        assert_eq!(position(&state, -1), "");
        assert_eq!(position(&state, 5), "");
    }

    #[test]
    fn missing_slots_are_never_ticked_and_shift_without_a_start_toggles() {
        let mut state = state(&[false, true, true]);
        tick(&mut state, 0, false);
        assert!(state.checked.is_empty());
        tick(&mut state, 2, true);
        assert_eq!(ticked(&state), [3]);
        tick_all(&mut state, true);
        assert_eq!(ticked(&state), [2, 3]);
        tick_all(&mut state, false);
        assert!(state.checked.is_empty());
        assert_eq!(state.anchor, None);
    }
}
