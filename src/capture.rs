//! Taking a recording: the thread that owns the device, and the take it produces.
//!
//! A take spans two `dictate` invocations, which arrive on different connections
//! and different threads, so the stream cannot live in a connection handler. The
//! recorder owns one thread for the daemon's whole life and the stream is built,
//! held and dropped there and nowhere else. That also makes the question of
//! whether a `cpal` stream may cross threads irrelevant. See
//! `tasks/8/DESIGN_8.md`, section 2.

pub mod cpal_source;

use std::fmt;
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::audio::{level, resample, wav};
use crate::config::Audio;

/// What a device delivers while a take is running.
#[derive(Debug, Clone)]
pub enum Event {
    Samples(Vec<f32>),
    Failed(String),
}

/// What the device turned out to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Format {
    pub rate: u32,
    pub channels: u16,
}

/// Where a source puts what it hears. Shared, because a device delivers from its
/// own thread and the recorder reads when the take ends.
#[derive(Clone, Default)]
pub struct Sink {
    samples: Arc<Mutex<Vec<f32>>>,
    failure: Arc<Mutex<Option<String>>>,
}

impl Sink {
    pub fn push(&self, event: Event) {
        match event {
            Event::Samples(more) => {
                if let Ok(mut samples) = self.samples.lock() {
                    samples.extend_from_slice(&more);
                }
            }
            Event::Failed(why) => {
                if let Ok(mut failure) = self.failure.lock() {
                    failure.get_or_insert(why);
                }
            }
        }
    }

    fn take_samples(&self) -> Vec<f32> {
        self.samples
            .lock()
            .map(|mut samples| std::mem::take(&mut *samples))
            .unwrap_or_default()
    }

    fn failure(&self) -> Option<String> {
        self.failure.lock().ok().and_then(|f| f.clone())
    }
}

/// A read-only view of the samples a take has recorded so far, for reading a
/// time range of them while the take is still open.
///
/// A clone of the sink and the format the device was opened at. Reading copies
/// only the requested frames under the sink's lock and converts them after
/// releasing it, so the callback that delivers samples never waits on a
/// request.
#[derive(Clone)]
pub(crate) struct Snapshot {
    sink: Sink,
    format: Format,
}

impl Snapshot {
    pub(crate) fn new(sink: Sink, format: Format) -> Self {
        Self { sink, format }
    }

    /// How many milliseconds of audio the take holds so far.
    pub(crate) fn recorded_ms(&self) -> u64 {
        let Ok(samples) = self.sink.samples.lock() else {
            return 0;
        };
        let channels = usize::from(self.format.channels.max(1));
        ms_of(samples.len() / channels, self.format.rate)
    }

    /// 16 kHz mono samples for the take's `[from_ms, to_ms)` range. A range
    /// past what the take holds ends at the recorded edge; a range starting
    /// past the edge is empty.
    pub(crate) fn range(&self, from_ms: u64, to_ms: u64) -> Result<Vec<f32>, String> {
        let channels = usize::from(self.format.channels.max(1));
        let raw = {
            let samples = self
                .sink
                .samples
                .lock()
                .map_err(|_| "the recording's samples are unavailable".to_string())?;
            let frames = samples.len() / channels;
            let start = frames_at(from_ms, self.format.rate).min(frames);
            let end = frames_at(to_ms, self.format.rate).min(frames).max(start);
            samples[start * channels..end * channels].to_vec()
        };
        let mono = resample::to_mono(&raw, self.format.channels);
        resample::to_16k(&mono, self.format.rate).map_err(|e| e.to_string())
    }
}

/// Frames covering `ms` milliseconds at `rate` samples a second, rounded down.
fn frames_at(ms: u64, rate: u32) -> usize {
    let frames = u128::from(ms).saturating_mul(u128::from(rate)) / 1_000;
    usize::try_from(frames).unwrap_or(usize::MAX)
}

/// Milliseconds covered by `frames` frames at `rate` samples a second,
/// rounded down.
fn ms_of(frames: usize, rate: u32) -> u64 {
    if rate == 0 {
        return 0;
    }
    let ms = u128::try_from(frames)
        .unwrap_or(u128::MAX)
        .saturating_mul(1_000)
        / u128::from(rate);
    u64::try_from(ms).unwrap_or(u64::MAX)
}

/// A device, or something standing in for one.
pub trait Source {
    /// Open the input and start delivering into the sink.
    fn start(&mut self, device: Option<&str>, sink: Sink) -> Result<Format, String>;
    /// Stop delivering and release the device.
    fn stop(&mut self);
}

/// What `start` did.
#[derive(Debug, PartialEq, Eq)]
pub enum Started {
    /// A take began.
    Began,
    /// One was already running: this is the toggle's second half.
    AlreadyRunning,
    /// The previous take died with its device. The reason is reported here and
    /// forgotten; nothing was started.
    PreviousFailure(String),
    /// The device could not be opened at all.
    CouldNotStart(String),
}

/// What `cancel` did.
#[derive(Debug, PartialEq, Eq)]
pub enum Cancelled {
    /// A take was running and has been thrown away. `target` is its pane.
    Discarded { target: String },
    /// Nothing was running.
    NothingRunning,
}

/// A finished take.
#[derive(Debug, Clone, PartialEq)]
pub struct Take {
    pub path: PathBuf,
    pub level_dbfs: f32,
    /// The pane this take was started for. Pinned when it began, so that switching
    /// focus while speaking cannot change where the text lands.
    pub target: String,
    /// The agent running in that pane, if any, pinned at the same moment as
    /// `target`. `None` means the pane had no agent — delivery falls back to
    /// inserting rather than submitting.
    pub agent: Option<String>,
    /// That pane's working directory, pinned at the same moment as `target`,
    /// and for the same reason: the context a take is recognised with must
    /// come from where the take began, not from wherever the focus has moved
    /// to by the time it stops. `None` means herdr named none.
    pub cwd: Option<String>,
    /// The tab that pane sits in, pinned at the same moment as `target`. The
    /// indicator decorates this tab and restores it when the take ends. `None`
    /// means herdr named none.
    pub tab: Option<String>,
}

