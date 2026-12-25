//! The statistics page's application list: which totals it shows, gathering
//! them off the UI thread, the selected application, coverage and export.

use std::{
    cell::RefCell,
    path::PathBuf,
    rc::Rc,
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, VecModel};
use timelens_storage::{ExportFormat, Storage, TimelineApplication, TimelineSnapshot};

use crate::background::Actions;
use crate::i18n::{tr, trn};
use crate::state::{AppsScope, AppsState, Coverage, UiState};
use crate::{
    AppRow, AppWindow, Page, SegmentRow, SettingsState, ShellState, StatsFormat, StatsState,
    StatsTab, WindowRow, app_icon,
    file_dialog::{self, Owner},
    format_duration, gap_reason_label, grouped_count, history, live_input, moment_label, ratio,
    short_apps, span_label,
    status_ui::show_failure,
    storage_errors::error_text,
    storage_lock::lock_storage,
    timeline_ui, timeline_view, ui_model, unix_time_ms,
};

/// The application list's own callbacks: choosing an application, by row or
/// by identity, and the rule that hides briefly opened ones.
pub(crate) fn install(
    window: &AppWindow,
    ui_state: Rc<RefCell<UiState>>,
    actions: Actions,
    control_directory: PathBuf,
) {
    let stats = window.global::<StatsState>();
    let settings = window.global::<SettingsState>();
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        let actions = actions.clone();
        stats.on_app_selected(move |index| {
            if actions.running() || index < 0 {
                return;
            }
            let mut state = ui_state.borrow_mut();
            state.selected_identity = state.application_identities.get(index as usize).cloned();
            let shown = state.apps.shown.clone();
            drop(state);
            if let Some(window) = weak.upgrade() {
                rerender_shown(&window, &ui_state, shown);
            }
        });
    }
    {
        let weak = window.as_weak();
        let ui_state = Rc::clone(&ui_state);
        settings.on_short_apps_changed(move |on, seconds| {
            let seconds = short_apps::seconds(&seconds).unwrap_or(short_apps::current().seconds);
            short_apps::set(&control_directory, short_apps::Rule { on, seconds });
            let shown = ui_state.borrow().apps.shown.clone();
            if let Some(window) = weak.upgrade() {
                rerender_shown(&window, &ui_state, shown);
            }
        });
    }
    let weak = window.as_weak();
    stats.on_app_identity_selected(move |identity| {
        let mut state = ui_state.borrow_mut();
        if actions.running()
            || !state
                .application_identities
                .iter()
                .any(|i| i.as_str() == identity.as_str())
        {
            return false;
        }
        state.selected_identity = Some(identity.into());
        let shown = state.apps.shown.clone();
        drop(state);
        if let Some(window) = weak.upgrade() {
            rerender_shown(&window, &ui_state, shown);
        }
        true
    });
}

/// Shows application names and icons that were still being read when the totals
/// were shown. Only those: the selection may since have moved, with the range,
/// to an application these totals do not have.
pub(crate) fn names_arrived(window: &AppWindow, ui_state: &Rc<RefCell<UiState>>) {
    let state = ui_state.borrow();
    let Some((_, snapshot)) = &state.apps.shown else {
        return;
    };
    let stats = window.global::<StatsState>();
    let rows = stats.get_apps();
    let selected = stats.get_selected_index();
    for (index, mut row) in rows.iter().enumerate() {
        let Some(application) = snapshot
            .applications
            .iter()
            .find(|application| application.identity == row.identity.as_str())
        else {
            continue;
        };
        let was = row.clone();
        row.name = app_icon::display_name(&application.identity, &application.display_name).into();
        row.icon = app_icon::for_identity(&application.identity);
        row.tint = app_icon::tint(&application.identity);
        if index as i32 == selected {
            stats.set_selected_name(row.name.clone());
            stats.set_selected_icon(row.icon.clone());
            stats.set_selected_tint(row.tint);
            let segments = stats.get_segments();
            for (index, mut segment) in segments.iter().enumerate() {
                segment.tint = row.tint;
                segments.set_row_data(index, segment);
            }
        }
        if row != was {
            rows.set_row_data(index, row);
        }
    }
    drop(state);
    timeline_ui::filter_apps(window);
}

/// Shows the totals already on screen again, for another selection or rule,
/// without gathering them anew.
fn rerender_shown(
    window: &AppWindow,
    ui_state: &Rc<RefCell<UiState>>,
    shown: Option<(AppsScope, Arc<TimelineSnapshot>)>,
) {
    if let Some((scope, snapshot)) = shown {
        render_apps(window, ui_state, &snapshot, scope == AppsScope::All);
    }
}

