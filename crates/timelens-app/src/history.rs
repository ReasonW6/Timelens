//! The home timeline: one continuous history read like a chat, earlier days above
//! and now at the bottom. Earlier days load as the user scrolls up; they are
//! cached because their records rarely change, while today follows the clock.
use crate::i18n::{tr, trn};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use chrono::{Datelike, Local, NaiveDate, TimeZone, Timelike};
use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, VecModel};
use timelens_storage::{Storage, TimelineSnapshot};

use crate::{
    AppWindow, DayAnchor, HistoryItem, ItemAction, Page, Participant, RangeOrigin, SegmentRow,
    ShareSlice, ShellState, StackApp, TimelineState, UiState, app_icon, format_duration,
    grouped_count, refresh_timeline,
    status_ui::{show_failure, show_read_failure},
    storage_errors::error_text,
    timeline_view::{self, ActivityEntry, ParticipantRole, Unrecorded},
    ui_model, unix_time_ms,
};
#[path = "history_cache.rs"]
mod paging;

// Row heights; the view lays rows out with these, and the sticky day header
// needs the same numbers to know which day is at the top.
const DAY_HEIGHT: f32 = 60.0;
const PERIOD_HEIGHT: f32 = 34.0;
const ENTRY_HEIGHT: f32 = 58.0;
const PAUSE_HEIGHT: f32 = 32.0;
const END_HEIGHT: f32 = 56.0;
const EMPTY_HEIGHT: f32 = 150.0;

const KIND_DAY: i32 = 0;
const KIND_PERIOD: i32 = 1;
const KIND_ENTRY: i32 = 2;
const KIND_PAUSE: i32 = 3;
const KIND_GAP: i32 = 4;
const KIND_END: i32 = 5;
/// Today with nothing recorded yet, and why.
const KIND_EMPTY: i32 = 6;

/// Days fetched per scroll to the end.
const DAYS_PER_LOAD: i32 = 3;
/// Gaps without focus at least this long read as a break between entries.
const BREAK_MS: i64 = 15 * 60_000;
/// Yesterday is rebuilt this often: records delivered late, for example from the
/// collector's offline buffer, may still land there. Older days stay cached until
/// `reset` or `invalidate`.
const PAST_REFRESH: Duration = Duration::from_secs(30);
/// Bumped when every loaded day may read differently, such as after a merge.
static GENERATION: AtomicU64 = AtomicU64::new(0);
/// Other applications a row's card stack shows before "+N".
const STACK_SHOWN: usize = 2;

#[derive(Clone)]
struct DayEntry {
    key: String,
    entry: ActivityEntry,
    participants: Vec<timeline_view::Participant>,
}

struct Day {
    /// Days before today: 0 is today.
    offset: i32,
    date: NaiveDate,
    entries: Vec<Arc<DayEntry>>,
    unrecorded: Vec<Unrecorded>,
    totals: Vec<(String, u64)>,
    focus_ms: u64,
    source: Option<Arc<TimelineSnapshot>>,
    /// The day's system states, such as locked or asleep, by kind, start and
    /// end; they name the breaks between activities.
    system: Vec<(String, i64, i64)>,
}

/// The selected activity's own times, read off the UI thread.
type DetailJob = (
    Arc<DayEntry>,
    mpsc::Receiver<anyhow::Result<TimelineSnapshot>>,
);

pub struct HistoryState {
    days: BTreeMap<i32, Arc<Day>>,
    /// The oldest day offset fetched so far.
    loaded: i32,
    horizon: i32,
    query: String,
    selected: Option<String>,
    past_refreshed: Instant,
    generation: u64,
    paging: paging::Paging,
    detail_job: Option<DetailJob>,
    /// What the detail pane shows: the activity as it was when selected, and its
    /// times read for it then. A running activity has grown in the list since.
    detail: Option<(Arc<DayEntry>, TimelineSnapshot)>,
}

impl HistoryState {
    pub fn new() -> Self {
        Self {
            days: BTreeMap::new(),
            loaded: -1,
            horizon: 0,
            query: String::new(),
            selected: None,
            past_refreshed: Instant::now(),
            generation: GENERATION.load(Ordering::Acquire),
            paging: paging::Paging::default(),
            detail_job: None,
            detail: None,
        }
    }
}

fn day_bounds(offset: i32) -> Option<(i64, i64)> {
    timeline_view::selected_day_bounds(unix_time_ms(), -offset)
}

fn load_day(storage: &Storage, offset: i32, previous: Option<&Day>) -> anyhow::Result<Option<Day>> {
    let Some((start, end)) = day_bounds(offset) else {
        return Ok(None);
    };
    let end = end.min(unix_time_ms()).max(start + 1);
    let snapshot = if offset == 0 {
        storage.timeline().cached(start, end)?
    } else {
        Arc::new(storage.timeline().between(start, end)?)
    };
    let date = Local
        .timestamp_millis_opt(start)
        .single()
        .map(|d| d.date_naive())
        .unwrap_or_default();
    let mut day = build_day(offset, date, &snapshot, previous);
    day.source = (offset == 0).then_some(snapshot);
    day.system = storage.timeline().system_intervals_between(start, end)?;
    Ok(Some(day))
}

fn earliest_change(old: &TimelineSnapshot, new: &TimelineSnapshot) -> i64 {
    if old.range_started_utc_ms != new.range_started_utc_ms
        || new.range_ended_utc_ms < old.range_ended_utc_ms
        || old.monitoring_gaps != new.monitoring_gaps
    {
        return new.range_started_utc_ms;
    }
    let mut earliest = old.range_ended_utc_ms;
    for app in &old.applications {
        let Some(next) = new.applications.iter().find(|a| a.identity == app.identity) else {
            return new.range_started_utc_ms;
        };
        if app.display_name != next.display_name {
            return new.range_started_utc_ms;
        }
        for index in 0..app.segments.len().max(next.segments.len()) {
            match (app.segments.get(index), next.segments.get(index)) {
                (Some(a), Some(b)) if a == b => {}
                (Some(a), Some(b))
                    if a.started_utc_ms == b.started_utc_ms
                        && a.displayed == b.displayed
                        && a.focused == b.focused
                        && a.inferred_tray == b.inferred_tray =>
                {
                    earliest = earliest.min(a.ended_utc_ms.min(b.ended_utc_ms));
                }
                (Some(a), Some(b)) => {
                    earliest = earliest.min(a.started_utc_ms.min(b.started_utc_ms))
                }
                (Some(a), None) | (None, Some(a)) => earliest = earliest.min(a.started_utc_ms),
                _ => {}
            }
        }
    }
    for app in &new.applications {
        if !old.applications.iter().any(|a| a.identity == app.identity) {
            for segment in &app.segments {
                earliest = earliest.min(segment.started_utc_ms);
            }
        }
    }
    earliest
}

