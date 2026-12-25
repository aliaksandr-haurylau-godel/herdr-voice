//! When a held key counts as released.
//!
//! Holding a key starts the client about twelve times a second, and each start
//! reaches the daemon as a request. The hold lives here, in memory: there is no
//! file to write and therefore no truncated read to defend against, which is
//! what the shell prototype lost recordings to.
//!
//! The decision is a pure function so that a one-second gap costs nothing to
//! test. The thread that calls it does nothing but wait and act.

/// Monotonic milliseconds since the clock's origin.
pub type Stamp = u64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hold {
    /// The pane pinned when the hold began, kept until delivery.
    pub target: String,
    pub cwd: Option<String>,
    pub agent: Option<String>,
    /// The tab that pane sits in, if herdr named one. Pinned at the same moment
    /// as `target` and for the same reason: the indicator decorates the tab the
    /// take began in, not whichever one the focus has reached by the time it
    /// ends.
    pub tab: Option<String>,
    pub began: Stamp,
    pub last_poke: Stamp,
    /// How many repeats arrived. For the journal only.
    pub pokes: u32,
    /// Toggle mode: when the second press that ended this recording arrived.
    /// `None` while it is still recording, and in hold mode. The span from
    /// `began` to this stamp is reported as the recording's length.
    pub end_press: Option<Stamp>,
    /// Toggle mode: `cancel` asked for this recording to be thrown away. The
    /// watcher discards it; while the device is still opening, the mark waits
    /// here until `begin_toggle_take` promotes the hold to `Ending`.
    pub cancelled: bool,
}

/// Where a hold is in its life.
///
/// Four states rather than "a hold or nothing", because a hold exists for
/// longer than the moment a key is down. Opening the input device takes
/// hundreds of milliseconds before any recording exists, and the take spends
/// seconds in the pipeline after the last keypress. Both spans read as "no
/// hold" when the state is a bare option, and a request arriving in either of
/// them was answered as though nothing were happening: a `dictate` landing in
/// the second span took the hold's take for itself, a `ptt` landing there
/// started a second recording, and a repeat landing in the first was refused
/// with a reason that did not exist.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum HoldState {
    /// No key is down and this mechanism owns no take.
    #[default]
    Idle,
    /// A first `ptt` arrived and the device is being opened. No recording
    /// exists yet. Repeats that arrive here belong to this hold and move its
    /// stamp, exactly as they do once it is live.
    Opening(Hold),
    /// The device is open and the key is, as far as anything here can tell,
    /// still down.
    Live(Hold),
    /// The repeats stopped. The recording is being stopped and the take run
    /// through the pipeline. A take of this mechanism still exists.
    Ending(Hold),
    /// Toggle mode only: no take exists, and the stamp of the last `ptt`
    /// request is remembered. Repeats of the press that ended the last take
    /// keep moving it; a request at least `release_ms` later is a new press.
    Settled(Stamp),
}

/// Two readers for the tests, which assert on the hold without caring which of
/// the three non-idle stages it is at. The daemon never uses them: every one of
/// its call sites has to distinguish the stages, and a reader that hides the
/// difference is what let a request landing in the wrong stage be answered as
/// though nothing were happening.
#[cfg(test)]
impl HoldState {
    /// The hold itself, at whatever stage it has reached.
    pub fn hold(&self) -> Option<&Hold> {
        match self {
            Self::Idle | Self::Settled(_) => None,
            Self::Opening(hold) | Self::Live(hold) | Self::Ending(hold) => Some(hold),
        }
    }

    /// Whether this mechanism owns no take. A `Settled` state owns none: it
    /// only remembers the press stamp.
    pub fn is_idle(&self) -> bool {
        matches!(self, Self::Idle | Self::Settled(_))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub release_ms: u64,
    pub min_hold_ms: u64,
    /// Tap to toggle: one press starts a recording and the next ends it,
    /// instead of a hold ending when its repeats stop.
    pub toggle: bool,
}

/// What a `ptt` request means in toggle mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Press {
    /// No take exists and the previous press is old enough: start recording.
    Start,
    /// A repeat of the press that is recording: move its stamp, start nothing.
    Repeat,
    /// A new press while a recording runs (or its device opens): end it.
    End,
    /// A repeat of the press that ended the last take: move its stamp, start
    /// nothing.
    Ignore,
    /// A new press while the last take is still in its pipeline: refuse it.
    Busy,
    /// A new press while a cancelled recording has not been cleaned up yet:
    /// refuse it and start nothing.
    Cancelling,
}