/// How often the application totals are gathered while their list is on screen:
/// often while the range runs with the clock, rarely otherwise.
pub(crate) const LIVE_REFRESH: Duration = Duration::from_secs(2);
const SETTLED_REFRESH: Duration = Duration::from_secs(30);

/// The scope the statistics page asks for.
pub(crate) fn apps_scope(window: &AppWindow, state: &UiState) -> AppsScope {
    if window.global::<StatsState>().get_all() {
        AppsScope::All
    } else if state.follow_now && state.calendar_day.is_none() {
        AppsScope::Recent(
            state
                .horizon_ended_utc_ms
                .saturating_sub(state.range_started_utc_ms),
        )
    } else if state.follow_now {
        AppsScope::Range(state.range_started_utc_ms, state.horizon_ended_utc_ms)
    } else {
        AppsScope::Range(state.range_started_utc_ms, state.range_ended_utc_ms)
    }
}

/// Start gathering the application totals in the background when their list is
/// on screen and due; `poll_apps` shows them once ready.
pub(crate) fn request_apps(
    window: &AppWindow,
    storage: &Arc<Mutex<Storage>>,
    ui_state: &Rc<RefCell<UiState>>,
) {
    let visible = window.window().is_visible()
        && !window.window().is_minimized()
        && window.global::<ShellState>().get_page() == Page::Stats
        && window.global::<StatsState>().get_tab() == StatsTab::Apps;
    let mut state = ui_state.borrow_mut();
    let scope = apps_scope(window, &state);
    let live = state.follow_now;
    let apps = &mut state.apps;
    if apps.generation != history::generation() {
        // Applications were merged or split: drop what was gathered before.
        *apps = AppsState {
            generation: history::generation(),
            ..AppsState::default()
        };
    }
    // A recent stretch is gathered afresh each time, so it refreshes rarely.
    let interval = if matches!(scope, AppsScope::Range(..)) && live {
        LIVE_REFRESH
    } else {
        SETTLED_REFRESH
    };
    let due = apps
        .requested
        .is_none_or(|(was, at)| was != scope || at.elapsed() >= interval);
    if !visible || !due || apps.pending.is_some() {
        return;
    }
    apps.requested = Some((scope, Instant::now()));
    let (sender, receiver) = mpsc::channel();
    apps.pending = Some((scope, receiver));
    let storage = Arc::clone(storage);
    thread::spawn(move || {
        let now = unix_time_ms();
        let result = lock_storage(&storage).and_then(|storage| {
            let snapshot = match scope {
                AppsScope::All => Arc::new(storage.timeline().between(1, now)?),
                AppsScope::Range(start, end) => storage
                    .timeline()
                    .cached(start, end.min(now).max(start + 1))?,
                AppsScope::Recent(length) => Arc::new(
                    storage
                        .timeline()
                        .between(now.saturating_sub(length).max(1), now)?,
                ),
            };
            let coverage = stats_range(&storage, scope, now)?
                .map(|(start, end)| {
                    storage
                        .timeline()
                        .coverage(start, end)
                        .map(|(covered, gaps)| (end - start, covered, gaps))
                })
                .transpose()?;
            Ok((snapshot, coverage))
        });
        let _ = sender.send(result);
    });
}

/// The range a scope covers now; all records start with the first one, and
/// with none recorded yet there is no range.
fn stats_range(storage: &Storage, scope: AppsScope, now: i64) -> Result<Option<(i64, i64)>> {
    Ok(match scope {
        AppsScope::All => storage
            .timeline()
            .earliest_activity_utc_ms()?
            .map(|first| (first, now.max(first + 1))),
        AppsScope::Range(start, end) => Some((start, end.min(now).max(start + 1))),
        AppsScope::Recent(length) => Some((now.saturating_sub(length).max(1), now)),
    })
}