#[derive(Debug)]
pub enum CaptureError {
    NothingRunning,
    DeviceLost {
        device: String,
        why: String,
    },
    TooQuiet {
        device: String,
        level_dbfs: f32,
        threshold_dbfs: f32,
    },
    Unusable(String),
}

impl fmt::Display for CaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CaptureError::NothingRunning => write!(
                f,
                "no recording is running; press the dictation key to start one"
            ),
            CaptureError::DeviceLost { device, why } => write!(
                f,
                "the input {device:?} stopped during the recording ({why}); \
                 the take was discarded. Reconnect it, or set [audio] input to another"
            ),
            CaptureError::TooQuiet {
                device,
                level_dbfs,
                threshold_dbfs,
            } => write!(
                f,
                "the take from {device:?} measured {level_dbfs:.1} dB, below the \
                 {threshold_dbfs:.1} dB floor, so it was discarded. Check that {device:?} \
                 is the microphone you speak into, that it is not muted, and that this \
                 program is allowed to use it — a denied microphone permission delivers \
                 silence rather than an error"
            ),
            CaptureError::Unusable(why) => write!(f, "{why}"),
        }
    }
}

impl std::error::Error for CaptureError {}

enum Command {
    Start {
        target: String,
        agent: Option<String>,
        cwd: Option<String>,
        tab: Option<String>,
        reply: mpsc::Sender<Started>,
    },
    Stop {
        reply: mpsc::Sender<Result<Take, CaptureError>>,
    },
    Cancel {
        reply: mpsc::Sender<Cancelled>,
    },
    /// Replace the `[audio]` values the next take starts with. A take already
    /// recording keeps the device it was started on.
    Reconfigure {
        audio: Audio,
        reply: mpsc::Sender<()>,
    },
    /// Hand back a view of the running take's samples, or `None` when no take
    /// is running.
    Snapshot {
        reply: mpsc::Sender<Option<Snapshot>>,
    },
}

/// The handle the daemon holds. The thread behind it lives as long as the daemon.
pub struct Recorder {
    // A `Sender` is `Send` but not `Sync`, and the daemon shares one recorder
    // between connection threads.
    commands: Mutex<mpsc::Sender<Command>>,
}

struct Running {
    target: String,
    agent: Option<String>,
    cwd: Option<String>,
    tab: Option<String>,
    device: String,
    format: Format,
    sink: Sink,
    path: PathBuf,
}

impl Recorder {
    /// Start the recorder's thread. The source is built on that thread, so
    /// anything it holds stays there.
    pub fn spawn<F>(make_source: F, audio: Audio, takes: PathBuf) -> Recorder
    where
        F: FnOnce() -> Box<dyn Source> + Send + 'static,
    {
        let (commands, orders) = mpsc::channel();
        std::thread::spawn(move || {
            let mut source = make_source();
            let mut running: Option<Running> = None;
            let mut remembered: Option<String> = None;
            let mut counter: u64 = 0;
            let mut audio = audio;

            while let Ok(order) = orders.recv() {
                match order {
                    Command::Start {
                        target,
                        agent,
                        cwd,
                        tab,
                        reply,
                    } => {
                        let answer = start_one(
                            source.as_mut(),
                            &audio,
                            &takes,
                            &mut running,
                            &mut remembered,
                            &mut counter,
                            target,
                            agent,
                            cwd,
                            tab,
                        );
                        let _ = reply.send(answer);
                    }
                    Command::Stop { reply } => {
                        let answer =
                            stop_one(source.as_mut(), &audio, &mut running, &mut remembered);
                        let _ = reply.send(answer);
                    }
                    Command::Cancel { reply } => {
                        let _ = reply.send(cancel_one(source.as_mut(), &mut running));
                    }
                    Command::Reconfigure { audio: next, reply } => {
                        audio = next;
                        let _ = reply.send(());
                    }
                    Command::Snapshot { reply } => {
                        let view = running
                            .as_ref()
                            .map(|take| Snapshot::new(take.sink.clone(), take.format));
                        drop(reply.send(view));
                    }
                }
            }
        });
        Recorder {
            commands: Mutex::new(commands),
        }
    }

    /// Begins a take for `target`, pinning that pane's agent, working
    /// directory and tab with it.
    pub fn start(
        &self,
        target: &str,
        cwd: Option<&str>,
        agent: Option<&str>,
        tab: Option<&str>,
    ) -> Started {
        let (reply, answer) = mpsc::channel();
        let sent = self.commands.lock().map(|commands| {
            commands.send(Command::Start {
                target: target.to_string(),
                agent: agent.map(|a| a.to_string()),
                cwd: cwd.map(|c| c.to_string()),
                tab: tab.map(|t| t.to_string()),
                reply,
            })
        });
        if !matches!(sent, Ok(Ok(()))) {
            return Started::CouldNotStart("the recorder thread is gone".to_string());
        }
        answer
            .recv()
            .unwrap_or_else(|_| Started::CouldNotStart("the recorder thread is gone".to_string()))
    }

    pub fn stop(&self) -> Result<Take, CaptureError> {
        let (reply, answer) = mpsc::channel();
        let sent = self
            .commands
            .lock()
            .map(|commands| commands.send(Command::Stop { reply }));
        if !matches!(sent, Ok(Ok(()))) {
            return Err(CaptureError::Unusable(
                "the recorder thread is gone".to_string(),
            ));
        }
        answer
            .recv()
            .unwrap_or_else(|_| Err(CaptureError::Unusable("the recorder thread is gone".into())))
    }

