//! The thread that polls the http recognition endpoint while a hold records.
//!
//! One thread per take, started when the hold goes live. It is asked to stop
//! before the recorder stops, and joined before the take is transcribed or
//! discarded. A request cleared to start just before the stop may still go
//! out; an answer that arrives after the stop is dropped.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::audio::{resample, wav};
use crate::capture::Snapshot;
use crate::ptt::Clock;
use crate::stt::SamplesEngine;

use super::commit::Commit;

/// How much audio the window must hold before a request is sent.
const MIN_WINDOW_MS: u64 = 1_000;

/// The bound on a take's first preview request. Once one request of the take
/// times out, every later request of it gets [`MAX_PREVIEW_TIMEOUT`].
const PREVIEW_TIMEOUT: Duration = Duration::from_secs(2);

/// The bound every later preview request of the same take gets after one
/// timed out, so a request queued behind the abandoned one still gets its
/// answer.
const MAX_PREVIEW_TIMEOUT: Duration = Duration::from_secs(16);

/// The tuning of one take's poller, from `[preview]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Options {
    pub poll_ms: u64,
    pub tail_ms: u64,
    pub overlap_ms: u64,
}

/// The handle the daemon holds for one take's poller.
pub(crate) struct Poller {
    stop: Arc<AtomicBool>,
    /// Orders a stop request against the poller's decision to start a
    /// request: taken by both, so no request is cleared to start after the
    /// stop. One cleared just before it may still go out.
    handshake: Arc<Mutex<()>>,
    clock: Arc<dyn Clock>,
    thread: Option<JoinHandle<()>>,
}

impl Poller {
    pub(crate) fn start(
        snapshot: Snapshot,
        engine: Arc<dyn SamplesEngine>,
        options: Options,
        clock: Arc<dyn Clock>,
        on_display: Box<dyn Fn(String) + Send>,
        on_failure: Box<dyn Fn(String) + Send>,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let handshake = Arc::new(Mutex::new(()));
        let runner = Runner {
            snapshot,
            engine,
            options,
            clock: Arc::clone(&clock),
            stop: Arc::clone(&stop),
            handshake: Arc::clone(&handshake),
            on_display,
            on_failure,
            commit: Commit::default(),
            window_start_ms: 0,
            last_answer_edge_ms: 0,
            reported: false,
            bound: PREVIEW_TIMEOUT,
        };
        let thread = std::thread::spawn(move || run(runner));
        Self {
            stop,
            handshake,
            clock,
            thread: Some(thread),
        }
    }

    /// Asks the poller to stop after the request in flight, if any, without
    /// waiting for it.
    pub(crate) fn request_stop(&self) {
        {
            let _held = self
                .handshake
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.stop.store(true, Ordering::SeqCst);
        }
        self.clock.wake();
    }

    /// Waits for the poller thread to end: at most the bound on the request
    /// in flight or on an in-flight preview update.
    pub(crate) fn join(&mut self) -> Result<(), String> {
        let Some(thread) = self.thread.take() else {
            return Ok(());
        };
        thread.join().map_err(|payload| format!("{payload:?}"))
    }

    /// Asks the poller to stop and waits for it.
    pub(crate) fn stop(&mut self) -> Result<(), String> {
        self.request_stop();
        self.join()
    }
}

impl Drop for Poller {
    fn drop(&mut self) {
        drop(self.stop());
    }
}

/// The poller thread's body: one tick per deadline on the clock, skipping the
/// ticks a slow response overran.
fn run(mut runner: Runner) {
    let interval = runner.options.poll_ms.max(1);
    let mut next = runner.clock.now().saturating_add(interval);
    loop {
        runner.clock.wait_until(next);
        if runner.stop.load(Ordering::SeqCst) {
            return;
        }
        runner.tick();
        let now = runner.clock.now();
        let mut deadline = next.saturating_add(interval);
        while deadline <= now {
            deadline = deadline.saturating_add(interval);
        }
        next = deadline;
    }
}

struct Runner {
    snapshot: Snapshot,
    engine: Arc<dyn SamplesEngine>,
    options: Options,
    clock: Arc<dyn Clock>,
    stop: Arc<AtomicBool>,
    handshake: Arc<Mutex<()>>,
    on_display: Box<dyn Fn(String) + Send>,
    on_failure: Box<dyn Fn(String) + Send>,
    commit: Commit,
    /// Start of the uncommitted window in the take's audio timeline: zero
    /// until a commit, then the end of the audio the committed words came
    /// from, as far as an answer without times tells it, minus the overlap.
    window_start_ms: u64,
    /// The end of the audio the last answer was given for.
    last_answer_edge_ms: u64,
    reported: bool,
    /// The bound the next preview request gets: [`PREVIEW_TIMEOUT`] until one
    /// request of the take times out, then [`MAX_PREVIEW_TIMEOUT`].
    bound: Duration,
}

impl Runner {
    fn tick(&mut self) {
        if self.stop.load(Ordering::SeqCst) {
            return;
        }
        let edge_ms = self.snapshot.recorded_ms();
        // One request carries at most `tail_ms + overlap_ms` of audio back
        // from the live edge. A longer window loses its front, so the words
        // the last answer left open are committed first, and the window then
        // begins `overlap_ms` before the end of the audio they came from.
        let cap = self.options.tail_ms.saturating_add(self.options.overlap_ms);
        let mut window_len = edge_ms.saturating_sub(self.window_start_ms);
        if window_len > cap && self.commit.commit_open() {
            self.window_start_ms = self
                .last_answer_edge_ms
                .saturating_sub(self.options.overlap_ms);
            window_len = edge_ms.saturating_sub(self.window_start_ms);
        }
        if window_len < MIN_WINDOW_MS {
            return;
        }
        let start_ms = if window_len > cap {
            edge_ms.saturating_sub(cap)
        } else {
            self.window_start_ms
        };
        let samples = match self.snapshot.range(start_ms, edge_ms) {
            Ok(samples) => samples,
            Err(why) => {
                self.fail(&why);
                return;
            }
        };
        let wav_bytes = wav::encode(&samples, resample::TARGET_RATE);
        {
            // The same lock `request_stop` takes: after a stop request this
            // poller clears no request to start, and one cleared before it
            // counts as in flight.
            let _held = self
                .handshake
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if self.stop.load(Ordering::SeqCst) {
                return;
            }
        }
        let answer = self
            .engine
            .transcribe_wav(&wav_bytes, self.commit.committed(), self.bound);
        if self.stop.load(Ordering::SeqCst) {
            // The take ended while the request was out: its answer is dropped.
            return;
        }
        match answer {
            Ok(text) => {
                let update = self.commit.observe(&text);
                if update.committed {
                    // Words behind the committed ones are still open: their
                    // audio has to be sent again.
                    let open_ms = self.commit.open_part_of(edge_ms.saturating_sub(start_ms));
                    self.window_start_ms = edge_ms
                        .saturating_sub(self.options.overlap_ms)
                        .saturating_sub(open_ms)
                        .max(start_ms);
                }
                self.last_answer_edge_ms = edge_ms;
                (self.on_display)(update.display);
            }
            Err(why) => {
                if why.timed_out() {
                    self.bound = MAX_PREVIEW_TIMEOUT;
                }
                self.fail(&why.to_string());
            }
        }
    }