fn build_day(
    offset: i32,
    date: NaiveDate,
    snapshot: &TimelineSnapshot,
    previous: Option<&Day>,
) -> Day {
    let boundary = previous
        .and_then(|day| {
            let old = day.source.as_ref()?;
            let changed = earliest_change(old, snapshot);
            // Grouping can merge neighbours repeatedly. Only a gap larger than the
            // existing grouping threshold makes a completed prefix independent.
            day.entries
                .windows(2)
                .filter_map(|pair| {
                    (pair[1].entry.started_utc_ms - pair[0].entry.ended_utc_ms
                        > timeline_view::BRIEF_ABSENCE_MS
                        && pair[1].entry.started_utc_ms <= changed)
                        .then_some(pair[1].entry.started_utc_ms)
                })
                .max()
        })
        .unwrap_or(snapshot.range_started_utc_ms);
    let mut tail = snapshot.clone();
    tail.range_started_utc_ms = boundary;
    let mut entries = previous
        .into_iter()
        .flat_map(|day| &day.entries)
        .filter(|e| boundary > snapshot.range_started_utc_ms && e.entry.ended_utc_ms <= boundary)
        .cloned()
        .collect::<Vec<_>>();
    entries.extend(
        timeline_view::build_activity_rows(&tail)
            .into_iter()
            .map(|entry| {
                Arc::new(DayEntry {
                    key: format!(
                        "{date}:{}:{}",
                        entry.started_utc_ms,
                        entry.identity.as_deref().unwrap_or_default()
                    ),
                    participants: timeline_view::participants(snapshot, &entry),
                    entry,
                })
            }),
    );
    let mut totals = BTreeMap::<String, u64>::new();
    for application in &snapshot.applications {
        *totals.entry(application.identity.clone()).or_default() += application.focused_ms;
    }
    let mut totals = totals
        .into_iter()
        .filter(|(_, focused)| *focused > 0)
        .collect::<Vec<_>>();
    totals.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    Day {
        offset,
        date,
        entries,
        unrecorded: timeline_view::unrecorded_spans(snapshot),
        totals,
        focus_ms: timeline_view::total_focus_ms(snapshot),
        source: (offset == 0).then(|| Arc::new(snapshot.clone())),
        system: Vec::new(),
    }
}

/// The day of the week of `date` in full, for where it stands on its own;
/// `timeline_view::weekday_name` is the short one beside a date in a title.
pub(crate) fn weekday(date: NaiveDate) -> &'static str {
    [
        tr!("星期一"),
        tr!("星期二"),
        tr!("星期三"),
        tr!("星期四"),
        tr!("星期五"),
        tr!("星期六"),
        tr!("星期日"),
    ][date.weekday().num_days_from_monday() as usize]
}

fn day_title(day: &Day) -> (String, String) {
    let weekday = weekday(day.date);
    let date = day.date.format(tr!("%-m月%-d日")).to_string();
    let this_year = Local::now().year() == day.date.year();
    let long_date = if this_year {
        date.clone()
    } else {
        day.date.format(tr!("%Y年%-m月%-d日")).to_string()
    };
    match day.offset {
        0 => (tr!("今天").into(), format!("{date} · {weekday}")),
        1 => (tr!("昨天").into(), format!("{date} · {weekday}")),
        _ => (long_date, weekday.into()),
    }
}

fn clock(timestamp: i64) -> String {
    Local
        .timestamp_millis_opt(timestamp)
        .single()
        .map(|t| t.format("%H:%M").to_string())
        .unwrap_or_default()
}

fn period(timestamp: i64) -> &'static str {
    let hour = Local
        .timestamp_millis_opt(timestamp)
        .single()
        .map(|t| chrono::Timelike::hour(&t))
        .unwrap_or(0);
    match hour {
        0..=5 => tr!("凌晨"),
        6..=11 => tr!("上午"),
        12..=17 => tr!("下午"),
        _ => tr!("晚上"),
    }
}

fn shares(totals: &[(String, u64)]) -> ModelRc<ShareSlice> {
    let sum = totals.iter().map(|(_, ms)| *ms).sum::<u64>().max(1) as f32;
    ModelRc::new(VecModel::from(
        totals
            .iter()
            .map(|(identity, ms)| ShareSlice {
                ratio: *ms as f32 / sum,
                tint: app_icon::tint(identity),
            })
            .collect::<Vec<_>>(),
    ))
}

fn entry_note(participants: &[timeline_view::Participant]) -> String {
    let named = |p: &timeline_view::Participant| app_icon::display_name(&p.identity, &p.name);
    let interleaved = participants
        .iter()
        .filter(|p| p.role == ParticipantRole::Interleaved)
        .collect::<Vec<_>>();
    let same_screen = participants
        .iter()
        .filter(|p| p.role == ParticipantRole::SameScreen)
        .collect::<Vec<_>>();
    let list = |apps: &[&timeline_view::Participant]| match apps {
        [] => None,
        [one] => Some(named(one)),
        [one, two] => Some(tr!("{}、{}", named(one), named(two))),
        [one, two, ..] => Some(tr!("{}、{} 等 {} 个", named(one), named(two), apps.len())),
    };
    let mut parts = Vec::new();
    if let Some(names) = list(&same_screen) {
        parts.push(tr!("同屏 {}", names));
    }
    if let Some(names) = list(&interleaved) {
        parts.push(tr!("穿插 {}", names));
    }
    parts.join(" · ")
}

/// A break between activities, named after the system state that covers most
/// of it; otherwise only what is known: nothing had focus.
fn break_title(day: &Day, from: i64, to: i64) -> String {
    let length = to.saturating_sub(from);
    let mut covered = BTreeMap::<&str, i64>::new();
    for (kind, start, end) in &day.system {
        let overlap = (*end).min(to) - (*start).max(from);
        if overlap > 0 {
            *covered.entry(kind.as_str()).or_default() += overlap;
        }
    }
    let label = covered
        .into_iter()
        .filter_map(|(kind, ms)| {
            let label = match kind {
                "global_pause" => tr!("已暂停记录"),
                "locked" => tr!("锁屏"),
                "sleep" => tr!("睡眠"),
                "desktop_idle" => tr!("空闲"),
                "session_disconnected" => tr!("会话断开"),
                "secure_desktop" => tr!("安全桌面"),
                "privacy_exclusion" => tr!("不记录的应用"),
                _ => return None,
            };
            Some((label, ms))
        })
        .max_by_key(|(_, ms)| *ms)
        .filter(|(_, ms)| ms * 2 >= length)
        .map_or(tr!("无聚焦记录"), |(label, _)| label);
    format!("{label} {}", format_duration(length.unsigned_abs()))
}