    /// Throws away the take that is running, if there is one. Answered on the
    /// recorder thread from the same `running` value `start` and `stop` read, so
    /// the three cannot disagree about whether a take exists.
    pub fn cancel(&self) -> Cancelled {
        let (reply, answer) = mpsc::channel();
        let sent = self
            .commands
            .lock()
            .map(|commands| commands.send(Command::Cancel { reply }));
        if !matches!(sent, Ok(Ok(()))) {
            return Cancelled::NothingRunning;
        }
        answer.recv().unwrap_or(Cancelled::NothingRunning)
    }

    /// A view of the samples the take that is recording holds now, or `None`
    /// when no take is running. Reads through the recorder thread's own state,
    /// so it cannot disagree with `start` and `stop` about whether a take exists.
    pub(crate) fn snapshot(&self) -> Option<Snapshot> {
        let (reply, answer) = mpsc::channel();
        let sent = self
            .commands
            .lock()
            .map(|commands| commands.send(Command::Snapshot { reply }));
        if !matches!(sent, Ok(Ok(()))) {
            return None;
        }
        answer.recv().ok().flatten()
    }

    /// Hand the recorder new `[audio]` values, and wait until it has them. The
    /// order is handled between the orders already queued, so a take that is
    /// recording is not touched. `false` means the recorder's thread is gone.
    pub fn reconfigure(&self, audio: Audio) -> bool {
        let (reply, answer) = mpsc::channel();
        let sent = self
            .commands
            .lock()
            .map(|commands| commands.send(Command::Reconfigure { audio, reply }));
        matches!(sent, Ok(Ok(()))) && answer.recv().is_ok()
    }
}

#[allow(clippy::too_many_arguments)]
fn start_one(
    source: &mut dyn Source,
    audio: &Audio,
    takes: &std::path::Path,
    running: &mut Option<Running>,
    remembered: &mut Option<String>,
    counter: &mut u64,
    target: String,
    agent: Option<String>,
    cwd: Option<String>,
    tab: Option<String>,
) -> Started {
    // The device comes from the configuration the recorder was given, not from the
    // caller. An earlier version took it per call and the daemon passed nothing, so
    // a configured name that matched no device recorded from the default in
    // silence — the exact failure selecting by name exists to prevent.
    let device = (!audio.input.is_empty()).then(|| audio.input.clone());
    // A device that died while nobody was asking is reported here, at the first
    // moment there is anywhere to report to.
    if let Some(running_now) = running.as_ref() {
        if let Some(why) = running_now.sink.failure() {
            let device = running_now.device.clone();
            source.stop();
            discard(running.take());
            *remembered = None;
            return Started::PreviousFailure(CaptureError::DeviceLost { device, why }.to_string());
        }
    }
    if let Some(why) = remembered.take() {
        return Started::PreviousFailure(why);
    }
    if running.is_some() {
        return Started::AlreadyRunning;
    }

    let sink = Sink::default();
    let format = match source.start(device.as_deref(), sink.clone()) {
        Ok(format) => format,
        Err(why) => return Started::CouldNotStart(why),
    };
    if resample::ratio_for(format.rate).is_none() {
        source.stop();
        return Started::CouldNotStart(
            resample::ResampleError::UnsupportedRate(format.rate).to_string(),
        );
    }

    *counter += 1;
    let path = take_path(takes, *counter);
    *running = Some(Running {
        target,
        agent,
        cwd,
        tab,
        device: device.unwrap_or_else(|| "the default input".to_string()),
        format,
        sink,
        path,
    });
    Started::Began
}

/// Throws a running take away without converting, measuring or writing it. The
/// samples go with the `Running` value; `discard` removes the file if one exists.
fn cancel_one(source: &mut dyn Source, running: &mut Option<Running>) -> Cancelled {
    let Some(take) = running.take() else {
        return Cancelled::NothingRunning;
    };
    source.stop();
    let target = take.target.clone();
    discard(Some(take));
    Cancelled::Discarded { target }
}

fn stop_one(
    source: &mut dyn Source,
    audio: &Audio,
    running: &mut Option<Running>,
    remembered: &mut Option<String>,
) -> Result<Take, CaptureError> {
    if let Some(why) = remembered.take() {
        return Err(CaptureError::Unusable(why));
    }
    let Some(take) = running.take() else {
        return Err(CaptureError::NothingRunning);
    };
    source.stop();

    if let Some(why) = take.sink.failure() {
        let device = take.device.clone();
        discard(Some(take));
        return Err(CaptureError::DeviceLost { device, why });
    }

    let samples = take.sink.take_samples();
    let mono = resample::to_mono(&samples, take.format.channels);
    let converted = resample::to_16k(&mono, take.format.rate)
        .map_err(|e| CaptureError::Unusable(e.to_string()))?;

    let level_dbfs = level::mean_dbfs(&converted);
    if level_dbfs < audio.silence_db {
        let device = take.device.clone();
        discard(Some(take));
        return Err(CaptureError::TooQuiet {
            device,
            level_dbfs,
            threshold_dbfs: audio.silence_db,
        });
    }

    wav::write(&take.path, &converted, resample::TARGET_RATE)
        .map_err(|e| CaptureError::Unusable(format!("cannot write the take: {e}")))?;
    Ok(Take {
        path: take.path,
        level_dbfs,
        target: take.target,
        agent: take.agent,
        cwd: take.cwd,
        tab: take.tab,
    })
}

/// A take nobody will read is a take nobody should find later.
fn discard(take: Option<Running>) {
    if let Some(take) = take {
        let _ = std::fs::remove_file(&take.path);
    }
}

fn take_path(takes: &std::path::Path, counter: u64) -> PathBuf {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default();
    takes.join(format!("{millis}-{}-{counter}.wav", std::process::id()))
}

