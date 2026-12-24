//! What the UI thread keeps between callbacks: the shared range, the
//! statistics totals and the snapshot list.

use std::{
    sync::{Arc, mpsc},
    time::Instant,
};

use anyhow::Result;
use timelens_storage::{CoverageGap, SnapshotSlot, TimelineSnapshot};

use crate::{StatusKind, unix_time_ms};

pub(crate) struct ActionStatus {
    pub(crate) kind: StatusKind,
    pub(crate) message: String,
    pub(crate) refresh: bool,
}

#[derive(Default)]
pub(crate) struct SnapshotUiState {
    pub(crate) slots: Vec<SnapshotSlot>,
    pub(crate) selected_slot_id: Option<i64>,
    /// Images ticked to delete, and the one ticked last, where a Shift span starts.
    pub(crate) checked: std::collections::BTreeSet<i64>,
    pub(crate) anchor: Option<i64>,
    /// The first and last snapshot the grid shows.
    pub(crate) visible: Option<(usize, usize)>,
    /// For each listed slot, the stretch of identical omissions it stands for:
    /// first and last slot start, and how many.
    pub(crate) spans: Vec<(i64, i64, usize)>,
    /// The range listed, to leave selecting when it changes.
    pub(crate) range: Option<(i64, i64)>,
    /// A slot to select once listed, such as one just captured.
    pub(crate) pending_select: Option<i64>,
}

impl SnapshotUiState {
    /// Forgets what was listed, but not where the grid is scrolled: it stays
    /// there and says so only once that changes.
    pub(crate) fn forget_listed(&mut self) {
        *self = Self {
            visible: self.visible,
            ..Self::default()
        };
    }
}

pub(crate) struct UiState {
    pub(crate) horizon_started_utc_ms: i64,
    pub(crate) horizon_ended_utc_ms: i64,
    pub(crate) range_started_utc_ms: i64,
    pub(crate) range_ended_utc_ms: i64,
    pub(crate) selected_identity: Option<String>,
    pub(crate) application_identities: Vec<String>,
    pub(crate) follow_now: bool,
    pub(crate) calendar_day: Option<i64>,
    pub(crate) apps: AppsState,
    /// The range the pages had before the timeline pointed them at an
    /// activity, and that activity in words.
    pub(crate) origin: Option<RangeOrigin>,
}

impl UiState {
    pub(crate) fn recent_hours(hours: i64) -> Self {
        let ended = unix_time_ms();
        let started = ended.saturating_sub(hours * 3_600_000);
        Self {
            horizon_started_utc_ms: started,
            horizon_ended_utc_ms: ended,
            range_started_utc_ms: started,
            range_ended_utc_ms: ended,
            selected_identity: None,
            application_identities: Vec::new(),
            follow_now: true,
            calendar_day: None,
            apps: AppsState::default(),
            origin: None,
        }
    }
}

#[derive(Clone)]
pub(crate) struct RangeOrigin {
    pub(crate) label: String,
    pub(crate) horizon_started_utc_ms: i64,
    pub(crate) horizon_ended_utc_ms: i64,
    pub(crate) range_started_utc_ms: i64,
    pub(crate) range_ended_utc_ms: i64,
    pub(crate) selected_identity: Option<String>,
    pub(crate) follow_now: bool,
    pub(crate) calendar_day: Option<i64>,
}

impl RangeOrigin {
    pub(crate) fn of(state: &UiState) -> Self {
        Self {
            label: String::new(),
            horizon_started_utc_ms: state.horizon_started_utc_ms,
            horizon_ended_utc_ms: state.horizon_ended_utc_ms,
            range_started_utc_ms: state.range_started_utc_ms,
            range_ended_utc_ms: state.range_ended_utc_ms,
            selected_identity: state.selected_identity.clone(),
            follow_now: state.follow_now,
            calendar_day: state.calendar_day,
        }
    }

    pub(crate) fn restore(self, state: &mut UiState) {
        state.horizon_started_utc_ms = self.horizon_started_utc_ms;
        state.horizon_ended_utc_ms = self.horizon_ended_utc_ms;
        state.range_started_utc_ms = self.range_started_utc_ms;
        state.range_ended_utc_ms = self.range_ended_utc_ms;
        state.selected_identity = self.selected_identity;
        state.follow_now = self.follow_now;
        state.calendar_day = self.calendar_day;
    }
}

/// What the application totals cover: all records, the shared range by its
/// start and planned end, or a recent stretch by its length, which moves with
/// the clock.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum AppsScope {
    All,
    Range(i64, i64),
    Recent(i64),
}

/// The application totals, gathered off the UI thread: all records can take a
/// while to total, and storage stays locked meanwhile.
#[derive(Default)]
pub(crate) struct AppsState {
    /// When the totals were last requested and for which scope; `None`
    /// requests them again.
    pub(crate) requested: Option<(AppsScope, Instant)>,
    pub(crate) pending: Option<(AppsScope, mpsc::Receiver<Result<GatheredApps>>)>,
    /// The totals on screen, kept to show another selection without a reload.
    pub(crate) shown: Option<(AppsScope, Arc<TimelineSnapshot>)>,
    /// The history generation these totals belong to; a merge changes it.
    pub(crate) generation: u64,
}

/// A range's length, the time observed in it and every gap in its data.
pub(crate) type Coverage = (i64, u64, Vec<CoverageGap>);

/// Gathered totals, with their range's coverage where they have one.
pub(crate) type GatheredApps = (Arc<TimelineSnapshot>, Option<Coverage>);
