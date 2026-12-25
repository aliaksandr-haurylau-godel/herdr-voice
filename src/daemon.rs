//! The long-lived half. It owns the listener and answers one frame per connection.
//!
//! Starting order matters and is the reverse of the intuitive one: connect first,
//! listen second. A stale socket file refuses connections while a live daemon
//! accepts them, so connecting is the only way to tell one from the other —
//! and reclaiming the name without checking would take it from a running daemon.
//! See `tasks/3/DESIGN_3.md`, section 3.

use std::io::BufReader;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use crate::bias;
use crate::capture::{Cancelled, Recorder, Started};
use crate::config;
use crate::context;
use crate::proto::{Reply, Request};
use crate::stt::{self, Engine};
use crate::transport::{self, Address, TransportError};

/// Whether the accept loop keeps going after this request.
#[derive(Debug, PartialEq, Eq)]
pub enum Control {
    Continue,
    Stop,
}

#[derive(Debug)]
pub enum Outcome {
    /// Another daemon holds the name; this process has nothing to do.
    AlreadyRunning(String),
    /// The loop ran and ended.
    Served,
}

/// Whether a request that arrives without a pane's context is worth a journal line.
/// `ping` (from `doctor`) and `reload` (from a popup) are not run from a keybinding.
pub fn wants_context_note(command: &str) -> bool {
    !matches!(command, "ping" | "reload")
}

/// Commands that deliver into a pane, and therefore need herdr to have named one.
/// `cancel` is not one of them: it stops whatever is recording, which needs no
/// target.
pub fn needs_target_pane(command: &str) -> bool {
    matches!(command, "dictate" | "ptt")
}

/// What the daemon can transcribe with, or why it cannot. Resolved once at start,
/// reported when a take finishes rather than at start-up: the daemon still has to
/// run for `cancel` and for `doctor`, which is where somebody finds out what to fix.
pub type Recognition = Result<Box<dyn Engine + Send + Sync>, String>;

/// What this daemon's take is doing, for display and for nothing else.
///
/// Written by the take path at every stage it enters, read by the drawing
/// thread. Nothing decides anything from it, so a stale or missed update costs
/// a wrong label for one interval and never a wrong take
/// (`tasks/40/DESIGN_40.md`, section 1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Activity {
    /// No take of this daemon's is running.
    Idle,
    /// A recording is open. `since` is stamped from `Runtime.clock`, so elapsed
    /// time is measured against that clock and no other.
    Recording {
        target: String,
        tab: Option<String>,
        since: crate::ptt::Stamp,
    },
    /// The recording is over and the take is in the pipeline. `since` is
    /// stamped from `Runtime.clock` when this stage is published, so each stage
    /// counts its own time.
    Working {
        target: String,
        tab: Option<String>,
        stage: Stage,
        since: crate::ptt::Stamp,
    },
}

/// The two pipeline stages worth displaying. Bias assembly and delivery are
/// not stages here: one takes fractions of a second, and the other announces
/// itself by the text appearing (`tasks/40/DESIGN_40.md`, section 10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Transcribing,
    Fixing,
}

/// Everything resolved once, at daemon start, and needed everywhere a take can
/// finish.
pub struct Runtime {
    pub recognition: Recognition,
    /// `[context] source`, checked once — the same shape `recognition` has, for
    /// the same reason: a configuration value that can be wrong is validated at
    /// start and the `Result` consulted per take, never re-parsed
    /// (`tasks/21/DESIGN_21.md`, section 2a, "why resolved once, not per take").
    pub bias_source: Result<bias::Source, String>,
    /// Where the known agent keeps its transcripts. Absent when the
    /// environment names no home directory, which leaves the transcript source
    /// nowhere to look — an ordinary miss, not a failure (design section 3).
    pub transcript_root: Option<std::path::PathBuf>,
    /// `[context]`'s three numeric keys, for the per-take bias string. Read
    /// once with the rest of the configuration, never per take.
    pub context: config::Context,
    /// The herdr binary the pane source runs, resolved once from
    /// `HERDR_BIN_PATH` the same way delivery resolves it.
    pub herdr_binary: String,
    pub deliverer: std::sync::Arc<dyn crate::delivery::Deliverer>,
    pub delivery_settings: crate::delivery::Settings,
    pub journal: Box<dyn Journal>,
    /// The rewrite engine the configuration resolved to at start, or why none
    /// is available. Resolved once, the same reason `recognition` is
    /// (`tasks/36/DESIGN_36.md`, section 1).
    pub rewrite: crate::rewrite::Resolution,
    /// The live preview's resolved side: keys, engine, clock, display slot and
    /// journal handle.
    pub preview: crate::preview::Runtime,
    /// The preview poller of the hold that is recording, when preview is on
    /// and a hold is live. Stopped and joined before the take is stopped.
    pub poller: std::sync::Mutex<Option<crate::preview::poller::Poller>>,
    /// The preview sessions of the take recording now or left behind by the
    /// last take, per pane, when preview is on: a kept preview in one pane
    /// survives a take in another. Shared with each poller thread.
    pub preview_sessions:
        std::sync::Mutex<std::collections::BTreeMap<String, std::sync::Arc<PreviewSession>>>,
    /// `[rewrite] skip_if_plain`, read once with the rest of the
    /// configuration.
    pub skip_if_plain: bool,
    /// `[rewrite] sentence_case`, read once with the rest of the configuration.
    pub sentence_case: bool,
    /// Whether the "rewrite unavailable" notice has already been given once
    /// in this daemon's lifetime — `Relaxed` is enough: the worst case under
    /// concurrent takes is two notices instead of one, not a correctness
    /// failure (`tasks/36/DESIGN_36.md`, section 3).
    pub told: std::sync::atomic::AtomicBool,
    /// Where this mechanism's take is in its life — nothing, a device being
    /// opened, a key down, or a take in the pipeline. In memory on purpose: a
    /// file would bring back the truncated read the prototype lost recordings
    /// to. Four states rather than two because a recording exists for longer
    /// than a key is down (`crate::ptt::HoldState`). Behind an `Arc` because
    /// the preview's display callback reads it on the poller thread to tell a
    /// hold from a tap.
    pub hold: std::sync::Arc<std::sync::Mutex<crate::ptt::HoldState>>,
    /// The pane of a dictate take in its pipeline — the recorder stopped and
    /// the take not yet delivered — when one is: the hold state is idle for it
    /// because it is not a hold. Claimed under the hold guard so a `ptt` or
    /// `cancel` cannot race the pipeline.
    pub dictating: std::sync::Mutex<Option<String>>,
    /// `[ptt]`, read once with the rest of the configuration. The watcher is
    /// what compares a hold against these two durations.
    pub ptt: crate::ptt::Settings,
    /// Behind an `Arc` because the watcher thread holds it too.
    pub clock: std::sync::Arc<dyn crate::ptt::Clock>,
    /// What the take path is doing, for the drawing thread to read. Display
    /// only: nothing in the take path reads it back.
    pub activity: std::sync::Mutex<Activity>,
    /// `[ui]`, read once with the rest of the configuration. The drawing thread
    /// reads all three of its indicator keys from here.
    ///
    /// `toasts` therefore exists in two places, here and on
    /// `delivery_settings`, which is where delivery reads it today. The
    /// duplication is deliberate and bounded: delivery goes on reading what it
    /// already reads, and unifying the two belongs to whoever next touches
    /// `delivery::Settings`.
    pub ui: crate::config::Ui,
    /// Where a take's record goes, or `None` when `[record] transcripts` is off.
    /// An `Option` rather than a flag beside a path: with the key off there is
    /// then no writer to call, so nothing in the take path can forget to check.
    pub records: Option<crate::record::Records>,
    /// The directory a take's files live in. Held separately from `records`
    /// because the bound on what accumulates there runs whether or not
    /// `[record] transcripts` is on.
    pub takes: std::path::PathBuf,
    /// The configuration this daemon is running on: what was read at start, with
    /// `[audio]` replaced each time a reload applies it. A section whose value in
    /// the file differs from this one and that a reload cannot apply is reported
    /// as needing a restart every time, because this still holds the old value.
    pub running: std::sync::Mutex<crate::config::Config>,
}

/// The two context fields `Runtime` holds, resolved from the loaded
/// configuration and the environment. Separate from `start()` so that the
/// resolution can be tested without binding a socket.
pub fn bias_settings(
    context: &config::Context,
    vars: &config::Vars,
) -> (Result<bias::Source, String>, Option<std::path::PathBuf>) {
    let source = bias::source::resolve(&context.source);
    let root = vars.home.as_ref().map(|home| {
        std::path::PathBuf::from(home)
            .join(".claude")
            .join("projects")
    });
    (source, root)
}

pub fn answer(request: &Request, recorder: &Recorder, runtime: &Runtime) -> (Reply, Control) {
    match request.command.as_str() {
        // Answers without reading a context or touching a take. `doctor` sends it
        // to learn that a request is served, and a probe must be safe to send
        // while somebody is speaking.
        "ping" => (Reply::Ok("pong".to_string()), Control::Continue),
        "stop" => (Reply::Ok("stopping".to_string()), Control::Stop),
        "cancel" => (cancel(recorder, runtime), Control::Continue),
        "reload" => (
            reload_from(
                config::directory(&config::Vars::from_env()).as_deref(),
                recorder,
                runtime,
            ),
            Control::Continue,
        ),
        command if needs_target_pane(command) => {
            if command == "ptt" && runtime.ptt.toggle {
                return (
                    ptt_toggle(recorder, runtime, &request.context),
                    Control::Continue,
                );
            }
            // A repeat that arrives is evidence the key is down, whatever its
            // payload turns out to say. The context answers where the take
            // goes, and that was settled when the hold began.
            let refreshed = if command == "ptt" {
                refresh_hold(runtime)
            } else {
                None
            };
            match context::parse(&request.context) {
                Err(why) => {
                    if let Some(target) = &refreshed {
                        runtime
                            .journal
                            .write(&unreadable_repeat_line(target, &why.to_string()));
                    }
                    (Reply::Error(why.to_string()), Control::Continue)
                }
                Ok(invocation) => match invocation.target_pane() {
                    None => {
                        if let Some(target) = &refreshed {
                            runtime.journal.write(&unreadable_repeat_line(
                                target,
                                "the invocation context names no focused pane",
                            ));
                        }
                        (
                            Reply::Error(
                                "the invocation context names no focused pane; \
                                 invoke this from a pane running an agent"
                                    .to_string(),
                            ),
                            Control::Continue,
                        )
                    }
                    Some(pane) if command == "dictate" => (
                        dictate(
                            recorder,
                            runtime,
                            pane,
                            invocation.focused_pane_cwd.as_deref(),
                            invocation.focused_pane_agent.as_deref(),
                            invocation.tab_id.as_deref(),
                        ),
                        Control::Continue,
                    ),
                    Some(pane) if command == "ptt" => (
                        ptt(
                            recorder,
                            runtime,
                            pane,
                            invocation.focused_pane_cwd.as_deref(),
                            invocation.focused_pane_agent.as_deref(),
                            invocation.tab_id.as_deref(),
                        ),
                        Control::Continue,
                    ),
                    Some(_) => (
                        Reply::Ok(format!("{command}: not implemented yet")),
                        Control::Continue,
                    ),
                },
            }
        }
        other => (
            Reply::Error(format!("unknown command: {other}")),
            Control::Continue,
        ),
    }
}

/// The reply for a recording that was cancelled, whichever request asks.
fn cancelled_message(target: &str) -> String {
    format!("cancelled the recording for {target}; nothing was transcribed or delivered")
}

/// Throws away the take that is recording, if there is one.
///
/// The hold guard is taken once and kept from the check until the recorder has
/// answered, so a `ptt` cannot claim a hold and start the recorder in between
/// and have its take discarded here (`tasks/18/DESIGN_18.md`, decision 5). The
/// recorder thread never takes that guard, so holding it across the call cannot
/// deadlock. A toggle recording is only marked; the watcher ends it. Without
/// one, and in hold mode, a hold is refused, not ended: ending one at once is
/// issue #55.
fn cancel(recorder: &Recorder, runtime: &Runtime) -> Reply {
    let cancelled = {
        let mut state = hold_of(runtime);
        if runtime.ptt.toggle {
            if let Some(reply) = cancel_toggle_recording(&mut state, runtime) {
                return reply;
            }
        }
        match cancel_hold(recorder, runtime, &state) {
            Ok(cancelled) => cancelled,
            Err(reply) => return reply,
        }
    };
    cancelled_reply(runtime, cancelled)
}

/// Marks a toggle recording cancelled, or refuses a `cancel` after the take
/// reached its pipeline. `None` means no toggle recording exists, so `cancel`
/// takes the same path as hold mode. The caller holds the hold guard.
///
/// The mark is the whole of `cancel`'s work on a recording: the watcher is
/// the only thread that ends one. A live recording moves to `Ending` at once,
/// as the ending press does, so presses and `dictate` are refused while its
/// preview and take are cleaned up; a device still opening keeps the mark on
/// `Opening` until `begin_toggle_take` promotes it. A second `cancel` gets the
/// same reply at once.
fn cancel_toggle_recording(state: &mut crate::ptt::HoldState, runtime: &Runtime) -> Option<Reply> {
    match &mut *state {
        crate::ptt::HoldState::Opening(hold) => {
            let target = hold.target.clone();
            hold.cancelled = true;
            // No preview starts for this take any more, so one tracked in the
            // pane is an earlier take's: whoever ends this one, the daemon's
            // stop included, reads the box before erasing it.
            carry_kept_preview(runtime, &target);
            runtime.clock.wake();
            Some(Reply::Ok(cancelled_message(&target)))
        }
        crate::ptt::HoldState::Live(hold) => {
            let target = hold.target.clone();
            hold.cancelled = true;
            let claimed = std::mem::take(&mut *state);
            if let crate::ptt::HoldState::Live(hold) = claimed {
                *state = crate::ptt::HoldState::Ending(hold);
            }
            runtime.clock.wake();
            Some(Reply::Ok(cancelled_message(&target)))
        }
        crate::ptt::HoldState::Ending(hold) if hold.cancelled => {
            Some(Reply::Ok(cancelled_message(&hold.target)))
        }
        crate::ptt::HoldState::Ending(hold) => {
            Some(Reply::Error(toggle_pipeline_refusal(&hold.target)))
        }
        crate::ptt::HoldState::Idle | crate::ptt::HoldState::Settled(_) => None,
    }
}

/// `cancel` when no toggle recording exists, run under the hold guard its
/// caller holds: a hold is refused while it has a take, and a dictate recording
/// is discarded and kept previews cleared. `Err` carries the refusal to answer
/// with.
fn cancel_hold(
    recorder: &Recorder,
    runtime: &Runtime,
    state: &crate::ptt::HoldState,
) -> Result<Cancelled, Reply> {
    if let Some(why) = hold_refusal(state) {
        return Err(Reply::Error(why));
    }
    if let Some(target) = dictating_pane(runtime) {
        return Err(Reply::Error(format!(
            "the dictation for {target} is still being transcribed; wait for it to land"
        )));
    }
    let cancelled = recorder.cancel();
    // A preview kept in its pane after a failed take is the box's only
    // content: cancel clears it and makes no other herdr call. Kept under
    // the hold guard so a ptt cannot start a new preview between the
    // refusal check and the erase.
    erase_preview(runtime, None);
    Ok(cancelled)
}

/// The reply `cancel` gives for what it discarded: a `Recording` indicator
/// the discarded take left goes idle, and the reply names the take.
fn cancelled_reply(runtime: &Runtime, cancelled: Cancelled) -> Reply {
    match cancelled {
        Cancelled::NothingRunning => Reply::Ok("nothing to cancel".to_string()),
        Cancelled::Discarded { target } => {
            publish_idle_if_recording(runtime, &target);
            Reply::Ok(cancelled_message(&target))
        }
    }
}

/// What a reload would do, given what the daemon runs and what the file now says.
pub struct ReloadPlan {
    /// The new `[audio]`, when it differs.
    pub audio: Option<crate::config::Audio>,
    /// Every other section that differs: only a restart applies it.
    pub restart: Vec<&'static str>,
}

pub fn plan_reload(running: &config::Config, loaded: &config::Config) -> ReloadPlan {
    let mut restart = Vec::new();
    if running.stt != loaded.stt {
        restart.push("stt");
    }
    if running.rewrite != loaded.rewrite {
        restart.push("rewrite");
    }
    if running.ui != loaded.ui {
        restart.push("ui");
    }
    if running.delivery != loaded.delivery {
        restart.push("delivery");
    }
    if running.preview != loaded.preview {
        restart.push("preview");
    }
    if running.context != loaded.context {
        restart.push("context");
    }
    if running.ptt != loaded.ptt {
        restart.push("ptt");
    }
    if running.record != loaded.record {
        restart.push("record");
    }
    ReloadPlan {
        audio: (running.audio != loaded.audio).then(|| loaded.audio.clone()),
        restart,
    }
}

/// `reload`: read the configuration file again, apply what can be applied
/// between takes, and say what was and what needs a restart.
///
/// This runs on the connection's thread, not on the recorder's, and is asked for
/// by a popup after it wrote the file, so reading the file here puts no file access
/// on the path of a keypress (the reason the daemon reads once, at start).
pub fn reload_from(
    directory: Option<&std::path::Path>,
    recorder: &Recorder,
    runtime: &Runtime,
) -> Reply {
    let loaded = config::load(directory);
    match &loaded.source {
        config::Source::Invalid { path, why } => {
            return Reply::Error(format!(
                "{} does not parse: {why}; nothing was changed. Fix the file and try again",
                path.display()
            ))
        }
        // `load` reports an unreadable file the same way as an absent one. Applying
        // the defaults for a file that exists would reset the person's settings.
        config::Source::Defaults(Some(path))
            if std::fs::read_to_string(path)
                .is_err_and(|e| e.kind() != std::io::ErrorKind::NotFound) =>
        {
            return Reply::Error(format!(
                "cannot read {}; nothing was changed. Check its permissions and try again",
                path.display()
            ))
        }
        _ => {}
    }
    let mut running = match runtime.running.lock() {
        Ok(running) => running,
        Err(poisoned) => poisoned.into_inner(),
    };
    let plan = plan_reload(&running, &loaded.config);
    let mut applied = Vec::new();
    if let Some(audio) = plan.audio {
        if !recorder.reconfigure(audio.clone()) {
            return Reply::Error(
                "the recorder thread is gone; nothing was applied. Restart herdr".to_string(),
            );
        }
        running.audio = audio;
        applied.push("audio");
    }
    Reply::Ok(crate::reload::reply(&applied, &plan.restart))
}

/// One keypress of the dictation toggle, against the pane herdr named.
///
/// The pane is pinned here, when the take begins, and kept with it until delivery.
/// Choosing it at the end would follow the focus: somebody speaks looking at one
/// agent, switches while thinking, and the text lands in another.
///
/// `cwd` and `agent` are the target pane's working directory and the agent
/// running in it, read from the `Invocation` `answer` has already parsed — this
/// function never parses the invocation context itself.
fn dictate(
    recorder: &Recorder,
    runtime: &Runtime,
    pane: &str,
    cwd: Option<&str>,
    agent: Option<&str>,
    tab: Option<&str>,
) -> Reply {
    // A hold is not ended by the toggle. An action that ends a hold at once is
    // issue #55; doing it here would be that feature under another name.
    //
    // Refused for the whole life of the hold, the pipeline included. A
    // `dictate` accepted between the recorder being stopped and the take being
    // delivered finds the recorder idle, is told `AlreadyRunning` by nothing
    // and `Began` by the device, or — worse — takes the toggle's second half
    // and stops, transcribes and delivers the hold's own take, leaving the
    // watcher to report as failed a take that was in fact delivered.
    {
        let state = hold_of(runtime);
        if let Some(why) = refusal(&state, runtime.ptt.toggle) {
            return Reply::Error(why);
        }
        if let Some(target) = dictating_pane(runtime) {
            return Reply::Error(format!(
                "the dictation for {target} is still being transcribed; wait for it to land"
            ));
        }
    }
    match recorder.start(pane, cwd, agent, tab) {
        Started::Began => {
            publish(
                runtime,
                Activity::Recording {
                    target: pane.to_string(),
                    tab: tab.map(|t| t.to_string()),
                    since: runtime.clock.now(),
                },
            );
            Reply::Ok(format!("recording for {pane}"))
        }
        Started::CouldNotStart(why) => Reply::Error(why),
        Started::PreviousFailure(why) => Reply::Error(why),
        Started::AlreadyRunning => finish_already_running(recorder, runtime, pane),
    }
}

/// The toggle's second half for a take that was already recording: claim the
/// pipeline under the hold guard, stop the recorder, and transcribe and
/// deliver the take.
fn finish_already_running(recorder: &Recorder, runtime: &Runtime, pane: &str) -> Reply {
    // From the recorder stopping until the take is delivered this pipeline
    // owns the input boxes: a hold or cancel arriving meanwhile would race
    // its preview erase and its final text.
    if let Err(why) = begin_dictation(runtime, pane) {
        return Reply::Error(why);
    }
    match recorder.stop() {
        Err(why) => {
            end_dictation(runtime);
            // The take is over, however badly. Nothing else will clear the
            // Recording published when it began.
            publish(runtime, Activity::Idle);
            Reply::Error(why.to_string())
        }
        Ok(take) => {
            name_dictation(runtime, &take.target);
            publish(
                runtime,
                Activity::Working {
                    target: take.target.clone(),
                    tab: take.tab.clone(),
                    stage: Stage::Transcribing,
                    since: runtime.clock.now(),
                },
            );
            // Assembled here, where the take has just finished and
            // recognition is about to run on it. The collected string is
            // reported on without being written down
            // (`tasks/21/DESIGN_21.md`, section 9), then handed both to
            // recognition (issue #26) and to the rewrite step between
            // recognition and delivery (issue #36).
            let collected = take_bias(
                runtime,
                &take.target,
                take.cwd.as_deref(),
                take.agent.as_deref(),
            );
            let outcome = transcribe(runtime, &take, &collected.bias).0;
            end_dictation(runtime);
            outcome
        }
    }
}

/// Why `dictate` may not touch the recorder while a hold or a toggle take
/// exists, or `None` when this mechanism owns nothing. The `dictate` command
/// and its pipeline claim share it so that the two cannot say different things
/// about the same state. Hold-to-talk keeps its own words when toggle mode is
/// off.
fn refusal(state: &crate::ptt::HoldState, toggle: bool) -> Option<String> {
    if toggle {
        toggle_refusal(state)
    } else {
        hold_refusal(state)
    }
}

/// Why a command that acts on the recorder is refused while a hold exists, or
/// `None` when there is no hold. `dictate` and `cancel` share it so that the two
/// cannot say different things about the same state.
fn hold_refusal(state: &crate::ptt::HoldState) -> Option<String> {
    match state {
        crate::ptt::HoldState::Idle | crate::ptt::HoldState::Settled(_) => None,
        crate::ptt::HoldState::Opening(hold) | crate::ptt::HoldState::Live(hold) => Some(format!(
            "holding for {}: a key is being held, and the recording ends \
                 on its own when the key comes up",
            hold.target
        )),
        crate::ptt::HoldState::Ending(hold) => Some(format!(
            "holding for {}: the take that key produced is being \
             transcribed, and lands in that pane on its own",
            hold.target
        )),
    }
}

/// Why `dictate` is refused during a toggle take, or `None` when this
/// mechanism owns nothing. The text does not say a key is held, because in
/// toggle mode none is; it says what the recording's state is and what to do.
fn toggle_refusal(state: &crate::ptt::HoldState) -> Option<String> {
    match state {
        crate::ptt::HoldState::Idle | crate::ptt::HoldState::Settled(_) => None,
        crate::ptt::HoldState::Opening(hold)
        | crate::ptt::HoldState::Live(hold)
        | crate::ptt::HoldState::Ending(hold)
            if hold.cancelled =>
        {
            Some(toggle_cancelling_refusal(&hold.target))
        }
        crate::ptt::HoldState::Opening(hold) | crate::ptt::HoldState::Live(hold) => {
            if hold.end_press.is_some() {
                Some(toggle_pipeline_refusal(&hold.target))
            } else {
                Some(toggle_recording_refusal(&hold.target))
            }
        }
        crate::ptt::HoldState::Ending(hold) => Some(toggle_pipeline_refusal(&hold.target)),
    }
}

/// Refusal of `dictate` while a toggle recording runs.
fn toggle_recording_refusal(target: &str) -> String {
    format!("recording for {target}: press the push-to-talk key again to finish it")
}

/// Refusal of a press, `dictate` or `cancel` while the last take is still in
/// its pipeline.
fn toggle_pipeline_refusal(target: &str) -> String {
    format!("the take recorded for {target} is still being transcribed")
}

/// Refusal of a press or `dictate` while a cancelled toggle recording has not
/// been cleaned up yet.
fn toggle_cancelling_refusal(target: &str) -> String {
    format!("the recording for {target} is still being cancelled; try again in a moment")
}

/// Refusal of a toggle press while a `dictate` recording is already running.
fn toggle_already_running_refusal() -> String {
    "a take is already recording for another action; end it with `herdr-voice dictate` first"
        .to_string()
}

/// The one way the take path says what it is doing. A poisoned lock is
/// recovered rather than given up on, the same way `hold_of` recovers one: this
/// is display state, and refusing to publish it would strand a decoration on a
/// tab for the rest of the daemon's life.
fn publish(runtime: &Runtime, activity: Activity) {
    let mut held = runtime
        .activity
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *held = activity;
}

/// Ends the indicator's `Recording` when it is the one `cancel` just discarded.
/// Anything else is left alone: a different pane's take began in the meantime,
/// or a take is in the pipeline and shows `Working`, and a cancel does not
/// claim to have ended either. The check and the write share one lock.
fn publish_idle_if_recording(runtime: &Runtime, target: &str) {
    let mut held = runtime
        .activity
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if matches!(&*held, Activity::Recording { target: t, .. } if t == target) {
        *held = Activity::Idle;
    }
}

/// Move the hold's stamp forward, if there is one, and say which pane it
/// belongs to. Called before a `ptt` request's context is examined, so that a
/// request the daemon cannot read never becomes evidence that the key came up
/// (`tasks/17/DESIGN_17.md`, section 2a).
///
/// The returned target is what lets the refusal that follows be journalled
/// against the hold it did not end.
fn refresh_hold(runtime: &Runtime) -> Option<String> {
    // Read before the guard is taken: the clock is nothing the hold's lock has
    // to cover, and this path runs twelve times a second.
    let now = runtime.clock.now();
    let mut state = hold_of(runtime);
    match &mut *state {
        // A device still being opened is as much a hold as a live one. The
        // repeats that arrive during the open are this hold's repeats, and the
        // stamp they leave is the one the deadline is measured from.
        crate::ptt::HoldState::Opening(hold) | crate::ptt::HoldState::Live(hold) => {
            hold.last_poke = now;
            hold.pokes = hold.pokes.saturating_add(1);
            Some(hold.target.clone())
        }
        // A hold whose take is already in the pipeline is not continued by a
        // repeat: its stamp decides nothing any more, and there is no hold for
        // a refusal to be journalled against.
        crate::ptt::HoldState::Idle
        | crate::ptt::HoldState::Ending(_)
        | crate::ptt::HoldState::Settled(_) => None,
    }
}

/// The one way this file reads the hold, so that the four call sites cannot
/// drift apart. A poisoned lock is recovered with `into_inner()` everywhere: a
/// site that gave up instead would leave the recorder running with nothing left
/// to stop it and the watcher waiting an hour for a hold it can never see.
///
/// Poison is not reachable today — nothing fallible runs under this mutex, and
/// nothing may be added that does. Uniformity is what keeps that unreachability
/// from being the only thing standing between a lock and a stranded recording.
fn hold_of(runtime: &Runtime) -> std::sync::MutexGuard<'_, crate::ptt::HoldState> {
    runtime
        .hold
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The pane of a dictate take whose recorder has stopped and whose pipeline is
/// still running, if any. Read under the hold guard by `ptt` and `cancel`.
fn dictating_pane(runtime: &Runtime) -> Option<String> {
    runtime
        .dictating
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Claims the pipeline for a dictate take whose recording has ended, under the
/// hold guard so a `ptt` or `cancel` cannot slip in between the recorder
/// stopping and the delivery. A `ptt` that already holds the recorder or a
/// hold in its pipeline is refused with that state's reason, and a second
/// dictation is refused while the first keeps the claim. Only a transient
/// `Opening` claim from a `ptt` that lost to the running recorder settles back
/// to idle; the loop waits for that. In toggle mode an `Opening` take is a
/// real recording whose device is opening, so it is refused at once.
fn begin_dictation(runtime: &Runtime, pane: &str) -> Result<(), String> {
    loop {
        let state = hold_of(runtime);
        if !runtime.ptt.toggle && matches!(&*state, crate::ptt::HoldState::Opening(_)) {
            drop(state);
            std::thread::sleep(std::time::Duration::from_millis(5));
            continue;
        }
        if let Some(why) = refusal(&state, runtime.ptt.toggle) {
            return Err(why);
        }
        let mut dictating = runtime
            .dictating
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(target) = dictating.as_deref() {
            return Err(format!(
                "the dictation for {target} is still being transcribed; wait for it to land"
            ));
        }
        *dictating = Some(pane.to_string());
        return Ok(());
    }
}

/// Names the pinned pane of the dictation in its pipeline once the recorder
/// reports it.
fn name_dictation(runtime: &Runtime, pane: &str) {
    let _state = hold_of(runtime);
    let mut dictating = runtime
        .dictating
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if dictating.is_some() {
        *dictating = Some(pane.to_string());
    }
}

/// Ends the dictate pipeline claim.
fn end_dictation(runtime: &Runtime) {
    let _state = hold_of(runtime);
    *runtime
        .dictating
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}

/// One repeat of a held key.
///
/// The stamp has already been moved by `refresh_hold`, before this request's
/// context was read. What is left to decide is whether this repeat begins a
/// hold — and beginning one is the only thing here that does real work.
///
/// The hold's state is claimed *before* the device is opened, not after. A real
/// input takes hundreds of milliseconds to open and the key repeats twelve
/// times a second, so a dozen repeats arrive while the first one is still
/// inside `recorder.start`. Claiming the state afterwards left every one of
/// them looking at no hold at all: each asked the recorder to start, was told
/// `AlreadyRunning`, and was answered that a take was recording for another
/// action — naming a cause that did not exist.
///
/// The guard is never held across `recorder.start`: it decides what this
/// request is, and the work happens after it is dropped.
fn ptt(
    recorder: &Recorder,
    runtime: &Runtime,
    pane: &str,
    cwd: Option<&str>,
    agent: Option<&str>,
    tab: Option<&str>,
) -> Reply {
    let now = runtime.clock.now();
    {
        let mut state = hold_of(runtime);
        match &*state {
            // A repeat. The target stays what it was: the pane is pinned when
            // the hold begins, so that text does not follow the focus while
            // somebody is still speaking.
            crate::ptt::HoldState::Opening(hold) | crate::ptt::HoldState::Live(hold) => {
                return Reply::Ok(format!("holding for {}", hold.target))
            }
            // The key came up a release gap ago and that take is being
            // transcribed. Refused rather than queued, for the reason section 7
            // of the design refuses the other collision: starting a recording
            // now would start it at a moment nobody is pressing anything, and
            // holding the request would make `ptt` a request that waits for a
            // transcription.
            crate::ptt::HoldState::Ending(hold) => {
                return Reply::Error(format!(
                    "the take held for {} is still being transcribed; \
                     hold the key again once it lands",
                    hold.target
                ))
            }
            crate::ptt::HoldState::Idle | crate::ptt::HoldState::Settled(_) => {
                if let Some(target) = dictating_pane(runtime) {
                    return Reply::Error(format!(
                        "the dictation for {target} is still being transcribed; \
                         hold the key again once it lands"
                    ));
                }
                *state = crate::ptt::HoldState::Opening(crate::ptt::Hold {
                    target: pane.to_string(),
                    cwd: cwd.map(|c| c.to_string()),
                    agent: agent.map(|a| a.to_string()),
                    tab: tab.map(|t| t.to_string()),
                    began: now,
                    last_poke: now,
                    pokes: 1,
                    end_press: None,
                    cancelled: false,
                });
            }
        }
    }
    match recorder.start(pane, cwd, agent, tab) {
        Started::Began => {
            let live = {
                let mut state = hold_of(runtime);
                // Promoted, not rebuilt: the stamps the repeats that arrived
                // while the device was opening left behind are this hold's, and
                // the deadline is measured from them.
                let claimed = std::mem::take(&mut *state);
                match claimed {
                    crate::ptt::HoldState::Opening(hold) => {
                        let target = hold.target.clone();
                        *state = crate::ptt::HoldState::Live(hold);
                        Some(target)
                    }
                    // The daemon stopped while the device was opening and took
                    // the hold; there is nothing left to promote.
                    other => {
                        *state = other;
                        None
                    }
                }
            };
            publish(
                runtime,
                Activity::Recording {
                    target: pane.to_string(),
                    tab: tab.map(|t| t.to_string()),
                    since: now,
                },
            );
            if let Some(target) = live {
                start_preview(recorder, runtime, &target);
            }
            runtime.clock.wake();
            Reply::Ok(format!("holding for {pane}"))
        }
        refused => {
            {
                // No device opened, so nothing is recording. The claim this
                // request made has to go, or the watcher waits on a take that
                // does not exist and every repeat is answered as a hold.
                let mut state = hold_of(runtime);
                if matches!(&*state, crate::ptt::HoldState::Opening(_)) {
                    *state = crate::ptt::HoldState::Idle;
                }
            }
            runtime.clock.wake();
            match refused {
                Started::CouldNotStart(why) | Started::PreviousFailure(why) => Reply::Error(why),
                Started::AlreadyRunning => Reply::Error(
                    "a take is already recording for another action; \
                     end it with `herdr-voice dictate` before holding the key"
                        .to_string(),
                ),
                // The arm above is the only one that reaches here.
                Started::Began => Reply::Ok(format!("holding for {pane}")),
            }
        }
    }
}

/// One `ptt` request in toggle mode: a press of the key that starts or ends a
/// recording, or one of its repeats.
///
/// The context is parsed first and the decision, its state change and the
/// press stamp all move under the hold guard, so two requests arriving together
/// cannot both start or both end a recording. A request whose context cannot be
/// read still counts as part of the press it belongs to: a new press still
/// ends a recording that is running, and a repeat still moves the stamp. A
/// start refused because a dictation is still being transcribed stamps the
/// press too, so its repeats stay repeats once that dictation lands.
fn ptt_toggle(recorder: &Recorder, runtime: &Runtime, body: &[u8]) -> Reply {
    enum Step {
        Start {
            pane: String,
            cwd: Option<String>,
            agent: Option<String>,
            tab: Option<String>,
            since: crate::ptt::Stamp,
        },
        Finish {
            reply: Reply,
            wake: bool,
            line: Option<String>,
        },
    }

    let (invocation, pane, no_pane) = match context::parse(body) {
        Err(why) => (None, None, why.to_string()),
        Ok(invocation) => {
            let pane = invocation.target_pane().map(str::to_string);
            let why = if pane.is_none() {
                "the invocation context names no focused pane; \
                 invoke this from a pane running an agent"
                    .to_string()
            } else {
                String::new()
            };
            (Some(invocation), pane, why)
        }
    };

    let step = {
        let mut state = hold_of(runtime);
        // Sampled under the guard so a request queued behind a slow holder of
        // the guard is judged and stamped at the moment it is applied.
        let now = runtime.clock.now();
        match crate::ptt::toggle_press(now, &state, &runtime.ptt) {
            crate::ptt::Press::Start => {
                let Some(pane) = pane else {
                    // A press whose context cannot be read starts nothing,
                    // so it may stay unstamped: a readable repeat of the
                    // same press is a better start than none.
                    return Reply::Error(no_pane);
                };
                if let Some(target) = dictating_pane(runtime) {
                    // The refusal is this press's answer too: stamping it
                    // keeps its repeats from starting a recording when the
                    // dictation lands while the key is still held.
                    *state = crate::ptt::HoldState::Settled(now);
                    return Reply::Error(toggle_pipeline_refusal(&target));
                }
                let cwd = invocation
                    .as_ref()
                    .and_then(|invocation| invocation.focused_pane_cwd.clone());
                let agent = invocation
                    .as_ref()
                    .and_then(|invocation| invocation.focused_pane_agent.clone());
                let tab = invocation
                    .as_ref()
                    .and_then(|invocation| invocation.tab_id.clone());
                *state = crate::ptt::HoldState::Opening(crate::ptt::Hold {
                    target: pane.clone(),
                    cwd: cwd.clone(),
                    agent: agent.clone(),
                    tab: tab.clone(),
                    began: now,
                    last_poke: now,
                    pokes: 1,
                    end_press: None,
                    cancelled: false,
                });
                Step::Start {
                    pane,
                    cwd,
                    agent,
                    tab,
                    since: now,
                }
            }
            crate::ptt::Press::Repeat => {
                let mut line = None;
                let reply = if let crate::ptt::HoldState::Opening(hold)
                | crate::ptt::HoldState::Live(hold) = &mut *state
                {
                    hold.last_poke = now;
                    hold.pokes = hold.pokes.saturating_add(1);
                    let target = hold.target.clone();
                    if no_pane.is_empty() {
                        Reply::Ok(format!("recording for {target}"))
                    } else {
                        line = Some(toggle_unreadable_repeat_line(&target, &no_pane));
                        Reply::Error(no_pane)
                    }
                } else {
                    Reply::Ok(String::new())
                };
                Step::Finish {
                    reply,
                    wake: false,
                    line,
                }
            }
            crate::ptt::Press::End => {
                if let crate::ptt::HoldState::Opening(hold) | crate::ptt::HoldState::Live(hold) =
                    &mut *state
                {
                    hold.last_poke = now;
                    hold.end_press = Some(now);
                }
                let live = matches!(&*state, crate::ptt::HoldState::Live(_));
                if live {
                    let claimed = std::mem::take(&mut *state);
                    if let crate::ptt::HoldState::Live(hold) = claimed {
                        *state = crate::ptt::HoldState::Ending(hold);
                    }
                }
                let reply = if no_pane.is_empty() {
                    Reply::Ok(String::new())
                } else {
                    Reply::Error(no_pane)
                };
                Step::Finish {
                    reply,
                    wake: live,
                    line: None,
                }
            }
            crate::ptt::Press::Ignore => {
                stamp_press(&mut state, now);
                let reply = if no_pane.is_empty() {
                    Reply::Ok(String::new())
                } else {
                    Reply::Error(no_pane)
                };
                Step::Finish {
                    reply,
                    wake: false,
                    line: None,
                }
            }
            crate::ptt::Press::Busy => {
                let target = match &*state {
                    crate::ptt::HoldState::Opening(hold)
                    | crate::ptt::HoldState::Live(hold)
                    | crate::ptt::HoldState::Ending(hold) => hold.target.clone(),
                    crate::ptt::HoldState::Idle | crate::ptt::HoldState::Settled(_) => {
                        String::new()
                    }
                };
                stamp_press(&mut state, now);
                Step::Finish {
                    reply: Reply::Error(toggle_pipeline_refusal(&target)),
                    wake: false,
                    line: None,
                }
            }
            crate::ptt::Press::Cancelling => {
                let target = match &*state {
                    crate::ptt::HoldState::Opening(hold)
                    | crate::ptt::HoldState::Live(hold)
                    | crate::ptt::HoldState::Ending(hold) => hold.target.clone(),
                    crate::ptt::HoldState::Idle | crate::ptt::HoldState::Settled(_) => {
                        String::new()
                    }
                };
                stamp_press(&mut state, now);
                Step::Finish {
                    reply: Reply::Error(toggle_cancelling_refusal(&target)),
                    wake: false,
                    line: None,
                }
            }
        }
    };

    match step {
        Step::Start {
            pane,
            cwd,
            agent,
            tab,
            since,
        } => {
            let started = recorder.start(&pane, cwd.as_deref(), agent.as_deref(), tab.as_deref());
            begin_toggle_take(recorder, runtime, started, &pane, tab.as_deref(), since)
        }
        Step::Finish { reply, wake, line } => {
            if let Some(line) = line {
                runtime.journal.write(&line);
            }
            if wake {
                runtime.clock.wake();
            }
            reply
        }
    }
}

/// Moves whichever toggle press stamp exists to `now`. An `Idle` state holds
/// no stamp and is left alone.
fn stamp_press(state: &mut crate::ptt::HoldState, now: crate::ptt::Stamp) {
    match state {
        crate::ptt::HoldState::Opening(hold)
        | crate::ptt::HoldState::Live(hold)
        | crate::ptt::HoldState::Ending(hold) => hold.last_poke = now,
        crate::ptt::HoldState::Settled(last) => *last = now,
        crate::ptt::HoldState::Idle => {}
    }
}

/// Promotes a toggle recording whose device just opened, or settles a start
/// the recorder refused.
///
/// A second press or a `cancel` that arrived while the device opened left
/// `end_press` or `cancelled` on the hold: the recording goes straight to
/// `Ending`, so the watcher ends or discards it as soon as the device is open,
/// and no preview is started for it. Any preview already tracked in the pane
/// belongs to an earlier take, so it is marked carried on either outcome: its
/// erase reads the box first, whether this take ends while opening or starts
/// its own preview (which replaces the session when it can, and when there is
/// no snapshot leaves the kept one to be erased by that mark).
///
/// The hold guard stays held through the promotion, the indicator publish and
/// `start_preview`, so a cancel cannot slip in between them and leave a poller
/// started for a take it has already thrown away.
fn begin_toggle_take(
    recorder: &Recorder,
    runtime: &Runtime,
    started: Started,
    pane: &str,
    tab: Option<&str>,
    since: crate::ptt::Stamp,
) -> Reply {
    match started {
        Started::Began => {
            let cancelled_while_opening = {
                let mut state = hold_of(runtime);
                let claimed = std::mem::take(&mut *state);
                let (target, ending, cancelled) = match claimed {
                    crate::ptt::HoldState::Opening(hold) => {
                        let target = hold.target.clone();
                        let cancelled = hold.cancelled;
                        let ending = cancelled || hold.end_press.is_some();
                        *state = if ending {
                            crate::ptt::HoldState::Ending(hold)
                        } else {
                            crate::ptt::HoldState::Live(hold)
                        };
                        (Some(target), ending, cancelled)
                    }
                    // The daemon stopped while the device was opening and
                    // took the hold; there is nothing left to promote.
                    other => {
                        *state = other;
                        (None, false, false)
                    }
                };
                if let Some(target) = target {
                    carry_kept_preview(runtime, &target);
                    publish(
                        runtime,
                        Activity::Recording {
                            target: target.clone(),
                            tab: tab.map(std::string::ToString::to_string),
                            since,
                        },
                    );
                    if !ending {
                        start_preview(recorder, runtime, &target);
                    }
                }
                cancelled
            };
            runtime.clock.wake();
            if cancelled_while_opening {
                Reply::Ok(cancelled_message(pane))
            } else {
                Reply::Ok(format!("recording for {pane}"))
            }
        }
        refused => {
            {
                // No device opened for this start, so its claim has to go. The
                // press stamp stays, so repeats of this press start nothing
                // while a later press tries the device again. The daemon
                // stopping may have taken the hold while this start waited;
                // leave that alone.
                let mut state = hold_of(runtime);
                let claimed = std::mem::take(&mut *state);
                match claimed {
                    // `cancel` was answered for the recording that already
                    // owns the recorder. The watcher discards it, so no herdr
                    // call runs under this guard.
                    crate::ptt::HoldState::Opening(hold)
                        if hold.cancelled && matches!(refused, Started::AlreadyRunning) =>
                    {
                        *state = crate::ptt::HoldState::Ending(hold);
                        drop(state);
                        runtime.clock.wake();
                        return Reply::Ok(cancelled_message(pane));
                    }
                    crate::ptt::HoldState::Opening(hold) => {
                        *state = crate::ptt::HoldState::Settled(hold.last_poke);
                    }
                    other => *state = other,
                }
            }
            runtime.clock.wake();
            match refused {
                Started::CouldNotStart(why) | Started::PreviousFailure(why) => Reply::Error(why),
                Started::AlreadyRunning => Reply::Error(toggle_already_running_refusal()),
                Started::Began => Reply::Ok(format!("recording for {pane}")),
            }
        }
    }
}

/// Marks a preview tracked in `pane` as carried and unverified: the take that
/// just opened in the pane may start no preview of its own — it ended while
/// its device opened, or the recorder had no snapshot for it — so a preview
/// kept there by an earlier take is not this take's to erase by count.
fn carry_kept_preview(runtime: &Runtime, pane: &str) {
    let sessions = runtime
        .preview_sessions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(session) = sessions.get(pane) {
        session.carried_unverified.store(true, Ordering::SeqCst);
    }
}

/// Ends a hold when the repeats stop, and in toggle mode also discards a
/// recording that `cancel` marked.
///
/// One thread for the daemon's life: a hold is a singleton, because the
/// recorder serves one take at a time. The pipeline runs here too, and it takes
/// seconds. Those seconds are not a gap in which the mechanism holds nothing:
/// the hold moves to `Ending` before the recorder is stopped and back to `Idle`
/// only after delivery, so a `ptt` or a `dictate` arriving inside them is
/// refused instead of finding an idle recorder and starting a second take.
fn watch(recorder: Arc<Recorder>, runtime: Arc<Runtime>, stop: Arc<AtomicBool>) {
    loop {
        if stop.load(Ordering::SeqCst) {
            finish_on_shutdown(&recorder, &runtime);
            return;
        }
        let now = runtime.clock.now();
        let decision = crate::ptt::decide(now, &hold_of(&runtime), &runtime.ptt);
        match decision {
            crate::ptt::Decision::Idle => runtime.clock.wait_until(now.saturating_add(3_600_000)),
            crate::ptt::Decision::KeepWaiting { until } => runtime.clock.wait_until(until),
            crate::ptt::Decision::Release { held_ms } => {
                let Some(hold) = begin_ending(&runtime) else {
                    continue;
                };
                if runtime.ptt.toggle && hold.cancelled {
                    discard_cancelled_take(&recorder, &runtime, &hold);
                    finish_ending(&runtime);
                    continue;
                }
                if runtime.ptt.toggle {
                    runtime
                        .journal
                        .write(&toggle_ended_line(&hold.target, held_ms));
                } else {
                    runtime
                        .journal
                        .write(&released_line(&hold.target, held_ms, hold.pokes));
                }
                end_take(&recorder, &runtime, &hold);
                finish_ending(&runtime);
            }
            crate::ptt::Decision::TooShort { held_ms } => {
                let Some(hold) = begin_ending(&runtime) else {
                    continue;
                };
                runtime.journal.write(&too_short_line(
                    &hold.target,
                    held_ms,
                    runtime.ptt.min_hold_ms,
                ));
                discard_take(&recorder, &runtime, &hold, held_ms);
                finish_ending(&runtime);
            }
        }
    }
}

/// The daemon is going away with a key still down. This is not a release: no
/// repeat stopped arriving, so nothing here says the key came up. The recording
/// is stopped and kept, and the journal names where it is.
///
/// A hold whose device was still being opened is taken too. The `ptt` request
/// that claimed it finds nothing left to promote and answers as it would have,
/// and the recording it opened, if it opened one, outlives nothing: the process
/// is on its way out.
///
/// A cancelled toggle recording is thrown away instead: nothing is kept and
/// nothing is named as kept, and its live preview leaves the box the same way
/// the watcher's own discard erases it.
fn finish_on_shutdown(recorder: &Recorder, runtime: &Runtime) {
    let Some(hold) = take_hold(runtime) else {
        return;
    };
    if hold.cancelled {
        discard_cancelled_take(recorder, runtime, &hold);
        return;
    }
    let poller = request_preview_stop(runtime);
    let stopped = recorder.stop();
    join_preview(runtime, poller);
    // Abandoned is one of the ways a take ends, and the drawing thread is
    // joined after this: its last look must not find a take still running.
    publish(runtime, Activity::Idle);
    match stopped {
        Ok(take) => {
            let path = take.path.display().to_string();
            let line = if runtime.ptt.toggle {
                toggle_kept_on_shutdown_line(&hold.target, &path)
            } else {
                kept_on_shutdown_line(&hold.target, &path)
            };
            runtime.journal.write(&line);
        }
        Err(why) => {
            let why = why.to_string();
            let line = if runtime.ptt.toggle {
                toggle_shutdown_lost_line(&hold.target, &why)
            } else {
                shutdown_lost_line(&hold.target, &why)
            };
            runtime.journal.write(&line);
        }
    }
}

/// Clear the hold and return it, at whatever stage it had reached, so no second
/// path can act on the same one.
///
/// Only shutdown uses this. A release goes through `begin_ending`, which keeps
/// the state saying a take of this mechanism exists for as long as the pipeline
/// runs.
fn take_hold(runtime: &Runtime) -> Option<crate::ptt::Hold> {
    let mut state = hold_of(runtime);
    match std::mem::take(&mut *state) {
        crate::ptt::HoldState::Idle | crate::ptt::HoldState::Settled(_) => None,
        crate::ptt::HoldState::Opening(hold)
        | crate::ptt::HoldState::Live(hold)
        | crate::ptt::HoldState::Ending(hold) => Some(hold),
    }
}

/// Move a live hold into the pipeline and hand back a copy of it.
///
/// The state stays non-idle for the whole of the stopping, the transcription
/// and the delivery. That is the window a `dictate` used to land in and take the
/// hold's own take for itself, and the one a `ptt` used to land in and start a
/// second recording that nothing could time.
///
/// In toggle mode the request thread has already moved the state to `Ending`
/// when the second press or a `cancel` arrived, so the watcher takes the hold
/// from there and leaves the state in `Ending` until the pipeline or the
/// cancelled cleanup is done.
fn begin_ending(runtime: &Runtime) -> Option<crate::ptt::Hold> {
    let mut state = hold_of(runtime);
    if runtime.ptt.toggle {
        return match &*state {
            crate::ptt::HoldState::Ending(hold) => Some(hold.clone()),
            _ => None,
        };
    }
    match std::mem::take(&mut *state) {
        crate::ptt::HoldState::Live(hold) => {
            *state = crate::ptt::HoldState::Ending(hold.clone());
            Some(hold)
        }
        other => {
            *state = other;
            None
        }
    }
}

/// The pipeline or the cancelled cleanup is done and this mechanism holds
/// nothing again. Anything but `Ending` is left alone: it was put there by
/// something that is not this take, and is not this call's to clear.
///
/// In toggle mode the state becomes `Settled` with the latest press stamp,
/// because repeats of the ending press may still be arriving and must not
/// start a second recording.
fn finish_ending(runtime: &Runtime) {
    let mut state = hold_of(runtime);
    if runtime.ptt.toggle {
        let taken = std::mem::take(&mut *state);
        *state = match taken {
            crate::ptt::HoldState::Ending(hold) => crate::ptt::HoldState::Settled(hold.last_poke),
            other => other,
        };
        return;
    }
    if matches!(&*state, crate::ptt::HoldState::Ending(_)) {
        *state = crate::ptt::HoldState::Idle;
    }
}

/// The preview's delivery side for one take: the deliverer shared with the
/// poller thread, and the one journal line a failed preview herdr call gets.
pub(crate) struct PreviewSession {
    deliverer: std::sync::Arc<crate::delivery::PreviewDeliverer>,
    journal: std::sync::Arc<dyn Journal>,
    reported: AtomicBool,
    /// True while the tracked text is a kept preview carried from a past take
    /// in the same pane and not yet checked against the box in this take.
    carried_unverified: AtomicBool,
}

impl PreviewSession {
    fn new(
        deliverer: std::sync::Arc<crate::delivery::PreviewDeliverer>,
        journal: std::sync::Arc<dyn Journal>,
    ) -> Self {
        Self {
            deliverer,
            journal,
            reported: AtomicBool::new(false),
            carried_unverified: AtomicBool::new(false),
        }
    }

    /// The session of a new take that starts from a kept preview in its pane.
    fn carried(
        deliverer: std::sync::Arc<crate::delivery::PreviewDeliverer>,
        journal: std::sync::Arc<dyn Journal>,
    ) -> Self {
        let session = Self::new(deliverer, journal);
        session.carried_unverified.store(true, Ordering::SeqCst);
        session
    }

    /// Shows `text`, first checking a carried kept preview against the box
    /// once: intact keeps the tracked text, a prefix keeps that much, and a
    /// box changed otherwise or unreadable is left in place with one journal
    /// line while the new text starts after it.
    fn show(&self, text: &str, binary: &str, bound: std::time::Duration) {
        if self.carried_unverified.swap(false, Ordering::SeqCst) {
            let pane = self.deliverer.pane();
            match box_state(&self.deliverer, binary, bound) {
                BoxState::Unreadable(why) => {
                    self.journal.write(&preview_not_erased_line(pane, &why));
                    self.deliverer.retain_prefix(0);
                }
                BoxState::Changed => {
                    self.journal.write(&preview_left_in_place_line(pane));
                    self.deliverer.retain_prefix(0);
                }
                BoxState::Intact => {}
                BoxState::Prefix(graphemes) => self.deliverer.retain_prefix(graphemes),
            }
        }
        if let Err(why) = self.deliverer.show(text) {
            self.report(&why);
        }
    }

    fn carried_unverified(&self) -> bool {
        self.carried_unverified.load(Ordering::SeqCst)
    }

    /// Erases a live take's own preview before delivery, trusting the tracked
    /// count: the box holds the last display text the deliverer sent.
    fn erase_live(&self) {
        if let Err(why) = self.deliverer.erase_all() {
            self.report(&why);
        }
    }

    /// Erases a cancelled live take's own preview with the trusted tracked
    /// count, wording a failure the way a cancel does. Returns whether the
    /// session is settled; a failed erase stays tracked for a later cancel to
    /// retry.
    fn erase_live_cancelled(&self) -> bool {
        match self.deliverer.erase_all() {
            Ok(()) => true,
            Err(why) => {
                self.journal.write(&preview_erase_failed_line(
                    self.deliverer.pane(),
                    &why,
                    KeptEraseMode::Cancel,
                ));
                false
            }
        }
    }

    /// Erases a preview a past take left in the box, after reading the box:
    /// only the part of the sent preview the box still ends with is erased,
    /// and nothing is erased when the box changed or could not be read.
    /// Returns whether the session is settled (forget it) or should stay
    /// tracked so a later cancel can retry.
    fn erase_kept(&self, binary: &str, bound: std::time::Duration, mode: KeptEraseMode) -> bool {
        if !self.has_text() {
            return true;
        }
        let pane = self.deliverer.pane();
        match box_state(&self.deliverer, binary, bound) {
            BoxState::Unreadable(why) => {
                self.journal.write(&preview_not_erased_line(pane, &why));
                false
            }
            BoxState::Changed => {
                self.journal.write(&preview_left_in_place_line(pane));
                true
            }
            BoxState::Intact => self.erase_matched(crate::delivery::KeptMatch::Whole, mode),
            BoxState::Prefix(graphemes) => {
                self.erase_matched(crate::delivery::KeptMatch::Prefix(graphemes), mode)
            }
        }
    }

    fn erase_matched(&self, matched: crate::delivery::KeptMatch, mode: KeptEraseMode) -> bool {
        match self.deliverer.erase_matched(matched) {
            Ok(()) => true,
            Err(why) => {
                self.journal.write(&preview_erase_failed_line(
                    self.deliverer.pane(),
                    &why,
                    mode,
                ));
                false
            }
        }
    }

    fn report(&self, why: &crate::delivery::DeliveryError) {
        if self.reported.swap(true, Ordering::SeqCst) {
            return;
        }
        self.journal
            .write(&preview_delivery_failed_line(self.deliverer.pane(), why));
    }

    /// Whether the preview put text in its pane that is still there.
    fn has_text(&self) -> bool {
        self.deliverer.sent_graphemes() > 0
    }
}

/// How a preview's erase failure is worded: `cancel` clears boxes and cancels
/// no take, while a take about to deliver is still on its way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeptEraseMode {
    Cancel,
    Deliver,
}

/// What the box's recent text holds of a deliverer's tracked preview.
enum BoxState {
    /// The box ends with the whole sent preview.
    Intact,
    /// The box ends with this many graphemes from the start of the sent preview.
    Prefix(usize),
    /// The box does not end with any part of the sent preview.
    Changed,
    /// The pane could not be read; the text is the reason for the journal line.
    Unreadable(String),
}

/// Reads `pane`'s recent text and compares it with `deliverer`'s tracked
/// preview. The read is bounded by `bound` and its output by
/// `bias::pane::PANE_LINES`.
fn box_state(
    deliverer: &crate::delivery::PreviewDeliverer,
    binary: &str,
    bound: std::time::Duration,
) -> BoxState {
    let pane = deliverer.pane();
    match crate::bias::pane::read_within(pane, crate::bias::pane::PANE_LINES, binary, bound) {
        Err(why) => BoxState::Unreadable(format!(
            "reading the input box failed ({})",
            why.to_string().replace('\n', " ")
        )),
        Ok(box_text) => match deliverer.kept_match(&box_text) {
            crate::delivery::KeptMatch::Whole => BoxState::Intact,
            crate::delivery::KeptMatch::Prefix(graphemes) => BoxState::Prefix(graphemes),
            crate::delivery::KeptMatch::Changed => BoxState::Changed,
        },
    }
}

/// Starts the live preview's poller for the hold that just went live, writing
/// into the hold's pinned pane. Nothing happens when preview is off or the
/// configured engine cannot provide it.
fn start_preview(recorder: &Recorder, runtime: &Runtime, pane: &str) {
    if !runtime.preview.wanted() {
        return;
    }
    let Some(snapshot) = recorder.snapshot() else {
        return;
    };
    // A preview left in this pane by the last take may still be in the box:
    // the new deliverer starts from that text, so its first update replaces
    // it instead of being typed after it. The box is read only on that first
    // update, off the ptt thread: a hold that ends before any update leaves
    // the kept preview untouched for `cancel` or the next take to verify.
    let carried = {
        let held = runtime
            .preview_sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        held.get(pane)
            .filter(|session| session.has_text())
            .map(|session| std::sync::Arc::clone(&session.deliverer))
    };
    let session = std::sync::Arc::new(match carried {
        Some(deliverer) => {
            PreviewSession::carried(deliverer, std::sync::Arc::clone(&runtime.preview.journal))
        }
        None => PreviewSession::new(
            fresh_preview_deliverer(runtime, pane),
            std::sync::Arc::clone(&runtime.preview.journal),
        ),
    });
    let shown = std::sync::Arc::clone(&session);
    let hold = std::sync::Arc::clone(&runtime.hold);
    let min_hold_ms = runtime.ptt.min_hold_ms;
    let toggle = runtime.ptt.toggle;
    let herdr_binary = runtime.herdr_binary.clone();
    let on_display = Box::new(move |text: String| {
        // A hold shorter than `min_hold_ms` is a tap whose recording is
        // discarded, and a tap must not write into the box. The hold's own
        // stamps say whether it can still turn out to be one. A toggle
        // recording has no minimum length, so its preview shows from the
        // first poll.
        let long_enough = {
            let state = hold
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match &*state {
                crate::ptt::HoldState::Opening(hold)
                | crate::ptt::HoldState::Live(hold)
                | crate::ptt::HoldState::Ending(hold) => {
                    toggle || hold.last_poke.saturating_sub(hold.began) >= min_hold_ms
                }
                crate::ptt::HoldState::Idle | crate::ptt::HoldState::Settled(_) => false,
            }
        };
        if long_enough {
            shown.show(&text, &herdr_binary, crate::bias::pane::BOUND);
        }
    });
    let Some(poller) = runtime.preview.begin(snapshot, on_display) else {
        return;
    };
    runtime
        .preview_sessions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(pane.to_string(), session);
    let previous = runtime
        .poller
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .replace(poller);
    drop(previous);
}

fn fresh_preview_deliverer(
    runtime: &Runtime,
    pane: &str,
) -> std::sync::Arc<crate::delivery::PreviewDeliverer> {
    std::sync::Arc::new(crate::delivery::PreviewDeliverer::new(
        pane.to_string(),
        std::sync::Arc::clone(&runtime.deliverer),
    ))
}

/// Erases the previews a take left in input boxes: the live toggle recording
/// the watcher discarded in `live_pane` (trusting its tracked count, as
/// delivery does, unless it still carries an unverified kept preview) and
/// every kept preview from a past take, each after reading its box (see
/// `PreviewSession::erase_kept`). A session whose box could not be read or
/// whose erase failed stays tracked, so a later cancel can retry. The live
/// take's poller has been stopped and joined before this runs, so nothing can
/// type into a box after it is erased.
fn erase_preview(runtime: &Runtime, live_pane: Option<&str>) {
    let sessions: Vec<(String, std::sync::Arc<PreviewSession>)> = {
        let mut held = runtime
            .preview_sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::mem::take(&mut *held).into_iter().collect()
    };
    for (pane, session) in sessions {
        let settled = if Some(pane.as_str()) == live_pane && !session.carried_unverified() {
            session.erase_live_cancelled()
        } else {
            session.erase_kept(
                &runtime.herdr_binary,
                crate::bias::pane::BOUND,
                KeptEraseMode::Cancel,
            )
        };
        if !settled {
            runtime
                .preview_sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(pane, session);
        }
    }
}

/// Erases the preview in `pane` before a take delivers there: the live
/// hold's own preview on the `Ending` path, trusting the tracked count, or a
/// kept preview — while the hold is idle, a dictate take's path, and on
/// `Ending` when the hold carried a kept preview it never updated — only
/// after reading the box. A preview kept in another pane stays tracked for
/// `cancel`, and a live hold's preview is never taken.
fn erase_preview_in(runtime: &Runtime, pane: &str) {
    let kept = {
        let state = hold_of(runtime);
        match &*state {
            crate::ptt::HoldState::Idle | crate::ptt::HoldState::Settled(_) => true,
            crate::ptt::HoldState::Ending(hold) => {
                if hold.target != pane {
                    return;
                }
                false
            }
            crate::ptt::HoldState::Opening(_) | crate::ptt::HoldState::Live(_) => return,
        }
    };
    let session = runtime
        .preview_sessions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(pane);
    let Some(session) = session else {
        return;
    };
    if kept || session.carried_unverified() {
        session.erase_kept(
            &runtime.herdr_binary,
            crate::bias::pane::BOUND,
            KeptEraseMode::Deliver,
        );
    } else {
        session.erase_live();
    }
}

/// Whether a tracked preview put text in its box: the session for `pane`
/// when one is named, otherwise any tracked pane's.
fn preview_has_text(runtime: &Runtime, pane: Option<&str>) -> bool {
    let sessions = runtime
        .preview_sessions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match pane {
        Some(pane) => sessions.get(pane).is_some_and(|session| session.has_text()),
        None => sessions.values().any(|session| session.has_text()),
    }
}

/// Asks the take's preview poller to stop, if one is running, and hands its
/// handle back for `join_preview`. Called before the recorder is stopped, so
/// the take ends at the key's release and no request starts on a take that is
/// ending.
fn request_preview_stop(runtime: &Runtime) -> Option<crate::preview::poller::Poller> {
    let mut held = runtime
        .poller
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(poller) = held.as_ref() {
        poller.request_stop();
    }
    held.take()
}

/// Waits for the poller's thread after the recorder is stopped and before the
/// take is transcribed: at most the bound on the request in flight (2 seconds)
/// or on an in-flight preview update — a box verification read (5 seconds)
/// and up to a `send-keys` and a `send-text` call (10 seconds each) — whose
/// answer is dropped.
fn join_preview(runtime: &Runtime, poller: Option<crate::preview::poller::Poller>) {
    let Some(mut poller) = poller else {
        return;
    };
    if let Err(why) = poller.join() {
        runtime
            .preview
            .journal
            .write(&preview_thread_failed_line(&why));
    }
}

/// Ends a toggle recording that `cancel` marked. The watcher is the only
/// thread that ends a toggle recording, so `cancel` only marked it and
/// answered: here the preview thread is stopped and joined, the take is
/// discarded without a failure report (`recorder.cancel()`, so a quiet take is
/// no error), the indicator returns to idle, and the previews are erased
/// without the hold guard so no press or second cancel is held behind an
/// outward call. `finish_ending` settles the state afterwards.
fn discard_cancelled_take(recorder: &Recorder, runtime: &Runtime, hold: &crate::ptt::Hold) {
    let poller = request_preview_stop(runtime);
    join_preview(runtime, poller);
    drop(recorder.cancel());
    publish(runtime, Activity::Idle);
    erase_preview(runtime, Some(&hold.target));
}

/// A hold that was released: stop the recording and run the take through the
/// pipeline the toggle already runs.
///
/// `recorder.stop()` failing here is how a device that died during the hold is
/// discovered — the watcher has no way to learn it sooner
/// (`tasks/17/DESIGN_17.md`, section 3). That is a second fact, not a different
/// reason the hold ended: the release line is already written, and this adds
/// the failure beside it.
fn end_take(recorder: &Recorder, runtime: &Runtime, hold: &crate::ptt::Hold) {
    // The stop is asked for before the recorder stops, so the take ends where
    // the key came up and not where a slow preview request came back; the
    // join comes after the recorder has stopped and before transcription.
    let poller = request_preview_stop(runtime);
    let stopped = recorder.stop();
    join_preview(runtime, poller);
    match stopped {
        Ok(take) => {
            publish(
                runtime,
                Activity::Working {
                    target: take.target.clone(),
                    tab: take.tab.clone(),
                    stage: Stage::Transcribing,
                    since: runtime.clock.now(),
                },
            );
            let collected = take_bias(
                runtime,
                &take.target,
                take.cwd.as_deref(),
                take.agent.as_deref(),
            );
            // `transcribe` reports its own delivery failure, and only that one.
            // Reporting again here would put two journal lines and two toasts
            // on one failure; saying nothing would leave the other two silent,
            // because a hold has no keypress waiting to be told.
            match transcribe(runtime, &take, &collected.bias) {
                (_, Reported::Yes) => {}
                (Reply::Error(why), Reported::No) => {
                    report_hold_failure(runtime, &hold.target, &why)
                }
                (Reply::Ok(_), Reported::No) => {}
            }
        }
        Err(why) => {
            // No take to run through the pipeline, so nothing downstream will
            // publish the end of this one.
            publish(runtime, Activity::Idle);
            report_hold_failure(runtime, &hold.target, &why.to_string());
        }
    }
}

/// A hold too short to be one: stop the recording, remove it, and say so.
///
/// Only the `Ok` path has a file to remove. When the recorder refuses a take
/// itself — a lost device, or a level under the floor — it removes the file
/// before returning the error.
fn discard_take(recorder: &Recorder, runtime: &Runtime, hold: &crate::ptt::Hold, held_ms: u64) {
    let poller = request_preview_stop(runtime);
    let stopped = recorder.stop();
    join_preview(runtime, poller);
    // A tap is a take that ended; the indicator has to stop saying otherwise
    // whichever way the recorder answers.
    publish(runtime, Activity::Idle);
    match stopped {
        Ok(take) => {
            let _ = std::fs::remove_file(&take.path);
            // The journal line was written by the caller; this is the part the
            // person sees without going to look.
            toast(
                runtime,
                "Too short to be a hold",
                &format!(
                    "{}: held {held_ms} ms, and a hold starts at {} ms",
                    hold.target, runtime.ptt.min_hold_ms
                ),
            );
        }
        Err(why) => report_failure(runtime, &hold.target, &why.to_string()),
    }
}

/// One notice per daemon start, when the rename of issue #73 left keys behind.
/// The journal line goes first and unconditionally; `toast` decides only whether
/// the person is interrupted, and records its own failure when herdr refuses.
fn announce_rename(runtime: &Runtime, keys: &[String]) {
    let Some((title, body)) = rename_notice(keys) else {
        return;
    };
    runtime.journal.write(&rename_notice_line(keys));
    toast(runtime, &title, &body);
}

/// A failure the person has to know about: recorded, and raised where they are
/// looking when `[ui] toasts` is on.
fn report_failure(runtime: &Runtime, target: &str, why: &str) {
    runtime.journal.write(&take_failed_line(target, why));
    toast(runtime, "Dictation failed", &format!("{target}: {why}"));
}

/// A hold's take that failed: when the live preview left text in the box, the
/// person is told it was kept there, in the journal line and the toast alike.
fn report_hold_failure(runtime: &Runtime, target: &str, why: &str) {
    if preview_has_text(runtime, Some(target)) {
        runtime
            .journal
            .write(&take_failed_preview_kept_line(target, why));
        toast(
            runtime,
            "Dictation failed",
            &format!(
                "{target}: {why}; the preview was kept in the input box — press cancel to clear it"
            ),
        );
    } else {
        report_failure(runtime, target, why);
    }
}

/// `[ui] toasts` decides whether the person is interrupted. It never decides
/// whether a failure is recorded — the journal line is written by the caller in
/// every case, including this one.
fn toast(runtime: &Runtime, title: &str, body: &str) {
    if !runtime.delivery_settings.toasts {
        return;
    }
    if let Err(why) = runtime.deliverer.notify(title, body) {
        runtime
            .journal
            .write(&toast_failed_line(&why.to_string().replace('\n', " ")));
    }
}

/// Assembles this take's bias string and writes one line about it — counts and
/// flags only, never the string (AC-9, design section 8).
///
/// Returns the `Collected` so a test can assert on what was assembled while the
/// log line is checked for what it must not contain. Never fails: an
/// unresolved `[context] source` and a miss on every source both leave the take
/// running on whatever was found (design section 2a).
fn take_bias(
    runtime: &Runtime,
    pane: &str,
    cwd: Option<&str>,
    agent: Option<&str>,
) -> bias::Collected {
    let context = &runtime.context;
    // An absent working directory is not a directory to look in: the
    // conversation sources still run, the file-names component comes back
    // empty.
    let cwd = cwd.unwrap_or_default();
    match &runtime.bias_source {
        Ok(source) => {
            let collected = bias::collect(bias::CollectInput {
                source: *source,
                cwd,
                agent,
                pane,
                // No home directory means no transcript root, and an empty
                // root matches no project directory — so the transcript
                // source misses, which is an outcome this path already
                // handles (design section 3).
                transcript_root: runtime
                    .transcript_root
                    .as_deref()
                    .unwrap_or_else(|| std::path::Path::new("")),
                herdr_binary: &runtime.herdr_binary,
                conversation_turns: context.conversation_turns,
                file_names: context.file_names,
                prompt_chars: context.prompt_chars,
            });
            runtime
                .journal
                .write(&bias_line(&collected, context.prompt_chars));
            collected
        }
        Err(why) => {
            let collected = files_only(cwd, context);
            runtime
                .journal
                .write(&bias_refused_line(why, &collected, context.prompt_chars));
            collected
        }
    }
}

/// The bias string an unresolved `[context] source` still gets: file names
/// alone, capped the same way, with no conversation component and nothing
/// attempted — collecting file names does not depend on `source` (design
/// section 2a, "the refusal's effect on the take").
fn files_only(cwd: &str, context: &config::Context) -> bias::Collected {
    let names = bias::files::collect(cwd, context.file_names);
    let file_line = names.join(" ");
    let raw = format!("{file_line}\n");
    let raw_len = raw.chars().count();
    bias::Collected {
        bias: raw.chars().take(context.prompt_chars).collect(),
        attempted: Vec::new(),
        file_count: names.len(),
        file_chars: file_line.chars().count(),
        conversation_chars: 0,
        truncated: raw_len > context.prompt_chars,
        // No source was tried, so there is no failure to report.
        pane_error: None,
    }
}

/// The counts and flags a log line may carry about a bias string. Deliberately
/// everything `Collected` holds except `bias` itself.
fn bias_counts(collected: &bias::Collected, prompt_chars: usize) -> String {
    let attempted = if collected.attempted.is_empty() {
        "-".to_string()
    } else {
        collected
            .attempted
            .iter()
            .map(|(source, found)| {
                let name = match source {
                    bias::Source::Transcript => "transcript",
                    bias::Source::Pane => "pane",
                    // `attempted` never carries Auto — it names the mode
                    // `collect` ran under, not a call it made (design 2a).
                    bias::Source::Auto => "auto",
                };
                format!("{name}:{}", if *found { "hit" } else { "miss" })
            })
            .collect::<Vec<_>>()
            .join(",")
    };
    // The reason a pane read failed is not the bias string: it names the
    // program and the exit code, which is the only thing that says what to
    // fix. Newlines are collapsed because a journal line is one line.
    let why = match &collected.pane_error {
        Some(why) => format!(" pane_error={:?}", why.replace('\n', " ")),
        None => String::new(),
    };
    format!(
        "attempted={attempted} file_count={} file_chars={} conversation_chars={} \
         prompt_chars={prompt_chars} truncated={}{why}",
        collected.file_count,
        collected.file_chars,
        collected.conversation_chars,
        collected.truncated
    )
}

/// Written once per take, on the channel `request_line` and `context_note`
/// already write to. It never contains `Collected.bias` — on a hit or a miss.
pub fn bias_line(collected: &bias::Collected, prompt_chars: usize) -> String {
    format!("bias {}", bias_counts(collected, prompt_chars))
}

/// Written once per take instead of `bias_line` when `[context] source` never
/// resolved. It names the value that was refused and the three that are
/// accepted, since that is what somebody has to fix.
pub fn bias_refused_line(why: &str, collected: &bias::Collected, prompt_chars: usize) -> String {
    format!(
        "bias unavailable: {why}; the take runs on file names alone — {}",
        bias_counts(collected, prompt_chars)
    )
}

/// Whether the failure inside a `Reply::Error` has already been journalled and
/// toasted by the code that produced it.
///
/// Only the delivery branch of `transcribe` reports its own failure. This is
/// how a caller with nobody waiting for the reply — the watcher, ending a hold
/// — knows which failures it still has to announce, without reading the
/// message to guess.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reported {
    Yes,
    No,
}

/// A finished take becomes text, and the text is delivered — or, if either
/// step fails, the reply is a Reply::Error naming why and what to do next
/// (client::outcome maps Reply::Ok to exit 0, Reply::Error to exit 1).
///
/// The second half of the return says whether the failure in a `Reply::Error`
/// was already journalled and toasted here. The toggle drops it, because the
/// client prints the reply; the watcher reads it, because a hold has nobody
/// waiting for a reply at all.
fn transcribe(runtime: &Runtime, take: &crate::capture::Take, bias: &str) -> (Reply, Reported) {
    let outcome = transcribe_take(runtime, take, bias);
    // Every way out of the pipeline is a take that ended, the two that give up
    // before delivery included. Published here rather than at each return so
    // that a path added later cannot forget it: a take left saying TRANSCR is a
    // token renewed forever and a tab decorated forever.
    publish(runtime, Activity::Idle);
    // The bound on what the takes directory holds, here for the same reason and
    // not inside the pipeline: a daemon with no recognition engine takes the
    // first exit on every take, and a bound placed after delivery would never
    // run while those recordings accumulated.
    if let Some(why) = crate::record::bound(&runtime.takes, &take.path) {
        runtime
            .journal
            .write(&take_not_removed_line(&why.replace('\n', " ")));
    }
    outcome
}

fn transcribe_take(
    runtime: &Runtime,
    take: &crate::capture::Take,
    bias: &str,
) -> (Reply, Reported) {
    let engine = match &runtime.recognition {
        Ok(engine) => engine,
        // The take is on disk and named, so nothing is lost by the engine being
        // absent: somebody can fix the configuration and the file is still there.
        Err(why) => {
            return (
                Reply::Error(format!(
                    "{why} — the take is kept at {}",
                    take.path.display()
                )),
                Reported::No,
            )
        }
    };
    let text = match engine.transcribe(&take.path, bias) {
        Ok(text) => text,
        Err(why) => {
            return (
                Reply::Error(format!(
                    "{why} — the take is kept at {}",
                    take.path.display()
                )),
                Reported::No,
            )
        }
    };
    // The raw transcript, before the rewrite step can change it: a transcriber
    // filling silence repeats one phrase, and that is a property of what it said,
    // not of the take's level (`tasks/30/DESIGN_30.md`, decision 1).
    let repetition = crate::repeat::one_phrase_repeated(&text);

    // Between recognition producing `text` and delivery: `off` (never
    // represented here — see `Resolution::Off`) and a working engine both
    // leave the take on the reply path below unaffected either way; only a
    // configured engine that is unavailable, or one that fails, ever calls
    // `tell_once` (`tasks/36/DESIGN_36.md`, section 2).
    publish(
        runtime,
        Activity::Working {
            target: take.target.clone(),
            tab: take.tab.clone(),
            stage: Stage::Fixing,
            since: runtime.clock.now(),
        },
    );
    let rewrite = resolve_rewrite(runtime, &text, bias);
    let transcript = text;
    // The sentence-case pass is for text no rewrite engine produced: an
    // engine's own answer is delivered exactly as it returned it.
    let text = match &rewrite {
        crate::record::Rewrite::Ran { text } => text.clone(),
        _ if runtime.sentence_case => crate::rewrite::case::sentence_case(&transcript),
        _ => transcript.clone(),
    };

    // Before the delivering line, for the reason that line gives about not
    // holding the text only in memory — and the record is the more durable of
    // the two. A record that cannot be written is reported and never ends the
    // take: `CLAUDE.md` forbids both a panic path and a silent failure.
    if let Some(records) = &runtime.records {
        let report = records.write(&take.path, &transcript, &rewrite);
        if let Err(why) = &report.written {
            runtime.journal.write(&record_failed_line(
                &records.directory().display().to_string().replace('\n', " "),
                &why.replace('\n', " "),
            ));
        }
    }

    // Written before the delivery attempt: the text must not be held only
    // in memory while the outward call to herdr runs.
    runtime.journal.write(&delivering_line(&text));

    // The final text replaces whatever the live preview left in the box. On a
    // hold's path the poller has been joined and this runs on the watcher's
    // thread before delivery; a dictate take clears a preview only in the pane
    // it delivers to and leaves one kept in another pane alone.
    erase_preview_in(runtime, &take.target);

    match crate::delivery::deliver(
        runtime.deliverer.as_ref(),
        runtime.delivery_settings.submit,
        take.agent.as_deref(),
        &take.target,
        &text,
    ) {
        Ok(()) => {
            // A take that was read is a take nobody needs to find — the other
            // half of the rule `capture::discard` states. Only here: every other
            // ending names this path to somebody, in a reply or in the journal,
            // and deleting there would turn a promise into a pointer at nothing.
            // A take flagged as one phrase repeated is kept for the same reason
            // the warning below names it: it is the only evidence of what the
            // microphone heard.
            if runtime.records.is_none() && repetition.is_none() {
                // A recording that is already gone is the outcome this wanted,
                // not a failure: somebody cleared the directory, or a second
                // pipeline's bound reached it first. Saying "recording kept"
                // about a file that is not there would be worse than silence.
                if let Err(why) = std::fs::remove_file(&take.path) {
                    if why.kind() != std::io::ErrorKind::NotFound {
                        runtime.journal.write(&recording_kept_line(
                            &take.path.display().to_string().replace('\n', " "),
                            &why.to_string().replace('\n', " "),
                        ));
                    }
                }
            }
            // Raised after delivery and only then: a failed delivery already
            // keeps and names the take and prints the text, in which the
            // repetition is plain. A hold has no reply, so the journal and the
            // toast are what reach the person.
            let warning = repetition.as_ref().map(|repetition| {
                let path = take.path.display().to_string();
                let sentence = repetition_sentence(repetition.times, &path);
                runtime
                    .journal
                    .write(&probably_not_speech_line(&take.target, repetition, &path));
                toast(
                    runtime,
                    "Probably not speech",
                    &format!("{}: {sentence}", take.target.replace('\n', " ")),
                );
                sentence
            });
            let delivered = format!("delivered to {} [{:.1} dB]", take.target, take.level_dbfs);
            (
                Reply::Ok(match warning {
                    Some(sentence) => format!("{delivered}; probably not speech: {sentence}"),
                    None => delivered,
                }),
                Reported::No,
            )
        }
        Err(why) => {
            // Whether a pane id or a path can carry a newline was never
            // established either way, and both sit ahead of the transcript in
            // the reply below — collapsing them costs nothing and defends the
            // reply regardless.
            let target = take.target.replace('\n', " ");
            let path = take.path.display().to_string().replace('\n', " ");
            let why = why.to_string().replace('\n', " ");
            runtime.journal.write(&delivery_failed_line(&target, &why));
            if runtime.delivery_settings.toasts {
                // A toast that could not be shown must not stop the journal
                // line or the client's reply from getting through — but its
                // own failure is still a lost diagnostic, so it is journaled.
                if let Err(toast_why) = runtime.deliverer.notify(
                    "Delivery failed",
                    &format!("{target}: the text is in the plugin log"),
                ) {
                    runtime.journal.write(&toast_failed_line(
                        &toast_why.to_string().replace('\n', " "),
                    ));
                }
            }
            (
                Reply::Error(format!(
                    "could not deliver to {target} ({why}) — the take is kept at {path}; text: {}",
                    text.replace('\n', " "),
                )),
                // The journal line and the toast above are this branch's own
                // report; a caller that reported again would double it.
                Reported::Yes,
            )
        }
    }
}

/// Which of five things the rewrite stage did, rather than what it produced.
///
/// The match used to yield the text, which shadowed the transcript recognition
/// returned and discarded the reason a given arm was taken — issue #84. Returning
/// the outcome keeps both: the transcript stays a binding nothing writes over, and
/// the four ways no engine's text is delivered stop being indistinguishable.
///
/// It takes `&Runtime` and carries the two `tell_once` calls with it. A pure
/// function whose caller raised the notice would put the notice back in the
/// caller, which is the shape this extraction exists to remove.
fn resolve_rewrite(runtime: &Runtime, transcript: &str, bias: &str) -> crate::record::Rewrite {
    match &runtime.rewrite {
        crate::rewrite::Resolution::Off => crate::record::Rewrite::Off,
        crate::rewrite::Resolution::Unavailable(why) => {
            tell_once(runtime, why);
            crate::record::Rewrite::Unavailable { why: why.clone() }
        }
        crate::rewrite::Resolution::Engine(engine) => {
            if crate::rewrite::skip::plain(transcript, bias, runtime.skip_if_plain) {
                crate::record::Rewrite::Skipped
            } else {
                match engine.rewrite(transcript, bias) {
                    Ok(text) => crate::record::Rewrite::Ran { text },
                    Err(why) => {
                        let why = why.to_string();
                        tell_once(runtime, &why);
                        crate::record::Rewrite::Failed { why }
                    }
                }
            }
        }
    }
}

/// What the daemon records about the body, if anything is wrong with it.
///
/// A command that needs no pane still records this. The body it could not read is
/// the same body the next pane-needing command will get, and a silent skip here is
/// exactly the failure mode the project treats as a defect: the prototype spent a
/// morning looking like a hang because a parse error produced no output at all.
pub fn context_note(request: &Request) -> Option<String> {
    match context::parse(&request.context) {
        Ok(_) => None,
        Err(why) => Some(format!("context unreadable: {why}")),
    }
}

/// One line per accepted request, on standard error. herdr captures a plugin's
/// standard error, so `herdr plugin log list --plugin herdr-voice` shows it.
pub fn request_line(request: &Request) -> String {
    format!(
        "request command={} entrypoint={} context={} bytes",
        request.command,
        request.entrypoint.as_deref().unwrap_or("-"),
        request.context.len()
    )
}

/// Where a journal line goes. Production writes to standard error, the
/// channel request_line/context_note already use; a test substitutes
/// something it can read back, in order, without touching real stderr.
pub trait Journal: Send + Sync {
    fn write(&self, line: &str);
}

pub struct StderrJournal;
impl Journal for StderrJournal {
    fn write(&self, line: &str) {
        crate::stderr::line(line);
    }
}

/// Written before a delivery attempt, so the text is not held only in
/// memory while the outward call to herdr runs.
pub fn delivering_line(text: &str) -> String {
    format!("delivering: {text}")
}

/// What a flagged take is told with, in the reply and in the toast. The path is
/// one line: a reply is one line, and a path is not known never to hold a newline.
fn repetition_sentence(times: usize, path: &str) -> String {
    format!(
        "the text is one phrase repeated {times} times, the way a transcriber fills \
         silence. It was delivered; check what reached the pane. The take is kept at {}",
        path.replace('\n', " ")
    )
}

/// Written when a transcript was one phrase repeated. The text itself is in the
/// `delivering:` line written before it.
fn probably_not_speech_line(
    target: &str,
    repetition: &crate::repeat::Repetition,
    path: &str,
) -> String {
    format!(
        "probably not speech: pane={} repeats={} block_words={} take={}",
        target.replace('\n', " "),
        repetition.times,
        repetition.words,
        path.replace('\n', " ")
    )
}

/// Written when a delivery attempt is rejected.
pub fn delivery_failed_line(target: &str, why: &str) -> String {
    format!("delivery failed: pane={target} reason={why}")
}

/// Written when a take's record could not be written. The take is delivered
/// regardless; this is what keeps the failure from being silent, and it names
/// the next action rather than only the fault.
pub fn record_failed_line(directory: &str, why: &str) -> String {
    format!(
        "record failed: directory={directory} reason={why}; dictation is \
         unaffected — make that directory writable, or set [record] transcripts \
         = false to stop recording"
    )
}

/// Written when a delivered take's recording could not be removed. The take
/// succeeded and the reply says so; this says the recording is still on disk,
/// why, and what to do about it.
pub fn recording_kept_line(path: &str, why: &str) -> String {
    format!(
        "recording kept: {path} reason={why}; the text was delivered — remove the \
         file by hand, or set [record] transcripts = true to keep recordings on \
         purpose"
    )
}

/// Written when the bound could not remove a take's file — a record or a
/// recording. Nothing else happens: a file that outstays its turn is not a reason
/// to end a take.
pub fn take_not_removed_line(why: &str) -> String {
    format!("take not removed: {why}; remove it by hand if the directory is growing")
}

/// `ctrl+g, prefix+i and ctrl+shift+g` — a list read in a toast rather than
/// parsed, so it joins with a word and not a comma at the end.
fn key_list(keys: &[String]) -> String {
    match keys.split_last() {
        None => String::new(),
        Some((last, [])) => last.clone(),
        Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
    }
}

/// "key"/"names" for one, "keys"/"name" for more: a sentence a person reads, in
/// the toast and in the journal line alike.
fn count_words(count: usize) -> (&'static str, &'static str) {
    if count == 1 {
        ("key", "names")
    } else {
        ("keys", "name")
    }
}

/// The title and body of the one notice a daemon raises when the rename of issue
/// #73 left keys behind, or `None` when it left none. See
/// `tasks/73/DESIGN_73.md`, section 5a, which pins both forms.
fn rename_notice(keys: &[String]) -> Option<(String, String)> {
    if keys.is_empty() {
        return None;
    }
    let (noun, verb) = count_words(keys.len());
    let object = if keys.len() == 1 { "it" } else { "them" };
    Some((
        "Dictation: the plugin id changed".to_string(),
        format!(
            "{} {noun} still {verb} {}, which no longer exists: {}. Run the setup \
             action to repair {object}.",
            keys.len(),
            crate::setup::LEGACY_PLUGIN_ID,
            key_list(keys)
        ),
    ))
}

/// Written whether the toast is raised, refused or switched off: `[ui] toasts`
/// decides whether the person is interrupted, never whether something is
/// recorded.
fn rename_notice_line(keys: &[String]) -> String {
    let (noun, verb) = count_words(keys.len());
    format!(
        "rename: {} {noun} still {verb} {}: {}",
        keys.len(),
        crate::setup::LEGACY_PLUGIN_ID,
        key_list(keys)
    )
}

/// Written when the toast itself could not be raised — herdr's `notification
/// show` failed on top of the delivery it was reporting. The delivery-failed
/// line above already carries the pane and the reason; this line exists so
/// that a toast nobody saw is not also a diagnostic nobody sees.
pub fn toast_failed_line(why: &str) -> String {
    format!("toast failed: {why}")
}

/// A repeat whose context could not be read, while a hold was open. Journal
/// only: the keypress's own reply already carries the failure, and the hold
/// continuing is the correct outcome rather than something to act on.
fn unreadable_repeat_line(target: &str, why: &str) -> String {
    format!("ptt {target}: a repeat could not be read ({why}); the hold continues")
}

/// A repeat whose context could not be read, while a toggle recording runs.
/// Journal only, as `unreadable_repeat_line`.
fn toggle_unreadable_repeat_line(target: &str, why: &str) -> String {
    format!("ptt {target}: a repeat could not be read ({why}); the recording continues")
}

/// Written when the repeats stopped and the hold ended on its own. Journal
/// only: the text arriving in the pane is what the person sees, and a hold
/// ending on time is not something to act on.
fn released_line(target: &str, held_ms: u64, pokes: u32) -> String {
    format!("ptt {target}: released after {held_ms} ms and {pokes} repeats")
}

/// Written when a second press ends a toggle recording. Journal only, the same
/// as `released_line`.
fn toggle_ended_line(target: &str, held_ms: u64) -> String {
    format!("ptt {target}: ended by a second press after {held_ms} ms")
}

/// Written when the hold was shorter than `[ptt] min_hold_ms`. Both durations
/// are named, so the minimum can be judged against the hold that missed it.
fn too_short_line(target: &str, held_ms: u64, min_hold_ms: u64) -> String {
    format!(
        "ptt {target}: too short to be a hold — held {held_ms} ms, and a hold \
         starts at {min_hold_ms} ms; hold the key while you speak"
    )
}

/// Written when a take a hold produced could not be finished — the recorder
/// refused it, recognition was unavailable, or recognition failed. Nobody is
/// waiting for a reply, so this line and the toast beside it are the only way
/// the person learns of it.
fn take_failed_line(target: &str, why: &str) -> String {
    format!(
        "ptt {target}: the take failed ({}); nothing was delivered",
        why.replace('\n', " ")
    )
}

/// Written instead of `take_failed_line` when the live preview's text is still
/// in the input box, so the person knows what is there and how to remove it.
fn take_failed_preview_kept_line(target: &str, why: &str) -> String {
    format!(
        "ptt {target}: the take failed ({}); nothing was delivered and the preview was \
         kept in the input box — press cancel to clear it",
        why.replace('\n', " ")
    )
}

/// Written when the daemon stopped while a key was still down. The take is not
/// transcribed and not delivered — nobody is there to receive it — so the path
/// is what makes it recoverable by hand.
fn kept_on_shutdown_line(target: &str, path: &str) -> String {
    format!(
        "ptt {target}: the daemon stopped with the key still down; the \
         recording is kept at {}",
        path.replace('\n', " ")
    )
}

/// Written when the daemon stopped while a key was still down and the take
/// could not even be kept — the recorder refused it.
fn shutdown_lost_line(target: &str, why: &str) -> String {
    format!(
        "ptt {target}: the daemon stopped with the key still down and the \
         recording could not be kept ({}); hold the key again once the daemon \
         is back",
        why.replace('\n', " ")
    )
}

/// Written when the daemon stopped during a toggle recording. The take is not
/// transcribed and not delivered — nobody is there to receive it — so the path
/// is what makes it recoverable by hand.
fn toggle_kept_on_shutdown_line(target: &str, path: &str) -> String {
    format!(
        "ptt {target}: the daemon stopped during the recording; it is kept at {}",
        path.replace('\n', " ")
    )
}

/// Written when the daemon stopped during a toggle recording and the take
/// could not even be kept — the recorder refused it.
fn toggle_shutdown_lost_line(target: &str, why: &str) -> String {
    format!(
        "ptt {target}: the daemon stopped during the recording and it could not \
         be kept ({}); press the key again once the daemon is back",
        why.replace('\n', " ")
    )
}

/// Written once per take when a preview request failed or exceeded its bound.
/// The display keeps its last text and the take goes on.
pub(crate) fn preview_failed_line(why: &str) -> String {
    format!(
        "preview failed: {}; the display keeps its last text and the take continues",
        why.replace('\n', " ")
    )
}

/// Written once per take when a live take's herdr call that keys preview text
/// into the box failed. The deliverer counts only calls that succeeded, so the
/// erase at the end still names only graphemes that reached the pane.
fn preview_delivery_failed_line(pane: &str, why: &crate::delivery::DeliveryError) -> String {
    format!(
        "preview delivery failed: pane={} reason={}; the box holds what the preview \
         sent successfully and the take continues",
        pane.replace('\n', " "),
        why.to_string().replace('\n', " ")
    )
}

/// Written when a kept preview's box no longer ends with the sent text, so
/// nothing was erased.
fn preview_left_in_place_line(pane: &str) -> String {
    format!(
        "preview left in place: pane={}; the input box changed since the preview was \
         sent, so the preview was left alone and nothing was erased — clear the box \
         by hand if you do not want it",
        pane.replace('\n', " ")
    )
}

/// Written when a kept preview's box could not be read, so nothing was erased.
fn preview_not_erased_line(pane: &str, why: &str) -> String {
    format!(
        "preview not erased: pane={}; {}; the preview was left in place — clear the \
         box by hand if it is still there",
        pane.replace('\n', " "),
        why.replace('\n', " ")
    )
}

/// Written when the herdr call erasing a kept preview failed. A `cancel` can
/// be pressed again; a take about to deliver leaves the preview ahead of its
/// text.
fn preview_erase_failed_line(
    pane: &str,
    why: &crate::delivery::DeliveryError,
    mode: KeptEraseMode,
) -> String {
    let next = match mode {
        KeptEraseMode::Cancel => "the preview stays in the input box — press cancel to clear it",
        KeptEraseMode::Deliver => {
            "the preview stays in the input box ahead of the delivered text — clear it by hand"
        }
    };
    format!(
        "preview erase failed: pane={} reason={}; {next}",
        pane.replace('\n', " "),
        why.to_string().replace('\n', " ")
    )
}

/// Written when the preview poller's thread ended badly.
fn preview_thread_failed_line(why: &str) -> String {
    format!("the preview thread ended badly: {}", why.replace('\n', " "))
}

/// Written when no rewrite engine is available to run this take through —
/// `Resolution::Unavailable`, or a live `Resolution::Engine` call that
/// failed. Never written for `Resolution::Off`, which is not "unavailable",
/// it is turned off.
fn rewrite_unavailable_line(why: &str) -> String {
    format!("rewrite unavailable: {}", why.replace('\n', " "))
}

/// Tells the person once per daemon lifetime that no rewrite engine ran this
/// take, reusing the same journal-line-plus-toast shape the failed-delivery
/// path above already uses (`Deliverer::notify`, no new mechanism). `Relaxed`
/// on the swap is enough: the worst case under two takes finishing at nearly
/// the same moment on different connections is two notices instead of one, a
/// cosmetic risk, not a correctness one (`tasks/36/DESIGN_36.md`, section 3).
fn tell_once(runtime: &Runtime, why: &str) {
    if runtime.told.swap(true, Ordering::Relaxed) {
        return;
    }
    runtime.journal.write(&rewrite_unavailable_line(why));
    if runtime.delivery_settings.toasts {
        if let Err(toast_why) = runtime.deliverer.notify("Rewrite unavailable", why) {
            runtime.journal.write(&toast_failed_line(
                &toast_why.to_string().replace('\n', " "),
            ));
        }
    }
}

/// The preview side of the runtime, resolved from the loaded configuration.
/// `notice` is the line to write at start when `[preview] enabled` is on but
/// the configured recognition engine cannot provide it.
pub(crate) fn preview_runtime(
    config: &config::Config,
    journal: Arc<dyn Journal>,
) -> (crate::preview::Runtime, Option<String>) {
    let (engine, notice) = match stt::preview_engine(&config.stt, config.preview.enabled) {
        Ok(engine) => (engine, None),
        Err(why) => (None, Some(format!("preview unavailable: {why}"))),
    };
    (
        crate::preview::Runtime {
            keys: config.preview.clone(),
            engine,
            clock: Arc::new(crate::ptt::SystemClock::default()),
            display: crate::preview::Display::default(),
            journal,
        },
        notice,
    )
}

pub fn start() -> Result<Outcome, TransportError> {
    let address = transport::address(&transport::Vars::from_env())?;

    // Connect first. A successful connection means a live daemon owns the name.
    if transport::connect(&address).is_ok() {
        return Ok(Outcome::AlreadyRunning(address.display().to_string()));
    }

    let listener = transport::listen(&address)?;
    crate::stderr::line(&format!("listening at {}", address.display()));

    // The configuration is read once, here, and handed to the recorder's thread:
    // re-reading it per take would put file system access on the path that runs
    // while somebody is speaking.
    let vars = config::Vars::from_env();
    let loaded = config::load(config::directory(&vars).as_deref());
    let started_with = loaded.config.clone();
    let takes = transport::takes_directory(&transport::Vars::from_env());
    let records = crate::record::records_for(&loaded.config.record, &takes);
    let models = transport::state_directory(&transport::Vars::from_env())
        .map(|state| state.join("models"))
        .unwrap_or_else(|| std::path::PathBuf::from("models"));
    // Which device the built-in engine will run on, said out loud at start: the
    // CPU is about ten times slower, and somebody who is on it should learn that
    // now rather than after waiting a minute for a minute of speech
    // (`tasks/15/DESIGN_15.md`, section 8). This costs one more `check_with`
    // than strictly needed, which reads no weights, and it keeps the reporting
    // out of `resolve_with`, which the daemon and `doctor` share.
    let state = stt::locate_configured_model(&loaded.config.stt, &models);
    if let Ok(stt::Ready::Candle { device, .. }) = stt::check_with(&loaded.config.stt, &state) {
        crate::stderr::line(&format!(
            "recognition: the built-in engine, {}",
            crate::stt::candle::device::describe(&device)
        ));
    }
    // Not fatal: the daemon still answers `cancel`, and `doctor` reports the same
    // thing this does. The reason is kept and given to whoever finishes a take.
    let recognition: Recognition = stt::resolve_with(&loaded.config.stt, state).map_err(|e| {
        crate::stderr::line(&format!("recognition unavailable: {e}"));
        e.to_string()
    });

    let (preview, preview_notice) = preview_runtime(&loaded.config, Arc::new(StderrJournal));
    if let Some(notice) = preview_notice {
        crate::stderr::line(&notice);
    }

    let recorder = Recorder::spawn(
        || Box::new(crate::capture::cpal_source::CpalSource::new()),
        loaded.config.audio,
        takes.clone(),
    );

    // Not fatal either: an unrecognised `[context] source` costs the take its
    // conversation component, never the recording (design section 2a, "the
    // refusal's effect on the take").
    let (bias_source, transcript_root) = bias_settings(&loaded.config.context, &vars);
    if let Err(why) = &bias_source {
        crate::stderr::line(why);
    }

    let rewrite = crate::rewrite::resolve(&loaded.config.rewrite);

    let runtime = Runtime {
        recognition,
        bias_source,
        transcript_root,
        context: loaded.config.context,
        herdr_binary: crate::delivery::herdr_binary(),
        deliverer: std::sync::Arc::new(crate::delivery::HerdrDeliverer::new()),
        delivery_settings: crate::delivery::Settings {
            submit: loaded.config.delivery.submit,
            toasts: loaded.config.ui.toasts,
        },
        journal: Box::new(StderrJournal),
        rewrite,
        preview,
        poller: std::sync::Mutex::new(None),
        preview_sessions: std::sync::Mutex::new(std::collections::BTreeMap::new()),
        skip_if_plain: loaded.config.rewrite.skip_if_plain,
        sentence_case: loaded.config.rewrite.sentence_case,
        told: std::sync::atomic::AtomicBool::new(false),
        hold: std::sync::Arc::new(std::sync::Mutex::new(crate::ptt::HoldState::Idle)),
        dictating: std::sync::Mutex::new(None),
        ptt: crate::ptt::Settings {
            release_ms: loaded.config.ptt.release_ms,
            min_hold_ms: loaded.config.ptt.min_hold_ms,
            toggle: loaded.config.ptt.toggle,
        },
        clock: std::sync::Arc::new(crate::ptt::SystemClock::default()),
        activity: std::sync::Mutex::new(Activity::Idle),
        ui: loaded.config.ui.clone(),
        records,
        takes,
        running: std::sync::Mutex::new(started_with),
    };
    // What the rename of issue #73 left in somebody's herdr configuration. Read
    // here, once, for the same reason the plugin's own configuration is read
    // here: nothing that runs while a person is speaking touches a file.
    let superseded = crate::setup::config_path()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .map(|text| crate::setup::superseded_keys(&text))
        .unwrap_or_default();

    let runtime = Arc::new(runtime);
    // On a thread of its own, because raising it runs `herdr notification show`
    // through `Command::output()`, which has no timeout, and this is the one
    // place a toast would be raised before the daemon is serving. A herdr that
    // is slow to answer — it is starting this process as it starts itself —
    // would otherwise hold the listener bound and accepting nothing, which
    // reads as a hang rather than as a late notice.
    //
    // Nothing waits for the thread. If the daemon stops before it finishes, the
    // toast is lost; the journal line is written first, inside `announce_rename`,
    // so the record is not. Only when there is something to say: the normal start
    // has nothing, and a thread spawned to return immediately is a thread for
    // nothing.
    if !superseded.is_empty() {
        let runtime = Arc::clone(&runtime);
        std::thread::spawn(move || announce_rename(&runtime, &superseded));
    }

    serve(listener, address, Arc::new(recorder), runtime);
    Ok(Outcome::Served)
}

fn serve(
    listener: transport::Listener,
    address: Address,
    recorder: Arc<Recorder>,
    runtime: Arc<Runtime>,
) {
    let stop = Arc::new(AtomicBool::new(false));
    let watcher = {
        let recorder = Arc::clone(&recorder);
        let runtime = Arc::clone(&runtime);
        let stop = Arc::clone(&stop);
        thread::spawn(move || watch(recorder, runtime, stop))
    };
    // The drawing thread waits on a clock of its own. `Clock`'s contract
    // consumes a wake with the return it causes, so two waiters on one clock
    // steal each other's wakes — and the hold's start and this shutdown both
    // depend on a wake reaching the watcher.
    let drawing_clock: Arc<dyn crate::ptt::Clock> = Arc::new(crate::ptt::SystemClock::default());
    let drawer = {
        let painter: Arc<dyn crate::indicator::Painter> =
            Arc::new(crate::indicator::HerdrPainter::new());
        let runtime = Arc::clone(&runtime);
        let clock = Arc::clone(&drawing_clock);
        let stop = Arc::clone(&stop);
        thread::spawn(move || crate::indicator::draw(painter, runtime, clock, stop))
    };
    loop {
        let connection = match listener.accept() {
            Ok(connection) => connection,
            Err(e) => {
                runtime.journal.write(&format!("accept failed: {e}"));
                continue;
            }
        };
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let stop = Arc::clone(&stop);
        let address = address.clone();
        let recorder = Arc::clone(&recorder);
        let runtime = Arc::clone(&runtime);
        thread::spawn(move || {
            if let Err(e) = serve_one(connection, &stop, &address, &recorder, &runtime) {
                runtime.journal.write(&format!("connection failed: {e}"));
            }
        });
    }

    // The watcher is waiting on the clock, not on the accept loop, so it has to
    // be woken before it can see the stop flag and end.
    runtime.clock.wake();
    if let Err(e) = watcher.join() {
        runtime
            .journal
            .write(&format!("the watcher thread ended badly: {e:?}"));
    }
    // Woken and joined for the same reason, and after the watcher: a thread
    // that could still draw once the daemon had decided to stop would leave a
    // decoration behind it.
    drawing_clock.wake();
    if let Err(e) = drawer.join() {
        runtime
            .journal
            .write(&format!("the drawing thread ended badly: {e:?}"));
    }
}

fn serve_one(
    connection: transport::Stream,
    stop: &AtomicBool,
    address: &Address,
    recorder: &Recorder,
    runtime: &Runtime,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut reader = BufReader::new(connection);
    let request = match Request::read_from(&mut reader) {
        // A liveness probe: `doctor` and a second `daemon` start both connect and
        // close without sending a frame. Reporting that as a failure would fill the
        // log with alarming lines about the normal case.
        Err(crate::proto::ProtoError::Empty) => return Ok(()),
        other => other?,
    };
    runtime.journal.write(&request_line(&request));
    // A `ping` and a `reload` carry no context by design, so the note would read
    // as a fault on every run of `doctor` and on every choice made in a popup.
    if wants_context_note(&request.command) {
        if let Some(note) = context_note(&request) {
            runtime.journal.write(&note);
        }
    }
    let (reply, control) = answer(&request, recorder, runtime);
    reply.write_to(reader.get_mut())?;
    if control == Control::Stop {
        stop.store(true, Ordering::SeqCst);
        // Unblock the accept that is waiting, so the loop can see the flag.
        let _ = transport::connect(address);
    }
    Ok(())
}

#[cfg(test)]
pub mod tests_support {
    use super::*;

    /// A program that is certainly not there, so `bias::pane::read` misses
    /// without a live herdr — the same fixture `bias`'s own tests use.
    pub const MISSING_HERDR: &str = "/definitely/not/a/real/herdr-binary";

    /// Records every line written, in order.
    #[derive(Default)]
    pub struct RecordingJournal(pub std::sync::Mutex<Vec<String>>);
    impl Journal for RecordingJournal {
        fn write(&self, line: &str) {
            self.0.lock().unwrap().push(line.to_string());
        }
    }

    /// Lets a Runtime own a Journal while the test keeps its own handle to read
    /// what was written — the same shape FakeDeliverer::clone() gives.
    pub struct TestJournal(pub std::sync::Arc<RecordingJournal>);
    impl Journal for TestJournal {
        fn write(&self, line: &str) {
            self.0.write(line);
        }
    }

    /// The runtime the drawing tests need: `activity` at `Idle`, the given
    /// `[ui]`, and the take's clock as `runtime.clock`.
    ///
    /// The drawing thread waits on a clock of its own, which the caller builds
    /// separately — the two count from different origins, and this one is the
    /// one elapsed time is measured against.
    pub fn runtime_with_clocks(
        take_clock: &std::sync::Arc<crate::ptt::tests_support::TestClock>,
        ui: crate::config::Ui,
    ) -> Runtime {
        Runtime {
            recognition: Ok(Box::new(crate::stt::tests_support::Fake(Ok(
                "a transcript".to_string(),
            )))),
            bias_source: Ok(bias::Source::Auto),
            transcript_root: None,
            context: crate::config::Context::default(),
            herdr_binary: MISSING_HERDR.to_string(),
            deliverer: std::sync::Arc::new(crate::delivery::tests_support::FakeDeliverer::ok()),
            delivery_settings: crate::delivery::Settings {
                submit: false,
                toasts: false,
            },
            journal: Box::new(StderrJournal),
            rewrite: crate::rewrite::Resolution::Off,
            preview: crate::preview::Runtime::default(),
            poller: std::sync::Mutex::new(None),
            preview_sessions: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            skip_if_plain: true,
            sentence_case: true,
            told: std::sync::atomic::AtomicBool::new(false),
            hold: std::sync::Arc::new(std::sync::Mutex::new(crate::ptt::HoldState::Idle)),
            dictating: std::sync::Mutex::new(None),
            ptt: crate::ptt::Settings {
                release_ms: 1000,
                min_hold_ms: 300,
                toggle: false,
            },
            clock: std::sync::Arc::clone(take_clock) as std::sync::Arc<dyn crate::ptt::Clock>,
            activity: std::sync::Mutex::new(Activity::Idle),
            ui,
            records: None,
            takes: std::path::PathBuf::new(),
            running: std::sync::Mutex::new(crate::config::Config::default()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::tests_support::{RecordingJournal, TestJournal, MISSING_HERDR};
    use super::*;

    /// A recorder that hears one quiet moment and stops. Enough for the dispatch
    /// tests, which are about which branch runs, not about audio.
    fn silent_recorder() -> Recorder {
        Recorder::spawn(
            || Box::new(crate::capture::tests_support::SilentSource),
            crate::config::Audio::default(),
            std::env::temp_dir().join(format!("daemon-takes-{}", std::process::id())),
        )
    }

    /// A runtime that always produces the same transcript, delivers against a
    /// fake that never fails, and never submits or toasts — so a dispatch
    /// test is about which branch runs rather than about speech or delivery.
    /// The same runtime `fake_runtime` builds, plus the clock it was built
    /// with. Tests that move time need the concrete type; `Runtime` only ever
    /// holds the trait object, so the concrete `Arc` is handed back here rather
    /// than stored and downcast.
    fn fake_runtime_with_clock(
        text: &str,
    ) -> (
        Runtime,
        std::sync::Arc<crate::ptt::tests_support::TestClock>,
    ) {
        let clock = std::sync::Arc::new(crate::ptt::tests_support::TestClock::default());
        let runtime = Runtime {
            recognition: Ok(Box::new(crate::stt::tests_support::Fake(Ok(
                text.to_string()
            )))),
            bias_source: Ok(bias::Source::Auto),
            transcript_root: None,
            context: crate::config::Context::default(),
            herdr_binary: MISSING_HERDR.to_string(),
            deliverer: std::sync::Arc::new(crate::delivery::tests_support::FakeDeliverer::ok()),
            delivery_settings: crate::delivery::Settings {
                submit: false,
                toasts: false,
            },
            journal: Box::new(StderrJournal),
            rewrite: crate::rewrite::Resolution::Off,
            preview: crate::preview::Runtime::default(),
            poller: std::sync::Mutex::new(None),
            preview_sessions: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            skip_if_plain: true,
            sentence_case: true,
            told: std::sync::atomic::AtomicBool::new(false),
            hold: std::sync::Arc::new(std::sync::Mutex::new(crate::ptt::HoldState::Idle)),
            dictating: std::sync::Mutex::new(None),
            ptt: crate::ptt::Settings {
                release_ms: 1000,
                min_hold_ms: 300,
                toggle: false,
            },
            clock: std::sync::Arc::clone(&clock) as std::sync::Arc<dyn crate::ptt::Clock>,
            activity: std::sync::Mutex::new(Activity::Idle),
            ui: crate::config::Ui::default(),
            records: None,
            takes: std::path::PathBuf::new(),
            running: std::sync::Mutex::new(crate::config::Config::default()),
        };
        (runtime, clock)
    }

    fn fake_runtime(text: &str) -> Runtime {
        fake_runtime_with_clock(text).0
    }

    #[test]
    fn the_bias_source_and_the_transcript_root_are_resolved_once_at_start() {
        let home = std::env::temp_dir();
        let vars = crate::config::Vars {
            config_dir: None,
            xdg_config_home: None,
            home: Some(home.to_string_lossy().into_owned()),
        };

        let named = crate::config::Context {
            source: "pane".to_string(),
            ..Default::default()
        };
        let (source, root) = bias_settings(&named, &vars);
        let mut runtime = fake_runtime("x");
        runtime.bias_source = source;
        runtime.transcript_root = root;
        assert_eq!(runtime.bias_source, Ok(bias::Source::Pane));
        assert_eq!(
            runtime.transcript_root,
            Some(home.join(".claude").join("projects"))
        );

        let refused = crate::config::Context {
            source: "vosk".to_string(),
            ..Default::default()
        };
        let (why, _) = bias_settings(&refused, &vars);
        let why = why.expect_err("an unrecognised source must be refused");
        assert!(why.contains("vosk"), "got {why:?}");

        // No home, no root: the transcript source has nowhere to look, which
        // section 3 of the design treats as an ordinary miss.
        let homeless = crate::config::Vars {
            config_dir: None,
            xdg_config_home: None,
            home: None,
        };
        let (_, absent) = bias_settings(&crate::config::Context::default(), &homeless);
        assert_eq!(absent, None);
    }

    fn request(command: &str, context: &[u8]) -> Request {
        Request {
            command: command.to_string(),
            entrypoint: Some(command.to_string()),
            context: context.to_vec(),
        }
    }

    fn config_dir(tag: &str, text: Option<&str>) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("herdr-voice-reload-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        if let Some(text) = text {
            std::fs::write(dir.join("config.toml"), text).unwrap();
        }
        dir
    }

    /// A recorder whose source remembers every device it was asked to open.
    fn recording_recorder() -> (
        Recorder,
        std::sync::Arc<std::sync::Mutex<Vec<Option<String>>>>,
    ) {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let source = std::sync::Arc::clone(&seen);
        let recorder = Recorder::spawn(
            move || Box::new(crate::capture::tests_support::RecordingSource(source)),
            crate::config::Audio::default(),
            std::env::temp_dir().join(format!("daemon-reload-takes-{}", std::process::id())),
        );
        (recorder, seen)
    }

    #[test]
    fn a_configuration_equal_to_the_running_one_plans_nothing() {
        let config = crate::config::Config::default();
        let plan = plan_reload(&config, &config);
        assert_eq!(plan.audio, None);
        assert!(plan.restart.is_empty());
    }

    #[test]
    fn a_changed_audio_section_is_applied_and_the_others_are_not_named() {
        let running = crate::config::Config::default();
        let mut loaded = running.clone();
        loaded.audio.input = "Headset".to_string();
        let plan = plan_reload(&running, &loaded);
        assert_eq!(plan.audio.map(|a| a.input), Some("Headset".to_string()));
        assert!(plan.restart.is_empty());
    }

    #[test]
    fn every_other_changed_section_needs_a_restart_and_is_named_in_a_fixed_order() {
        let running = crate::config::Config::default();
        let mut loaded = running.clone();
        loaded.stt.language = "ru".to_string();
        loaded.rewrite.agent = "other".to_string();
        loaded.ui.toasts = !running.ui.toasts;
        loaded.delivery.submit = !running.delivery.submit;
        loaded.context.file_names += 1;
        loaded.ptt.release_ms += 1;
        loaded.record.transcripts = !running.record.transcripts;
        loaded.preview.enabled = !running.preview.enabled;
        let plan = plan_reload(&running, &loaded);
        assert_eq!(plan.audio, None);
        assert_eq!(
            plan.restart,
            vec!["stt", "rewrite", "ui", "delivery", "preview", "context", "ptt", "record"]
        );
    }

    #[test]
    fn a_reload_applies_audio_and_the_next_take_opens_the_new_input() {
        let (recorder, seen) = recording_recorder();
        let runtime = fake_runtime("x");
        let dir = config_dir("audio", Some("[audio]\ninput = \"New\"\n"));
        let reply = reload_from(Some(&dir), &recorder, &runtime);
        assert_eq!(reply, Reply::Ok("applied: audio".to_string()));
        assert_eq!(runtime.running.lock().unwrap().audio.input, "New");
        assert_eq!(
            recorder.start("w1:p2", None, None, None),
            crate::capture::Started::Began
        );
        assert_eq!(seen.lock().unwrap().as_slice(), [Some("New".to_string())]);
    }

    #[test]
    fn a_reload_with_nothing_different_applies_nothing() {
        let (recorder, _) = recording_recorder();
        let runtime = fake_runtime("x");
        let dir = config_dir("same", Some("[audio]\nsilence_db = -60.0\n"));
        assert_eq!(
            reload_from(Some(&dir), &recorder, &runtime),
            Reply::Ok("applied: nothing".to_string())
        );
    }

    #[test]
    fn another_section_is_named_as_needing_a_restart_every_time_until_the_daemon_restarts() {
        let (recorder, _) = recording_recorder();
        let runtime = fake_runtime("x");
        let dir = config_dir("stt", Some("[stt]\nlanguage = \"ru\"\n"));
        let said = Reply::Ok("applied: nothing; needs a restart: stt".to_string());
        assert_eq!(reload_from(Some(&dir), &recorder, &runtime), said);
        assert_eq!(
            reload_from(Some(&dir), &recorder, &runtime),
            said,
            "the running configuration still holds the old value"
        );
    }

    #[test]
    fn a_file_that_does_not_parse_changes_nothing_and_says_why() {
        let (recorder, seen) = recording_recorder();
        let runtime = fake_runtime("x");
        runtime.running.lock().unwrap().audio.input = "Kept".to_string();
        let dir = config_dir("invalid", Some("[audio\ninput = "));
        let Reply::Error(said) = reload_from(Some(&dir), &recorder, &runtime) else {
            panic!("an unparsable file must be an error");
        };
        assert!(said.contains("does not parse"), "{said}");
        assert!(said.contains("nothing was changed"), "{said}");
        assert_eq!(runtime.running.lock().unwrap().audio.input, "Kept");
        assert_eq!(
            recorder.start("w1:p2", None, None, None),
            crate::capture::Started::Began
        );
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            [None],
            "the recorder was not given the defaults"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_file_that_cannot_be_read_is_not_taken_for_an_absent_one() {
        use std::os::unix::fs::PermissionsExt;
        let (recorder, _) = recording_recorder();
        let runtime = fake_runtime("x");
        runtime.running.lock().unwrap().audio.input = "Kept".to_string();
        let dir = config_dir("unreadable", Some("[audio]\ninput = \"Other\"\n"));
        let file = dir.join("config.toml");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
        let reply = reload_from(Some(&dir), &recorder, &runtime);
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let Reply::Error(said) = reply else {
            panic!("an unreadable file must be an error");
        };
        assert!(said.contains("cannot read"), "{said}");
        assert_eq!(runtime.running.lock().unwrap().audio.input, "Kept");
    }

    #[test]
    fn the_request_is_known_to_the_daemon() {
        let (recorder, _) = recording_recorder();
        let runtime = fake_runtime("x");
        assert!(!needs_target_pane("reload"));
        let (reply, control) = answer(&request("reload", b""), &recorder, &runtime);
        assert!(matches!(control, Control::Continue));
        assert!(
            !matches!(&reply, Reply::Error(said) if said.starts_with("unknown command")),
            "reload must not fall through to the unknown-command arm: {reply:?}"
        );
    }

    /// Where a recorder built with `tag` writes its takes. A test that has to
    /// look at the files needs the same path the recorder was given, and one
    /// per tag keeps two tests from reading each other's takes.
    fn takes_dir(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("daemon-takes-{tag}-{}", std::process::id()))
    }

    /// The wav files a take left behind in `dir`. An absent directory is no
    /// files, which is what it means.
    fn wavs_in(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        entries
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.extension().is_some_and(|ext| ext == "wav"))
            .collect()
    }

    /// Whether `path` holds the whole WAV its own RIFF header declares. The
    /// recorder creates the file before writing its bytes, so its appearance
    /// alone does not mean the take is complete.
    #[cfg(unix)]
    fn wav_is_complete(path: &std::path::Path) -> bool {
        let Ok(bytes) = std::fs::read(path) else {
            return false;
        };
        if bytes.len() < 8 || &bytes[..4] != b"RIFF" {
            return false;
        }
        let size = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
        bytes.len() == 8 + size
    }

    /// A recorder that hears one loud moment and stops — clears the silence
    /// floor, so a test can reach transcription and delivery.
    fn tone_recorder(tag: &str) -> Recorder {
        Recorder::spawn(
            || Box::new(crate::capture::tests_support::ToneSource),
            crate::config::Audio::default(),
            takes_dir(tag),
        )
    }

    /// A recorder whose device goes away during the take, so the mid-take
    /// failure can be driven without hardware.
    fn losing_recorder(tag: &str) -> Recorder {
        Recorder::spawn(
            || Box::new(crate::capture::tests_support::LosingSource),
            crate::config::Audio::default(),
            std::env::temp_dir().join(format!("daemon-takes-{tag}-{}", std::process::id())),
        )
    }

    fn dictate_request() -> Request {
        request(
            "dictate",
            br#"{"focused_pane_id":"w1:p2","focused_pane_agent":"claude"}"#,
        )
    }

    /// As `runtime_with`, plus the clock. `runtime_with` keeps its signature —
    /// `FakeDeliverer` unboxed, `submit: bool` — because the existing suite
    /// calls it a dozen times.
    fn runtime_with_clock(
        deliverer: crate::delivery::tests_support::FakeDeliverer,
        submit: bool,
    ) -> (
        Runtime,
        std::sync::Arc<crate::ptt::tests_support::TestClock>,
    ) {
        let clock = std::sync::Arc::new(crate::ptt::tests_support::TestClock::default());
        let runtime = Runtime {
            recognition: Ok(Box::new(crate::stt::tests_support::Fake(Ok(
                "fix the worklog entry".to_string(),
            )))),
            bias_source: Ok(bias::Source::Auto),
            transcript_root: None,
            context: crate::config::Context::default(),
            herdr_binary: MISSING_HERDR.to_string(),
            deliverer: std::sync::Arc::new(deliverer),
            delivery_settings: crate::delivery::Settings {
                submit,
                toasts: false,
            },
            journal: Box::new(StderrJournal),
            rewrite: crate::rewrite::Resolution::Off,
            preview: crate::preview::Runtime::default(),
            poller: std::sync::Mutex::new(None),
            preview_sessions: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            skip_if_plain: true,
            sentence_case: true,
            told: std::sync::atomic::AtomicBool::new(false),
            hold: std::sync::Arc::new(std::sync::Mutex::new(crate::ptt::HoldState::Idle)),
            dictating: std::sync::Mutex::new(None),
            ptt: crate::ptt::Settings {
                release_ms: 1000,
                min_hold_ms: 300,
                toggle: false,
            },
            clock: std::sync::Arc::clone(&clock) as std::sync::Arc<dyn crate::ptt::Clock>,
            activity: std::sync::Mutex::new(Activity::Idle),
            ui: crate::config::Ui::default(),
            records: None,
            takes: std::path::PathBuf::new(),
            running: std::sync::Mutex::new(crate::config::Config::default()),
        };
        (runtime, clock)
    }

    fn runtime_with(
        deliverer: crate::delivery::tests_support::FakeDeliverer,
        submit: bool,
    ) -> Runtime {
        runtime_with_clock(deliverer, submit).0
    }

    /// A runtime whose journal the test can read back, with `[ui] toasts` as
    /// given.
    fn runtime_reading_back(
        fake: crate::delivery::tests_support::FakeDeliverer,
        toasts: bool,
    ) -> (Runtime, std::sync::Arc<RecordingJournal>) {
        let mut runtime = runtime_with(fake, false);
        runtime.delivery_settings.toasts = toasts;
        let journal = std::sync::Arc::new(RecordingJournal::default());
        runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));
        (runtime, journal)
    }

    fn journalled(journal: &std::sync::Arc<RecordingJournal>) -> Vec<String> {
        journal.0.lock().unwrap().clone()
    }

    fn records_dir(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "herdr-voice-take-records-{tag}-{}",
            std::process::id()
        ))
    }

    fn take_for_recording(tag: &str) -> crate::capture::Take {
        crate::capture::Take {
            path: records_dir(tag).join("1789729477005-4242-1.wav"),
            level_dbfs: -20.0,
            target: "wJ:pE".to_string(),
            agent: None,
            cwd: None,
            tab: None,
        }
    }

    /// A runtime that recognises `transcript`, rewrites to `rewritten`, records
    /// into a fresh directory, and hands back the journal and that directory.
    fn runtime_recording(
        transcript: &str,
        rewritten: Option<&str>,
        tag: &str,
    ) -> (
        Runtime,
        std::sync::Arc<RecordingJournal>,
        std::path::PathBuf,
    ) {
        let dir = records_dir(tag);
        std::fs::remove_dir_all(&dir).ok();
        let (mut runtime, journal) =
            runtime_reading_back(crate::delivery::tests_support::FakeDeliverer::ok(), false);
        runtime.recognition = Ok(Box::new(crate::stt::tests_support::Fake(Ok(
            transcript.to_string()
        ))));
        runtime.skip_if_plain = false;
        runtime.rewrite = match rewritten {
            Some(text) => crate::rewrite::Resolution::Engine(Box::new(
                crate::rewrite::tests_support::Fake(Ok(text.to_string())),
            )),
            None => crate::rewrite::Resolution::Off,
        };
        runtime.records = Some(crate::record::Records::new(dir.clone()));
        (runtime, journal, dir)
    }

    fn only_record_in(dir: &std::path::Path) -> serde_json::Value {
        let mut found: Vec<std::path::PathBuf> = std::fs::read_dir(dir)
            .expect("the records directory exists")
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("json"))
            .collect();
        found.sort();
        assert_eq!(found.len(), 1, "exactly one record: {found:?}");
        serde_json::from_str(&std::fs::read_to_string(&found[0]).expect("read record"))
            .expect("valid json")
    }

    #[test]
    fn a_delivered_take_leaves_no_recording_when_the_key_is_off() {
        let (mut runtime, _journal, dir) =
            runtime_recording("fix the worklog entry", Some("Fix it."), "gone");
        runtime.records = None;
        runtime.takes = dir.clone();
        std::fs::create_dir_all(&dir).expect("create the directory");
        let take = take_for_recording("gone");
        std::fs::write(&take.path, b"audio").expect("write the recording");
        let (reply, _) = transcribe(&runtime, &take, "");
        assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
        assert!(!take.path.exists(), "the recording goes with the take");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_delivered_take_keeps_its_recording_when_the_key_is_on() {
        let (mut runtime, _journal, dir) =
            runtime_recording("fix the worklog entry", Some("Fix it."), "kept");
        runtime.takes = dir.clone();
        std::fs::create_dir_all(&dir).expect("create the directory");
        let take = take_for_recording("kept");
        std::fs::write(&take.path, b"audio").expect("write the recording");
        let (reply, _) = transcribe(&runtime, &take, "");
        assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
        assert!(
            take.path.exists(),
            "the recording is kept beside its record"
        );
        assert!(
            take.path.with_extension("json").exists(),
            "and the record is there"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    const REPEATED: &str = "Продолжение следует... Продолжение следует... \
                            Продолжение следует... Продолжение следует...";

    const FLAGGED_SENTENCE_TAIL: &str = "the text is one phrase repeated 4 times, the way a \
        transcriber fills silence. It was delivered; check what reached the pane. The take is kept at";

    /// A runtime that recognises `transcript`, with the given deliverer, a journal
    /// the test can read back, `[ui] toasts` as given, no records, and a takes
    /// directory of its own that already holds the take's file.
    fn runtime_flagging(
        transcript: &str,
        tag: &str,
        toasts: bool,
        fake: crate::delivery::tests_support::FakeDeliverer,
    ) -> (
        Runtime,
        crate::capture::Take,
        std::sync::Arc<RecordingJournal>,
        std::path::PathBuf,
    ) {
        let dir = records_dir(tag);
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).expect("create the directory");
        let (mut runtime, journal) = runtime_reading_back(fake, toasts);
        runtime.recognition = Ok(Box::new(crate::stt::tests_support::Fake(Ok(
            transcript.to_string()
        ))));
        runtime.takes = dir.clone();
        let take = take_for_recording(tag);
        std::fs::write(&take.path, b"audio").expect("write the recording");
        (runtime, take, journal, dir)
    }

    #[test]
    fn a_flagged_transcript_is_delivered_unchanged_and_its_take_is_kept() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (runtime, take, _journal, dir) =
            runtime_flagging(REPEATED, "flag-kept", false, fake.clone());
        transcribe(&runtime, &take, "");
        assert!(
            fake.calls()
                .contains(&crate::delivery::tests_support::Call::Insert(
                    "wJ:pE".to_string(),
                    REPEATED.to_string()
                )),
            "{:?}",
            fake.calls()
        );
        assert!(take.path.exists(), "a flagged take is kept");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_unflagged_transcript_still_removes_its_take() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (runtime, take, _journal, dir) =
            runtime_flagging("fix the worklog entry", "flag-unflagged", false, fake);
        let (reply, _) = transcribe(&runtime, &take, "");
        assert_eq!(
            reply,
            Reply::Ok("delivered to wJ:pE [-20.0 dB]".to_string())
        );
        assert!(!take.path.exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_flagged_reply_is_the_delivery_reply_plus_the_warning() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (runtime, take, _journal, dir) = runtime_flagging(REPEATED, "flag-reply", false, fake);
        let (reply, _) = transcribe(&runtime, &take, "");
        assert_eq!(
            reply,
            Reply::Ok(format!(
                "delivered to wJ:pE [-20.0 dB]; probably not speech: {FLAGGED_SENTENCE_TAIL} {}",
                take.path.display()
            ))
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_warning_in_the_reply_is_one_line_and_carries_no_transcript_text() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (runtime, take, _journal, dir) =
            runtime_flagging(REPEATED, "flag-one-line", false, fake);
        let (reply, _) = transcribe(&runtime, &take, "");
        let Reply::Ok(text) = reply else {
            panic!("expected a confirmation");
        };
        assert!(!text.contains('\n'), "{text:?}");
        assert!(!text.contains("Продолжение"), "{text:?}");
        let sentence = repetition_sentence(4, "a\nb.wav");
        assert!(!sentence.contains('\n'), "{sentence:?}");
        assert!(sentence.contains("a b.wav"), "{sentence:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_flagged_take_is_journalled() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (runtime, take, journal, dir) = runtime_flagging(REPEATED, "flag-journal", false, fake);
        transcribe(&runtime, &take, "");
        let lines = journalled(&journal);
        let warning = format!(
            "probably not speech: pane=wJ:pE repeats=4 block_words=2 take={}",
            take.path.display()
        );
        assert_eq!(
            lines.iter().filter(|line| **line == warning).count(),
            1,
            "{lines:?}"
        );
        let delivering = lines
            .iter()
            .position(|line| line.starts_with("delivering:"))
            .expect("a delivering line");
        let flagged = lines.iter().position(|line| *line == warning).unwrap();
        assert!(delivering < flagged, "{lines:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_flagged_take_raises_a_toast_when_toasts_are_on() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (runtime, take, _journal, dir) =
            runtime_flagging(REPEATED, "flag-toast", true, fake.clone());
        transcribe(&runtime, &take, "");
        let calls = fake.calls();
        assert_eq!(
            calls.last(),
            Some(&crate::delivery::tests_support::Call::Notify(
                "Probably not speech".to_string(),
                format!("wJ:pE: {FLAGGED_SENTENCE_TAIL} {}", take.path.display())
            )),
            "{calls:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn with_toasts_off_the_warning_is_journalled_and_not_toasted() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (runtime, take, journal, dir) =
            runtime_flagging(REPEATED, "flag-no-toast", false, fake.clone());
        transcribe(&runtime, &take, "");
        assert!(
            !fake
                .calls()
                .iter()
                .any(|call| matches!(call, crate::delivery::tests_support::Call::Notify(..))),
            "{:?}",
            fake.calls()
        );
        assert!(
            journalled(&journal)
                .iter()
                .any(|line| line.starts_with("probably not speech:")),
            "{:?}",
            journalled(&journal)
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_pane_name_with_a_newline_is_one_line_in_the_journal_and_the_toast() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (runtime, mut take, journal, dir) =
            runtime_flagging(REPEATED, "flag-newline", true, fake.clone());
        take.target = "w\nJ".to_string();
        transcribe(&runtime, &take, "");
        let lines = journalled(&journal);
        let line = lines
            .iter()
            .find(|line| line.starts_with("probably not speech:"))
            .expect("the warning line");
        assert!(line.contains("pane=w J "), "{line:?}");
        assert!(!line.contains('\n'), "{line:?}");
        let Some(crate::delivery::tests_support::Call::Notify(_, body)) = fake.calls().pop() else {
            panic!("expected a toast, got {:?}", fake.calls());
        };
        assert!(body.starts_with("w J: "), "{body:?}");
        assert!(!body.contains('\n'), "{body:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_journal_line_is_one_line_when_the_take_path_holds_a_newline() {
        let repetition = crate::repeat::Repetition { times: 4, words: 2 };
        let line = probably_not_speech_line("w1:p1", &repetition, "a\nb.wav");
        assert_eq!(
            line,
            "probably not speech: pane=w1:p1 repeats=4 block_words=2 take=a b.wav"
        );
    }

    #[test]
    fn an_unflagged_take_raises_nothing() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (runtime, take, journal, dir) =
            runtime_flagging("fix the worklog entry", "flag-nothing", true, fake.clone());
        transcribe(&runtime, &take, "");
        assert!(
            !fake
                .calls()
                .iter()
                .any(|call| matches!(call, crate::delivery::tests_support::Call::Notify(..))),
            "{:?}",
            fake.calls()
        );
        assert!(
            !journalled(&journal)
                .iter()
                .any(|line| line.starts_with("probably not speech")),
            "{:?}",
            journalled(&journal)
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_flagged_take_whose_delivery_fails_gets_no_warning() {
        let fake = crate::delivery::tests_support::FakeDeliverer::failing(
            crate::delivery::DeliveryError::Rejected("pane_not_found".into()),
        );
        let (runtime, take, journal, dir) = runtime_flagging(REPEATED, "flag-failed", false, fake);
        let (reply, _) = transcribe(&runtime, &take, "");
        let Reply::Error(text) = reply else {
            panic!("expected a failed delivery, got {reply:?}");
        };
        assert!(!text.contains("probably not speech"), "{text:?}");
        assert!(
            !journalled(&journal)
                .iter()
                .any(|line| line.starts_with("probably not speech")),
            "{:?}",
            journalled(&journal)
        );
        assert!(take.path.exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_flagged_take_with_records_on_is_kept_and_warned() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (mut runtime, take, _journal, dir) =
            runtime_flagging(REPEATED, "flag-records", false, fake);
        runtime.records = Some(crate::record::Records::new(dir.clone()));
        let (reply, _) = transcribe(&runtime, &take, "");
        let Reply::Ok(text) = reply else {
            panic!("expected a confirmation");
        };
        assert!(text.contains("probably not speech"), "{text:?}");
        assert!(take.path.exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A read-only directory is what refuses a `remove_file` on Unix; the file's
    /// own mode does not. Unix-only for that reason.
    #[test]
    #[cfg(unix)]
    fn a_recording_that_cannot_be_removed_does_not_end_the_take_and_is_reported() {
        use std::os::unix::fs::PermissionsExt;

        let (mut runtime, journal, dir) =
            runtime_recording("fix the worklog entry", Some("Fix it."), "stuck");
        runtime.records = None;
        runtime.takes = dir.clone();
        std::fs::create_dir_all(&dir).expect("create the directory");
        let take = take_for_recording("stuck");
        std::fs::write(&take.path, b"audio").expect("write the recording");
        // Enough older takes that the bound has removals to attempt as well, so
        // that this one fixture covers both journal lines: the recording that
        // could not be removed, and the bound that could not do its own work.
        for n in 0..=crate::record::KEEP {
            let name = format!("{}-1-{n}", 1_000_000_000_000u64 + n as u64);
            std::fs::write(dir.join(format!("{name}.wav")), b"audio").expect("wav");
        }
        let mut locked = std::fs::metadata(&dir).expect("metadata").permissions();
        locked.set_mode(0o500);
        std::fs::set_permissions(&dir, locked).expect("lock the directory");

        let (reply, _) = transcribe(&runtime, &take, "");

        let mut open = std::fs::metadata(&dir).expect("metadata").permissions();
        open.set_mode(0o700);
        std::fs::set_permissions(&dir, open).expect("unlock the directory");

        assert!(
            matches!(reply, Reply::Ok(_)),
            "the text was delivered; the recording is a separate matter: {reply:?}"
        );
        assert!(take.path.exists(), "and the recording is still there");
        let lines = journalled(&journal);
        let kept = lines
            .iter()
            .find(|line| line.starts_with("recording kept:"))
            .unwrap_or_else(|| panic!("the failure is reported: {lines:?}"));
        assert!(
            kept.contains(&take.path.display().to_string()),
            "and it names the file: {kept}"
        );
        assert!(kept.contains("remove the"), "and what to do next: {kept}");
        let stuck = lines
            .iter()
            .find(|line| line.starts_with("take not removed:"))
            .unwrap_or_else(|| panic!("the bound's own failure is reported too: {lines:?}"));
        assert!(
            stuck.contains("takes could not be removed"),
            "one line naming how many: {stuck}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_take_whose_delivery_was_refused_keeps_its_recording_with_the_key_off() {
        let dir = records_dir("refused");
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).expect("create the directory");
        let fake = crate::delivery::tests_support::FakeDeliverer::failing(
            crate::delivery::DeliveryError::Rejected("pane_not_found".into()),
        );
        let (mut runtime, _journal) = runtime_reading_back(fake, false);
        runtime.recognition = Ok(Box::new(crate::stt::tests_support::Fake(Ok(
            "fix the worklog entry".to_string(),
        ))));
        runtime.records = None;
        runtime.takes = dir.clone();
        let take = take_for_recording("refused");
        std::fs::write(&take.path, b"audio").expect("write the recording");
        let (reply, _) = transcribe(&runtime, &take, "");
        assert!(matches!(reply, Reply::Error(_)), "{reply:?}");
        assert!(
            take.path.exists(),
            "the reply names this path; deleting it would point at nothing"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_take_that_failed_recognition_keeps_its_recording_with_the_key_off() {
        let (mut runtime, _journal, dir) = runtime_recording("unused", Some("unused"), "no-engine");
        runtime.records = None;
        runtime.recognition = Err("no engine is configured".to_string());
        runtime.takes = dir.clone();
        std::fs::create_dir_all(&dir).expect("create the directory");
        let take = take_for_recording("no-engine");
        std::fs::write(&take.path, b"audio").expect("write the recording");
        let (reply, _) = transcribe(&runtime, &take, "");
        assert!(matches!(reply, Reply::Error(_)), "{reply:?}");
        assert!(
            take.path.exists(),
            "the reply names this path; deleting it would point at nothing"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_take_that_never_reached_delivery_still_has_the_bound_run_for_it() {
        let (mut runtime, _journal, dir) =
            runtime_recording("unused", Some("unused"), "no-recognition");
        runtime.records = None;
        runtime.recognition = Err("no engine is configured".to_string());
        std::fs::create_dir_all(&dir).expect("create the directory");
        // Fifty-one takes' recordings, none of them the one in hand.
        for n in 0..=crate::record::KEEP {
            let name = format!("{}-1-{n}", 1_000_000_000_000u64 + n as u64);
            std::fs::write(dir.join(format!("{name}.wav")), b"audio").expect("wav");
        }
        runtime.takes = dir.clone();
        let take = take_for_recording("no-recognition");
        let (reply, _) = transcribe(&runtime, &take, "");
        assert!(
            matches!(reply, Reply::Error(_)),
            "recognition is unavailable: {reply:?}"
        );
        let left = std::fs::read_dir(&dir).expect("read dir").flatten().count();
        assert_eq!(
            left,
            crate::record::KEEP,
            "the bound runs on the exit that gives up before delivery"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_rewritten_take_records_both_stages() {
        let (runtime, _journal, dir) = runtime_recording(
            "fix the worklog entry",
            Some("Fix the worklog entry."),
            "both",
        );
        let take = take_for_recording("both");
        let (reply, _) = transcribe(&runtime, &take, "");
        assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
        let doc = only_record_in(&dir);
        assert_eq!(doc["transcript"], "fix the worklog entry");
        assert_eq!(doc["rewrite"]["ran"], true);
        assert_eq!(doc["rewrite"]["text"], "Fix the worklog entry.");
        assert_eq!(
            doc["take"],
            take.path
                .file_stem()
                .and_then(|s| s.to_str())
                .expect("a stem")
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_key_being_off_writes_neither_stage() {
        let (mut runtime, journal, dir) = runtime_recording(
            "fix the worklog entry",
            Some("Fix the worklog entry."),
            "off",
        );
        // Built through the key rather than set by hand, and the directory is
        // made first so the assertion below bites instead of passing on a
        // directory that was never created.
        runtime.records = crate::record::records_for(&crate::config::Record::default(), &dir);
        assert!(runtime.records.is_none(), "the default key is off");
        std::fs::create_dir_all(&dir).expect("create the directory");
        let take = take_for_recording("off");
        let (reply, _) = transcribe(&runtime, &take, "");
        assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
        let written: Vec<std::path::PathBuf> = std::fs::read_dir(&dir)
            .expect("the directory exists")
            .flatten()
            .map(|entry| entry.path())
            .collect();
        assert!(
            written.is_empty(),
            "nothing is written with the key off: {written:?}"
        );
        // This take's recording was never written, so the removal on the
        // delivery-success arm meets a file that is not there. That is the
        // outcome it wanted, not a failure: nothing may say the recording was
        // kept, because there is no recording and no file to go and remove.
        let lines = journalled(&journal);
        assert!(
            !lines.iter().any(|line| line.starts_with("recording kept:")),
            "a recording that was already gone is not a failure: {lines:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_record_that_cannot_be_written_does_not_end_the_take() {
        let (mut runtime, journal, dir) = runtime_recording(
            "fix the worklog entry",
            Some("Fix the worklog entry."),
            "blocked",
        );
        // A file where the directory should be: the record cannot be written and
        // the take must not care.
        std::fs::create_dir_all(&dir).expect("create parent");
        let blocked = dir.join("no-directory-here");
        std::fs::write(&blocked, b"in the way").expect("write blocker");
        runtime.records = Some(crate::record::Records::new(blocked));
        let take = take_for_recording("blocked");
        let (reply, _) = transcribe(&runtime, &take, "");
        assert!(
            matches!(reply, Reply::Ok(_)),
            "the take is still delivered: {reply:?}"
        );
        let lines = journalled(&journal);
        assert!(
            lines.iter().any(|line| line.starts_with("record failed:")),
            "the failure is recorded, not swallowed: {lines:?}"
        );
        assert!(
            lines.iter().any(|line| line.contains("delivering:")),
            "the delivering line still goes out: {lines:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_five_rewrite_outcomes_are_each_named() {
        use crate::record::Rewrite;

        let mut runtime = fake_runtime("some spoken words");
        runtime.rewrite = crate::rewrite::Resolution::Off;
        assert_eq!(
            resolve_rewrite(&runtime, "some spoken words", ""),
            Rewrite::Off
        );

        runtime.rewrite = crate::rewrite::Resolution::Unavailable("no engine".to_string());
        assert_eq!(
            resolve_rewrite(&runtime, "some spoken words", ""),
            Rewrite::Unavailable {
                why: "no engine".to_string()
            }
        );

        // Eight words or fewer, no run of two ASCII letters, nothing shared with
        // an empty bias: exactly what `rewrite::skip::plain` skips.
        runtime.rewrite = crate::rewrite::Resolution::Engine(Box::new(
            crate::rewrite::tests_support::Fake(Ok("never called".to_string())),
        ));
        runtime.skip_if_plain = true;
        assert_eq!(
            resolve_rewrite(&runtime, "просто пара слов", ""),
            Rewrite::Skipped
        );

        // The same runtime with the gate off reaches the engine.
        runtime.skip_if_plain = false;
        assert_eq!(
            resolve_rewrite(&runtime, "просто пара слов", ""),
            Rewrite::Ran {
                text: "never called".to_string()
            }
        );

        runtime.rewrite = crate::rewrite::Resolution::Engine(Box::new(
            crate::rewrite::tests_support::Fake(Err("the endpoint refused".to_string())),
        ));
        match resolve_rewrite(&runtime, "просто пара слов", "") {
            Rewrite::Failed { why } => assert!(
                why.contains("the endpoint refused"),
                "the reason travels with the outcome: {why}"
            ),
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn an_unavailable_engine_still_tells_the_person_once() {
        let (mut runtime, journal) =
            runtime_reading_back(crate::delivery::tests_support::FakeDeliverer::ok(), false);
        runtime.rewrite = crate::rewrite::Resolution::Unavailable("no engine".to_string());
        let _ = resolve_rewrite(&runtime, "some spoken words", "");
        let _ = resolve_rewrite(&runtime, "some spoken words", "");
        let notices = journalled(&journal)
            .into_iter()
            .filter(|line| line.contains("no engine"))
            .count();
        assert_eq!(notices, 1, "one notice per daemon, not per take");
    }

    #[test]
    fn the_rename_notice_names_the_count_and_the_keys() {
        let keys = [
            "ctrl+g".to_string(),
            "prefix+i".to_string(),
            "ctrl+shift+g".to_string(),
        ];
        let (title, body) = rename_notice(&keys).expect("a notice");
        assert_eq!(title, "Dictation: the plugin id changed");
        assert_eq!(
            body,
            "3 keys still name haurylau.voice, which no longer exists: ctrl+g, \
             prefix+i and ctrl+shift+g. Run the setup action to repair them."
        );
    }

    #[test]
    fn one_key_gives_the_notice_in_the_singular_and_names_only_that_key() {
        let (_, body) = rename_notice(&["prefix+i".to_string()]).expect("a notice");
        assert_eq!(
            body,
            "1 key still names haurylau.voice, which no longer exists: prefix+i. \
             Run the setup action to repair it."
        );
    }

    #[test]
    fn no_superseded_key_is_no_notice() {
        assert!(rename_notice(&[]).is_none());
    }

    #[test]
    fn the_rename_journal_line_carries_the_same_count_and_keys() {
        let keys = ["ctrl+g".to_string(), "prefix+i".to_string()];
        assert_eq!(
            rename_notice_line(&keys),
            "rename: 2 keys still name haurylau.voice: ctrl+g and prefix+i"
        );
    }

    #[test]
    fn the_rename_notice_is_journalled_and_raised_once() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (runtime, journal) = runtime_reading_back(fake.clone(), true);
        announce_rename(&runtime, &["ctrl+g".to_string()]);
        assert_eq!(
            journalled(&journal),
            vec!["rename: 1 key still names haurylau.voice: ctrl+g"]
        );
        assert_eq!(
            fake.calls(),
            vec![crate::delivery::tests_support::Call::Notify(
                "Dictation: the plugin id changed".into(),
                "1 key still names haurylau.voice, which no longer exists: ctrl+g. \
                 Run the setup action to repair it."
                    .into()
            )],
            "once per daemon start, and exactly the body the design pins"
        );
    }

    #[test]
    fn no_superseded_key_raises_nothing_and_records_nothing() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (runtime, journal) = runtime_reading_back(fake.clone(), true);
        announce_rename(&runtime, &[]);
        assert!(
            journalled(&journal).is_empty(),
            "{:?}",
            journalled(&journal)
        );
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    }

    /// The rule the file already states above `toast`: `[ui] toasts` decides
    /// whether the person is interrupted, never whether something is recorded.
    #[test]
    fn with_toasts_off_the_rename_notice_is_still_journalled() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (runtime, journal) = runtime_reading_back(fake.clone(), false);
        announce_rename(&runtime, &["ctrl+g".to_string()]);
        assert_eq!(
            journalled(&journal),
            vec!["rename: 1 key still names haurylau.voice: ctrl+g"]
        );
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    }

    /// A notice herdr refuses is recorded rather than lost, and the start goes
    /// on.
    #[test]
    fn a_refused_rename_notice_is_recorded_and_the_start_continues() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok().and_notify_fails(
            crate::delivery::DeliveryError::Rejected("ui_busy".to_string()),
        );
        let (runtime, journal) = runtime_reading_back(fake, true);
        announce_rename(&runtime, &["ctrl+g".to_string()]);
        let written = journalled(&journal);
        assert_eq!(written.len(), 2, "{written:?}");
        assert_eq!(
            written[0],
            "rename: 1 key still names haurylau.voice: ctrl+g"
        );
        assert!(written[1].starts_with("toast failed:"), "{written:?}");
    }

    #[test]
    fn a_finished_take_reaches_delivery_and_the_reply_confirms_the_pane_not_the_text() {
        let recorder = tone_recorder("delivered");
        let runtime = runtime_with(crate::delivery::tests_support::FakeDeliverer::ok(), false);
        let request = dictate_request();
        answer(&request, &recorder, &runtime);
        let (reply, _) = answer(&request, &recorder, &runtime);
        match reply {
            Reply::Ok(text) => {
                assert!(text.contains("delivered to w1:p2"), "got {text:?}");
                assert!(text.contains("dB"), "got {text:?}");
                assert!(!text.contains("fix the worklog entry"), "got {text:?}");
            }
            other => panic!("expected a confirmation, got {other:?}"),
        }
    }

    #[test]
    fn submit_off_inserts_and_never_submits() {
        let recorder = tone_recorder("insert-only");
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let runtime = runtime_with(fake.clone(), false);
        let request = dictate_request();
        answer(&request, &recorder, &runtime);
        answer(&request, &recorder, &runtime);
        assert_eq!(
            fake.calls(),
            vec![crate::delivery::tests_support::Call::Insert(
                "w1:p2".into(),
                "Fix the worklog entry".into()
            )]
        );
    }

    #[test]
    fn submit_on_with_an_agent_submits() {
        let recorder = tone_recorder("submit");
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let runtime = runtime_with(fake.clone(), true); // dictate_request() names "claude"
        let request = dictate_request();
        answer(&request, &recorder, &runtime);
        answer(&request, &recorder, &runtime);
        assert_eq!(
            fake.calls(),
            vec![crate::delivery::tests_support::Call::Submit(
                "w1:p2".into(),
                "Fix the worklog entry".into()
            )]
        );
    }

    #[test]
    fn submit_on_with_no_agent_falls_back_to_insert() {
        let recorder = tone_recorder("fallback");
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let runtime = runtime_with(fake.clone(), true);
        let request = request("dictate", br#"{"focused_pane_id":"w1:p2"}"#); // no agent
        answer(&request, &recorder, &runtime);
        answer(&request, &recorder, &runtime);
        assert_eq!(
            fake.calls(),
            vec![crate::delivery::tests_support::Call::Insert(
                "w1:p2".into(),
                "Fix the worklog entry".into()
            )]
        );
    }

    #[test]
    fn a_rejected_call_fails_the_delivery_keeps_the_audio_and_carries_the_text_and_the_reason() {
        let recorder = tone_recorder("rejected");
        let fake = crate::delivery::tests_support::FakeDeliverer::failing(
            crate::delivery::DeliveryError::Rejected("pane_not_found".into()),
        );
        let runtime = runtime_with(fake, false);
        let request = dictate_request();
        answer(&request, &recorder, &runtime);
        let (reply, _) = answer(&request, &recorder, &runtime);
        let text = match reply {
            Reply::Error(text) => text,
            other => panic!("expected a failed delivery (Reply::Error), got {other:?}"),
        };
        assert!(
            text.contains("could not deliver to w1:p2 (pane_not_found)"),
            "got {text:?}"
        );
        assert!(text.contains("text: Fix the worklog entry"), "got {text:?}");
        let path = text
            .split("kept at ")
            .nth(1)
            .unwrap()
            .split(';')
            .next()
            .unwrap();
        assert!(std::path::Path::new(path).exists(), "AC-10: {path}");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn the_failure_reply_survives_one_read_line_when_the_transcript_and_the_reason_carry_newlines()
    {
        let recorder = tone_recorder("newlines");
        let fake = crate::delivery::tests_support::FakeDeliverer::failing(
            crate::delivery::DeliveryError::Rejected("pane\nnot\nfound".into()),
        );
        let runtime = Runtime {
            recognition: Ok(Box::new(crate::stt::tests_support::Fake(Ok(
                "line one\nline two".to_string(),
            )))),
            bias_source: Ok(bias::Source::Auto),
            transcript_root: None,
            context: crate::config::Context::default(),
            herdr_binary: MISSING_HERDR.to_string(),
            deliverer: std::sync::Arc::new(fake),
            delivery_settings: crate::delivery::Settings {
                submit: false,
                toasts: false,
            },
            journal: Box::new(StderrJournal),
            rewrite: crate::rewrite::Resolution::Off,
            preview: crate::preview::Runtime::default(),
            poller: std::sync::Mutex::new(None),
            preview_sessions: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            skip_if_plain: true,
            sentence_case: true,
            told: std::sync::atomic::AtomicBool::new(false),
            hold: std::sync::Arc::new(std::sync::Mutex::new(crate::ptt::HoldState::Idle)),
            dictating: std::sync::Mutex::new(None),
            ptt: crate::ptt::Settings {
                release_ms: 1000,
                min_hold_ms: 300,
                toggle: false,
            },
            // This test never holds a key; the real clock is the plain choice.
            clock: std::sync::Arc::new(crate::ptt::SystemClock::default()),
            activity: std::sync::Mutex::new(Activity::Idle),
            ui: crate::config::Ui::default(),
            records: None,
            takes: std::path::PathBuf::new(),
            running: std::sync::Mutex::new(crate::config::Config::default()),
        };
        let request = dictate_request();
        answer(&request, &recorder, &runtime);
        let (reply, _) = answer(&request, &recorder, &runtime);

        // No embedded newline may reach the wire: writeln! adds exactly one
        // trailing '\n', and if either collapse were dropped, an embedded one
        // would create a second line the protocol's single read_line can never
        // see.
        let mut buffer = Vec::new();
        reply.write_to(&mut buffer).expect("write");
        assert_eq!(
            buffer.iter().filter(|&&b| b == b'\n').count(),
            1,
            "the frame must carry exactly one newline, got {:?}",
            String::from_utf8_lossy(&buffer)
        );

        let mut reader = std::io::BufReader::new(&buffer[..]);
        let round_tripped = Reply::read_from(&mut reader).expect("read");
        let text = match round_tripped {
            Reply::Error(text) => text,
            other => panic!("expected Reply::Error, got {other:?}"),
        };
        assert!(text.contains("Line one line two"), "got {text:?}");
        assert!(text.contains("pane not found"), "got {text:?}");
        let path = text
            .split("kept at ")
            .nth(1)
            .unwrap()
            .split(';')
            .next()
            .unwrap();
        assert!(std::path::Path::new(path).exists(), "AC-10: {path}");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn the_pane_and_the_path_are_collapsed_too_although_they_precede_the_transcript() {
        // Whether herdr can hand back a pane id with a newline in it is not
        // established either way; the cost of defending against it is nothing,
        // so both it and the take's path (also ahead of the transcript) are
        // collapsed the same way the reason and the transcript already are.
        let take = crate::capture::Take {
            path: std::path::PathBuf::from("/tmp/oddly\nnamed.wav"),
            level_dbfs: -10.0,
            target: "w1\n:p2".to_string(),
            agent: None,
            cwd: None,
            tab: None,
        };
        let fake = crate::delivery::tests_support::FakeDeliverer::failing(
            crate::delivery::DeliveryError::Rejected("pane_not_found".into()),
        );
        let runtime = runtime_with(fake, false);
        let (reply, reported) = transcribe(&runtime, &take, "");
        assert_eq!(
            reported,
            Reported::Yes,
            "the delivery branch reports its own failure; that is what lets a \
             hold know which failures it still has to announce"
        );
        let text = match reply {
            Reply::Error(text) => text,
            other => panic!("expected Reply::Error, got {other:?}"),
        };
        assert!(!text.contains('\n'), "got {text:?}");
        assert!(text.contains("w1 :p2"), "got {text:?}");
        assert!(text.contains("/tmp/oddly named.wav"), "got {text:?}");
    }

    #[test]
    fn the_delivering_line_precedes_the_failure_line_and_names_the_reason() {
        let recorder = tone_recorder("journal-order");
        let fake = crate::delivery::tests_support::FakeDeliverer::failing(
            crate::delivery::DeliveryError::Rejected("pane_not_found".into()),
        );
        let journal = std::sync::Arc::new(RecordingJournal::default());
        let mut runtime = runtime_with(fake, false);
        runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));
        let request = dictate_request();
        answer(&request, &recorder, &runtime);
        answer(&request, &recorder, &runtime);

        // Three lines now: the take's bias line comes first, before anything
        // is transcribed or delivered. Its own content is asserted by
        // `the_bias_line_carries_counts_and_never_the_conversation_it_was_built_from`.
        let lines = journal.0.lock().unwrap();
        assert_eq!(lines.len(), 3, "got {lines:?}");
        assert!(lines[0].starts_with("bias "), "got {lines:?}");
        assert!(lines[1].contains("Fix the worklog entry"), "got {lines:?}");
        assert!(
            lines[2].contains("w1:p2") && lines[2].contains("pane_not_found"),
            "got {lines:?}"
        );
    }

    /// A journal that pushes into a trace shared with a deliverer, so a test
    /// can see the two interleaved rather than only each one's own order.
    struct TracingJournal(std::sync::Arc<std::sync::Mutex<Vec<String>>>);
    impl Journal for TracingJournal {
        fn write(&self, line: &str) {
            self.0.lock().unwrap().push(format!("journal:{line}"));
        }
    }

    /// Wraps a `FakeDeliverer`, recording each call into the same trace a
    /// `TracingJournal` writes to, before delegating to the fake's own
    /// behavior (result and call log). This is what lets a test tell "the
    /// journal line was written" apart from "the journal line was written
    /// before delivery was attempted" — asserting only the two journal lines'
    /// order relative to each other proves neither, since both are written
    /// only after `deliver` returns.
    struct TracingDeliverer {
        trace: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        inner: crate::delivery::tests_support::FakeDeliverer,
    }
    impl crate::delivery::Deliverer for TracingDeliverer {
        fn insert(&self, pane: &str, text: &str) -> Result<(), crate::delivery::DeliveryError> {
            self.trace
                .lock()
                .unwrap()
                .push(format!("deliver:insert:{pane}"));
            self.inner.insert(pane, text)
        }
        fn submit(&self, pane: &str, text: &str) -> Result<(), crate::delivery::DeliveryError> {
            self.trace
                .lock()
                .unwrap()
                .push(format!("deliver:submit:{pane}"));
            self.inner.submit(pane, text)
        }
        fn notify(&self, title: &str, body: &str) -> Result<(), crate::delivery::DeliveryError> {
            self.trace
                .lock()
                .unwrap()
                .push("deliver:notify".to_string());
            self.inner.notify(title, body)
        }
        fn send_keys(
            &self,
            pane: &str,
            keys: &[&str],
        ) -> Result<(), crate::delivery::DeliveryError> {
            self.trace
                .lock()
                .unwrap()
                .push(format!("deliver:send_keys:{pane}"));
            self.inner.send_keys(pane, keys)
        }
    }

    #[test]
    fn the_delivering_line_is_written_before_delivery_is_attempted_not_merely_before_the_failure_line(
    ) {
        let recorder = tone_recorder("journal-pinned");
        let trace = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let deliverer = TracingDeliverer {
            trace: std::sync::Arc::clone(&trace),
            inner: crate::delivery::tests_support::FakeDeliverer::failing(
                crate::delivery::DeliveryError::Rejected("pane_not_found".into()),
            ),
        };
        let mut runtime = runtime_with(crate::delivery::tests_support::FakeDeliverer::ok(), false);
        runtime.deliverer = std::sync::Arc::new(deliverer);
        runtime.journal = Box::new(TracingJournal(std::sync::Arc::clone(&trace)));
        let request = dictate_request();
        answer(&request, &recorder, &runtime);
        answer(&request, &recorder, &runtime);

        // The take's bias line is written on this journal too, ahead of
        // everything here; this test is about the delivering line's position
        // relative to the delivery attempt, so the bias line is filtered out
        // rather than pinned into the expected sequence.
        let trace: Vec<String> = trace
            .lock()
            .unwrap()
            .iter()
            .filter(|line| !line.starts_with("journal:bias"))
            .cloned()
            .collect();
        assert_eq!(
            trace,
            vec![
                "journal:delivering: Fix the worklog entry".to_string(),
                "deliver:insert:w1:p2".to_string(),
                "journal:delivery failed: pane=w1:p2 reason=pane_not_found".to_string(),
            ],
            "the delivering line must precede the delivery attempt itself, not just the failure line"
        );
    }

    #[test]
    fn a_toast_is_raised_on_a_failed_delivery_only_when_ui_toasts_is_on() {
        for (toasts, expect_notify) in [(true, true), (false, false)] {
            let recorder = tone_recorder(&format!("toast-{toasts}"));
            let fake = crate::delivery::tests_support::FakeDeliverer::failing(
                crate::delivery::DeliveryError::Rejected("pane_not_found".into()),
            );
            let mut runtime = runtime_with(fake.clone(), false);
            runtime.delivery_settings.toasts = toasts;
            let request = dictate_request();
            answer(&request, &recorder, &runtime);
            answer(&request, &recorder, &runtime);
            let notified = fake
                .calls()
                .iter()
                .any(|c| matches!(c, crate::delivery::tests_support::Call::Notify(..)));
            assert_eq!(notified, expect_notify, "toasts = {toasts}");
            if notified {
                assert!(matches!(
                    fake.calls().last(),
                    Some(crate::delivery::tests_support::Call::Notify(title, body))
                        if title == "Delivery failed" && body == "w1:p2: the text is in the plugin log"
                ));
            }
        }
    }

    #[test]
    fn a_toast_that_cannot_be_raised_is_still_recorded_in_the_journal() {
        let recorder = tone_recorder("toast-fails");
        let fake = crate::delivery::tests_support::FakeDeliverer::failing(
            crate::delivery::DeliveryError::Rejected("pane_not_found".into()),
        )
        .and_notify_fails(crate::delivery::DeliveryError::NotFound {
            binary: "herdr".into(),
            path: "/usr/bin".into(),
        });
        let journal = std::sync::Arc::new(RecordingJournal::default());
        let mut runtime = runtime_with(fake, false);
        runtime.delivery_settings.toasts = true;
        runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));
        let request = dictate_request();
        answer(&request, &recorder, &runtime);
        answer(&request, &recorder, &runtime);

        let lines = journal.0.lock().unwrap();
        assert_eq!(
            lines.len(),
            4,
            "the toast's own failure must be journaled too, got {lines:?}"
        );
        assert!(lines[0].starts_with("bias "), "got {lines:?}");
        assert!(lines[1].contains("Fix the worklog entry"), "got {lines:?}");
        assert!(
            lines[2].contains("w1:p2") && lines[2].contains("pane_not_found"),
            "got {lines:?}"
        );
        assert!(lines[3].contains("toast"), "got {lines:?}");
    }

    #[test]
    fn a_working_rewrite_engine_changes_the_delivered_text() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let mut runtime = runtime_with(fake.clone(), false);
        runtime.rewrite =
            crate::rewrite::Resolution::Engine(Box::new(crate::rewrite::tests_support::Fake(Ok(
                "rewritten text with plenty of words so the skip heuristic never applies here"
                    .to_string(),
            ))));
        let recorder = tone_recorder("rewrite-hit");
        let request = dictate_request();
        answer(&request, &recorder, &runtime);
        answer(&request, &recorder, &runtime);

        assert!(
            fake.calls().iter().any(|c| matches!(
                c,
                crate::delivery::tests_support::Call::Insert(pane, text)
                    if pane == "w1:p2"
                        && text == "rewritten text with plenty of words so the skip heuristic never applies here"
            )),
            "got {:?}",
            fake.calls()
        );
    }

    #[test]
    fn a_failed_rewrite_engine_delivers_the_transcript_and_tells_once() {
        let journal = std::sync::Arc::new(RecordingJournal::default());
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let mut runtime = runtime_with(fake.clone(), false);
        runtime.rewrite = crate::rewrite::Resolution::Engine(Box::new(
            crate::rewrite::tests_support::Fake(Err("engine refused the connection".to_string())),
        ));
        runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));
        let recorder = tone_recorder("rewrite-fail");

        // Two takes; the skip heuristic does not matter here since the canned
        // recognition text is short and plain — a short circuit still delivers
        // the same transcript this test asserts on either way.
        let request = dictate_request();
        answer(&request, &recorder, &runtime);
        answer(&request, &recorder, &runtime);
        answer(&request, &recorder, &runtime);
        answer(&request, &recorder, &runtime);

        assert!(
            fake.calls().iter().all(|c| !matches!(
                c,
                crate::delivery::tests_support::Call::Insert(_, text) if text != "Fix the worklog entry"
            )),
            "got {:?}",
            fake.calls()
        );

        let lines = journal.0.lock().unwrap();
        let notices = lines
            .iter()
            .filter(|l| l.contains("rewrite unavailable"))
            .count();
        assert_eq!(notices, 1, "got {lines:?}");
    }

    #[test]
    fn an_unavailable_rewrite_resolution_delivers_the_transcript_and_tells_once() {
        let journal = std::sync::Arc::new(RecordingJournal::default());
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let mut runtime = runtime_with(fake.clone(), false);
        runtime.rewrite = crate::rewrite::Resolution::Unavailable("agent not invoked".to_string());
        runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));
        let recorder = tone_recorder("rewrite-unavailable");
        let request = dictate_request();
        answer(&request, &recorder, &runtime);
        answer(&request, &recorder, &runtime);
        answer(&request, &recorder, &runtime);
        answer(&request, &recorder, &runtime);

        assert!(
            fake.calls().iter().any(|c| matches!(
                c,
                crate::delivery::tests_support::Call::Insert(_, text) if text == "Fix the worklog entry"
            )),
            "got {:?}",
            fake.calls()
        );

        // Distinguishes Unavailable from Off: Unavailable tells once, Off never
        // tells at all (see resolution_off_never_tells below). Two takes, one
        // notice — the same shape a_failed_rewrite_engine_delivers_the_transcript_and_tells_once
        // proves.
        let lines = journal.0.lock().unwrap();
        let notices = lines
            .iter()
            .filter(|l| l.contains("rewrite unavailable"))
            .count();
        assert_eq!(notices, 1, "got {lines:?}");
    }

    #[test]
    fn resolution_off_never_tells() {
        let journal = std::sync::Arc::new(RecordingJournal::default());
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let mut runtime = runtime_with(fake.clone(), false);
        runtime.rewrite = crate::rewrite::Resolution::Off;
        runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));
        let recorder = tone_recorder("rewrite-off");
        let request = dictate_request();
        answer(&request, &recorder, &runtime);
        answer(&request, &recorder, &runtime);

        assert!(
            fake.calls().iter().any(|c| matches!(
                c,
                crate::delivery::tests_support::Call::Insert(_, text) if text == "Fix the worklog entry"
            )),
            "got {:?}",
            fake.calls()
        );

        // The distinguishing assertion versus the Unavailable test above: Off
        // produces zero notices, not one.
        let lines = journal.0.lock().unwrap();
        assert!(
            !lines.iter().any(|l| l.contains("rewrite unavailable")),
            "Off must never tell, got {lines:?}"
        );
    }

    #[test]
    fn a_short_plain_transcript_with_a_configured_engine_still_skips_it() {
        // Every other Resolution::Engine test above uses either a long
        // string ("...so the skip heuristic never applies here") or the
        // canned "fix the worklog entry", which is all-Latin and so fails
        // has_latin_run before the wiring is even reached — neither could
        // catch a reversed or missing skip check. "открой файл" has no Latin
        // letters, is two words (well under the 8-word limit), and shares no
        // word with an empty bias string — it genuinely satisfies all three
        // of rewrite::skip::plain's checks (src/rewrite/skip.rs).
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let mut runtime = runtime_with(fake.clone(), false);
        runtime.recognition = Ok(Box::new(crate::stt::tests_support::Fake(Ok(
            "открой файл".to_string()
        ))));
        // Bypasses the pane/transcript sources entirely so the bias string
        // handed to the skip check is deterministically empty, not whatever
        // a live-herdr-less Auto attempt happens to collect.
        runtime.bias_source = Err("no pane source in this test".to_string());
        // A Fake that WOULD change the delivered text if it were ever
        // called — proving the skip really did bypass the engine, not just
        // that plain() returns true in isolation.
        runtime.rewrite = crate::rewrite::Resolution::Engine(Box::new(
            crate::rewrite::tests_support::Fake(Ok("this must never be delivered".to_string())),
        ));
        let recorder = tone_recorder("skip-with-engine");
        let request = dictate_request();
        answer(&request, &recorder, &runtime);
        answer(&request, &recorder, &runtime);

        assert_eq!(
            fake.calls(),
            vec![crate::delivery::tests_support::Call::Insert(
                "w1:p2".into(),
                "Открой файл".into()
            )]
        );
    }

    /// One take through `transcribe` with the given recognised transcript, the
    /// given rewrite resolution, and the two rewrite keys. Returns the delivery
    /// fake's calls and the journal lines.
    fn delivered_with_casing(
        tag: &str,
        transcript: &str,
        rewrite: crate::rewrite::Resolution,
        skip_if_plain: bool,
        sentence_case: bool,
    ) -> (Vec<crate::delivery::tests_support::Call>, Vec<String>) {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (mut runtime, journal) = runtime_reading_back(fake.clone(), false);
        runtime.recognition = Ok(Box::new(crate::stt::tests_support::Fake(Ok(
            transcript.to_string()
        ))));
        runtime.rewrite = rewrite;
        runtime.skip_if_plain = skip_if_plain;
        runtime.sentence_case = sentence_case;
        let take = take_for_recording(tag);
        let (reply, reported) = transcribe(&runtime, &take, "");
        assert!(matches!(reply, Reply::Ok(_)), "{tag}: {reply:?}");
        assert_eq!(reported, Reported::No, "{tag}");
        (fake.calls(), journalled(&journal))
    }

    fn inserted_text(tag: &str, calls: &[crate::delivery::tests_support::Call]) -> String {
        let inserts: Vec<&str> = calls
            .iter()
            .filter_map(|call| match call {
                crate::delivery::tests_support::Call::Insert(pane, text) if pane == "wJ:pE" => {
                    Some(text.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(inserts.len(), 1, "{tag}: {calls:?}");
        inserts[0].to_string()
    }

    #[test]
    fn c1_engine_off_delivers_the_transcript_sentence_cased() {
        let (calls, lines) = delivered_with_casing(
            "casing-c1",
            "spawn worker tasks in parallel",
            crate::rewrite::Resolution::Off,
            true,
            true,
        );
        assert_eq!(
            calls,
            vec![crate::delivery::tests_support::Call::Insert(
                "wJ:pE".into(),
                "Spawn worker tasks in parallel".into()
            )]
        );
        assert!(
            !lines
                .iter()
                .any(|line| line.contains("rewrite unavailable")),
            "off adds no notice: {lines:?}"
        );
    }

    #[test]
    fn c2_each_sentence_terminator_starts_a_capitalized_sentence() {
        let (calls, _lines) = delivered_with_casing(
            "casing-c2",
            "first. second one? third! fourth",
            crate::rewrite::Resolution::Off,
            true,
            true,
        );
        assert_eq!(
            inserted_text("c2", &calls),
            "First. Second one? Third! Fourth"
        );
    }

    #[test]
    fn c3_standalone_i_and_its_contractions_rise_and_names_stay_byte_identical() {
        for (n, (input, expected)) in [
            (" i think so", " I think so"),
            ("i", "I"),
            ("i've", "I've"),
            ("i'll", "I'll"),
            ("i'm", "I'm"),
            ("i'd", "I'd"),
            ("iPhone", "iPhone"),
            ("HTTP/2", "HTTP/2"),
            ("github.com/foo", "github.com/foo"),
            ("http://example.com", "http://example.com"),
            ("-i", "-i"),
            ("i/o", "i/o"),
            (
                "use iPhone and github.com/foo over HTTP/2",
                "Use iPhone and github.com/foo over HTTP/2",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let tag = format!("casing-c3-{n}");
            let (calls, _lines) =
                delivered_with_casing(&tag, input, crate::rewrite::Resolution::Off, true, true);
            assert_eq!(inserted_text(&tag, &calls), expected, "{input:?}");
        }
    }

    #[test]
    fn c4_text_that_already_carries_its_casing_comes_back_byte_identical() {
        let text = "Spawn worker tasks in parallel. Check iPhone at github.com/foo \
                    over HTTP/2. Visit http://example.com. I've finished! Really?";
        let (calls, _lines) = delivered_with_casing(
            "casing-c4",
            text,
            crate::rewrite::Resolution::Off,
            true,
            true,
        );
        assert_eq!(inserted_text("c4", &calls), text);
    }

    #[test]
    fn c5_an_engines_text_is_delivered_exactly_and_the_pass_does_not_run_on_it() {
        let engine_text = "first. second one? i've checked";
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (mut runtime, _journal) = runtime_reading_back(fake.clone(), false);
        runtime.recognition = Ok(Box::new(crate::stt::tests_support::Fake(Ok(
            "spawn worker tasks in parallel".to_string(),
        ))));
        runtime.skip_if_plain = false;
        runtime.rewrite = crate::rewrite::Resolution::Engine(Box::new(
            crate::rewrite::tests_support::Fake(Ok(engine_text.to_string())),
        ));
        runtime.sentence_case = true;
        let take = take_for_recording("casing-c5");
        let (reply, _) = transcribe(&runtime, &take, "");
        assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
        assert_eq!(inserted_text("c5", &fake.calls()), engine_text);
    }

    #[test]
    fn c6_the_pass_runs_when_the_rewrite_was_skipped_as_plain_or_unavailable() {
        let (calls, _lines) = delivered_with_casing(
            "casing-c6-skip",
            "открой файл",
            crate::rewrite::Resolution::Engine(Box::new(crate::rewrite::tests_support::Fake(Ok(
                "this must never be delivered".to_string(),
            )))),
            true,
            true,
        );
        assert_eq!(inserted_text("c6-skip", &calls), "Открой файл");

        let (calls, _lines) = delivered_with_casing(
            "casing-c6-unavailable",
            " i think so",
            crate::rewrite::Resolution::Unavailable("no engine".to_string()),
            true,
            true,
        );
        assert_eq!(inserted_text("c6-unavailable", &calls), " I think so");
    }

    #[test]
    fn c7_sentence_case_off_delivers_the_raw_transcript_in_every_case() {
        for (n, input) in [
            "spawn worker tasks in parallel",
            "first. second one? third! fourth",
            " i think so",
            "i",
            "i've",
            "i'll",
            "i'm",
            "i'd",
            "iPhone",
            "HTTP/2",
            "github.com/foo",
            "http://example.com",
            "-i",
            "i/o",
        ]
        .into_iter()
        .enumerate()
        {
            let tag = format!("casing-c7-off-{n}");
            let (calls, _lines) =
                delivered_with_casing(&tag, input, crate::rewrite::Resolution::Off, true, false);
            assert_eq!(inserted_text(&tag, &calls), input);
        }

        let (calls, _lines) = delivered_with_casing(
            "casing-c7-skip",
            "открой файл",
            crate::rewrite::Resolution::Engine(Box::new(crate::rewrite::tests_support::Fake(Ok(
                "this must never be delivered".to_string(),
            )))),
            true,
            false,
        );
        assert_eq!(inserted_text("c7-skip", &calls), "открой файл");

        let (calls, _lines) = delivered_with_casing(
            "casing-c7-unavailable",
            " i think so",
            crate::rewrite::Resolution::Unavailable("no engine".to_string()),
            true,
            false,
        );
        assert_eq!(inserted_text("c7-unavailable", &calls), " i think so");

        let (calls, _lines) = delivered_with_casing(
            "casing-c7-failed",
            "spawn worker tasks in parallel",
            crate::rewrite::Resolution::Engine(Box::new(crate::rewrite::tests_support::Fake(Err(
                "the endpoint refused".to_string(),
            )))),
            false,
            false,
        );
        assert_eq!(
            inserted_text("c7-failed", &calls),
            "spawn worker tasks in parallel"
        );
    }

    #[test]
    fn c8_the_pass_adds_no_notice_and_rewrite_unavailable_still_tells_once() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (mut runtime, journal) = runtime_reading_back(fake.clone(), true);
        runtime.rewrite = crate::rewrite::Resolution::Unavailable("agent not invoked".to_string());
        runtime.recognition = Ok(Box::new(crate::stt::tests_support::Fake(Ok(
            "i think so".to_string()
        ))));
        runtime.sentence_case = true;
        let take = take_for_recording("casing-c8");
        for _ in 0..2 {
            let (reply, _) = transcribe(&runtime, &take, "");
            assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
        }

        let lines = journalled(&journal);
        let notices: Vec<&String> = lines
            .iter()
            .filter(|line| line.contains("rewrite unavailable"))
            .collect();
        assert_eq!(notices.len(), 1, "one notice per daemon: {lines:?}");
        assert_eq!(notices[0], "rewrite unavailable: agent not invoked");
        assert_eq!(
            lines.len(),
            3,
            "one notice and two delivering lines, nothing from the pass: {lines:?}"
        );

        let calls = fake.calls();
        let toasts: Vec<&crate::delivery::tests_support::Call> = calls
            .iter()
            .filter(|call| matches!(call, crate::delivery::tests_support::Call::Notify(..)))
            .collect();
        assert_eq!(toasts.len(), 1, "one toast as before: {calls:?}");
        assert_eq!(
            *toasts[0],
            crate::delivery::tests_support::Call::Notify(
                "Rewrite unavailable".into(),
                "agent not invoked".into()
            )
        );
        let delivered: Vec<&String> = calls
            .iter()
            .filter_map(|call| match call {
                crate::delivery::tests_support::Call::Insert(_, text) => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(delivered, vec!["I think so", "I think so"], "{calls:?}");
    }

    fn bias_scratch(tag: &str) -> std::path::PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!("herdr-voice-daemon-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create scratch");
        path
    }

    /// The one file in the scratch repository below. Distinctive enough that a
    /// log line carrying the bias string can be caught doing it.
    const REPOSITORY_FILE: &str = "kettlehouse.txt";

    /// A scratch git repository, so the file-names component finds something
    /// real without depending on the checkout the tests run in.
    fn git_repo(dir: &std::path::Path) {
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "test@example.invalid"],
            vec!["config", "user.name", "Test"],
            // A machine-wide `core.hooksPath` would run its hooks on this commit.
            vec!["config", "core.hooksPath", ".git/hooks"],
        ] {
            let status = std::process::Command::new("git")
                .current_dir(dir)
                .args(&args)
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?} failed");
        }
        std::fs::write(dir.join(REPOSITORY_FILE), "content").unwrap();
        for args in [vec!["add", "."], vec!["commit", "-q", "-m", "add a file"]] {
            let status = std::process::Command::new("git")
                .current_dir(dir)
                .args(&args)
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?} failed");
        }
    }

    /// A transcript root holding one turn, under the project directory `cwd`
    /// slugifies to — the derivation `bias::transcript::find` performs.
    fn transcript_fixture(root: &std::path::Path, cwd: &str, text: &str) {
        let slug: String = cwd
            .chars()
            .map(|c| {
                if c == '/' || c == '.' || c == '@' {
                    '-'
                } else {
                    c
                }
            })
            .collect();
        let project = root.join(slug);
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(
            project.join("session.jsonl"),
            format!(r#"{{"type":"user","message":{{"content":{text:?}}}}}"#),
        )
        .unwrap();
    }

    fn cwd_request(cwd: &std::path::Path) -> Request {
        pane_request("w1:p2", cwd)
    }

    fn pane_request(pane: &str, cwd: &std::path::Path) -> Request {
        request(
            "dictate",
            format!(
                r#"{{"focused_pane_id":{pane:?},"focused_pane_cwd":{:?},"focused_pane_agent":"claude"}}"#,
                cwd.to_string_lossy()
            )
            .as_bytes(),
        )
    }

    #[test]
    fn the_bias_line_carries_counts_and_never_the_conversation_it_was_built_from() {
        // AC-9's proof, as `tasks/21/DESIGN_21.md` section 11 asks for it: a
        // positive assertion that logging happened is not evidence the string
        // was left out of it.
        const SENTENCE: &str = "the kettle argues with the lighthouse about tuesday";
        let cwd = bias_scratch("bias-log-cwd");
        git_repo(&cwd);
        let root = bias_scratch("bias-log-root");
        transcript_fixture(&root, &cwd.to_string_lossy(), SENTENCE);

        let journal = std::sync::Arc::new(RecordingJournal::default());
        let mut runtime = runtime_with(crate::delivery::tests_support::FakeDeliverer::ok(), false);
        runtime.bias_source = Ok(bias::Source::Auto);
        runtime.transcript_root = Some(root);
        runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));

        let recorder = tone_recorder("bias-log");
        let request = cwd_request(&cwd);
        answer(&request, &recorder, &runtime);
        answer(&request, &recorder, &runtime);

        let lines = journal.0.lock().unwrap();
        let line = lines
            .iter()
            .find(|line| line.starts_with("bias "))
            .unwrap_or_else(|| panic!("no bias line, got {lines:?}"));
        assert!(line.contains("attempted=transcript:hit"), "got {line:?}");
        assert!(line.contains("file_chars="), "got {line:?}");
        assert!(line.contains("conversation_chars="), "got {line:?}");
        assert!(line.contains("prompt_chars=600"), "got {line:?}");
        assert!(line.contains("truncated="), "got {line:?}");
        assert!(
            !lines.iter().any(|line| line.contains(SENTENCE)),
            "the bias string must never reach the log, got {lines:?}"
        );
    }

    #[test]
    fn an_unresolved_source_logs_the_configuration_error_and_still_biases_on_file_names() {
        let cwd = bias_scratch("bias-refused-cwd");
        git_repo(&cwd);

        let journal = std::sync::Arc::new(RecordingJournal::default());
        let mut runtime = fake_runtime("x");
        runtime.bias_source = crate::bias::source::resolve("vosk");
        runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));

        let collected = take_bias(
            &runtime,
            "w1:p2",
            Some(&cwd.to_string_lossy()),
            Some("claude"),
        );
        assert!(collected.attempted.is_empty(), "got {collected:?}");
        assert_eq!(collected.conversation_chars, 0);
        assert!(collected.file_count > 0, "got {collected:?}");
        assert!(
            collected.bias.contains(REPOSITORY_FILE),
            "got {collected:?}"
        );

        let lines = journal.0.lock().unwrap();
        assert_eq!(lines.len(), 1, "got {lines:?}");
        assert!(lines[0].contains("vosk"), "got {lines:?}");
        assert!(lines[0].contains("file_count="), "got {lines:?}");
        // AC-9 on this path too: the refusal's line carries a `Collected`
        // whose `bias` holds the file names, and must still print none of it.
        assert!(
            !lines[0].contains(REPOSITORY_FILE),
            "the bias string must never reach the log, got {lines:?}"
        );
    }

    #[test]
    fn the_files_only_bias_is_capped_at_prompt_chars_too() {
        let cwd = bias_scratch("bias-refused-cap-cwd");
        git_repo(&cwd);

        let mut runtime = fake_runtime("x");
        runtime.bias_source = crate::bias::source::resolve("vosk");
        runtime.context.prompt_chars = 8;

        let collected = take_bias(
            &runtime,
            "w1:p2",
            Some(&cwd.to_string_lossy()),
            Some("claude"),
        );
        assert!(collected.file_count > 0, "got {collected:?}");
        assert_eq!(collected.bias.chars().count(), 8, "got {collected:?}");
        assert!(collected.truncated, "got {collected:?}");
    }

    #[test]
    fn the_bias_is_built_from_the_pane_the_take_was_pinned_to() {
        // The same rule `Take::target` exists for: somebody speaks looking at
        // one agent and switches while thinking. The text goes to the pane the
        // take began in, and so must the context it is recognised with.
        const SENTENCE: &str = "the kettle argues with the lighthouse about tuesday";
        let pinned = bias_scratch("bias-pinned-cwd");
        git_repo(&pinned);
        let switched = bias_scratch("bias-switched-cwd");
        let root = bias_scratch("bias-pinned-root");
        transcript_fixture(&root, &pinned.to_string_lossy(), SENTENCE);

        let journal = std::sync::Arc::new(RecordingJournal::default());
        let mut runtime = runtime_with(crate::delivery::tests_support::FakeDeliverer::ok(), false);
        runtime.bias_source = Ok(bias::Source::Auto);
        runtime.transcript_root = Some(root);
        runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));

        let recorder = tone_recorder("bias-pinned");
        // The take begins in one pane, and the focus has moved by the time the
        // second keypress arrives.
        answer(&pane_request("w1:p2", &pinned), &recorder, &runtime);
        answer(&pane_request("w9:p9", &switched), &recorder, &runtime);

        let lines = journal.0.lock().unwrap();
        let line = lines
            .iter()
            .find(|line| line.starts_with("bias "))
            .unwrap_or_else(|| panic!("no bias line, got {lines:?}"));
        assert!(
            line.contains("attempted=transcript:hit"),
            "the bias must come from the pinned working directory, got {line:?}"
        );
        assert!(
            !line.contains("file_count=0"),
            "the pinned working directory is a repository, got {line:?}"
        );
    }

    #[test]
    fn the_collected_bias_string_reaches_the_engine() {
        let cwd = bias_scratch("bias-to-engine-cwd");
        git_repo(&cwd);

        let (fake, received) =
            crate::stt::tests_support::CapturingFake::new(Ok("a transcript".to_string()));
        let mut runtime = runtime_with(crate::delivery::tests_support::FakeDeliverer::ok(), false);
        runtime.recognition = Ok(Box::new(fake));

        let recorder = tone_recorder("bias-to-engine");
        let request = pane_request("w1:p2", &cwd);
        answer(&request, &recorder, &runtime);
        answer(&request, &recorder, &runtime);

        let bias = received
            .lock()
            .unwrap()
            .clone()
            .expect("the engine was called");
        assert!(bias.contains(REPOSITORY_FILE), "got {bias:?}");
    }

    #[test]
    fn a_pane_read_that_fails_names_what_to_do_next_in_the_journal() {
        let recorder = tone_recorder("bias-pane-why");
        let journal = std::sync::Arc::new(RecordingJournal::default());
        let mut runtime = runtime_with(crate::delivery::tests_support::FakeDeliverer::ok(), false);
        runtime.bias_source = Ok(bias::Source::Pane);
        runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));
        let request = dictate_request();
        answer(&request, &recorder, &runtime);
        answer(&request, &recorder, &runtime);

        let lines = journal.0.lock().unwrap();
        let line = lines
            .iter()
            .find(|line| line.starts_with("bias "))
            .unwrap_or_else(|| panic!("no bias line, got {lines:?}"));
        assert!(line.contains("attempted=pane:miss"), "got {line:?}");
        assert!(
            line.contains("HERDR_BIN_PATH"),
            "a failed pane read must name what to do next, got {line:?}"
        );
    }

    #[test]
    fn a_miss_on_every_source_still_lets_the_take_succeed() {
        let recorder = tone_recorder("bias-miss");
        let mut runtime = runtime_with(crate::delivery::tests_support::FakeDeliverer::ok(), false);
        runtime.bias_source = Ok(bias::Source::Auto);
        // An empty root and a program that is not there: both sources miss.
        runtime.transcript_root = Some(bias_scratch("bias-miss-root"));
        let request = dictate_request();
        answer(&request, &recorder, &runtime);
        let (reply, _) = answer(&request, &recorder, &runtime);
        assert!(matches!(reply, Reply::Ok(_)), "got {reply:?}");
    }

    #[test]
    fn cancel_needs_no_pane_and_dictate_does() {
        assert!(!needs_target_pane("cancel"));
        assert!(needs_target_pane("dictate"));
        assert!(needs_target_pane("ptt"));
    }

    fn started_hold() -> (
        Runtime,
        Recorder,
        std::sync::Arc<crate::ptt::tests_support::TestClock>,
    ) {
        let (runtime, clock) = fake_runtime_with_clock("a transcript");
        let recorder = tone_recorder("cancel-hold");
        let (started, _) = answer(&request("ptt", PANE_1), &recorder, &runtime);
        assert_eq!(started, Reply::Ok("holding for w1:p1".to_string()));
        (runtime, recorder, clock)
    }

    #[test]
    fn hold_refusal_has_one_text_per_state() {
        let (runtime, _recorder, _clock) = started_hold();
        let hold = hold_of(&runtime).hold().expect("a hold").clone();
        assert_eq!(hold_refusal(&crate::ptt::HoldState::Idle), None);
        let held = "holding for w1:p1: a key is being held, and the recording ends \
                    on its own when the key comes up";
        assert_eq!(
            hold_refusal(&crate::ptt::HoldState::Opening(hold.clone())).as_deref(),
            Some(held)
        );
        assert_eq!(
            hold_refusal(&crate::ptt::HoldState::Live(hold.clone())).as_deref(),
            Some(held)
        );
        assert_eq!(
            hold_refusal(&crate::ptt::HoldState::Ending(hold)).as_deref(),
            Some(
                "holding for w1:p1: the take that key produced is being \
                 transcribed, and lands in that pane on its own"
            )
        );
    }

    #[test]
    fn idle_is_published_when_recording_for_the_same_pane() {
        let runtime = fake_runtime("x");
        publish(
            &runtime,
            Activity::Recording {
                target: "w1:p2".to_string(),
                tab: None,
                since: runtime.clock.now(),
            },
        );
        publish_idle_if_recording(&runtime, "w1:p2");
        assert_eq!(activity_of(&runtime), Activity::Idle);
    }

    #[test]
    fn a_recording_for_another_pane_is_left_alone() {
        let runtime = fake_runtime("x");
        let other = Activity::Recording {
            target: "w1:p3".to_string(),
            tab: None,
            since: runtime.clock.now(),
        };
        publish(&runtime, other.clone());
        publish_idle_if_recording(&runtime, "w1:p2");
        assert_eq!(activity_of(&runtime), other);
    }

    #[test]
    fn a_working_activity_is_left_alone() {
        let runtime = fake_runtime("x");
        let working = Activity::Working {
            target: "w1:p2".to_string(),
            tab: None,
            stage: Stage::Transcribing,
            since: 0,
        };
        publish(&runtime, working.clone());
        publish_idle_if_recording(&runtime, "w1:p2");
        assert_eq!(activity_of(&runtime), working);
    }

    #[test]
    fn an_idle_activity_stays_idle() {
        let runtime = fake_runtime("x");
        publish_idle_if_recording(&runtime, "w1:p2");
        assert_eq!(activity_of(&runtime), Activity::Idle);
    }

    const CANCELLED_P1: &str =
        "cancelled the recording for w1:p1; nothing was transcribed or delivered";
    const CANCELLED_P2: &str =
        "cancelled the recording for w1:p2; nothing was transcribed or delivered";

    #[test]
    fn cancel_discards_a_running_take_and_names_the_pane() {
        let recorder = tone_recorder("cancel-names-pane");
        let runtime = runtime_with(crate::delivery::tests_support::FakeDeliverer::ok(), false);
        answer(&dictate_request(), &recorder, &runtime);
        let (reply, control) = answer(&request("cancel", b""), &recorder, &runtime);
        assert_eq!(reply, Reply::Ok(CANCELLED_P2.to_string()));
        assert!(matches!(control, Control::Continue));
    }

    #[test]
    fn a_dictate_after_a_cancel_starts_a_new_take_and_delivers_nothing() {
        let recorder = tone_recorder("cancel-then-dictate");
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let runtime = runtime_with(fake.clone(), false);
        answer(&dictate_request(), &recorder, &runtime);
        answer(&request("cancel", b""), &recorder, &runtime);
        let (reply, _) = answer(&dictate_request(), &recorder, &runtime);
        assert_eq!(reply, Reply::Ok("recording for w1:p2".to_string()));
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    }

    #[test]
    fn cancel_with_nothing_running_replies_nothing_to_cancel() {
        let recorder = tone_recorder("cancel-idle-daemon");
        let runtime = fake_runtime("x");
        let (reply, _) = answer(&request("cancel", b""), &recorder, &runtime);
        assert_eq!(reply, Reply::Ok("nothing to cancel".to_string()));
    }

    #[test]
    fn cancel_leaves_the_indicator_idle_after_a_discard() {
        let recorder = tone_recorder("cancel-indicator");
        let runtime = runtime_with(crate::delivery::tests_support::FakeDeliverer::ok(), false);
        answer(&dictate_request(), &recorder, &runtime);
        assert!(matches!(activity_of(&runtime), Activity::Recording { .. }));
        answer(&request("cancel", b""), &recorder, &runtime);
        assert_eq!(activity_of(&runtime), Activity::Idle);
    }

    #[test]
    fn cancel_with_nothing_running_does_not_overwrite_working() {
        let recorder = tone_recorder("cancel-working");
        let runtime = fake_runtime("x");
        let working = Activity::Working {
            target: "w1:p9".to_string(),
            tab: None,
            stage: Stage::Transcribing,
            since: 0,
        };
        publish(&runtime, working.clone());
        answer(&request("cancel", b""), &recorder, &runtime);
        assert_eq!(activity_of(&runtime), working);
    }

    #[test]
    fn cancel_leaves_no_wav_behind() {
        let recorder = tone_recorder("cancel-no-wav");
        let runtime = runtime_with(crate::delivery::tests_support::FakeDeliverer::ok(), false);
        answer(&dictate_request(), &recorder, &runtime);
        answer(&request("cancel", b""), &recorder, &runtime);
        assert!(wavs_in(&takes_dir("cancel-no-wav")).is_empty());
    }

    #[test]
    fn cancel_during_a_hold_is_refused_and_leaves_the_take_running() {
        let (runtime, recorder, _clock) = started_hold();
        let (reply, _) = answer(&request("cancel", b""), &recorder, &runtime);
        assert_eq!(
            reply,
            Reply::Error(
                "holding for w1:p1: a key is being held, and the recording ends \
                 on its own when the key comes up"
                    .to_string()
            )
        );
        assert!(matches!(
            &*hold_of(&runtime),
            crate::ptt::HoldState::Live(_)
        ));
        assert!(
            matches!(activity_of(&runtime), Activity::Recording { ref target, .. } if target == "w1:p1"),
            "a refused cancel must leave the indicator alone, got {:?}",
            activity_of(&runtime)
        );
        let take = recorder.stop().expect("the hold's take is still running");
        std::fs::remove_file(&take.path).ok();
    }

    #[test]
    fn cancel_while_a_hold_is_opening_is_refused_and_does_not_reach_the_recorder() {
        let (runtime, recorder, _clock) = started_hold();
        {
            let mut state = hold_of(&runtime);
            let hold = state.hold().expect("a hold").clone();
            *state = crate::ptt::HoldState::Opening(hold);
        }
        let (reply, _) = answer(&request("cancel", b""), &recorder, &runtime);
        assert!(
            matches!(&reply, Reply::Error(why) if why.starts_with("holding for w1:p1: a key is being held")),
            "got {reply:?}"
        );
        let take = recorder.stop().expect("the take is still running");
        std::fs::remove_file(&take.path).ok();
    }

    #[test]
    fn cancel_while_a_hold_is_being_transcribed_is_refused_with_that_reason() {
        let (runtime, recorder, _clock) = started_hold();
        {
            let mut state = hold_of(&runtime);
            let hold = state.hold().expect("a hold").clone();
            *state = crate::ptt::HoldState::Ending(hold);
        }
        let (reply, _) = answer(&request("cancel", b""), &recorder, &runtime);
        assert_eq!(
            reply,
            Reply::Error(
                "holding for w1:p1: the take that key produced is being \
                 transcribed, and lands in that pane on its own"
                    .to_string()
            )
        );
        let take = recorder.stop().expect("the take is still running");
        std::fs::remove_file(&take.path).ok();
    }

    /// A source whose `stop` reports that it has been reached and then waits to
    /// be released, so a test can look at the world while `cancel` is inside the
    /// recorder.
    struct StopsWhenReleased {
        entered: std::sync::mpsc::Sender<()>,
        release: std::sync::mpsc::Receiver<()>,
    }

    impl crate::capture::Source for StopsWhenReleased {
        fn start(
            &mut self,
            _device: Option<&str>,
            sink: crate::capture::Sink,
        ) -> Result<crate::capture::Format, String> {
            sink.push(crate::capture::Event::Samples(vec![0.0; 4_800]));
            Ok(crate::capture::Format {
                rate: 48_000,
                channels: 1,
            })
        }

        fn stop(&mut self) {
            let _ = self.entered.send(());
            let _ = self.release.recv();
        }
    }

    #[test]
    fn cancel_keeps_the_hold_guard_while_the_recorder_discards() {
        let (entered, reached) = std::sync::mpsc::channel();
        let (let_go, release) = std::sync::mpsc::channel();
        let recorder = Recorder::spawn(
            move || Box::new(StopsWhenReleased { entered, release }),
            crate::config::Audio::default(),
            takes_dir("cancel-guard-held"),
        );
        let runtime = runtime_with(crate::delivery::tests_support::FakeDeliverer::ok(), false);
        answer(&dictate_request(), &recorder, &runtime);
        std::thread::scope(|scope| {
            let cancelling = scope.spawn(|| answer(&request("cancel", b""), &recorder, &runtime).0);
            let reached = reached.recv_timeout(std::time::Duration::from_secs(5));
            // Looked at while the recorder is inside `stop`, and recorded before
            // anything is asserted: a failed assertion that left the recorder
            // waiting would leave the scope waiting for it, and the suite hung.
            let guard_held = matches!(
                runtime.hold.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            );
            let_go.send(()).ok();
            let reply = cancelling.join().expect("cancel finished");
            assert!(
                reached.is_ok(),
                "the recorder never reached the source's stop"
            );
            assert!(
                guard_held,
                "the hold guard must be held while the recorder discards the take"
            );
            assert_eq!(reply, Reply::Ok(CANCELLED_P2.to_string()));
        });
    }

    #[test]
    fn a_discard_leaves_a_working_indicator_for_another_pane_alone() {
        let recorder = tone_recorder("cancel-discard-working");
        let runtime = runtime_with(crate::delivery::tests_support::FakeDeliverer::ok(), false);
        answer(&dictate_request(), &recorder, &runtime);
        let working = Activity::Working {
            target: "w1:p9".to_string(),
            tab: None,
            stage: Stage::Transcribing,
            since: 0,
        };
        publish(&runtime, working.clone());
        let (reply, _) = answer(&request("cancel", b""), &recorder, &runtime);
        assert_eq!(reply, Reply::Ok(CANCELLED_P2.to_string()));
        assert_eq!(activity_of(&runtime), working);
    }

    #[test]
    fn cancel_waits_for_the_hold_guard() {
        let recorder = tone_recorder("cancel-waits");
        let runtime = runtime_with(crate::delivery::tests_support::FakeDeliverer::ok(), false);
        answer(&dictate_request(), &recorder, &runtime);
        let guard = hold_of(&runtime);
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let (reply, _) = answer(&request("cancel", b""), &recorder, &runtime);
                sender.send(reply).unwrap();
            });
            assert!(
                receiver
                    .recv_timeout(std::time::Duration::from_millis(150))
                    .is_err(),
                "cancel answered while the hold guard was held"
            );
            drop(guard);
            assert_eq!(
                receiver
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .expect("cancel answers once the guard is released"),
                Reply::Ok(CANCELLED_P2.to_string())
            );
        });
    }

    #[test]
    fn ping_answers_pong_and_changes_nothing() {
        let runtime = fake_runtime("x");
        let (reply, control) = answer(&request("ping", b""), &silent_recorder(), &runtime);
        assert_eq!(reply, Reply::Ok("pong".to_string()));
        assert!(matches!(control, Control::Continue));
        assert!(matches!(&*hold_of(&runtime), crate::ptt::HoldState::Idle));
        assert!(!needs_target_pane("ping"));
    }

    #[test]
    fn ping_is_answered_while_a_hold_is_open_and_leaves_it_alone() {
        let (runtime, _clock) = fake_runtime_with_clock("a transcript");
        let recorder = tone_recorder("ping-hold");
        let (started, _) = answer(&request("ptt", PANE_1), &recorder, &runtime);
        assert_eq!(started, Reply::Ok("holding for w1:p1".to_string()));
        let (reply, control) = answer(&request("ping", b""), &recorder, &runtime);
        assert_eq!(reply, Reply::Ok("pong".to_string()));
        assert!(matches!(control, Control::Continue));
        let held = runtime.hold.lock().unwrap();
        let hold = held.hold().expect("the hold must still be open");
        assert_eq!(hold.target, "w1:p1");
        assert_eq!(hold.pokes, 1, "a ping is not a repeat");
    }

    #[test]
    fn cancel_works_with_no_context_at_all() {
        let (reply, control) = answer(
            &request("cancel", b""),
            &silent_recorder(),
            &fake_runtime("x"),
        );
        assert!(matches!(reply, Reply::Ok(_)), "got {reply:?}");
        assert!(matches!(control, Control::Continue));
    }

    #[test]
    fn cancel_works_with_a_malformed_context() {
        let (reply, _) = answer(
            &request("cancel", b"{not json"),
            &silent_recorder(),
            &fake_runtime("x"),
        );
        assert!(matches!(reply, Reply::Ok(_)), "got {reply:?}");
    }

    #[test]
    fn a_command_that_needs_a_pane_says_what_was_missing() {
        let (reply, _) = answer(
            &request("dictate", b""),
            &silent_recorder(),
            &fake_runtime("x"),
        );
        match reply {
            Reply::Error(text) => assert!(
                text.contains("HERDR_PLUGIN_CONTEXT_JSON"),
                "the message must name what was missing, got {text:?}"
            ),
            other => panic!("expected an error, got {other:?}"),
        }
    }

    #[test]
    fn dictate_with_a_pane_starts_a_take_and_names_the_pane() {
        let recorder = silent_recorder();
        let (reply, _) = answer(
            &request("dictate", br#"{"focused_pane_id":"w1:p2"}"#),
            &recorder,
            &fake_runtime("hello"),
        );
        match reply {
            Reply::Ok(text) => assert!(text.contains("w1:p2"), "got {text:?}"),
            other => panic!("expected the take to begin, got {other:?}"),
        }
    }

    #[test]
    fn the_second_dictate_finishes_the_take_rather_than_starting_another() {
        let recorder = silent_recorder();
        let request = request("dictate", br#"{"focused_pane_id":"w1:p2"}"#);
        answer(&request, &recorder, &fake_runtime("hello"));
        let (reply, _) = answer(&request, &recorder, &fake_runtime("hello"));
        // The take is silence, so it is refused — which is itself proof that the
        // second keypress finished it instead of starting a second one.
        match reply {
            Reply::Error(text) => assert!(
                text.contains("below") && text.contains("dB"),
                "got {text:?}"
            ),
            other => panic!("expected the silent take to be refused, got {other:?}"),
        }
    }

    #[test]
    fn an_unknown_command_is_refused_by_name() {
        let (reply, _) = answer(
            &request("transcribe", b""),
            &silent_recorder(),
            &fake_runtime("x"),
        );
        match reply {
            Reply::Error(text) => assert!(text.contains("transcribe"), "got {text:?}"),
            other => panic!("expected an error, got {other:?}"),
        }
    }

    #[test]
    fn the_stop_request_ends_the_loop() {
        let (reply, control) = answer(
            &request("stop", b""),
            &silent_recorder(),
            &fake_runtime("x"),
        );
        assert!(matches!(reply, Reply::Ok(_)), "got {reply:?}");
        assert!(matches!(control, Control::Stop));
    }

    #[test]
    fn a_body_that_will_not_parse_is_recorded_even_for_cancel() {
        let absent = context_note(&request("cancel", b"")).expect("a note");
        assert!(
            absent.contains("HERDR_PLUGIN_CONTEXT_JSON"),
            "got {absent:?}"
        );

        let malformed = context_note(&request("cancel", b"{not json")).expect("a note");
        assert!(malformed.contains("unreadable"), "got {malformed:?}");

        assert_eq!(
            context_note(&request("cancel", br#"{"tab_id":"t1"}"#)),
            None
        );
    }

    #[test]
    fn the_recorded_line_names_the_command_and_the_entrypoint() {
        let line = request_line(&request("cancel", b"{}"));
        assert!(line.contains("cancel"), "got {line:?}");
        assert!(line.contains("entrypoint=cancel"), "got {line:?}");

        let anonymous = Request {
            command: "cancel".into(),
            entrypoint: None,
            context: vec![],
        };
        assert!(request_line(&anonymous).contains("entrypoint=-"));
    }

    #[test]
    fn the_delivering_line_carries_the_text() {
        assert!(delivering_line("fix the worklog entry").contains("fix the worklog entry"));
    }

    #[test]
    fn the_delivery_failed_line_names_the_pane_and_the_reason() {
        let line = delivery_failed_line("w99:p99", "pane_not_found");
        assert!(line.contains("w99:p99"));
        assert!(line.contains("pane_not_found"));
    }

    #[test]
    fn the_toast_failed_line_names_the_reason() {
        let line = toast_failed_line("herdr not found");
        assert!(line.contains("herdr not found"), "got {line:?}");
    }

    #[test]
    fn a_liveness_probe_is_not_reported_as_a_failure() {
        // Connect, close, and let the daemon handle it. The assertion is that
        // serve_one treats it as nothing to do rather than as a broken peer.
        let address = crate::transport::tests_support::probe_address("probe");
        let listener = crate::transport::listen(&address).expect("listen");
        let (accepted, has_accepted) = std::sync::mpsc::channel();
        let served = {
            let address = address.clone();
            std::thread::spawn(move || {
                let connection = listener.accept().expect("accept");
                accepted.send(()).expect("announce the accept");
                let stop = AtomicBool::new(false);
                // The error type is not Send, so the verdict crosses the join, not it.
                super::serve_one(
                    connection,
                    &stop,
                    &address,
                    &silent_recorder(),
                    &fake_runtime("x"),
                )
                .map_err(|e| e.to_string())
            })
        };

        // The probe holds the connection open until the daemon has accepted it, and
        // only then goes away. Dropping it earlier is a Unix-shaped test: a socket
        // queues a connection whose client has already left, and a Windows named
        // pipe does not, so `accept` would wait for a client that never comes.
        let probe = crate::transport::connect(&address).expect("connect");
        has_accepted
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the daemon must accept the probe");
        drop(probe);
        assert_eq!(
            served.join().expect("the handler must finish"),
            Ok(()),
            "a probe must not be an error"
        );
    }

    /// Serves one `command` request on a real socket with a recording journal,
    /// and returns the reply and every line the request path journalled.
    fn serve_once_journalled(tag: &str, command: &str) -> (Request, Reply, Vec<String>) {
        let address = crate::transport::tests_support::probe_address(tag);
        let listener = crate::transport::listen(&address).expect("listen");
        let journal = std::sync::Arc::new(RecordingJournal::default());
        let served = {
            let address = address.clone();
            let journal = std::sync::Arc::clone(&journal);
            std::thread::spawn(move || {
                let connection = listener.accept().expect("accept");
                let stop = AtomicBool::new(false);
                let mut runtime = fake_runtime("x");
                runtime.journal = Box::new(TestJournal(journal));
                super::serve_one(connection, &stop, &address, &silent_recorder(), &runtime)
                    .map_err(|e| e.to_string())
            })
        };
        let mut client =
            std::io::BufReader::new(crate::transport::connect(&address).expect("connect"));
        let sent = Request {
            command: command.into(),
            entrypoint: Some(command.into()),
            context: vec![],
        };
        sent.write_to(client.get_mut()).expect("write");
        let reply = Reply::read_from(&mut client).expect("reply");
        assert_eq!(served.join().expect("the handler must finish"), Ok(()));
        let lines = journal.0.lock().unwrap().clone();
        (sent, reply, lines)
    }

    /// Every line the request path writes goes to the runtime's journal, so a
    /// dead standard error cannot reach the reply (issue #93). Before the change
    /// the request line went to the process's standard error and this is empty.
    #[test]
    fn a_served_request_is_journalled_and_answered() {
        let (sent, reply, lines) = serve_once_journalled("journalled", "cancel");
        assert_eq!(reply, Reply::Ok("nothing to cancel".to_string()));
        assert!(
            lines.contains(&request_line(&sent)),
            "the request line must reach the journal, got {lines:?}"
        );
        // Only a `ping` is exempt from the note about a missing context.
        let note = context_note(&sent).expect("a cancel with no context has a note");
        assert!(lines.contains(&note), "the note is missing from {lines:?}");
    }

    /// `doctor` sends a `ping` with no context every time it runs. The note about
    /// a missing context is for a request that needed one, and a probe must not
    /// fill the log with lines that read as a fault.
    #[test]
    fn a_ping_journals_its_request_and_no_note_about_a_missing_context() {
        let (sent, reply, lines) = serve_once_journalled("journalled-ping", "ping");
        assert_eq!(reply, Reply::Ok("pong".to_string()));
        assert_eq!(lines, vec![request_line(&sent)], "got {lines:?}");
    }

    /// The note about a missing context is written for a request that needed one.
    #[test]
    fn a_request_that_needs_a_context_and_has_none_journals_the_note() {
        let (sent, _reply, lines) = serve_once_journalled("journalled-note", "ptt");
        let note = context_note(&sent).expect("a ptt with no context has a note");
        assert_eq!(lines, vec![request_line(&sent), note], "got {lines:?}");
    }

    /// A frame the daemon cannot read is a failed connection and says so, and the
    /// daemon goes on serving.
    #[test]
    fn a_frame_that_cannot_be_read_is_journalled_as_a_failed_connection() {
        use std::io::Write;
        let address = crate::transport::tests_support::probe_address("bad-frame");
        let listener = crate::transport::listen(&address).expect("listen");
        let journal = std::sync::Arc::new(RecordingJournal::default());
        let mut runtime = fake_runtime("x");
        runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));
        let served = {
            let address = address.clone();
            std::thread::spawn(move || {
                super::serve(
                    listener,
                    address,
                    Arc::new(silent_recorder()),
                    Arc::new(runtime),
                )
            })
        };
        let mut garbage = crate::transport::connect(&address).expect("connect");
        garbage.write_all(b"not a frame\n").expect("write");
        drop(garbage);
        let deadline = std::time::Instant::now() + WITHIN;
        while !journal
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|line| line.starts_with("connection failed"))
        {
            assert!(
                std::time::Instant::now() < deadline,
                "no connection failure was journalled, got {:?}",
                journal.0.lock().unwrap()
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let mut client =
            std::io::BufReader::new(crate::transport::connect(&address).expect("connect"));
        Request {
            command: "stop".into(),
            entrypoint: None,
            context: vec![],
        }
        .write_to(client.get_mut())
        .expect("write");
        assert!(matches!(
            Reply::read_from(&mut client).expect("reply"),
            Reply::Ok(_)
        ));
        served.join().expect("the loop must end");
    }

    /// The last thing that goes wrong in a dead pipe is the next `eprintln!`
    /// somebody adds. The production half of each file, up to its first
    /// `#[cfg(test)]`, must not contain one.
    #[test]
    fn no_print_macro_remains_on_a_serving_path() {
        for (name, source) in [
            ("src/daemon.rs", include_str!("daemon.rs")),
            (
                "src/capture/cpal_source.rs",
                include_str!("capture/cpal_source.rs"),
            ),
        ] {
            let production = source.split("#[cfg(test)]").next().unwrap();
            for mark in ["eprintln!", "println!", "eprint!", "print!("] {
                assert!(
                    !production.contains(mark),
                    "{name} writes with {mark} outside its tests; use crate::stderr::line"
                );
            }
        }
    }

    #[test]
    fn a_second_start_finds_the_first_and_a_stop_ends_it() {
        let address = crate::transport::tests_support::probe_address("daemon-start");
        let listener = crate::transport::listen(&address).expect("listen");
        let (ended, has_ended) = std::sync::mpsc::channel();
        let served = {
            let address = address.clone();
            std::thread::spawn(move || {
                super::serve(
                    listener,
                    address,
                    Arc::new(silent_recorder()),
                    Arc::new(fake_runtime("x")),
                );
                let _ = ended.send(());
            })
        };

        // A live daemon accepts a connection, which is what start() checks for.
        assert!(crate::transport::connect(&address).is_ok());

        // Stop it through the wire request, which is the only sender of `stop`.
        let mut client =
            std::io::BufReader::new(crate::transport::connect(&address).expect("connect"));
        Request {
            command: "stop".into(),
            entrypoint: None,
            context: vec![],
        }
        .write_to(client.get_mut())
        .expect("write");
        let reply = Reply::read_from(&mut client).expect("reply");
        assert!(matches!(reply, Reply::Ok(_)), "got {reply:?}");

        // A bounded wait, so a loop that will not stop fails this test in seconds
        // instead of sitting until the CI job's cap kills the whole run.
        has_ended
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the accept loop must end after a stop request");
        served.join().expect("the loop must end");
    }

    const PANE_1: &[u8] = br#"{"focused_pane_id":"w1:p1"}"#;

    /// How long a test waits for something the watcher thread produces before
    /// failing. Generous, because it is a bound on a broken run rather than a
    /// duration any healthy run pays: every wait returns as soon as the thing
    /// it waits for appears.
    const WITHIN: std::time::Duration = std::time::Duration::from_secs(5);

    #[test]
    fn a_first_ptt_begins_a_hold_and_names_the_pane() {
        let (runtime, _clock) = fake_runtime_with_clock("a transcript");
        let recorder = tone_recorder("ptt-first");
        let (reply, _) = answer(&request("ptt", PANE_1), &recorder, &runtime);
        assert_eq!(reply, Reply::Ok("holding for w1:p1".to_string()));
        let held = runtime.hold.lock().unwrap();
        let hold = held.hold().expect("a hold");
        assert_eq!(hold.target, "w1:p1");
        assert_eq!(hold.pokes, 1);
    }

    #[test]
    fn a_repeat_refreshes_the_stamp_and_does_not_start_a_second_take() {
        let (runtime, clock) = fake_runtime_with_clock("a transcript");
        let recorder = tone_recorder("ptt-repeat");
        answer(&request("ptt", PANE_1), &recorder, &runtime);
        let first = runtime.hold.lock().unwrap().hold().unwrap().last_poke;
        clock.advance(90);
        answer(&request("ptt", PANE_1), &recorder, &runtime);
        let held = runtime.hold.lock().unwrap();
        let hold = held.hold().expect("still one hold");
        assert!(hold.last_poke > first, "the repeat must move the stamp");
        assert_eq!(hold.pokes, 2);
        assert_eq!(hold.target, "w1:p1");
    }

    #[test]
    fn a_repeat_from_another_pane_does_not_move_the_target() {
        let (runtime, clock) = fake_runtime_with_clock("a transcript");
        let recorder = tone_recorder("ptt-other-pane");
        answer(&request("ptt", PANE_1), &recorder, &runtime);
        clock.advance(90);
        let (reply, _) = answer(
            &request("ptt", br#"{"focused_pane_id":"w1:p9"}"#),
            &recorder,
            &runtime,
        );
        assert_eq!(reply, Reply::Ok("holding for w1:p1".to_string()));
        assert_eq!(runtime.hold.lock().unwrap().hold().unwrap().target, "w1:p1");
    }

    #[test]
    fn an_unreadable_repeat_refreshes_the_hold_and_is_still_refused() {
        let (runtime, clock) = fake_runtime_with_clock("a transcript");
        let recorder = tone_recorder("ptt-unreadable");
        answer(&request("ptt", PANE_1), &recorder, &runtime);
        let first = runtime.hold.lock().unwrap().hold().unwrap().last_poke;
        clock.advance(90);
        // Not JSON at all: `context::parse` refuses it.
        let (reply, _) = answer(&request("ptt", b"not json"), &recorder, &runtime);
        assert!(
            matches!(reply, Reply::Error(_)),
            "the keypress itself failed"
        );
        let held = runtime.hold.lock().unwrap();
        let hold = held.hold().expect("the hold survives an unreadable repeat");
        assert!(
            hold.last_poke > first,
            "a signal the daemon could not read is not evidence the key came up"
        );
    }

    #[test]
    fn an_unreadable_request_with_no_hold_open_is_refused_as_before() {
        let (runtime, _clock) = fake_runtime_with_clock("a transcript");
        let recorder = tone_recorder("ptt-unreadable-idle");
        let (reply, _) = answer(&request("ptt", b"not json"), &recorder, &runtime);
        assert!(matches!(reply, Reply::Error(_)));
        assert!(
            runtime.hold.lock().unwrap().is_idle(),
            "nothing to pin a hold to"
        );
    }

    #[test]
    fn an_unreadable_repeat_is_recorded_against_the_hold_it_did_not_end() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (mut runtime, clock) = runtime_with_clock(fake, false);
        let journal = std::sync::Arc::new(RecordingJournal::default());
        runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));
        let recorder = tone_recorder("ptt-unreadable-line");
        answer(&request("ptt", PANE_1), &recorder, &runtime);
        clock.advance(90);
        answer(&request("ptt", b"not json"), &recorder, &runtime);
        let lines = journal.0.lock().unwrap();
        assert!(
            lines.iter().any(|line| line.contains("the hold continues")),
            "the refusal is recorded against the hold it did not end: got {lines:?}"
        );
    }

    #[test]
    fn an_unreadable_request_with_no_hold_writes_no_ptt_line() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (mut runtime, _clock) = runtime_with_clock(fake, false);
        let journal = std::sync::Arc::new(RecordingJournal::default());
        runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));
        let recorder = tone_recorder("ptt-unreadable-line-idle");
        answer(&request("ptt", b"not json"), &recorder, &runtime);
        let lines = journal.0.lock().unwrap();
        assert!(
            lines.is_empty(),
            "with no hold there is nothing a refusal failed to end: got {lines:?}"
        );
    }

    /// Poll the fake's log until it has a call or the bound expires. Waits on
    /// the condition rather than on a duration, so it neither slows the suite
    /// nor goes flaky on a loaded machine.
    fn wait_for_calls(
        fake: &crate::delivery::tests_support::FakeDeliverer,
        within: std::time::Duration,
    ) -> Vec<crate::delivery::tests_support::Call> {
        let deadline = std::time::Instant::now() + within;
        loop {
            let calls = fake.calls();
            if !calls.is_empty() || std::time::Instant::now() >= deadline {
                return calls;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// Poll the journal until a line contains `needle`, or the bound expires,
    /// and hand back everything written by then.
    ///
    /// A test waits for the thing it asserts on. Waiting for the hold to clear
    /// instead used to pass by luck: the hold was cleared before the journal
    /// line, the toast and the delivery that four tests then read, so the
    /// assertions raced the watcher and the suite went red about one run in
    /// twelve. The state machine has since made "the hold is clear" a point
    /// after all of them — but a test that waits on the observable stays honest
    /// if the code moves again, and a test that waits on a proxy does not.
    fn wait_for_journal(
        journal: &RecordingJournal,
        needle: &str,
        within: std::time::Duration,
    ) -> Vec<String> {
        let deadline = std::time::Instant::now() + within;
        loop {
            let lines = journal.0.lock().unwrap().clone();
            if lines.iter().any(|line| line.contains(needle)) {
                return lines;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no line containing {needle:?} within {within:?}: got {lines:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn the_deadline_ends_the_hold_and_the_take_is_delivered() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (runtime, clock) = runtime_with_clock(fake.clone(), false);
        let runtime = std::sync::Arc::new(runtime);
        let recorder = std::sync::Arc::new(tone_recorder("ptt-deadline"));
        let stop = std::sync::Arc::new(AtomicBool::new(false));

        let watcher = {
            let recorder = std::sync::Arc::clone(&recorder);
            let runtime = std::sync::Arc::clone(&runtime);
            let stop = std::sync::Arc::clone(&stop);
            thread::spawn(move || watch(recorder, runtime, stop))
        };

        answer(&request("ptt", PANE_1), &recorder, &runtime);
        // A hold of 400 ms, over the 300 ms minimum: advance, then let a repeat
        // stamp the new time the way a real one would.
        clock.advance(400);
        answer(&request("ptt", PANE_1), &recorder, &runtime);
        // The gap passes with no further repeat.
        clock.advance(1_000);

        let calls = wait_for_calls(&fake, std::time::Duration::from_secs(5));
        assert!(
            matches!(
                calls.first(),
                Some(crate::delivery::tests_support::Call::Insert(pane, _)) if pane == "w1:p1"
            ),
            "the take is inserted into the pinned pane: got {calls:?}"
        );
        wait_for_idle(&runtime);
        assert!(
            runtime.hold.lock().unwrap().is_idle(),
            "the hold is cleared"
        );

        stop.store(true, Ordering::SeqCst);
        runtime.clock.wake();
        clock.advance(1);
        watcher.join().unwrap();
    }

    #[test]
    fn a_tap_is_discarded_and_says_so() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (mut runtime, clock) = runtime_with_clock(fake.clone(), false);
        let journal = std::sync::Arc::new(RecordingJournal::default());
        runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));
        let runtime = std::sync::Arc::new(runtime);
        let takes = takes_dir("ptt-tap");
        let _ = std::fs::remove_dir_all(&takes);
        let recorder = std::sync::Arc::new(tone_recorder("ptt-tap"));
        let stop = std::sync::Arc::new(AtomicBool::new(false));

        let watcher = {
            let recorder = std::sync::Arc::clone(&recorder);
            let runtime = std::sync::Arc::clone(&runtime);
            let stop = std::sync::Arc::clone(&stop);
            thread::spawn(move || watch(recorder, runtime, stop))
        };

        // One repeat and nothing more: held for 0 ms, far under the minimum.
        answer(&request("ptt", PANE_1), &recorder, &runtime);
        clock.advance(1_000);

        // The line this test is about, not the hold: the hold is not what is
        // asserted, and waiting on it is what made this test flake.
        wait_for_journal(&journal, "too short", WITHIN);
        wait_for_idle(&runtime);

        assert!(
            fake.calls().is_empty(),
            "a tap delivers nothing: got {:?}",
            fake.calls()
        );
        // The recording itself, not only the line about it. A tap that left its
        // wav behind would leave one for every accidental tap, forever — and
        // the journal line saying it was discarded would be false.
        assert_eq!(
            wavs_in(&takes),
            Vec::<std::path::PathBuf>::new(),
            "a tap's recording is removed, not merely reported as discarded"
        );

        stop.store(true, Ordering::SeqCst);
        runtime.clock.wake();
        clock.advance(1);
        watcher.join().unwrap();
    }

    #[test]
    fn a_device_lost_during_a_hold_gives_a_release_line_and_a_failure_line() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (mut runtime, clock) = runtime_with_clock(fake.clone(), false);
        let journal = std::sync::Arc::new(RecordingJournal::default());
        runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));
        let runtime = std::sync::Arc::new(runtime);
        let recorder = std::sync::Arc::new(losing_recorder("ptt-device-lost"));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let watcher = {
            let recorder = std::sync::Arc::clone(&recorder);
            let runtime = std::sync::Arc::clone(&runtime);
            let stop = std::sync::Arc::clone(&stop);
            thread::spawn(move || watch(recorder, runtime, stop))
        };

        answer(&request("ptt", PANE_1), &recorder, &runtime);
        clock.advance(400);
        answer(&request("ptt", PANE_1), &recorder, &runtime);
        clock.advance(1_000);

        // Both lines this test reads, waited for by name.
        wait_for_journal(&journal, "released", WITHIN);
        let lines = wait_for_journal(&journal, "the device went away", WITHIN);
        wait_for_idle(&runtime);

        assert!(
            fake.calls().is_empty(),
            "a take whose device went away delivers nothing: {:?}",
            fake.calls()
        );
        let released = lines
            .iter()
            .find(|line| line.contains("released"))
            .unwrap_or_else(|| panic!("the hold was released, and says so: {lines:?}"));
        assert!(
            !released.contains("device"),
            "the release line says why the hold ended, not why the take failed: {released}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("the device went away")),
            "and the failure is its own line: {lines:?}"
        );

        stop.store(true, Ordering::SeqCst);
        runtime.clock.wake();
        clock.advance(1);
        watcher.join().unwrap();
    }

    #[test]
    fn a_delivery_failure_during_a_hold_is_reported_once_and_not_twice() {
        let fake = crate::delivery::tests_support::FakeDeliverer::failing(
            crate::delivery::DeliveryError::Rejected("pane_not_found".into()),
        );
        let (mut runtime, clock) = runtime_with_clock(fake.clone(), false);
        runtime.delivery_settings.toasts = true;
        let journal = std::sync::Arc::new(RecordingJournal::default());
        runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));
        let runtime = std::sync::Arc::new(runtime);
        let recorder = std::sync::Arc::new(tone_recorder("ptt-delivery-failure"));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let watcher = {
            let recorder = std::sync::Arc::clone(&recorder);
            let runtime = std::sync::Arc::clone(&runtime);
            let stop = std::sync::Arc::clone(&stop);
            thread::spawn(move || watch(recorder, runtime, stop))
        };

        answer(&request("ptt", PANE_1), &recorder, &runtime);
        clock.advance(400);
        answer(&request("ptt", PANE_1), &recorder, &runtime);
        clock.advance(1_000);

        // The failure this test counts, then the watcher being done with the
        // take — so "once" is counted after everything that could report a
        // second time has run, rather than at the first sighting of the first.
        wait_for_journal(&journal, "pane_not_found", WITHIN);
        wait_for_idle(&runtime);

        let notifies = fake
            .calls()
            .into_iter()
            .filter(|call| matches!(call, crate::delivery::tests_support::Call::Notify(_, _)))
            .count();
        assert_eq!(notifies, 1, "one failure, one toast: {:?}", fake.calls());
        let lines = journal.0.lock().unwrap().clone();
        let failures = lines
            .iter()
            .filter(|line| line.contains("pane_not_found"))
            .count();
        assert_eq!(failures, 1, "one failure, one journal line: {lines:?}");

        stop.store(true, Ordering::SeqCst);
        runtime.clock.wake();
        clock.advance(1);
        watcher.join().unwrap();
    }

    #[test]
    fn stopping_the_daemon_with_a_hold_open_keeps_the_take_and_names_it() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (mut runtime, clock) = runtime_with_clock(fake.clone(), false);
        let journal = std::sync::Arc::new(RecordingJournal::default());
        runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));
        let runtime = std::sync::Arc::new(runtime);
        let recorder = std::sync::Arc::new(tone_recorder("ptt-shutdown"));
        let stop = std::sync::Arc::new(AtomicBool::new(false));

        let watcher = {
            let recorder = std::sync::Arc::clone(&recorder);
            let runtime = std::sync::Arc::clone(&runtime);
            let stop = std::sync::Arc::clone(&stop);
            thread::spawn(move || watch(recorder, runtime, stop))
        };

        // A key is down, well inside the gap, when the daemon is told to stop.
        answer(&request("ptt", PANE_1), &recorder, &runtime);
        clock.advance(400);
        answer(&request("ptt", PANE_1), &recorder, &runtime);
        stop.store(true, Ordering::SeqCst);
        runtime.clock.wake();
        clock.advance(1);
        watcher.join().unwrap();

        assert!(
            fake.calls().is_empty(),
            "a daemon going away delivers nothing: got {:?}",
            fake.calls()
        );
        assert!(
            runtime.hold.lock().unwrap().is_idle(),
            "the hold is cleared rather than left for nobody"
        );
        let lines = journal.0.lock().unwrap();
        let kept = lines
            .iter()
            .find(|line| line.contains(".wav"))
            .unwrap_or_else(|| panic!("the kept take is named: got {lines:?}"));
        assert!(
            !kept.contains("released"),
            "stopping is not a release: nothing here says the key came up: {kept}"
        );
        // The path the line names, on disk. A line pointing at a file that is
        // not there is worse than no line: it sends somebody looking for a
        // recording that was never kept.
        let path = kept
            .split_once("kept at ")
            .map(|(_, path)| path.trim())
            .unwrap_or_else(|| panic!("the line names where the take is: {kept}"));
        assert!(
            std::path::Path::new(path).exists(),
            "the take named by the journal line is on disk: {path}"
        );
    }

    #[test]
    fn a_dictate_during_a_hold_is_refused_and_says_what_is_running() {
        let runtime = fake_runtime("a transcript");
        let recorder = tone_recorder("collide-dictate");
        answer(&request("ptt", PANE_1), &recorder, &runtime);
        let (reply, _) = answer(&request("dictate", PANE_1), &recorder, &runtime);
        match reply {
            Reply::Error(why) => {
                assert!(why.contains("holding"), "names what is running: {why}");
                assert!(why.contains("w1:p1"), "names the pane: {why}");
            }
            other => panic!("a hold must not be ended by dictate: {other:?}"),
        }
        assert!(
            runtime.hold.lock().unwrap().hold().is_some(),
            "the hold survives"
        );
    }

    #[test]
    fn a_ptt_while_a_toggle_take_runs_is_refused_and_says_how_it_ends() {
        let runtime = fake_runtime("a transcript");
        let recorder = tone_recorder("collide-ptt");
        answer(&request("dictate", PANE_1), &recorder, &runtime);
        let (reply, _) = answer(&request("ptt", PANE_1), &recorder, &runtime);
        match reply {
            Reply::Error(why) => {
                assert!(why.contains("dictate"), "names how it ends: {why}");
                assert!(
                    why.contains("before holding the key"),
                    "hold mode keeps its wording: {why}"
                );
            }
            other => panic!("a toggle take must not be taken over by a hold: {other:?}"),
        }
        assert!(runtime.hold.lock().unwrap().is_idle(), "no hold was begun");
    }

    /// A recorder whose device takes a while to open, with the gate that says
    /// when it is inside `start` and when it may finish.
    fn opening_recorder(tag: &str, gate: &std::sync::Arc<crate::gate::Gate>) -> Recorder {
        let gate = std::sync::Arc::clone(gate);
        Recorder::spawn(
            move || Box::new(crate::capture::tests_support::OpeningSource(gate)),
            crate::config::Audio::default(),
            std::env::temp_dir().join(format!("daemon-takes-{tag}-{}", std::process::id())),
        )
    }

    /// Wait for the watcher to be done with the hold — the state idle again —
    /// rather than for a duration.
    ///
    /// Never the only thing a test waits on. What a test asserts is a journal
    /// line, a delivery call or a file, and it waits for that; this is for the
    /// end of the test, where the watcher has to be finished before it is
    /// stopped and joined.
    fn wait_for_idle(runtime: &Runtime) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !runtime.hold.lock().unwrap().is_idle() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// A hold whose take has been released and is inside the recogniser, with
    /// everything the caller needs to act in that window and to close it.
    struct InThePipeline {
        runtime: std::sync::Arc<Runtime>,
        recorder: std::sync::Arc<Recorder>,
        clock: std::sync::Arc<crate::ptt::tests_support::TestClock>,
        gate: std::sync::Arc<crate::gate::Gate>,
        journal: std::sync::Arc<RecordingJournal>,
        stop: std::sync::Arc<AtomicBool>,
        watcher: thread::JoinHandle<()>,
    }

    /// Drive a hold to the point where the deadline has passed, the recorder
    /// has been stopped and the take is inside recognition — and stop it there.
    ///
    /// The window this opens is the one two defects lived in: a `dictate`
    /// landing in it took the hold's own take for itself, and a `ptt` landing
    /// in it started a second recording nothing could time. It is held open by
    /// a gate rather than by a sleep, so the tests that use it are the same on
    /// every machine.
    fn a_take_in_the_pipeline(
        tag: &str,
        fake: &crate::delivery::tests_support::FakeDeliverer,
    ) -> InThePipeline {
        a_take_in_the_pipeline_from(tag, fake, PANE_1)
    }

    /// The same, with the invocation context the hold is driven from — for the
    /// tests that need the take to carry a tab.
    fn a_take_in_the_pipeline_from(
        tag: &str,
        fake: &crate::delivery::tests_support::FakeDeliverer,
        context: &[u8],
    ) -> InThePipeline {
        let gate = std::sync::Arc::new(crate::gate::Gate::default());
        let (mut runtime, clock) = runtime_with_clock(fake.clone(), false);
        runtime.recognition = Ok(Box::new(crate::stt::tests_support::BlockingFake {
            gate: std::sync::Arc::clone(&gate),
            text: "fix the worklog entry".to_string(),
        }));
        let journal = std::sync::Arc::new(RecordingJournal::default());
        runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));
        let runtime = std::sync::Arc::new(runtime);
        let recorder = std::sync::Arc::new(tone_recorder(tag));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let watcher = {
            let recorder = std::sync::Arc::clone(&recorder);
            let runtime = std::sync::Arc::clone(&runtime);
            let stop = std::sync::Arc::clone(&stop);
            thread::spawn(move || watch(recorder, runtime, stop))
        };

        answer(&request("ptt", context), &recorder, &runtime);
        clock.advance(400);
        answer(&request("ptt", context), &recorder, &runtime);
        clock.advance(1_000);
        // The watcher has taken the hold, stopped the recorder and reached the
        // recogniser. It stays there until `gate.open()`.
        gate.wait_until_entered();

        InThePipeline {
            runtime,
            recorder,
            clock,
            gate,
            journal,
            stop,
            watcher,
        }
    }

    impl InThePipeline {
        /// Let the take finish, wait for the watcher to be done with it, and
        /// stop the watcher.
        fn finish(self) {
            self.gate.open();
            wait_for_idle(&self.runtime);
            self.stop.store(true, Ordering::SeqCst);
            self.runtime.clock.wake();
            self.clock.advance(1);
            self.watcher.join().unwrap();
        }
    }

    #[test]
    fn repeats_arriving_while_the_device_opens_are_repeats_and_not_errors() {
        let gate = std::sync::Arc::new(crate::gate::Gate::default());
        let (runtime, _clock) = fake_runtime_with_clock("a transcript");
        let runtime = std::sync::Arc::new(runtime);
        let recorder = std::sync::Arc::new(opening_recorder("ptt-opening", &gate));

        // The first keypress: it is inside `recorder.start` for as long as the
        // gate is shut, which is what a real input device does for hundreds of
        // milliseconds.
        let first = {
            let recorder = std::sync::Arc::clone(&recorder);
            let runtime = std::sync::Arc::clone(&runtime);
            thread::spawn(move || answer(&request("ptt", PANE_1), &recorder, &runtime).0)
        };
        gate.wait_until_entered();

        // Twelve a second means a dozen of these arrive while the device is
        // still opening. Each is a repeat of the hold that is being opened, not
        // a collision with some other action.
        for _ in 0..3 {
            let (reply, _) = answer(&request("ptt", PANE_1), &recorder, &runtime);
            assert_eq!(
                reply,
                Reply::Ok("holding for w1:p1".to_string()),
                "a repeat arriving while the device opens is a repeat"
            );
        }
        assert_eq!(
            runtime.hold.lock().unwrap().hold().unwrap().pokes,
            4,
            "and each of them counts against the hold it belongs to"
        );

        gate.open();
        assert_eq!(
            first.join().unwrap(),
            Reply::Ok("holding for w1:p1".to_string())
        );
        assert!(
            matches!(
                &*runtime.hold.lock().unwrap(),
                crate::ptt::HoldState::Live(_)
            ),
            "the device opened, so the hold is live"
        );
    }

    #[test]
    fn a_hold_that_could_not_open_its_device_leaves_nothing_behind() {
        let (runtime, _clock) = fake_runtime_with_clock("a transcript");
        // A recorder whose thread is gone refuses every start, which is the
        // shape of any device that will not open.
        let recorder = tone_recorder("ptt-refused");
        answer(&request("dictate", PANE_1), &recorder, &runtime);
        // A take is running for the toggle, so the hold's start is refused.
        let (reply, _) = answer(&request("ptt", PANE_1), &recorder, &runtime);
        assert!(matches!(reply, Reply::Error(_)), "got {reply:?}");
        assert!(
            runtime.hold.lock().unwrap().is_idle(),
            "a hold whose device never opened must not be left for the watcher"
        );
    }

    #[test]
    fn a_dictate_arriving_while_the_take_is_in_the_pipeline_is_refused() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let held = a_take_in_the_pipeline("ptt-pipeline-dictate", &fake);

        let (reply, _) = answer(&request("dictate", PANE_1), &held.recorder, &held.runtime);
        match reply {
            Reply::Error(why) => assert!(
                why.contains("w1:p1"),
                "the refusal names the take that is still being finished: {why}"
            ),
            // Accepted, it would find the recorder idle and take the hold's own
            // take for itself: the transcript would be delivered by this
            // keypress and the watcher would report the take as failed.
            other => panic!("a take in the pipeline must not be taken over: {other:?}"),
        }

        held.gate.open();
        let calls = wait_for_calls(&fake, std::time::Duration::from_secs(5));
        assert_eq!(
            calls.len(),
            1,
            "one take, one delivery, and no second recording: {calls:?}"
        );
        let lines = held.journal.0.lock().unwrap();
        assert!(
            !lines.iter().any(|line| line.contains("the take failed")),
            "a take that was delivered is not also reported as failed: {lines:?}"
        );
        drop(lines);
        held.finish();
    }

    #[test]
    fn a_ptt_arriving_while_the_take_is_in_the_pipeline_starts_no_second_recording() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let held = a_take_in_the_pipeline("ptt-pipeline-ptt", &fake);

        // Answered while the recogniser is still blocked: a keypress never
        // waits for a transcription, which is why the guard is not held across
        // the pipeline.
        let (reply, _) = answer(&request("ptt", PANE_1), &held.recorder, &held.runtime);
        match reply {
            Reply::Error(why) => assert!(
                why.contains("w1:p1") && why.contains("transcribed"),
                "the refusal says what is still running: {why}"
            ),
            // Accepted, it would start a recording the watcher cannot time
            // until the first take's pipeline returns — so the second take
            // keeps recording for the length of the first transcription.
            other => panic!("a second recording must not begin here: {other:?}"),
        }
        assert!(
            matches!(
                &*held.runtime.hold.lock().unwrap(),
                crate::ptt::HoldState::Ending(_)
            ),
            "the refused keypress left the take that is finishing alone"
        );

        held.gate.open();
        let calls = wait_for_calls(&fake, std::time::Duration::from_secs(5));
        assert_eq!(calls.len(), 1, "one take, one delivery: {calls:?}");
        wait_for_idle(&held.runtime);
        assert!(
            held.runtime.hold.lock().unwrap().is_idle(),
            "and the mechanism holds nothing once the take has landed"
        );
        held.finish();
    }

    /// A runtime in toggle mode, with the fake clock and a journal the test
    /// reads back. Recognition is the default fake: "fix the worklog entry".
    fn toggle_runtime(
        fake: crate::delivery::tests_support::FakeDeliverer,
    ) -> (
        Runtime,
        std::sync::Arc<crate::ptt::tests_support::TestClock>,
        std::sync::Arc<RecordingJournal>,
    ) {
        let (mut runtime, clock) = runtime_with_clock(fake, false);
        runtime.ptt.toggle = true;
        let journal = std::sync::Arc::new(RecordingJournal::default());
        runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));
        (runtime, clock, journal)
    }

    #[test]
    fn a_toggle_recording_runs_ten_minutes_and_ends_on_a_second_press_to_its_first_pane() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (runtime, clock, journal) = toggle_runtime(fake.clone());
        let runtime = std::sync::Arc::new(runtime);
        let recorder = std::sync::Arc::new(tone_recorder("toggle-t1-t2"));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let watcher = watcher_for(
            std::sync::Arc::clone(&recorder),
            std::sync::Arc::clone(&runtime),
            std::sync::Arc::clone(&stop),
        );

        // T1: one request, then nothing for ten minutes.
        assert_eq!(
            answer(&request("ptt", PANE_1), &recorder, &runtime).0,
            Reply::Ok("recording for w1:p1".to_string())
        );
        assert!(
            matches!(&*hold_of(&runtime), crate::ptt::HoldState::Live(_)),
            "the first press starts a recording"
        );
        assert!(
            matches!(activity_of(&runtime), Activity::Recording { target, .. } if target == "w1:p1"),
            "T14: the indicator shows the recording stage, got {:?}",
            activity_of(&runtime)
        );
        clock.advance(600_000);
        // Wake the watcher so it decides once at the ten-minute mark: a hold
        // would have ended on its deadline by now, a toggle recording must not.
        let parked = clock.waits();
        runtime.clock.wake();
        wait_until_ready("the watcher to decide again", || clock.waits() > parked);
        assert!(
            matches!(&*hold_of(&runtime), crate::ptt::HoldState::Live(_)),
            "T1: the recording is still running after ten minutes, got {:?}",
            *hold_of(&runtime)
        );
        assert!(fake.calls().is_empty(), "T1: nothing was delivered");
        assert!(
            journal.0.lock().unwrap().is_empty(),
            "T1: no end was journalled: {:?}",
            journal.0.lock().unwrap()
        );

        // T2: a new press, from another pane, ends it and delivers to the pane
        // the recording began in.
        let reply = answer(
            &request("ptt", br#"{"focused_pane_id":"w1:p9"}"#),
            &recorder,
            &runtime,
        )
        .0;
        assert_eq!(reply, Reply::Ok(String::new()));
        let calls = wait_for_calls(&fake, WITHIN);
        assert_eq!(
            calls,
            vec![crate::delivery::tests_support::Call::Insert(
                "w1:p1".to_string(),
                "Fix the worklog entry".to_string()
            )],
            "T2: one take runs through the pipeline and lands in the first pane"
        );
        wait_for_idle(&runtime);
        let lines = journal.0.lock().unwrap().clone();
        let ptt_lines: Vec<&String> = lines
            .iter()
            .filter(|line| line.starts_with("ptt "))
            .collect();
        assert_eq!(
            ptt_lines,
            vec!["ptt w1:p1: ended by a second press after 600000 ms"],
            "the journal names the ended recording once"
        );
        assert!(
            matches!(&*hold_of(&runtime), crate::ptt::HoldState::Settled(_)),
            "the take is over and only the press stamp remains"
        );
        stop_watcher(&stop, &runtime, &clock, watcher);
    }

    #[test]
    fn a_held_first_toggle_press_starts_once_and_keeps_recording() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (runtime, clock, journal) = toggle_runtime(fake.clone());
        let runtime = std::sync::Arc::new(runtime);
        let recorder = std::sync::Arc::new(tone_recorder("toggle-t3"));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let watcher = watcher_for(
            std::sync::Arc::clone(&recorder),
            std::sync::Arc::clone(&runtime),
            std::sync::Arc::clone(&stop),
        );

        assert_eq!(
            answer(&request("ptt", PANE_1), &recorder, &runtime).0,
            Reply::Ok("recording for w1:p1".to_string())
        );
        // T3: repeats every 33 ms for three seconds, then nothing.
        for _ in 0..90 {
            clock.advance(33);
            assert_eq!(
                answer(&request("ptt", PANE_1), &recorder, &runtime).0,
                Reply::Ok("recording for w1:p1".to_string()),
                "a repeat of the first press is not a new press"
            );
        }
        // A full release gap with the repeats stopped: advance over it, wake
        // the watcher so it decides at the new time, and wait until it parks
        // again. A toggle recording is still running.
        clock.advance(1_000);
        let parked = clock.waits();
        runtime.clock.wake();
        wait_until_ready("the watcher to decide again", || clock.waits() > parked);
        {
            let live = hold_of(&runtime);
            let hold = live
                .hold()
                .expect("T3: the recording is still running after the gap");
            assert_eq!(hold.target, "w1:p1");
            assert_eq!(hold.pokes, 91, "the start and its ninety repeats");
        }
        assert!(fake.calls().is_empty(), "nothing was delivered");
        assert!(
            journal.0.lock().unwrap().is_empty(),
            "no end was journalled: {:?}",
            journal.0.lock().unwrap()
        );

        // A later, new press ends the one recording that started.
        clock.advance(1_500);
        assert_eq!(
            answer(&request("ptt", PANE_1), &recorder, &runtime).0,
            Reply::Ok(String::new())
        );
        let calls = wait_for_calls(&fake, WITHIN);
        assert_eq!(calls.len(), 1, "one recording ended once: {calls:?}");
        wait_for_idle(&runtime);
        stop_watcher(&stop, &runtime, &clock, watcher);
    }

    #[test]
    fn repeats_of_the_ending_press_never_start_a_second_recording() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (mut runtime, clock, journal) = toggle_runtime(fake.clone());
        let gate = std::sync::Arc::new(crate::gate::Gate::default());
        runtime.recognition = Ok(Box::new(crate::stt::tests_support::BlockingFake {
            gate: std::sync::Arc::clone(&gate),
            text: "fix the worklog entry".to_string(),
        }));
        let runtime = std::sync::Arc::new(runtime);
        let recorder = std::sync::Arc::new(tone_recorder("toggle-t4"));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let watcher = watcher_for(
            std::sync::Arc::clone(&recorder),
            std::sync::Arc::clone(&runtime),
            std::sync::Arc::clone(&stop),
        );

        assert_eq!(
            answer(&request("ptt", PANE_1), &recorder, &runtime).0,
            Reply::Ok("recording for w1:p1".to_string())
        );
        // A new press after the release gap ends it. The take blocks in
        // recognition, held there by the gate.
        clock.advance(1_000);
        assert_eq!(
            answer(&request("ptt", PANE_1), &recorder, &runtime).0,
            Reply::Ok(String::new())
        );
        gate.wait_until_entered();
        assert!(
            matches!(
                activity_of(&runtime),
                Activity::Working {
                    target,
                    stage: Stage::Transcribing,
                    ..
                } if target == "w1:p1"
            ),
            "T14: the indicator shows the pipeline stage, got {:?}",
            activity_of(&runtime)
        );

        // T4: the ending press is held for five seconds while the take is
        // transcribed. Every repeat is part of that press and starts nothing.
        for _ in 0..151 {
            clock.advance(33);
            assert_eq!(
                answer(&request("ptt", PANE_1), &recorder, &runtime).0,
                Reply::Ok(String::new()),
                "a repeat of the ending press must not be refused or start anything"
            );
        }
        assert!(matches!(
            &*hold_of(&runtime),
            crate::ptt::HoldState::Ending(_)
        ));
        assert!(
            fake.calls().is_empty(),
            "nothing is delivered while the take is transcribed"
        );

        // The take lands.
        gate.open();
        let calls = wait_for_calls(&fake, WITHIN);
        assert_eq!(calls.len(), 1, "the recording ended once: {calls:?}");
        wait_for_idle(&runtime);
        assert!(
            matches!(&*hold_of(&runtime), crate::ptt::HoldState::Settled(_)),
            "the ending press is still the remembered press"
        );
        assert_eq!(
            activity_of(&runtime),
            Activity::Idle,
            "T14: the indicator returns to idle"
        );

        // T4: repeats of the same ending press still arrive after delivery and
        // start nothing.
        for _ in 0..30 {
            clock.advance(33);
            assert_eq!(
                answer(&request("ptt", PANE_1), &recorder, &runtime).0,
                Reply::Ok(String::new()),
                "a repeat after delivery starts nothing"
            );
        }
        assert!(
            matches!(&*hold_of(&runtime), crate::ptt::HoldState::Settled(_)),
            "no second recording began from the ending press's repeats"
        );
        assert_eq!(fake.calls().len(), 1, "still one delivery");
        let lines = journal.0.lock().unwrap().clone();
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.as_str() == "ptt w1:p1: ended by a second press after 1000 ms")
                .count(),
            1,
            "the second press reports the recording's length, not its own repeats: {lines:?}"
        );

        // T5: once those repeats stop and a release gap passes, a new press
        // starts a new recording.
        clock.advance(1_000);
        assert_eq!(
            answer(&request("ptt", PANE_1), &recorder, &runtime).0,
            Reply::Ok("recording for w1:p1".to_string())
        );
        assert!(
            matches!(&*hold_of(&runtime), crate::ptt::HoldState::Live(_)),
            "T5: a new press starts a new recording"
        );
        clock.advance(1_000);
        assert_eq!(
            answer(&request("ptt", PANE_1), &recorder, &runtime).0,
            Reply::Ok(String::new())
        );
        wait_until_ready("the second delivery", || fake.calls().len() >= 2);
        assert_eq!(
            fake.calls().len(),
            2,
            "the second recording runs through the pipeline too: {:?}",
            fake.calls()
        );
        wait_for_idle(&runtime);
        stop_watcher(&stop, &runtime, &clock, watcher);
    }

    #[test]
    fn a_new_press_while_the_last_take_is_transcribed_is_refused_and_names_the_pane() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (mut runtime, clock, journal) = toggle_runtime(fake.clone());
        let gate = std::sync::Arc::new(crate::gate::Gate::default());
        runtime.recognition = Ok(Box::new(crate::stt::tests_support::BlockingFake {
            gate: std::sync::Arc::clone(&gate),
            text: "fix the worklog entry".to_string(),
        }));
        let runtime = std::sync::Arc::new(runtime);
        let recorder = std::sync::Arc::new(tone_recorder("toggle-t8"));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let watcher = watcher_for(
            std::sync::Arc::clone(&recorder),
            std::sync::Arc::clone(&runtime),
            std::sync::Arc::clone(&stop),
        );

        assert_eq!(
            answer(&request("ptt", PANE_1), &recorder, &runtime).0,
            Reply::Ok("recording for w1:p1".to_string())
        );
        clock.advance(1_000);
        assert_eq!(
            answer(&request("ptt", PANE_1), &recorder, &runtime).0,
            Reply::Ok(String::new())
        );
        gate.wait_until_entered();

        // T8: a new press after the release gap while the take is transcribed.
        clock.advance(1_000);
        let expected = "the take recorded for w1:p1 is still being transcribed";
        assert_eq!(
            answer(&request("ptt", PANE_1), &recorder, &runtime).0,
            Reply::Error(expected.to_string()),
            "T8: the refusal names the pane and says the take is still being transcribed"
        );
        assert!(
            matches!(&*hold_of(&runtime), crate::ptt::HoldState::Ending(_)),
            "nothing started over the take in the pipeline"
        );
        assert_eq!(fake.calls().len(), 0, "nothing was delivered yet");
        // Its repeat, 33 ms later, is part of that refused press and is not
        // refused again or started.
        clock.advance(33);
        assert_eq!(
            answer(&request("ptt", PANE_1), &recorder, &runtime).0,
            Reply::Ok(String::new())
        );
        // T11: dictate and cancel during the pipeline are refused with the
        // pipeline's words, naming the pane.
        for command in ["dictate", "cancel"] {
            let (reply, _) = answer(&request(command, PANE_1), &recorder, &runtime);
            assert_eq!(
                reply,
                Reply::Error(expected.to_string()),
                "{command} during the toggle pipeline"
            );
        }
        assert_eq!(
            journal
                .0
                .lock()
                .unwrap()
                .iter()
                .filter(|line| line.starts_with("ptt "))
                .count(),
            1,
            "the ended line is written once; the refusals are not journalled as ends: {:?}",
            journal.0.lock().unwrap()
        );

        gate.open();
        let calls = wait_for_calls(&fake, WITHIN);
        assert_eq!(calls.len(), 1, "one take, one delivery: {calls:?}");
        wait_for_idle(&runtime);
        stop_watcher(&stop, &runtime, &clock, watcher);
    }

    #[test]
    fn a_press_held_across_a_dictation_landing_is_refused_once_and_starts_nothing() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (mut runtime, clock, _journal) = toggle_runtime(fake.clone());
        let gate = std::sync::Arc::new(crate::gate::Gate::default());
        runtime.recognition = Ok(Box::new(crate::stt::tests_support::BlockingFake {
            gate: std::sync::Arc::clone(&gate),
            text: "fix the worklog entry".to_string(),
        }));
        let runtime = std::sync::Arc::new(runtime);
        let recorder = std::sync::Arc::new(tone_recorder("toggle-dictation-held"));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let watcher = watcher_for(
            std::sync::Arc::clone(&recorder),
            std::sync::Arc::clone(&runtime),
            std::sync::Arc::clone(&stop),
        );

        clock.advance(5_000);
        assert_eq!(
            answer(&dictate_request(), &recorder, &runtime).0,
            Reply::Ok("recording for w1:p2".to_string())
        );
        let landing = {
            let recorder = std::sync::Arc::clone(&recorder);
            let runtime = std::sync::Arc::clone(&runtime);
            thread::spawn(move || answer(&dictate_request(), &recorder, &runtime).0)
        };
        gate.wait_until_entered();

        // T8: one press while the dictation is transcribed is refused with
        // the pane named; its repeats are the same press, not refusals again.
        let expected = "the take recorded for w1:p2 is still being transcribed";
        assert_eq!(
            answer(&request("ptt", PANE_1), &recorder, &runtime).0,
            Reply::Error(expected.to_string()),
            "a press during a dictation's pipeline is refused"
        );
        for _ in 0..4 {
            clock.advance(33);
            assert_eq!(
                answer(&request("ptt", PANE_1), &recorder, &runtime).0,
                Reply::Ok(String::new()),
                "a repeat of the refused press is not refused again"
            );
        }

        gate.open();
        assert!(
            matches!(
                landing.join().expect("the dictation finishes"),
                Reply::Ok(_)
            ),
            "the dictation lands"
        );
        assert_eq!(fake.calls().len(), 1, "the dictation was delivered once");
        // The dictation landed while the key is still held: its repeats keep
        // arriving and must start nothing.
        for _ in 0..5 {
            clock.advance(33);
            assert_eq!(
                answer(&request("ptt", PANE_1), &recorder, &runtime).0,
                Reply::Ok(String::new()),
                "a repeat after the dictation landed starts nothing"
            );
        }
        assert!(
            hold_of(&runtime).is_idle(),
            "the refused press's repeats left no recording behind: {:?}",
            *hold_of(&runtime)
        );
        assert_eq!(fake.calls().len(), 1, "still one delivery");
        stop_watcher(&stop, &runtime, &clock, watcher);
    }

    #[test]
    fn cancelling_a_press_that_lost_its_device_to_a_dictate_discards_the_dictate_recording() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (runtime, clock, _journal) = toggle_runtime(fake.clone());
        let runtime = std::sync::Arc::new(runtime);
        let gate = std::sync::Arc::new(crate::gate::Gate::default());
        let recorder = std::sync::Arc::new(Recorder::spawn(
            {
                let gate = std::sync::Arc::clone(&gate);
                move || Box::new(crate::capture::tests_support::OpeningSource(gate))
            },
            crate::config::Audio::default(),
            takes_dir("toggle-cancel-dictate-open"),
        ));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let watcher = watcher_for(
            std::sync::Arc::clone(&recorder),
            std::sync::Arc::clone(&runtime),
            std::sync::Arc::clone(&stop),
        );

        let dictate = {
            let recorder = std::sync::Arc::clone(&recorder);
            let runtime = std::sync::Arc::clone(&runtime);
            thread::spawn(move || answer(&dictate_request(), &recorder, &runtime).0)
        };
        gate.wait_until_entered();
        let press = {
            let recorder = std::sync::Arc::clone(&recorder);
            let runtime = std::sync::Arc::clone(&runtime);
            thread::spawn(move || answer(&request("ptt", PANE_1), &recorder, &runtime).0)
        };
        wait_until_ready("the press to claim the hold", || {
            matches!(&*hold_of(&runtime), crate::ptt::HoldState::Opening(_))
        });
        assert_eq!(
            answer(&request("cancel", b""), &recorder, &runtime).0,
            Reply::Ok(CANCELLED_P1.to_string()),
            "cancel answers while both starts wait on the opening device"
        );
        gate.open();
        assert_eq!(
            dictate.join().expect("the dictate start finishes"),
            Reply::Ok("recording for w1:p2".to_string())
        );
        assert_eq!(
            press.join().expect("the press start finishes"),
            Reply::Ok(CANCELLED_P1.to_string()),
            "the press whose start lost to the dictation answers as `cancel` did"
        );
        wait_for_idle(&runtime);
        let left = recorder.cancel();
        assert_eq!(
            left,
            Cancelled::NothingRunning,
            "cancel said Ok for the press, so the recording that really ran is gone"
        );
        assert!(
            hold_of(&runtime).is_idle(),
            "the refused press is settled: {:?}",
            *hold_of(&runtime)
        );
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());
        stop_watcher(&stop, &runtime, &clock, watcher);
    }

    #[test]
    fn an_ending_press_from_another_pane_or_unreadable_context_ends_to_the_first_pane() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (runtime, clock, journal) = toggle_runtime(fake.clone());
        let runtime = std::sync::Arc::new(runtime);
        let recorder = std::sync::Arc::new(tone_recorder("toggle-t7"));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let watcher = watcher_for(
            std::sync::Arc::clone(&recorder),
            std::sync::Arc::clone(&runtime),
            std::sync::Arc::clone(&stop),
        );

        // One table for the three ending contexts; each row starts a fresh
        // recording and must deliver to the pane it began in.
        let rows: Vec<(&[u8], Option<&str>)> = vec![
            (br#"{"focused_pane_id":"w1:p9"}"#, None),
            (b"{not json", Some("unreadable")),
            (br#"{"tab_id":"w1:t1"}"#, Some("no focused pane")),
        ];
        for (index, (context, expected_error)) in rows.iter().enumerate() {
            clock.advance(1_000);
            assert_eq!(
                answer(&request("ptt", PANE_1), &recorder, &runtime).0,
                Reply::Ok("recording for w1:p1".to_string()),
                "row {index}: the recording starts"
            );
            clock.advance(1_000);
            let reply = answer(&request("ptt", context), &recorder, &runtime).0;
            match expected_error {
                None => assert_eq!(reply, Reply::Ok(String::new()), "row {index}"),
                Some(needle) => match reply {
                    Reply::Error(why) => assert!(
                        why.contains(needle),
                        "row {index}: the keypress reply still says what failed: {why:?}"
                    ),
                    other @ Reply::Ok(_) => panic!("row {index}: expected an error, got {other:?}"),
                },
            }
            wait_until_ready("the delivery", || fake.calls().len() > index);
            wait_for_idle(&runtime);
            assert_eq!(
                fake.calls()[index],
                crate::delivery::tests_support::Call::Insert(
                    "w1:p1".to_string(),
                    "Fix the worklog entry".to_string()
                ),
                "T7 row {index}: the text lands in the pane the recording began in"
            );
        }
        let lines: Vec<String> = journal
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|line| line.starts_with("ptt "))
            .cloned()
            .collect();
        assert_eq!(lines.len(), rows.len(), "{lines:?}");
        assert!(
            lines
                .iter()
                .all(|line| line.starts_with("ptt w1:p1: ended by a second press after ")),
            "{lines:?}"
        );
        stop_watcher(&stop, &runtime, &clock, watcher);
    }

    #[test]
    fn a_second_press_while_the_device_opens_ends_the_recording_when_it_opens() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (runtime, clock, journal) = toggle_runtime(fake.clone());
        let runtime = std::sync::Arc::new(runtime);
        let gate = std::sync::Arc::new(crate::gate::Gate::default());
        let recorder = std::sync::Arc::new(Recorder::spawn(
            {
                let gate = std::sync::Arc::clone(&gate);
                move || Box::new(crate::capture::tests_support::OpeningSource(gate))
            },
            crate::config::Audio::default(),
            takes_dir("toggle-t9"),
        ));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let watcher = watcher_for(
            std::sync::Arc::clone(&recorder),
            std::sync::Arc::clone(&runtime),
            std::sync::Arc::clone(&stop),
        );

        let first = {
            let recorder = std::sync::Arc::clone(&recorder);
            let runtime = std::sync::Arc::clone(&runtime);
            thread::spawn(move || answer(&request("ptt", PANE_1), &recorder, &runtime).0)
        };
        gate.wait_until_entered();
        assert!(matches!(
            &*hold_of(&runtime),
            crate::ptt::HoldState::Opening(_)
        ));
        // T9: a new press while the device is still opening.
        clock.advance(1_000);
        assert_eq!(
            answer(&request("ptt", PANE_1), &recorder, &runtime).0,
            Reply::Ok(String::new())
        );
        assert!(
            matches!(
                &*hold_of(&runtime),
                crate::ptt::HoldState::Opening(hold) if hold.end_press.is_some()
            ),
            "the ending press is remembered while the device opens"
        );

        gate.open();
        assert_eq!(
            first.join().expect("the opening request finishes"),
            Reply::Ok("recording for w1:p1".to_string())
        );
        // The watcher ends the take as soon as the device is open.
        wait_for_calls(&fake, WITHIN);
        wait_for_idle(&runtime);
        assert!(
            matches!(&*hold_of(&runtime), crate::ptt::HoldState::Settled(_)),
            "T9: nothing is left recording, got {:?}",
            *hold_of(&runtime)
        );
        assert_eq!(
            activity_of(&runtime),
            Activity::Idle,
            "T9: the indicator is not left recording"
        );
        assert_eq!(
            journal
                .0
                .lock()
                .unwrap()
                .iter()
                .filter(|line| line.starts_with("ptt "))
                .cloned()
                .collect::<Vec<String>>(),
            ["ptt w1:p1: ended by a second press after 1000 ms"],
            "the press ended the recording it started"
        );
        stop_watcher(&stop, &runtime, &clock, watcher);
    }

    #[test]
    fn cancel_during_a_toggle_device_open_discards_the_recording_when_it_opens() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (runtime, clock, journal) = toggle_runtime(fake.clone());
        let runtime = std::sync::Arc::new(runtime);
        let gate = std::sync::Arc::new(crate::gate::Gate::default());
        let recorder = std::sync::Arc::new(Recorder::spawn(
            {
                let gate = std::sync::Arc::clone(&gate);
                move || Box::new(crate::capture::tests_support::OpeningSource(gate))
            },
            crate::config::Audio::default(),
            takes_dir("toggle-cancel-opening"),
        ));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let watcher = watcher_for(
            std::sync::Arc::clone(&recorder),
            std::sync::Arc::clone(&runtime),
            std::sync::Arc::clone(&stop),
        );
        wait_until_ready("the watcher to park", || clock.waits() >= 1);

        let first = {
            let recorder = std::sync::Arc::clone(&recorder);
            let runtime = std::sync::Arc::clone(&runtime);
            thread::spawn(move || answer(&request("ptt", PANE_1), &recorder, &runtime).0)
        };
        gate.wait_until_entered();
        assert!(matches!(
            &*hold_of(&runtime),
            crate::ptt::HoldState::Opening(_)
        ));
        let (sender, receiver) = std::sync::mpsc::channel();
        let cancelling = {
            let recorder = std::sync::Arc::clone(&recorder);
            let runtime = std::sync::Arc::clone(&runtime);
            thread::spawn(move || {
                let (reply, _) = answer(&request("cancel", b""), &recorder, &runtime);
                drop(sender.send(reply));
            })
        };
        // T10: cancel answers while the device is still opening, without
        // holding the hold guard across the open.
        let reply_while_opening = receiver.recv_timeout(WITHIN);
        gate.open();
        let first_reply = first.join().expect("the opening request finishes");
        cancelling.join().expect("cancel finishes");
        let cancel_reply =
            reply_while_opening.expect("cancel must answer while the device is still opening");
        wait_for_idle(&runtime);

        assert_eq!(cancel_reply, Reply::Ok(CANCELLED_P1.to_string()));
        assert_eq!(
            first_reply,
            Reply::Ok(CANCELLED_P1.to_string()),
            "the press whose device was opening learns its recording was cancelled"
        );
        assert!(
            matches!(&*hold_of(&runtime), crate::ptt::HoldState::Settled(_)),
            "nothing is left for a watcher to end: {:?}",
            *hold_of(&runtime)
        );
        assert_eq!(activity_of(&runtime), Activity::Idle);
        assert!(
            matches!(
                recorder.stop(),
                Err(crate::capture::CaptureError::NothingRunning)
            ),
            "nothing is left recording once the device opened"
        );
        assert!(
            fake.calls().is_empty(),
            "nothing was transcribed or delivered"
        );
        assert!(
            journal
                .0
                .lock()
                .unwrap()
                .iter()
                .all(|line| !line.starts_with("ptt ")),
            "no recording ended: {:?}",
            journal.0.lock().unwrap()
        );

        // The next new press after the release gap starts a new recording.
        clock.advance(1_000);
        assert_eq!(
            answer(&request("ptt", PANE_1), &recorder, &runtime).0,
            Reply::Ok("recording for w1:p1".to_string())
        );
        assert!(matches!(
            &*hold_of(&runtime),
            crate::ptt::HoldState::Live(_)
        ));
        assert_eq!(
            answer(&request("cancel", b""), &recorder, &runtime).0,
            Reply::Ok(CANCELLED_P1.to_string())
        );
        stop_watcher(&stop, &runtime, &clock, watcher);
    }

    #[test]
    fn cancel_after_an_ending_press_while_the_device_opens_discards_the_recording() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (runtime, clock, journal) = toggle_runtime(fake.clone());
        let runtime = std::sync::Arc::new(runtime);
        let gate = std::sync::Arc::new(crate::gate::Gate::default());
        let recorder = std::sync::Arc::new(Recorder::spawn(
            {
                let gate = std::sync::Arc::clone(&gate);
                move || Box::new(crate::capture::tests_support::OpeningSource(gate))
            },
            crate::config::Audio::default(),
            takes_dir("toggle-cancel-opening-end"),
        ));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let watcher = watcher_for(
            std::sync::Arc::clone(&recorder),
            std::sync::Arc::clone(&runtime),
            std::sync::Arc::clone(&stop),
        );

        let first = {
            let recorder = std::sync::Arc::clone(&recorder);
            let runtime = std::sync::Arc::clone(&runtime);
            thread::spawn(move || answer(&request("ptt", PANE_1), &recorder, &runtime).0)
        };
        gate.wait_until_entered();
        clock.advance(1_000);
        assert_eq!(
            answer(&request("ptt", PANE_1), &recorder, &runtime).0,
            Reply::Ok(String::new()),
            "the second press while the device opens ends the recording"
        );
        assert!(matches!(
            &*hold_of(&runtime),
            crate::ptt::HoldState::Opening(hold) if hold.end_press.is_some()
        ));
        // T10a: cancel after the ending press, while the device still opens,
        // throws the recording away instead of refusing it as pipeline.
        assert_eq!(
            answer(&request("cancel", b""), &recorder, &runtime).0,
            Reply::Ok(CANCELLED_P1.to_string())
        );
        assert!(
            matches!(
                &*hold_of(&runtime),
                crate::ptt::HoldState::Opening(hold) if hold.cancelled
            ),
            "the mark waits on Opening until the device opens: {:?}",
            *hold_of(&runtime)
        );
        gate.open();
        assert_eq!(
            first.join().expect("the opening request finishes"),
            Reply::Ok(CANCELLED_P1.to_string())
        );
        wait_for_idle(&runtime);
        assert!(
            matches!(&*hold_of(&runtime), crate::ptt::HoldState::Settled(_)),
            "T10a: the cancelled recording is settled: {:?}",
            *hold_of(&runtime)
        );
        assert_eq!(activity_of(&runtime), Activity::Idle);
        assert!(
            fake.calls().is_empty(),
            "T10a: nothing was transcribed or delivered: {:?}",
            fake.calls()
        );
        assert!(
            journal.0.lock().unwrap().is_empty(),
            "T10a: nothing was journalled as ended: {:?}",
            journal.0.lock().unwrap()
        );
        assert!(
            wavs_in(&takes_dir("toggle-cancel-opening-end")).is_empty(),
            "T10a: the take is thrown away"
        );
        stop_watcher(&stop, &runtime, &clock, watcher);
    }

    #[test]
    fn a_press_or_dictate_while_a_cancelled_recording_is_not_gone_yet_is_refused() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (runtime, clock, journal) = toggle_runtime(fake.clone());
        let runtime = std::sync::Arc::new(runtime);
        let gate = std::sync::Arc::new(crate::gate::Gate::default());
        let recorder = std::sync::Arc::new(Recorder::spawn(
            {
                let gate = std::sync::Arc::clone(&gate);
                move || Box::new(crate::capture::tests_support::OpeningSource(gate))
            },
            crate::config::Audio::default(),
            takes_dir("toggle-cancelling-press"),
        ));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let watcher = watcher_for(
            std::sync::Arc::clone(&recorder),
            std::sync::Arc::clone(&runtime),
            std::sync::Arc::clone(&stop),
        );

        let first = {
            let recorder = std::sync::Arc::clone(&recorder);
            let runtime = std::sync::Arc::clone(&runtime);
            thread::spawn(move || answer(&request("ptt", PANE_1), &recorder, &runtime).0)
        };
        gate.wait_until_entered();
        assert_eq!(
            answer(&request("cancel", b""), &recorder, &runtime).0,
            Reply::Ok(CANCELLED_P1.to_string())
        );
        assert!(
            matches!(
                &*hold_of(&runtime),
                crate::ptt::HoldState::Opening(hold) if hold.cancelled
            ),
            "cancel marks an opening hold without settling it: {:?}",
            *hold_of(&runtime)
        );

        // T10b: a press after the release gap is refused with the cancelling
        // text, nothing starts, and a second cancel gets the same reply.
        clock.advance(1_000);
        let cancelling = "the recording for w1:p1 is still being cancelled; try again in a moment";
        assert_eq!(
            answer(&request("ptt", PANE_1), &recorder, &runtime).0,
            Reply::Error(cancelling.to_string())
        );
        assert_eq!(
            answer(&request("cancel", b""), &recorder, &runtime).0,
            Reply::Ok(CANCELLED_P1.to_string())
        );
        assert_eq!(
            answer(&request("dictate", PANE_1), &recorder, &runtime).0,
            Reply::Error(cancelling.to_string())
        );
        assert!(
            matches!(
                &*hold_of(&runtime),
                crate::ptt::HoldState::Opening(hold) if hold.cancelled
            ),
            "nothing started over the cancelled recording"
        );
        // A repeat of that refused press is swallowed, as before.
        clock.advance(33);
        assert_eq!(
            answer(&request("ptt", PANE_1), &recorder, &runtime).0,
            Reply::Ok(String::new())
        );

        gate.open();
        assert_eq!(
            first.join().expect("the opening request finishes"),
            Reply::Ok(CANCELLED_P1.to_string())
        );
        wait_for_idle(&runtime);
        assert!(matches!(
            &*hold_of(&runtime),
            crate::ptt::HoldState::Settled(_)
        ));
        assert_eq!(activity_of(&runtime), Activity::Idle);
        assert!(
            fake.calls().is_empty(),
            "T10b: nothing transcribed or delivered: {:?}",
            fake.calls()
        );
        assert!(
            journal.0.lock().unwrap().is_empty(),
            "{:?}",
            journal.0.lock().unwrap()
        );

        // The first new press after the cancelled recording is gone starts a
        // new recording.
        clock.advance(1_000);
        assert_eq!(
            answer(&request("ptt", PANE_1), &recorder, &runtime).0,
            Reply::Ok("recording for w1:p1".to_string())
        );
        assert!(matches!(
            &*hold_of(&runtime),
            crate::ptt::HoldState::Live(_)
        ));
        assert_eq!(
            answer(&request("cancel", b""), &recorder, &runtime).0,
            Reply::Ok(CANCELLED_P1.to_string())
        );
        wait_for_idle(&runtime);
        stop_watcher(&stop, &runtime, &clock, watcher);
    }

    #[test]
    fn a_toggle_press_during_a_dictate_recording_is_refused_in_toggle_words() {
        let (runtime, _clock, _journal) =
            toggle_runtime(crate::delivery::tests_support::FakeDeliverer::ok());
        let runtime = std::sync::Arc::new(runtime);
        let recorder = tone_recorder("toggle-during-dictate");
        let dictate = request("dictate", PANE_1);
        assert_eq!(
            answer(&dictate, &recorder, &runtime).0,
            Reply::Ok("recording for w1:p1".to_string())
        );
        assert_eq!(
            answer(&request("ptt", PANE_1), &recorder, &runtime).0,
            Reply::Error(
                "a take is already recording for another action; end it with \
                 `herdr-voice dictate` first"
                    .to_string()
            )
        );
        assert!(
            matches!(&*hold_of(&runtime), crate::ptt::HoldState::Settled(_)),
            "the refused toggle press left nothing behind"
        );
    }

    #[test]
    fn an_unreadable_toggle_repeat_is_journalled_as_a_recording_that_continues() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (runtime, clock, journal) = toggle_runtime(fake);
        let recorder = tone_recorder("toggle-unreadable-repeat");
        assert_eq!(
            answer(&request("ptt", PANE_1), &recorder, &runtime).0,
            Reply::Ok("recording for w1:p1".to_string())
        );
        clock.advance(90);
        let (reply, _) = answer(&request("ptt", b"not json"), &recorder, &runtime);
        assert!(matches!(reply, Reply::Error(_)), "{reply:?}");
        let lines = journal.0.lock().unwrap();
        let line = lines
            .iter()
            .find(|line| line.starts_with("ptt w1:p1: a repeat could not be read ("))
            .unwrap_or_else(|| panic!("the unreadable repeat is journalled: {lines:?}"));
        assert!(
            line.ends_with("); the recording continues") && !line.contains("the hold continues"),
            "toggle repeat wording: {line}"
        );
    }

    #[test]
    fn toggle_refusals_never_say_a_key_is_held() {
        let hold = crate::ptt::Hold {
            target: "w1:p1".to_string(),
            cwd: None,
            agent: None,
            tab: None,
            began: 0,
            last_poke: 0,
            pokes: 1,
            end_press: None,
            cancelled: false,
        };
        let mut pending = hold.clone();
        pending.end_press = Some(0);
        let mut cancelled = hold.clone();
        cancelled.cancelled = true;
        let recording = "recording for w1:p1: press the push-to-talk key again to finish it";
        let pipeline = "the take recorded for w1:p1 is still being transcribed";
        let cancelling = "the recording for w1:p1 is still being cancelled; try again in a moment";
        let rows: Vec<(crate::ptt::HoldState, Option<&str>)> = vec![
            (crate::ptt::HoldState::Idle, None),
            (crate::ptt::HoldState::Settled(0), None),
            (
                crate::ptt::HoldState::Opening(hold.clone()),
                Some(recording),
            ),
            (crate::ptt::HoldState::Live(hold.clone()), Some(recording)),
            (crate::ptt::HoldState::Opening(pending), Some(pipeline)),
            (crate::ptt::HoldState::Ending(hold), Some(pipeline)),
            (
                crate::ptt::HoldState::Opening(cancelled.clone()),
                Some(cancelling),
            ),
            (
                crate::ptt::HoldState::Live(cancelled.clone()),
                Some(cancelling),
            ),
            (crate::ptt::HoldState::Ending(cancelled), Some(cancelling)),
        ];
        for (state, expected) in rows {
            let refused = toggle_refusal(&state);
            assert_eq!(refused.as_deref(), expected, "state={state:?}");
            if let Some(why) = refused {
                assert!(
                    !why.contains("key is held") && !why.contains("holding for"),
                    "a toggle refusal never says a key is held: {why}"
                );
                assert!(why.contains("w1:p1"), "{why}");
            }
        }
    }

    #[test]
    fn dictate_is_refused_and_cancel_discards_a_toggle_recording() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (runtime, clock, journal) = toggle_runtime(fake.clone());
        let runtime = std::sync::Arc::new(runtime);
        let recorder = std::sync::Arc::new(tone_recorder("toggle-dictate-cancel"));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let watcher = watcher_for(
            std::sync::Arc::clone(&recorder),
            std::sync::Arc::clone(&runtime),
            std::sync::Arc::clone(&stop),
        );

        assert_eq!(
            answer(&request("ptt", PANE_1), &recorder, &runtime).0,
            Reply::Ok("recording for w1:p1".to_string())
        );
        // T11: dictate is refused during a toggle recording, in toggle words.
        let expected = "recording for w1:p1: press the push-to-talk key again to finish it";
        let (reply, _) = answer(&request("dictate", PANE_1), &recorder, &runtime);
        assert_eq!(reply, Reply::Error(expected.to_string()));
        assert!(
            matches!(&*hold_of(&runtime), crate::ptt::HoldState::Live(_)),
            "dictate leaves the toggle recording running"
        );

        // T10: cancel throws the recording away, preview and take alike. The
        // watcher ends it, so the state settles shortly after the reply.
        let (reply, _) = answer(&request("cancel", b""), &recorder, &runtime);
        assert_eq!(reply, Reply::Ok(CANCELLED_P1.to_string()));
        wait_for_idle(&runtime);
        assert!(
            matches!(&*hold_of(&runtime), crate::ptt::HoldState::Settled(_)),
            "cancel settles the cancelled recording: {:?}",
            *hold_of(&runtime)
        );
        assert_eq!(activity_of(&runtime), Activity::Idle);
        assert!(
            fake.calls().is_empty(),
            "the cancelled take is never delivered: {:?}",
            fake.calls()
        );
        assert!(
            journal
                .0
                .lock()
                .unwrap()
                .iter()
                .all(|line| !line.starts_with("ptt ")),
            "the cancelled take is not journalled as an ended recording: {:?}",
            journal.0.lock().unwrap()
        );

        // A repeat of the starting press starts nothing.
        clock.advance(33);
        assert_eq!(
            answer(&request("ptt", PANE_1), &recorder, &runtime).0,
            Reply::Ok(String::new()),
            "a repeat of the cancelled recording's starting press starts nothing"
        );
        assert!(matches!(
            &*hold_of(&runtime),
            crate::ptt::HoldState::Settled(_)
        ));
        assert!(
            fake.calls().is_empty(),
            "the cancelled take is never delivered"
        );

        // The next new press after the release gap starts a new recording, and
        // that one runs the normal pipeline.
        clock.advance(1_000);
        assert_eq!(
            answer(&request("ptt", PANE_1), &recorder, &runtime).0,
            Reply::Ok("recording for w1:p1".to_string())
        );
        assert!(
            matches!(&*hold_of(&runtime), crate::ptt::HoldState::Live(_)),
            "the next new press starts a new recording"
        );
        clock.advance(1_000);
        assert_eq!(
            answer(&request("ptt", PANE_1), &recorder, &runtime).0,
            Reply::Ok(String::new())
        );
        let calls = wait_for_calls(&fake, WITHIN);
        wait_for_idle(&runtime);
        assert_eq!(
            calls,
            vec![crate::delivery::tests_support::Call::Insert(
                "w1:p1".to_string(),
                "Fix the worklog entry".to_string()
            )]
        );
        assert_eq!(
            journal
                .0
                .lock()
                .unwrap()
                .iter()
                .filter(|line| line.starts_with("ptt "))
                .cloned()
                .collect::<Vec<String>>(),
            ["ptt w1:p1: ended by a second press after 1000 ms"]
        );
        stop_watcher(&stop, &runtime, &clock, watcher);
    }

    #[test]
    fn stopping_the_daemon_with_a_toggle_recording_keeps_the_take_and_names_it() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (runtime, clock, journal) = toggle_runtime(fake.clone());
        let runtime = std::sync::Arc::new(runtime);
        let recorder = std::sync::Arc::new(tone_recorder("toggle-shutdown"));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let watcher = watcher_for(
            std::sync::Arc::clone(&recorder),
            std::sync::Arc::clone(&runtime),
            std::sync::Arc::clone(&stop),
        );

        answer(&request("ptt", PANE_1), &recorder, &runtime);
        clock.advance(400);
        stop.store(true, Ordering::SeqCst);
        runtime.clock.wake();
        clock.advance(1);
        watcher.join().unwrap();

        assert!(
            fake.calls().is_empty(),
            "T12: a daemon going away delivers nothing: {:?}",
            fake.calls()
        );
        assert!(
            hold_of(&runtime).is_idle(),
            "T12: the recording is taken and not left for nobody"
        );
        let lines = journal.0.lock().unwrap();
        let kept = lines
            .iter()
            .find(|line| line.contains(".wav"))
            .unwrap_or_else(|| panic!("T12: the kept take is named: {lines:?}"));
        assert!(
            kept.starts_with("ptt w1:p1: the daemon stopped during the recording; it is kept at "),
            "toggle shutdown wording: {kept}"
        );
        assert!(
            !kept.contains("ended by a second press"),
            "stopping is not a second press: {kept}"
        );
        let path = kept.split_once("kept at ").map_or_else(
            || panic!("the line names where the take is: {kept}"),
            |(_, path)| path.trim(),
        );
        assert!(
            std::path::Path::new(path).exists(),
            "T12: the take named by the journal line is on disk: {path}"
        );
    }

    #[test]
    fn stopping_the_daemon_with_a_cancelled_toggle_recording_keeps_nothing() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (runtime, _clock, journal) = toggle_runtime(fake.clone());
        let recorder = tone_recorder("toggle-shutdown-cancelled");
        let runtime = std::sync::Arc::new(runtime);
        assert_eq!(
            answer(&request("ptt", PANE_1), &recorder, &runtime).0,
            Reply::Ok("recording for w1:p1".to_string())
        );
        assert_eq!(
            answer(&request("cancel", b""), &recorder, &runtime).0,
            Reply::Ok(CANCELLED_P1.to_string())
        );
        assert!(matches!(
            &*hold_of(&runtime),
            crate::ptt::HoldState::Ending(hold) if hold.cancelled
        ));

        finish_on_shutdown(&recorder, &runtime);

        assert!(
            journal.0.lock().unwrap().is_empty(),
            "a cancelled hold names nothing as kept: {:?}",
            journal.0.lock().unwrap()
        );
        assert!(
            wavs_in(&takes_dir("toggle-shutdown-cancelled")).is_empty(),
            "a cancelled hold keeps no recording"
        );
        assert!(hold_of(&runtime).is_idle(), "the hold is cleared");
        assert_eq!(activity_of(&runtime), Activity::Idle);
        assert!(
            matches!(
                recorder.stop(),
                Err(crate::capture::CaptureError::NothingRunning)
            ),
            "the cancelled recording was discarded, not left running"
        );
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    }

    /// A source whose device never opens; counts every attempt so a test can
    /// see that the next press tries again.
    struct RefusingSource(std::sync::Arc<std::sync::atomic::AtomicUsize>);

    impl crate::capture::Source for RefusingSource {
        fn start(
            &mut self,
            _device: Option<&str>,
            _sink: crate::capture::Sink,
        ) -> Result<crate::capture::Format, String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err("the input device could not be opened".to_string())
        }

        fn stop(&mut self) {}
    }

    #[test]
    fn a_toggle_recording_whose_device_cannot_open_reports_it_and_the_next_press_tries_again() {
        let (runtime, clock, _journal) =
            toggle_runtime(crate::delivery::tests_support::FakeDeliverer::ok());
        let runtime = std::sync::Arc::new(runtime);
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let source = std::sync::Arc::clone(&attempts);
        let recorder = std::sync::Arc::new(Recorder::spawn(
            move || Box::new(RefusingSource(source)),
            crate::config::Audio::default(),
            takes_dir("toggle-t13"),
        ));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let watcher = watcher_for(
            std::sync::Arc::clone(&recorder),
            std::sync::Arc::clone(&runtime),
            std::sync::Arc::clone(&stop),
        );

        assert_eq!(
            answer(&request("ptt", PANE_1), &recorder, &runtime).0,
            Reply::Error("the input device could not be opened".to_string()),
            "T13: the device error is reported as today"
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert!(
            matches!(&*hold_of(&runtime), crate::ptt::HoldState::Settled(_)),
            "T13: nothing is left for the watcher to end"
        );
        // T13: the next press after the release gap tries again.
        clock.advance(1_000);
        assert_eq!(
            answer(&request("ptt", PANE_1), &recorder, &runtime).0,
            Reply::Error("the input device could not be opened".to_string())
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        stop_watcher(&stop, &runtime, &clock, watcher);
    }

    #[cfg(unix)]
    #[test]
    fn a_toggle_recording_previews_from_the_first_request_and_delivery_replaces_it() {
        let herdr = crate::delivery::tests_support::RecordingHerdr::new("toggle-preview");
        let (engine, _calls) =
            crate::stt::tests_support::ScriptedSamples::new(&[Ok("spawn worker")]);
        let (mut runtime, clock) =
            runtime_with_clock(crate::delivery::tests_support::FakeDeliverer::ok(), false);
        runtime.deliverer = std::sync::Arc::new(herdr.deliverer());
        runtime.ptt.toggle = true;
        runtime.ptt.min_hold_ms = 60_000;
        runtime.recognition = Ok(fake_recognition(Ok("fix the worklog entry")));
        let journal = std::sync::Arc::new(RecordingJournal::default());
        runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));
        let preview_clock = with_preview(
            &mut runtime,
            std::sync::Arc::new(engine),
            preview_keys(100),
            &journal,
        );
        let runtime = std::sync::Arc::new(runtime);
        let feed = crate::capture::tests_support::Feed::default();
        let recorder = std::sync::Arc::new(fed_recorder("toggle-preview", &feed));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let watcher = watcher_for(
            std::sync::Arc::clone(&recorder),
            std::sync::Arc::clone(&runtime),
            std::sync::Arc::clone(&stop),
        );

        // T6: a single request, so no repeat ever arrives and
        // `last_poke - began` is 0. The preview must show anyway.
        assert_eq!(
            answer(&request("ptt", PANE_1), &recorder, &runtime).0,
            Reply::Ok("recording for w1:p1".to_string())
        );
        wait_preview_parked(&preview_clock, 1);
        feed.push_tone(2.0);
        preview_clock.advance(100);
        wait_preview_parked(&preview_clock, 2);
        let preview_call = herdr_call(&["pane", "send-text", "w1:p1", "spawn worker"]);
        assert_eq!(
            herdr.calls(),
            vec![preview_call.clone()],
            "T6: the preview shows from the start of a toggle recording"
        );

        // The second press ends it, well under `min_hold_ms`: that minimum
        // does not apply to a toggle recording (H3), and delivery replaces the
        // preview with the final text.
        clock.advance(1_000);
        assert_eq!(
            answer(&request("ptt", PANE_1), &recorder, &runtime).0,
            Reply::Ok(String::new())
        );
        let calls = wait_herdr_calls(&herdr, 3);
        wait_for_idle(&runtime);
        assert_eq!(
            calls,
            vec![
                preview_call,
                erased("w1:p1", 12),
                herdr_call(&["pane", "send-text", "w1:p1", "Fix the worklog entry"]),
            ],
            "T6/H3: delivery replaces the preview and no minimum hold discards the take"
        );
        let lines = journal.0.lock().unwrap().clone();
        assert!(
            !lines.iter().any(|line| line.contains("too short")),
            "H3: min_hold_ms does not apply to a toggle recording: {lines:?}"
        );
        stop_watcher(&stop, &runtime, &clock, watcher);
    }

    /// Drive one hold from keypress to end with the given recogniser, and hand
    /// back everything the person was told: the journal lines and the calls
    /// made against herdr.
    ///
    /// The hold is over the minimum and released by the deadline, so the take
    /// reaches recognition. What recognition does with it is the argument.
    fn a_hold_with_recognition(
        tag: &str,
        recognition: Recognition,
    ) -> (Vec<String>, Vec<crate::delivery::tests_support::Call>) {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (mut runtime, clock) = runtime_with_clock(fake.clone(), false);
        runtime.recognition = recognition;
        runtime.delivery_settings.toasts = true;
        let journal = std::sync::Arc::new(RecordingJournal::default());
        runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));
        let runtime = std::sync::Arc::new(runtime);
        let recorder = std::sync::Arc::new(tone_recorder(tag));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let watcher = {
            let recorder = std::sync::Arc::clone(&recorder);
            let runtime = std::sync::Arc::clone(&runtime);
            let stop = std::sync::Arc::clone(&stop);
            thread::spawn(move || watch(recorder, runtime, stop))
        };

        answer(&request("ptt", PANE_1), &recorder, &runtime);
        clock.advance(400);
        answer(&request("ptt", PANE_1), &recorder, &runtime);
        clock.advance(1_000);

        let lines = wait_for_journal(&journal, "the take failed", WITHIN);
        wait_for_idle(&runtime);

        stop.store(true, Ordering::SeqCst);
        runtime.clock.wake();
        clock.advance(1);
        watcher.join().unwrap();
        (lines, fake.calls())
    }

    #[test]
    fn a_hold_whose_recogniser_fails_is_announced_by_the_watcher() {
        // The person holds the key, speaks, releases — and without this branch
        // nothing at all happens: the reply that would have carried the failure
        // went out to a keypress a second before the take was even stopped.
        let (lines, calls) = a_hold_with_recognition(
            "ptt-recognition-fails",
            Ok(Box::new(crate::stt::tests_support::Fake(Err(
                "the model file is not a model".to_string(),
            )))),
        );
        let failed = lines
            .iter()
            .find(|line| line.contains("the take failed"))
            .unwrap_or_else(|| panic!("the failure is recorded: {lines:?}"));
        assert!(
            failed.contains("the model file is not a model"),
            "and it names what to fix: {failed}"
        );
        assert!(
            failed.contains("w1:p1"),
            "and the pane it was held over: {failed}"
        );
        assert!(
            calls
                .iter()
                .any(|call| matches!(call, crate::delivery::tests_support::Call::Notify(_, _))),
            "and it is raised where the person is looking: {calls:?}"
        );
        assert!(
            !calls
                .iter()
                .any(|call| matches!(call, crate::delivery::tests_support::Call::Insert(_, _))),
            "nothing was delivered: {calls:?}"
        );
    }

    #[test]
    fn a_hold_with_no_recogniser_at_all_is_announced_the_same_way() {
        // `[stt] engine` misconfigured: the take is on disk and named, and the
        // person has to be told, because there is no reply to tell.
        let (lines, calls) = a_hold_with_recognition(
            "ptt-recognition-absent",
            Err("recognition unavailable: no model is configured".to_string()),
        );
        let failed = lines
            .iter()
            .find(|line| line.contains("the take failed"))
            .unwrap_or_else(|| panic!("the failure is recorded: {lines:?}"));
        assert!(
            failed.contains("no model is configured"),
            "and it names what to fix: {failed}"
        );
        assert!(
            failed.contains(".wav"),
            "and where the take is, since it was kept: {failed}"
        );
        assert_eq!(
            calls.len(),
            1,
            "one failure, one toast, and no delivery: {calls:?}"
        );
    }

    #[test]
    fn repeats_spread_over_time_keep_the_hold_alive_past_the_release_gap() {
        // The pure test in `src/ptt.rs` proves the arithmetic. This one proves
        // the daemon: a watcher on its own thread, repeats arriving four
        // hundred milliseconds apart, and a hold that survives a total span
        // twice the release gap because no single silence reached it.
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (mut runtime, clock) = runtime_with_clock(fake.clone(), false);
        let journal = std::sync::Arc::new(RecordingJournal::default());
        runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));
        let runtime = std::sync::Arc::new(runtime);
        let recorder = std::sync::Arc::new(tone_recorder("ptt-long-hold"));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let watcher = {
            let recorder = std::sync::Arc::clone(&recorder);
            let runtime = std::sync::Arc::clone(&runtime);
            let stop = std::sync::Arc::clone(&stop);
            thread::spawn(move || watch(recorder, runtime, stop))
        };

        answer(&request("ptt", PANE_1), &recorder, &runtime);
        // Five gaps of 400 ms: two seconds in all, twice the one-second
        // release gap, and not one of them long enough to be a release.
        for round in 1..=5 {
            clock.advance(400);
            answer(&request("ptt", PANE_1), &recorder, &runtime);
            assert!(
                matches!(
                    &*runtime.hold.lock().unwrap(),
                    crate::ptt::HoldState::Live(_)
                ),
                "the key is still down after {round} gaps of 400 ms"
            );
            assert_eq!(
                runtime.hold.lock().unwrap().hold().unwrap().pokes,
                round + 1,
                "and it is the same hold, counting every repeat, not a new one"
            );
            assert!(
                fake.calls().is_empty(),
                "and nothing has been delivered yet: {:?}",
                fake.calls()
            );
        }

        // Now the repeats stop.
        clock.advance(1_000);
        let calls = wait_for_calls(&fake, WITHIN);
        assert!(
            matches!(
                calls.first(),
                Some(crate::delivery::tests_support::Call::Insert(pane, _)) if pane == "w1:p1"
            ),
            "one take, delivered once the repeats stopped: {calls:?}"
        );
        let lines = wait_for_journal(&journal, "released", WITHIN);
        let released = lines
            .iter()
            .find(|line| line.contains("released"))
            .expect("checked above");
        assert!(
            released.contains("2000 ms") && released.contains("6 repeats"),
            "the hold lasted the whole span and counted every repeat: {released}"
        );
        assert!(
            !lines.iter().any(|line| line.contains("too short")),
            "and no gap inside it was ever taken for a release: {lines:?}"
        );
        assert_eq!(
            calls.len(),
            1,
            "one hold, one take, one delivery: {calls:?}"
        );
        wait_for_idle(&runtime);

        stop.store(true, Ordering::SeqCst);
        runtime.clock.wake();
        clock.advance(1);
        watcher.join().unwrap();
    }

    #[test]
    fn every_ptt_line_names_what_happened_and_what_to_do() {
        let lines = vec![
            too_short_line("w1:p1", 120, 300),
            kept_on_shutdown_line("w1:p1", "/takes/1789-1-2.wav"),
            shutdown_lost_line("w1:p1", "the device went away"),
        ];
        for line in lines {
            assert!(!line.is_empty());
            assert!(line.contains("w1:p1"), "names the pane: {line}");
        }
        assert!(
            too_short_line("w1:p1", 120, 300).contains("120"),
            "a tap names its own length, so the minimum can be judged"
        );
        assert!(
            kept_on_shutdown_line("w1:p1", "/takes/1789-1-2.wav").contains("/takes/1789-1-2.wav"),
            "a kept take names where it is, or it is lost in practice"
        );
    }

    #[test]
    fn a_tap_raises_a_toast_so_it_is_not_mistaken_for_a_broken_plugin() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (mut runtime, clock) = runtime_with_clock(fake.clone(), false);
        // `runtime_with` builds with toasts off; this case is about them being on.
        runtime.delivery_settings.toasts = true;
        let runtime = std::sync::Arc::new(runtime);
        let recorder = std::sync::Arc::new(tone_recorder("ptt-tap-toast"));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let watcher = {
            let recorder = std::sync::Arc::clone(&recorder);
            let runtime = std::sync::Arc::clone(&runtime);
            let stop = std::sync::Arc::clone(&stop);
            thread::spawn(move || watch(recorder, runtime, stop))
        };

        answer(&request("ptt", PANE_1), &recorder, &runtime);
        clock.advance(1_000);
        let calls = wait_for_calls(&fake, std::time::Duration::from_secs(5));

        assert!(
            calls
                .iter()
                .any(|call| matches!(call, crate::delivery::tests_support::Call::Notify(_, _))),
            "a tap is announced, or it is indistinguishable from a broken plugin: {calls:?}"
        );
        assert!(
            !calls
                .iter()
                .any(|call| matches!(call, crate::delivery::tests_support::Call::Insert(_, _))),
            "and it delivers nothing: {calls:?}"
        );

        stop.store(true, Ordering::SeqCst);
        runtime.clock.wake();
        clock.advance(1);
        watcher.join().unwrap();
    }

    #[test]
    fn a_tap_with_toasts_off_still_writes_the_journal_line() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (mut runtime, clock) = runtime_with_clock(fake.clone(), false);
        // Toasts off is the default this helper builds; stated rather than
        // implied, because the whole point of the test is that key's value.
        runtime.delivery_settings.toasts = false;
        let journal = std::sync::Arc::new(RecordingJournal::default());
        runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));
        let runtime = std::sync::Arc::new(runtime);
        let recorder = std::sync::Arc::new(tone_recorder("ptt-tap-quiet"));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let watcher = {
            let recorder = std::sync::Arc::clone(&recorder);
            let runtime = std::sync::Arc::clone(&runtime);
            let stop = std::sync::Arc::clone(&stop);
            thread::spawn(move || watch(recorder, runtime, stop))
        };

        answer(&request("ptt", PANE_1), &recorder, &runtime);
        clock.advance(1_000);
        // The line is what this test is about: waiting for it is what proves
        // `[ui] toasts` decides interruption and never whether a failure is
        // recorded at all.
        wait_for_journal(&journal, "too short", WITHIN);
        wait_for_idle(&runtime);

        assert!(
            fake.calls().is_empty(),
            "no toast when toasts are off: {:?}",
            fake.calls()
        );

        stop.store(true, Ordering::SeqCst);
        runtime.clock.wake();
        clock.advance(1);
        watcher.join().unwrap();
    }
    #[test]
    fn a_repeat_is_served_fast_enough_to_sustain_twelve_a_second() {
        let runtime = fake_runtime("a transcript");
        let recorder = tone_recorder("ptt-rate");
        let request = request("ptt", PANE_1);
        answer(&request, &recorder, &runtime);
        let started = std::time::Instant::now();
        let repeats = 120;
        for _ in 0..repeats {
            answer(&request, &recorder, &runtime);
        }
        let each = started.elapsed() / repeats;
        // Twelve a second is one every ~83 ms. A bound of 8 ms is an order of
        // magnitude of headroom and still fails loudly if a repeat ever starts
        // doing real work — a file write, an allocation that grows with the hold.
        assert!(
            each < std::time::Duration::from_millis(8),
            "a repeat took {each:?}; twelve a second needs one every 83 ms"
        );
        eprintln!("repeat served in {each:?}");
    }

    #[test]
    fn a_hold_publishes_recording_with_the_pane_and_the_tab_it_was_pinned_to() {
        let (runtime, _clock) = fake_runtime_with_clock("a transcript");
        let recorder = tone_recorder("activity-recording");
        answer(
            &request("ptt", br#"{"focused_pane_id":"w1:p1","tab_id":"w1:t1"}"#),
            &recorder,
            &runtime,
        );
        let activity = runtime.activity.lock().unwrap();
        match &*activity {
            Activity::Recording { target, tab, .. } => {
                assert_eq!(target, "w1:p1");
                assert_eq!(tab.as_deref(), Some("w1:t1"));
            }
            other => panic!("expected Recording, got {other:?}"),
        }
    }

    #[test]
    fn a_toggle_take_publishes_the_same_states_as_a_hold() {
        // dictate's first half publishes Recording; its second half runs the
        // same pipeline, so the stages come from the same code.
        let (runtime, _clock) = fake_runtime_with_clock("a transcript");
        let recorder = tone_recorder("activity-toggle");
        let request = request(
            "dictate",
            br#"{"focused_pane_id":"w1:p2","tab_id":"w1:t2"}"#,
        );
        answer(&request, &recorder, &runtime);
        assert!(matches!(
            &*runtime.activity.lock().unwrap(),
            Activity::Recording { .. }
        ));
        answer(&request, &recorder, &runtime);
        assert!(
            matches!(&*runtime.activity.lock().unwrap(), Activity::Idle),
            "a finished take publishes Idle, or the token never lapses"
        );
    }

    /// A hold driven from a pane that sits in a named tab.
    const PANE_1_IN_TAB: &[u8] = br#"{"focused_pane_id":"w1:p1","tab_id":"w1:t1"}"#;

    #[test]
    fn a_take_in_recognition_says_transcribing_and_still_names_the_tab_it_began_in() {
        // The only place a `Working` value is read while it is the live one.
        // The tab in it did not come from the request: it went into the
        // recorder when the hold began and came back out on the `Take`, which
        // is the whole path the tab bar depends on.
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let pipeline = a_take_in_the_pipeline_from("activity-transcr", &fake, PANE_1_IN_TAB);
        match activity_of(&pipeline.runtime) {
            Activity::Working {
                target, tab, stage, ..
            } => {
                assert_eq!(target, "w1:p1");
                assert_eq!(
                    tab.as_deref(),
                    Some("w1:t1"),
                    "a take that lost its tab paints no tab bar at all"
                );
                assert_eq!(stage, Stage::Transcribing);
            }
            other => panic!("expected Working while the recogniser runs, got {other:?}"),
        }
        pipeline.finish();
    }

    #[test]
    fn a_take_in_the_rewrite_step_says_fixing_and_names_the_tab_the_toggle_pinned() {
        // FIX had a string and an enum variant and nothing joining them: no
        // test ever reached the rewrite step, so `Stage::Fixing` was never
        // proved reachable at all. It is reached here through the toggle, which
        // also proves the tab the toggle read off the invocation reaches the
        // take.
        let gate = std::sync::Arc::new(crate::gate::Gate::default());
        let (mut runtime, _clock) = fake_runtime_with_clock("fix the worklog entry");
        runtime.rewrite = crate::rewrite::Resolution::Engine(Box::new(
            crate::rewrite::tests_support::BlockingFake {
                gate: std::sync::Arc::clone(&gate),
                text: "Fix the worklog entry.".to_string(),
            },
        ));
        // Otherwise a transcript this plain never reaches the engine.
        runtime.skip_if_plain = false;
        let runtime = std::sync::Arc::new(runtime);
        let recorder = std::sync::Arc::new(tone_recorder("activity-fixing"));
        let request = request(
            "dictate",
            br#"{"focused_pane_id":"w1:p2","tab_id":"w1:t2"}"#,
        );

        answer(&request, &recorder, &runtime);
        match activity_of(&runtime) {
            Activity::Recording { target, tab, .. } => {
                assert_eq!(target, "w1:p2");
                assert_eq!(
                    tab.as_deref(),
                    Some("w1:t2"),
                    "the toggle reads the tab off the invocation it was given"
                );
            }
            other => panic!("expected Recording after the first keypress, got {other:?}"),
        }

        // The second keypress runs the pipeline, which stops inside the rewrite
        // engine until the gate is opened.
        let second = {
            let recorder = std::sync::Arc::clone(&recorder);
            let runtime = std::sync::Arc::clone(&runtime);
            thread::spawn(move || answer(&request, &recorder, &runtime).0)
        };
        gate.wait_until_entered();
        match activity_of(&runtime) {
            Activity::Working {
                target, tab, stage, ..
            } => {
                assert_eq!(target, "w1:p2");
                assert_eq!(tab.as_deref(), Some("w1:t2"));
                assert_eq!(
                    stage,
                    Stage::Fixing,
                    "the rewrite step is the one moment the indicator says FIX"
                );
            }
            other => panic!("expected Working while the rewrite engine runs, got {other:?}"),
        }
        // And the string that state is drawn as is the one the indicator has.
        assert_eq!(
            crate::indicator::label(
                &crate::indicator::State::Fixing { elapsed_ms: 0 },
                crate::indicator::Look::Text
            ),
            "FIX 0:00"
        );
        gate.open();
        second.join().expect("the second keypress ended badly");
        assert_eq!(activity_of(&runtime), Activity::Idle);
    }

    /// What the drawing thread would read right now.
    fn activity_of(runtime: &Runtime) -> Activity {
        runtime.activity.lock().unwrap().clone()
    }

    #[test]
    fn a_tap_too_short_to_be_a_hold_leaves_the_indicator_saying_nothing_is_recording() {
        // The sharpest of the four. A tap runs no pipeline at all, so nothing
        // downstream can publish the end of it: if the one line in
        // `discard_take` goes, the indicator says REC for the rest of the
        // daemon's life, on a keypress that produced no take.
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (mut runtime, clock) = runtime_with_clock(fake.clone(), false);
        let journal = std::sync::Arc::new(RecordingJournal::default());
        runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));
        let runtime = std::sync::Arc::new(runtime);
        let recorder = std::sync::Arc::new(tone_recorder("activity-tap"));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let watcher = {
            let recorder = std::sync::Arc::clone(&recorder);
            let runtime = std::sync::Arc::clone(&runtime);
            let stop = std::sync::Arc::clone(&stop);
            thread::spawn(move || watch(recorder, runtime, stop))
        };

        answer(&request("ptt", PANE_1), &recorder, &runtime);
        assert!(
            matches!(activity_of(&runtime), Activity::Recording { .. }),
            "the keypress published Recording, or this test proves nothing"
        );
        // One repeat and nothing more: held for 0 ms, far under the minimum.
        clock.advance(1_000);
        wait_for_journal(&journal, "too short", WITHIN);
        // The hold going idle is the watcher having finished with the tap, and
        // `finish_ending` runs after `discard_take`: no test here sleeps.
        wait_for_idle(&runtime);
        assert_eq!(
            activity_of(&runtime),
            Activity::Idle,
            "a tap is a take that ended before it began"
        );

        stop.store(true, Ordering::SeqCst);
        runtime.clock.wake();
        clock.advance(1);
        watcher.join().unwrap();
    }

    #[test]
    fn a_hold_whose_device_went_away_leaves_the_indicator_saying_nothing_is_recording() {
        // `end_take`'s failing half: there is no take, so nothing downstream
        // publishes the end of this one either.
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (mut runtime, clock) = runtime_with_clock(fake.clone(), false);
        let journal = std::sync::Arc::new(RecordingJournal::default());
        runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));
        let runtime = std::sync::Arc::new(runtime);
        let recorder = std::sync::Arc::new(losing_recorder("activity-lost"));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let watcher = {
            let recorder = std::sync::Arc::clone(&recorder);
            let runtime = std::sync::Arc::clone(&runtime);
            let stop = std::sync::Arc::clone(&stop);
            thread::spawn(move || watch(recorder, runtime, stop))
        };

        answer(&request("ptt", PANE_1), &recorder, &runtime);
        assert!(matches!(activity_of(&runtime), Activity::Recording { .. }));
        clock.advance(400);
        answer(&request("ptt", PANE_1), &recorder, &runtime);
        clock.advance(1_000);
        wait_for_journal(&journal, "the device went away", WITHIN);
        wait_for_idle(&runtime);
        assert_eq!(
            activity_of(&runtime),
            Activity::Idle,
            "a take whose device went away is still a take that ended"
        );

        stop.store(true, Ordering::SeqCst);
        runtime.clock.wake();
        clock.advance(1);
        watcher.join().unwrap();
    }

    #[test]
    fn a_daemon_stopped_with_a_key_still_down_leaves_the_indicator_idle() {
        // The drawing thread is joined after the watcher, so its last look must
        // not find a take still running: a decoration it then held would be put
        // back by nothing.
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (runtime, clock) = runtime_with_clock(fake.clone(), false);
        let runtime = std::sync::Arc::new(runtime);
        let recorder = std::sync::Arc::new(tone_recorder("activity-shutdown"));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let watcher = {
            let recorder = std::sync::Arc::clone(&recorder);
            let runtime = std::sync::Arc::clone(&runtime);
            let stop = std::sync::Arc::clone(&stop);
            thread::spawn(move || watch(recorder, runtime, stop))
        };

        answer(&request("ptt", PANE_1), &recorder, &runtime);
        assert!(matches!(activity_of(&runtime), Activity::Recording { .. }));
        // The key is still down — no release, no deadline — and the daemon
        // stops anyway.
        stop.store(true, Ordering::SeqCst);
        runtime.clock.wake();
        clock.advance(1);
        watcher.join().unwrap();
        assert_eq!(
            activity_of(&runtime),
            Activity::Idle,
            "abandoned is one of the ways a take ends"
        );
    }

    #[test]
    fn a_toggle_whose_take_could_not_be_stopped_leaves_the_indicator_idle() {
        // `dictate`'s `AlreadyRunning` arm with a recorder that refuses the
        // take. The take is silence, so stopping it fails, and the second
        // keypress reaches neither the pipeline nor anything else that
        // publishes an end.
        let runtime = fake_runtime_with_clock("unused").0;
        let recorder = silent_recorder();
        let request = request("dictate", br#"{"focused_pane_id":"w1:p2"}"#);
        answer(&request, &recorder, &runtime);
        assert!(matches!(activity_of(&runtime), Activity::Recording { .. }));
        let (reply, _) = answer(&request, &recorder, &runtime);
        assert!(
            matches!(&reply, Reply::Error(text) if text.contains("dB")),
            "the silent take is refused, which is what puts this on the failing arm: {reply:?}"
        );
        assert_eq!(
            activity_of(&runtime),
            Activity::Idle,
            "a take the recorder would not give up is still a take that ended"
        );
        assert!(
            runtime.dictating.lock().unwrap().is_none(),
            "a refused stop still ends the pipeline claim"
        );
    }

    #[test]
    fn a_take_that_fails_still_ends_at_idle() {
        // A recognition failure must not leave the indicator saying TRANSCR
        // forever: the token would go on being renewed by a thread that thinks
        // work is in progress, and the tab would stay decorated.
        let mut runtime = fake_runtime_with_clock("unused").0;
        runtime.recognition = Err("no engine".to_string());
        let runtime = std::sync::Arc::new(runtime);
        let recorder = tone_recorder("activity-failed");
        let request = request(
            "dictate",
            br#"{"focused_pane_id":"w1:p3","tab_id":"w1:t3"}"#,
        );
        answer(&request, &recorder, &runtime);
        answer(&request, &recorder, &runtime);
        let activity = runtime.activity.lock().unwrap().clone();
        assert!(
            matches!(activity, Activity::Idle),
            "a take that failed is still a take that ended: {activity:?}"
        );
    }

    /// Two `dictate` presses through a real listener and the real client: the
    /// first begins a take, the second ends it and is answered with what the
    /// pipeline produced. The daemon side is `serve_one`, the function the
    /// daemon's accept loop calls for every connection.
    fn two_presses_over_a_socket(
        tag: &str,
        runtime: Runtime,
    ) -> (crate::client::Outcome, crate::client::Outcome) {
        let address = crate::transport::tests_support::probe_address(tag);
        let listener = crate::transport::listen(&address).expect("listen");
        let recorder = std::sync::Arc::new(tone_recorder(tag));
        let runtime = std::sync::Arc::new(runtime);
        let server = {
            let address = address.clone();
            std::thread::spawn(move || {
                for _ in 0..2 {
                    let connection = listener.accept().expect("accept");
                    let stop = AtomicBool::new(false);
                    super::serve_one(connection, &stop, &address, &recorder, &runtime)
                        .expect("serve one connection");
                }
            })
        };
        let context = br#"{"focused_pane_id":"w1:p2","focused_pane_agent":"claude"}"#.to_vec();
        let first =
            crate::client::send_to(&address, "dictate", Some("dictate".into()), context.clone());
        let second = crate::client::send_to(&address, "dictate", Some("dictate".into()), context);
        server.join().expect("the server thread");
        (first, second)
    }

    /// The path a failure reply ends with: "... the take is kept at <path>".
    fn kept_path(message: &str) -> &str {
        message
            .rsplit("the take is kept at ")
            .next()
            .expect("the reply names the kept take")
    }

    #[test]
    fn ac2_a_two_line_transcript_leaves_the_target_and_the_level_in_the_client_output() {
        let runtime = fake_runtime("First sentence of the take.\nSecond sentence of the take.");
        let (first, second) = two_presses_over_a_socket("multiline-ac2", runtime);
        assert_eq!(first.code, 0, "{first:?}");
        assert_eq!(second.code, 0, "{second:?}");
        let message = second.message.expect("a success names where the take went");
        assert!(message.contains("delivered to w1:p2"), "got {message:?}");
        assert!(message.contains(" dB]"), "got {message:?}");
    }

    #[test]
    fn ac3_a_refusal_that_carries_an_example_delivers_the_example_and_the_kept_path() {
        let mut runtime = fake_runtime("unused");
        runtime.recognition = Err(crate::stt::EngineError::NotConfigured {
            engine: "command",
            key: "command",
            example: "command = [\"whisper-cli\", \"-f\", \"{audio}\"]",
        }
        .to_string());
        let (_, second) = two_presses_over_a_socket("multiline-ac3", runtime);
        assert_eq!(second.code, 1, "{second:?}");
        let message = second.message.expect("a failure says why");
        assert!(
            message.contains("For example:\n  command = [\"whisper-cli\""),
            "got {message:?}"
        );
        let path = kept_path(&message);
        assert!(std::path::Path::new(path).exists(), "kept at {path:?}");
        std::fs::remove_file(path).ok();
    }

    /// An engine whose failure carries the transcriber's standard error, which
    /// has two lines.
    struct TwoLineFailure;

    impl crate::stt::Engine for TwoLineFailure {
        fn transcribe(
            &self,
            _audio: &std::path::Path,
            _bias: &str,
        ) -> Result<String, crate::stt::EngineError> {
            Err(crate::stt::EngineError::Command(
                crate::stt::command::CommandError::Failed {
                    program: "whisper-cli".into(),
                    code: "exit status: 1".into(),
                    stderr: "model not found\nrun `whisper-cli --help`".into(),
                },
            ))
        }
    }

    #[test]
    fn ac4_a_transcriber_that_fails_on_two_lines_shows_both_and_the_kept_path() {
        let mut runtime = fake_runtime("unused");
        runtime.recognition = Ok(Box::new(TwoLineFailure));
        let (_, second) = two_presses_over_a_socket("multiline-ac4", runtime);
        assert_eq!(second.code, 1, "{second:?}");
        let message = second.message.expect("a failure says why");
        assert!(
            message.contains("model not found\nrun `whisper-cli --help`"),
            "got {message:?}"
        );
        let path = kept_path(&message);
        assert!(std::path::Path::new(path).exists(), "kept at {path:?}");
        std::fs::remove_file(path).ok();
    }

    /// The same failure as above through the real command engine and a real
    /// process, so the standard error is read, trimmed and cut the way a
    /// transcriber's would be.
    #[cfg(unix)]
    #[test]
    fn ac4_a_real_transcriber_that_writes_two_lines_to_standard_error_shows_both() {
        let mut runtime = fake_runtime("unused");
        runtime.recognition = Ok(Box::new(crate::stt::command::CommandEngine::new(
            vec![
                "sh".into(),
                "-c".into(),
                "printf 'model not found\\nrun whisper-cli --help\\n' >&2; exit 1".into(),
            ],
            None,
            "en".into(),
        )));
        let (_, second) = two_presses_over_a_socket("multiline-ac4-real", runtime);
        assert_eq!(second.code, 1, "{second:?}");
        let message = second.message.expect("a failure says why");
        assert!(
            message.contains("model not found\nrun whisper-cli --help"),
            "got {message:?}"
        );
        let path = kept_path(&message);
        assert!(std::path::Path::new(path).exists(), "kept at {path:?}");
        std::fs::remove_file(path).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_delivery_that_times_out_on_dictate_is_journaled_and_names_herdr_not_the_daemon() {
        let binary = crate::delivery::tests_support::herdr_that_hangs_on("toggle-hang", &["pane"]);
        let (mut runtime, journal) =
            runtime_reading_back(crate::delivery::tests_support::FakeDeliverer::ok(), false);
        runtime.deliverer = std::sync::Arc::new(
            crate::delivery::HerdrDeliverer::with_binary(binary.clone())
                .with_bound(std::time::Duration::from_millis(200)),
        );
        let recorder = tone_recorder("toggle-hang");
        let request = dictate_request();
        answer(&request, &recorder, &runtime);
        let (reply, _) = answer(&request, &recorder, &runtime);
        let message = match reply {
            Reply::Error(message) => message,
            other => panic!("a wedged herdr is an error reply, got {other:?}"),
        };
        assert!(message.contains(&binary), "names herdr: {message}");
        assert!(
            message.contains("did not answer within 200 milliseconds"),
            "{message}"
        );
        assert!(!message.contains("the daemon did not answer"), "{message}");
        let lines = journalled(&journal);
        assert!(
            lines.iter().any(|line| line.starts_with("delivery failed:")
                && line.contains("did not answer within 200 milliseconds")),
            "the delivery-failed line is written: {lines:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_transcriber_that_times_out_on_dictate_names_the_program_not_the_daemon() {
        let mut runtime = fake_runtime("unused");
        runtime.recognition = Ok(Box::new(
            crate::stt::command::CommandEngine::new(
                vec!["sh".into(), "-c".into(), "sleep 30".into()],
                None,
                "en".into(),
            )
            .with_bound(std::time::Duration::from_millis(200)),
        ));
        let (_, second) = two_presses_over_a_socket("transcriber-timeout", runtime);
        assert_eq!(second.code, 1, "{second:?}");
        let message = second.message.expect("a failure says why");
        assert!(
            message.contains("\"sh\" did not finish within 200 milliseconds"),
            "{message}"
        );
        assert!(message.contains("command_timeout_seconds"), "{message}");
        assert!(!message.contains("the daemon did not answer"), "{message}");
        let path = kept_path(&message);
        assert!(
            std::path::Path::new(path).exists(),
            "the take is kept at {path:?}"
        );
        std::fs::remove_file(path).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_rewrite_that_times_out_delivers_the_transcript_and_says_which_program() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (mut runtime, journal) = runtime_reading_back(fake.clone(), false);
        runtime.rewrite = crate::rewrite::Resolution::Engine(Box::new(
            crate::rewrite::command::CommandEngine::new(vec![
                "sh".into(),
                "-c".into(),
                "sleep 30".into(),
            ])
            .with_bound(std::time::Duration::from_millis(200)),
        ));
        runtime.skip_if_plain = false;
        let recorder = tone_recorder("rewrite-timeout");
        let request = dictate_request();
        answer(&request, &recorder, &runtime);
        answer(&request, &recorder, &runtime);
        assert!(
            fake.calls().iter().any(|call| matches!(
                call,
                crate::delivery::tests_support::Call::Insert(_, text)
                    if text == "Fix the worklog entry"
            )),
            "the transcript is delivered without the rewrite engine: {:?}",
            fake.calls()
        );
        let lines = journalled(&journal);
        assert!(
            lines
                .iter()
                .any(|line| line.contains("\"sh\" did not finish within 200 milliseconds")),
            "{lines:?}"
        );
    }

    /// Returns the journal, how long the watcher took from the release to the
    /// hold being idle again, and whether a following `ptt` was accepted.
    #[cfg(unix)]
    fn a_hold_over_a_wedged_herdr(
        tag: &str,
        wedged: &[&str],
        notify_bound: std::time::Duration,
    ) -> (Vec<String>, std::time::Duration, bool) {
        let binary = crate::delivery::tests_support::herdr_that_hangs_on(tag, wedged);
        let (mut runtime, clock) =
            runtime_with_clock(crate::delivery::tests_support::FakeDeliverer::ok(), false);
        runtime.deliverer = std::sync::Arc::new(NotifyBoundDeliverer {
            calls: crate::delivery::HerdrDeliverer::with_binary(binary.clone())
                .with_bound(std::time::Duration::from_millis(200)),
            notify: crate::delivery::HerdrDeliverer::with_binary(binary).with_bound(notify_bound),
        });
        runtime.delivery_settings.toasts = true;
        let journal = std::sync::Arc::new(RecordingJournal::default());
        runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));
        let runtime = std::sync::Arc::new(runtime);
        let recorder = std::sync::Arc::new(tone_recorder(tag));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let watcher = {
            let recorder = std::sync::Arc::clone(&recorder);
            let runtime = std::sync::Arc::clone(&runtime);
            let stop = std::sync::Arc::clone(&stop);
            thread::spawn(move || watch(recorder, runtime, stop))
        };

        answer(&request("ptt", PANE_1), &recorder, &runtime);
        clock.advance(400);
        answer(&request("ptt", PANE_1), &recorder, &runtime);
        let released = std::time::Instant::now();
        clock.advance(1_000);

        wait_for_journal(&journal, "delivery failed", WITHIN);
        wait_for_idle(&runtime);
        let took = released.elapsed();

        // The hold is over, so a press starts a new one rather than being
        // refused with "still being transcribed".
        let (reply, _) = answer(&request("ptt", PANE_1), &recorder, &runtime);
        let accepted = !matches!(
            &reply,
            Reply::Error(message) if message.contains("still being transcribed")
        );

        stop.store(true, Ordering::SeqCst);
        runtime.clock.wake();
        clock.advance(1);
        watcher.join().unwrap();
        let lines = journal.0.lock().unwrap().clone();
        (lines, took, accepted)
    }

    #[cfg(unix)]
    #[test]
    fn a_hold_whose_delivery_times_out_ends_and_is_reported_once_naming_herdr() {
        let (lines, took, accepted) =
            a_hold_over_a_wedged_herdr("hold-hang", &["pane"], crate::delivery::BOUND);
        let failures: Vec<&String> = lines
            .iter()
            .filter(|line| line.starts_with("delivery failed:"))
            .collect();
        assert_eq!(failures.len(), 1, "one failure, one line: {lines:?}");
        assert!(
            failures[0].contains("did not answer within 200 milliseconds"),
            "{}",
            failures[0]
        );
        assert!(accepted, "the next press is not refused");
        assert!(took < std::time::Duration::from_secs(5), "took {took:?}");
        assert!(
            !lines.iter().any(|line| line.starts_with("toast failed:")),
            "only the delivery was wedged, so the toast went out: {lines:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_hold_over_a_herdr_that_answers_nothing_still_ends_within_two_bounds() {
        let (lines, took, accepted) = a_hold_over_a_wedged_herdr(
            "hold-hang-all",
            &["*"],
            std::time::Duration::from_millis(200),
        );
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("delivery failed:")),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|line| line.starts_with("toast failed:")
                && line.contains("did not answer within 200 milliseconds")),
            "the toast goes through the same herdr and its failure is journaled: {lines:?}"
        );
        assert!(accepted, "the next press is not refused");
        assert!(took < std::time::Duration::from_secs(5), "took {took:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_configuration_directory_that_cannot_be_entered_is_not_taken_for_an_absent_file() {
        use std::os::unix::fs::PermissionsExt;
        let (recorder, _) = recording_recorder();
        let runtime = fake_runtime("x");
        runtime.running.lock().unwrap().audio.input = "Kept".to_string();
        let dir = config_dir("no-entry", Some("[audio]\ninput = \"Other\"\n"));
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o600)).unwrap();
        let reply = reload_from(Some(&dir), &recorder, &runtime);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(reply, Reply::Error(_)), "{reply:?}");
        assert_eq!(runtime.running.lock().unwrap().audio.input, "Kept");
    }

    #[test]
    fn each_section_that_differs_alone_is_the_one_named() {
        let running = crate::config::Config::default();
        type Change = fn(&mut crate::config::Config);
        let cases: [(&str, Change); 8] = [
            ("stt", |c| c.stt.language = "ru".to_string()),
            ("rewrite", |c| c.rewrite.agent = "other".to_string()),
            ("ui", |c| c.ui.toasts = !c.ui.toasts),
            ("delivery", |c| c.delivery.submit = !c.delivery.submit),
            ("preview", |c| c.preview.enabled = !c.preview.enabled),
            ("context", |c| c.context.file_names += 1),
            ("ptt", |c| c.ptt.release_ms += 1),
            ("record", |c| c.record.transcripts = !c.record.transcripts),
        ];
        for (name, change) in cases {
            let mut loaded = running.clone();
            change(&mut loaded);
            let plan = plan_reload(&running, &loaded);
            assert_eq!(plan.audio, None, "{name}");
            assert_eq!(plan.restart, vec![name], "only {name} differs");
        }
    }

    #[test]
    fn a_recorder_that_is_gone_is_an_error_and_the_running_configuration_is_unchanged() {
        let recorder = Recorder::spawn(
            || -> Box<dyn crate::capture::Source> { panic!("the source could not be made") },
            crate::config::Audio::default(),
            std::env::temp_dir().join(format!("daemon-gone-takes-{}", std::process::id())),
        );
        let runtime = fake_runtime("x");
        let dir = config_dir("gone", Some("[audio]\ninput = \"New\"\n"));
        let mut reply = Reply::Ok(String::new());
        for _ in 0..200 {
            reply = reload_from(Some(&dir), &recorder, &runtime);
            if matches!(reply, Reply::Error(_)) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let Reply::Error(said) = reply else {
            panic!("a recorder that is gone must be an error");
        };
        assert!(said.contains("recorder thread is gone"), "{said}");
        assert!(said.contains("Restart herdr"), "{said}");
        assert_eq!(runtime.running.lock().unwrap().audio.input, "");
    }

    #[test]
    fn a_request_that_carries_no_context_by_design_is_not_noted_as_lacking_one() {
        // `doctor` sends `ping` and a popup sends `reload`; neither is run from a
        // keybinding, so a note about a missing pane would read as a fault.
        assert!(!wants_context_note("ping"));
        assert!(!wants_context_note("reload"));
        for command in ["dictate", "ptt", "cancel"] {
            assert!(wants_context_note(command), "{command}");
        }
    }

    // --- live preview

    fn preview_keys(poll_ms: u64) -> crate::config::Preview {
        crate::config::Preview {
            enabled: true,
            poll_ms,
            tail_ms: 10_000,
            overlap_ms: 1_000,
        }
    }

    /// A runtime with the live preview switched on: the given engine, keys and
    /// a preview clock the test moves by hand, sharing the journal the test
    /// reads.
    fn with_preview(
        runtime: &mut Runtime,
        engine: std::sync::Arc<dyn crate::stt::SamplesEngine>,
        keys: crate::config::Preview,
        journal: &std::sync::Arc<RecordingJournal>,
    ) -> std::sync::Arc<crate::ptt::tests_support::TestClock> {
        let clock = std::sync::Arc::new(crate::ptt::tests_support::TestClock::default());
        runtime.preview.keys = keys;
        runtime.preview.engine = Some(engine);
        runtime.preview.clock =
            std::sync::Arc::clone(&clock) as std::sync::Arc<dyn crate::ptt::Clock>;
        runtime.preview.journal = std::sync::Arc::new(TestJournal(std::sync::Arc::clone(journal)));
        clock
    }

    fn fed_recorder(tag: &str, feed: &crate::capture::tests_support::Feed) -> Recorder {
        let feed = feed.clone();
        Recorder::spawn(
            move || Box::new(crate::capture::tests_support::FedSource(feed)),
            crate::config::Audio::default(),
            takes_dir(tag),
        )
    }

    fn wait_for_preview_calls(
        calls: &std::sync::Arc<std::sync::Mutex<Vec<crate::stt::tests_support::PreviewCall>>>,
        count: usize,
    ) -> Vec<crate::stt::tests_support::PreviewCall> {
        let deadline = std::time::Instant::now() + WITHIN;
        loop {
            let seen = calls.lock().unwrap().clone();
            if seen.len() >= count {
                return seen;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "expected {count} preview calls, got {seen:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    fn wait_until_ready(what: &str, mut ready: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + WITHIN;
        while !ready() {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {what}"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    fn wait_preview_parked(clock: &crate::ptt::tests_support::TestClock, waits: u64) {
        wait_until_ready("the preview poller to park", || clock.waits() >= waits);
    }

    fn watcher_for(
        recorder: std::sync::Arc<Recorder>,
        runtime: std::sync::Arc<Runtime>,
        stop: std::sync::Arc<AtomicBool>,
    ) -> thread::JoinHandle<()> {
        thread::spawn(move || watch(recorder, runtime, stop))
    }

    fn stop_watcher(
        stop: &std::sync::Arc<AtomicBool>,
        runtime: &Runtime,
        clock: &crate::ptt::tests_support::TestClock,
        watcher: thread::JoinHandle<()>,
    ) {
        stop.store(true, Ordering::SeqCst);
        runtime.clock.wake();
        clock.advance(1);
        watcher.join().expect("the watcher ends");
    }

    #[test]
    fn a_hold_polls_paints_and_commits_through_the_preview_poller() {
        // P1, P2, P3 and P4 through the daemon's hold path: the poller starts
        // when the hold goes live, polls the growing tail, commits a repeated
        // sentence, prompts with it next, and publishes committed plus tail.
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (mut runtime, clock) = runtime_with_clock(fake.clone(), false);
        let journal = std::sync::Arc::new(RecordingJournal::default());
        runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));
        let (engine, calls) = crate::stt::tests_support::ScriptedSamples::new(&[
            Ok("spawn worker tasks in parallel."),
            Ok("spawn worker tasks in parallel."),
            Ok("in parallel. next"),
            Ok("in parallel. next"),
        ]);
        let preview_clock = with_preview(
            &mut runtime,
            std::sync::Arc::new(engine),
            preview_keys(100),
            &journal,
        );
        let runtime = std::sync::Arc::new(runtime);
        let feed = crate::capture::tests_support::Feed::default();
        let recorder = std::sync::Arc::new(fed_recorder("preview-hold", &feed));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let watcher = watcher_for(
            std::sync::Arc::clone(&recorder),
            std::sync::Arc::clone(&runtime),
            std::sync::Arc::clone(&stop),
        );

        answer(&request("ptt", PANE_1), &recorder, &runtime);
        wait_preview_parked(&preview_clock, 1);
        feed.push_tone(1.0);
        preview_clock.advance(100);
        wait_for_preview_calls(&calls, 1);
        wait_until_ready("the first display", || {
            runtime.preview.display.get() == "spawn worker tasks in parallel."
        });
        wait_preview_parked(&preview_clock, 2);

        feed.push_tone(1.0);
        preview_clock.advance(100);
        wait_for_preview_calls(&calls, 2);
        // The second identical partial committed the sentence; no third poll
        // is needed for the commit itself.
        wait_until_ready("the committed display", || {
            runtime.preview.display.get() == "spawn worker tasks in parallel."
        });
        wait_preview_parked(&preview_clock, 3);

        feed.push_tone(2.0);
        preview_clock.advance(100);
        wait_for_preview_calls(&calls, 3);
        wait_until_ready("the next display", || {
            runtime.preview.display.get() == "spawn worker tasks in parallel. next"
        });
        wait_preview_parked(&preview_clock, 4);
        preview_clock.advance(100);
        let seen = wait_for_preview_calls(&calls, 4);
        wait_preview_parked(&preview_clock, 5);

        // P1: a 4 s hold was polled four times, each request no longer than
        // the take had recorded when it was made.
        assert!(seen.len() >= 3, "{seen:?}");
        assert_eq!(seen[0].samples, 16_000);
        assert_eq!(seen[1].samples, 32_000);
        assert_eq!(seen[2].samples, 48_000);
        for call in seen.iter().take(3) {
            assert!(call.samples <= 64_000);
        }
        // P2: empty first prompt, committed text after the commit.
        assert_eq!(seen[0].prompt, "");
        assert_eq!(seen[1].prompt, "");
        assert_eq!(seen[2].prompt, "spawn worker tasks in parallel.");
        assert_eq!(seen[3].prompt, "spawn worker tasks in parallel.");
        // P3: committed values seen as prompts form a chain of prefixes.
        let prompts: Vec<&str> = seen.iter().map(|c| c.prompt.as_str()).collect();
        for pair in prompts.windows(2) {
            assert!(pair[1].starts_with(pair[0]), "{prompts:?}");
        }

        // Release the hold: the take ends, the final transcript is delivered.
        clock.advance(400);
        answer(&request("ptt", PANE_1), &recorder, &runtime);
        clock.advance(1_000);
        let delivered = wait_for_calls(&fake, WITHIN);
        wait_for_idle(&runtime);
        assert!(
            delivered.iter().any(|call| matches!(
                call,
                crate::delivery::tests_support::Call::Insert(pane, text)
                    if pane == "w1:p1" && text == "Fix the worklog entry"
            )),
            "{delivered:?}"
        );
        // No preview call starts after the take ends.
        preview_clock.advance(1_000);
        assert_eq!(
            calls.lock().unwrap().len(),
            seen.len(),
            "a preview call started after end_take"
        );
        stop_watcher(&stop, &runtime, &clock, watcher);
    }

    #[test]
    fn a_preview_error_keeps_the_display_is_journalled_once_and_the_take_delivers() {
        // P8 through the hold path: errors leave the last display text alone,
        // the poller recovers, the journal names the failure once per take,
        // and the final transcript still lands.
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (mut runtime, clock) = runtime_with_clock(fake.clone(), false);
        let journal = std::sync::Arc::new(RecordingJournal::default());
        runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));
        let (engine, calls) = crate::stt::tests_support::ScriptedSamples::new(&[
            Ok("first words."),
            Err("the endpoint refused"),
            Err("the endpoint refused again"),
            Ok("first words. second"),
        ]);
        let preview_clock = with_preview(
            &mut runtime,
            std::sync::Arc::new(engine),
            preview_keys(100),
            &journal,
        );
        let runtime = std::sync::Arc::new(runtime);
        let feed = crate::capture::tests_support::Feed::default();
        let recorder = std::sync::Arc::new(fed_recorder("preview-errors", &feed));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let watcher = watcher_for(
            std::sync::Arc::clone(&recorder),
            std::sync::Arc::clone(&runtime),
            std::sync::Arc::clone(&stop),
        );

        answer(&request("ptt", PANE_1), &recorder, &runtime);
        wait_preview_parked(&preview_clock, 1);
        feed.push_tone(1.0);
        preview_clock.advance(100);
        wait_for_preview_calls(&calls, 1);
        wait_until_ready("the first display", || {
            runtime.preview.display.get() == "first words."
        });
        wait_preview_parked(&preview_clock, 2);

        preview_clock.advance(100);
        wait_for_preview_calls(&calls, 2);
        wait_for_journal(&journal, "preview failed:", WITHIN);
        assert_eq!(
            runtime.preview.display.get(),
            "first words.",
            "an error keeps the previous text"
        );
        wait_preview_parked(&preview_clock, 3);

        preview_clock.advance(100);
        wait_for_preview_calls(&calls, 3);
        wait_preview_parked(&preview_clock, 4);
        let failed_lines = journal
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|line| line.starts_with("preview failed:"))
            .count();
        assert_eq!(
            failed_lines,
            1,
            "one journal line per take: {:?}",
            journal.0.lock().unwrap()
        );

        preview_clock.advance(100);
        wait_for_preview_calls(&calls, 4);
        wait_until_ready("the recovered display", || {
            runtime.preview.display.get() == "first words. second"
        });

        clock.advance(400);
        answer(&request("ptt", PANE_1), &recorder, &runtime);
        clock.advance(1_000);
        let delivered = wait_for_calls(&fake, WITHIN);
        wait_for_idle(&runtime);
        assert!(
            delivered.iter().any(|call| matches!(
                call,
                crate::delivery::tests_support::Call::Insert(pane, _) if pane == "w1:p1"
            )),
            "{delivered:?}"
        );
        let failed_lines = journal
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|line| line.starts_with("preview failed:"))
            .count();
        assert_eq!(failed_lines, 1, "{:?}", journal.0.lock().unwrap());
        stop_watcher(&stop, &runtime, &clock, watcher);
    }

    #[test]
    fn ending_the_take_stops_the_poller_and_drops_the_answer_in_flight() {
        // P6 through the hold path: `end_take` asks the poller to stop and
        // joins it; the request that was in flight answers after the stop and
        // its text never reaches the display; nothing is delivered before the
        // join ends and no call starts afterwards.
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (mut runtime, clock) = runtime_with_clock(fake.clone(), false);
        let journal = std::sync::Arc::new(RecordingJournal::default());
        runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));
        let gate = std::sync::Arc::new(crate::gate::Gate::default());
        let (engine, calls) = crate::stt::tests_support::BlockingSamples::new(
            std::sync::Arc::clone(&gate),
            "late words",
        );
        let preview_clock = with_preview(
            &mut runtime,
            std::sync::Arc::new(engine),
            preview_keys(100),
            &journal,
        );
        let runtime = std::sync::Arc::new(runtime);
        let feed = crate::capture::tests_support::Feed::default();
        let recorder = std::sync::Arc::new(fed_recorder("preview-end", &feed));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let watcher = watcher_for(
            std::sync::Arc::clone(&recorder),
            std::sync::Arc::clone(&runtime),
            std::sync::Arc::clone(&stop),
        );

        answer(&request("ptt", PANE_1), &recorder, &runtime);
        wait_preview_parked(&preview_clock, 1);
        feed.push_tone(2.0);
        preview_clock.advance(100);
        gate.wait_until_entered();
        assert_eq!(calls.lock().unwrap().len(), 1);

        clock.advance(400);
        answer(&request("ptt", PANE_1), &recorder, &runtime);
        clock.advance(1_000);
        // `stop_preview` takes the poller under its lock only after asking it
        // to stop, so an empty slot means the stop request is out.
        wait_until_ready("end_take to stop the poller", || {
            runtime.poller.lock().unwrap().is_none()
        });
        assert!(
            fake.calls().is_empty(),
            "the take waits for the join before delivering: {:?}",
            fake.calls()
        );

        gate.open();
        let delivered = wait_for_calls(&fake, WITHIN);
        wait_for_idle(&runtime);
        assert!(matches!(
            delivered.first(),
            Some(crate::delivery::tests_support::Call::Insert(pane, _)) if pane == "w1:p1"
        ));
        assert_eq!(calls.lock().unwrap().len(), 1);
        assert_eq!(
            runtime.preview.display.get(),
            "",
            "the answer that arrived after the stop was dropped"
        );
        preview_clock.advance(1_000);
        assert_eq!(
            calls.lock().unwrap().len(),
            1,
            "no preview call starts after the take ended"
        );
        assert!(
            !journal
                .0
                .lock()
                .unwrap()
                .iter()
                .any(|line| line.starts_with("preview failed:")),
            "a dropped answer is not a failure: {:?}",
            journal.0.lock().unwrap()
        );
        stop_watcher(&stop, &runtime, &clock, watcher);
    }

    #[test]
    fn a_tap_stops_the_preview_poller_and_discards_the_take() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (mut runtime, clock) = runtime_with_clock(fake.clone(), false);
        let journal = std::sync::Arc::new(RecordingJournal::default());
        runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));
        let (engine, calls) = crate::stt::tests_support::ScriptedSamples::new(&[Ok("early words")]);
        let preview_clock = with_preview(
            &mut runtime,
            std::sync::Arc::new(engine),
            preview_keys(100),
            &journal,
        );
        let runtime = std::sync::Arc::new(runtime);
        let feed = crate::capture::tests_support::Feed::default();
        let recorder = std::sync::Arc::new(fed_recorder("preview-tap", &feed));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let watcher = watcher_for(
            std::sync::Arc::clone(&recorder),
            std::sync::Arc::clone(&runtime),
            std::sync::Arc::clone(&stop),
        );

        answer(&request("ptt", PANE_1), &recorder, &runtime);
        wait_preview_parked(&preview_clock, 1);
        feed.push_tone(2.0);
        preview_clock.advance(100);
        wait_for_preview_calls(&calls, 1);

        // No repeat ever arrives: held for 0 ms, under the minimum.
        clock.advance(1_000);
        wait_for_journal(&journal, "too short", WITHIN);
        wait_for_idle(&runtime);
        assert!(
            runtime.poller.lock().unwrap().is_none(),
            "a discarded take stops its poller"
        );
        preview_clock.advance(1_000);
        assert_eq!(calls.lock().unwrap().len(), 1);
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());
        stop_watcher(&stop, &runtime, &clock, watcher);
    }

    #[test]
    fn shutting_down_with_a_live_hold_stops_the_preview_poller() {
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (mut runtime, clock) = runtime_with_clock(fake.clone(), false);
        let journal = std::sync::Arc::new(RecordingJournal::default());
        runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));
        let (engine, calls) = crate::stt::tests_support::ScriptedSamples::new(&[Ok("words")]);
        let preview_clock = with_preview(
            &mut runtime,
            std::sync::Arc::new(engine),
            preview_keys(100),
            &journal,
        );
        let runtime = std::sync::Arc::new(runtime);
        let feed = crate::capture::tests_support::Feed::default();
        let recorder = std::sync::Arc::new(fed_recorder("preview-shutdown", &feed));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let watcher = watcher_for(
            std::sync::Arc::clone(&recorder),
            std::sync::Arc::clone(&runtime),
            std::sync::Arc::clone(&stop),
        );

        answer(&request("ptt", PANE_1), &recorder, &runtime);
        wait_preview_parked(&preview_clock, 1);
        feed.push_tone(2.0);
        preview_clock.advance(100);
        wait_for_preview_calls(&calls, 1);

        stop.store(true, Ordering::SeqCst);
        runtime.clock.wake();
        clock.advance(1);
        watcher.join().expect("the watcher ends");
        assert!(runtime.poller.lock().unwrap().is_none());
        assert_eq!(fake.calls().len(), 0);
        preview_clock.advance(1_000);
        assert_eq!(calls.lock().unwrap().len(), 1);
        let lines = journal.0.lock().unwrap().clone();
        assert!(
            lines.iter().any(|line| line.contains("kept at ")),
            "{lines:?}"
        );
    }

    #[test]
    fn preview_off_sends_no_request_and_the_take_runs_as_before() {
        // P7, the switch-off half.
        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (mut runtime, clock) = runtime_with_clock(fake.clone(), false);
        let journal = std::sync::Arc::new(RecordingJournal::default());
        runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));
        let (engine, calls) = crate::stt::tests_support::ScriptedSamples::new(&[Ok("never asked")]);
        let preview_clock = with_preview(
            &mut runtime,
            std::sync::Arc::new(engine),
            crate::config::Preview::default(),
            &journal,
        );
        assert!(!runtime.preview.wanted());
        let runtime = std::sync::Arc::new(runtime);
        let feed = crate::capture::tests_support::Feed::default();
        let recorder = std::sync::Arc::new(fed_recorder("preview-off", &feed));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let watcher = watcher_for(
            std::sync::Arc::clone(&recorder),
            std::sync::Arc::clone(&runtime),
            std::sync::Arc::clone(&stop),
        );

        answer(&request("ptt", PANE_1), &recorder, &runtime);
        feed.push_tone(2.0);
        preview_clock.advance(1_000);
        clock.advance(400);
        answer(&request("ptt", PANE_1), &recorder, &runtime);
        clock.advance(1_000);
        let delivered = wait_for_calls(&fake, WITHIN);
        wait_for_idle(&runtime);

        assert!(
            calls.lock().unwrap().is_empty(),
            "{:?}",
            calls.lock().unwrap()
        );
        assert!(
            delivered.iter().any(|call| matches!(
                call,
                crate::delivery::tests_support::Call::Insert(pane, text)
                    if pane == "w1:p1" && text == "Fix the worklog entry"
            )),
            "{delivered:?}"
        );
        assert_eq!(runtime.preview.display.get(), "");
        stop_watcher(&stop, &runtime, &clock, watcher);
    }

    #[test]
    fn preview_resolves_only_when_enabled_and_the_engine_is_http() {
        // P7, the resolution half: only `[stt] engine = "http"` provides an
        // engine; `command` and `candle` resolve none and report why once.
        let (preview, notice) =
            preview_runtime(&crate::config::Config::default(), Arc::new(StderrJournal));
        assert!(!preview.wanted());
        assert!(preview.engine.is_none());
        assert!(notice.is_none(), "off is not a failure: {notice:?}");

        for engine in ["command", "candle"] {
            let mut config = crate::config::Config::default();
            config.stt.engine = engine.to_string();
            config.preview.enabled = true;
            let (preview, notice) = preview_runtime(&config, Arc::new(StderrJournal));
            assert!(!preview.wanted(), "{engine}");
            assert!(preview.engine.is_none(), "{engine}");
            let notice = notice.unwrap_or_else(|| panic!("{engine}: expected a notice"));
            assert!(notice.starts_with("preview unavailable: "), "{notice}");
            assert!(notice.contains("http"), "{notice}");
            assert!(notice.contains("enabled = false"), "{notice}");
        }

        let mut config = crate::config::Config::default();
        config.stt.engine = "http".to_string();
        config.stt.url = "http://127.0.0.1:1/v1/audio/transcriptions".to_string();
        config.preview.enabled = true;
        let (preview, notice) = preview_runtime(&config, Arc::new(StderrJournal));
        assert!(preview.wanted());
        assert!(preview.engine.is_some());
        assert!(notice.is_none(), "{notice:?}");

        config.stt.url = String::new();
        let (preview, notice) = preview_runtime(&config, Arc::new(StderrJournal));
        assert!(!preview.wanted());
        let notice = notice.expect("an empty url is reported");
        assert!(notice.contains("[stt] url"), "{notice}");
    }

    #[test]
    fn a_preview_enabled_on_a_command_engine_runs_the_take_without_preview() {
        let mut config = crate::config::Config::default();
        config.stt.engine = "command".to_string();
        config.preview.enabled = true;
        let (mut preview, notice) = preview_runtime(&config, Arc::new(StderrJournal));
        assert!(notice.is_some());
        assert!(!preview.wanted());
        let preview_clock = std::sync::Arc::new(crate::ptt::tests_support::TestClock::default());
        preview.clock =
            std::sync::Arc::clone(&preview_clock) as std::sync::Arc<dyn crate::ptt::Clock>;

        let fake = crate::delivery::tests_support::FakeDeliverer::ok();
        let (mut runtime, clock) = runtime_with_clock(fake.clone(), false);
        let journal = std::sync::Arc::new(RecordingJournal::default());
        runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));
        runtime.preview = preview;
        let runtime = std::sync::Arc::new(runtime);
        let feed = crate::capture::tests_support::Feed::default();
        let recorder = std::sync::Arc::new(fed_recorder("preview-command", &feed));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let watcher = watcher_for(
            std::sync::Arc::clone(&recorder),
            std::sync::Arc::clone(&runtime),
            std::sync::Arc::clone(&stop),
        );

        answer(&request("ptt", PANE_1), &recorder, &runtime);
        feed.push_tone(2.0);
        preview_clock.advance(1_000);
        clock.advance(400);
        answer(&request("ptt", PANE_1), &recorder, &runtime);
        clock.advance(1_000);
        let delivered = wait_for_calls(&fake, WITHIN);
        wait_for_idle(&runtime);
        assert!(
            delivered.iter().any(|call| matches!(
                call,
                crate::delivery::tests_support::Call::Insert(pane, _) if pane == "w1:p1"
            )),
            "{delivered:?}"
        );
        assert_eq!(runtime.preview.display.get(), "");
        stop_watcher(&stop, &runtime, &clock, watcher);
    }

    #[test]
    fn the_final_recording_is_the_same_bytes_with_preview_on_as_off() {
        // P11 through the take path: recognition sees the same WAV bytes
        // whether or not a preview poller was reading the take while it ran.
        let run = |tag: &str, preview_on: bool| -> (Vec<u8>, usize) {
            let fake = crate::delivery::tests_support::FakeDeliverer::ok();
            let (mut runtime, clock) = runtime_with_clock(fake.clone(), false);
            let journal = std::sync::Arc::new(RecordingJournal::default());
            runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));
            let audio = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            runtime.recognition = Ok(Box::new(crate::stt::tests_support::CapturingAudio {
                text: "fix the worklog entry".to_string(),
                audio: std::sync::Arc::clone(&audio),
            }));
            let (preview_clock, preview_calls) = if preview_on {
                let (engine, calls) = crate::stt::tests_support::ScriptedSamples::new(&[Ok(
                    "spawn worker tasks in parallel.",
                )]);
                let clock = with_preview(
                    &mut runtime,
                    std::sync::Arc::new(engine),
                    preview_keys(100),
                    &journal,
                );
                (Some(clock), Some(calls))
            } else {
                (None, None)
            };
            let runtime = std::sync::Arc::new(runtime);
            let feed = crate::capture::tests_support::Feed::default();
            let recorder = std::sync::Arc::new(fed_recorder(tag, &feed));
            let stop = std::sync::Arc::new(AtomicBool::new(false));
            let watcher = watcher_for(
                std::sync::Arc::clone(&recorder),
                std::sync::Arc::clone(&runtime),
                std::sync::Arc::clone(&stop),
            );

            answer(&request("ptt", PANE_1), &recorder, &runtime);
            feed.push_tone(2.0);
            if let Some(clock) = &preview_clock {
                wait_preview_parked(clock, 1);
                clock.advance(100);
                wait_until_ready("a preview request", || {
                    preview_calls
                        .as_ref()
                        .is_some_and(|calls| !calls.lock().unwrap().is_empty())
                });
            }
            clock.advance(400);
            answer(&request("ptt", PANE_1), &recorder, &runtime);
            clock.advance(1_000);
            wait_for_calls(&fake, WITHIN);
            wait_for_idle(&runtime);
            stop_watcher(&stop, &runtime, &clock, watcher);

            let seen = audio.lock().unwrap().clone();
            assert_eq!(seen.len(), 1, "{tag}");
            let preview_count = preview_calls
                .as_ref()
                .map_or(0, |calls| calls.lock().unwrap().len());
            (seen[0].clone(), preview_count)
        };

        let (off, off_preview_calls) = run("preview-bytes-off", false);
        let (on, on_preview_calls) = run("preview-bytes-on", true);
        assert_eq!(off_preview_calls, 0);
        assert!(
            on_preview_calls >= 1,
            "the preview must have read the take for this comparison to mean anything"
        );
        assert_eq!(&off[0..4], b"RIFF");
        assert!(off.len() > 44);
        assert_eq!(on, off, "the recorder's samples changed under the preview");
    }

    #[test]
    fn a_release_with_a_preview_request_in_flight_does_not_extend_the_take() {
        // P6 and P11 together: the preview stop is asked for before the
        // recorder stops, so audio that keeps arriving while `end_take` waits
        // for the in-flight answer does not enter the take.
        let take_with = |tag: &str, blocking: bool| -> (Vec<u8>, usize) {
            let fake = crate::delivery::tests_support::FakeDeliverer::ok();
            let (mut runtime, clock) = runtime_with_clock(fake.clone(), false);
            let journal = std::sync::Arc::new(RecordingJournal::default());
            runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));
            let audio = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            runtime.recognition = Ok(Box::new(crate::stt::tests_support::CapturingAudio {
                text: "fix the worklog entry".to_string(),
                audio: std::sync::Arc::clone(&audio),
            }));
            let gate = std::sync::Arc::new(crate::gate::Gate::default());
            let (preview_clock, preview_calls) = if blocking {
                let (engine, calls) = crate::stt::tests_support::BlockingSamples::new(
                    std::sync::Arc::clone(&gate),
                    "late words",
                );
                let clock = with_preview(
                    &mut runtime,
                    std::sync::Arc::new(engine),
                    preview_keys(100),
                    &journal,
                );
                (Some(clock), Some(calls))
            } else {
                (None, None)
            };
            let runtime = std::sync::Arc::new(runtime);
            let feed = crate::capture::tests_support::Feed::default();
            let recorder = std::sync::Arc::new(fed_recorder(tag, &feed));
            let takes = takes_dir(tag);
            if takes.exists() {
                std::fs::remove_dir_all(&takes).expect("clear the takes directory");
            }
            let stop = std::sync::Arc::new(AtomicBool::new(false));
            let watcher = watcher_for(
                std::sync::Arc::clone(&recorder),
                std::sync::Arc::clone(&runtime),
                std::sync::Arc::clone(&stop),
            );

            answer(&request("ptt", PANE_1), &recorder, &runtime);
            feed.push_tone(2.0);
            if let Some(clock) = &preview_clock {
                wait_preview_parked(clock, 1);
                clock.advance(100);
                gate.wait_until_entered();
            }
            clock.advance(400);
            answer(&request("ptt", PANE_1), &recorder, &runtime);
            clock.advance(1_000);
            if preview_calls.is_some() {
                // The poller has been asked to stop, the recorder has stopped
                // and written the take, and `end_take` is waiting for the
                // answer still in flight.
                wait_until_ready("the take file to be written", || {
                    !wavs_in(&takes).is_empty()
                });
                feed.push_tone(0.5);
                gate.open();
            }
            let delivered = wait_for_calls(&fake, WITHIN);
            wait_for_idle(&runtime);
            stop_watcher(&stop, &runtime, &clock, watcher);
            assert!(
                !delivered.is_empty(),
                "{tag}: the take is delivered once the join returns"
            );
            let seen = audio.lock().unwrap().clone();
            assert_eq!(seen.len(), 1, "{tag}");
            let preview_count = preview_calls
                .as_ref()
                .map_or(0, |calls| calls.lock().unwrap().len());
            (seen[0].clone(), preview_count)
        };

        let (off, off_calls) = take_with("preview-release-off", false);
        let (on, on_calls) = take_with("preview-release-on", true);
        assert_eq!(off_calls, 0);
        assert_eq!(on_calls, 1, "the one request was in flight at release");
        // 2 s at 16 kHz is 32 000 samples: 64 000 data bytes plus the header.
        assert_eq!(off.len(), 44 + 64_000);
        assert_eq!(on, off, "audio after the release entered the take");
    }

    #[cfg(unix)]
    const PANE_1_AGENT: &[u8] = br#"{"focused_pane_id":"w1:p1","focused_pane_agent":"claude"}"#;

    #[cfg(unix)]
    fn fake_recognition(result: Result<&str, &str>) -> Box<dyn crate::stt::Engine + Send + Sync> {
        Box::new(crate::stt::tests_support::Fake(match result {
            Ok(text) => Ok(text.to_string()),
            Err(why) => Err(why.to_string()),
        }))
    }

    #[cfg(unix)]
    struct ScriptedRecognition(
        std::sync::Mutex<std::collections::VecDeque<Result<String, String>>>,
    );

    #[cfg(unix)]
    impl crate::stt::Engine for ScriptedRecognition {
        fn transcribe(
            &self,
            _audio: &std::path::Path,
            _bias: &str,
        ) -> Result<String, crate::stt::EngineError> {
            self.0
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Ok(String::new()))
                .map_err(crate::stt::EngineError::Unknown)
        }
    }

    #[cfg(unix)]
    fn scripted_recognition(
        script: &[Result<&str, &str>],
    ) -> Box<dyn crate::stt::Engine + Send + Sync> {
        Box::new(ScriptedRecognition(std::sync::Mutex::new(
            script
                .iter()
                .map(|answer| match answer {
                    Ok(text) => Ok((*text).to_string()),
                    Err(why) => Err((*why).to_string()),
                })
                .collect(),
        )))
    }

    /// A process-wide instance number in every `FakePaneReader` directory, so
    /// two readers that reuse a tag in one test process never share a path.
    #[cfg(unix)]
    static NEXT_FAKE_PANE_READER: std::sync::atomic::AtomicU64 =
        std::sync::atomic::AtomicU64::new(0);

    /// Stands in for `herdr pane read` in the preview tests: records every
    /// call's argv, then prints the box file of the pane named by the read, or
    /// the default box, and exits 0. Removing the `ready` marker makes every
    /// read fail.
    #[cfg(unix)]
    struct FakePaneReader {
        dir: std::path::PathBuf,
        script: std::path::PathBuf,
        boxes: std::path::PathBuf,
        argv: std::path::PathBuf,
        ready: std::path::PathBuf,
        gate: std::path::PathBuf,
        started: std::path::PathBuf,
    }

    #[cfg(unix)]
    impl FakePaneReader {
        fn new(tag: &str, default_box: &str) -> Self {
            let instance = NEXT_FAKE_PANE_READER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "herdr-voice-fake-pane-reader-{tag}-{}-{instance}",
                std::process::id()
            ));
            std::fs::remove_dir_all(&dir).unwrap_or_default();
            std::fs::create_dir_all(&dir).expect("scratch dir");
            let boxes = dir.join("boxes");
            std::fs::create_dir_all(&boxes).expect("boxes dir");
            let script = dir.join("herdr.sh");
            let argv = dir.join("argv.out");
            let ready = dir.join("ready");
            let gate = dir.join("gate");
            let started = dir.join("started");
            std::fs::write(&ready, b"ok").expect("write ready");
            std::fs::write(boxes.join("default"), default_box).expect("write default box");
            let boxes_q = format!("{:?}", boxes.to_string_lossy());
            let default_q = format!("{:?}", boxes.join("default").to_string_lossy());
            let ready_q = format!("{:?}", ready.to_string_lossy());
            let argv_q = format!("{:?}", argv.to_string_lossy());
            let gate_q = format!("{:?}", gate.to_string_lossy());
            let started_q = format!("{:?}", started.to_string_lossy());
            crate::script_fixture::write_executable(
                &script,
                &format!(
                    "#!/bin/sh\n{{\nprintf '%s\\n' '--- call ---'\nprintf '%s\\n' \"$@\"\nprintf '%s\\n' '--- call end ---'\n}} >> {argv_q}\n\
                     if [ -f {ready_q} ]; then\n  if [ -f {gate_q} ]; then\n    : > {started_q}\n    \
                     while [ -f {gate_q} ]; do sleep 0.02; done\n  fi\n  f={boxes_q}/\"$3\"\n  \
                     [ -f \"$f\" ] || f={default_q}\n  cat \"$f\"\n  exit 0\nfi\n\
                     printf '%s\\n' 'pane read failed' >&2\nexit 1\n"
                ),
            );
            Self {
                dir,
                script,
                boxes,
                argv,
                ready,
                gate,
                started,
            }
        }

        fn binary(&self) -> String {
            self.script.to_string_lossy().into_owned()
        }

        fn set_box(&self, pane: &str, text: &str) {
            std::fs::write(self.boxes.join(pane), text).expect("write box");
        }

        fn fail_reads(&self) {
            std::fs::remove_file(&self.ready).unwrap_or_default();
        }

        /// Blocks every read until `unblock_reads`; `read_started` turns true
        /// once one is waiting.
        fn block_reads(&self) {
            std::fs::remove_file(&self.started).unwrap_or_default();
            std::fs::write(&self.gate, b"block").expect("write gate");
        }

        fn unblock_reads(&self) {
            std::fs::remove_file(&self.gate).unwrap_or_default();
        }

        fn read_started(&self) -> bool {
            self.started.exists()
        }

        fn calls(&self) -> Vec<Vec<String>> {
            let text = std::fs::read_to_string(&self.argv).unwrap_or_default();
            text.split("--- call ---\n")
                .skip(1)
                .filter_map(|chunk| {
                    let args = chunk.strip_suffix("--- call end ---\n")?;
                    Some(args.lines().map(str::to_string).collect())
                })
                .collect()
        }
    }

    #[cfg(unix)]
    impl Drop for FakePaneReader {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.dir).unwrap_or_default();
        }
    }

    /// Marks a file as soon as a delivery call reaches this deliverer, before
    /// delegating to the real one. A fixture whose child process may be killed
    /// at the call bound cannot signal its own start before that bound expires.
    #[cfg(unix)]
    struct SignallingDeliverer {
        started: std::path::PathBuf,
        inner: crate::delivery::HerdrDeliverer,
    }

    #[cfg(unix)]
    impl crate::delivery::Deliverer for SignallingDeliverer {
        fn insert(&self, pane: &str, text: &str) -> Result<(), crate::delivery::DeliveryError> {
            std::fs::write(&self.started, b"started").expect("write marker");
            self.inner.insert(pane, text)
        }
        fn submit(&self, pane: &str, text: &str) -> Result<(), crate::delivery::DeliveryError> {
            self.inner.submit(pane, text)
        }
        fn notify(&self, title: &str, body: &str) -> Result<(), crate::delivery::DeliveryError> {
            self.inner.notify(title, body)
        }
        fn send_keys(
            &self,
            pane: &str,
            keys: &[&str],
        ) -> Result<(), crate::delivery::DeliveryError> {
            self.inner.send_keys(pane, keys)
        }
    }

    /// Sends `notify` through its own bound, so a toast that is not the wedged
    /// call can start its herdr on a loaded machine while the calls under test
    /// stay on the tight bound.
    #[cfg(unix)]
    struct NotifyBoundDeliverer {
        calls: crate::delivery::HerdrDeliverer,
        notify: crate::delivery::HerdrDeliverer,
    }

    #[cfg(unix)]
    impl crate::delivery::Deliverer for NotifyBoundDeliverer {
        fn insert(&self, pane: &str, text: &str) -> Result<(), crate::delivery::DeliveryError> {
            self.calls.insert(pane, text)
        }
        fn submit(&self, pane: &str, text: &str) -> Result<(), crate::delivery::DeliveryError> {
            self.calls.submit(pane, text)
        }
        fn notify(&self, title: &str, body: &str) -> Result<(), crate::delivery::DeliveryError> {
            self.notify.notify(title, body)
        }
        fn send_keys(
            &self,
            pane: &str,
            keys: &[&str],
        ) -> Result<(), crate::delivery::DeliveryError> {
            self.calls.send_keys(pane, keys)
        }
    }

    /// A hold with the live preview writing through a recording fake `herdr`:
    /// the same recorder serves the preview's keystrokes and the final
    /// delivery, so their order is the file's order. The watcher thread runs
    /// from the start; `Drop` stops it.
    #[cfg(unix)]
    struct PreviewRig {
        runtime: std::sync::Arc<Runtime>,
        recorder: std::sync::Arc<Recorder>,
        stop: std::sync::Arc<AtomicBool>,
        watcher: Option<thread::JoinHandle<()>>,
        clock: std::sync::Arc<crate::ptt::tests_support::TestClock>,
        preview_clock: std::sync::Arc<crate::ptt::tests_support::TestClock>,
        herdr: crate::delivery::tests_support::RecordingHerdr,
        pane_reader: FakePaneReader,
        journal: std::sync::Arc<RecordingJournal>,
        feed: crate::capture::tests_support::Feed,
    }

    #[cfg(unix)]
    impl PreviewRig {
        fn new(
            tag: &str,
            policy: &str,
            submit: bool,
            toasts: bool,
            keys: crate::config::Preview,
            recognition: Box<dyn crate::stt::Engine + Send + Sync>,
            engine: std::sync::Arc<dyn crate::stt::SamplesEngine>,
        ) -> Self {
            Self::build(
                tag,
                policy,
                submit,
                toasts,
                keys,
                recognition,
                engine,
                false,
            )
        }

        fn new_toggle(
            tag: &str,
            policy: &str,
            submit: bool,
            toasts: bool,
            keys: crate::config::Preview,
            recognition: Box<dyn crate::stt::Engine + Send + Sync>,
            engine: std::sync::Arc<dyn crate::stt::SamplesEngine>,
        ) -> Self {
            Self::build(tag, policy, submit, toasts, keys, recognition, engine, true)
        }

        #[expect(
            clippy::too_many_arguments,
            reason = "the rig's knobs are named by the tests that build it"
        )]
        fn build(
            tag: &str,
            policy: &str,
            submit: bool,
            toasts: bool,
            keys: crate::config::Preview,
            recognition: Box<dyn crate::stt::Engine + Send + Sync>,
            engine: std::sync::Arc<dyn crate::stt::SamplesEngine>,
            toggle: bool,
        ) -> Self {
            let herdr = crate::delivery::tests_support::RecordingHerdr::with_policy(tag, policy);
            let pane_reader = FakePaneReader::new(tag, "");
            let (mut runtime, clock) =
                runtime_with_clock(crate::delivery::tests_support::FakeDeliverer::ok(), submit);
            runtime.deliverer = std::sync::Arc::new(herdr.deliverer());
            runtime.herdr_binary = pane_reader.binary();
            runtime.recognition = Ok(recognition);
            runtime.delivery_settings.toasts = toasts;
            runtime.ptt.toggle = toggle;
            let journal = std::sync::Arc::new(RecordingJournal::default());
            runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));
            let preview_clock = with_preview(&mut runtime, engine, keys, &journal);
            let runtime = std::sync::Arc::new(runtime);
            let feed = crate::capture::tests_support::Feed::default();
            let recorder = std::sync::Arc::new(fed_recorder(tag, &feed));
            let stop = std::sync::Arc::new(AtomicBool::new(false));
            let watcher = watcher_for(
                std::sync::Arc::clone(&recorder),
                std::sync::Arc::clone(&runtime),
                std::sync::Arc::clone(&stop),
            );
            Self {
                runtime,
                recorder,
                stop,
                watcher: Some(watcher),
                clock,
                preview_clock,
                herdr,
                pane_reader,
                journal,
                feed,
            }
        }

        /// The box text this pane's next `pane read` returns.
        fn set_box(&self, pane: &str, text: &str) {
            self.pane_reader.set_box(pane, text);
        }

        /// Makes every `pane read` fail; the box is unreadable until the
        /// reader is allowed again.
        fn fail_reads(&self) {
            self.pane_reader.fail_reads();
        }

        fn block_reads(&self) {
            self.pane_reader.block_reads();
        }

        fn unblock_reads(&self) {
            self.pane_reader.unblock_reads();
        }

        fn read_started(&self) -> bool {
            self.pane_reader.read_started()
        }

        fn ptt(&self, context: &[u8]) -> Reply {
            answer(&request("ptt", context), &self.recorder, &self.runtime).0
        }

        /// A first `ptt` and a repeat four hundred milliseconds later, so the
        /// hold is over `min_hold_ms` and the preview may write into the box.
        fn hold(&self, context: &[u8]) {
            self.ptt(context);
            wait_preview_parked(&self.preview_clock, 1);
            self.clock.advance(400);
            self.ptt(context);
        }

        /// One preview poll, waited until the poller is parked again so the
        /// display callback and its `herdr` call have finished.
        fn poll(&self, parked: u64) {
            self.feed.push_tone(2.0);
            self.preview_clock.advance(100);
            wait_preview_parked(&self.preview_clock, parked);
        }

        fn release(&self) {
            self.clock.advance(1_000);
        }
    }

    #[cfg(unix)]
    impl Drop for PreviewRig {
        fn drop(&mut self) {
            if let Some(watcher) = self.watcher.take() {
                self.stop.store(true, Ordering::SeqCst);
                self.runtime.clock.wake();
                self.clock.advance(1);
                watcher.join().unwrap_or_default();
            }
        }
    }

    #[cfg(unix)]
    fn wait_herdr_calls(
        herdr: &crate::delivery::tests_support::RecordingHerdr,
        count: usize,
    ) -> Vec<Vec<String>> {
        wait_until_ready("the herdr record", || herdr.calls().len() >= count);
        herdr.calls()
    }

    #[cfg(unix)]
    fn herdr_call(args: &[&str]) -> Vec<String> {
        args.iter().copied().map(str::to_string).collect()
    }

    #[cfg(unix)]
    fn erased(pane: &str, graphemes: usize) -> Vec<String> {
        let mut call = vec![
            "pane".to_string(),
            "send-keys".to_string(),
            pane.to_string(),
        ];
        call.extend(vec!["backspace".to_string(); graphemes]);
        call
    }

    #[cfg(unix)]
    #[test]
    fn the_final_delivery_erases_the_preview_then_inserts_or_submits() {
        for submit in [false, true] {
            let (engine, _calls) =
                crate::stt::tests_support::ScriptedSamples::new(&[Ok("spawn worker")]);
            let tag = if submit {
                "erase-submit"
            } else {
                "erase-insert"
            };
            let rig = PreviewRig::new(
                tag,
                "",
                submit,
                false,
                preview_keys(100),
                fake_recognition(Ok("fix the worklog entry")),
                std::sync::Arc::new(engine),
            );
            rig.hold(PANE_1_AGENT);
            rig.poll(2);
            assert_eq!(
                rig.herdr.calls(),
                vec![vec!["pane", "send-text", "w1:p1", "spawn worker"]]
            );
            rig.release();
            let calls = wait_herdr_calls(&rig.herdr, 3);
            wait_for_idle(&rig.runtime);
            let final_call = if submit {
                herdr_call(&["agent", "prompt", "w1:p1", "Fix the worklog entry"])
            } else {
                herdr_call(&["pane", "send-text", "w1:p1", "Fix the worklog entry"])
            };
            assert_eq!(
                calls,
                vec![
                    herdr_call(&["pane", "send-text", "w1:p1", "spawn worker"]),
                    erased("w1:p1", 12),
                    final_call,
                ],
                "submit={submit}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_transcription_leaves_the_preview_and_says_it_was_kept() {
        let (engine, _calls) =
            crate::stt::tests_support::ScriptedSamples::new(&[Ok("spawn worker")]);
        let rig = PreviewRig::new(
            "preview-kept",
            "",
            false,
            true,
            preview_keys(100),
            fake_recognition(Err("the model file is not a model")),
            std::sync::Arc::new(engine),
        );
        rig.hold(PANE_1);
        rig.poll(2);
        rig.release();
        let lines = wait_for_journal(&rig.journal, "preview was kept", WITHIN);
        let calls = wait_herdr_calls(&rig.herdr, 2);
        wait_for_idle(&rig.runtime);
        let kept = lines
            .iter()
            .find(|line| line.contains("preview was kept"))
            .unwrap_or_else(|| panic!("the journal says the preview was kept: {lines:?}"));
        assert!(kept.contains("w1:p1"), "{kept}");
        assert!(kept.contains("the model file is not a model"), "{kept}");
        assert!(kept.contains("press cancel to clear it"), "{kept}");
        assert!(!kept.contains("backspace"), "{kept}");
        assert!(
            !calls
                .iter()
                .any(|call| call.get(1).map(String::as_str) == Some("send-keys")),
            "a failed transcription must not erase the preview: {calls:?}"
        );
        let toast = calls
            .iter()
            .find(|call| call.first().map(String::as_str) == Some("notification"))
            .unwrap_or_else(|| panic!("the failure is toasted: {calls:?}"));
        assert_eq!(toast[2], "Dictation failed", "{toast:?}");
        assert!(toast[4].contains("preview was kept"), "{toast:?}");
        assert!(toast[4].contains("press cancel to clear it"), "{toast:?}");
        assert!(!toast[4].contains("backspace"), "{toast:?}");
        assert_eq!(
            calls
                .iter()
                .filter(|call| call.get(1).map(String::as_str) == Some("send-text"))
                .count(),
            1,
            "nothing final was typed over the kept preview: {calls:?}"
        );
        assert!(
            rig.runtime
                .preview_sessions
                .lock()
                .unwrap()
                .get("w1:p1")
                .is_some_and(|session| session.has_text()),
            "the kept preview is still tracked"
        );
    }

    #[cfg(unix)]
    #[test]
    fn cancel_erases_a_kept_preview_and_calls_nothing_else() {
        let (engine, _calls) =
            crate::stt::tests_support::ScriptedSamples::new(&[Ok("spawn worker")]);
        let rig = PreviewRig::new(
            "cancel-preview",
            "",
            false,
            true,
            preview_keys(100),
            fake_recognition(Err("the model file is not a model")),
            std::sync::Arc::new(engine),
        );
        rig.hold(PANE_1);
        rig.poll(2);
        rig.release();
        wait_for_journal(&rig.journal, "preview was kept", WITHIN);
        let before = wait_herdr_calls(&rig.herdr, 2);
        wait_for_idle(&rig.runtime);
        assert_eq!(
            before[0],
            herdr_call(&["pane", "send-text", "w1:p1", "spawn worker"])
        );
        assert_eq!(before[1][0], "notification", "{before:?}");

        rig.set_box("w1:p1", "spawn worker");
        let lines_before = rig.journal.0.lock().unwrap().len();
        let (reply, _) = answer(&request("cancel", b""), &rig.recorder, &rig.runtime);
        assert_eq!(reply, Reply::Ok("nothing to cancel".to_string()));
        let mut expected = before;
        expected.push(erased("w1:p1", 12));
        assert_eq!(
            rig.herdr.calls(),
            expected,
            "cancel erases only and makes no other herdr call"
        );
        assert_eq!(
            rig.journal.0.lock().unwrap().len(),
            lines_before,
            "an intact preview erases without a journal line"
        );
        let reads = rig.pane_reader.calls();
        assert_eq!(
            reads.last(),
            Some(&herdr_call(&[
                "pane", "read", "w1:p1", "--source", "recent", "--lines", "80", "--format", "text",
            ])),
            "cancel reads the pane before erasing: {reads:?}"
        );
        assert!(
            reads.len() >= 2,
            "the bias read and the verification read both name the pane: {reads:?}"
        );
        let after_cancel = rig.herdr.calls().len();
        let (reply, _) = answer(&request("cancel", b""), &rig.recorder, &rig.runtime);
        assert_eq!(reply, Reply::Ok("nothing to cancel".to_string()));
        assert_eq!(
            rig.herdr.calls().len(),
            after_cancel,
            "nothing was left to erase"
        );
    }

    #[cfg(unix)]
    #[test]
    fn cancelling_a_toggle_recording_erases_its_live_preview_and_stops_its_poller() {
        let (engine, _calls) =
            crate::stt::tests_support::ScriptedSamples::new(&[Ok("spawn worker")]);
        let rig = PreviewRig::new_toggle(
            "cancel-toggle-preview",
            "",
            false,
            false,
            preview_keys(100),
            fake_recognition(Ok("fix the worklog entry")),
            std::sync::Arc::new(engine),
        );
        assert_eq!(
            rig.ptt(PANE_1),
            Reply::Ok("recording for w1:p1".to_string())
        );
        wait_preview_parked(&rig.preview_clock, 1);
        rig.poll(2);
        let shown = herdr_call(&["pane", "send-text", "w1:p1", "spawn worker"]);
        assert_eq!(rig.herdr.calls(), vec![shown.clone()]);
        let (reply, _) = answer(&request("cancel", b""), &rig.recorder, &rig.runtime);
        assert_eq!(reply, Reply::Ok(CANCELLED_P1.to_string()));
        wait_for_idle(&rig.runtime);
        assert_eq!(
            rig.herdr.calls(),
            vec![shown, erased("w1:p1", 12)],
            "cancel erases the live preview"
        );
        assert_eq!(activity_of(&rig.runtime), Activity::Idle);
        assert!(
            matches!(&*hold_of(&rig.runtime), crate::ptt::HoldState::Settled(_)),
            "the cancelled recording is settled"
        );
        assert!(
            rig.runtime.poller.lock().unwrap().is_none(),
            "the poller is stopped and taken"
        );
        assert!(
            rig.runtime.preview_sessions.lock().unwrap().is_empty(),
            "the live preview's session is gone"
        );
        let waits = rig.preview_clock.waits();
        rig.feed.push_tone(2.0);
        rig.preview_clock.advance(100);
        assert_eq!(
            rig.preview_clock.waits(),
            waits,
            "the preview thread ended: nothing polls after cancel"
        );
        assert_eq!(
            rig.herdr.calls().len(),
            2,
            "no update is typed after the erase"
        );
        assert!(rig
            .journal
            .0
            .lock()
            .unwrap()
            .iter()
            .all(|line| !line.contains("ended by a second press")));
    }

    #[cfg(unix)]
    #[test]
    fn stopping_the_daemon_right_after_a_cancel_erases_the_cancelled_preview() {
        let (engine, _calls) =
            crate::stt::tests_support::ScriptedSamples::new(&[Ok("spawn worker")]);
        let mut rig = PreviewRig::new_toggle(
            "shutdown-cancel-preview",
            "",
            false,
            false,
            preview_keys(100),
            fake_recognition(Ok("fix the worklog entry")),
            std::sync::Arc::new(engine),
        );
        assert_eq!(
            rig.ptt(PANE_1),
            Reply::Ok("recording for w1:p1".to_string())
        );
        wait_preview_parked(&rig.preview_clock, 1);
        rig.poll(2);
        let shown = herdr_call(&["pane", "send-text", "w1:p1", "spawn worker"]);
        assert_eq!(rig.herdr.calls(), vec![shown.clone()]);
        wait_until_ready("the watcher to park", || rig.clock.waits() >= 2);

        // The daemon stops before the watcher acts on the cancel.
        rig.stop.store(true, Ordering::SeqCst);
        assert_eq!(
            answer(&request("cancel", b""), &rig.recorder, &rig.runtime).0,
            Reply::Ok(CANCELLED_P1.to_string())
        );
        rig.watcher
            .take()
            .expect("the watcher runs")
            .join()
            .expect("the watcher ends");
        assert_eq!(
            rig.herdr.calls(),
            vec![shown, erased("w1:p1", 12)],
            "the cancelled recording's live preview leaves the box as the watcher would erase it"
        );
        assert!(rig.runtime.poller.lock().unwrap().is_none());
        assert!(rig.runtime.preview_sessions.lock().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn cancel_ends_the_preview_thread_before_erasing_the_box() {
        let (engine, _calls) = crate::stt::tests_support::ScriptedSamples::new(&[
            Ok("spawn worker"),
            Ok("spawn worker now"),
        ]);
        let rig = PreviewRig::new_toggle(
            "cancel-toggle-preview-order",
            "",
            false,
            false,
            preview_keys(100),
            scripted_recognition(&[
                Err("the model file is not a model"),
                Ok("fix the worklog entry"),
            ]),
            std::sync::Arc::new(engine),
        );
        // A first take fails after typing a preview, leaving it kept in the
        // box; the next take reads that kept preview against the box before
        // its first update.
        assert_eq!(
            rig.ptt(PANE_1),
            Reply::Ok("recording for w1:p1".to_string())
        );
        wait_preview_parked(&rig.preview_clock, 1);
        rig.poll(2);
        rig.clock.advance(1_000);
        assert_eq!(rig.ptt(PANE_1), Reply::Ok(String::new()));
        wait_for_journal(&rig.journal, "preview was kept", WITHIN);
        wait_for_idle(&rig.runtime);
        rig.set_box("w1:p1", "spawn worker");
        let shown = herdr_call(&["pane", "send-text", "w1:p1", "spawn worker"]);
        assert_eq!(rig.herdr.calls(), vec![shown.clone()]);

        // Hold that box read open: the preview thread sits between its stop
        // check and the update that types into the box, holding no lock over
        // the deliverer's tracked text.
        rig.block_reads();
        rig.clock.advance(1_000);
        assert_eq!(
            rig.ptt(PANE_1),
            Reply::Ok("recording for w1:p1".to_string())
        );
        // The first take's poller was dropped at the end of its stop, which
        // wakes the preview clock once more; the new poller spends that wake
        // on an empty tick and parks at the following deadline.
        wait_preview_parked(&rig.preview_clock, 4);
        rig.feed.push_tone(2.0);
        rig.preview_clock.advance(200);
        wait_until_ready("the preview's box read to start", || rig.read_started());

        // T10c: cancel, a second cancel, a press and `dictate` all answer at
        // once while the preview's update is held.
        rig.clock.advance(1_000);
        let runtime = std::sync::Arc::clone(&rig.runtime);
        let recorder = std::sync::Arc::clone(&rig.recorder);
        let (sender, receiver) = std::sync::mpsc::channel();
        let talking = std::thread::spawn(move || {
            let first = answer(&request("cancel", b""), &recorder, &runtime).0;
            let second = answer(&request("cancel", b""), &recorder, &runtime).0;
            let press = answer(&request("ptt", PANE_1), &recorder, &runtime).0;
            let dictate = answer(&request("dictate", PANE_1), &recorder, &runtime).0;
            drop(sender.send((first, second, press, dictate)));
        });
        let answers = receiver.recv_timeout(WITHIN);
        if answers.is_err() {
            rig.unblock_reads();
        }
        let (first, second, press, dictate) =
            answers.expect("cancel and presses answer while the preview's update is held");
        assert_eq!(first, Reply::Ok(CANCELLED_P1.to_string()));
        assert_eq!(second, Reply::Ok(CANCELLED_P1.to_string()));
        let cancelling = "the recording for w1:p1 is still being cancelled; try again in a moment";
        assert_eq!(press, Reply::Error(cancelling.to_string()));
        assert_eq!(dictate, Reply::Error(cancelling.to_string()));
        wait_until_ready("the watcher to stop the preview's poller", || {
            rig.runtime.poller.lock().unwrap().is_none()
        });
        // The watcher's next step after taking the poller is the erase when
        // it runs before the join, and the join when it runs after; give a
        // premature erase its chance to reach the herdr record.
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
        while rig.herdr.calls().len() == 1 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(
            rig.herdr.calls(),
            vec![shown.clone()],
            "nothing was erased while the preview thread had not made its update"
        );
        rig.unblock_reads();
        talking.join().expect("the talking thread ends");
        wait_for_idle(&rig.runtime);
        assert_eq!(
            rig.herdr.calls(),
            vec![
                shown,
                herdr_call(&["pane", "send-text", "w1:p1", " now"]),
                erased("w1:p1", 16),
            ],
            "the thread's update lands first, then the watcher erases the box"
        );
        assert!(
            rig.runtime.preview_sessions.lock().unwrap().is_empty(),
            "nothing is left tracked after the erase"
        );
    }

    /// A source whose device opens at once unless the test armed a gate for
    /// the next start, and whose sink the test feeds by hand.
    #[cfg(unix)]
    struct GatedFeedSource {
        next_gate: std::sync::Arc<std::sync::Mutex<Option<std::sync::Arc<crate::gate::Gate>>>>,
        sink: std::sync::Arc<std::sync::Mutex<Option<crate::capture::Sink>>>,
    }

    #[cfg(unix)]
    impl crate::capture::Source for GatedFeedSource {
        fn start(
            &mut self,
            _device: Option<&str>,
            sink: crate::capture::Sink,
        ) -> Result<crate::capture::Format, String> {
            *self
                .sink
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(sink);
            let next_gate = self
                .next_gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if let Some(gate) = next_gate {
                gate.enter();
            }
            Ok(crate::capture::Format {
                rate: 48_000,
                channels: 1,
            })
        }

        fn stop(&mut self) {
            *self
                .sink
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }
    }

    /// A toggle-mode preview rig whose recorder can hold a later device open
    /// on a gate, so a take can be ended while its device is still opening.
    #[cfg(unix)]
    struct SlowOpenPreview {
        runtime: std::sync::Arc<Runtime>,
        recorder: std::sync::Arc<Recorder>,
        stop: std::sync::Arc<AtomicBool>,
        watcher: Option<thread::JoinHandle<()>>,
        clock: std::sync::Arc<crate::ptt::tests_support::TestClock>,
        preview_clock: std::sync::Arc<crate::ptt::tests_support::TestClock>,
        herdr: crate::delivery::tests_support::RecordingHerdr,
        pane_reader: FakePaneReader,
        journal: std::sync::Arc<RecordingJournal>,
        next_gate: std::sync::Arc<std::sync::Mutex<Option<std::sync::Arc<crate::gate::Gate>>>>,
        sink: std::sync::Arc<std::sync::Mutex<Option<crate::capture::Sink>>>,
    }

    #[cfg(unix)]
    impl SlowOpenPreview {
        fn new(
            tag: &str,
            recognition: Box<dyn crate::stt::Engine + Send + Sync>,
            preview_engine: std::sync::Arc<dyn crate::stt::SamplesEngine>,
        ) -> Self {
            let herdr = crate::delivery::tests_support::RecordingHerdr::new(tag);
            let pane_reader = FakePaneReader::new(tag, "");
            let (mut runtime, clock) =
                runtime_with_clock(crate::delivery::tests_support::FakeDeliverer::ok(), false);
            runtime.deliverer = std::sync::Arc::new(herdr.deliverer());
            runtime.herdr_binary = pane_reader.binary();
            runtime.recognition = Ok(recognition);
            runtime.ptt.toggle = true;
            let journal = std::sync::Arc::new(RecordingJournal::default());
            runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));
            let preview_clock =
                with_preview(&mut runtime, preview_engine, preview_keys(100), &journal);
            let runtime = std::sync::Arc::new(runtime);
            let next_gate = std::sync::Arc::new(std::sync::Mutex::new(None));
            let sink = std::sync::Arc::new(std::sync::Mutex::new(None));
            let recorder = std::sync::Arc::new(Recorder::spawn(
                {
                    let next_gate = std::sync::Arc::clone(&next_gate);
                    let sink = std::sync::Arc::clone(&sink);
                    move || Box::new(GatedFeedSource { next_gate, sink })
                },
                crate::config::Audio::default(),
                takes_dir(tag),
            ));
            let stop = std::sync::Arc::new(AtomicBool::new(false));
            let watcher = watcher_for(
                std::sync::Arc::clone(&recorder),
                std::sync::Arc::clone(&runtime),
                std::sync::Arc::clone(&stop),
            );
            Self {
                runtime,
                recorder,
                stop,
                watcher: Some(watcher),
                clock,
                preview_clock,
                herdr,
                pane_reader,
                journal,
                next_gate,
                sink,
            }
        }

        fn ptt(&self, context: &[u8]) -> Reply {
            answer(&request("ptt", context), &self.recorder, &self.runtime).0
        }

        fn push_tone(&self, seconds: usize) {
            let held = self
                .sink
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let sink = held.as_ref().expect("a take is recording").clone();
            sink.push(crate::capture::Event::Samples(vec![0.3; 48_000 * seconds]));
        }

        /// One preview poll, waited until the poller is parked again.
        fn poll(&self, parked: u64) {
            self.push_tone(2);
            self.preview_clock.advance(100);
            wait_preview_parked(&self.preview_clock, parked);
        }
    }

    #[cfg(unix)]
    impl Drop for SlowOpenPreview {
        fn drop(&mut self) {
            if let Some(watcher) = self.watcher.take() {
                self.stop.store(true, Ordering::SeqCst);
                self.runtime.clock.wake();
                self.clock.advance(1);
                watcher.join().unwrap_or_default();
            }
        }
    }

    #[cfg(unix)]
    fn a_failed_toggle_take_leaving_a_kept_preview(rig: &SlowOpenPreview) {
        assert_eq!(
            rig.ptt(PANE_1),
            Reply::Ok("recording for w1:p1".to_string())
        );
        wait_preview_parked(&rig.preview_clock, 1);
        rig.poll(2);
        assert_eq!(
            rig.herdr.calls(),
            vec![herdr_call(&["pane", "send-text", "w1:p1", "spawn worker"])]
        );
        rig.clock.advance(1_000);
        assert_eq!(rig.ptt(PANE_1), Reply::Ok(String::new()));
        wait_for_journal(&rig.journal, "preview was kept", WITHIN);
        wait_for_idle(&rig.runtime);
        assert!(preview_has_text(&rig.runtime, Some("w1:p1")));
        rig.pane_reader.set_box("w1:p1", "spawn worker typed");
        rig.clock.advance(1_000);
    }

    #[cfg(unix)]
    #[test]
    fn a_toggle_take_ended_while_its_device_opens_reads_a_kept_preview_before_erasing() {
        let (engine, _calls) =
            crate::stt::tests_support::ScriptedSamples::new(&[Ok("spawn worker")]);
        let rig = SlowOpenPreview::new(
            "toggle-t10d-deliver",
            scripted_recognition(&[
                Err("the model file is not a model"),
                Ok("fix the worklog entry"),
            ]),
            std::sync::Arc::new(engine),
        );
        a_failed_toggle_take_leaving_a_kept_preview(&rig);
        let reads_before = rig.pane_reader.calls().len();

        let gate = std::sync::Arc::new(crate::gate::Gate::default());
        *rig.next_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(std::sync::Arc::clone(&gate));
        let first = {
            let recorder = std::sync::Arc::clone(&rig.recorder);
            let runtime = std::sync::Arc::clone(&rig.runtime);
            thread::spawn(move || answer(&request("ptt", PANE_1), &recorder, &runtime).0)
        };
        gate.wait_until_entered();
        rig.push_tone(2);
        rig.clock.advance(1_000);
        assert_eq!(rig.ptt(PANE_1), Reply::Ok(String::new()));
        gate.open();
        assert_eq!(
            first.join().expect("the opening request finishes"),
            Reply::Ok("recording for w1:p1".to_string())
        );
        wait_for_idle(&rig.runtime);

        // T10d: the kept preview is read before anything is erased; the box
        // changed, so it is left in place and the delivered text follows it.
        let reads = rig.pane_reader.calls();
        let lines = rig.journal.0.lock().unwrap().clone();
        assert!(
            reads.len() > reads_before,
            "the box was read: reads_before={reads_before} reads={reads:?} herdr={:?} journal={lines:?}",
            rig.herdr.calls()
        );
        assert_eq!(
            reads.last(),
            Some(&herdr_call(&[
                "pane", "read", "w1:p1", "--source", "recent", "--lines", "80", "--format", "text",
            ])),
            "the kept preview was verified by reading the box: {reads:?}"
        );
        let calls = rig.herdr.calls();
        assert!(
            !calls
                .iter()
                .any(|call| call.get(1).map(String::as_str) == Some("send-keys")),
            "no backspace was sent blindly: {calls:?}"
        );
        assert_eq!(
            calls.last(),
            Some(&herdr_call(&[
                "pane",
                "send-text",
                "w1:p1",
                "Fix the worklog entry"
            ])),
            "{calls:?}"
        );
        let lines = rig.journal.0.lock().unwrap().clone();
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("preview left in place: pane=w1:p1")),
            "the changed box left the kept preview in place: {lines:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn cancelling_a_take_ended_while_its_device_opens_reads_a_kept_preview_before_erasing() {
        let (engine, _calls) =
            crate::stt::tests_support::ScriptedSamples::new(&[Ok("spawn worker")]);
        let rig = SlowOpenPreview::new(
            "toggle-t10d-cancel",
            scripted_recognition(&[Err("the model file is not a model")]),
            std::sync::Arc::new(engine),
        );
        a_failed_toggle_take_leaving_a_kept_preview(&rig);
        let reads_before = rig.pane_reader.calls().len();

        let gate = std::sync::Arc::new(crate::gate::Gate::default());
        *rig.next_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(std::sync::Arc::clone(&gate));
        let first = {
            let recorder = std::sync::Arc::clone(&rig.recorder);
            let runtime = std::sync::Arc::clone(&rig.runtime);
            thread::spawn(move || answer(&request("ptt", PANE_1), &recorder, &runtime).0)
        };
        gate.wait_until_entered();
        rig.clock.advance(1_000);
        assert_eq!(rig.ptt(PANE_1), Reply::Ok(String::new()));
        assert_eq!(
            answer(&request("cancel", b""), &rig.recorder, &rig.runtime).0,
            Reply::Ok(CANCELLED_P1.to_string())
        );
        gate.open();
        assert_eq!(
            first.join().expect("the opening request finishes"),
            Reply::Ok(CANCELLED_P1.to_string())
        );
        wait_for_idle(&rig.runtime);

        let reads = rig.pane_reader.calls();
        assert!(reads.len() > reads_before, "the box was read: {reads:?}");
        assert_eq!(
            reads.last(),
            Some(&herdr_call(&[
                "pane", "read", "w1:p1", "--source", "recent", "--lines", "80", "--format", "text",
            ])),
            "the kept preview was verified by reading the box: {reads:?}"
        );
        assert_eq!(
            rig.herdr.calls(),
            vec![herdr_call(&["pane", "send-text", "w1:p1", "spawn worker"])],
            "the changed box was left alone and nothing was delivered"
        );
        let lines = rig.journal.0.lock().unwrap().clone();
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("preview left in place: pane=w1:p1")),
            "the changed box left the kept preview in place: {lines:?}"
        );
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.starts_with("ptt "))
                .count(),
            2,
            "the cancelled take adds no ptt line after the first take's ended and failed lines: {lines:?}"
        );
    }

    /// The box holds the kept preview and what the person typed after it, and
    /// the daemon stops before the cancelled press's device is open.
    #[cfg(unix)]
    #[test]
    fn stopping_the_daemon_while_a_cancelled_press_opens_leaves_typed_text_alone() {
        let (engine, _calls) =
            crate::stt::tests_support::ScriptedSamples::new(&[Ok("spawn worker")]);
        let mut rig = SlowOpenPreview::new(
            "toggle-stop-cancelled-open",
            scripted_recognition(&[Err("the model file is not a model")]),
            std::sync::Arc::new(engine),
        );
        a_failed_toggle_take_leaving_a_kept_preview(&rig);
        let gate = std::sync::Arc::new(crate::gate::Gate::default());
        *rig.next_gate.lock().unwrap() = Some(std::sync::Arc::clone(&gate));
        let press = {
            let recorder = std::sync::Arc::clone(&rig.recorder);
            let runtime = std::sync::Arc::clone(&rig.runtime);
            thread::spawn(move || answer(&request("ptt", PANE_1), &recorder, &runtime).0)
        };
        gate.wait_until_entered();
        assert_eq!(
            answer(&request("cancel", b""), &rig.recorder, &rig.runtime).0,
            Reply::Ok(CANCELLED_P1.to_string())
        );
        rig.stop.store(true, Ordering::SeqCst);
        rig.runtime.clock.wake();
        wait_until_ready("the stopping daemon to take the hold", || {
            hold_of(&rig.runtime).is_idle()
        });
        gate.open();
        press.join().expect("the opening request finishes");
        rig.watcher
            .take()
            .expect("the watcher runs")
            .join()
            .expect("the watcher ends");
        assert_eq!(
            rig.herdr.calls(),
            vec![herdr_call(&["pane", "send-text", "w1:p1", "spawn worker"])],
            "nothing is erased by count from a box the person typed into"
        );
    }

    /// The press lost its device to a `dictate` recording and was cancelled:
    /// throwing that recording away reads the box, and herdr hangs there.
    #[cfg(unix)]
    #[test]
    fn requests_are_answered_while_a_cancelled_press_clears_a_kept_preview() {
        let (engine, _calls) =
            crate::stt::tests_support::ScriptedSamples::new(&[Ok("spawn worker")]);
        let rig = SlowOpenPreview::new(
            "toggle-cancelled-refused-press",
            scripted_recognition(&[Err("the model file is not a model")]),
            std::sync::Arc::new(engine),
        );
        a_failed_toggle_take_leaving_a_kept_preview(&rig);
        let gate = std::sync::Arc::new(crate::gate::Gate::default());
        *rig.next_gate.lock().unwrap() = Some(std::sync::Arc::clone(&gate));
        let (replies, answered) = std::sync::mpsc::channel();
        let send = |command: &'static str, body: &'static [u8]| {
            let recorder = std::sync::Arc::clone(&rig.recorder);
            let runtime = std::sync::Arc::clone(&rig.runtime);
            let replies = replies.clone();
            thread::spawn(move || {
                let reply = answer(&request(command, body), &recorder, &runtime).0;
                replies.send((command, reply)).expect("the test listens");
            })
        };
        let dictate = send("dictate", br#"{"focused_pane_id":"w1:p2"}"#);
        gate.wait_until_entered();
        let press = send("ptt", PANE_1);
        wait_until_ready("the press to claim the hold", || {
            matches!(&*hold_of(&rig.runtime), crate::ptt::HoldState::Opening(_))
        });
        rig.pane_reader.block_reads();
        assert_eq!(
            answer(&request("cancel", b""), &rig.recorder, &rig.runtime).0,
            Reply::Ok(CANCELLED_P1.to_string())
        );
        gate.open();
        wait_until_ready("the box read to start", || rig.pane_reader.read_started());
        dictate.join().expect("the dictate start finishes");
        press.join().expect("the press start finishes");
        while answered.try_recv().is_ok() {}
        rig.clock.advance(1_000);

        let cancel = send("cancel", b"");
        assert_eq!(
            answered.recv_timeout(crate::client::REPLY_TIMEOUT),
            Ok(("cancel", Reply::Ok(CANCELLED_P1.to_string()))),
            "a second cancel does not wait for herdr"
        );
        let later = send("ptt", PANE_1);
        assert_eq!(
            answered.recv_timeout(crate::client::REPLY_TIMEOUT),
            Ok(("ptt", Reply::Error(toggle_cancelling_refusal("w1:p1")))),
            "a press does not wait for herdr"
        );
        rig.pane_reader.unblock_reads();
        cancel.join().expect("the second cancel finishes");
        later.join().expect("the later press finishes");
        wait_for_idle(&rig.runtime);
        assert_eq!(rig.recorder.cancel(), Cancelled::NothingRunning);
    }

    #[cfg(unix)]
    #[test]
    fn a_kept_preview_is_erased_by_reading_the_box_when_a_toggle_take_starts_no_preview() {
        let (engine, _calls) =
            crate::stt::tests_support::ScriptedSamples::new(&[Ok("spawn worker")]);
        let rig = SlowOpenPreview::new(
            "toggle-kept-preview-no-snapshot",
            scripted_recognition(&[Err("the model file is not a model")]),
            std::sync::Arc::new(engine),
        );
        a_failed_toggle_take_leaving_a_kept_preview(&rig);
        let reads_before = rig.pane_reader.calls().len();

        // The next press opens its device behind a gate. While the press
        // waits to be promoted, a second start reaps the take it opened (the
        // device reported a failure), so the recorder has no snapshot and
        // `start_preview` starts no poller. The kept preview from the failed
        // take is still tracked and must not become this take's to erase by
        // count.
        let gate = std::sync::Arc::new(crate::gate::Gate::default());
        *rig.next_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(std::sync::Arc::clone(&gate));
        let press = {
            let recorder = std::sync::Arc::clone(&rig.recorder);
            let runtime = std::sync::Arc::clone(&rig.runtime);
            thread::spawn(move || answer(&request("ptt", PANE_1), &recorder, &runtime).0)
        };
        gate.wait_until_entered();
        let guard = hold_of(&rig.runtime);
        rig.sink
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .expect("the opening take has a sink")
            .push(crate::capture::Event::Failed("gone".to_string()));
        gate.open();
        assert!(
            matches!(
                rig.recorder.start("w1:p9", None, None, None),
                Started::PreviousFailure(_)
            ),
            "a start reaching the failed take reaps it"
        );
        drop(guard);
        assert_eq!(
            press.join().expect("the opening press finishes"),
            Reply::Ok("recording for w1:p1".to_string())
        );
        assert_eq!(
            answer(&request("cancel", b""), &rig.recorder, &rig.runtime).0,
            Reply::Ok(CANCELLED_P1.to_string())
        );
        wait_for_idle(&rig.runtime);

        let reads = rig.pane_reader.calls();
        assert!(
            reads.len() > reads_before,
            "the kept preview was verified by reading the box: reads_before={reads_before} \
             reads={reads:?} journal={:?}",
            rig.journal.0.lock().unwrap()
        );
        assert_eq!(
            reads.last(),
            Some(&herdr_call(&[
                "pane", "read", "w1:p1", "--source", "recent", "--lines", "80", "--format", "text",
            ])),
            "the failed take's preview was read before anything was erased: {reads:?}"
        );
        assert_eq!(
            rig.herdr.calls(),
            vec![herdr_call(&["pane", "send-text", "w1:p1", "spawn worker"])],
            "the changed box was left alone: no blind backspaces"
        );
        let lines = rig.journal.0.lock().unwrap().clone();
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("preview left in place: pane=w1:p1")),
            "the changed box left the kept preview in place: {lines:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn cancel_during_a_live_preview_is_refused_and_leaves_the_preview_alone() {
        let (engine, _calls) =
            crate::stt::tests_support::ScriptedSamples::new(&[Ok("spawn worker")]);
        let rig = PreviewRig::new(
            "cancel-live-preview",
            "",
            false,
            true,
            preview_keys(100),
            fake_recognition(Ok("fix the worklog entry")),
            std::sync::Arc::new(engine),
        );
        rig.hold(PANE_1);
        rig.poll(2);
        assert_eq!(
            rig.herdr.calls(),
            vec![herdr_call(&["pane", "send-text", "w1:p1", "spawn worker"])]
        );
        let (reply, _) = answer(&request("cancel", b""), &rig.recorder, &rig.runtime);
        assert!(matches!(reply, Reply::Error(_)), "{reply:?}");
        assert_eq!(
            rig.herdr.calls().len(),
            1,
            "a refused cancel makes no herdr call"
        );
        assert!(
            rig.runtime
                .preview_sessions
                .lock()
                .unwrap()
                .get("w1:p1")
                .is_some_and(|session| session.has_text()),
            "the live preview's session stays in place"
        );
    }

    #[cfg(unix)]
    #[test]
    fn cancel_keeps_the_hold_guard_while_it_erases_a_kept_preview() {
        let dir = std::env::temp_dir().join(format!(
            "herdr-voice-preview-cancel-guard-{}",
            std::process::id()
        ));
        let marker = dir.join("erase-started");
        let release = dir.join("release-erase");
        std::fs::remove_dir_all(&dir).unwrap_or_default();
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let policy = format!(
            "if [ \"$2\" = send-keys ]; then : > {marker:?}; \
             while [ ! -f {release:?} ]; do sleep 1; done; fi"
        );
        let (engine, _calls) =
            crate::stt::tests_support::ScriptedSamples::new(&[Ok("spawn worker")]);
        let rig = PreviewRig::new(
            "cancel-guard-preview",
            &policy,
            false,
            false,
            preview_keys(100),
            fake_recognition(Err("the model file is not a model")),
            std::sync::Arc::new(engine),
        );
        rig.hold(PANE_1);
        rig.poll(2);
        rig.release();
        wait_for_journal(&rig.journal, "preview was kept", WITHIN);
        wait_for_idle(&rig.runtime);
        rig.set_box("w1:p1", "spawn worker");

        let runtime = std::sync::Arc::clone(&rig.runtime);
        let recorder = std::sync::Arc::clone(&rig.recorder);
        let cancelling =
            std::thread::spawn(move || answer(&request("cancel", b""), &recorder, &runtime).0);
        wait_until_ready("the erase's herdr call to start", || marker.exists());
        assert!(
            matches!(
                rig.runtime.hold.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            ),
            "cancel must hold the hold guard while it erases the preview"
        );
        std::fs::write(&release, b"go").expect("release the erase");
        let reply = cancelling.join().expect("cancel finishes");
        assert_eq!(reply, Reply::Ok("nothing to cancel".to_string()));
        assert_eq!(
            rig.herdr.calls(),
            vec![
                herdr_call(&["pane", "send-text", "w1:p1", "spawn worker"]),
                erased("w1:p1", 12),
            ]
        );
        std::fs::remove_dir_all(&dir).unwrap_or_default();
    }

    #[cfg(unix)]
    #[test]
    fn a_hold_below_the_minimum_neither_previews_nor_erases() {
        for held_ms in [0u64, 100] {
            let (engine, calls) =
                crate::stt::tests_support::ScriptedSamples::new(&[Ok("early words")]);
            let rig = PreviewRig::new(
                &format!("preview-tap-{held_ms}"),
                "",
                false,
                false,
                preview_keys(100),
                fake_recognition(Ok("fix the worklog entry")),
                std::sync::Arc::new(engine),
            );
            rig.ptt(PANE_1);
            wait_preview_parked(&rig.preview_clock, 1);
            if held_ms > 0 {
                rig.clock.advance(held_ms);
                rig.ptt(PANE_1);
            }
            rig.feed.push_tone(2.0);
            rig.preview_clock.advance(100);
            wait_preview_parked(&rig.preview_clock, 2);
            wait_for_preview_calls(&calls, 1);
            assert_eq!(
                rig.runtime.preview.display.get(),
                "early words",
                "the poller published a display text for the tap"
            );
            assert!(
                rig.herdr.calls().is_empty(),
                "a hold this short must not write into the box: {:?}",
                rig.herdr.calls()
            );
            rig.clock.advance(1_000);
            let lines = wait_for_journal(&rig.journal, "too short", WITHIN);
            wait_for_idle(&rig.runtime);
            assert!(lines.iter().any(|line| line.contains("too short")));
            assert!(
                rig.herdr.calls().is_empty(),
                "a discarded hold must not erase the box: {:?}",
                rig.herdr.calls()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_preview_gate_reads_the_configured_minimum_and_allows_the_exact_boundary() {
        for (min_hold_ms, repeat_at, expect_preview) in
            [(500u64, 400u64, false), (500, 500, true), (0, 0, true)]
        {
            let tag = format!("preview-min-{min_hold_ms}-{repeat_at}");
            let herdr = crate::delivery::tests_support::RecordingHerdr::new(&tag);
            let (engine, _calls) =
                crate::stt::tests_support::ScriptedSamples::new(&[Ok("spawn worker")]);
            let (mut runtime, clock) =
                runtime_with_clock(crate::delivery::tests_support::FakeDeliverer::ok(), false);
            runtime.deliverer = std::sync::Arc::new(herdr.deliverer());
            runtime.ptt.min_hold_ms = min_hold_ms;
            runtime.recognition = Ok(fake_recognition(Ok("fix the worklog entry")));
            let journal = std::sync::Arc::new(RecordingJournal::default());
            runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));
            let preview_clock = with_preview(
                &mut runtime,
                std::sync::Arc::new(engine),
                preview_keys(100),
                &journal,
            );
            let runtime = std::sync::Arc::new(runtime);
            let feed = crate::capture::tests_support::Feed::default();
            let recorder = std::sync::Arc::new(fed_recorder(&tag, &feed));
            let stop = std::sync::Arc::new(AtomicBool::new(false));
            let watcher = watcher_for(
                std::sync::Arc::clone(&recorder),
                std::sync::Arc::clone(&runtime),
                std::sync::Arc::clone(&stop),
            );
            answer(&request("ptt", PANE_1), &recorder, &runtime);
            wait_preview_parked(&preview_clock, 1);
            clock.advance(repeat_at);
            answer(&request("ptt", PANE_1), &recorder, &runtime);
            feed.push_tone(2.0);
            preview_clock.advance(100);
            wait_preview_parked(&preview_clock, 2);
            let preview_call = herdr_call(&["pane", "send-text", "w1:p1", "spawn worker"]);
            if expect_preview {
                assert_eq!(
                    herdr.calls(),
                    vec![preview_call.clone()],
                    "min_hold_ms={min_hold_ms} repeat_at={repeat_at}"
                );
            } else {
                assert_eq!(
                    herdr.calls(),
                    Vec::<Vec<String>>::new(),
                    "min_hold_ms={min_hold_ms} repeat_at={repeat_at}"
                );
            }
            clock.advance(1_000);
            if expect_preview {
                let calls = wait_herdr_calls(&herdr, 3);
                wait_for_idle(&runtime);
                assert_eq!(
                    calls,
                    vec![
                        preview_call,
                        erased("w1:p1", 12),
                        herdr_call(&["pane", "send-text", "w1:p1", "Fix the worklog entry"]),
                    ],
                    "min_hold_ms={min_hold_ms} repeat_at={repeat_at}"
                );
            } else {
                wait_for_journal(&journal, "too short", WITHIN);
                wait_for_idle(&runtime);
                assert_eq!(herdr.calls(), Vec::<Vec<String>>::new());
            }
            stop.store(true, Ordering::SeqCst);
            runtime.clock.wake();
            clock.advance(1);
            watcher.join().expect("the watcher ends");
        }
    }

    #[cfg(unix)]
    #[test]
    fn preview_disabled_sends_no_keys_for_any_take() {
        let (engine, calls) = crate::stt::tests_support::ScriptedSamples::new(&[Ok("never asked")]);
        let rig = PreviewRig::new(
            "preview-off-keys",
            "",
            false,
            false,
            crate::config::Preview::default(),
            fake_recognition(Ok("fix the worklog entry")),
            std::sync::Arc::new(engine),
        );
        assert!(!rig.runtime.preview.wanted());
        rig.ptt(PANE_1);
        assert!(
            rig.runtime.poller.lock().unwrap().is_none(),
            "no preview poller starts while preview is disabled"
        );
        assert!(
            rig.runtime.preview_sessions.lock().unwrap().is_empty(),
            "no preview session exists while preview is disabled"
        );
        rig.clock.advance(400);
        rig.ptt(PANE_1);
        rig.feed.push_tone(2.0);
        rig.preview_clock.advance(1_000);
        rig.release();
        let recorded = wait_herdr_calls(&rig.herdr, 1);
        wait_for_idle(&rig.runtime);
        assert_eq!(
            recorded,
            vec![vec!["pane", "send-text", "w1:p1", "Fix the worklog entry"]]
        );
        assert!(calls.lock().unwrap().is_empty());
        assert!(
            !recorded
                .iter()
                .any(|call| call.get(1).map(String::as_str) == Some("send-keys")),
            "{recorded:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_new_hold_replaces_a_kept_preview_in_the_same_pane_and_starts_empty_elsewhere() {
        for replace in [true, false] {
            let second_pane = if replace { "w1:p1" } else { "w1:p9" };
            let context: &[u8] = if replace {
                PANE_1
            } else {
                br#"{"focused_pane_id":"w1:p9"}"#
            };
            let (engine, _calls) = crate::stt::tests_support::ScriptedSamples::new(&[
                Ok("spawn worker"),
                Ok("hi there"),
            ]);
            let rig = PreviewRig::new(
                &format!("preview-carry-{replace}"),
                "",
                false,
                false,
                preview_keys(100),
                fake_recognition(Err("the model file is not a model")),
                std::sync::Arc::new(engine),
            );
            rig.hold(PANE_1);
            rig.poll(2);
            rig.release();
            wait_for_journal(&rig.journal, "preview was kept", WITHIN);
            wait_for_idle(&rig.runtime);
            if replace {
                rig.set_box("w1:p1", "spawn worker");
            }

            // The poller dropped at the end of the last take leaves its clock
            // woken, so the new poller's first wait returns at once, its tick
            // finds no audio, and it parks one interval past its first
            // deadline.
            rig.ptt(context);
            wait_preview_parked(&rig.preview_clock, 4);
            rig.clock.advance(400);
            rig.ptt(context);
            rig.feed.push_tone(2.0);
            rig.preview_clock.advance(200);
            wait_preview_parked(&rig.preview_clock, 5);
            let mut expected = vec![herdr_call(&["pane", "send-text", "w1:p1", "spawn worker"])];
            if replace {
                expected.push(erased("w1:p1", 12));
            }
            expected.push(herdr_call(&["pane", "send-text", second_pane, "hi there"]));
            assert_eq!(rig.herdr.calls(), expected, "replace={replace}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_dictate_to_another_pane_leaves_a_kept_preview_and_one_to_the_same_pane_replaces_it() {
        let (engine, _calls) =
            crate::stt::tests_support::ScriptedSamples::new(&[Ok("spawn worker")]);
        let rig = PreviewRig::new(
            "preview-dictate-pane",
            "",
            false,
            false,
            preview_keys(100),
            scripted_recognition(&[
                Err("the model file is not a model"),
                Ok("fix the worklog entry"),
                Ok("second take"),
            ]),
            std::sync::Arc::new(engine),
        );
        rig.hold(PANE_1);
        rig.poll(2);
        rig.release();
        wait_for_journal(&rig.journal, "preview was kept", WITHIN);
        wait_for_idle(&rig.runtime);
        rig.set_box("w1:p1", "spawn worker");

        let other = request(
            "dictate",
            br#"{"focused_pane_id":"w1:p9","focused_pane_agent":"claude"}"#,
        );
        assert_eq!(
            answer(&other, &rig.recorder, &rig.runtime).0,
            Reply::Ok("recording for w1:p9".to_string())
        );
        rig.feed.push_tone(1.0);
        let (reply, _) = answer(&other, &rig.recorder, &rig.runtime);
        assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
        assert_eq!(
            rig.herdr.calls(),
            vec![
                herdr_call(&["pane", "send-text", "w1:p1", "spawn worker"]),
                herdr_call(&["pane", "send-text", "w1:p9", "Fix the worklog entry"]),
            ],
            "a dictate to another pane leaves the kept preview alone"
        );
        assert!(
            rig.runtime
                .preview_sessions
                .lock()
                .unwrap()
                .get("w1:p1")
                .is_some_and(|session| session.has_text()),
            "the kept preview is still tracked after a dictation elsewhere"
        );

        let same = request(
            "dictate",
            br#"{"focused_pane_id":"w1:p1","focused_pane_agent":"claude"}"#,
        );
        assert_eq!(
            answer(&same, &rig.recorder, &rig.runtime).0,
            Reply::Ok("recording for w1:p1".to_string())
        );
        rig.feed.push_tone(1.0);
        let (reply, _) = answer(&same, &rig.recorder, &rig.runtime);
        assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
        assert_eq!(
            rig.herdr.calls(),
            vec![
                herdr_call(&["pane", "send-text", "w1:p1", "spawn worker"]),
                herdr_call(&["pane", "send-text", "w1:p9", "Fix the worklog entry"]),
                erased("w1:p1", 12),
                herdr_call(&["pane", "send-text", "w1:p1", "Second take"]),
            ]
        );
        assert!(rig.runtime.preview_sessions.lock().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn failed_preview_sends_are_journaled_once_and_the_erase_uses_only_what_was_sent() {
        let policy = "case \"$2\" in send-text) case \"$4\" in *\" tasks\"*) \
             printf '%s\\n' '{\"error\":{\"code\":\"pane_busy\",\"message\":\"busy\"}}'; \
             exit 1;; esac;; esac";
        let (engine, _calls) = crate::stt::tests_support::ScriptedSamples::new(&[
            Ok("spawn worker"),
            Ok("spawn worker tasks"),
            Ok("spawn worker tasks in parallel"),
        ]);
        let rig = PreviewRig::new(
            "preview-fail-text-d",
            policy,
            false,
            false,
            preview_keys(100),
            fake_recognition(Ok("fix the worklog entry")),
            std::sync::Arc::new(engine),
        );
        rig.hold(PANE_1);
        rig.poll(2);
        rig.poll(3);
        rig.poll(4);
        rig.release();
        let calls = wait_herdr_calls(&rig.herdr, 5);
        wait_for_idle(&rig.runtime);
        assert_eq!(
            calls,
            vec![
                herdr_call(&["pane", "send-text", "w1:p1", "spawn worker"]),
                herdr_call(&["pane", "send-text", "w1:p1", " tasks"]),
                herdr_call(&["pane", "send-text", "w1:p1", " tasks in parallel"]),
                erased("w1:p1", 12),
                herdr_call(&["pane", "send-text", "w1:p1", "Fix the worklog entry"]),
            ]
        );
        let lines = rig.journal.0.lock().unwrap().clone();
        let failures: Vec<&String> = lines
            .iter()
            .filter(|line| line.starts_with("preview delivery failed:"))
            .collect();
        assert_eq!(failures.len(), 1, "{lines:?}");
        assert!(failures[0].contains("w1:p1"), "{failures:?}");
        assert!(failures[0].contains("pane_busy"), "{failures:?}");
    }

    #[cfg(unix)]
    #[test]
    fn failed_preview_backspaces_leave_the_successfully_sent_text_for_the_final_erase() {
        let policy = "if [ \"$2\" = send-keys ]; then \
             printf '%s\\n' '{\"error\":{\"code\":\"pane_busy\",\"message\":\"busy\"}}'; \
             exit 1; fi";
        let (engine, _calls) = crate::stt::tests_support::ScriptedSamples::new(&[
            Ok("spawn worker tas"),
            Ok("spawn worker tasks in"),
        ]);
        let rig = PreviewRig::new(
            "preview-fail-keys-d",
            policy,
            false,
            false,
            preview_keys(100),
            fake_recognition(Ok("fix the worklog entry")),
            std::sync::Arc::new(engine),
        );
        rig.hold(PANE_1);
        rig.poll(2);
        rig.poll(3);
        rig.release();
        let calls = wait_herdr_calls(&rig.herdr, 4);
        wait_for_idle(&rig.runtime);
        assert_eq!(
            calls,
            vec![
                herdr_call(&["pane", "send-text", "w1:p1", "spawn worker tas"]),
                erased("w1:p1", 3),
                erased("w1:p1", 16),
                herdr_call(&["pane", "send-text", "w1:p1", "Fix the worklog entry"]),
            ]
        );
        let lines = rig.journal.0.lock().unwrap().clone();
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.starts_with("preview delivery failed:"))
                .count(),
            1,
            "two failed calls are recorded once per take: {lines:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn preview_calls_name_the_pinned_pane_whatever_the_focus_does() {
        let (engine, _calls) = crate::stt::tests_support::ScriptedSamples::new(&[
            Ok("spawn worker"),
            Ok("spawn worker tasks"),
        ]);
        let rig = PreviewRig::new(
            "preview-pinned",
            "",
            false,
            false,
            preview_keys(100),
            fake_recognition(Ok("fix the worklog entry")),
            std::sync::Arc::new(engine),
        );
        rig.ptt(PANE_1);
        wait_preview_parked(&rig.preview_clock, 1);
        rig.clock.advance(400);
        let (reply, _) = answer(
            &request("ptt", br#"{"focused_pane_id":"w1:p9"}"#),
            &rig.recorder,
            &rig.runtime,
        );
        assert_eq!(reply, Reply::Ok("holding for w1:p1".to_string()));
        rig.poll(2);
        rig.poll(3);
        rig.release();
        let calls = wait_herdr_calls(&rig.herdr, 4);
        wait_for_idle(&rig.runtime);
        assert_eq!(
            calls,
            vec![
                herdr_call(&["pane", "send-text", "w1:p1", "spawn worker"]),
                herdr_call(&["pane", "send-text", "w1:p1", " tasks"]),
                erased("w1:p1", 18),
                herdr_call(&["pane", "send-text", "w1:p1", "Fix the worklog entry"]),
            ]
        );
        assert!(
            !calls
                .iter()
                .any(|call| call.iter().any(|arg| arg.contains("w1:p9"))),
            "no call followed the focus change: {calls:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_preview_erase_runs_on_the_watcher_before_delivery_and_no_call_follows() {
        let (engine, engine_calls) =
            crate::stt::tests_support::ScriptedSamples::new(&[Ok("spawn worker")]);
        let rig = PreviewRig::new(
            "preview-erase-order",
            "",
            false,
            false,
            preview_keys(100),
            fake_recognition(Ok("fix the worklog entry")),
            std::sync::Arc::new(engine),
        );
        rig.hold(PANE_1);
        rig.poll(2);
        assert_eq!(
            rig.herdr.calls(),
            vec![vec!["pane", "send-text", "w1:p1", "spawn worker"]],
            "while the poller runs it only types; the erase is not on its thread"
        );
        rig.release();
        let calls = wait_herdr_calls(&rig.herdr, 3);
        wait_for_idle(&rig.runtime);
        assert_eq!(
            calls,
            vec![
                herdr_call(&["pane", "send-text", "w1:p1", "spawn worker"]),
                erased("w1:p1", 12),
                herdr_call(&["pane", "send-text", "w1:p1", "Fix the worklog entry"]),
            ]
        );
        let requests = engine_calls.lock().unwrap().len();
        rig.preview_clock.advance(1_000);
        assert_eq!(
            engine_calls.lock().unwrap().len(),
            requests,
            "no preview request runs after end_take returned"
        );
        assert_eq!(rig.herdr.calls().len(), 3);
    }

    #[cfg(unix)]
    #[test]
    fn erasing_in_a_pane_never_takes_a_live_holds_preview_session() {
        for opening in [false, true] {
            let herdr = crate::delivery::tests_support::RecordingHerdr::new(&format!(
                "erase-live-{opening}"
            ));
            let (mut runtime, _clock) =
                runtime_with_clock(crate::delivery::tests_support::FakeDeliverer::ok(), false);
            runtime.deliverer = std::sync::Arc::new(herdr.deliverer());
            let deliverer = std::sync::Arc::new(crate::delivery::PreviewDeliverer::new(
                "w1:p1",
                std::sync::Arc::clone(&runtime.deliverer),
            ));
            deliverer.show("spawn worker").expect("show");
            let journal = std::sync::Arc::new(RecordingJournal::default());
            let session = std::sync::Arc::new(PreviewSession::new(
                std::sync::Arc::clone(&deliverer),
                std::sync::Arc::new(TestJournal(journal)),
            ));
            runtime
                .preview_sessions
                .lock()
                .unwrap()
                .insert("w1:p1".to_string(), std::sync::Arc::clone(&session));
            let hold = crate::ptt::Hold {
                target: "w1:p1".to_string(),
                cwd: None,
                agent: None,
                tab: None,
                began: 0,
                last_poke: 0,
                pokes: 1,
                end_press: None,
                cancelled: false,
            };
            *runtime.hold.lock().unwrap() = if opening {
                crate::ptt::HoldState::Opening(hold)
            } else {
                crate::ptt::HoldState::Live(hold)
            };
            let before = herdr.calls();
            erase_preview_in(&runtime, "w1:p1");
            assert_eq!(
                herdr.calls(),
                before,
                "a live hold's preview is never erased by another take"
            );
            assert!(
                runtime
                    .preview_sessions
                    .lock()
                    .unwrap()
                    .contains_key("w1:p1"),
                "the live preview's session stays tracked"
            );
            assert!(session.has_text());
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_erase_failure_after_a_kept_preview_is_journaled_for_the_new_action() {
        let policy = "case \"$2\" in send-text) case \"$4\" in *\" tasks\"*) \
             printf '%s\\n' '{\"error\":{\"code\":\"pane_busy\",\"message\":\"busy\"}}'; \
             exit 1;; esac;; \
             send-keys) printf '%s\\n' '{\"error\":{\"code\":\"pane_busy\",\"message\":\"busy\"}}'; \
             exit 1;; esac";
        for mode in ["cancel", "dictate"] {
            let (engine, _calls) = crate::stt::tests_support::ScriptedSamples::new(&[
                Ok("spawn worker"),
                Ok("spawn worker tasks"),
            ]);
            let rig = PreviewRig::new(
                &format!("preview-reset-report-{mode}"),
                policy,
                false,
                false,
                preview_keys(100),
                scripted_recognition(&[
                    Err("the model file is not a model"),
                    Ok("fix the worklog entry"),
                ]),
                std::sync::Arc::new(engine),
            );
            rig.hold(PANE_1);
            rig.poll(2);
            rig.poll(3);
            rig.release();
            wait_for_journal(&rig.journal, "preview was kept", WITHIN);
            wait_for_idle(&rig.runtime);
            assert_eq!(
                rig.journal
                    .0
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|line| line.starts_with("preview delivery failed:"))
                    .count(),
                1,
                "the hold's failed send-text is journaled once"
            );
            rig.set_box("w1:p1", "spawn worker");

            if mode == "cancel" {
                let (reply, _) = answer(&request("cancel", b""), &rig.recorder, &rig.runtime);
                assert_eq!(reply, Reply::Ok("nothing to cancel".to_string()));
            } else {
                let dictate = request("dictate", PANE_1_AGENT);
                assert_eq!(
                    answer(&dictate, &rig.recorder, &rig.runtime).0,
                    Reply::Ok("recording for w1:p1".to_string())
                );
                rig.feed.push_tone(1.0);
                let (reply, _) = answer(&dictate, &rig.recorder, &rig.runtime);
                assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
            }
            let lines = rig.journal.0.lock().unwrap().clone();
            assert_eq!(
                lines
                    .iter()
                    .filter(|line| line.starts_with("preview delivery failed:"))
                    .count(),
                1,
                "the hold's failure line is not doubled ({mode}): {lines:?}"
            );
            let failed_erase: Vec<&String> = lines
                .iter()
                .filter(|line| line.starts_with("preview erase failed:"))
                .collect();
            assert_eq!(
                failed_erase.len(),
                1,
                "the new action's failed erase is journaled once ({mode}): {lines:?}"
            );
            assert!(
                failed_erase[0].contains("pane_busy"),
                "{mode}: {failed_erase:?}"
            );
            assert!(
                !failed_erase[0].contains("the take continues"),
                "{mode}: a new action's erase failure does not claim a take continues: {failed_erase:?}"
            );
            if mode == "cancel" {
                assert!(
                    failed_erase[0].contains("press cancel to clear it"),
                    "{failed_erase:?}"
                );
                assert!(
                    preview_has_text(&rig.runtime, Some("w1:p1")),
                    "a failed cancel erase keeps the preview tracked"
                );
                assert!(
                    rig.runtime
                        .preview_sessions
                        .lock()
                        .unwrap()
                        .get("w1:p1")
                        .is_some_and(|session| session.has_text()),
                    "the session stays in the map for the next cancel"
                );
            } else {
                assert!(
                    failed_erase[0].contains("ahead of the delivered text"),
                    "{failed_erase:?}"
                );
            }
            let calls = rig.herdr.calls();
            assert_eq!(
                calls
                    .iter()
                    .filter(|call| call.get(1).map(String::as_str) == Some("send-keys"))
                    .count(),
                1,
                "the erase ran once ({mode}): {calls:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_hold_and_cancel_are_refused_while_a_dictation_is_being_transcribed() {
        let gate = std::sync::Arc::new(crate::gate::Gate::default());
        let recognition: Box<dyn crate::stt::Engine + Send + Sync> =
            Box::new(crate::stt::tests_support::BlockingFake {
                gate: std::sync::Arc::clone(&gate),
                text: "fix the worklog entry".to_string(),
            });
        let (engine, _calls) =
            crate::stt::tests_support::ScriptedSamples::new(&[Ok("spawn worker")]);
        let rig = PreviewRig::new(
            "dictation-pipeline-busy",
            "",
            false,
            false,
            preview_keys(100),
            recognition,
            std::sync::Arc::new(engine),
        );
        let dictate = request("dictate", PANE_1_AGENT);
        assert_eq!(
            answer(&dictate, &rig.recorder, &rig.runtime).0,
            Reply::Ok("recording for w1:p1".to_string())
        );
        rig.feed.push_tone(1.0);
        let runtime = std::sync::Arc::clone(&rig.runtime);
        let recorder = std::sync::Arc::clone(&rig.recorder);
        let finishing = std::thread::spawn(move || answer(&dictate, &recorder, &runtime).0);
        gate.wait_until_entered();

        let (reply, _) = answer(&request("ptt", PANE_1), &rig.recorder, &rig.runtime);
        assert_eq!(
            reply,
            Reply::Error(
                "the dictation for w1:p1 is still being transcribed; \
                 hold the key again once it lands"
                    .to_string()
            )
        );
        let (reply, _) = answer(&request("cancel", b""), &rig.recorder, &rig.runtime);
        assert_eq!(
            reply,
            Reply::Error(
                "the dictation for w1:p1 is still being transcribed; wait for it to land"
                    .to_string()
            )
        );
        let (reply, _) = answer(
            &request("dictate", PANE_1_AGENT),
            &rig.recorder,
            &rig.runtime,
        );
        assert_eq!(
            reply,
            Reply::Error(
                "the dictation for w1:p1 is still being transcribed; wait for it to land"
                    .to_string()
            )
        );
        assert!(rig.herdr.calls().is_empty(), "{:?}", rig.herdr.calls());
        assert!(
            rig.runtime.preview_sessions.lock().unwrap().is_empty(),
            "the refused hold started no preview session"
        );

        gate.open();
        let reply = finishing.join().expect("the dictation finishes");
        assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
        assert_eq!(
            rig.herdr.calls(),
            vec![herdr_call(&[
                "pane",
                "send-text",
                "w1:p1",
                "Fix the worklog entry"
            ])]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_hold_with_no_preview_text_does_not_claim_a_preview_was_kept() {
        let (engine, _calls) =
            crate::stt::tests_support::ScriptedSamples::new(&[Ok("never shown")]);
        let rig = PreviewRig::new(
            "preview-kept-empty",
            "",
            false,
            true,
            preview_keys(100),
            fake_recognition(Err("the model file is not a model")),
            std::sync::Arc::new(engine),
        );
        rig.hold(PANE_1);
        rig.release();
        let lines = wait_for_journal(&rig.journal, "the take failed", WITHIN);
        let calls = wait_herdr_calls(&rig.herdr, 1);
        wait_for_idle(&rig.runtime);
        assert!(
            !lines.iter().any(|line| line.contains("preview was kept")),
            "nothing was typed, so no preview was kept: {lines:?}"
        );
        let toast = calls
            .iter()
            .find(|call| call.first().map(String::as_str) == Some("notification"))
            .unwrap_or_else(|| panic!("the failure is toasted: {calls:?}"));
        assert!(!toast[4].contains("preview was kept"), "{toast:?}");
        assert!(
            rig.runtime
                .preview_sessions
                .lock()
                .unwrap()
                .get("w1:p1")
                .is_some_and(|session| !session.has_text()),
            "the session exists with no text sent"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_begin_hook_sets_the_display_before_calling_on_display() {
        let clock = std::sync::Arc::new(crate::ptt::tests_support::TestClock::default());
        let (engine, _calls) =
            crate::stt::tests_support::ScriptedSamples::new(&[Ok("first words")]);
        let preview = crate::preview::Runtime {
            keys: preview_keys(100),
            engine: Some(std::sync::Arc::new(engine)),
            clock: std::sync::Arc::clone(&clock) as std::sync::Arc<dyn crate::ptt::Clock>,
            journal: std::sync::Arc::new(StderrJournal),
            ..crate::preview::Runtime::default()
        };
        let display = preview.display.clone();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let recorded = std::sync::Arc::clone(&seen);
        let sink = crate::capture::Sink::default();
        let snapshot = crate::capture::Snapshot::new(
            sink.clone(),
            crate::capture::Format {
                rate: 48_000,
                channels: 1,
            },
        );
        let mut poller = preview
            .begin(
                snapshot,
                Box::new(move |text: String| {
                    recorded
                        .lock()
                        .unwrap()
                        .push(format!("{text}|{}", display.get()));
                }),
            )
            .expect("the poller starts");
        wait_until_ready("the poller to park", || clock.waits() >= 1);
        sink.push(crate::capture::Event::Samples(vec![0.1; 48_000]));
        clock.advance(100);
        wait_until_ready("the display callback", || !seen.lock().unwrap().is_empty());
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            ["first words|first words"],
            "on_display must see the text display.set just published"
        );
        poller.stop().expect("the poller stops");
    }

    #[cfg(unix)]
    #[test]
    fn a_wedged_herdr_during_a_hold_does_not_hold_the_end_past_the_send_bound() {
        let marker = std::env::temp_dir().join(format!(
            "herdr-voice-preview-wedge-marker-{}",
            std::process::id()
        ));
        std::fs::remove_file(&marker).unwrap_or_default();
        let policy = "if [ \"$1\" = pane ]; then sleep 30; fi";
        let herdr =
            crate::delivery::tests_support::RecordingHerdr::with_policy("preview-wedge", policy);
        let (engine, preview_calls) =
            crate::stt::tests_support::ScriptedSamples::new(&[Ok("spawn worker")]);
        let (mut runtime, clock) =
            runtime_with_clock(crate::delivery::tests_support::FakeDeliverer::ok(), false);
        runtime.deliverer = std::sync::Arc::new(SignallingDeliverer {
            started: marker.clone(),
            inner: herdr
                .deliverer()
                .with_bound(std::time::Duration::from_millis(200)),
        });
        runtime.recognition = Ok(fake_recognition(Ok("fix the worklog entry")));
        let journal = std::sync::Arc::new(RecordingJournal::default());
        runtime.journal = Box::new(TestJournal(std::sync::Arc::clone(&journal)));
        let preview_clock = with_preview(
            &mut runtime,
            std::sync::Arc::new(engine),
            preview_keys(100),
            &journal,
        );
        let runtime = std::sync::Arc::new(runtime);
        let feed = crate::capture::tests_support::Feed::default();
        let recorder = std::sync::Arc::new(fed_recorder("preview-wedge", &feed));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let watcher = watcher_for(
            std::sync::Arc::clone(&recorder),
            std::sync::Arc::clone(&runtime),
            std::sync::Arc::clone(&stop),
        );

        answer(&request("ptt", PANE_1), &recorder, &runtime);
        wait_preview_parked(&preview_clock, 1);
        clock.advance(400);
        answer(&request("ptt", PANE_1), &recorder, &runtime);
        feed.push_tone(2.0);
        preview_clock.advance(100);
        wait_for_preview_calls(&preview_calls, 1);
        wait_until_ready("the wedged herdr call to start", || marker.exists());

        let released = std::time::Instant::now();
        clock.advance(1_000);
        wait_for_journal(&journal, "preview delivery failed", WITHIN);
        wait_for_idle(&runtime);
        assert!(
            released.elapsed() < std::time::Duration::from_secs(3),
            "end_take was held for {:?} by a herdr whose call bound is 200 ms",
            released.elapsed()
        );
        let lines = journal.0.lock().unwrap().clone();
        let preview_failures: Vec<&String> = lines
            .iter()
            .filter(|line| line.starts_with("preview delivery failed:"))
            .collect();
        assert_eq!(preview_failures.len(), 1, "{lines:?}");
        assert!(
            preview_failures[0].contains("did not answer within 200 milliseconds"),
            "the preview call hit the send bound: {}",
            preview_failures[0]
        );
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("delivery failed:")),
            "{lines:?}"
        );
        assert!(
            !herdr
                .calls()
                .iter()
                .any(|call| call.get(1).map(String::as_str) == Some("send-keys")),
            "no text was sent, so nothing is erased: {:?}",
            herdr.calls()
        );
        stop.store(true, Ordering::SeqCst);
        runtime.clock.wake();
        clock.advance(1);
        watcher.join().expect("the watcher ends");
        std::fs::remove_file(&marker).unwrap_or_default();
    }

    #[cfg(unix)]
    #[test]
    fn a_kept_preview_whose_box_changed_is_left_in_place_with_one_journal_line() {
        for (case, box_text) in [
            ("typed-after", "spawn worker tasks"),
            ("typed-after-more", "spawn worker and more"),
            ("typed-after-with-a-prefix-word", "spawn worker spawn"),
            ("cleared", ""),
            ("replaced", "something else"),
            ("cleared-output-ending-in-a-prefix", "wrote files"),
        ] {
            let (engine, _calls) =
                crate::stt::tests_support::ScriptedSamples::new(&[Ok("spawn worker")]);
            let rig = PreviewRig::new(
                &format!("preview-changed-{case}"),
                "",
                false,
                false,
                preview_keys(100),
                fake_recognition(Err("the model file is not a model")),
                std::sync::Arc::new(engine),
            );
            rig.hold(PANE_1);
            rig.poll(2);
            rig.release();
            wait_for_journal(&rig.journal, "preview was kept", WITHIN);
            wait_for_idle(&rig.runtime);
            rig.set_box("w1:p1", box_text);
            let before_calls = rig.herdr.calls();
            let before_lines = rig.journal.0.lock().unwrap().len();
            let (reply, _) = answer(&request("cancel", b""), &rig.recorder, &rig.runtime);
            assert_eq!(reply, Reply::Ok("nothing to cancel".to_string()));
            assert_eq!(
                rig.herdr.calls(),
                before_calls,
                "{case}: a changed box is never backspaced into"
            );
            let lines = rig.journal.0.lock().unwrap().clone();
            assert_eq!(lines.len(), before_lines + 1, "{case}: {lines:?}");
            assert!(
                lines.last().unwrap().contains("left in place"),
                "{case}: one journal line says the preview was left in place: {:?}",
                lines.last()
            );
            assert!(
                !preview_has_text(&rig.runtime, None),
                "{case}: a changed box is forgotten"
            );
            assert!(
                rig.runtime.preview_sessions.lock().unwrap().is_empty(),
                "{case}: no session is left tracking a changed box"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_kept_preview_deleted_by_hand_to_a_prefix_erases_only_the_matched_prefix() {
        let (engine, _calls) =
            crate::stt::tests_support::ScriptedSamples::new(&[Ok("spawn worker")]);
        let rig = PreviewRig::new(
            "preview-kept-prefix",
            "",
            false,
            false,
            preview_keys(100),
            fake_recognition(Err("the model file is not a model")),
            std::sync::Arc::new(engine),
        );
        rig.hold(PANE_1);
        rig.poll(2);
        rig.release();
        wait_for_journal(&rig.journal, "preview was kept", WITHIN);
        wait_for_idle(&rig.runtime);
        rig.set_box("w1:p1", "spawn wor");
        let (reply, _) = answer(&request("cancel", b""), &rig.recorder, &rig.runtime);
        assert_eq!(reply, Reply::Ok("nothing to cancel".to_string()));
        assert_eq!(
            rig.herdr.calls(),
            vec![
                herdr_call(&["pane", "send-text", "w1:p1", "spawn worker"]),
                erased("w1:p1", 9),
            ],
            "only the matched prefix's graphemes are erased"
        );
        assert!(!preview_has_text(&rig.runtime, None));
        assert!(rig.runtime.preview_sessions.lock().unwrap().is_empty());
        let calls = rig.herdr.calls().len();
        let (reply, _) = answer(&request("cancel", b""), &rig.recorder, &rig.runtime);
        assert_eq!(reply, Reply::Ok("nothing to cancel".to_string()));
        assert_eq!(rig.herdr.calls().len(), calls, "nothing was left to erase");
    }

    #[cfg(unix)]
    #[test]
    fn a_kept_preview_whose_pane_read_fails_erases_nothing_and_journals_once() {
        let (engine, _calls) =
            crate::stt::tests_support::ScriptedSamples::new(&[Ok("spawn worker")]);
        let rig = PreviewRig::new(
            "preview-read-fails",
            "",
            false,
            false,
            preview_keys(100),
            fake_recognition(Err("the model file is not a model")),
            std::sync::Arc::new(engine),
        );
        rig.hold(PANE_1);
        rig.poll(2);
        rig.release();
        wait_for_journal(&rig.journal, "preview was kept", WITHIN);
        wait_for_idle(&rig.runtime);
        rig.set_box("w1:p1", "spawn worker");
        rig.fail_reads();
        let before_calls = rig.herdr.calls();
        let before_lines = rig.journal.0.lock().unwrap().len();
        let (reply, _) = answer(&request("cancel", b""), &rig.recorder, &rig.runtime);
        assert_eq!(reply, Reply::Ok("nothing to cancel".to_string()));
        assert_eq!(
            rig.herdr.calls(),
            before_calls,
            "a failed read never falls through to a blind erase"
        );
        let lines = rig.journal.0.lock().unwrap().clone();
        assert_eq!(lines.len(), before_lines + 1, "{lines:?}");
        assert!(
            lines
                .last()
                .unwrap()
                .contains("reading the input box failed"),
            "{:?}",
            lines.last()
        );
        assert!(
            preview_has_text(&rig.runtime, None),
            "the preview stays tracked so a later cancel can retry"
        );
        assert!(
            rig.runtime
                .preview_sessions
                .lock()
                .unwrap()
                .get("w1:p1")
                .is_some_and(|session| session.has_text()),
            "the session is still tracked with its text"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_new_hold_leaves_a_kept_preview_with_text_typed_after_it_in_place() {
        let (engine, _calls) =
            crate::stt::tests_support::ScriptedSamples::new(&[Ok("spawn worker"), Ok("hi there")]);
        let rig = PreviewRig::new(
            "preview-new-hold-changed",
            "",
            false,
            false,
            preview_keys(100),
            fake_recognition(Err("the model file is not a model")),
            std::sync::Arc::new(engine),
        );
        rig.hold(PANE_1);
        rig.poll(2);
        rig.release();
        wait_for_journal(&rig.journal, "preview was kept", WITHIN);
        wait_for_idle(&rig.runtime);
        rig.set_box("w1:p1", "spawn worker tasks");
        let before_lines = rig.journal.0.lock().unwrap().len();
        rig.ptt(PANE_1);
        wait_preview_parked(&rig.preview_clock, 4);
        rig.clock.advance(400);
        rig.ptt(PANE_1);
        rig.feed.push_tone(2.0);
        rig.preview_clock.advance(200);
        wait_preview_parked(&rig.preview_clock, 5);
        assert_eq!(
            rig.herdr.calls(),
            vec![
                herdr_call(&["pane", "send-text", "w1:p1", "spawn worker"]),
                herdr_call(&["pane", "send-text", "w1:p1", "hi there"]),
            ],
            "a changed box is not erased by the new hold's preview"
        );
        let lines = rig.journal.0.lock().unwrap().clone();
        assert_eq!(lines.len(), before_lines + 1, "{lines:?}");
        assert!(
            lines.last().unwrap().contains("left in place"),
            "{:?}",
            lines.last()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_new_hold_erases_only_the_prefix_a_kept_preview_still_shows() {
        let (engine, _calls) =
            crate::stt::tests_support::ScriptedSamples::new(&[Ok("spawn worker"), Ok("hi there")]);
        let rig = PreviewRig::new(
            "preview-new-hold-prefix",
            "",
            false,
            false,
            preview_keys(100),
            fake_recognition(Err("the model file is not a model")),
            std::sync::Arc::new(engine),
        );
        rig.hold(PANE_1);
        rig.poll(2);
        rig.release();
        wait_for_journal(&rig.journal, "preview was kept", WITHIN);
        wait_for_idle(&rig.runtime);
        rig.set_box("w1:p1", "spawn wor");
        rig.ptt(PANE_1);
        wait_preview_parked(&rig.preview_clock, 4);
        rig.clock.advance(400);
        rig.ptt(PANE_1);
        rig.feed.push_tone(2.0);
        rig.preview_clock.advance(200);
        wait_preview_parked(&rig.preview_clock, 5);
        assert_eq!(
            rig.herdr.calls(),
            vec![
                herdr_call(&["pane", "send-text", "w1:p1", "spawn worker"]),
                erased("w1:p1", 9),
                herdr_call(&["pane", "send-text", "w1:p1", "hi there"]),
            ],
            "the new hold erases only the matched prefix and types its own text"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_new_hold_survives_a_failed_pane_read_of_the_kept_preview() {
        let (engine, _calls) =
            crate::stt::tests_support::ScriptedSamples::new(&[Ok("spawn worker"), Ok("hi there")]);
        let rig = PreviewRig::new(
            "preview-new-hold-read-fails",
            "",
            false,
            false,
            preview_keys(100),
            fake_recognition(Err("the model file is not a model")),
            std::sync::Arc::new(engine),
        );
        rig.hold(PANE_1);
        rig.poll(2);
        rig.release();
        wait_for_journal(&rig.journal, "preview was kept", WITHIN);
        wait_for_idle(&rig.runtime);
        rig.set_box("w1:p1", "spawn worker");
        rig.fail_reads();
        let before_lines = rig.journal.0.lock().unwrap().len();
        rig.ptt(PANE_1);
        wait_preview_parked(&rig.preview_clock, 4);
        rig.clock.advance(400);
        rig.ptt(PANE_1);
        rig.feed.push_tone(2.0);
        rig.preview_clock.advance(200);
        wait_preview_parked(&rig.preview_clock, 5);
        assert_eq!(
            rig.herdr.calls(),
            vec![
                herdr_call(&["pane", "send-text", "w1:p1", "spawn worker"]),
                herdr_call(&["pane", "send-text", "w1:p1", "hi there"]),
            ],
            "an unreadable box is never erased by the new hold's preview"
        );
        let lines = rig.journal.0.lock().unwrap().clone();
        assert_eq!(lines.len(), before_lines + 1, "{lines:?}");
        assert!(
            lines
                .last()
                .unwrap()
                .contains("reading the input box failed"),
            "{:?}",
            lines.last()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_hold_in_another_pane_keeps_a_kept_preview_tracked_for_cancel() {
        let (engine, _calls) =
            crate::stt::tests_support::ScriptedSamples::new(&[Ok("spawn worker"), Ok("hi there")]);
        let rig = PreviewRig::new(
            "preview-kept-other-pane",
            "",
            false,
            false,
            preview_keys(100),
            scripted_recognition(&[
                Err("the model file is not a model"),
                Ok("fix the worklog entry"),
            ]),
            std::sync::Arc::new(engine),
        );
        rig.set_box("w1:p1", "spawn worker");
        rig.hold(PANE_1);
        rig.poll(2);
        rig.release();
        wait_for_journal(&rig.journal, "preview was kept", WITHIN);
        wait_for_idle(&rig.runtime);

        let pane_9 = br#"{"focused_pane_id":"w1:p9"}"#;
        rig.ptt(pane_9);
        wait_preview_parked(&rig.preview_clock, 4);
        rig.clock.advance(400);
        rig.ptt(pane_9);
        rig.feed.push_tone(2.0);
        rig.preview_clock.advance(200);
        wait_preview_parked(&rig.preview_clock, 5);
        rig.release();
        let calls = wait_herdr_calls(&rig.herdr, 4);
        wait_for_idle(&rig.runtime);
        assert_eq!(
            calls,
            vec![
                herdr_call(&["pane", "send-text", "w1:p1", "spawn worker"]),
                herdr_call(&["pane", "send-text", "w1:p9", "hi there"]),
                erased("w1:p9", 8),
                herdr_call(&["pane", "send-text", "w1:p9", "Fix the worklog entry"]),
            ]
        );
        {
            let sessions = rig.runtime.preview_sessions.lock().unwrap();
            assert!(
                sessions
                    .get("w1:p1")
                    .is_some_and(|session| session.has_text()),
                "the preview kept in pane A stays tracked after a hold in pane B"
            );
            assert!(
                !sessions.contains_key("w1:p9"),
                "pane B's session ended with its take"
            );
        }
        let (reply, _) = answer(&request("cancel", b""), &rig.recorder, &rig.runtime);
        assert_eq!(reply, Reply::Ok("nothing to cancel".to_string()));
        let calls = rig.herdr.calls();
        assert_eq!(
            calls.last(),
            Some(&erased("w1:p1", 12)),
            "cancel erases pane A's kept preview: {calls:?}"
        );
        assert!(rig.runtime.preview_sessions.lock().unwrap().is_empty());
        assert!(!preview_has_text(&rig.runtime, None));
    }

    #[cfg(unix)]
    #[test]
    fn preview_has_text_stays_true_while_any_tracked_pane_holds_text() {
        let (engine, _calls) =
            crate::stt::tests_support::ScriptedSamples::new(&[Ok("spawn worker")]);
        let rig = PreviewRig::new(
            "preview-has-text-any-pane",
            "",
            false,
            false,
            preview_keys(100),
            scripted_recognition(&[
                Err("the model file is not a model"),
                Err("the model file is not a model"),
            ]),
            std::sync::Arc::new(engine),
        );
        rig.set_box("w1:p1", "spawn worker");
        assert!(!preview_has_text(&rig.runtime, None));
        rig.hold(PANE_1);
        rig.poll(2);
        rig.release();
        wait_for_journal(&rig.journal, "preview was kept", WITHIN);
        wait_for_idle(&rig.runtime);
        assert!(preview_has_text(&rig.runtime, None));

        let pane_9 = br#"{"focused_pane_id":"w1:p9"}"#;
        rig.ptt(pane_9);
        wait_preview_parked(&rig.preview_clock, 4);
        rig.clock.advance(400);
        rig.ptt(pane_9);
        rig.release();
        wait_for_idle(&rig.runtime);
        assert!(
            preview_has_text(&rig.runtime, None),
            "pane A's kept preview still holds text after a hold in pane B"
        );
        {
            let sessions = rig.runtime.preview_sessions.lock().unwrap();
            assert!(
                sessions
                    .get("w1:p1")
                    .is_some_and(|session| session.has_text()),
                "pane A's session still holds text"
            );
            assert!(
                sessions
                    .get("w1:p9")
                    .is_some_and(|session| !session.has_text()),
                "pane B's session exists with no text sent"
            );
        }

        let (reply, _) = answer(&request("cancel", b""), &rig.recorder, &rig.runtime);
        assert_eq!(reply, Reply::Ok("nothing to cancel".to_string()));
        assert!(!preview_has_text(&rig.runtime, None));
        assert!(rig.runtime.preview_sessions.lock().unwrap().is_empty());
        assert_eq!(
            rig.herdr.calls(),
            vec![
                herdr_call(&["pane", "send-text", "w1:p1", "spawn worker"]),
                erased("w1:p1", 12),
            ],
            "cancel erases every tracked pane's kept preview"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_hold_pinned_to_another_pane_erases_there_before_delivery() {
        let (engine, _calls) =
            crate::stt::tests_support::ScriptedSamples::new(&[Ok("spawn worker")]);
        let rig = PreviewRig::new(
            "preview-other-pane-erase",
            "",
            false,
            false,
            preview_keys(100),
            fake_recognition(Ok("fix the worklog entry")),
            std::sync::Arc::new(engine),
        );
        let context: &[u8] = br#"{"focused_pane_id":"w1:p9"}"#;
        rig.hold(context);
        rig.poll(2);
        rig.release();
        let calls = wait_herdr_calls(&rig.herdr, 3);
        wait_for_idle(&rig.runtime);
        assert_eq!(
            calls,
            vec![
                herdr_call(&["pane", "send-text", "w1:p9", "spawn worker"]),
                erased("w1:p9", 12),
                herdr_call(&["pane", "send-text", "w1:p9", "Fix the worklog entry"]),
            ]
        );
    }

    #[test]
    fn begin_dictation_refuses_a_hold_or_a_claim_and_waits_out_a_transient_opening() {
        for ending in [false, true] {
            let runtime = fake_runtime("unused");
            let hold = crate::ptt::Hold {
                target: "w1:p1".to_string(),
                cwd: None,
                agent: None,
                tab: None,
                began: 0,
                last_poke: 0,
                pokes: 1,
                end_press: None,
                cancelled: false,
            };
            *runtime.hold.lock().unwrap() = if ending {
                crate::ptt::HoldState::Ending(hold)
            } else {
                crate::ptt::HoldState::Live(hold)
            };
            let error = begin_dictation(&runtime, "w1:p9").expect_err("a hold refuses dictation");
            assert!(error.contains("w1:p1"), "{error}");
            assert!(
                runtime.dictating.lock().unwrap().is_none(),
                "a refused dictation leaves no claim"
            );
        }

        let runtime = fake_runtime("unused");
        *runtime.dictating.lock().unwrap() = Some("w1:p7".to_string());
        let error =
            begin_dictation(&runtime, "w1:p9").expect_err("a claim refuses a second dictation");
        assert!(error.contains("w1:p7"), "{error}");
        assert_eq!(
            runtime.dictating.lock().unwrap().as_deref(),
            Some("w1:p7"),
            "a refused dictation leaves the existing claim alone"
        );

        let runtime = fake_runtime("unused");
        let hold = crate::ptt::Hold {
            target: "w1:p1".to_string(),
            cwd: None,
            agent: None,
            tab: None,
            began: 0,
            last_poke: 0,
            pokes: 1,
            end_press: None,
            cancelled: false,
        };
        *runtime.hold.lock().unwrap() = crate::ptt::HoldState::Opening(hold);
        let state = std::sync::Arc::clone(&runtime.hold);
        let settling = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(20));
            *state.lock().unwrap() = crate::ptt::HoldState::Idle;
        });
        assert_eq!(begin_dictation(&runtime, "w1:p9"), Ok(()));
        settling.join().expect("the settling thread ends");
        assert_eq!(
            runtime.dictating.lock().unwrap().as_deref(),
            Some("w1:p9"),
            "the claim names the pane it was given"
        );
    }

    #[test]
    fn a_refused_dictation_claim_never_stops_a_running_recorder() {
        let runtime = fake_runtime("unused");
        let recorder = silent_recorder();
        assert_eq!(recorder.start("w1:p1", None, None, None), Started::Began);
        let hold = crate::ptt::Hold {
            target: "w1:p1".to_string(),
            cwd: None,
            agent: None,
            tab: None,
            began: 0,
            last_poke: 0,
            pokes: 1,
            end_press: None,
            cancelled: false,
        };
        *runtime.hold.lock().unwrap() = crate::ptt::HoldState::Live(hold);
        let reply = finish_already_running(&recorder, &runtime, "w1:p9");
        assert!(
            matches!(&reply, Reply::Error(why) if why.contains("holding for w1:p1")),
            "{reply:?}"
        );
        assert!(runtime.dictating.lock().unwrap().is_none());
        assert_eq!(
            recorder.cancel(),
            Cancelled::Discarded {
                target: "w1:p1".to_string()
            },
            "a refused claim must not stop the recording"
        );

        let runtime = fake_runtime("unused");
        let recorder = silent_recorder();
        assert_eq!(recorder.start("w1:p7", None, None, None), Started::Began);
        *runtime.dictating.lock().unwrap() = Some("w1:p7".to_string());
        let reply = finish_already_running(&recorder, &runtime, "w1:p9");
        assert!(
            matches!(&reply, Reply::Error(why) if why.contains("the dictation for w1:p7")),
            "{reply:?}"
        );
        assert_eq!(
            runtime.dictating.lock().unwrap().as_deref(),
            Some("w1:p7"),
            "a refused dictation leaves the existing claim alone"
        );
        assert_eq!(
            recorder.cancel(),
            Cancelled::Discarded {
                target: "w1:p7".to_string()
            },
            "a refused claim must not stop the recording"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_kept_preview_pane_read_that_times_out_erases_nothing_and_journals_once() {
        let herdr = crate::delivery::tests_support::RecordingHerdr::new("preview-read-timeout");
        let deliverer = std::sync::Arc::new(crate::delivery::PreviewDeliverer::new(
            "w1:p1",
            std::sync::Arc::new(herdr.deliverer()),
        ));
        deliverer.show("spawn worker").expect("show");
        let journal = std::sync::Arc::new(RecordingJournal::default());
        let session = PreviewSession::new(
            std::sync::Arc::clone(&deliverer),
            std::sync::Arc::new(TestJournal(std::sync::Arc::clone(&journal))),
        );
        let hanging =
            crate::delivery::tests_support::herdr_that_hangs_on("pane-read-timeout", &["pane"]);
        let started = std::time::Instant::now();
        let settled = session.erase_kept(
            &hanging,
            std::time::Duration::from_millis(200),
            KeptEraseMode::Cancel,
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(3),
            "the pane read must be bounded"
        );
        assert!(
            !settled,
            "a read that timed out leaves the session tracked for a retry"
        );
        assert_eq!(
            herdr.calls(),
            vec![herdr_call(&["pane", "send-text", "w1:p1", "spawn worker"])],
            "a timed-out read never falls through to a blind erase"
        );
        let lines = journal.0.lock().unwrap().clone();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].contains("reading the input box failed"),
            "{lines:?}"
        );
        assert!(lines[0].contains("200 milliseconds"), "{lines:?}");
        assert_eq!(deliverer.sent_graphemes(), 12);
    }

    #[cfg(unix)]
    #[test]
    fn a_kept_preview_with_a_combining_letter_erases_its_matched_grapheme_count() {
        let (engine, _calls) =
            crate::stt::tests_support::ScriptedSamples::new(&[Ok("spawn e\u{301}x")]);
        let rig = PreviewRig::new(
            "preview-prefix-combining",
            "",
            false,
            false,
            preview_keys(100),
            fake_recognition(Err("the model file is not a model")),
            std::sync::Arc::new(engine),
        );
        rig.hold(PANE_1);
        rig.poll(2);
        rig.release();
        wait_for_journal(&rig.journal, "preview was kept", WITHIN);
        wait_for_idle(&rig.runtime);
        rig.set_box("w1:p1", "spawn e\u{301}");
        let (reply, _) = answer(&request("cancel", b""), &rig.recorder, &rig.runtime);
        assert_eq!(reply, Reply::Ok("nothing to cancel".to_string()));
        assert_eq!(
            rig.herdr.calls(),
            vec![
                herdr_call(&["pane", "send-text", "w1:p1", "spawn e\u{301}x"]),
                erased("w1:p1", 7),
            ],
            "a 7-grapheme prefix sends 7 backspaces, not a hardcoded count"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_cancel_whose_erase_fails_keeps_the_preview_tracked_for_the_next_cancel() {
        let marker = std::env::temp_dir().join(format!(
            "herdr-voice-preview-retry-marker-{}",
            std::process::id()
        ));
        std::fs::remove_file(&marker).unwrap_or_default();
        let policy = format!(
            "if [ \"$2\" = send-keys ]; then \
             if [ -f {marker:?} ]; then exit 0; else : > {marker:?}; exit 1; fi; fi"
        );
        let (engine, _calls) =
            crate::stt::tests_support::ScriptedSamples::new(&[Ok("spawn worker")]);
        let rig = PreviewRig::new(
            "preview-cancel-retry",
            &policy,
            false,
            false,
            preview_keys(100),
            fake_recognition(Err("the model file is not a model")),
            std::sync::Arc::new(engine),
        );
        rig.hold(PANE_1);
        rig.poll(2);
        rig.release();
        wait_for_journal(&rig.journal, "preview was kept", WITHIN);
        wait_for_idle(&rig.runtime);
        rig.set_box("w1:p1", "spawn worker");

        let (reply, _) = answer(&request("cancel", b""), &rig.recorder, &rig.runtime);
        assert_eq!(reply, Reply::Ok("nothing to cancel".to_string()));
        assert!(
            preview_has_text(&rig.runtime, Some("w1:p1")),
            "a failed cancel erase keeps the preview tracked"
        );
        assert_eq!(
            rig.journal
                .0
                .lock()
                .unwrap()
                .iter()
                .filter(|line| line.starts_with("preview erase failed:"))
                .count(),
            1
        );

        let (reply, _) = answer(&request("cancel", b""), &rig.recorder, &rig.runtime);
        assert_eq!(reply, Reply::Ok("nothing to cancel".to_string()));
        assert!(!preview_has_text(&rig.runtime, None));
        assert!(rig.runtime.preview_sessions.lock().unwrap().is_empty());
        assert_eq!(
            rig.herdr.calls(),
            vec![
                herdr_call(&["pane", "send-text", "w1:p1", "spawn worker"]),
                erased("w1:p1", 12),
                erased("w1:p1", 12),
            ],
            "the second cancel erases the preview the first left"
        );
        std::fs::remove_file(&marker).unwrap_or_default();
    }

    #[cfg(unix)]
    #[test]
    fn cancel_erases_every_tracked_panes_kept_preview() {
        let (engine, _calls) =
            crate::stt::tests_support::ScriptedSamples::new(&[Ok("spawn worker"), Ok("hi there")]);
        let rig = PreviewRig::new(
            "preview-cancel-two-panes",
            "",
            false,
            false,
            preview_keys(100),
            scripted_recognition(&[
                Err("the model file is not a model"),
                Err("the model file is not a model"),
            ]),
            std::sync::Arc::new(engine),
        );
        rig.set_box("w1:p1", "spawn worker");
        rig.set_box("w1:p9", "hi there");
        rig.hold(PANE_1);
        rig.poll(2);
        rig.release();
        wait_for_journal(&rig.journal, "preview was kept", WITHIN);
        wait_for_idle(&rig.runtime);

        let pane_9 = br#"{"focused_pane_id":"w1:p9"}"#;
        rig.ptt(pane_9);
        wait_preview_parked(&rig.preview_clock, 4);
        rig.clock.advance(400);
        rig.ptt(pane_9);
        rig.feed.push_tone(2.0);
        rig.preview_clock.advance(200);
        wait_preview_parked(&rig.preview_clock, 5);
        rig.release();
        wait_for_idle(&rig.runtime);
        assert!(preview_has_text(&rig.runtime, Some("w1:p1")));
        assert!(preview_has_text(&rig.runtime, Some("w1:p9")));

        let (reply, _) = answer(&request("cancel", b""), &rig.recorder, &rig.runtime);
        assert_eq!(reply, Reply::Ok("nothing to cancel".to_string()));
        assert_eq!(
            rig.herdr.calls(),
            vec![
                herdr_call(&["pane", "send-text", "w1:p1", "spawn worker"]),
                herdr_call(&["pane", "send-text", "w1:p9", "hi there"]),
                erased("w1:p1", 12),
                erased("w1:p9", 8),
            ],
            "cancel erases each tracked pane's kept preview in pane order"
        );
        assert!(!preview_has_text(&rig.runtime, None));
        assert!(rig.runtime.preview_sessions.lock().unwrap().is_empty());
        let reads: Vec<Vec<String>> = rig
            .pane_reader
            .calls()
            .into_iter()
            .filter(|call| call.get(1).map(String::as_str) == Some("read"))
            .collect();
        assert!(
            reads
                .iter()
                .any(|call| call.get(2).map(String::as_str) == Some("w1:p1"))
                && reads
                    .iter()
                    .any(|call| call.get(2).map(String::as_str) == Some("w1:p9")),
            "both panes' boxes were read before erasing: {reads:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_failing_hold_in_another_pane_does_not_claim_its_own_preview_was_kept() {
        let (engine, _calls) =
            crate::stt::tests_support::ScriptedSamples::new(&[Ok("spawn worker")]);
        let rig = PreviewRig::new(
            "preview-other-pane-failure",
            "",
            false,
            false,
            preview_keys(100),
            scripted_recognition(&[
                Err("the model file is not a model"),
                Err("the model file is not a model"),
            ]),
            std::sync::Arc::new(engine),
        );
        rig.hold(PANE_1);
        rig.poll(2);
        rig.release();
        wait_for_journal(&rig.journal, "preview was kept", WITHIN);
        wait_for_idle(&rig.runtime);

        let pane_9 = br#"{"focused_pane_id":"w1:p9"}"#;
        rig.ptt(pane_9);
        wait_preview_parked(&rig.preview_clock, 4);
        rig.clock.advance(400);
        rig.ptt(pane_9);
        rig.release();
        wait_for_journal(&rig.journal, "ptt w1:p9: the take failed", WITHIN);
        wait_for_idle(&rig.runtime);
        let lines = rig.journal.0.lock().unwrap().clone();
        let failed: Vec<&String> = lines
            .iter()
            .filter(|line| line.contains("ptt w1:p9: the take failed"))
            .collect();
        assert_eq!(failed.len(), 1, "{lines:?}");
        assert!(
            !failed[0].contains("preview was kept"),
            "pane B's take kept no preview of its own: {failed:?}"
        );
        assert!(
            preview_has_text(&rig.runtime, Some("w1:p1")),
            "pane A's kept preview stays tracked"
        );
        assert!(!preview_has_text(&rig.runtime, Some("w1:p9")));
    }

    #[cfg(unix)]
    #[test]
    fn a_tap_in_a_pane_with_a_changed_kept_preview_leaves_it_tracked_without_a_read() {
        let (engine, _calls) = crate::stt::tests_support::ScriptedSamples::new(&[
            Ok("spawn worker"),
            Ok("never shown"),
        ]);
        let rig = PreviewRig::new(
            "preview-tap-kept-changed",
            "",
            false,
            false,
            preview_keys(100),
            fake_recognition(Err("the model file is not a model")),
            std::sync::Arc::new(engine),
        );
        rig.hold(PANE_1);
        rig.poll(2);
        rig.release();
        wait_for_journal(&rig.journal, "preview was kept", WITHIN);
        wait_for_idle(&rig.runtime);
        rig.set_box("w1:p1", "spawn worker tasks");
        let reads_before = rig.pane_reader.calls().len();
        let lines_before = rig.journal.0.lock().unwrap().len();

        rig.ptt(PANE_1);
        wait_preview_parked(&rig.preview_clock, 4);
        rig.feed.push_tone(2.0);
        rig.preview_clock.advance(200);
        wait_preview_parked(&rig.preview_clock, 5);
        rig.clock.advance(1_000);
        wait_for_journal(&rig.journal, "too short", WITHIN);
        wait_for_idle(&rig.runtime);

        assert_eq!(
            rig.pane_reader.calls().len(),
            reads_before,
            "a tap must not read the box for a kept preview"
        );
        let lines = rig.journal.0.lock().unwrap().clone();
        assert_eq!(
            lines.len(),
            lines_before + 1,
            "a tap writes only the too-short line: {lines:?}"
        );
        assert!(lines.last().unwrap().contains("too short"), "{lines:?}");
        assert!(
            preview_has_text(&rig.runtime, Some("w1:p1")),
            "the kept preview stays tracked after a tap"
        );
        assert_eq!(
            rig.herdr.calls(),
            vec![herdr_call(&["pane", "send-text", "w1:p1", "spawn worker"])],
            "a tap never writes into the box"
        );

        rig.set_box("w1:p1", "spawn worker");
        let (reply, _) = answer(&request("cancel", b""), &rig.recorder, &rig.runtime);
        assert_eq!(reply, Reply::Ok("nothing to cancel".to_string()));
        assert_eq!(
            rig.herdr.calls(),
            vec![
                herdr_call(&["pane", "send-text", "w1:p1", "spawn worker"]),
                erased("w1:p1", 12),
            ],
            "a later cancel erases the kept preview once the box is restored"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_key_release_during_a_kept_preview_read_is_seen_before_the_read_returns() {
        let tag = "preview-release-during-read";
        let (engine, _calls) =
            crate::stt::tests_support::ScriptedSamples::new(&[Ok("spawn worker"), Ok("hi there")]);
        let rig = PreviewRig::new(
            tag,
            "",
            false,
            false,
            preview_keys(100),
            scripted_recognition(&[
                Err("the model file is not a model"),
                Ok("fix the worklog entry"),
            ]),
            std::sync::Arc::new(engine),
        );
        rig.set_box("w1:p1", "spawn worker");
        rig.hold(PANE_1);
        rig.poll(2);
        rig.release();
        wait_for_journal(&rig.journal, "preview was kept", WITHIN);
        wait_for_idle(&rig.runtime);
        let takes = takes_dir(tag);
        let first_takes = wavs_in(&takes);
        let releases_before = rig
            .journal
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|line| line.contains("released"))
            .count();

        rig.block_reads();
        rig.ptt(PANE_1);
        wait_preview_parked(&rig.preview_clock, 4);
        rig.clock.advance(400);
        rig.ptt(PANE_1);
        rig.feed.push_tone(2.0);
        rig.preview_clock.advance(200);
        wait_until_ready("the verification read to start", || rig.read_started());
        rig.clock.advance(1_000);
        wait_until_ready("the watcher to see the release", || {
            rig.journal
                .0
                .lock()
                .unwrap()
                .iter()
                .filter(|line| line.contains("released"))
                .count()
                > releases_before
        });
        assert!(
            matches!(
                &*rig.runtime.hold.lock().unwrap(),
                crate::ptt::HoldState::Ending(_)
            ),
            "the release was seen while the box read was still blocked"
        );
        wait_until_ready("the recorder to write the take at release", || {
            wavs_in(&takes).len() > first_takes.len()
        });
        let second: Vec<std::path::PathBuf> = wavs_in(&takes)
            .into_iter()
            .filter(|path| !first_takes.contains(path))
            .collect();
        assert_eq!(second.len(), 1, "{second:?}");
        wait_until_ready("the recorder to finish writing the take", || {
            wav_is_complete(&second[0])
        });
        let bytes = std::fs::read(&second[0]).expect("read the take");
        assert_eq!(
            bytes.len(),
            44 + 64_000,
            "the take holds only the two seconds recorded before the release"
        );
        rig.feed.push_tone(2.0);
        rig.unblock_reads();
        wait_for_idle(&rig.runtime);
        std::fs::remove_dir_all(&takes).unwrap_or_default();
    }
}