/// Fakes the daemon's tests borrow, so a dispatch test needs no microphone.
#[cfg(test)]
pub mod tests_support {
    use super::{Event, Format, Sink, Source};

    /// Hears a moment of digital silence and nothing else.
    pub struct SilentSource;

    impl Source for SilentSource {
        fn start(&mut self, _device: Option<&str>, sink: Sink) -> Result<Format, String> {
            sink.push(Event::Samples(vec![0.0; 4_800]));
            Ok(Format {
                rate: 48_000,
                channels: 1,
            })
        }

        fn stop(&mut self) {}
    }

    /// Hears one loud moment and stops — a take that clears the silence floor, so a
    /// test past capture can reach recognition and delivery without a microphone.
    pub struct ToneSource;

    impl Source for ToneSource {
        fn start(&mut self, _device: Option<&str>, sink: Sink) -> Result<Format, String> {
            let samples: Vec<f32> = (0..4_800)
                .map(|i| 0.3 * (i as f32 * std::f32::consts::TAU * 440.0 / 48_000.0).sin())
                .collect();
            sink.push(Event::Samples(samples));
            Ok(Format {
                rate: 48_000,
                channels: 1,
            })
        }
        fn stop(&mut self) {}
    }

    /// Remembers the device every `start` was asked for, in order. The daemon's
    /// tests use it to see which input a take opened after a reload.
    pub struct RecordingSource(pub std::sync::Arc<std::sync::Mutex<Vec<Option<String>>>>);

    impl Source for RecordingSource {
        fn start(&mut self, device: Option<&str>, sink: Sink) -> Result<Format, String> {
            if let Ok(mut asked) = self.0.lock() {
                asked.push(device.map(str::to_string));
            }
            sink.push(Event::Samples(vec![0.0; 4_800]));
            Ok(Format {
                rate: 48_000,
                channels: 1,
            })
        }

        fn stop(&mut self) {}
    }

    /// A device that takes a while to open: `start` blocks in the gate until
    /// the test lets it through.
    ///
    /// Opening a real input takes hundreds of milliseconds, and the key repeats
    /// about twelve times a second, so a dozen requests arrive while the first
    /// one is still inside `start`. This makes that window an event the test
    /// controls rather than a duration it has to sleep through.
    pub struct OpeningSource(pub std::sync::Arc<crate::gate::Gate>);

    impl Source for OpeningSource {
        fn start(&mut self, _device: Option<&str>, sink: Sink) -> Result<Format, String> {
            self.0.enter();
            // Loud enough to clear the silence floor, so a take that began here
            // can reach recognition and delivery.
            let samples: Vec<f32> = (0..4_800)
                .map(|i| 0.3 * (i as f32 * std::f32::consts::TAU * 440.0 / 48_000.0).sin())
                .collect();
            sink.push(Event::Samples(samples));
            Ok(Format {
                rate: 48_000,
                channels: 1,
            })
        }
        fn stop(&mut self) {}
    }

    /// A device a test feeds by hand, so the audio edge moves when the test
    /// says rather than with wall-clock time.
    #[derive(Clone, Default)]
    pub(crate) struct Feed {
        sink: std::sync::Arc<std::sync::Mutex<Option<Sink>>>,
    }

    impl Feed {
        /// Delivers `seconds` of a 440 Hz tone at 48 kHz mono to the take.
        pub(crate) fn push_tone(&self, seconds: f32) {
            let count = (48_000.0 * seconds) as usize;
            let samples: Vec<f32> = (0..count)
                .map(|i| 0.3 * (i as f32 * std::f32::consts::TAU * 440.0 / 48_000.0).sin())
                .collect();
            self.push(Event::Samples(samples));
        }

        /// Delivers one event to the open take's sink, if there is one.
        pub(crate) fn push(&self, event: Event) {
            let sink = match self.sink.lock() {
                Ok(held) => held.clone(),
                Err(_) => None,
            };
            if let Some(sink) = sink {
                sink.push(event);
            }
        }
    }

    /// A source the test feeds through its `Feed`: opens at 48 kHz mono and
    /// delivers nothing on its own.
    pub(crate) struct FedSource(pub(crate) Feed);

    impl Source for FedSource {
        fn start(&mut self, _device: Option<&str>, sink: Sink) -> Result<Format, String> {
            if let Ok(mut held) = self.0.sink.lock() {
                *held = Some(sink);
            }
            Ok(Format {
                rate: 48_000,
                channels: 1,
            })
        }
        fn stop(&mut self) {}
    }

    /// Hears one moment and then reports the device gone, so a test can drive
    /// the mid-take failure without hardware.
    pub struct LosingSource;

    impl Source for LosingSource {
        fn start(&mut self, _device: Option<&str>, sink: Sink) -> Result<Format, String> {
            sink.push(Event::Samples(vec![0.0; 4_800]));
            sink.push(Event::Failed("the device went away".to_string()));
            Ok(Format {
                rate: 48_000,
                channels: 1,
            })
        }
        fn stop(&mut self) {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A device that never existed: it plays a script and stops.
    struct Fake {
        format: Format,
        script: Vec<Event>,
        started: usize,
        stopped: usize,
        refuse: Option<String>,
        asked_for: Arc<Mutex<Option<String>>>,
    }

    impl Fake {
        fn new(script: Vec<Event>) -> Fake {
            Fake {
                format: Format {
                    rate: 48_000,
                    channels: 1,
                },
                script,
                started: 0,
                stopped: 0,
                refuse: None,
                asked_for: Arc::new(Mutex::new(None)),
            }
        }
    }

    impl Source for Fake {
        fn start(&mut self, device: Option<&str>, sink: Sink) -> Result<Format, String> {
            if let Ok(mut asked) = self.asked_for.lock() {
                *asked = device.map(str::to_string);
            }
            if let Some(why) = &self.refuse {
                return Err(why.clone());
            }
            self.started += 1;
            for event in &self.script {
                sink.push(event.clone());
            }
            Ok(self.format)
        }

        fn stop(&mut self) {
            self.stopped += 1;
        }
    }

    fn tone(amplitude: f32, seconds: f32) -> Vec<f32> {
        let count = (48_000.0 * seconds) as usize;
        (0..count)
            .map(|i| amplitude * (i as f32 * std::f32::consts::TAU * 440.0 / 48_000.0).sin())
            .collect()
    }

    fn takes_dir(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("herdr-voice-takes-{tag}-{}", std::process::id()))
    }