/// Show gathered application totals, unless the scope changed meanwhile.
pub(crate) fn poll_apps(window: &AppWindow, ui_state: &Rc<RefCell<UiState>>) -> Result<()> {
    let mut state = ui_state.borrow_mut();
    let Some((scope, receiver)) = &state.apps.pending else {
        return Ok(());
    };
    let scope = *scope;
    let result = match receiver.try_recv() {
        Ok(result) => result,
        Err(mpsc::TryRecvError::Empty) => return Ok(()),
        Err(mpsc::TryRecvError::Disconnected) => {
            state.apps.pending = None;
            return Ok(());
        }
    };
    state.apps.pending = None;
    let (snapshot, coverage) = result?;
    if scope != apps_scope(window, &state) {
        return Ok(());
    }
    state.apps.shown = Some((scope, snapshot.clone()));
    drop(state);
    render_apps(window, ui_state, &snapshot, scope == AppsScope::All);
    render_coverage(window, coverage);
    Ok(())
}

/// The application totals: everything recorded, or the chosen range.
fn render_apps(
    window: &AppWindow,
    ui_state: &Rc<RefCell<UiState>>,
    snapshot: &TimelineSnapshot,
    all: bool,
) {
    let stats = window.global::<StatsState>();
    // All history starts with the first record, not at the query's lower bound.
    let range_start = if all {
        snapshot
            .applications
            .iter()
            .flat_map(|application| &application.segments)
            .map(|segment| segment.started_utc_ms)
            .min()
            .map_or(snapshot.range_started_utc_ms, |earliest| {
                earliest.max(snapshot.range_started_utc_ms)
            })
    } else {
        snapshot.range_started_utc_ms
    };
    let range_ms = snapshot
        .range_ended_utc_ms
        .saturating_sub(range_start)
        .max(1) as f64;
    let rule = short_apps::current();
    let applications = snapshot
        .applications
        .iter()
        .filter(|application| !rule.hides(application.opened_ms))
        .collect::<Vec<_>>();
    let hidden = snapshot.applications.len() - applications.len();
    let mut state = ui_state.borrow_mut();
    let follows_now = state.follow_now;
    if state.selected_identity.as_ref().is_none_or(|selected| {
        !applications
            .iter()
            .any(|application| &application.identity == selected)
    }) {
        state.selected_identity = applications
            .first()
            .map(|application| application.identity.clone());
    }
    state.application_identities = applications
        .iter()
        .map(|application| application.identity.clone())
        .collect();
    let selected_index = state
        .selected_identity
        .as_ref()
        .and_then(|identity| {
            applications
                .iter()
                .position(|application| &application.identity == identity)
        })
        .map_or(-1, |index| index as i32);
    drop(state);

    // Shares are of all focus in the range, so the list reads like a breakdown.
    let focus_sum = snapshot
        .applications
        .iter()
        .map(|application| application.focused_ms)
        .fold(0_u64, u64::saturating_add)
        .max(1) as f64;
    let app_rows = applications
        .iter()
        .enumerate()
        .map(|(index, application)| AppRow {
            identity: application.identity.clone().into(),
            original_index: index as i32,
            name: app_icon::display_name(&application.identity, &application.display_name).into(),
            icon: app_icon::for_identity(&application.identity),
            tint: app_icon::tint(&application.identity),
            focused: format_duration(application.focused_ms).into(),
            summary: trn!(
                application.window_count,
                "打开 {} · 显示 {} · {} 个窗口",
                format_duration(application.opened_ms),
                format_duration(application.displayed_ms),
                application.window_count
            )
            .into(),
            open_ratio: ratio(application.opened_ms, range_ms),
            display_ratio: ratio(application.displayed_ms, range_ms),
            focus_ratio: ratio(application.focused_ms, focus_sum),
        })
        .collect::<Vec<_>>();
    live_input::set_overview(window, snapshot, all || follows_now);
    stats.set_focus_total(format_duration(timeline_view::total_focus_ms(snapshot)).into());
    stats.set_range(timeline_ui::apps_range_label(snapshot, range_start, all).into());
    stats.set_hidden_note(if hidden > 0 {
        trn!(
            hidden,
            "另有 {} 个打开不到 {} 秒的应用未显示",
            hidden,
            rule.seconds
        )
        .into()
    } else {
        Default::default()
    });
    stats.set_apps(ui_model::sync(stats.get_apps(), app_rows, |a, b| {
        a.identity == b.identity
    }));
    timeline_ui::filter_apps(window);
    stats.set_selected_index(selected_index);

    let selected = (selected_index >= 0).then(|| applications[selected_index as usize]);
    render_application(window, selected, snapshot, range_start);
}

/// Windows shown before the list is expanded.
const WINDOWS_SHOWN: usize = 8;
/// The distribution bar is drawn in at most this many equal cells, however many
/// stretches the range holds: months of a browser's history would otherwise be
/// tens of thousands of rectangles.
const SEGMENT_CELLS: usize = 400;

