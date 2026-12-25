//! Live input previews for the core's screen: the attributed input counted so
//! far in the minute not sealed yet. They go straight to the core and never
//! through the spool or into the log, so nothing finer than a sealed minute is
//! ever kept, and only while the core answers that it shows them. Which keys
//! were pressed goes along only while the core answers that it shows that too
//! (ticket 20). Whether it does is asked with a preview that counts nothing.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use timelens_ipc::{LiveAnswer, LiveInput, run_client_live_input};

/// While the core shows input live, the collection loop wakes this often.
pub const WAKE_INTERVAL: Duration = Duration::from_millis(250);
/// While it does not, it is asked again at most this often, and only on input.
const ASK_INTERVAL: Duration = Duration::from_secs(3);

pub struct LivePreview {
    sender: mpsc::Sender<LiveInput>,
    wanted: Arc<AtomicBool>,
    keys: Arc<AtomicBool>,
    /// The input offered last, and whether it was sent or only asked about.
    last: Option<(LiveInput, bool)>,
    asked: Option<Instant>,
}

impl LivePreview {
    pub fn spawn(pipe_name: String, core_names: &'static [&'static str]) -> Self {
        let (sender, receiver) = mpsc::channel::<LiveInput>();
        let wanted = Arc::new(AtomicBool::new(false));
        let keys = Arc::new(AtomicBool::new(false));
        let (shown, keys_shown) = (wanted.clone(), keys.clone());
        thread::spawn(move || {
            while let Ok(mut input) = receiver.recv() {
                // Only the newest preview matters.
                while let Ok(newer) = receiver.try_recv() {
                    input = newer;
                }
                // A core that does not answer shows nothing.
                let answer =
                    run_client_live_input(&pipe_name, core_names, &input).unwrap_or_default();
                let LiveAnswer { more, keys } = answer;
                shown.store(more, Ordering::Relaxed);
                keys_shown.store(more && keys, Ordering::Relaxed);
            }
        });
        Self {
            sender,
            wanted,
            keys,
            last: None,
            asked: None,
        }
    }

    pub fn wanted(&self) -> bool {
        self.wanted.load(Ordering::Relaxed)
    }

    /// Whether previews should say which keys are pressed.
    pub fn keys(&self) -> bool {
        self.keys.load(Ordering::Relaxed)
    }

    /// Whether a changed preview would be sent now.
    pub fn due(&self) -> bool {
        self.wanted() || self.asked.is_none_or(|at| at.elapsed() >= ASK_INTERVAL)
    }

    pub fn offer(&mut self, input: LiveInput) {
        if !self.due() {
            return;
        }
        let offered = (input, self.wanted());
        if self.last.as_ref() == Some(&offered) {
            return;
        }
        self.asked = Some(Instant::now());
        let (input, wanted) = &offered;
        let _ = self.sender.send(if *wanted {
            input.clone()
        } else {
            question(input)
        });
        self.last = Some(offered);
    }
}

/// Asks whether the core shows previews, with nothing in it that it would show.
fn question(input: &LiveInput) -> LiveInput {
    LiveInput {
        minute_started_at_utc_ms: input.minute_started_at_utc_ms,
        local_date: input.local_date.clone(),
        probe: true,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_go_out_only_once_the_core_wants_them() {
        let (sender, sent) = mpsc::channel();
        let mut live = LivePreview {
            sender,
            wanted: Arc::default(),
            keys: Arc::default(),
            last: None,
            asked: None,
        };
        let input = LiveInput {
            minute_started_at_utc_ms: 60_000,
            local_date: "2026-12-24".into(),
            keyboard_count: 3,
            left_click_count: 1,
            ..Default::default()
        };
        live.offer(input.clone());
        assert_eq!(sent.try_recv().unwrap(), question(&input));
        assert_eq!(question(&input).keyboard_count, 0);
        // Asked again no sooner than the interval, and never without new input.
        live.offer(LiveInput {
            keyboard_count: 4,
            ..input.clone()
        });
        live.asked = None;
        live.offer(input.clone());
        assert!(sent.try_recv().is_err());
        // The same input goes out in full as soon as it is wanted, and once.
        live.wanted.store(true, Ordering::Relaxed);
        live.offer(input.clone());
        live.offer(input.clone());
        assert_eq!(sent.try_iter().collect::<Vec<_>>(), [input]);
    }
}