fn matches_query(entry: &DayEntry, query: &str) -> bool {
    query.is_empty()
        || entry.participants.iter().any(|p| {
            app_icon::display_name(&p.identity, &p.name)
                .to_lowercase()
                .contains(query)
        })
}

fn unrecorded_title(span: &Unrecorded) -> String {
    let why = if span.count > 1 {
        trn!(span.count, "记录缺口 {} 段", span.count)
    } else {
        match span.reason.as_str() {
            "collector_restart" => tr!("采集器未运行"),
            "buffer_overflow" => tr!("记录过多，部分丢失"),
            "clock_discontinuity" => tr!("系统时间跳变"),
            _ => tr!("原因未知"),
        }
        .to_owned()
    };
    tr!("未记录 {} · {}", format_duration(span.missing_ms), why)
}

/// A history row before it becomes a view item.
enum Row<'a> {
    Entry(&'a DayEntry),
    Unrecorded(&'a Unrecorded),
}

impl Row<'_> {
    fn started(&self) -> i64 {
        match self {
            Row::Entry(item) => item.entry.started_utc_ms,
            Row::Unrecorded(span) => span.started_utc_ms,
        }
    }
}

/// Flatten loaded days into rows, earliest first, with the offsets of each day.
#[cfg(test)]
fn flatten(state: &HistoryState) -> (Vec<HistoryItem>, Vec<DayAnchor>) {
    flatten_days(
        state.days.values().rev().map(Arc::as_ref),
        &state.query,
        state.loaded,
        state.horizon,
        Some((f32::MIN, f32::MAX)),
    )
}

fn flatten_days<'a>(
    days: impl Iterator<Item = &'a Day>,
    query: &str,
    loaded: i32,
    horizon: i32,
    render: Option<(f32, f32)>,
) -> (Vec<HistoryItem>, Vec<DayAnchor>) {
    let query = query.trim().to_lowercase();
    let mut items = Vec::<HistoryItem>::new();
    let mut anchors = Vec::<DayAnchor>::new();
    let blank = || HistoryItem {
        kind: 0,
        key: SharedString::new(),
        height: 0.0,
        title: SharedString::new(),
        subtitle: SharedString::new(),
        time: SharedString::new(),
        duration: SharedString::new(),
        icon: Default::default(),
        tint: Default::default(),
        stack: ModelRc::default(),
        more: 0,
        shares: ModelRc::default(),
        rail_top: false,
        rail_bottom: false,
        has_app: false,
    };
    // More history waits above; the row loads it when clicked.
    let can_load = query.is_empty() && loaded >= 0 && loaded < horizon;
    items.push(HistoryItem {
        kind: KIND_END,
        key: "end".into(),
        height: END_HEIGHT,
        title: if !query.is_empty() || (!can_load && horizon == 0) {
            ""
        } else if can_load {
            tr!("载入更早的记录")
        } else {
            tr!("已显示保留期内的全部记录")
        }
        .into(),
        more: i32::from(can_load),
        ..blank()
    });
    let mut top = END_HEIGHT;
    for day in days {
        let entries = day
            .entries
            .iter()
            .filter(|e| matches_query(e, &query))
            .map(Arc::as_ref)
            .collect::<Vec<_>>();
        if entries.is_empty() && (day.offset != 0 || !query.is_empty()) {
            continue;
        }
        let mut rows = entries.iter().copied().map(Row::Entry).collect::<Vec<_>>();
        // Only interruptions between the day's activities show; before the first
        // or after the last the computer was most likely off.
        if query.is_empty()
            && let (Some(first), Some(last)) = (entries.first(), entries.last())
        {
            rows.extend(
                day.unrecorded
                    .iter()
                    .filter(|span| {
                        span.started_utc_ms >= first.entry.ended_utc_ms
                            && span.ended_utc_ms <= last.entry.started_utc_ms
                    })
                    .map(Row::Unrecorded),
            );
        }
        rows.sort_by_key(Row::started);
        let (title, subtitle) = day_title(day);
        // A search counts the day's hits instead.
        let (apps, duration) = if query.is_empty() {
            (
                trn!(day.totals.len(), "{} 个应用", day.totals.len()),
                tr!("聚焦 {}", format_duration(day.focus_ms)),
            )
        } else {
            let hits = entries.iter().map(|e| e.entry.duration_ms).sum::<u64>();
            (
                trn!(entries.len(), "{} 段", entries.len()),
                tr!("命中 {}", format_duration(hits)),
            )
        };
        let day_top = top;
        items.push(HistoryItem {
            kind: KIND_DAY,
            key: format!("day:{}", day.date).into(),
            height: DAY_HEIGHT,
            title: title.clone().into(),
            subtitle: subtitle.clone().into(),
            time: apps.clone().into(),
            duration: duration.clone().into(),
            shares: if render.is_some_and(|(from, to)| top + DAY_HEIGHT >= from && top <= to) {
                shares(&day.totals)
            } else {
                ModelRc::default()
            },
            ..blank()
        });
        top += DAY_HEIGHT;
        if rows.is_empty() {
            items.push(HistoryItem {
                kind: KIND_EMPTY,
                key: format!("empty:{}", day.date).into(),
                height: EMPTY_HEIGHT,
                ..blank()
            });
            top += EMPTY_HEIGHT;
        }
        let mut current_period = "";
        // The end of the previous entry, unless an interruption already explains
        // the time since.
        let mut previous_end: Option<i64> = None;
        for row in rows {
            // A long break shows before the period header the next entry may
            // open, so a break across noon is not lost.
            if query.is_empty()
                && let Row::Entry(item) = &row
                && let Some(end) = previous_end
                && item.entry.started_utc_ms - end >= BREAK_MS
            {
                items.push(HistoryItem {
                    kind: KIND_PAUSE,
                    key: format!("pause:{}:{end}", day.date).into(),
                    height: PAUSE_HEIGHT,
                    title: break_title(day, end, item.entry.started_utc_ms).into(),
                    ..blank()
                });
                top += PAUSE_HEIGHT;
            }
            let label = period(row.started());
            if label != current_period {
                current_period = label;
                items.push(HistoryItem {
                    kind: KIND_PERIOD,
                    key: format!("period:{}:{label}", day.date).into(),
                    height: PERIOD_HEIGHT,
                    title: label.into(),
                    ..blank()
                });
                top += PERIOD_HEIGHT;
            }
            match row {
                Row::Unrecorded(span) => {
                    items.push(HistoryItem {
                        kind: KIND_GAP,
                        key: format!("gap:{}", span.started_utc_ms).into(),
                        height: PAUSE_HEIGHT,
                        time: clock(span.started_utc_ms).into(),
                        title: unrecorded_title(span).into(),
                        ..blank()
                    });
                    top += PAUSE_HEIGHT;
                    previous_end = None;
                }
                Row::Entry(item) => {
                    let entry = &item.entry;
                    let identity = entry.identity.as_deref().unwrap_or_default();
                    let visible =
                        render.is_some_and(|(from, to)| top + ENTRY_HEIGHT >= from && top <= to);
                    let others = item
                        .participants
                        .iter()
                        .filter(|p| p.role != ParticipantRole::Main)
                        .collect::<Vec<_>>();
                    let name = if visible {
                        app_icon::display_name(identity, &entry.name)
                    } else {
                        String::new()
                    };
                    let mut note = if visible {
                        entry_note(&item.participants)
                    } else {
                        String::new()
                    };
                    // A hit on another application says which.
                    if visible
                        && !query.is_empty()
                        && !name.to_lowercase().contains(&query)
                        && let Some(hit) = others
                            .iter()
                            .map(|p| app_icon::display_name(&p.identity, &p.name))
                            .find(|n| n.to_lowercase().contains(&query))
                    {
                        note = if note.is_empty() {
                            tr!("含 {}", hit)
                        } else {
                            tr!("含 {} · {}", hit, note)
                        };
                    }
                    items.push(HistoryItem {
                        kind: KIND_ENTRY,
                        key: item.key.clone().into(),
                        has_app: entry.identity.is_some(),
                        height: ENTRY_HEIGHT,
                        title: if visible {
                            name.into()
                        } else {
                            SharedString::new()
                        },
                        subtitle: if visible {
                            note.into()
                        } else {
                            SharedString::new()
                        },
                        time: clock(entry.started_utc_ms).into(),
                        duration: format_duration(entry.duration_ms).into(),
                        icon: if visible {
                            app_icon::for_identity(identity)
                        } else {
                            Default::default()
                        },
                        tint: if visible {
                            app_icon::tint(identity)
                        } else {
                            Default::default()
                        },
                        stack: if visible {
                            ModelRc::new(VecModel::from(
                                others
                                    .iter()
                                    .take(STACK_SHOWN)
                                    .map(|p| StackApp {
                                        name: app_icon::display_name(&p.identity, &p.name).into(),
                                        icon: app_icon::for_identity(&p.identity),
                                        tint: app_icon::tint(&p.identity),
                                    })
                                    .collect::<Vec<_>>(),
                            ))
                        } else {
                            ModelRc::default()
                        },
                        more: others.len().saturating_sub(STACK_SHOWN) as i32,
                        ..blank()
                    });
                    top += ENTRY_HEIGHT;
                    previous_end = Some(entry.ended_utc_ms);
                }
            }
        }
        anchors.push(DayAnchor {
            title: title.into(),
            subtitle: subtitle.into(),
            duration: duration.into(),
            apps: apps.into(),
            shares: if render.is_some_and(|(from, to)| top >= from && day_top <= to) {
                shares(&day.totals)
            } else {
                ModelRc::default()
            },
            top: day_top,
            bottom: top,
        });
    }
    // Connect the rail between neighbouring rows of the same stretch.
    for index in 0..items.len() {
        let joins = |item: &HistoryItem| matches!(item.kind, KIND_ENTRY | KIND_PAUSE | KIND_GAP);
        let rail_top = index > 0 && joins(&items[index - 1]) && joins(&items[index]);
        let rail_bottom =
            index + 1 < items.len() && joins(&items[index + 1]) && joins(&items[index]);
        items[index].rail_top = rail_top;
        items[index].rail_bottom = rail_bottom;
    }
    (items, anchors)
}

