//! What time a routine cleanup goes by when the system clock may be wrong.
//!
//! What a cleanup deletes is gone, and a computer left off for weeks looks the same
//! as a clock set weeks ahead. So a cleanup goes by the clock only while the clock
//! keeps in step with the time of the last cleanup that could trust it:
//!
//! | The clock | What is kept for days expires by |
//! |---|---|
//! | in step | the clock |
//! | ahead | the trusted time and a day, and a day more each hour, up to the clock |
//! | behind | the clock, which deletes nothing more |
//! | has kept to a new time for a day | the clock, now trusted |
//! | jumps again before that | as ahead or behind, with the day starting over |
//! | goes back to the trusted time | the clock, as if nothing had happened |
//! | jumped while the computer slept or was off for over a day | as ahead or behind |
//!
//! While the app runs, the time since the computer started tells whether the clock
//! kept going or was set. For time asleep it tells nothing: on waking, Windows takes
//! the time from the hardware clock and moves the time since the start on by the same
//! amount, so when that clock is wrong, both are. `QueryInterruptTime` is moved like
//! this too, as may be `QueryPerformanceCounter` and with it `Instant`, depending on
//! the computer; `QueryUnbiasedInterruptTime` is not, but leaves sleep out and cannot
//! say how long it was.
//!
//! Awake, the app reads the clock at least every hour. So more than a day between two
//! readings was sleep, and is taken like a restart, after which only what the clock
//! said before is known: a day more at most passes for time off, and a doubted time
//! that is a day old by then has held.

const DAY_MS: i64 = 86_400_000;
const HOUR_MS: i64 = 3_600_000;
/// How far a clock may be from where it should be without having been set, as when
/// it is corrected over the network.
const TOLERANCE_MS: i64 = 10 * 60_000;

/// What is known of the clock after a restart.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Readings {
    /// The last time believed.
    pub(crate) trusted: Option<i64>,
    /// What the clock first said when it was found out of step with that.
    pub(crate) doubted: Option<i64>,
}

/// What is known only while the app runs, by the time since the computer started.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Watch {
    /// When the clock was last read.
    read_at: Option<i64>,
    /// When the trusted and the doubted time were read.
    trusted_at: Option<i64>,
    doubted_at: Option<i64>,
    /// How many days past the trusted time cleanups went since the clock is ahead,
    /// and when the last of them was added.
    days: i64,
    stepped_at: Option<i64>,
}

impl Watch {
    /// Takes a reading of the clock, and says by what time things expire.
    pub(crate) fn read(&mut self, readings: &mut Readings, now: i64, uptime: i64) -> i64 {
        if self.read_at.is_some_and(|at| uptime - at > DAY_MS) {
            *self = Self::default();
        }
        self.read_at = Some(uptime);
        let trusted = *readings.trusted.get_or_insert(now);
        if in_step(trusted, self.trusted_at, now, uptime) {
            return self.trust(readings, now, uptime);
        }
        // One found on the other side of the trusted time says nothing of this one.
        let doubted = readings
            .doubted
            .filter(|doubted| (*doubted > trusted) == (now > trusted));
        match (doubted, self.doubted_at) {
            (Some(doubted), Some(at)) if in_step(doubted, Some(at), now, uptime) => {
                if uptime - at >= DAY_MS {
                    return self.trust(readings, now, uptime);
                }
            }
            (Some(doubted), None) if now >= doubted + DAY_MS => {
                // Held as far as can be told. What passed since may be time off or
                // another jump, so it is taken like any other.
                readings.trusted = Some(doubted);
                readings.doubted = None;
                return self.read(readings, now, uptime);
            }
            (Some(doubted), None) if now >= doubted - TOLERANCE_MS => {
                self.doubted_at = Some(uptime - (now - doubted).max(0));
            }
            _ => {
                if now > trusted {
                    eprintln!(
                        "the clock is {} hours ahead of the last cleanup; catching up a day at a \
                         time until it has kept to that for a day",
                        (now - trusted) / HOUR_MS
                    );
                }
                readings.doubted = Some(now);
                self.doubted_at = Some(uptime);
                self.days = 0;
            }
        }
        if now < trusted {
            return now;
        }
        if self.stepped_at.is_none_or(|at| uptime - at >= HOUR_MS) {
            self.stepped_at = Some(uptime);
            self.days += 1;
        }
        now.min(trusted.saturating_add(self.days * DAY_MS))
    }