    fn recorder_with(tag: &str, script: Vec<Event>) -> (Recorder, PathBuf) {
        recorder_named(tag, script, Audio::default())
    }

    fn recorder_named(tag: &str, script: Vec<Event>, audio: Audio) -> (Recorder, PathBuf) {
        let takes = takes_dir(tag);
        let recorder = Recorder::spawn(move || Box::new(Fake::new(script)), audio, takes.clone());
        (recorder, takes)
    }

    #[test]
    fn a_take_starts_stops_and_lands_on_disk() {
        let (recorder, _) = recorder_with("ok", vec![Event::Samples(tone(0.3, 1.0))]);
        assert_eq!(recorder.start("w1:p2", None, None, None), Started::Began);
        let take = recorder.stop().expect("a take");
        assert!(take.path.exists(), "the file must be where the take says");
        assert_eq!(take.target, "w1:p2", "the pane is pinned to the take");
        assert!(
            take.level_dbfs > -60.0,
            "a tone at 0.3 is not silence, got {}",
            take.level_dbfs
        );
        let written = std::fs::read(&take.path).expect("read");
        assert_eq!(&written[0..4], b"RIFF");
        // One second at 48 kHz becomes one second at 16 kHz.
        assert_eq!(
            u32::from_le_bytes(written[40..44].try_into().unwrap()),
            32_000
        );
        std::fs::remove_file(&take.path).ok();
    }

    #[test]
    fn a_take_started_with_an_agent_reports_it() {
        let (recorder, _) = recorder_with("agent-yes", vec![Event::Samples(tone(0.3, 0.1))]);
        assert_eq!(
            recorder.start("w1:p2", None, Some("claude"), None),
            Started::Began
        );
        let take = recorder.stop().expect("a take");
        assert_eq!(take.agent.as_deref(), Some("claude"));
        std::fs::remove_file(&take.path).ok();
    }

    #[test]
    fn a_take_reports_the_working_directory_it_was_started_in() {
        let (recorder, _) = recorder_with("cwd-pinned", vec![Event::Samples(tone(0.3, 0.1))]);
        assert_eq!(
            recorder.start("w1:p2", Some("/work/example"), Some("claude"), None),
            Started::Began
        );
        let take = recorder.stop().expect("a take");
        assert_eq!(take.cwd.as_deref(), Some("/work/example"));
        std::fs::remove_file(&take.path).ok();
    }

    #[test]
    fn a_take_reports_the_tab_the_pane_sat_in_when_it_began() {
        // The tab travels from the keypress through `Running` to the `Take`,
        // and the indicator decorates it and restores it from there. A take
        // that comes back without it paints no tab bar at all.
        let (recorder, _) = recorder_with("tab-pinned", vec![Event::Samples(tone(0.3, 0.1))]);
        assert_eq!(
            recorder.start("w1:p2", None, Some("claude"), Some("w1:t2")),
            Started::Began
        );
        let take = recorder.stop().expect("a take");
        assert_eq!(take.tab.as_deref(), Some("w1:t2"));
        std::fs::remove_file(&take.path).ok();
    }

    #[test]
    fn a_take_started_outside_any_tab_reports_none() {
        let (recorder, _) = recorder_with("tab-no", vec![Event::Samples(tone(0.3, 0.1))]);
        assert_eq!(recorder.start("w1:p2", None, None, None), Started::Began);
        let take = recorder.stop().expect("a take");
        assert_eq!(take.tab, None);
        std::fs::remove_file(&take.path).ok();
    }

    #[test]
    fn a_take_started_with_no_agent_reports_none() {
        let (recorder, _) = recorder_with("agent-no", vec![Event::Samples(tone(0.3, 0.1))]);
        assert_eq!(recorder.start("w1:p2", None, None, None), Started::Began);
        let take = recorder.stop().expect("a take");
        assert_eq!(take.agent, None);
        std::fs::remove_file(&take.path).ok();
    }

    #[test]
    fn starting_twice_is_the_toggles_second_half() {
        let (recorder, _) = recorder_with("twice", vec![Event::Samples(tone(0.3, 0.1))]);
        assert_eq!(recorder.start("w1:p2", None, None, None), Started::Began);
        assert_eq!(
            recorder.start("w1:p2", None, None, None),
            Started::AlreadyRunning
        );
        let take = recorder.stop().expect("a take");
        std::fs::remove_file(&take.path).ok();
    }

    #[test]
    fn stopping_with_nothing_running_says_so() {
        let (recorder, _) = recorder_with("nothing", vec![]);
        match recorder.stop() {
            Err(CaptureError::NothingRunning) => {}
            other => panic!("expected NothingRunning, got {other:?}"),
        }
    }

    #[test]
    fn a_device_that_goes_away_loses_the_take_and_says_why_once() {
        let (recorder, _) = recorder_with(
            "lost",
            vec![
                Event::Samples(tone(0.3, 0.2)),
                Event::Failed("the device was unplugged".to_string()),
            ],
        );
        assert_eq!(recorder.start("w1:p2", None, None, None), Started::Began);

        let error = recorder.stop().expect_err("the take is gone");
        let message = error.to_string();
        assert!(message.contains("unplugged"), "got {message}");
        assert!(message.contains("discarded"), "got {message}");

        // And the next start is a fresh one: the failure was reported at the stop.
        assert_eq!(recorder.start("w1:p2", None, None, None), Started::Began);
    }