/// Bring the shown rows in line with `items`, touching only what changed: rows
/// usually arrive at the bottom (today) or the top (earlier days).
fn patch(model: &VecModel<HistoryItem>, items: Vec<HistoryItem>) {
    let old = model.iter().map(|item| item.key).collect::<Vec<_>>();
    let prefix = old
        .iter()
        .zip(&items)
        .take_while(|(old, new)| **old == new.key)
        .count();
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(items[prefix..].iter().rev())
        .take_while(|(old, new)| **old == new.key)
        .count();
    for _ in prefix..old.len() - suffix {
        model.remove(prefix);
    }
    let inserted = prefix..items.len() - suffix;
    for (index, item) in items.into_iter().enumerate() {
        if inserted.contains(&index) {
            model.insert(index, item);
        } else if model
            .row_data(index)
            .is_none_or(|old| !same_item(&old, &item))
        {
            model.set_row_data(index, item);
        }
    }
}

/// Whether a row shows the same as before. Setting a row anyway restarts its
/// animations, and the window would repaint for nothing after every refresh.
/// Derived equality cannot tell: a rebuilt list is a new model, unequal to the
/// old one however alike, and Slint never finds two empty images equal.
fn same_item(a: &HistoryItem, b: &HistoryItem) -> bool {
    let HistoryItem {
        kind,
        key,
        height,
        title,
        subtitle,
        time,
        duration,
        icon,
        tint,
        stack,
        more,
        shares,
        rail_top,
        rail_bottom,
        has_app,
    } = a;
    *kind == b.kind
        && *key == b.key
        && *height == b.height
        && *title == b.title
        && *subtitle == b.subtitle
        && *time == b.time
        && *duration == b.duration
        && same_image(icon, &b.icon)
        && *tint == b.tint
        && same_rows(stack, &b.stack, |a, b| {
            a.name == b.name && a.tint == b.tint && same_image(&a.icon, &b.icon)
        })
        && *more == b.more
        && same_rows(shares, &b.shares, |a, b| a == b)
        && *rail_top == b.rail_top
        && *rail_bottom == b.rail_bottom
        && *has_app == b.has_app
}

fn same_image(a: &Image, b: &Image) -> bool {
    a == b || (a.size().width == 0 && b.size().width == 0)
}

fn same_rows<T>(a: &ModelRc<T>, b: &ModelRc<T>, same: impl Fn(&T, &T) -> bool) -> bool {
    a.row_count() == b.row_count() && a.iter().zip(b.iter()).all(|(a, b)| same(&a, &b))
}

