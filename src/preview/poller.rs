//! The thread that polls the http recognition endpoint while a hold records.
//!
//! One thread per take, started when the hold goes live. It is asked to stop
//! before the recorder stops, and joined before the take is transcribed or
//! discarded. A request cleared to start just before the stop may still go
//! out; an answer that arrives after the stop is dropped.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use crate::audio::{resample, wav};
use crate::capture::Snapshot;
use crate::ptt::Clock;
use crate::stt::SamplesEngine;

use super::commit::Commit;

/// How much audio the window must hold before a request is sent.
const MIN_WINDOW_MS: u64 = 1_000;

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
            reported: false,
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
    /// until a commit, then the edge at that commit minus the overlap.
    window_start_ms: u64,
    reported: bool,
}

impl Runner {
    fn tick(&mut self) {
        if self.stop.load(Ordering::SeqCst) {
            return;
        }
        let edge_ms = self.snapshot.recorded_ms();
        let window_len = edge_ms.saturating_sub(self.window_start_ms);
        if window_len < MIN_WINDOW_MS {
            return;
        }
        // One request carries at most `tail_ms + overlap_ms` of audio back
        // from the live edge: the window from `overlap_ms` before the last
        // commit, capped once the uncommitted audio outgrows `tail_ms`.
        let cap = self.options.tail_ms.saturating_add(self.options.overlap_ms);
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
            .transcribe_wav(&wav_bytes, self.commit.committed());
        if self.stop.load(Ordering::SeqCst) {
            // The take ended while the request was out: its answer is dropped.
            return;
        }
        match answer {
            Ok(text) => {
                let update = self.commit.observe(&text);
                if update.committed {
                    self.window_start_ms = edge_ms.saturating_sub(self.options.overlap_ms);
                }
                (self.on_display)(update.display);
            }
            Err(why) => self.fail(&why.to_string()),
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
        ) -> Result<String, crate::stt::EngineError> {
            if let Ok(mut listed) = self.calls.lock() {
                listed.push(PreviewCall {
                    samples: 0,
                    prompt: bias.to_string(),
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
}