/// What a toggle-mode `ptt` request at `now` means.
///
/// Requests less than `release_ms` after the previous one are repeats of the
/// same press; a request `release_ms` or more after it is a new press. A
/// recording runs until such a new press ends it, and the repeats of that
/// ending press still belong to it after the take has landed.
pub(crate) fn toggle_press(now: Stamp, state: &HoldState, settings: &Settings) -> Press {
    let gap_passed = |last: Stamp| now.saturating_sub(last) >= settings.release_ms;
    match state {
        HoldState::Idle => Press::Start,
        HoldState::Settled(last) => {
            if gap_passed(*last) {
                Press::Start
            } else {
                Press::Ignore
            }
        }
        HoldState::Opening(hold) | HoldState::Live(hold) => {
            if hold.cancelled {
                if gap_passed(hold.last_poke) {
                    Press::Cancelling
                } else {
                    Press::Ignore
                }
            } else if hold.end_press.is_some() {
                if gap_passed(hold.last_poke) {
                    Press::Busy
                } else {
                    Press::Ignore
                }
            } else if gap_passed(hold.last_poke) {
                Press::End
            } else {
                Press::Repeat
            }
        }
        HoldState::Ending(hold) => {
            if gap_passed(hold.last_poke) {
                if hold.cancelled {
                    Press::Cancelling
                } else {
                    Press::Busy
                }
            } else {
                Press::Ignore
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Nothing for the watcher to time: no hold, a hold whose device is still
    /// being opened, or one whose take is already in the pipeline. The wait
    /// that follows ends when something wakes the clock, not when time passes.
    Idle,
    /// The key is still down as far as anything here can tell.
    KeepWaiting { until: Stamp },
    /// The gap passed: end the take and deliver it.
    Release { held_ms: u64 },
    /// The gap passed and the hold was too short to be one.
    TooShort { held_ms: u64 },
}

/// What to do about the hold, if any, at `now`.
///
/// `held_ms` is saturating on purpose. A monotonic clock cannot put `last_poke`
/// before `began`, so a negative duration is not reachable here — but the
/// prototype discarded 17 live takes on exactly that arithmetic, and a take is
/// never discarded for a duration this function could not compute. An
/// impossible span releases with `held_ms` of zero and is reported, not thrown
/// away.
pub fn decide(now: Stamp, state: &HoldState, settings: &Settings) -> Decision {
    if settings.toggle {
        // A toggle recording has no deadline: it runs until a new press ends
        // it. The request thread marks that end by moving the state to
        // `Ending` and waking the watcher, which is the only thing the watcher
        // acts on here. No minimum hold applies, so a take is never discarded
        // as too short.
        return match state {
            HoldState::Ending(hold) => {
                let ended_at = hold.end_press.unwrap_or(hold.last_poke);
                Decision::Release {
                    held_ms: ended_at.saturating_sub(hold.began),
                }
            }
            _ => Decision::Idle,
        };
    }
    let hold = match state {
        // There is nothing to time yet: an idle or settled mechanism owns no
        // take, and the recording an `Opening` hold will stop does not exist
        // until the device is open. The state changes to `Live` or back on
        // the request thread, and that transition wakes the watcher, so no
        // deadline is needed to get it moving again. `Ending` is already
        // inside the watcher's pipeline, reachable only if something other
        // than the watcher ever calls this.
        HoldState::Idle | HoldState::Settled(_) | HoldState::Opening(_) | HoldState::Ending(_) => {
            return Decision::Idle
        }
        HoldState::Live(hold) => hold,
    };
    let deadline = hold.last_poke.saturating_add(settings.release_ms);
    if now < deadline {
        return Decision::KeepWaiting { until: deadline };
    }
    let held_ms = hold.last_poke.saturating_sub(hold.began);
    // A span that could not be computed is not evidence of a tap. The clock is
    // monotonic, so this is unreachable in the daemon; it is written because
    // the prototype threw away live takes when it was not.
    if hold.last_poke < hold.began {
        return Decision::Release { held_ms: 0 };
    }
    if held_ms < settings.min_hold_ms {
        Decision::TooShort { held_ms }
    } else {
        Decision::Release { held_ms }
    }
}

/// Time, and waiting for it, behind an interface.
///
/// The gap is a second and the minimum hold 300 ms. A suite that waited those
/// out would pay for them on every run, and a clock that cannot be moved
/// backwards cannot exercise the guard in `decide`.
///
/// **The contract, which both implementations must satisfy exactly.**
/// `wait_until` returns when `now()` has reached `deadline` **or** when `wake`
/// has been called since the last return, whichever happens first. A `wake` is
/// consumed by the return it causes, so two waits are not freed by one call.
/// A waiter that can only be freed by time is not enough: the watcher waits an
/// hour when there is no hold, and what ends that wait is a hold beginning.
pub trait Clock: Send + Sync {
    fn now(&self) -> Stamp;
    fn wait_until(&self, deadline: Stamp);
    fn wake(&self);
}

pub struct SystemClock {
    origin: std::time::Instant,
    woken: std::sync::Mutex<bool>,
    bell: std::sync::Condvar,
}

impl Default for SystemClock {
    fn default() -> Self {
        SystemClock {
            origin: std::time::Instant::now(),
            woken: std::sync::Mutex::new(false),
            bell: std::sync::Condvar::new(),
        }
    }
}

impl Clock for SystemClock {
    fn now(&self) -> Stamp {
        // `as u64` is safe for any run shorter than 584 million years.
        self.origin.elapsed().as_millis() as u64
    }

    fn wait_until(&self, deadline: Stamp) {
        let Ok(mut woken) = self.woken.lock() else {
            // A poisoned lock must not become a busy loop in the daemon.
            std::thread::sleep(std::time::Duration::from_millis(50));
            return;
        };
        loop {
            if *woken {
                *woken = false;
                return;
            }
            let remaining = deadline.saturating_sub(self.now());
            if remaining == 0 {
                return;
            }
            let waited = self
                .bell
                .wait_timeout(woken, std::time::Duration::from_millis(remaining));
            let Ok((guard, _)) = waited else { return };
            woken = guard;
        }
    }

    fn wake(&self) {
        if let Ok(mut woken) = self.woken.lock() {
            *woken = true;
        }
        self.bell.notify_all();
    }
}

#[cfg(test)]
pub mod tests_support {
    use super::*;
    use std::sync::{Condvar, Mutex};

    #[derive(Default)]
    struct State {
        now: Stamp,
        woken: bool,
        /// How many times a waiter has entered `wait_until`. A test driving a
        /// thread that waits on this clock reads it to know the thread has
        /// finished what the last return set it going on and is parked again —
        /// which is the only moment at which changing what that thread reads is
        /// not a race.
        waits: u64,
    }

    /// A clock the test moves by hand. `wait_until` returns as soon as the
    /// test's `advance` puts `now` at or past the deadline, or as soon as
    /// `wake` is called — so a one-second gap costs nothing and an hour-long
    /// idle wait is not a hang.
    #[derive(Default)]
    pub struct TestClock {
        state: Mutex<State>,
        bell: Condvar,
    }

    impl TestClock {
        /// How many times a waiter has entered `wait_until`.
        pub fn waits(&self) -> u64 {
            self.state.lock().map(|state| state.waits).unwrap_or(0)
        }

        pub fn advance(&self, by: u64) {
            if let Ok(mut state) = self.state.lock() {
                state.now = state.now.saturating_add(by);
            }
            self.bell.notify_all();
        }
    }

    impl Clock for TestClock {
        fn now(&self) -> Stamp {
            self.state.lock().map(|state| state.now).unwrap_or(0)
        }

        fn wait_until(&self, deadline: Stamp) {
            let Ok(mut state) = self.state.lock() else {
                return;
            };
            state.waits = state.waits.saturating_add(1);
            self.bell.notify_all();
            loop {
                if state.woken {
                    state.woken = false;
                    return;
                }
                if state.now >= deadline {
                    return;
                }
                let Ok(next) = self.bell.wait(state) else {
                    return;
                };
                state = next;
            }
        }

        fn wake(&self) {
            if let Ok(mut state) = self.state.lock() {
                state.woken = true;
            }
            self.bell.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Settings {
        Settings {
            release_ms: 1000,
            min_hold_ms: 300,
            toggle: false,
        }
    }

    fn toggle_settings() -> Settings {
        Settings {
            release_ms: 1000,
            min_hold_ms: 300,
            toggle: true,
        }
    }

    fn live_at(began: Stamp, last_poke: Stamp) -> HoldState {
        HoldState::Live(hold_at(began, last_poke))
    }

    fn hold_at(began: Stamp, last_poke: Stamp) -> Hold {
        Hold {
            target: "w1:p1".to_string(),
            cwd: None,
            agent: None,
            tab: None,
            began,
            last_poke,
            pokes: 2,
            end_press: None,
            cancelled: false,
        }
    }

    #[test]
    fn with_no_hold_there_is_nothing_to_decide() {
        assert_eq!(decide(500, &HoldState::Idle, &settings()), Decision::Idle);
    }

    #[test]
    fn a_hold_whose_device_is_still_opening_is_not_timed() {
        // The stamps are long past the deadline, and it still must not be
        // released: there is no recording to stop until the device is open.
        let opening = HoldState::Opening(hold_at(0, 0));
        assert_eq!(decide(9_000, &opening, &settings()), Decision::Idle);
    }

    #[test]
    fn a_hold_already_in_the_pipeline_is_not_ended_a_second_time() {
        let ending = HoldState::Ending(hold_at(0, 1_000));
        assert_eq!(decide(9_000, &ending, &settings()), Decision::Idle);
    }

    #[test]
    fn a_gap_shorter_than_the_release_keeps_the_hold() {
        // Last poke at 1000, now 1600: 600 ms of silence, under the 1000 ms gap.
        let hold = live_at(0, 1000);
        assert_eq!(
            decide(1600, &hold, &settings()),
            Decision::KeepWaiting { until: 2000 }
        );
    }

    #[test]
    fn the_deadline_releases_the_hold() {
        let hold = live_at(0, 1000);
        assert_eq!(
            decide(2000, &hold, &settings()),
            Decision::Release { held_ms: 1000 }
        );
    }

    #[test]
    fn a_hold_shorter_than_the_minimum_is_a_tap() {
        // Held 120 ms, then released.
        let hold = live_at(0, 120);
        assert_eq!(
            decide(1120, &hold, &settings()),
            Decision::TooShort { held_ms: 120 }
        );
    }

    #[test]
    fn a_clock_that_went_backwards_never_discards_a_take() {
        // last_poke precedes began: impossible from a monotonic clock, and the
        // prototype discarded a live take on exactly this arithmetic.
        let hold = live_at(5_000, 1_000);
        match decide(9_000, &hold, &settings()) {
            Decision::Release { held_ms } => assert_eq!(held_ms, 0),
            other => panic!("an impossible duration must still release: {other:?}"),
        }
    }

    #[test]
    fn a_wake_frees_a_waiter_the_deadline_never_would() {
        use std::sync::Arc;
        let clock = Arc::new(tests_support::TestClock::default());
        let waiter = {
            let clock = Arc::clone(&clock);
            // An hour away: only `wake` can end this.
            std::thread::spawn(move || clock.wait_until(3_600_000))
        };
        // Give the waiter time to be inside `wait_until`, then free it.
        std::thread::sleep(std::time::Duration::from_millis(20));
        clock.wake();
        waiter
            .join()
            .expect("a wake must free a waiter the clock never will");
    }

    #[test]
    fn the_same_holds_for_the_real_clock() {
        use std::sync::Arc;
        let clock = Arc::new(SystemClock::default());
        let waiter = {
            let clock = Arc::clone(&clock);
            std::thread::spawn(move || clock.wait_until(3_600_000))
        };
        std::thread::sleep(std::time::Duration::from_millis(20));
        clock.wake();
        waiter
            .join()
            .expect("the contract is the trait's, not one implementation's");
    }

    fn ending_at(began: Stamp, last_poke: Stamp, end_press: Stamp) -> HoldState {
        let mut hold = hold_at(began, last_poke);
        hold.end_press = Some(end_press);
        HoldState::Ending(hold)
    }

    fn cancelled(state: HoldState, last_poke: Stamp) -> HoldState {
        match state {
            HoldState::Opening(mut hold) | HoldState::Live(mut hold) => {
                hold.last_poke = last_poke;
                hold.cancelled = true;
                HoldState::Opening(hold)
            }
            HoldState::Ending(mut hold) => {
                hold.last_poke = last_poke;
                hold.cancelled = true;
                HoldState::Ending(hold)
            }
            HoldState::Idle | HoldState::Settled(_) => state,
        }
    }

    #[test]
    fn what_a_toggle_request_means_is_one_table() {
        // One table rather than one test per row: the rows are the same rule
        // in different states, and the release boundary is what they carry.
        let rows: Vec<(HoldState, Stamp, Press)> = vec![
            (HoldState::Idle, 0, Press::Start),
            (HoldState::Settled(5_000), 5_999, Press::Ignore),
            (HoldState::Settled(5_000), 6_000, Press::Start),
            (HoldState::Opening(hold_at(0, 0)), 999, Press::Repeat),
            (HoldState::Opening(hold_at(0, 0)), 1_000, Press::End),
            (HoldState::Settled(0), 0, Press::Ignore),
            (live_at(0, 4_000), 4_999, Press::Repeat),
            (live_at(0, 4_000), 5_000, Press::End),
            // A device still opening after a second press: its repeats belong
            // to that press and a later press is refused.
            (
                {
                    let mut hold = hold_at(0, 1_000);
                    hold.end_press = Some(1_000);
                    HoldState::Opening(hold)
                },
                1_999,
                Press::Ignore,
            ),
            (
                {
                    let mut hold = hold_at(0, 1_000);
                    hold.end_press = Some(1_000);
                    HoldState::Opening(hold)
                },
                2_000,
                Press::Busy,
            ),
            (ending_at(0, 1_000, 1_000), 1_999, Press::Ignore),
            (ending_at(0, 1_000, 1_000), 2_000, Press::Busy),
            // A cancelled recording still being cleaned up: its press repeats
            // are swallowed and a new press is told it is being cancelled.
            (
                cancelled(HoldState::Opening(hold_at(0, 1_000)), 1_000),
                1_999,
                Press::Ignore,
            ),
            (
                cancelled(HoldState::Opening(hold_at(0, 1_000)), 1_000),
                2_000,
                Press::Cancelling,
            ),
            (
                cancelled(ending_at(0, 1_000, 1_000), 1_000),
                1_999,
                Press::Ignore,
            ),
            (
                cancelled(ending_at(0, 1_000, 1_000), 1_000),
                2_000,
                Press::Cancelling,
            ),
        ];
        for (state, now, expected) in rows {
            assert_eq!(
                toggle_press(now, &state, &toggle_settings()),
                expected,
                "state={state:?} now={now}"
            );
        }
    }

    #[test]
    fn a_toggle_recording_runs_until_a_press_ends_it_and_has_no_minimum_hold() {
        // Ten minutes without a request: the recording is still running.
        assert_eq!(
            decide(600_000, &live_at(0, 5_000), &toggle_settings()),
            Decision::Idle
        );
        // A hold shorter than `min_hold_ms` is not a tap in toggle mode: it
        // runs until the second press ends it.
        assert_eq!(
            decide(600_000, &live_at(0, 0), &toggle_settings()),
            Decision::Idle
        );
        assert_eq!(
            decide(
                600_000,
                &HoldState::Opening(hold_at(0, 0)),
                &toggle_settings()
            ),
            Decision::Idle
        );
        assert_eq!(
            decide(600_000, &HoldState::Settled(5_000), &toggle_settings()),
            Decision::Idle
        );
        // The second press at 2_000 ends it. Repeats of that press moved
        // `last_poke` to 6_000 and must not stretch the reported length.
        assert_eq!(
            decide(7_000, &ending_at(0, 6_000, 2_000), &toggle_settings()),
            Decision::Release { held_ms: 2_000 }
        );
    }
}