/// Merges stretches, given as start and end fractions of the range and a kind
/// (0 open, 1 shown, 2 focused), into runs of `cells` equal cells. A cell shows
/// the strongest kind any stretch in it has, and neighbouring cells of one kind
/// make one run. Returns each run's offset, width and kind.
fn bin_segments(
    segments: impl IntoIterator<Item = (f64, f64, i32)>,
    cells: usize,
) -> Vec<(f32, f32, i32)> {
    // How many stretches of each kind start and stop covering each cell.
    let mut edges = vec![[0_i64; 3]; cells + 1];
    for (start, end, kind) in segments {
        let Ok(kind) = usize::try_from(kind) else {
            continue;
        };
        if kind > 2 || start.is_nan() || end.is_nan() || end <= start {
            continue;
        }
        let first = (start.clamp(0.0, 1.0) * cells as f64).floor() as usize;
        let last = ((end.clamp(0.0, 1.0) * cells as f64).ceil() as usize).max(first + 1);
        if first >= cells {
            continue;
        }
        edges[first][kind] += 1;
        edges[last.min(cells)][kind] -= 1;
    }
    let mut runs: Vec<(f32, f32, i32)> = Vec::new();
    let mut covering = [0_i64; 3];
    let step = 1.0 / cells as f32;
    for (cell, edge) in edges.iter().take(cells).enumerate() {
        for (count, change) in covering.iter_mut().zip(edge) {
            *count += change;
        }
        let Some(kind) = (0..3).rev().find(|&kind| covering[kind] > 0) else {
            continue;
        };
        let kind = kind as i32;
        let offset = cell as f32 * step;
        match runs.last_mut() {
            Some(run) if run.2 == kind && (run.0 + run.1 - offset).abs() < step / 2.0 => {
                run.1 += step;
            }
            _ => runs.push((offset, step, kind)),
        }
    }
    runs
}

/// Show one application's totals; its activity bar spans `range_start` to the
/// end of the snapshot.
fn render_application(
    window: &AppWindow,
    application: Option<&TimelineApplication>,
    snapshot: &TimelineSnapshot,
    range_start: i64,
) {
    let stats = window.global::<StatsState>();
    let Some(application) = application else {
        stats.set_selected_name(tr!("尚无应用数据").into());
        stats.set_opened_value(tr!("0 秒").into());
        stats.set_displayed_value(tr!("0 秒").into());
        stats.set_focused_value(tr!("0 秒").into());
        stats.set_background_value(tr!("0 秒").into());
        stats.set_input_value(tr!("键盘 0 · 鼠标 0").into());
        stats.set_selected_icon(Image::default());
        stats.set_keyboard_value(tr!("0 次").into());
        stats.set_mouse_value(tr!("0 次").into());
        stats.set_windows(ModelRc::new(VecModel::<WindowRow>::default()));
        stats.set_windows_total(0);
        stats.set_segments(ModelRc::new(VecModel::<SegmentRow>::default()));
        return;
    };
    stats.set_selected_name(
        app_icon::display_name(&application.identity, &application.display_name).into(),
    );
    stats.set_selected_tint(app_icon::tint(&application.identity));
    stats.set_selected_icon(app_icon::for_identity(&application.identity));
    let clicks = application
        .left_click_count
        .saturating_add(application.middle_click_count)
        .saturating_add(application.right_click_count);
    let keys = application.keyboard_count;
    stats.set_keyboard_value(trn!(keys, "{} 次", grouped_count(keys)).into());
    stats.set_mouse_value(trn!(clicks, "{} 次", grouped_count(clicks)).into());
    stats.set_opened_value(format_duration(application.opened_ms).into());
    stats.set_displayed_value(format_duration(application.displayed_ms).into());
    stats.set_focused_value(format_duration(application.focused_ms).into());
    stats.set_background_value(format_duration(application.background_ms).into());
    stats.set_input_value(
        tr!(
            "键盘 {} · 鼠标 {}",
            grouped_count(application.keyboard_count),
            grouped_count(clicks)
        )
        .into(),
    );
    // Windows are told apart by when they were open; the range clips both ends.
    let now = unix_time_ms();
    let range_end = snapshot.range_ended_utc_ms;
    let mut windows = application.windows.iter().collect::<Vec<_>>();
    windows.sort_by(|a, b| {
        b.focused_ms
            .cmp(&a.focused_ms)
            .then(a.number.cmp(&b.number))
    });
    stats.set_windows_total(windows.len() as i32);
    if !stats.get_windows_expanded() {
        windows.truncate(WINDOWS_SHOWN);
    }
    let windows = windows
        .into_iter()
        .map(|item| {
            let opened = if item.opened_utc_ms <= snapshot.range_started_utc_ms {
                tr!("更早").to_owned()
            } else {
                moment_label(item.opened_utc_ms)
            };
            let ended = if item.ended_utc_ms < range_end {
                moment_label(item.ended_utc_ms)
            } else if range_end >= now - 60_000 {
                tr!("仍打开").to_owned()
            } else {
                tr!("之后").to_owned()
            };
            WindowRow {
                identity: format!("{}:{}", application.identity, item.number).into(),
                label: format!("{opened} – {ended}").into(),
                focused: format_duration(item.focused_ms).into(),
                summary: tr!(
                    "打开 {} · 显示 {} · 后台 {}",
                    format_duration(item.opened_ms),
                    format_duration(item.displayed_ms),
                    format_duration(item.background_ms)
                )
                .into(),
            }
        })
        .collect::<Vec<_>>();
    stats.set_windows(ui_model::sync(stats.get_windows(), windows, |a, b| {
        a.identity == b.identity
    }));

    let span = snapshot
        .range_ended_utc_ms
        .saturating_sub(range_start)
        .max(1) as f64;
    stats.set_segments_start(moment_label(range_start).into());
    stats.set_segments_end(
        if range_end >= now - 60_000 {
            tr!("现在").to_owned()
        } else {
            moment_label(range_end)
        }
        .into(),
    );
    let tint = app_icon::tint(&application.identity);
    let segments = bin_segments(
        application.segments.iter().map(|segment| {
            (
                segment.started_utc_ms.saturating_sub(range_start) as f64 / span,
                segment.ended_utc_ms.saturating_sub(range_start) as f64 / span,
                if segment.focused {
                    2
                } else if segment.displayed {
                    1
                } else {
                    0
                },
            )
        }),
        SEGMENT_CELLS,
    )
    .into_iter()
    .map(|(offset, width, kind)| SegmentRow {
        offset,
        width,
        kind,
        tint,
    })
    .collect::<Vec<_>>();
    stats.set_segments(ui_model::sync(stats.get_segments(), segments, |_, _| true));
}