    #[test]
    fn a_take_that_captured_nothing_is_refused_by_level_and_device() {
        let (recorder, _) = recorder_named(
            "quiet",
            vec![Event::Samples(tone(0.00002, 1.0))],
            Audio {
                input: "Headset".to_string(),
                ..Audio::default()
            },
        );
        assert_eq!(recorder.start("w1:p2", None, None, None), Started::Began);
        let error = recorder.stop().expect_err("too quiet");
        let message = error.to_string();
        assert!(
            message.contains("Headset"),
            "the device must be named, got {message}"
        );
        assert!(
            message.contains("-60.0 dB"),
            "the floor must be named, got {message}"
        );
        assert!(
            message.contains("muted"),
            "it must say what to check, got {message}"
        );
    }

    #[test]
    fn a_refused_take_leaves_no_file_behind() {
        let (recorder, takes) = recorder_with("cleanup", vec![Event::Samples(tone(0.00002, 0.5))]);
        assert_eq!(recorder.start("w1:p2", None, None, None), Started::Began);
        recorder.stop().expect_err("too quiet");
        let left = std::fs::read_dir(&takes)
            .map(|entries| entries.count())
            .unwrap_or(0);
        assert_eq!(left, 0, "a discarded take must not be left on disk");
    }

    #[test]
    fn the_configured_device_reaches_the_source() {
        // The defect this guards against: the device was once a per-call argument
        // and the daemon passed nothing, so a configured name that matched no
        // device recorded from the default in silence.
        let asked_for = Arc::new(Mutex::new(None));
        let seen = Arc::clone(&asked_for);
        let recorder = Recorder::spawn(
            move || {
                let mut fake = Fake::new(vec![Event::Samples(vec![0.2; 480])]);
                fake.asked_for = seen;
                Box::new(fake)
            },
            Audio {
                input: "Headset".to_string(),
                ..Audio::default()
            },
            takes_dir("named"),
        );
        assert_eq!(recorder.start("w1:p2", None, None, None), Started::Began);
        assert_eq!(
            asked_for.lock().unwrap().as_deref(),
            Some("Headset"),
            "the name in the configuration must be the name the device is opened by"
        );
    }

    #[test]
    fn an_empty_configured_name_asks_for_the_default() {
        let asked_for = Arc::new(Mutex::new(None));
        let seen = Arc::clone(&asked_for);
        let recorder = Recorder::spawn(
            move || {
                let mut fake = Fake::new(vec![Event::Samples(vec![0.2; 480])]);
                fake.asked_for = seen;
                Box::new(fake)
            },
            Audio::default(),
            takes_dir("default-name"),
        );
        assert_eq!(recorder.start("w1:p2", None, None, None), Started::Began);
        assert_eq!(asked_for.lock().unwrap().as_deref(), None);
    }

    #[test]
    fn a_reconfigure_changes_the_input_the_next_take_opens() {
        let asked_for = Arc::new(Mutex::new(None));
        let seen = Arc::clone(&asked_for);
        let recorder = Recorder::spawn(
            move || {
                let mut fake = Fake::new(vec![Event::Samples(tone(0.3, 0.1))]);
                fake.asked_for = seen;
                Box::new(fake)
            },
            Audio {
                input: "Old".to_string(),
                ..Audio::default()
            },
            takes_dir("reconfigure"),
        );
        assert_eq!(recorder.start("w1:p2", None, None, None), Started::Began);
        assert_eq!(asked_for.lock().unwrap().as_deref(), Some("Old"));
        let take = recorder.stop().expect("a take");
        std::fs::remove_file(&take.path).ok();

        assert!(recorder.reconfigure(Audio {
            input: "New".to_string(),
            ..Audio::default()
        }));
        assert_eq!(recorder.start("w1:p2", None, None, None), Started::Began);
        assert_eq!(
            asked_for.lock().unwrap().as_deref(),
            Some("New"),
            "the next take must open the new input"
        );
    }

    #[test]
    fn a_reconfigure_while_a_take_runs_does_not_move_that_take() {
        // The take is quiet on purpose: its refusal names the device it was
        // recorded from, which is how a test sees which input it ended on.
        let (recorder, _) = recorder_named(
            "reconfigure-mid-take",
            vec![Event::Samples(tone(0.00002, 1.0))],
            Audio {
                input: "Headset".to_string(),
                ..Audio::default()
            },
        );
        assert_eq!(recorder.start("w1:p2", None, None, None), Started::Began);
        assert!(recorder.reconfigure(Audio {
            input: "Other".to_string(),
            ..Audio::default()
        }));
        let message = recorder.stop().expect_err("too quiet").to_string();
        assert!(
            message.contains("Headset"),
            "the take ended on its own input: {message}"
        );
        assert!(!message.contains("Other"), "{message}");
    }

    #[test]
    fn two_takes_never_share_a_path() {
        let (recorder, _) = recorder_with("unique", vec![Event::Samples(tone(0.3, 0.1))]);
        recorder.start("w1:p2", None, None, None);
        let first = recorder.stop().expect("first");
        recorder.start("w1:p2", None, None, None);
        let second = recorder.stop().expect("second");
        assert_ne!(first.path, second.path);
        std::fs::remove_file(&first.path).ok();
        std::fs::remove_file(&second.path).ok();
    }