#[cfg(test)]
fn row_tops(items: impl Iterator<Item = HistoryItem>) -> Vec<(SharedString, f32, f32)> {
    let mut top = 0.0;
    items
        .map(|item| {
            let row = (item.key, top, item.height);
            top += item.height;
            row
        })
        .collect()
}

fn reach(storage: &Storage) -> Option<i32> {
    let policy = storage.maintenance().retention_policy().ok()?;
    let oldest = match storage.timeline().earliest_activity_utc_ms().ok()? {
        Some(timestamp) => {
            let date = Local.timestamp_millis_opt(timestamp).single()?.date_naive();
            (Local::now().date_naive() - date)
                .num_days()
                .clamp(0, i32::MAX as i64) as i32
        }
        None => 0,
    };
    Some(policy.days.map_or(oldest, |days| oldest.min(days as i32)))
}

pub fn refresh(
    window: &AppWindow,
    storage: &Arc<Mutex<Storage>>,
    state: &Rc<RefCell<HistoryState>>,
) -> anyhow::Result<()> {
    paging::refresh(window, storage, state)
}

/// Every loaded day reads differently, for example after merging applications;
/// loaded days are rebuilt on the next refresh.
pub fn invalidate() {
    GENERATION.fetch_add(1, Ordering::Release);
}

/// Changes whenever `invalidate` is called.
pub fn generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

/// Every loaded day changes, for example after clearing or deleting history.
pub fn reset(state: &Rc<RefCell<HistoryState>>) {
    let mut state = state.borrow_mut();
    state.days.clear();
    paging::reset(&mut state);
    state.loaded = -1;
    state.selected = None;
    state.detail = None;
}

/// Shows application names and icons that were still being read when the rows,
/// a search over them or the detail pane were made. `renamed` once all names
/// there are to come have, if any changed.
pub fn names_arrived(
    window: &AppWindow,
    storage: &Arc<Mutex<Storage>>,
    state: &Rc<RefCell<HistoryState>>,
    renamed: bool,
) {
    paging::names_arrived(window, storage, state, renamed);
    let state = state.borrow();
    let Some(key) = &state.selected else {
        return;
    };
    if let Some((entry, span)) = state.detail.as_ref().filter(|(entry, _)| entry.key == *key) {
        show_application(window, entry);
        show_detail(window, entry, span);
    } else if let Some(entry) = find(&state, key) {
        show_application(window, &entry);
    }
}

/// The detail pane's application.
fn show_application(window: &AppWindow, entry: &DayEntry) {
    let timeline = window.global::<TimelineState>();
    let identity = entry.entry.identity.as_deref().unwrap_or_default();
    timeline.set_detail_name(app_icon::display_name(identity, &entry.entry.name).into());
    timeline.set_detail_icon(app_icon::for_identity(identity));
    timeline.set_detail_tint(app_icon::tint(identity));
}

fn find(state: &HistoryState, key: &str) -> Option<Arc<DayEntry>> {
    state
        .days
        .values()
        .flat_map(|day| &day.entries)
        .find(|entry| entry.key == key)
        .cloned()
}

/// Selects an activity: the pane shows what the row knows at once and its
/// times once read, so a busy database never holds up the click.
fn select(
    window: &AppWindow,
    storage: &Arc<Mutex<Storage>>,
    state: &Rc<RefCell<HistoryState>>,
    key: &str,
) {
    let timeline = window.global::<TimelineState>();
    let mut s = state.borrow_mut();
    let Some(entry) = find(&s, key) else {
        return;
    };
    s.selected = Some(key.to_owned());
    timeline.set_selected(key.into());
    let (start, end) = (entry.entry.started_utc_ms, entry.entry.ended_utc_ms);
    let date = Local
        .timestamp_millis_opt(start)
        .single()
        .map(|d| d.format(tr!("%-m月%-d日")).to_string())
        .unwrap_or_default();
    show_application(window, &entry);
    timeline.set_detail_when(format!("{date} · {}–{}", clock(start), clock(end)).into());
    timeline.set_detail_duration(format_duration(entry.entry.duration_ms).into());
    timeline.set_detail_loading(true);
    timeline.set_detail_main(Participant::default());
    timeline.set_detail_interleaved(ModelRc::default());
    timeline.set_detail_same_screen(ModelRc::default());
    timeline.set_detail_keyboard("—".into());
    timeline.set_detail_mouse("—".into());
    timeline.set_detail_open(true);
    let (sender, receiver) = mpsc::channel();
    s.detail = None;
    s.detail_job = Some((entry, receiver));
    let storage = Arc::clone(storage);
    let weak = window.as_weak();
    thread::spawn(move || {
        let result = storage
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock poisoned"))
            .and_then(|storage| Ok(storage.timeline().between(start, end.max(start + 1))?));
        if sender.send(result).is_ok() {
            let _ = weak.upgrade_in_event_loop(|window| {
                window.global::<TimelineState>().invoke_detail_ready();
            });
        }
    });
}

/// The local offset from UTC in minutes at a moment.
fn local_offset_minutes(timestamp: i64) -> Option<i32> {
    Local
        .timestamp_millis_opt(timestamp)
        .single()
        .map(|t| t.offset().local_minus_utc() / 60)
}

/// When the local clock jumps between `start` and `end`, and by how many
/// minutes; found to the millisecond by halving the span.
fn offset_change(start: i64, end: i64) -> Option<(i64, i32)> {
    let before = local_offset_minutes(start)?;
    let after = local_offset_minutes(end)?;
    if before == after {
        return None;
    }
    let (mut low, mut high) = (start, end);
    while high - low > 1 {
        let middle = low + (high - low) / 2;
        if local_offset_minutes(middle) == Some(before) {
            low = middle;
        } else {
            high = middle;
        }
    }
    Some((high, after - before))
}