/// How much of the chosen range was observed, and the stretches it is missing.
fn render_coverage(window: &AppWindow, coverage: Option<Coverage>) {
    let stats = window.global::<StatsState>();
    let Some((range_ms, covered_ms, gaps)) = coverage else {
        stats.set_coverage("".into());
        stats.set_gaps(ModelRc::default());
        return;
    };
    let coverage = covered_ms as f64 / range_ms.max(1) as f64 * 100.0;
    // The same stretch is often recorded for activity and input alike.
    let mut gaps = gaps
        .iter()
        .map(|gap| (gap.started_utc_ms, gap.ended_utc_ms, gap.reason.as_str()))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    gaps.retain(|(start, end, _)| end > start);
    let unobserved = gaps
        .iter()
        .filter(|(.., reason)| *reason == "unobserved")
        .map(|(start, end, _)| end.saturating_sub(*start) as u64)
        .sum::<u64>();
    let cleaned = |reason: &str| {
        matches!(
            reason,
            "retention_time" | "retention_space" | "user_deleted"
        )
    };
    let cleaned_count = gaps.iter().filter(|(.., reason)| cleaned(reason)).count();
    let gap_count = gaps
        .iter()
        .filter(|(.., reason)| *reason != "unobserved" && !cleaned(reason))
        .count();
    let mut note = Vec::new();
    if unobserved > 0 {
        note.push(tr!("未观察 {}", format_duration(unobserved)));
    }
    if gap_count > 0 {
        note.push(trn!(gap_count, "记录缺口 {} 段", gap_count));
    }
    if cleaned_count > 0 {
        note.push(trn!(cleaned_count, "已清理 {} 段", cleaned_count));
    }
    const GAPS_LISTED: usize = 50;
    let mut rows = gaps
        .iter()
        .take(GAPS_LISTED)
        .map(|(start, end, reason)| {
            SharedString::from(format!(
                "{}  {}",
                span_label(*start, *end),
                gap_reason_label(reason)
            ))
        })
        .collect::<Vec<_>>();
    if gaps.len() > GAPS_LISTED {
        rows.push(
            trn!(
                gaps.len() - GAPS_LISTED,
                "另有 {} 段未列出",
                gaps.len() - GAPS_LISTED
            )
            .into(),
        );
    }
    stats.set_coverage(format!("{coverage:.1}%").into());
    stats.set_coverage_note(
        if note.is_empty() {
            tr!("没有缺失数据").to_owned()
        } else {
            note.join(" · ")
        }
        .into(),
    );
    stats.set_gaps(ui_model::sync(stats.get_gaps(), rows, |a, b| a == b));
}