    fn fail(&mut self, why: &str) {
        if self.reported {
            return;
        }
        self.reported = true;
        (self.on_failure)(why.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::resample;
    use crate::capture::{Event, Format, Sink};
    use crate::ptt::tests_support::TestClock;
    use crate::stt::tests_support::{BlockingSamples, PreviewCall, ScriptedSamples};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    const WAIT: Duration = Duration::from_secs(5);

    fn tone(seconds: f32) -> Vec<f32> {
        let count = (48_000.0 * seconds) as usize;
        (0..count)
            .map(|i| 0.3 * (i as f32 * std::f32::consts::TAU * 440.0 / 48_000.0).sin())
            .collect()
    }

    fn sink() -> Sink {
        Sink::default()
    }

    fn snapshot_of(sink: &Sink) -> Snapshot {
        Snapshot::new(
            sink.clone(),
            Format {
                rate: 48_000,
                channels: 1,
            },
        )
    }

    type Recorded = Arc<Mutex<Vec<String>>>;
    type Callback = Box<dyn Fn(String) + Send>;

    fn callbacks() -> (Recorded, Recorded, Callback, Callback) {
        let displays: Recorded = Arc::new(Mutex::new(Vec::new()));
        let failures: Recorded = Arc::new(Mutex::new(Vec::new()));
        let shown = Arc::clone(&displays);
        let failed = Arc::clone(&failures);
        (
            displays,
            failures,
            Box::new(move |text| {
                if let Ok(mut listed) = shown.lock() {
                    listed.push(text);
                }
            }),
            Box::new(move |why| {
                if let Ok(mut listed) = failed.lock() {
                    listed.push(why);
                }
            }),
        )
    }

    /// Waits until the poller has entered `wait_until` at least `waits` times,
    /// so a test advances a `TestClock` only when the poller is parked on its
    /// next deadline.
    fn park(clock: &TestClock, waits: u64) {
        let deadline = Instant::now() + WAIT;
        loop {
            if clock.waits() >= waits {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "the poller did not park ({} waits, wanted {waits})",
                clock.waits()
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn wait_calls(calls: &Arc<Mutex<Vec<PreviewCall>>>, count: usize) -> Vec<PreviewCall> {
        let deadline = Instant::now() + WAIT;
        loop {
            let seen = calls.lock().unwrap().clone();
            if seen.len() >= count {
                return seen;
            }
            assert!(
                Instant::now() < deadline,
                "expected {count} preview calls, got {seen:?}"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn wait_texts(texts: &Recorded, count: usize) -> Vec<String> {
        let deadline = Instant::now() + WAIT;
        loop {
            let seen = texts.lock().unwrap().clone();
            if seen.len() >= count {
                return seen;
            }
            assert!(
                Instant::now() < deadline,
                "expected {count} entries, got {seen:?}"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn options() -> Options {
        Options {
            poll_ms: 100,
            tail_ms: 10_000,
            overlap_ms: 1_000,
        }
    }

    #[test]
    fn a_four_second_window_is_polled_and_no_request_starts_under_a_second() {
        // A 4 s hold is polled at least three times, and every request
        // carries no more than the take had recorded when it was made.
        let sink = sink();
        let (engine, calls) = ScriptedSamples::new(&[Ok("still speaking")]);
        let clock = Arc::new(TestClock::default());
        let (_displays, _failures, on_display, on_failure) = callbacks();
        let mut poller = Poller::start(
            snapshot_of(&sink),
            Arc::new(engine),
            options(),
            Arc::clone(&clock) as Arc<dyn Clock>,
            on_display,
            on_failure,
        );
        park(&clock, 1);

        // Half a second of audio: the window is under a second, so a tick
        // sends nothing.
        sink.push(Event::Samples(tone(0.5)));
        clock.advance(100);
        park(&clock, 2);
        assert!(
            calls.lock().unwrap().is_empty(),
            "no request before the window holds a second: {:?}",
            calls.lock().unwrap()
        );

        sink.push(Event::Samples(tone(0.5)));
        clock.advance(100);
        wait_calls(&calls, 1);
        park(&clock, 3);

        sink.push(Event::Samples(tone(1.0)));
        clock.advance(100);
        wait_calls(&calls, 2);
        park(&clock, 4);

        sink.push(Event::Samples(tone(2.0)));
        clock.advance(100);
        let seen = wait_calls(&calls, 3);
        park(&clock, 5);

        assert!(seen.len() >= 3, "a 4 s hold must be polled: {seen:?}");
        // Audio in 16 kHz samples at each moment: 1 s, 2 s and 4 s.
        assert_eq!(seen[0].samples, 16_000);
        assert_eq!(seen[1].samples, 32_000);
        assert_eq!(seen[2].samples, 64_000);
        for (call, recorded) in seen.iter().zip([16_000usize, 32_000, 64_000]) {
            assert!(
                call.samples <= recorded,
                "a request must not carry more than the take recorded"
            );
            assert!(
                call.samples <= 11_000 * resample::TARGET_RATE as usize / 1_000,
                "and never more than tail_ms plus overlap_ms"
            );
        }
        poller.stop().expect("the poller ends cleanly");
    }

    #[test]
    fn the_first_call_is_prompted_empty_and_the_next_with_the_committed_text() {
        // The prompt is the committed text, which starts empty,
        // and the prompts form a chain of prefixes.
        let sink = sink();
        let (engine, calls) = ScriptedSamples::new(&[
            Ok("spawn worker tasks in parallel."),
            Ok("spawn worker tasks in parallel."),
            Ok("in parallel. next"),
            Ok("in parallel. next"),
        ]);
        let clock = Arc::new(TestClock::default());
        let (displays, _failures, on_display, on_failure) = callbacks();
        let mut poller = Poller::start(
            snapshot_of(&sink),
            Arc::new(engine),
            options(),
            Arc::clone(&clock) as Arc<dyn Clock>,
            on_display,
            on_failure,
        );
        park(&clock, 1);

        sink.push(Event::Samples(tone(2.0)));
        clock.advance(100);
        wait_calls(&calls, 1);
        park(&clock, 2);
        assert_eq!(calls.lock().unwrap()[0].prompt, "");

        // The same partial twice commits the sentence; the second poll's edge
        // is 2 s.
        clock.advance(100);
        wait_calls(&calls, 2);
        park(&clock, 3);
        assert_eq!(calls.lock().unwrap()[1].prompt, "");

        // The window moved to 2 s minus the 1 s overlap, so the next request
        // carries 3 s of the 4 s take and is prompted with the committed text.
        sink.push(Event::Samples(tone(2.0)));
        clock.advance(100);
        let seen = wait_calls(&calls, 3);
        park(&clock, 4);
        assert_eq!(seen[2].prompt, "spawn worker tasks in parallel.");
        assert_eq!(seen[2].samples, 48_000);
        let shown = wait_texts(&displays, 3);
        assert_eq!(shown[2], "spawn worker tasks in parallel. next");

        clock.advance(100);
        let seen = wait_calls(&calls, 4);
        park(&clock, 5);
        assert_eq!(seen[3].prompt, "spawn worker tasks in parallel.");
        let prompts: Vec<&str> = seen.iter().map(|c| c.prompt.as_str()).collect();
        for pair in prompts.windows(2) {
            assert!(
                pair[1].starts_with(pair[0]),
                "committed text only grows at its end: {prompts:?}"
            );
        }
        poller.stop().expect("the poller ends cleanly");
    }

    #[test]
    fn a_partial_reaches_the_display_with_its_control_characters_flattened() {
        // The published text is the sanitized partial.
        let sink = sink();
        let (engine, calls) = ScriptedSamples::new(&[Ok("hello\nworld\tagain")]);
        let clock = Arc::new(TestClock::default());
        let (displays, _failures, on_display, on_failure) = callbacks();
        let mut poller = Poller::start(
            snapshot_of(&sink),
            Arc::new(engine),
            options(),
            Arc::clone(&clock) as Arc<dyn Clock>,
            on_display,
            on_failure,
        );
        park(&clock, 1);
        sink.push(Event::Samples(tone(1.0)));
        clock.advance(100);
        wait_calls(&calls, 1);
        park(&clock, 2);
        let shown = wait_texts(&displays, 1);
        assert_eq!(shown[0], "hello world again");
        assert!(!shown[0].contains(['\n', '\t', '\r']));
        poller.stop().expect("the poller ends cleanly");
    }

    #[test]
    fn a_failed_request_keeps_the_display_and_is_reported_once_per_take() {
        // An error leaves the last display text alone, the poller keeps
        // going, and the failure is recorded once.
        let sink = sink();
        let (engine, calls) = ScriptedSamples::new(&[
            Ok("first words."),
            Err("the server refused"),
            Err("the server refused again"),
            Ok("first words. second"),
        ]);
        let clock = Arc::new(TestClock::default());
        let (displays, failures, on_display, on_failure) = callbacks();
        let options = Options {
            poll_ms: 50,
            ..options()
        };
        let mut poller = Poller::start(
            snapshot_of(&sink),
            Arc::new(engine),
            options,
            Arc::clone(&clock) as Arc<dyn Clock>,
            on_display,
            on_failure,
        );
        park(&clock, 1);
        sink.push(Event::Samples(tone(1.0)));
        clock.advance(50);
        wait_calls(&calls, 1);
        park(&clock, 2);
        let shown = wait_texts(&displays, 1);
        assert_eq!(shown, vec!["first words.".to_string()]);

        clock.advance(50);
        wait_calls(&calls, 2);
        park(&clock, 3);
        let reported = wait_texts(&failures, 1);
        assert_eq!(reported.len(), 1);
        assert!(reported[0].contains("the server refused"), "{reported:?}");
        assert_eq!(
            displays.lock().unwrap().as_slice(),
            ["first words."],
            "the display keeps its previous text"
        );

        clock.advance(50);
        wait_calls(&calls, 3);
        park(&clock, 4);
        assert_eq!(failures.lock().unwrap().len(), 1, "one line per take");

        clock.advance(50);
        wait_calls(&calls, 4);
        park(&clock, 5);
        let shown = wait_texts(&displays, 2);
        assert_eq!(
            shown[1], "first words. second",
            "the poller carries on after the failure"
        );
        assert_eq!(failures.lock().unwrap().len(), 1);
        poller.stop().expect("the poller ends cleanly");
    }

    #[test]
    fn stopping_drops_the_answer_of_a_request_in_flight() {
        // A request in flight when the poller is stopped is awaited for
        // its own bound and its answer is dropped.
        let sink = sink();
        let gate = Arc::new(crate::gate::Gate::default());
        let (engine, calls) = BlockingSamples::new(Arc::clone(&gate), "late answer");
        let clock = Arc::new(TestClock::default());
        let (displays, failures, on_display, on_failure) = callbacks();
        let mut poller = Poller::start(
            snapshot_of(&sink),
            Arc::new(engine),
            options(),
            Arc::clone(&clock) as Arc<dyn Clock>,
            on_display,
            on_failure,
        );
        park(&clock, 1);
        sink.push(Event::Samples(tone(1.0)));
        clock.advance(100);
        gate.wait_until_entered();
        assert_eq!(calls.lock().unwrap().len(), 1);

        poller.request_stop();
        gate.open();
        poller.join().expect("the poller ends cleanly");
        assert!(
            displays.lock().unwrap().is_empty(),
            "the in-flight answer is dropped: {:?}",
            displays.lock().unwrap()
        );
        assert!(failures.lock().unwrap().is_empty());
        assert_eq!(calls.lock().unwrap().len(), 1);
        clock.advance(1_000);
        assert_eq!(calls.lock().unwrap().len(), 1, "no call after stop");
    }

    #[test]
    fn a_request_in_flight_never_holds_the_sink_lock() {
        // While a request is in flight, the device callback can still
        // push samples into the sink; only the short copy takes the lock.
        let sink = sink();
        let gate = Arc::new(crate::gate::Gate::default());
        let (engine, calls) = BlockingSamples::new(Arc::clone(&gate), "in flight");
        let clock = Arc::new(TestClock::default());
        let (displays, _failures, on_display, on_failure) = callbacks();
        let mut poller = Poller::start(
            snapshot_of(&sink),
            Arc::new(engine),
            options(),
            Arc::clone(&clock) as Arc<dyn Clock>,
            on_display,
            on_failure,
        );
        park(&clock, 1);
        sink.push(Event::Samples(tone(1.0)));
        clock.advance(100);
        gate.wait_until_entered();

        let (done, pushed) = std::sync::mpsc::channel();
        let push = std::thread::spawn(move || {
            sink.push(Event::Samples(tone(0.1)));
            let _ = done.send(());
        });
        pushed
            .recv_timeout(Duration::from_secs(1))
            .expect("the capture callback must not wait on a preview request");
        push.join().expect("the push thread ends");
        assert!(
            displays.lock().unwrap().is_empty(),
            "the request has not answered yet"
        );

        gate.open();
        let shown = wait_texts(&displays, 1);
        assert_eq!(shown[0], "in flight");
        park(&clock, 2);
        clock.advance(100);
        let seen = wait_calls(&calls, 2);
        park(&clock, 3);
        assert_eq!(
            seen[1].samples, 17_600,
            "the samples pushed during the request reach the next one"
        );
        poller.stop().expect("the poller ends cleanly");
    }

    #[test]
    fn a_long_uncommitted_tail_is_capped_at_tail_plus_overlap() {
        let sink = sink();
        let (engine, calls) = ScriptedSamples::new(&[Ok("long speech")]);
        let clock = Arc::new(TestClock::default());
        let (_displays, _failures, on_display, on_failure) = callbacks();
        let mut poller = Poller::start(
            snapshot_of(&sink),
            Arc::new(engine),
            options(),
            Arc::clone(&clock) as Arc<dyn Clock>,
            on_display,
            on_failure,
        );
        park(&clock, 1);
        sink.push(Event::Samples(tone(30.0)));
        clock.advance(100);
        let seen = wait_calls(&calls, 1);
        park(&clock, 2);
        // 10 s of tail plus 1 s of overlap at 16 kHz.
        assert_eq!(seen[0].samples, 11_000 * 16);
        poller.stop().expect("the poller ends cleanly");
    }

    /// A samples engine that moves the clock while a request is in flight,
    /// the way a slow endpoint takes longer than one poll interval.
    struct SlowSamples {
        clock: Arc<TestClock>,
        calls: Arc<Mutex<Vec<PreviewCall>>>,
    }

    impl SamplesEngine for SlowSamples {
        fn transcribe_wav(
            &self,
            _wav: &[u8],
            bias: &str,
            bound: Duration,
        ) -> Result<String, crate::stt::EngineError> {
            if let Ok(mut listed) = self.calls.lock() {
                listed.push(PreviewCall {
                    samples: 0,
                    prompt: bias.to_string(),
                    bound,
                });
            }
            if self.calls.lock().map_or(0, |c| c.len()) == 1 {
                self.clock.advance(250);
            }
            Ok("slow answer".to_string())
        }
    }

    #[test]
    fn a_response_slower_than_the_interval_skips_the_ticks_it_overran() {
        let sink = sink();
        let clock = Arc::new(TestClock::default());
        let calls = Arc::new(Mutex::new(Vec::new()));
        let engine = Arc::new(SlowSamples {
            clock: Arc::clone(&clock),
            calls: Arc::clone(&calls),
        });
        let (_displays, _failures, on_display, on_failure) = callbacks();
        let mut poller = Poller::start(
            snapshot_of(&sink),
            engine,
            options(),
            Arc::clone(&clock) as Arc<dyn Clock>,
            on_display,
            on_failure,
        );
        park(&clock, 1);
        sink.push(Event::Samples(tone(1.0)));
        // The tick at 100 ms answers 250 ms later, at 350 ms: the deadlines
        // for 200 and 300 ms are skipped and the next one is at 400 ms.
        clock.advance(100);
        wait_calls(&calls, 1);
        park(&clock, 2);
        clock.advance(60);
        let seen = wait_calls(&calls, 2);
        assert_eq!(seen.len(), 2);
        poller.stop().expect("the poller ends cleanly");
    }

    #[test]
    fn stopping_while_waiting_sends_nothing() {
        let sink = sink();
        let (engine, calls) = ScriptedSamples::new(&[Ok("unused")]);
        let clock = Arc::new(TestClock::default());
        let (displays, _failures, on_display, on_failure) = callbacks();
        let mut poller = Poller::start(
            snapshot_of(&sink),
            Arc::new(engine),
            options(),
            Arc::clone(&clock) as Arc<dyn Clock>,
            on_display,
            on_failure,
        );
        park(&clock, 1);
        sink.push(Event::Samples(tone(2.0)));
        poller.stop().expect("the poller ends cleanly");
        assert!(calls.lock().unwrap().is_empty());
        assert!(displays.lock().unwrap().is_empty());
        clock.advance(1_000);
        assert!(calls.lock().unwrap().is_empty());
    }

    /// One scripted answer of [`BoundSamples`].
    #[derive(Clone)]
    enum ScriptedOutcome {
        Text(&'static str),
        TimedOut,
        Status(u16),
        Refused,
        Other,
        Blocked {
            gate: Arc<crate::gate::Gate>,
            text: &'static str,
        },
    }

    /// A samples engine whose answers follow a script and which records the
    /// bound each request carried. A `TimedOut` answer reports the timeout the
    /// real engine would report for the bound handed in.
    struct BoundSamples {
        script: Mutex<std::collections::VecDeque<ScriptedOutcome>>,
        bounds: Arc<Mutex<Vec<Duration>>>,
    }

    impl BoundSamples {
        fn new(script: Vec<ScriptedOutcome>) -> (Self, Arc<Mutex<Vec<Duration>>>) {
            let bounds = Arc::new(Mutex::new(Vec::new()));
            (
                Self {
                    script: Mutex::new(script.into()),
                    bounds: Arc::clone(&bounds),
                },
                bounds,
            )
        }
    }

    impl SamplesEngine for BoundSamples {
        fn transcribe_wav(
            &self,
            _wav: &[u8],
            _bias: &str,
            bound: Duration,
        ) -> Result<String, crate::stt::EngineError> {
            self.bounds.lock().unwrap().push(bound);
            let outcome = {
                let mut script = self.script.lock().unwrap();
                if script.len() > 1 {
                    script.pop_front().expect("a scripted outcome")
                } else {
                    script.front().cloned().expect("a scripted outcome")
                }
            };
            let failed = |cause| {
                crate::stt::EngineError::Http(crate::stt::http::HttpError::Failed {
                    url: "http://h/inference".to_string(),
                    cause,
                })
            };
            match outcome {
                ScriptedOutcome::Text(text) => Ok(text.to_string()),
                ScriptedOutcome::TimedOut => {
                    Err(failed(crate::http_failure::Cause::TimedOut { bound }))
                }
                ScriptedOutcome::Status(status) => {
                    Err(failed(crate::http_failure::Cause::Answered {
                        status,
                        explanation: "busy".to_string(),
                    }))
                }
                ScriptedOutcome::Refused => {
                    Err(failed(crate::http_failure::Cause::ConnectionRefused))
                }
                ScriptedOutcome::Other => Err(failed(crate::http_failure::Cause::Other {
                    detail: "dns error".to_string(),
                })),
                ScriptedOutcome::Blocked { gate, text } => {
                    gate.enter();
                    Ok(text.to_string())
                }
            }
        }
    }

    fn wait_bounds(bounds: &Arc<Mutex<Vec<Duration>>>, count: usize) -> Vec<Duration> {
        let deadline = Instant::now() + WAIT;
        loop {
            let seen = bounds.lock().unwrap().clone();
            if seen.len() >= count {
                return seen;
            }
            assert!(
                Instant::now() < deadline,
                "expected {count} preview requests, got {seen:?}"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Advances the clock one poll interval, waits for the `count`-th preview
    /// request, then waits for the poller to park on the next deadline.
    fn next_tick(
        clock: &TestClock,
        bounds: &Arc<Mutex<Vec<Duration>>>,
        count: usize,
        parked: u64,
    ) -> Vec<Duration> {
        clock.advance(100);
        let seen = wait_bounds(bounds, count);
        park(clock, parked);
        seen
    }

    /// A timed-out preview request raises the bound to 16 seconds for every
    /// later request of the recording; the first failure is reported once per
    /// recording, naming the bound the first request had (checks 2 and 5).
    #[test]
    fn a_timed_out_preview_request_raises_every_later_bound_to_sixteen_seconds() {
        let sink = sink();
        let (engine, bounds) = BoundSamples::new(vec![
            ScriptedOutcome::TimedOut,
            ScriptedOutcome::TimedOut,
            ScriptedOutcome::TimedOut,
            ScriptedOutcome::TimedOut,
            ScriptedOutcome::TimedOut,
            ScriptedOutcome::Text("recovered"),
        ]);
        let clock = Arc::new(TestClock::default());
        let (displays, failures, on_display, on_failure) = callbacks();
        let mut poller = Poller::start(
            snapshot_of(&sink),
            Arc::new(engine),
            options(),
            Arc::clone(&clock) as Arc<dyn Clock>,
            on_display,
            on_failure,
        );
        park(&clock, 1);
        sink.push(Event::Samples(tone(1.0)));
        for count in 1..=6 {
            next_tick(&clock, &bounds, count, count as u64 + 1);
        }
        assert_eq!(
            bounds.lock().unwrap().clone(),
            vec![
                Duration::from_secs(2),
                Duration::from_secs(16),
                Duration::from_secs(16),
                Duration::from_secs(16),
                Duration::from_secs(16),
                Duration::from_secs(16),
            ]
        );
        let shown = wait_texts(&displays, 1);
        assert_eq!(shown, vec!["recovered".to_string()]);
        let reported = failures.lock().unwrap().clone();
        assert_eq!(reported.len(), 1, "one line per take: {reported:?}");
        assert!(reported[0].contains("within 2 seconds"), "{reported:?}");
        assert!(reported[0].contains("http://h/inference"), "{reported:?}");
        poller.stop().expect("the poller ends cleanly");
    }

    /// After a timeout raises the bound, a success keeps it there, and the
    /// next recording starts again at 2 seconds (check 2).
    #[test]
    fn a_success_keeps_the_reached_bound_and_a_new_recording_starts_at_two_seconds() {
        let ended_sink = sink();
        let (engine, bounds) = BoundSamples::new(vec![
            ScriptedOutcome::TimedOut,
            ScriptedOutcome::Text("one"),
            ScriptedOutcome::Text("two"),
        ]);
        let clock = Arc::new(TestClock::default());
        let (_displays, _failures, on_display, on_failure) = callbacks();
        let mut poller = Poller::start(
            snapshot_of(&ended_sink),
            Arc::new(engine),
            options(),
            Arc::clone(&clock) as Arc<dyn Clock>,
            on_display,
            on_failure,
        );
        park(&clock, 1);
        ended_sink.push(Event::Samples(tone(1.0)));
        for count in 1..=3 {
            next_tick(&clock, &bounds, count, count as u64 + 1);
        }
        assert_eq!(
            bounds.lock().unwrap().clone(),
            vec![
                Duration::from_secs(2),
                Duration::from_secs(16),
                Duration::from_secs(16),
            ]
        );
        poller.stop().expect("the poller ends cleanly");

        let fresh_sink = sink();
        let (engine, next_bounds) = BoundSamples::new(vec![ScriptedOutcome::Text("fresh")]);
        let clock = Arc::new(TestClock::default());
        let (_displays, _failures, on_display, on_failure) = callbacks();
        let mut poller = Poller::start(
            snapshot_of(&fresh_sink),
            Arc::new(engine),
            options(),
            Arc::clone(&clock) as Arc<dyn Clock>,
            on_display,
            on_failure,
        );
        park(&clock, 1);
        fresh_sink.push(Event::Samples(tone(1.0)));
        next_tick(&clock, &next_bounds, 1, 2);
        assert_eq!(
            next_bounds.lock().unwrap().clone(),
            vec![Duration::from_secs(2)]
        );
        poller.stop().expect("the poller ends cleanly");
    }

    /// A bad status, a refused connection and another transport failure
    /// leave the bound where it was; only a timeout raises it (check 4).
    #[test]
    fn a_failure_that_is_not_a_timeout_leaves_the_bound_alone() {
        let sink = sink();
        let (engine, bounds) = BoundSamples::new(vec![
            ScriptedOutcome::Status(503),
            ScriptedOutcome::Refused,
            ScriptedOutcome::Other,
            ScriptedOutcome::TimedOut,
            ScriptedOutcome::Status(500),
            ScriptedOutcome::Text("ok"),
        ]);
        let clock = Arc::new(TestClock::default());
        let (displays, failures, on_display, on_failure) = callbacks();
        let mut poller = Poller::start(
            snapshot_of(&sink),
            Arc::new(engine),
            options(),
            Arc::clone(&clock) as Arc<dyn Clock>,
            on_display,
            on_failure,
        );
        park(&clock, 1);
        sink.push(Event::Samples(tone(1.0)));
        for count in 1..=6 {
            next_tick(&clock, &bounds, count, count as u64 + 1);
        }
        assert_eq!(
            bounds.lock().unwrap().clone(),
            vec![
                Duration::from_secs(2),
                Duration::from_secs(2),
                Duration::from_secs(2),
                Duration::from_secs(2),
                Duration::from_secs(16),
                Duration::from_secs(16),
            ]
        );
        let shown = wait_texts(&displays, 1);
        assert_eq!(shown, vec!["ok".to_string()]);
        let reported = failures.lock().unwrap().clone();
        assert_eq!(reported.len(), 1, "one line per take: {reported:?}");
        assert!(reported[0].contains("status 503"), "{reported:?}");
        poller.stop().expect("the poller ends cleanly");
    }

    /// When the take ends, a preview request in flight carries the bound the
    /// recording has reached (16 seconds after a timeout), and its answer is
    /// dropped: no preview text appears after the stop (check 6).
    #[test]
    fn stopping_drops_an_answer_from_a_request_with_the_raised_bound() {
        let sink = sink();
        let gate = Arc::new(crate::gate::Gate::default());
        let (engine, bounds) = BoundSamples::new(vec![
            ScriptedOutcome::TimedOut,
            ScriptedOutcome::Blocked {
                gate: Arc::clone(&gate),
                text: "late answer",
            },
        ]);
        let clock = Arc::new(TestClock::default());
        let (displays, failures, on_display, on_failure) = callbacks();
        let mut poller = Poller::start(
            snapshot_of(&sink),
            Arc::new(engine),
            options(),
            Arc::clone(&clock) as Arc<dyn Clock>,
            on_display,
            on_failure,
        );
        park(&clock, 1);
        sink.push(Event::Samples(tone(1.0)));
        next_tick(&clock, &bounds, 1, 2);
        clock.advance(100);
        gate.wait_until_entered();
        assert_eq!(
            bounds.lock().unwrap().clone(),
            vec![Duration::from_secs(2), Duration::from_secs(16)]
        );
        poller.request_stop();
        gate.open();
        poller.join().expect("the poller ends cleanly");
        assert!(
            displays.lock().unwrap().is_empty(),
            "the in-flight answer is dropped: {:?}",
            displays.lock().unwrap()
        );
        assert_eq!(failures.lock().unwrap().len(), 1, "one line per take");
        clock.advance(1_000);
        assert_eq!(bounds.lock().unwrap().len(), 2, "no call after stop");
    }

    /// A samples engine that behaves like a server answering one request at a
    /// time and still finishing a request whose client stopped waiting: each
    /// request starts when the previous answer is done, and the clock moves
    /// as the client waits, either to the answer or to the bound.
    struct SingleSlotSamples {
        clock: Arc<TestClock>,
        service_ms: u64,
        busy_until_ms: Mutex<u64>,
        bounds: Arc<Mutex<Vec<Duration>>>,
    }

    impl SamplesEngine for SingleSlotSamples {
        fn transcribe_wav(
            &self,
            _wav: &[u8],
            _bias: &str,
            bound: Duration,
        ) -> Result<String, crate::stt::EngineError> {
            self.bounds.lock().unwrap().push(bound);
            let arrived = self.clock.now();
            let finish = {
                let mut busy = self.busy_until_ms.lock().unwrap();
                let finish = (*busy).max(arrived) + self.service_ms;
                *busy = finish;
                finish
            };
            let bound_ms = u64::try_from(bound.as_millis()).unwrap_or(u64::MAX);
            if finish <= arrived + bound_ms {
                self.clock.advance(finish - arrived);
                Ok("text after the queue".to_string())
            } else {
                self.clock.advance(bound_ms);
                Err(crate::stt::EngineError::Http(
                    crate::stt::http::HttpError::Failed {
                        url: "http://h/inference".to_string(),
                        cause: crate::http_failure::Cause::TimedOut { bound },
                    },
                ))
            }
        }
    }

    /// Check 2: against a server that answers one request at a time and
    /// needs 7 seconds for each, also when it finishes the abandoned request
    /// first, the first request times out at 2 seconds and the second gets
    /// 16 seconds, waits behind the abandoned request and shows text.
    #[test]
    fn a_single_slot_slow_server_shows_text_on_the_second_request() {
        let sink = sink();
        let clock = Arc::new(TestClock::default());
        let bounds = Arc::new(Mutex::new(Vec::new()));
        let engine = Arc::new(SingleSlotSamples {
            clock: Arc::clone(&clock),
            service_ms: 7_000,
            busy_until_ms: Mutex::new(0),
            bounds: Arc::clone(&bounds),
        });
        let (displays, failures, on_display, on_failure) = callbacks();
        let mut poller = Poller::start(
            snapshot_of(&sink),
            engine,
            Options {
                poll_ms: 750,
                tail_ms: 10_000,
                overlap_ms: 1_000,
            },
            Arc::clone(&clock) as Arc<dyn Clock>,
            on_display,
            on_failure,
        );
        park(&clock, 1);
        sink.push(Event::Samples(tone(1.0)));
        clock.advance(750);
        let seen = wait_bounds(&bounds, 1);
        park(&clock, 2);
        assert_eq!(seen, vec![Duration::from_secs(2)]);

        // The first request timed out at 2.75 s. The next poll at 3 s sends
        // the second: the server finishes the abandoned request at 7.75 s and
        // answers this one at 14.75 s, inside its 16-second bound.
        clock.advance(250);
        let seen = wait_bounds(&bounds, 2);
        let shown = wait_texts(&displays, 1);
        assert_eq!(seen, vec![Duration::from_secs(2), Duration::from_secs(16)]);
        assert_eq!(shown, vec!["text after the queue".to_string()]);
        let reported = failures.lock().unwrap().clone();
        assert_eq!(reported.len(), 1, "one line per take: {reported:?}");
        assert!(reported[0].contains("within 2 seconds"), "{reported:?}");
        poller.stop().expect("the poller ends cleanly");
    }

    #[test]
    fn an_ellipsis_answer_commits_nothing_while_the_window_fits_and_keeps_the_words_when_it_overflows(
    ) {
        let sink = sink();
        let (engine, calls) =
            ScriptedSamples::new(&[Ok("And..."), Ok("And..."), Ok("And..."), Ok("And...")]);
        let clock = Arc::new(TestClock::default());
        let (displays, _failures, on_display, on_failure) = callbacks();
        let mut poller = Poller::start(
            snapshot_of(&sink),
            Arc::new(engine),
            options(),
            Arc::clone(&clock) as Arc<dyn Clock>,
            on_display,
            on_failure,
        );
        park(&clock, 1);

        // Two answers ending in an ellipsis, with a short window: no sentence
        // end, no commit, and the next prompt stays empty.
        sink.push(Event::Samples(tone(2.0)));
        clock.advance(100);
        wait_calls(&calls, 1);
        park(&clock, 2);
        clock.advance(100);
        wait_calls(&calls, 2);
        park(&clock, 3);
        assert_eq!(calls.lock().unwrap()[1].prompt, "");
        assert_eq!(
            wait_texts(&displays, 2),
            vec!["And".to_string(), "And".to_string()]
        );

        // The audio outgrows what one request carries (tail_ms + overlap_ms):
        // the open words of the last answer are committed first and the
        // window restarts overlap_ms before the audio that answer covered.
        sink.push(Event::Samples(tone(10.0)));
        clock.advance(100);
        let seen = wait_calls(&calls, 3);
        park(&clock, 4);
        assert_eq!(seen[2].prompt, "And");
        assert_eq!(seen[2].samples, 11_000 * 16);
        poller.stop().expect("the poller ends cleanly");
    }

    #[test]
    fn a_window_that_would_cut_audio_at_its_front_commits_the_open_words_first() {
        let sink = sink();
        let (engine, calls) = ScriptedSamples::new(&[Ok("alpha beta"), Ok("alpha beta")]);
        let clock = Arc::new(TestClock::default());
        let (displays, _failures, on_display, on_failure) = callbacks();
        let mut poller = Poller::start(
            snapshot_of(&sink),
            Arc::new(engine),
            Options {
                poll_ms: 3_000,
                tail_ms: 10_000,
                overlap_ms: 1_000,
            },
            Arc::clone(&clock) as Arc<dyn Clock>,
            on_display,
            on_failure,
        );
        park(&clock, 1);

        // 9 s is under the 11 s cap: the answer stays open.
        sink.push(Event::Samples(tone(9.0)));
        clock.advance(3_000);
        wait_calls(&calls, 1);
        park(&clock, 2);
        assert_eq!(wait_texts(&displays, 1), vec!["alpha beta".to_string()]);

        // 12 s is past the cap: the open words commit and the request starts
        // at the overlap before the 9 s the first answer was given for.
        sink.push(Event::Samples(tone(3.0)));
        clock.advance(3_000);
        let seen = wait_calls(&calls, 2);
        park(&clock, 3);
        assert_eq!(seen[1].prompt, "alpha beta");
        assert_eq!(
            seen[1].samples,
            4_000 * 16,
            "the window restarts 1 s before the 9 s edge and reaches 12 s"
        );
        poller.stop().expect("the poller ends cleanly");
    }

    #[test]
    fn two_failed_requests_keep_nine_seconds_of_open_speech() {
        let sink = sink();
        let (engine, calls) = ScriptedSamples::new(&[
            Ok("one two three"),
            Err("network down"),
            Err("network down"),
            Ok("three four five"),
        ]);
        let clock = Arc::new(TestClock::default());
        let (displays, _failures, on_display, on_failure) = callbacks();
        let mut poller = Poller::start(
            snapshot_of(&sink),
            Arc::new(engine),
            options(),
            Arc::clone(&clock) as Arc<dyn Clock>,
            on_display,
            on_failure,
        );
        park(&clock, 1);
        sink.push(Event::Samples(tone(9.0)));
        clock.advance(100);
        wait_calls(&calls, 1);
        park(&clock, 2);
        sink.push(Event::Samples(tone(0.5)));
        clock.advance(100);
        wait_calls(&calls, 2);
        park(&clock, 3);
        sink.push(Event::Samples(tone(0.5)));
        clock.advance(100);
        wait_calls(&calls, 3);
        park(&clock, 4);
        assert_eq!(calls.lock().unwrap()[2].prompt, "", "nothing commits yet");
        assert_eq!(
            wait_texts(&displays, 1),
            vec!["one two three".to_string()],
            "the failed requests keep the display"
        );

        // The window outgrows what one request carries: the nine seconds of
        // open words commit first, and the request starts at the overlap
        // before the audio the last answer was given for.
        sink.push(Event::Samples(tone(1.5)));
        clock.advance(100);
        let seen = wait_calls(&calls, 4);
        park(&clock, 5);
        assert_eq!(seen[3].prompt, "one two three");
        assert_eq!(seen[3].samples, 3_500 * 16);
        let shown = wait_texts(&displays, 2);
        assert_eq!(shown[1], "one two three four five");
        poller.stop().expect("the poller ends cleanly");
    }

    /// Answers in order, with the second request taking three seconds of
    /// clock while it is in flight.
    struct LateAnswer {
        clock: Arc<TestClock>,
        calls: Arc<Mutex<Vec<PreviewCall>>>,
        answers: Vec<&'static str>,
    }

    impl SamplesEngine for LateAnswer {
        fn transcribe_wav(
            &self,
            wav: &[u8],
            bias: &str,
            bound: Duration,
        ) -> Result<String, crate::stt::EngineError> {
            let count = if let Ok(mut listed) = self.calls.lock() {
                listed.push(PreviewCall {
                    samples: wav.len().saturating_sub(44) / 2,
                    prompt: bias.to_string(),
                    bound,
                });
                listed.len()
            } else {
                1
            };
            if count == 2 {
                self.clock.advance(3_000);
            }
            Ok(self
                .answers
                .get(count.saturating_sub(1))
                .copied()
                .unwrap_or("")
                .to_string())
        }
    }

    #[test]
    fn a_late_answer_three_seconds_over_keeps_nine_seconds_of_open_speech() {
        let sink = sink();
        let clock = Arc::new(TestClock::default());
        let calls = Arc::new(Mutex::new(Vec::new()));
        let engine = Arc::new(LateAnswer {
            clock: Arc::clone(&clock),
            calls: Arc::clone(&calls),
            answers: vec!["one two three", "one two three", "three four five"],
        });
        let (displays, _failures, on_display, on_failure) = callbacks();
        let mut poller = Poller::start(
            snapshot_of(&sink),
            engine,
            Options {
                poll_ms: 750,
                tail_ms: 10_000,
                overlap_ms: 1_000,
            },
            Arc::clone(&clock) as Arc<dyn Clock>,
            on_display,
            on_failure,
        );
        park(&clock, 1);
        sink.push(Event::Samples(tone(9.0)));
        clock.advance(750);
        wait_calls(&calls, 1);
        park(&clock, 2);
        sink.push(Event::Samples(tone(0.75)));
        clock.advance(750);
        wait_calls(&calls, 2);
        park(&clock, 3);
        // The second answer advanced the clock 3 s; push past the cap and
        // advance to the next tick.
        sink.push(Event::Samples(tone(1.5)));
        clock.advance(750);
        let seen = wait_calls(&calls, 3);
        park(&clock, 4);
        assert_eq!(seen[2].prompt, "one two three");
        assert_eq!(seen[2].samples, 2_500 * 16);
        let shown = wait_texts(&displays, 3);
        assert_eq!(shown[2], "one two three four five");
        poller.stop().expect("the poller ends cleanly");
    }

    /// One block of encoded speech: 50 ms of a constant sample value that
    /// names a word.
    const BLOCK_MS: u64 = 50;
    /// Thirty seconds of speech at one word per block.
    const WORDS: u32 = 600;

    /// A samples engine that answers from the audio it was sent: each 50 ms
    /// block names a word, and the answer lists every word of the blocks the
    /// request carries, with ellipses after some of them. Every so-manyeth word
    /// ends a sentence, when `sentence` says so.
    struct RangeSamples {
        calls: Arc<Mutex<Vec<PreviewCall>>>,
        sentence: Option<u32>,
    }

    impl SamplesEngine for RangeSamples {
        fn transcribe_wav(
            &self,
            wav: &[u8],
            bias: &str,
            bound: Duration,
        ) -> Result<String, crate::stt::EngineError> {
            let samples: Vec<i16> = wav
                .get(44..)
                .unwrap_or(&[])
                .chunks_exact(2)
                .map(|bytes| i16::from_le_bytes([bytes[0], bytes[1]]))
                .collect();
            if let Ok(mut listed) = self.calls.lock() {
                listed.push(PreviewCall {
                    samples: samples.len(),
                    prompt: bias.to_string(),
                    bound,
                });
            }
            let per_block = 16 * BLOCK_MS as usize;
            let mut answer = String::new();
            for (index, block) in samples.chunks_exact(per_block).enumerate() {
                let sample = block[per_block / 2];
                let number = (f32::from(sample) / f32::from(i16::MAX) * 1_000.0).round() as u32;
                if number == 0 {
                    continue;
                }
                answer.push_str(&format!("w{number}"));
                if self.sentence.is_some_and(|words| number % words == 10) {
                    answer.push('.');
                } else if index % 5 == 4 {
                    answer.push_str("...");
                } else if index % 7 == 6 {
                    answer.push('\u{2026}');
                }
                answer.push(' ');
            }
            Ok(answer.trim_end().to_string())
        }
    }

    #[test]
    fn thirty_seconds_of_speech_with_ellipses_and_no_sentence_end_keeps_every_word() {
        thirty_seconds_keep_every_word(None);
    }

    /// At the commit of a sentence thirty-five words, 1.75 seconds, are open
    /// behind it, more than the overlap reaches back.
    #[test]
    fn words_open_behind_a_committed_sentence_stay() {
        thirty_seconds_keep_every_word(Some(40));
    }

    fn thirty_seconds_keep_every_word(sentence: Option<u32>) {
        let sink = sink();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let engine = Arc::new(RangeSamples {
            calls: Arc::clone(&calls),
            sentence,
        });
        let clock = Arc::new(TestClock::default());
        let (displays, _failures, on_display, on_failure) = callbacks();
        // Recorded at the rate a request carries: resampling every window of
        // these thirty seconds would take most of the test's time.
        let snapshot = Snapshot::new(
            sink.clone(),
            Format {
                rate: 16_000,
                channels: 1,
            },
        );
        let mut poller = Poller::start(
            snapshot,
            engine,
            Options {
                poll_ms: 750,
                tail_ms: 10_000,
                overlap_ms: 1_000,
            },
            Arc::clone(&clock) as Arc<dyn Clock>,
            on_display,
            on_failure,
        );
        let per_block = 16_000 * BLOCK_MS as usize / 1_000;
        let mut speech = Vec::with_capacity(per_block * WORDS as usize);
        for number in 1..=WORDS {
            speech.extend(std::iter::repeat_n(number as f32 / 1_000.0, per_block));
        }
        let per_tick = 16_000 * 750 / 1_000;
        let ticks = speech.len() / per_tick;
        park(&clock, 1);
        for tick in 1..=ticks {
            let from = (tick - 1) * per_tick;
            sink.push(Event::Samples(speech[from..from + per_tick].to_vec()));
            clock.advance(750);
            if tick >= 2 {
                wait_calls(&calls, tick - 1);
                wait_texts(&displays, tick - 1);
            }
            park(&clock, tick as u64 + 1);
        }

        let shown_displays = displays.lock().unwrap().clone();
        let shown_calls = calls.lock().unwrap().clone();
        let last = shown_displays.last().cloned().unwrap_or_default();
        let shown: Vec<u32> = last
            .split_whitespace()
            .map(|word| {
                word.trim_end_matches('.')
                    .strip_prefix('w')
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(0)
            })
            .collect();
        let all: Vec<u32> = (1..=WORDS).collect();
        assert!(
            shown == all,
            "every word stays in the last display: {} of {}",
            shown.len(),
            all.len()
        );
        for text in shown_displays
            .iter()
            .chain(shown_calls.iter().map(|call| &call.prompt))
        {
            assert!(
                !text.contains("...") && !text.contains('\u{2026}'),
                "no ellipsis in {text:?}"
            );
        }
        poller.stop().expect("the poller ends cleanly");
    }
}