fn show_detail(window: &AppWindow, entry: &DayEntry, span: &TimelineSnapshot) {
    let timeline = window.global::<TimelineState>();
    let (start, end) = (entry.entry.started_utc_ms, entry.entry.ended_utc_ms);
    let length = end.saturating_sub(start).max(1) as f64;
    let start_minute = Local.timestamp_millis_opt(start).single().map_or(0.0, |t| {
        (t.hour() * 60 + t.minute()) as f32 + t.second() as f32 / 60.0
    });
    let span_minutes = (length / 60_000.0) as f32;
    let (shift_at, shift_minutes) = offset_change(start, end)
        .map_or((2.0, 0.0), |(at, minutes)| {
            (((at - start) as f64 / length) as f32, minutes as f32)
        });
    let mut main_focused = 0;
    let mut interleaved = Vec::new();
    let mut same_screen = Vec::new();
    let mut main = Participant::default();
    for participant in &entry.participants {
        let application = span
            .applications
            .iter()
            .find(|application| application.identity == participant.identity);
        // Displayed time includes focused time, as on every other page.
        let (focused, displayed, background) = application.map_or((0, 0, 0), |a| {
            (a.focused_ms, a.displayed_ms, a.background_ms)
        });
        let tint = app_icon::tint(&participant.identity);
        let segments = application
            .map(|a| {
                a.segments
                    .iter()
                    .map(|segment| SegmentRow {
                        offset: ((segment.started_utc_ms - start) as f64 / length).clamp(0.0, 1.0)
                            as f32,
                        width: ((segment.ended_utc_ms - segment.started_utc_ms) as f64 / length)
                            .clamp(0.0, 1.0) as f32,
                        kind: if segment.focused {
                            2
                        } else if segment.displayed {
                            1
                        } else {
                            0
                        },
                        tint,
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let lookup = segment_lookup(&segments);
        let row = Participant {
            name: app_icon::display_name(&participant.identity, &participant.name).into(),
            icon: app_icon::for_identity(&participant.identity),
            tint,
            role: match participant.role {
                ParticipantRole::Main => tr!("主应用"),
                ParticipantRole::Interleaved => tr!("穿插"),
                ParticipantRole::SameScreen => tr!("同屏"),
            }
            .into(),
            kind: match participant.role {
                ParticipantRole::Main => 0,
                ParticipantRole::Interleaved => 1,
                ParticipantRole::SameScreen => 2,
            },
            focused: format_duration(focused).into(),
            visible: format_duration(displayed).into(),
            background: format_duration(background).into(),
            segments: ModelRc::new(VecModel::from(segments)),
            lookup: ModelRc::new(VecModel::from(lookup)),
            start_minute,
            span_minutes,
            shift_at,
            shift_minutes,
        };
        // The row's own application leads the pane; the lists hold the others.
        match participant.role {
            ParticipantRole::Main => {
                main_focused = focused;
                main = row;
            }
            ParticipantRole::Interleaved => interleaved.push(row),
            ParticipantRole::SameScreen => same_screen.push(row),
        }
    }
    let others = interleaved.len() + same_screen.len();
    let mut note = if others == 0 {
        tr!("期间没有切换到其他应用").to_owned()
    } else {
        trn!(others, "期间还用到 {} 个应用", others)
    };
    // Short absences join neighbouring stretches into one activity; say how
    // much of it had no focus rather than counting it as used.
    let unfocused = entry.entry.duration_ms.saturating_sub(main_focused);
    if unfocused >= 60_000 {
        note.push_str(&tr!("，其中 {} 没有聚焦记录", format_duration(unfocused)));
    }
    timeline.set_detail_note(note.into());
    timeline.set_detail_main(main);
    // Selecting empties both lists, so rows still there are the same activity's
    // and stay as they are, unfolded or not.
    timeline.set_detail_interleaved(ui_model::sync(
        timeline.get_detail_interleaved(),
        interleaved,
        |_, _| true,
    ));
    timeline.set_detail_same_screen(ui_model::sync(
        timeline.get_detail_same_screen(),
        same_screen,
        |_, _| true,
    ));
    timeline.set_detail_keyboard(grouped_count(span.keyboard_count).into());
    timeline.set_detail_mouse(
        grouped_count(
            span.left_click_count
                .saturating_add(span.middle_click_count)
                .saturating_add(span.right_click_count),
        )
        .into(),
    );
    timeline.set_detail_loading(false);
}

/// Steps along an activity's bar for finding the segment under the pointer.
const LOOKUP_STEPS: usize = 240;

/// For each step along the bar, the segment at its middle, or -1 where the
/// application was not open. Where segments meet inside a step, the stronger
/// state wins, as the bar draws it on top.
fn segment_lookup(segments: &[SegmentRow]) -> Vec<i32> {
    (0..LOOKUP_STEPS)
        .map(|step| {
            let at = (step as f32 + 0.5) / LOOKUP_STEPS as f32;
            segments
                .iter()
                .enumerate()
                .filter(|(_, segment)| segment.offset <= at && at < segment.offset + segment.width)
                .max_by_key(|(_, segment)| segment.kind)
                .map_or(-1, |(index, _)| index as i32)
        })
        .collect()
}

/// Point the other pages at the selected entry's span.
fn focus_range(
    window: &AppWindow,
    storage: &Arc<Mutex<Storage>>,
    ui_state: &Rc<RefCell<UiState>>,
    entry: &DayEntry,
) {
    let (start, end) = (entry.entry.started_utc_ms, entry.entry.ended_utc_ms);
    if let Some((day_start, day_end)) = timeline_view::selected_day_bounds(start, 0) {
        let mut state = ui_state.borrow_mut();
        let identity = entry.entry.identity.as_deref().unwrap_or_default();
        let label = format!(
            "{} {}–{}",
            app_icon::display_name(identity, &entry.entry.name),
            clock(start),
            clock(end)
        );
        let saved = state
            .origin
            .take()
            .unwrap_or_else(|| RangeOrigin::of(&state));
        state.origin = Some(RangeOrigin { label, ..saved });
        state.horizon_started_utc_ms = day_start;
        state.horizon_ended_utc_ms = day_end;
        state.calendar_day = Some(day_start);
        state.range_started_utc_ms = start;
        state.range_ended_utc_ms = end.max(start + 1);
        state.follow_now = false;
        state.selected_identity = entry.entry.identity.clone();
    }
    if let Err(error) = refresh_timeline(window, storage, ui_state) {
        show_failure(window, tr!("刷新失败：{}", error_text(&error)));
    }
}

pub fn install(
    window: &AppWindow,
    storage: Arc<Mutex<Storage>>,
    ui_state: Rc<RefCell<UiState>>,
    state: Rc<RefCell<HistoryState>>,
) {
    let timeline = window.global::<TimelineState>();
    {
        let weak = window.as_weak();
        let storage = Arc::clone(&storage);
        let state = Rc::clone(&state);
        timeline.on_viewport_changed(move || {
            if let Some(window) = weak.upgrade() {
                paging::viewport(&window, &storage, &state);
            }
        });
    }
    {
        let weak = window.as_weak();
        let storage = Arc::clone(&storage);
        let state = Rc::clone(&state);
        timeline.on_data_ready(move || {
            if let Some(window) = weak.upgrade()
                && let Err(error) = paging::refresh(&window, &storage, &state)
            {
                show_read_failure(
                    &window,
                    &storage,
                    tr!("读取历史失败：{}", error_text(&error)),
                );
            }
        });
    }
    {
        let weak = window.as_weak();
        let storage = Arc::clone(&storage);
        let state = Rc::clone(&state);
        timeline.on_load_more(move || {
            if let Some(window) = weak.upgrade() {
                paging::more(&window, &storage, &state);
            }
        });
    }
    {
        let weak = window.as_weak();
        let storage = Arc::clone(&storage);
        let state = Rc::clone(&state);
        timeline.on_search(move |query| {
            if let Some(window) = weak.upgrade() {
                paging::search(&window, &storage, &state, &query);
            }
        });
    }
    {
        let weak = window.as_weak();
        let storage = Arc::clone(&storage);
        let state = Rc::clone(&state);
        timeline.on_select(move |key| {
            if let Some(window) = weak.upgrade() {
                select(&window, &storage, &state, &key);
            }
        });
    }
    {
        let weak = window.as_weak();
        let state = Rc::clone(&state);
        timeline.on_detail_ready(move || {
            let Some(window) = weak.upgrade() else {
                return;
            };
            let mut s = state.borrow_mut();
            let Some((entry, receiver)) = s.detail_job.take() else {
                return;
            };
            let result = match receiver.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) => {
                    s.detail_job = Some((entry, receiver));
                    return;
                }
                Err(mpsc::TryRecvError::Disconnected) => return,
            };
            if s.selected.as_deref() != Some(entry.key.as_str()) {
                return;
            }
            match result {
                Ok(span) => {
                    show_detail(&window, &entry, &span);
                    s.detail = Some((entry, span));
                }
                Err(error) => {
                    let timeline = window.global::<TimelineState>();
                    timeline.set_detail_loading(false);
                    timeline.set_detail_note(tr!("读取各应用的时间失败：{}", error).into());
                }
            }
        });
    }
    {
        let weak = window.as_weak();
        let storage = Arc::clone(&storage);
        let state = Rc::clone(&state);
        timeline.on_step(move |delta| {
            let Some(window) = weak.upgrade() else {
                return;
            };
            let timeline = window.global::<TimelineState>();
            let Some((key, top, height)) = paging::step(&state.borrow(), delta) else {
                return;
            };
            select(&window, &storage, &state, &key);
            // Keep the row in view, below the pinned day header.
            let scroll = -timeline.get_scroll();
            let visible = timeline.get_visible_height();
            let next = if top - DAY_HEIGHT < scroll {
                top - DAY_HEIGHT
            } else if top + height > scroll + visible {
                top + height - visible + 8.0
            } else {
                scroll
            };
            if next != scroll {
                timeline.set_scroll(-next.max(0.0));
            }
        });
    }
    {
        let weak = window.as_weak();
        let state = Rc::clone(&state);
        timeline.on_close(move || {
            let mut s = state.borrow_mut();
            s.selected = None;
            s.detail_job = None;
            if let Some(window) = weak.upgrade() {
                let timeline = window.global::<TimelineState>();
                timeline.set_detail_open(false);
                timeline.set_selected(SharedString::new());
            }
        });
    }
    {
        let weak = window.as_weak();
        let storage = Arc::clone(&storage);
        let state = Rc::clone(&state);
        timeline.on_jump(move |date| {
            let Some(window) = weak.upgrade() else {
                return;
            };
            let Ok(date) = NaiveDate::parse_from_str(date.trim(), "%Y-%m-%d") else {
                show_failure(&window, tr!("请输入有效日期，格式为 YYYY-MM-DD"));
                return;
            };
            let offset = (Local::now().date_naive() - date).num_days();
            if offset < 0 {
                show_failure(&window, tr!("日期不能晚于今天"));
                return;
            }
            let s = state.borrow();
            if offset as i32 > s.horizon {
                show_failure(&window, tr!("这一天早于最早的记录"));
                return;
            }
            drop(s);
            paging::jump(&window, &storage, &state, offset as i32);
        });
    }
    // Actions on an activity, from its row or the detail pane, act on its span.
    {
        let weak = window.as_weak();
        let storage = Arc::clone(&storage);
        let state = Rc::clone(&state);
        let ui_state = Rc::clone(&ui_state);
        timeline.on_act(move |key, action| {
            let Some(window) = weak.upgrade() else {
                return;
            };
            let Some(entry) = find(&state.borrow(), &key) else {
                return;
            };
            match action {
                ItemAction::View => {
                    focus_range(&window, &storage, &ui_state, &entry);
                    window
                        .global::<ShellState>()
                        .invoke_navigate(Page::Snapshots);
                }
                ItemAction::Rules => {
                    // The rules page follows the selected application.
                    ui_state.borrow_mut().selected_identity = entry.entry.identity.clone();
                }
                ItemAction::StopRecording
                | ItemAction::DeleteHistory
                | ItemAction::DeleteStretch => {
                    let Some(identity) = &entry.entry.identity else {
                        return;
                    };
                    if action == ItemAction::DeleteStretch {
                        crate::collection_ui::offer_stretch(
                            entry.entry.started_utc_ms,
                            entry.entry.ended_utc_ms,
                        );
                    }
                    window
                        .global::<crate::CollectionState>()
                        .invoke_app_menu(identity.into(), action);
                }
            }
        });
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use timelens_storage::{TimelineApplication, TimelineSegment};

    #[test]
    fn a_name_that_comes_in_keeps_the_detail_as_it_was_read() {
        let drawn = crate::window_tests::Drawn::new();
        let window = &drawn.window;
        let timeline = window.global::<TimelineState>();
        let mut span = history_fixture(1_700_001_500_000);
        let grown = history_fixture(span.range_ended_utc_ms + 600_000);
        let date = Local::now().date_naive();
        let last = |day: &Day| Arc::clone(day.entries.last().unwrap());
        let entry = last(&build_day(0, date, &span, None));
        let today = build_day(0, date, &grown, None);
        let now = last(&today);
        assert_eq!(entry.key, now.key);
        assert!(now.entry.duration_ms > entry.entry.duration_ms);
        span.applications[0].focused_ms = entry.entry.duration_ms;
        show_detail(window, &now, &span);
        let wrong = timeline.get_detail_note();
        show_detail(window, &entry, &span);
        let read = timeline.get_detail_note();
        assert_ne!(read, wrong);

        let directory = tempfile::tempdir().unwrap();
        let storage = Arc::new(Mutex::new(Storage::open(directory.path()).unwrap()));
        let mut state = HistoryState::new();
        state.days.insert(0, Arc::new(today));
        state.loaded = 0;
        state.selected = Some(entry.key.clone());
        state.detail = Some((entry, span));
        names_arrived(window, &storage, &Rc::new(RefCell::new(state)), false);
        assert_eq!(timeline.get_detail_note(), read);
    }

    pub(crate) fn history_fixture(end: i64) -> TimelineSnapshot {
        let start = 1_700_000_000_000;
        let spans = [(start, start + 300_000), (start + 900_000, end)];
        TimelineSnapshot {
            range_started_utc_ms: start,
            range_ended_utc_ms: end,
            applications: vec![TimelineApplication {
                identity: "fixture".into(),
                display_name: "Fixture".into(),
                opened_ms: 0,
                displayed_ms: 0,
                focused_ms: 0,
                background_ms: 0,
                window_count: 0,
                keyboard_count: 0,
                left_click_count: 0,
                middle_click_count: 0,
                right_click_count: 0,
                windows: vec![].into(),
                segments: spans
                    .into_iter()
                    .map(|(began, ended)| TimelineSegment {
                        started_utc_ms: began,
                        ended_utc_ms: ended,
                        displayed: true,
                        focused: true,
                        inferred_tray: false,
                    })
                    .collect(),
            }],
            joined_focus_ms: None,
            keyboard_count: 0,
            left_click_count: 0,
            middle_click_count: 0,
            right_click_count: 0,
            recent_input_minutes: Default::default(),
            monitoring_gaps: vec![],
        }
    }

    #[test]
    fn completed_history_prefix_and_live_tail_match_a_full_rebuild() {
        let first = history_fixture(1_700_001_500_000);
        let date = Local
            .timestamp_millis_opt(first.range_started_utc_ms)
            .single()
            .unwrap()
            .date_naive();
        let day = build_day(0, date, &first, None);
        let next = history_fixture(first.range_ended_utc_ms + 60_000);
        assert_eq!(earliest_change(&first, &next), first.range_ended_utc_ms);
        let cached = build_day(0, date, &next, Some(&day));
        let full = build_day(0, date, &next, None);
        assert_eq!(
            cached
                .entries
                .iter()
                .map(|e| (&e.key, &e.entry, &e.participants))
                .collect::<Vec<_>>(),
            full.entries
                .iter()
                .map(|e| (&e.key, &e.entry, &e.participants))
                .collect::<Vec<_>>()
        );
        assert_eq!(cached.focus_ms, full.focus_ms);
    }

    #[test]
    fn late_changes_and_renames_rebuild_the_affected_history_prefix() {
        let first = history_fixture(1_700_001_500_000);
        let date = Local
            .timestamp_millis_opt(first.range_started_utc_ms)
            .single()
            .unwrap()
            .date_naive();
        let day = build_day(0, date, &first, None);
        let mut next = history_fixture(first.range_ended_utc_ms + 60_000);
        next.applications[0].segments[0].focused = false;
        next.applications[0].display_name = "Updated".into();
        assert_eq!(earliest_change(&first, &next), first.range_started_utc_ms);
        let cached = build_day(0, date, &next, Some(&day));
        let full = build_day(0, date, &next, None);
        assert_eq!(
            cached.entries.iter().map(|e| &e.entry).collect::<Vec<_>>(),
            full.entries.iter().map(|e| &e.entry).collect::<Vec<_>>()
        );
    }

    fn row(key: &str, title: &str) -> HistoryItem {
        HistoryItem {
            key: key.into(),
            title: title.into(),
            height: 10.0,
            ..Default::default()
        }
    }

    fn keys(model: &VecModel<HistoryItem>) -> Vec<String> {
        model.iter().map(|item| item.key.to_string()).collect()
    }

    #[test]
    fn rebuilt_rows_without_icons_or_new_lists_count_as_unchanged() {
        let built = || HistoryItem {
            stack: ModelRc::new(VecModel::from(vec![StackApp {
                name: "Edge".into(),
                ..Default::default()
            }])),
            shares: ModelRc::new(VecModel::from(vec![ShareSlice {
                ratio: 1.0,
                ..Default::default()
            }])),
            ..row("a", "A")
        };
        assert!(same_item(&built(), &built()));
        assert!(!same_item(&built(), &row("a", "A")));
        assert!(!same_item(&built(), &HistoryItem { more: 1, ..built() }));
    }

    #[test]
    fn patch_inserts_earlier_days_above_and_new_rows_below_in_place() {
        let model = VecModel::from(vec![row("end", ""), row("a", "A"), row("b", "B")]);
        // An earlier day arrives above, today's last row changes and grows.
        patch(
            &model,
            vec![
                row("end", ""),
                row("x", "X"),
                row("y", "Y"),
                row("a", "A"),
                row("b", "B, longer"),
                row("c", "C"),
            ],
        );
        assert_eq!(keys(&model), ["end", "x", "y", "a", "b", "c"]);
        assert_eq!(model.row_data(4).unwrap().title, "B, longer");
        // The row that was second now starts two rows lower.
        let tops = row_tops(model.iter());
        assert_eq!((tops[3].0.as_str(), tops[3].1), ("a", 30.0));

        patch(&model, vec![row("end", ""), row("c", "C")]);
        assert_eq!(keys(&model), ["end", "c"]);
        patch(&model, Vec::new());
        assert_eq!(model.row_count(), 0);
    }

    #[test]
    fn segment_lookup_finds_the_stretch_under_each_step_and_prefers_focus() {
        let segment = |offset: f32, width: f32, kind: i32| SegmentRow {
            offset,
            width,
            kind,
            tint: Default::default(),
        };
        // Focused for the first quarter, shown until half, closed after.
        let lookup = segment_lookup(&[
            segment(0.0, 0.25, 2),
            segment(0.25, 0.25, 1),
            segment(0.2, 0.1, 0),
        ]);
        assert_eq!(lookup.len(), LOOKUP_STEPS);
        assert_eq!(lookup[0], 0);
        assert_eq!(lookup[LOOKUP_STEPS / 4 - 1], 0);
        assert_eq!(lookup[LOOKUP_STEPS / 4 + 1], 1);
        assert_eq!(lookup[LOOKUP_STEPS / 2 + 1], -1);
        assert_eq!(lookup[LOOKUP_STEPS - 1], -1);
        assert!(segment_lookup(&[]).iter().all(|&index| index == -1));
    }
}