    #[test]
    fn a_device_that_will_not_open_says_so_rather_than_pretending() {
        let takes = takes_dir("refuse");
        let recorder = Recorder::spawn(
            move || {
                let mut fake = Fake::new(vec![]);
                fake.refuse = Some("no such device".to_string());
                Box::new(fake)
            },
            Audio {
                input: "Studio".to_string(),
                ..Audio::default()
            },
            takes,
        );
        match recorder.start("w1:p2", None, None, None) {
            Started::CouldNotStart(why) => assert!(why.contains("no such device"), "got {why}"),
            other => panic!("expected CouldNotStart, got {other:?}"),
        }
    }

    #[test]
    fn tone_source_clears_the_silence_floor() {
        let recorder = Recorder::spawn(
            || Box::new(tests_support::ToneSource),
            Audio::default(),
            takes_dir("tone-source"),
        );
        assert_eq!(recorder.start("w1:p2", None, None, None), Started::Began);
        let take = recorder.stop().expect("a take that clears the floor");
        assert!(
            take.level_dbfs > Audio::default().silence_db,
            "got {}",
            take.level_dbfs
        );
        std::fs::remove_file(&take.path).ok();
    }

    /// A source that counts how many times it was told to stop.
    struct CountingSource {
        stops: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Source for CountingSource {
        fn start(&mut self, _device: Option<&str>, sink: Sink) -> Result<Format, String> {
            sink.push(Event::Samples(tone(0.3, 0.1)));
            Ok(Format {
                rate: 48_000,
                channels: 1,
            })
        }

        fn stop(&mut self) {
            self.stops.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[test]
    fn cancel_discards_a_running_take_and_names_its_pane() {
        let (recorder, _) = recorder_with("cancel-names", vec![Event::Samples(tone(0.3, 0.1))]);
        assert_eq!(recorder.start("w1:p2", None, None, None), Started::Began);
        assert_eq!(
            recorder.cancel(),
            Cancelled::Discarded {
                target: "w1:p2".to_string()
            }
        );
    }

    #[test]
    fn a_start_after_a_cancel_begins_a_new_take() {
        let (recorder, _) = recorder_with("cancel-restart", vec![Event::Samples(tone(0.3, 0.1))]);
        assert_eq!(recorder.start("w1:p2", None, None, None), Started::Began);
        recorder.cancel();
        assert_eq!(recorder.start("w1:p3", None, None, None), Started::Began);
        let take = recorder.stop().expect("the new take");
        assert_eq!(take.target, "w1:p3");
        std::fs::remove_file(&take.path).ok();
    }

    #[test]
    fn a_stop_after_a_cancel_finds_nothing_running() {
        let (recorder, _) = recorder_with("cancel-stop", vec![Event::Samples(tone(0.3, 0.1))]);
        assert_eq!(recorder.start("w1:p2", None, None, None), Started::Began);
        recorder.cancel();
        assert!(matches!(recorder.stop(), Err(CaptureError::NothingRunning)));
    }

    #[test]
    fn cancel_with_nothing_running_says_so() {
        let (recorder, _) = recorder_with("cancel-idle", vec![Event::Samples(tone(0.3, 0.1))]);
        assert_eq!(recorder.cancel(), Cancelled::NothingRunning);
    }

    #[test]
    fn cancel_twice_discards_once() {
        let (recorder, _) = recorder_with("cancel-twice", vec![Event::Samples(tone(0.3, 0.1))]);
        assert_eq!(recorder.start("w1:p2", None, None, None), Started::Began);
        assert!(matches!(recorder.cancel(), Cancelled::Discarded { .. }));
        assert_eq!(recorder.cancel(), Cancelled::NothingRunning);
    }

    #[test]
    fn cancel_after_the_device_failed_still_discards_the_take() {
        let (recorder, _) = recorder_with(
            "cancel-failed",
            vec![
                Event::Samples(tone(0.3, 0.1)),
                Event::Failed("gone".to_string()),
            ],
        );
        assert_eq!(recorder.start("w1:p2", None, None, None), Started::Began);
        assert_eq!(
            recorder.cancel(),
            Cancelled::Discarded {
                target: "w1:p2".to_string()
            }
        );
        assert_eq!(recorder.start("w1:p2", None, None, None), Started::Began);
    }

    #[test]
    fn cancel_stops_the_source_exactly_once() {
        let stops = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&stops);
        let recorder = Recorder::spawn(
            move || Box::new(CountingSource { stops: counted }),
            Audio::default(),
            takes_dir("cancel-counts"),
        );
        assert_eq!(recorder.start("w1:p2", None, None, None), Started::Began);
        recorder.cancel();
        // The reply is sent after the stop, so the count is final here.
        assert_eq!(stops.load(std::sync::atomic::Ordering::SeqCst), 1);
        recorder.cancel();
        assert_eq!(
            stops.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a cancel that found nothing must not stop the source again"
        );
    }

    #[test]
    fn cancel_leaves_no_file_in_the_takes_directory() {
        let (recorder, takes) = recorder_with("cancel-files", vec![Event::Samples(tone(0.3, 0.1))]);
        assert_eq!(recorder.start("w1:p2", None, None, None), Started::Began);
        recorder.cancel();
        let wavs = std::fs::read_dir(&takes)
            .map(|entries| {
                entries
                    .filter_map(|e| e.ok())
                    .filter(|e| e.path().extension().is_some_and(|x| x == "wav"))
                    .count()
            })
            .unwrap_or(0);
        assert_eq!(wavs, 0);
    }

    /// A source whose construction panics, so the recorder thread dies before it
    /// reads a command.
    #[test]
    fn cancel_on_a_recorder_whose_thread_is_gone_finds_nothing_running() {
        let recorder = Recorder::spawn(
            || -> Box<dyn Source> { panic!("no device to build") },
            Audio::default(),
            takes_dir("cancel-dead-thread"),
        );
        // The thread may still be unwinding; either way no take can exist.
        for _ in 0..3 {
            assert_eq!(recorder.cancel(), Cancelled::NothingRunning);
        }
    }

    /// A source that panics when told to stop: the recorder thread dies after it
    /// has received the command and before it can reply.
    struct PanickingStop;

    impl Source for PanickingStop {
        fn start(&mut self, _device: Option<&str>, sink: Sink) -> Result<Format, String> {
            sink.push(Event::Samples(tone(0.3, 0.1)));
            Ok(Format {
                rate: 48_000,
                channels: 1,
            })
        }

        fn stop(&mut self) {
            panic!("the device would not stop");
        }
    }

    #[test]
    fn cancel_answers_nothing_running_when_the_thread_dies_before_replying() {
        let recorder = Recorder::spawn(
            || Box::new(PanickingStop),
            Audio::default(),
            takes_dir("cancel-dies-midway"),
        );
        assert_eq!(recorder.start("w1:p2", None, None, None), Started::Began);
        assert_eq!(recorder.cancel(), Cancelled::NothingRunning);
    }

    #[test]
    fn a_snapshot_returns_the_requested_range_at_sixteen_kilohertz() {
        // 16 kHz mono passes straight through, so every index is hand-computed:
        // 0.2 s is 3200 samples, and 50 ms and 150 ms are samples 800 and 2400.
        let sink = Sink::default();
        let original: Vec<f32> = (0..3200).map(|i| i as f32 / 16_000.0).collect();
        sink.push(Event::Samples(original.clone()));
        let snapshot = Snapshot::new(
            sink,
            Format {
                rate: 16_000,
                channels: 1,
            },
        );
        assert_eq!(snapshot.recorded_ms(), 200);
        assert_eq!(
            snapshot.range(50, 150).expect("a supported rate"),
            original[800..2400].to_vec()
        );
        assert_eq!(
            snapshot.range(0, 10_000).expect("clamped to the edge"),
            original
        );
        assert_eq!(
            snapshot.range(250, 260).expect("past the edge"),
            Vec::<f32>::new()
        );
    }

    #[test]
    fn a_snapshot_converts_the_device_rate_and_channels_to_sixteen_kilohertz_mono() {
        // 48 kHz mono: one millisecond is 48 frames and three output samples,
        // so a second of audio is 16 000 samples and 2 s is 32 000.
        let sink = Sink::default();
        sink.push(Event::Samples(tone(0.3, 2.0)));
        let snapshot = Snapshot::new(
            sink,
            Format {
                rate: 48_000,
                channels: 1,
            },
        );
        assert_eq!(snapshot.recorded_ms(), 2_000);
        assert_eq!(
            snapshot.range(500, 1_500).expect("a supported rate").len(),
            16_000
        );
        assert_eq!(snapshot.range(0, 1_000).expect("a second").len(), 16_000);

        // 48 kHz stereo: two interleaved samples make one frame, so the same
        // second is still 48 000 frames and 16 000 output samples.
        let stereo = Sink::default();
        let frames = 48_000usize;
        let interleaved: Vec<f32> = (0..frames).flat_map(|_| [0.25, -0.25]).collect();
        stereo.push(Event::Samples(interleaved));
        let snapshot = Snapshot::new(
            stereo,
            Format {
                rate: 48_000,
                channels: 2,
            },
        );
        assert_eq!(snapshot.recorded_ms(), 1_000);
        let out = snapshot.range(0, 1_000).expect("a supported rate");
        assert_eq!(out.len(), 16_000);
        assert!(
            out.iter().all(|s| s.abs() < 0.05),
            "the two opposite channels average to silence"
        );
    }

    #[test]
    fn a_snapshot_does_not_disturb_the_samples_the_take_stops_with() {
        // P11 at its source: reading any amount of the take while it records
        // leaves what the recorder drains at the end byte-for-byte equal.
        let sink = Sink::default();
        let samples = tone(0.3, 1.0);
        sink.push(Event::Samples(samples.clone()));
        let snapshot = Snapshot::new(
            sink.clone(),
            Format {
                rate: 48_000,
                channels: 1,
            },
        );
        // One millisecond of audio is 16 samples at 16 kHz.
        for (end_ms, samples) in [(200u64, 3_200usize), (600, 9_600), (1_000, 16_000)] {
            assert_eq!(
                snapshot.range(0, end_ms).expect("a supported rate").len(),
                samples
            );
            assert_eq!(snapshot.recorded_ms(), 1_000);
        }
        assert_eq!(sink.take_samples(), samples);
    }

    #[test]
    fn the_recorder_snapshot_is_some_while_a_take_runs_and_none_after() {
        let (recorder, _) = recorder_with("snapshot-handle", vec![Event::Samples(tone(0.3, 0.1))]);
        assert!(recorder.snapshot().is_none());
        assert_eq!(recorder.start("w1:p2", None, None, None), Started::Began);
        let snapshot = recorder.snapshot().expect("a view of the running take");
        assert_eq!(snapshot.recorded_ms(), 100);
        assert_eq!(
            snapshot.range(0, 100).expect("a supported rate").len(),
            1_600
        );
        let take = recorder.stop().expect("a take");
        assert!(recorder.snapshot().is_none());
        std::fs::remove_file(&take.path).expect("remove the take");
    }

    #[test]
    fn a_recorder_whose_thread_is_gone_says_it_could_not_take_the_new_values() {
        let recorder = Recorder::spawn(
            || -> Box<dyn Source> { panic!("the source could not be made") },
            Audio::default(),
            takes_dir("gone"),
        );
        // The thread ends in the panic above; wait for its end to be seen.
        let mut taken = true;
        for _ in 0..200 {
            taken = recorder.reconfigure(Audio::default());
            if !taken {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            !taken,
            "a recorder whose thread is gone must not claim it took the values"
        );
    }
}
