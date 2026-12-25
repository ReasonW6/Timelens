//! Datasets and collector events the tests of several modules share.
use timelens_ipc::{
    CollectorEvent, EventBatch, IdentitySource, WindowObservation, WindowTransition,
    WindowTransitionKind, collector_event,
};

use super::Storage;

/// A dataset holding one editor window open from 1000 to 6000.
pub(crate) fn storage() -> (tempfile::TempDir, Storage) {
    let dir = tempfile::tempdir().unwrap();
    let storage = Storage::open(dir.path()).unwrap();
    let event = |time, kind| CollectorEvent {
        observed_at_utc_ms: time,
        monotonic_ms: time as u64,
        body: Some(collector_event::Body::WindowTransition(WindowTransition {
            kind: kind as i32,
            window: Some(WindowObservation {
                window_id: 1,
                process_id: 2,
                process_started_at_100ns: 3,
                application_identity: "path:c:\\private\\editor.exe".into(),
                identity_source: IdentitySource::ExecutablePath as i32,
                executable_path: Some("C:\\private\\editor.exe".into()),
                app_user_model_id: None,
                package_identity: None,
                displayed: true,
                focused: true,
                on_current_virtual_desktop: Some(true),
                virtual_desktop_id: None,
            }),
        })),
    };
    storage
        .ingest()
        .event_batch(&EventBatch {
            collector_run_id: vec![1; 16],
            first_sequence: 1,
            events: vec![
                event(1000, WindowTransitionKind::Opened),
                event(6000, WindowTransitionKind::Closed),
            ],
        })
        .unwrap();
    (dir, storage)
}

/// Fails unless `sql` finds its rows through indexes, `through` among them,
/// without a pass over any table or whole index. The identities a query is
/// narrowed to come from a JSON array, which is read whole.
pub(crate) fn assert_reads_through(storage: &Storage, sql: &str, through: &[&str]) {
    // The plan does not depend on the parameters, so they stay unbound.
    let plan = storage
        .connection
        .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .unwrap()
        .raw_query()
        .mapped(|row| row.get::<_, String>(3))
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert!(
        plan.iter().all(|step| !step.starts_with("SCAN")
            || step.starts_with("SCAN json_each")
            || step.starts_with("SCAN (subquery")
            || step == "SCAN CONSTANT ROW"),
        "{sql}\n{plan:#?}"
    );
    for index in through {
        assert!(
            plan.iter()
                .any(|step| step.starts_with("SEARCH") && step.contains(index)),
            "{index} is not searched by {sql}\n{plan:#?}"
        );
    }
}

pub(crate) fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

pub(crate) fn window_event(
    kind: WindowTransitionKind,
    observed_at_utc_ms: i64,
    monotonic_ms: u64,
    displayed: bool,
    focused: bool,
) -> CollectorEvent {
    CollectorEvent {
        observed_at_utc_ms,
        monotonic_ms,
        body: Some(collector_event::Body::WindowTransition(WindowTransition {
            kind: kind as i32,
            window: Some(WindowObservation {
                window_id: 100,
                process_id: 200,
                process_started_at_100ns: 300,
                application_identity: "path:c:\\apps\\private-marker.exe".to_owned(),
                identity_source: IdentitySource::ExecutablePath as i32,
                executable_path: Some(r"C:\Apps\private-marker.exe".to_owned()),
                app_user_model_id: None,
                package_identity: None,
                displayed,
                focused,
                on_current_virtual_desktop: Some(true),
                virtual_desktop_id: Some("desktop-one".to_owned()),
            }),
        })),
    }
}

pub(crate) fn event_batch(
    run_byte: u8,
    first_sequence: u64,
    events: Vec<CollectorEvent>,
) -> EventBatch {
    EventBatch {
        collector_run_id: vec![run_byte; 16],
        first_sequence,
        events,
    }
}