    fn trust(&mut self, readings: &mut Readings, now: i64, uptime: i64) -> i64 {
        *readings = Readings {
            trusted: Some(now),
            doubted: None,
        };
        self.trusted_at = Some(uptime);
        self.doubted_at = None;
        self.days = 0;
        now
    }
}

/// Whether the clock is where it should be if it just kept going since `earlier`,
/// read at uptime `at`. With that unknown, up to a day may have passed.
fn in_step(earlier: i64, at: Option<i64>, now: i64, uptime: i64) -> bool {
    let (least, most) = at.map_or((0, DAY_MS), |at| (uptime - at, uptime - at + TOLERANCE_MS));
    let passed = now.saturating_sub(earlier);
    passed >= least - TOLERANCE_MS && passed <= most
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One cleanup: hours the app ran since the last, what the clock says, by what
    /// time things expire, and the time then trusted, all in hours from the first.
    /// `None` for the hours is a restart of the app.
    type Step = (Option<i64>, i64, i64, i64);

    const T: i64 = 1_700_000_000_000;

    fn check(name: &str, steps: &[Step]) {
        let mut readings = Readings::default();
        let mut watch = Watch::default();
        let mut uptime = 5 * HOUR_MS;
        for (index, &(ran, now, expiry, trusted)) in steps.iter().enumerate() {
            match ran {
                Some(hours) => uptime += hours * HOUR_MS,
                None => {
                    watch = Watch::default();
                    uptime = HOUR_MS;
                }
            }
            let got = watch.read(&mut readings, T + now * HOUR_MS, uptime);
            let hours = |time: i64| (time - T) / HOUR_MS;
            assert_eq!(
                (hours(got), hours(readings.trusted.unwrap())),
                (expiry, trusted),
                "{name}, step {index}"
            );
        }
    }

    const DAY: i64 = 24;
    const YEAR: i64 = 365 * DAY;

    #[test]
    fn a_clock_in_step_is_gone_by() {
        check(
            "running",
            &[
                (None, 0, 0, 0),
                (Some(1), 1, 1, 1),
                (Some(24), 25, 25, 25),
                (Some(24), 49, 49, 49),
            ],
        );
        check(
            "asleep overnight",
            &[(None, 0, 0, 0), (Some(12), 12, 12, 12)],
        );
        check("off overnight", &[(None, 0, 0, 0), (None, 12, 12, 12)]);
    }

    #[test]
    fn a_clock_behind_is_not_remembered_unless_it_holds() {
        check(
            "set right",
            &[
                (None, 0, 0, 0),
                (Some(1), -YEAR, -YEAR, 0),
                (Some(1), 2, 2, 2),
            ],
        );
        check(
            "set right within a day",
            &[
                (None, 0, 0, 0),
                (Some(1), -YEAR, -YEAR, 0),
                (Some(22), 23, 23, 23),
            ],
        );
        // By then it was believed, so the right time has to hold in its turn.
        check(
            "set right after more than a day",
            &[
                (None, 0, 0, 0),
                (Some(1), -YEAR, -YEAR, 0),
                (Some(24), DAY - YEAR, DAY - YEAR, DAY - YEAR),
                (Some(1), 26, 2 * DAY - YEAR, DAY - YEAR),
                (Some(24), 50, 50, 50),
            ],
        );
        check(
            "wrong at start, then set right",
            &[(None, 0, 0, 0), (None, -YEAR, -YEAR, 0), (None, 5, 5, 5)],
        );
        // Three days off, the first start of them with a wrong clock.
        check(
            "wrong at start, then days later",
            &[
                (None, 0, 0, 0),
                (None, -YEAR, -YEAR, 0),
                (None, 3 * DAY, DAY, 0),
            ],
        );
        check(
            "held for a day",
            &[
                (None, 0, 0, 0),
                (Some(1), -YEAR, -YEAR, 0),
                (Some(23), 23 - YEAR, 23 - YEAR, 0),
                (Some(1), DAY - YEAR, DAY - YEAR, DAY - YEAR),
            ],
        );
    }

    #[test]
    fn a_clock_ahead_moves_cleanups_on_a_day_an_hour_until_it_held_for_a_day() {
        check(
            "ahead for a day",
            &[
                (None, 0, 0, 0),
                (Some(1), YEAR, DAY, 0),
                (Some(0), YEAR, DAY, 0),
                (Some(1), YEAR + 1, 2 * DAY, 0),
                (Some(1), YEAR + 2, 3 * DAY, 0),
                (Some(21), YEAR + 23, 4 * DAY, 0),
                (Some(1), YEAR + DAY, YEAR + DAY, YEAR + DAY),
            ],
        );
        check(
            "less than a day ahead",
            &[(None, 0, 0, 0), (Some(1), 20, 20, 0), (Some(0), 40, 0, 0)],
        );
    }

    #[test]
    fn a_clock_that_jumps_again_starts_over() {
        check(
            "ahead twice",
            &[
                (None, 0, 0, 0),
                (Some(0), 10 * DAY, DAY, 0),
                (Some(0), 40 * DAY, 0, 0),
                (Some(1), 40 * DAY + 1, DAY, 0),
                (Some(23), 41 * DAY, 41 * DAY, 41 * DAY),
            ],
        );
        // The first of them would be a day old by the second, were it not for how
        // little time passed.
        check(
            "ahead by a day more",
            &[
                (None, 0, 0, 0),
                (Some(0), 30 * DAY, DAY, 0),
                (Some(0), 31 * DAY, 0, 0),
            ],
        );
        check(
            "behind, then ahead",
            &[
                (None, 0, 0, 0),
                (Some(1), -YEAR, -YEAR, 0),
                (Some(1), 20 * DAY, DAY, 0),
            ],
        );
        // Only the last start knows no better than what the clock said before it:
        // the first of the wrong times is believed, but not the second.
        check(
            "ahead twice across a restart",
            &[
                (None, 0, 0, 0),
                (Some(0), 10 * DAY, DAY, 0),
                (None, 40 * DAY, 11 * DAY, 10 * DAY),
            ],
        );
    }

    #[test]
    fn a_clock_ahead_and_set_right_leaves_cleanups_as_guarded_as_before() {
        check(
            "ahead for 23 hours, right, ahead again",
            &[
                (None, 0, 0, 0),
                (Some(1), 30 * DAY, DAY, 0),
                (Some(12), 30 * DAY + 12, 2 * DAY, 0),
                (Some(11), 30 * DAY + 23, 3 * DAY, 0),
                (Some(1), 25, 25, 25),
                (Some(3), 20 * DAY, 25 + DAY, 25),
            ],
        );
        check(
            "believed, right for a day, ahead again",
            &[
                (None, 0, 0, 0),
                (Some(1), YEAR, DAY, 0),
                (Some(24), YEAR + DAY, YEAR + DAY, YEAR + DAY),
                (Some(1), 26, 26, YEAR + DAY),
                (Some(24), 50, 50, 50),
                (Some(1), 100 * DAY, 50 + DAY, 50),
            ],
        );
        check(
            "the same with the app started anew each time",
            &[
                (None, 0, 0, 0),
                (None, YEAR, DAY, 0),
                (None, YEAR + 24, YEAR + 24, YEAR + 24),
                (None, 26, 26, YEAR + 24),
                (None, 50, 50, 50),
                (None, 100 * DAY, 50 + DAY, 50),
            ],
        );
    }

    /// Hours asleep are those the clock moved by, right or wrong, as Windows moves
    /// the time since the start by the same.
    #[test]
    fn a_clock_that_jumps_in_sleep_is_not_believed_for_the_sleep_it_makes_up() {
        check(
            "wakes a year ahead",
            &[
                (None, 0, 0, 0),
                (Some(1), 1, 1, 1),
                (Some(YEAR), YEAR + 1, 1 + DAY, 1),
                (Some(1), YEAR + 2, 1 + 2 * DAY, 1),
                (Some(22), YEAR + 24, 1 + 3 * DAY, 1),
                (Some(1), YEAR + 25, YEAR + 25, YEAR + 25),
            ],
        );
        check(
            "wakes a year ahead and is set right",
            &[
                (None, 0, 0, 0),
                (Some(YEAR), YEAR, DAY, 0),
                (Some(1), 9, 9, 9),
                (Some(1), 10, 10, 10),
            ],
        );
        // Only the time doubted before it slept has held, as after a restart.
        check(
            "wakes a year further ahead",
            &[
                (None, 0, 0, 0),
                (Some(1), 10 * DAY, DAY, 0),
                (Some(YEAR), 10 * DAY + YEAR, 11 * DAY, 10 * DAY),
                (Some(0), 10 * DAY + YEAR, 11 * DAY, 10 * DAY),
            ],
        );
        // So a first wrong time is believed once the clock wakes a day past it, however
        // soon that is: it cannot be told from a long sleep.
        check(
            "a year ahead, then wakes two days further ahead",
            &[
                (None, 0, 0, 0),
                (Some(1), YEAR, DAY, 0),
                (Some(2 * DAY), YEAR + 2 * DAY, YEAR + DAY, YEAR),
            ],
        );
        // The time since the start cannot go back, so then it leaves the sleep out, and
        // the right time is doubted for a day, to no effect.
        check(
            "wakes a year behind",
            &[
                (None, 0, 0, 0),
                (Some(1), -YEAR, -YEAR, 0),
                (Some(1), 9, 9, 0),
                (Some(24), 33, 33, 33),
            ],
        );
        check(
            "wakes less than a day ahead",
            &[(None, 0, 0, 0), (Some(23), 23, 23, 23)],
        );
        check(
            "wakes just over a day ahead",
            &[
                (None, 0, 0, 0),
                (Some(25), 25, DAY, 0),
                (Some(1), 26, 26, 0),
            ],
        );
        // It may as well have slept that long, and is caught up with within a day.
        check(
            "asleep for two weeks",
            &[
                (None, 0, 0, 0),
                (Some(14 * DAY), 14 * DAY, DAY, 0),
                (Some(1), 14 * DAY + 1, 2 * DAY, 0),
                (Some(23), 15 * DAY, 15 * DAY, 15 * DAY),
            ],
        );
        check(
            "asleep every weekend",
            &[
                (None, 0, 0, 0),
                (Some(60), 60, DAY, 0),
                (Some(24), 84, 84, 84),
                (Some(24), 108, 108, 108),
                (Some(60), 168, 108 + DAY, 108),
            ],
        );
    }

    #[test]
    fn a_computer_left_off_is_caught_up_with() {
        check(
            "then left on",
            &[
                (None, 0, 0, 0),
                (None, 14 * DAY, DAY, 0),
                (Some(1), 14 * DAY + 1, 2 * DAY, 0),
                (Some(23), 15 * DAY, 15 * DAY, 15 * DAY),
            ],
        );
        check(
            "then on for a moment a day",
            &[
                (None, 0, 0, 0),
                (None, 14 * DAY, DAY, 0),
                (None, 14 * DAY + 23, DAY, 0),
                (Some(1), 15 * DAY, 15 * DAY, 15 * DAY),
            ],
        );
        check(
            "on every three days",
            &[
                (None, 0, 0, 0),
                (None, 3 * DAY, DAY, 0),
                (None, 6 * DAY, 4 * DAY, 3 * DAY),
                (None, 9 * DAY, 7 * DAY, 6 * DAY),
            ],
        );
        // On for less than an hour each day, it may be some days late, but no later as
        // time goes on.
        check(
            "on for a moment about every day",
            &[
                (None, 0, 0, 0),
                (None, 25, 24, 0),
                (None, 48, 24, 0),
                (None, 73, 49, 25),
                (None, 96, 49, 25),
                (None, 121, 97, 73),
            ],
        );
    }

    #[test]
    fn no_way_of_setting_the_clock_deletes_much_at_once() {
        let mut state = 7_u64;
        let mut random = |below: i64| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            i64::try_from(state >> 33).unwrap() % below
        };
        for round in 0..500 {
            let mut readings = Readings::default();
            let mut watch = Watch::default();
            watch.read(&mut readings, T, 0);
            // Every other time it slept first, and woke to any time within two years.
            let slept = (round % 2) * (1_441 + random(730 * 1_440)) * 60_000;
            for minute in 1..20 * 60 {
                // The time it woke to or started with, or any within three years of it.
                let wrong = random(4) * (random(730 * 1_440) - 365 * 1_440) * 60_000;
                let expiry = watch.read(
                    &mut readings,
                    T + slept + minute * 60_000 + wrong,
                    slept + minute * 60_000,
                );
                let most = T + minute * 60_000 + (1 + minute / 60) * DAY_MS;
                assert!(expiry <= most, "{} hours", (expiry - T) / HOUR_MS);
            }
        }
    }
}