/// Exports the statistics of the chosen range: each application's time and
/// input, and what the range is missing.
pub(crate) fn install_export_callback(
    window: &AppWindow,
    ui_state: Rc<RefCell<UiState>>,
    actions: Actions,
) {
    let stats = window.global::<StatsState>();
    let weak = window.as_weak();
    stats.on_export(move |format| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let scope = apps_scope(&window, &ui_state.borrow());
        let (extension, format) = match format {
            StatsFormat::Json => ("json", ExportFormat::Json),
            StatsFormat::Csv => ("csv", ExportFormat::Csv),
        };
        let owner = Owner::of(window.window());
        let actions = actions.clone();
        let weak = weak.clone();
        thread::spawn(move || {
            let path = match file_dialog::choose_file(owner, true, extension) {
                Ok(Some(path)) => path,
                Ok(None) => return,
                Err(error) => {
                    let _ = weak.upgrade_in_event_loop(move |window| {
                        show_failure(&window, tr!("无法选择位置：{}", error_text(&error)));
                    });
                    return;
                }
            };
            // Other work may have started while the user chose.
            let Some(action) = actions.begin_or_report() else {
                return;
            };
            let saved = path.clone();
            action.run(
                false,
                move |storage| {
                    let now = unix_time_ms();
                    let range =
                        stats_range(storage, scope, now)?.context(tr!("还没有可导出的记录"))?;
                    Ok(storage.backup().export_range(range, now, &path, format)?)
                },
                move |result| match result {
                    Ok(()) => Ok(tr!("统计已导出到 {}", saved.display())),
                    Err(error) => Err(tr!("导出失败：{}", error_text(&error))),
                },
            );
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_that_comes_in_leaves_the_selection_alone() {
        let drawn = crate::window_tests::Drawn::new();
        let mut snapshot = history::tests::history_fixture(1_700_001_500_000);
        snapshot.applications[0].opened_ms = 1_500_000;
        let shown = Some((AppsScope::All, Arc::new(snapshot)));
        let state = Rc::new(RefCell::new(UiState::recent_hours(24)));
        state.borrow_mut().apps.shown = shown.clone();
        rerender_shown(&drawn.window, &state, shown);
        let stats = drawn.window.global::<StatsState>();
        assert_eq!(stats.get_apps().row_count(), 1);
        // Chosen on the timeline with a range these totals are not for.
        state.borrow_mut().selected_identity = Some("elsewhere".into());
        names_arrived(&drawn.window, &state);
        assert_eq!(
            state.borrow().selected_identity.as_deref(),
            Some("elsewhere")
        );
        assert_eq!(stats.get_apps().row_data(0).unwrap().name, "Fixture");
    }

    #[test]
    fn many_stretches_become_at_most_one_run_per_cell() {
        // Ten thousand short focused stretches over the first half.
        let stretches = (0..10_000).map(|n| {
            let start = n as f64 / 20_000.0;
            (start, start + 0.000_01, 2)
        });
        let runs = bin_segments(stretches, 400);
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].2, 2);
        assert!((runs[0].0 - 0.0).abs() < 1e-6);
        assert!((runs[0].1 - 0.5).abs() < 1e-3);
        assert!(
            bin_segments(
                (0..100_000).map(|n| {
                    let start = n as f64 / 100_000.0;
                    (start, start + 0.000_001, n % 3)
                }),
                400
            )
            .len()
                <= 400
        );
    }

    #[test]
    fn a_cell_shows_the_strongest_kind_in_it_and_short_stretches_stay_visible() {
        let runs = bin_segments([(0.0, 1.0, 0), (0.5, 0.75, 1), (0.6, 0.600_001, 2)], 4);
        assert_eq!(runs, vec![(0.0, 0.5, 0), (0.5, 0.25, 2), (0.75, 0.25, 0)]);
        assert!(bin_segments([(0.2, 0.1, 2), (f64::NAN, 0.5, 1), (0.1, 0.2, 7)], 4).is_empty());
    }
}
