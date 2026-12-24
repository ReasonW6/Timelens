//! A pause that ends by itself. When it ends is kept beside the theme choice,
//! outside the dataset, so it survives a restart.
use crate::i18n::{tr, trn};
use std::{
    cell::{Cell, RefCell},
    fs,
    io::Write,
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    time::Duration,
};

use chrono::{Local, TimeZone};
use slint::{ComponentHandle, Timer, TimerMode};

use crate::{AppWindow, CollectionAction, CollectionState};

pub const FILE: &str = "pause-until.txt";
/// Where a new time is written before it replaces the other.
pub const NEXT_FILE: &str = "pause-until.next";

/// Minutes passed to `pause-for` that mean "until tomorrow" and "until resumed".
const UNTIL_TOMORROW: i32 = -2;
const UNTIL_RESUMED: i32 = -1;
/// How long to wait before trying an automatic resume again after it failed.
const RETRY_MS: i64 = 30_000;

fn load(control: &Path) -> Option<i64> {
    fs::read_to_string(control.join(FILE))
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Keeps when the pause ends. It replaces the file whole, so one cut short
/// leaves the time kept before.
fn save(control: &Path, until: Option<i64>) -> std::io::Result<()> {
    let path = control.join(FILE);
    let Some(until) = until else {
        return match fs::remove_file(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            removed => removed,
        };
    };
    fs::create_dir_all(control)?;
    let next = control.join(NEXT_FILE);
    let mut file = fs::File::create(&next)?;
    file.write_all(until.to_string().as_bytes())?;
    file.sync_all()?;
    drop(file);
    fs::rename(next, path)
}

/// How long the words for a pause that ends at `until` stay as they are: they
/// count minutes, and name the day.
fn next_look(until: i64, now_ms: i64) -> Duration {
    let left = until.saturating_sub(now_ms);
    let to_next_minute = left.rem_euclid(60_000);
    if left <= 0 {
        // Over, but resuming waits for other work or failed.
        Duration::from_secs(1)
    } else if to_next_minute == 0 {
        Duration::from_secs(60)
    } else {
        Duration::from_millis(to_next_minute as u64)
    }
}

thread_local! {
    /// Why the end of the pause under way could not be kept.
    static UNSAVED: Cell<Option<String>> = const { Cell::new(None) };
    static TIMER: RefCell<Weak<Timer>> = const { RefCell::new(Weak::new()) };
}

/// What to say now that a pause is there whose end could not be kept.
pub(crate) fn take_unsaved_end() -> Option<String> {
    UNSAVED.take().map(|error| {
        tr!(
            "已暂停记录，但没能保存自动继续的时间，重新启动 Timelens 后不会自动继续：{}",
            error
        )
    })
}

/// Looks at the pause at once, as after pausing or resuming by hand.
pub(crate) fn look_again() {
    if let Some(timer) = TIMER.with(|timer| timer.borrow().upgrade())
        && timer.running()
    {
        timer.set_interval(Duration::from_millis(1));
    }
}

/// When a pause chosen now ends, in UTC milliseconds; `None` lasts until resumed.
fn ends(minutes: i32, now_ms: i64) -> Option<i64> {
    match minutes {
        UNTIL_TOMORROW => {
            let now = Local.timestamp_millis_opt(now_ms).single()?;
            let midnight = now.date_naive().succ_opt()?.and_hms_opt(0, 0, 0)?;
            Some(
                Local
                    .from_local_datetime(&midnight)
                    .earliest()?
                    .timestamp_millis(),
            )
        }
        UNTIL_RESUMED => None,
        minutes => Some(now_ms + i64::from(minutes.max(1)) * 60_000),
    }
}

/// How the sidebar and tray say when recording resumes.
pub fn resume_label(until: i64, now_ms: i64) -> String {
    let left = (until - now_ms).max(0);
    if left <= 60 * 60_000 {
        let minutes = ((left + 59_999) / 60_000).max(1);
        return trn!(minutes, "还剩 {} 分钟", minutes);
    }
    let (Some(end), Some(now)) = (
        Local.timestamp_millis_opt(until).single(),
        Local.timestamp_millis_opt(now_ms).single(),
    ) else {
        return String::new();
    };
    if end.date_naive() == now.date_naive() {
        tr!("{} 自动继续", end.format("%H:%M"))
    } else {
        tr!("明天 {} 自动继续", end.format("%H:%M"))
    }
}

/// Wires `CollectionState.pause-for` and resumes recording when a pause ends.
/// The countdown only runs while a timed pause is set, once a minute.
pub fn install(window: &AppWindow, control: PathBuf) -> Rc<Timer> {
    let until = Rc::new(Cell::new(load(&control)));
    let timer = Rc::new(Timer::default());

    let weak = window.as_weak();
    let chosen = Rc::clone(&until);
    let chosen_control = control.clone();
    let countdown = Rc::clone(&timer);
    window
        .global::<CollectionState>()
        .on_pause_for(move |minutes| {
            let Some(window) = weak.upgrade() else {
                return;
            };
            let state = window.global::<CollectionState>();
            if state.get_busy() {
                return;
            }
            let end = ends(minutes, crate::unix_time_ms());
            chosen.set(end);
            if let Err(error) = save(&chosen_control, end) {
                // Told once the pause is there, or that would take its place.
                UNSAVED.set(Some(error.to_string()));
            }
            state.set_paused(true);
            state.invoke_action(CollectionAction::SetPaused);
            if end.is_some() {
                countdown.set_interval(Duration::from_millis(1));
                countdown.restart();
            }
        });

    TIMER.with(|kept| *kept.borrow_mut() = Rc::downgrade(&timer));
    let paused = until.get().is_some();
    let weak = window.as_weak();
    let ticking = Rc::downgrade(&timer);
    timer.start(TimerMode::Repeated, Duration::from_secs(1), move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let state = window.global::<CollectionState>();
        let now = crate::unix_time_ms();
        let label = match until.get() {
            // Resumed by hand, or the pause failed and was rolled back.
            Some(_) if !state.get_paused() && !state.get_busy() => {
                until.set(None);
                // Left behind, a time that has passed only resumes what runs.
                if let Err(error) = save(&control, None) {
                    eprintln!("the end of the last pause could not be removed: {error}");
                }
                String::new()
            }
            // The deadline is kept until the resume is seen to succeed: a
            // failed update is rolled back to paused and retried a little later.
            Some(end) if end <= now && state.get_paused() && !state.get_busy() => {
                until.set(Some(now + RETRY_MS));
                state.set_paused(false);
                state.invoke_action(CollectionAction::SetPaused);
                String::new()
            }
            Some(end) => resume_label(end, now),
            None => String::new(),
        };
        if state.get_resume_label() != label.as_str() {
            state.set_resume_label(label.into());
        }
        if let Some(timer) = ticking.upgrade() {
            match until.get() {
                Some(end) => timer.set_interval(next_look(end, crate::unix_time_ms())),
                None => timer.stop(),
            }
        }
    });
    if !paused {
        timer.stop();
    }
    timer
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_end_of_a_pause_is_replaced_whole_and_a_failure_is_told() {
        let directory = tempfile::tempdir().unwrap();
        let control = directory.path().join("control");
        save(&control, None).unwrap();
        save(&control, Some(5)).unwrap();
        save(&control, Some(7)).unwrap();
        assert_eq!(load(&control), Some(7));
        assert_eq!(fs::read_dir(&control).unwrap().count(), 1);
        // Something in the way of the new file: the old time stays.
        fs::create_dir(control.join(NEXT_FILE)).unwrap();
        assert!(save(&control, Some(9)).is_err());
        assert_eq!(load(&control), Some(7));
        save(&control, None).unwrap();
        assert_eq!(load(&control), None);
    }

    #[test]
    fn an_end_that_was_not_kept_is_told_after_the_pause() {
        let drawn = crate::window_tests::Drawn::new();
        let directory = tempfile::tempdir().unwrap();
        let blocked = directory.path().join(NEXT_FILE);
        fs::create_dir(&blocked).unwrap();
        let _timer = install(&drawn.window, directory.path().to_owned());
        let state = drawn.window.global::<CollectionState>();
        let told = Rc::new(RefCell::new(Vec::new()));
        let seen = Rc::clone(&told);
        // Where the action's result is shown, the pause has been set.
        state.on_action(move |_| seen.borrow_mut().push(take_unsaved_end()));
        state.invoke_pause_for(15);
        assert!(matches!(told.borrow().as_slice(), [Some(_)]));
        assert!(state.get_paused());
        fs::remove_dir(blocked).unwrap();
        state.invoke_pause_for(15);
        assert_eq!(told.borrow()[1], None);
    }

    #[test]
    fn the_countdown_looks_again_when_its_words_change() {
        let now = 1_700_000_000_000;
        for left in [15 * 60_000, 15 * 60_000 - 1, 60_001, 60_000, 20_000] {
            let wait = next_look(now + left, now).as_millis() as i64;
            assert!((1..=60_000).contains(&wait), "{wait}");
            let after = now + wait;
            if after < now + left {
                assert_ne!(
                    resume_label(now + left, after + 1),
                    resume_label(now + left, now)
                );
                assert_eq!(
                    resume_label(now + left, after - 1),
                    resume_label(now + left, now)
                );
            }
        }
        assert_eq!(next_look(now - 5, now), Duration::from_secs(1));
    }

    #[test]
    fn short_pauses_count_down_in_minutes() {
        let now = 1_700_000_000_000;
        assert_eq!(ends(15, now), Some(now + 15 * 60_000));
        assert_eq!(ends(UNTIL_RESUMED, now), None);
        assert_eq!(resume_label(now + 15 * 60_000, now), "还剩 15 分钟");
        assert_eq!(resume_label(now + 30_000, now), "还剩 1 分钟");
        assert!(ends(UNTIL_TOMORROW, now).is_some_and(|end| end > now));
    }
}
