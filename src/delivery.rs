//! Putting a take's text into a pane, or telling somebody it could not go
//! there. Mirrors the shape src/stt.rs uses for the transcriber.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use unicode_segmentation::UnicodeSegmentation;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryError {
    /// The code alone, extracted from herdr's structured refusal — see
    /// docs/evidence.md, "Delivering into a pane that is gone" — or the raw
    /// output when it did not parse as that shape.
    Rejected(String),
    /// `herdr` itself was not found.
    NotFound { binary: String, path: String },
    /// `herdr` was found and this process is not allowed to run it.
    NotExecutable { binary: String },
    /// Starting `herdr` failed for another reason, which is the operating
    /// system's own text.
    StartFailed { binary: String, reason: String },
    /// `herdr` was started and did not finish; it has been stopped.
    TimedOut { binary: String, bound: Duration },
}

impl std::fmt::Display for DeliveryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DeliveryError::Rejected(why) => write!(f, "{why}"),
            DeliveryError::NotFound { binary, path } => {
                write!(f, "{}", not_found_message(binary, path))
            }
            DeliveryError::NotExecutable { binary } => {
                write!(f, "{}", not_executable_message(binary))
            }
            DeliveryError::TimedOut { binary, bound } => write!(
                f,
                "{binary:?} did not answer within {}, so the plugin stopped it. The text may \
                 already have reached the pane, so look there first. If herdr is not \
                 responding, restart it",
                crate::http_failure::bound_text(*bound)
            ),
            DeliveryError::StartFailed { binary, reason } => {
                write!(f, "{}", start_failed_message(binary, reason))
            }
        }
    }
}
impl std::error::Error for DeliveryError {}

pub trait Deliverer: Send + Sync {
    fn insert(&self, pane: &str, text: &str) -> Result<(), DeliveryError>;
    fn submit(&self, pane: &str, text: &str) -> Result<(), DeliveryError>;
    fn notify(&self, title: &str, body: &str) -> Result<(), DeliveryError>;
    /// `herdr pane send-keys`, one key name per element of `keys`.
    fn send_keys(&self, pane: &str, keys: &[&str]) -> Result<(), DeliveryError>;
}

/// `[delivery] submit` and `[ui] toasts`, resolved once at daemon start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub submit: bool,
    pub toasts: bool,
}

/// `submit` is `Settings.submit`; `agent` is `Take.agent` — neither is
/// looked up again here.
pub fn deliver(
    deliverer: &dyn Deliverer,
    submit: bool,
    agent: Option<&str>,
    pane: &str,
    text: &str,
) -> Result<(), DeliveryError> {
    // How herdr encodes "no agent" was never established: it may omit the
    // field or send an empty string. An empty agent is treated the same as
    // no agent, so it falls back to inserting rather than submitting.
    let agent = agent.filter(|a| !a.is_empty());
    if submit && agent.is_some() {
        deliverer.submit(pane, text)
    } else {
        deliverer.insert(pane, text)
    }
}

/// Keeps one pane's input box equal to the last display text the live preview
/// sent there: only the graphemes that changed are erased and only the new
/// suffix is typed.
pub(crate) struct PreviewDeliverer {
    pane: String,
    sender: Arc<dyn Deliverer>,
    sent: Mutex<String>,
}

impl PreviewDeliverer {
    pub(crate) fn new(pane: impl Into<String>, sender: Arc<dyn Deliverer>) -> Self {
        Self {
            pane: pane.into(),
            sender,
            sent: Mutex::new(String::new()),
        }
    }

    /// The pane this deliverer writes to.
    pub(crate) fn pane(&self) -> &str {
        &self.pane
    }

    /// Graphemes the preview sent that have not been erased.
    pub(crate) fn sent_graphemes(&self) -> usize {
        let sent = self
            .sent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sent.graphemes(true).count()
    }

    /// Makes the box show `text`. Unchanged text sends nothing; changed text
    /// first erases the graphemes that differ with `backspace` keys, then
    /// types the suffix when non-empty. State moves only past the calls that
    /// succeeded, so the tracked text stays equal to what reached the box.
    pub(crate) fn show(&self, text: &str) -> Result<(), DeliveryError> {
        let text = crate::preview::sanitize::sanitize(text);
        let mut sent = self
            .sent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *sent == text {
            return Ok(());
        }
        let common = common_prefix_end(&sent, &text);
        let removed = sent[common..].graphemes(true).count();
        if removed > 0 {
            let keys = vec!["backspace"; removed];
            self.sender.send_keys(&self.pane, &keys)?;
            sent.replace_range(common.., "");
        }
        if common < text.len() {
            self.sender.insert(&self.pane, &text[common..])?;
        }
        *sent = text;
        Ok(())
    }

    /// What the box's recent text `box_text` still holds of the tracked
    /// preview.
    pub(crate) fn kept_match(&self, box_text: &str) -> KeptMatch {
        let sent = self
            .sent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        matched_kept_prefix(&sent, box_text)
    }

    /// Erases what `matched` says the box still holds of the preview and
    /// forgets the preview; state moves only past a call that succeeded.
    pub(crate) fn erase_matched(&self, matched: KeptMatch) -> Result<(), DeliveryError> {
        let mut sent = self
            .sent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let count = match matched {
            KeptMatch::Whole => sent.graphemes(true).count(),
            KeptMatch::Prefix(count) => count.min(sent.graphemes(true).count()),
            KeptMatch::Changed => 0,
        };
        self.erase_and_clear(&mut sent, count)
    }

    /// Keeps only the first `graphemes` of the tracked text, after reading
    /// the box back and finding that much of the sent preview still there.
    pub(crate) fn retain_prefix(&self, graphemes: usize) {
        let mut sent = self
            .sent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *sent = sent.graphemes(true).take(graphemes).collect();
    }

    /// Erases every grapheme the preview sent, if any, and forgets them.
    pub(crate) fn erase_all(&self) -> Result<(), DeliveryError> {
        let mut sent = self
            .sent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let count = sent.graphemes(true).count();
        self.erase_and_clear(&mut sent, count)
    }

    fn erase_and_clear(&self, sent: &mut String, count: usize) -> Result<(), DeliveryError> {
        if count == 0 {
            sent.clear();
            return Ok(());
        }
        let keys = vec!["backspace"; count];
        self.sender.send_keys(&self.pane, &keys)?;
        sent.clear();
        Ok(())
    }
}

/// How much of the sent preview the box's recent text still ends with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeptMatch {
    /// The box ends with the whole sent preview.
    Whole,
    /// The box ends with this many graphemes from the start of the sent
    /// preview: what the person left after deleting the rest by hand.
    Prefix(usize),
    /// The box no longer ends with any part of the sent preview.
    Changed,
}

/// What the box's recent text holds of `sent`: the whole text, a non-empty
/// prefix of it at the box's end, or neither.
///
/// A kept preview sits at the end of the box's text. Text typed after it, a
/// cleared or replaced box, or a longer word whose end merely matches a prefix
/// of the preview leaves nothing of the preview at the tail, so nothing may
/// be erased there.
fn matched_kept_prefix(sent: &str, box_text: &str) -> KeptMatch {
    if sent.is_empty() {
        return KeptMatch::Changed;
    }
    if box_text.ends_with(sent) {
        return KeptMatch::Whole;
    }
    if box_text.contains(sent) {
        return KeptMatch::Changed;
    }
    let starts: Vec<usize> = sent
        .grapheme_indices(true)
        .map(|(at, _)| at)
        .filter(|&at| at > 0)
        .collect();
    for start in starts.iter().rev().copied() {
        let prefix = &sent[..start];
        if !box_text.ends_with(prefix) {
            continue;
        }
        let box_start = box_text.len() - prefix.len();
        let glued_to_word = box_text[..box_start]
            .chars()
            .next_back()
            .is_some_and(char::is_alphanumeric);
        if glued_to_word {
            continue;
        }
        return KeptMatch::Prefix(prefix.graphemes(true).count());
    }
    KeptMatch::Changed
}

/// Byte length of the common prefix of `old` and `new` that the preview keeps.
///
/// Grapheme clusters are compared, so a combining mark or a modifier stays
/// with the cluster it belongs to. When the new text extends the old text's
/// last word, that word is erased with the rest instead of being continued:
/// a partial's last word is its least stable part, and rewriting it whole
/// leaves no prefix of a discarded spelling behind.
fn common_prefix_end(old: &str, new: &str) -> usize {
    let mut common = 0;
    for (left, right) in old.graphemes(true).zip(new.graphemes(true)) {
        if left != right {
            break;
        }
        common += left.len();
    }
    if common == old.len() && common < new.len() && !old.is_empty() {
        let next = new[common..].graphemes(true).next().unwrap_or("");
        let last = old.graphemes(true).next_back().unwrap_or("");
        if word_grapheme(next) && word_grapheme(last) {
            common = trailing_word_start(old);
        }
    }
    common
}

fn word_grapheme(grapheme: &str) -> bool {
    grapheme.chars().next().is_some_and(char::is_alphanumeric)
}

fn trailing_word_start(text: &str) -> usize {
    let mut start = text.len();
    for (at, grapheme) in text.grapheme_indices(true).rev() {
        if !word_grapheme(grapheme) {
            break;
        }
        start = at;
    }
    start
}

#[cfg(test)]
pub mod tests_support {
    use super::{Deliverer, DeliveryError};
    use std::sync::{Arc, Mutex};

    /// A process-wide instance number in every scratch path, so two fixtures
    /// that reuse a tag in one test process never share a directory.
    #[cfg(unix)]
    static NEXT_SCRATCH_DIR: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    #[cfg(unix)]
    fn scratch_dir(prefix: &str, tag: &str) -> std::path::PathBuf {
        let instance = NEXT_SCRATCH_DIR.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "herdr-voice-{prefix}-{tag}-{}-{instance}",
            std::process::id()
        ))
    }

    /// A script that sleeps thirty seconds when its first argument is one of
    /// `subcommands` (`"*"` means any), and exits 0 otherwise. Written the way
    /// the recorder in this file's tests is: through `script_fixture`, which returns
    /// only once the script can be executed.
    #[cfg(unix)]
    pub fn herdr_that_hangs_on(tag: &str, subcommands: &[&str]) -> String {
        let dir = scratch_dir("hang", tag);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create scratch");
        let script = dir.join("herdr.sh");
        let patterns = subcommands.join("|");
        crate::script_fixture::write_executable(
            &script,
            &format!("#!/bin/sh\ncase \"$1\" in {patterns}) sleep 30;; esac\nexit 0\n"),
        );
        script.to_string_lossy().into_owned()
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Call {
        Insert(String, String),
        Submit(String, String),
        Notify(String, String),
        SendKeys(String, Vec<String>),
    }

    /// Records every call, in order, and returns one fixed result for every
    /// call. `Clone`, sharing its log through an inner `Arc`, so a test can
    /// keep one clone while another is moved into a `Runtime`.
    #[derive(Clone)]
    pub struct FakeDeliverer {
        result: Result<(), DeliveryError>,
        /// Independent of `result`: a test proving the toast's own failure is
        /// handled needs `insert`/`submit` to fail (so a toast is attempted at
        /// all) while `notify` fails for its own, separate reason.
        notify_result: Result<(), DeliveryError>,
        calls: Arc<Mutex<Vec<Call>>>,
    }

    impl FakeDeliverer {
        pub fn ok() -> Self {
            FakeDeliverer {
                result: Ok(()),
                notify_result: Ok(()),
                calls: Arc::new(Mutex::new(Vec::new())),
            }
        }
        pub fn failing(with: DeliveryError) -> Self {
            FakeDeliverer {
                result: Err(with),
                notify_result: Ok(()),
                calls: Arc::new(Mutex::new(Vec::new())),
            }
        }
        /// Makes `notify` fail too, on top of whatever `result` already governs.
        pub fn and_notify_fails(mut self, with: DeliveryError) -> Self {
            self.notify_result = Err(with);
            self
        }
        pub fn calls(&self) -> Vec<Call> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl Deliverer for FakeDeliverer {
        fn insert(&self, pane: &str, text: &str) -> Result<(), DeliveryError> {
            self.calls
                .lock()
                .unwrap()
                .push(Call::Insert(pane.to_string(), text.to_string()));
            self.result.clone()
        }
        fn submit(&self, pane: &str, text: &str) -> Result<(), DeliveryError> {
            self.calls
                .lock()
                .unwrap()
                .push(Call::Submit(pane.to_string(), text.to_string()));
            self.result.clone()
        }
        fn notify(&self, title: &str, body: &str) -> Result<(), DeliveryError> {
            self.calls
                .lock()
                .unwrap()
                .push(Call::Notify(title.to_string(), body.to_string()));
            self.notify_result.clone()
        }
        fn send_keys(&self, pane: &str, keys: &[&str]) -> Result<(), DeliveryError> {
            self.calls.lock().unwrap().push(Call::SendKeys(
                pane.to_string(),
                keys.iter().copied().map(str::to_string).collect(),
            ));
            self.result.clone()
        }
    }

    /// A fake `herdr` that appends every call's argv to a file, a `--- call ---`
    /// line before each call and one argument per line, a `--- call end ---`
    /// line after the last, and can run extra shell after recording a call to
    /// fail or stall it. A call missing its end line is still being written and
    /// is not returned yet. Unix only: the recorder is a shell script, as
    /// `src/delivery.rs`'s own recorder is.
    #[cfg(unix)]
    pub(crate) struct RecordingHerdr {
        dir: std::path::PathBuf,
        script: std::path::PathBuf,
        out: std::path::PathBuf,
    }

    #[cfg(unix)]
    impl RecordingHerdr {
        pub(crate) fn new(tag: &str) -> Self {
            Self::with_policy(tag, "")
        }

        /// `policy` is shell run after the call is recorded and before the
        /// exit status: a non-zero `exit` from it fails the call.
        pub(crate) fn with_policy(tag: &str, policy: &str) -> Self {
            let dir = scratch_dir("recording-herdr", tag);
            std::fs::remove_dir_all(&dir).unwrap_or_default();
            std::fs::create_dir_all(&dir).expect("scratch dir");
            let script = dir.join("herdr.sh");
            let out = dir.join("calls.out");
            crate::script_fixture::write_executable(
                &script,
                &format!(
                    "#!/bin/sh\n{{\nprintf '%s\\n' '--- call ---'\nprintf '%s\\n' \"$@\"\nprintf '%s\\n' '--- call end ---'\n}} >> {out:?}\n{policy}\nexit 0\n"
                ),
            );
            Self { dir, script, out }
        }

        pub(crate) fn binary(&self) -> String {
            self.script.to_string_lossy().into_owned()
        }

        pub(crate) fn deliverer(&self) -> super::HerdrDeliverer {
            super::HerdrDeliverer::with_binary(self.binary())
        }

        /// Every finished call's argv, in order.
        pub(crate) fn calls(&self) -> Vec<Vec<String>> {
            let text = std::fs::read_to_string(&self.out).unwrap_or_default();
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
    impl Drop for RecordingHerdr {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.dir).unwrap_or_default();
        }
    }
}

/// The herdr binary to run: whatever `HERDR_BIN_PATH` names, or `herdr` on the
/// path. Every outward call to herdr resolves it here, so that a checkout
/// pointed at a specific build reaches delivery and the pane read alike.
pub fn herdr_binary() -> String {
    std::env::var("HERDR_BIN_PATH").unwrap_or_else(|_| "herdr".to_string())
}

fn extract_reason(output: &[u8]) -> String {
    #[derive(serde::Deserialize)]
    struct Envelope {
        error: ErrorBody,
    }
    #[derive(serde::Deserialize)]
    struct ErrorBody {
        code: String,
    }

    let text = String::from_utf8_lossy(output).trim().to_string();
    match serde_json::from_str::<Envelope>(&text) {
        Ok(envelope) => envelope.error.code,
        Err(_) => text,
    }
}

/// Why starting a program failed, read from the kind the operating system gave.
/// Only `NotFound` means the program is not on the `PATH`; `PermissionDenied`
/// means it was found and cannot be run (no execute bit, or a directory);
/// anything else — a file still open for writing, exhausted processes — carries
/// the system's own text. Every place that starts herdr classifies through
/// `start_failure` and converts the result into its own error type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartFailure {
    NotFound { binary: String, path: String },
    NotExecutable { binary: String },
    Other { binary: String, reason: String },
}

pub(crate) fn start_failure(binary: &str, error: &std::io::Error) -> StartFailure {
    match error.kind() {
        std::io::ErrorKind::NotFound => StartFailure::NotFound {
            binary: binary.to_string(),
            path: std::env::var("PATH").unwrap_or_default(),
        },
        std::io::ErrorKind::PermissionDenied => StartFailure::NotExecutable {
            binary: binary.to_string(),
        },
        _ => StartFailure::Other {
            binary: binary.to_string(),
            reason: error.to_string(),
        },
    }
}

impl From<StartFailure> for DeliveryError {
    fn from(failure: StartFailure) -> Self {
        match failure {
            StartFailure::NotFound { binary, path } => DeliveryError::NotFound { binary, path },
            StartFailure::NotExecutable { binary } => DeliveryError::NotExecutable { binary },
            StartFailure::Other { binary, reason } => DeliveryError::StartFailed { binary, reason },
        }
    }
}

/// The sentences for a failed start, written once. `DeliveryError`,
/// `PaintError` and `HerdrError` print these for their not-found,
/// not-executable and other-failure variants.
pub(crate) fn not_found_message(binary: &str, path: &str) -> String {
    // Mirrors CommandError::NotFound (src/stt/command.rs:81-86).
    format!(
        "cannot run {binary:?}: it is not on the PATH this process has, which is \
         {path:?}. Set HERDR_BIN_PATH to herdr's location, or start herdr from a shell \
         where it is on the PATH"
    )
}

pub(crate) fn not_executable_message(binary: &str) -> String {
    format!(
        "cannot run {binary:?}: the file was found but this process is not allowed to \
         run it. Make it executable (on Unix, chmod +x), or point HERDR_BIN_PATH at the \
         herdr program itself"
    )
}

pub(crate) fn start_failed_message(binary: &str, reason: &str) -> String {
    format!(
        "cannot run {binary:?}: the operating system reported {reason:?}. This is often \
         temporary: try again, and if it keeps happening, report that text"
    )
}

/// How long one herdr call may take. `docs/decisions.md`, the entry for
/// delivery's herdr calls.
pub const BOUND: Duration = Duration::from_secs(10);

pub struct HerdrDeliverer {
    binary: String,
    bound: Duration,
}

impl HerdrDeliverer {
    pub fn new() -> Self {
        Self::with_binary(herdr_binary())
    }

    /// Points at an arbitrary program rather than reading `HERDR_BIN_PATH`
    /// from the environment. Production uses `new()`; a test uses this to
    /// pin the trait method, the argument builder it calls, and the process
    /// construction itself, against a small recorder script — without
    /// mutating an environment variable a parallel test suite shares.
    pub fn with_binary(binary: impl Into<String>) -> Self {
        HerdrDeliverer {
            binary: binary.into(),
            bound: BOUND,
        }
    }

    #[cfg(all(test, unix))]
    pub(crate) fn with_bound(mut self, bound: Duration) -> Self {
        self.bound = bound;
        self
    }

    fn run(&self, args: &[&str]) -> Result<(), DeliveryError> {
        let mut command = std::process::Command::new(&self.binary);
        command.args(args);
        match crate::outward::run(&mut command, self.bound) {
            Err(crate::outward::RunError::TimedOut) => Err(DeliveryError::TimedOut {
                binary: self.binary.clone(),
                bound: self.bound,
            }),
            // herdr starts plugin commands with a minimal PATH — the same
            // reasoning src/stt/command.rs:78-86 states for the transcriber.
            Err(crate::outward::RunError::Start(error)) => {
                Err(start_failure(&self.binary, &error).into())
            }
            Ok(output) if output.status.success() => Ok(()),
            Ok(output) => {
                let text = if !output.stdout.is_empty() {
                    &output.stdout
                } else {
                    &output.stderr
                };
                Err(DeliveryError::Rejected(extract_reason(text)))
            }
        }
    }
}

impl Default for HerdrDeliverer {
    fn default() -> Self {
        Self::new()
    }
}

/// The argument list for `herdr pane send-text`, built as data so a test can
/// assert on it directly rather than only through a fake that never checks
/// what a real subcommand expects.
fn insert_args<'a>(pane: &'a str, text: &'a str) -> Vec<&'a str> {
    vec!["pane", "send-text", pane, text]
}

/// The argument list for `herdr agent prompt`.
fn submit_args<'a>(pane: &'a str, text: &'a str) -> Vec<&'a str> {
    vec!["agent", "prompt", pane, text]
}

/// The argument list for `herdr notification show ... --body ...`.
pub(crate) fn notify_args<'a>(title: &'a str, body: &'a str) -> Vec<&'a str> {
    vec!["notification", "show", title, "--body", body]
}

/// The argument list for `herdr pane send-keys`.
fn send_keys_args<'a>(pane: &'a str, keys: &'a [&'a str]) -> Vec<&'a str> {
    let mut args = vec!["pane", "send-keys", pane];
    args.extend_from_slice(keys);
    args
}

impl Deliverer for HerdrDeliverer {
    fn insert(&self, pane: &str, text: &str) -> Result<(), DeliveryError> {
        self.run(&insert_args(pane, text))
    }
    fn submit(&self, pane: &str, text: &str) -> Result<(), DeliveryError> {
        self.run(&submit_args(pane, text))
    }
    fn notify(&self, title: &str, body: &str) -> Result<(), DeliveryError> {
        self.run(&notify_args(title, body))
    }
    fn send_keys(&self, pane: &str, keys: &[&str]) -> Result<(), DeliveryError> {
        self.run(&send_keys_args(pane, keys))
    }
}

#[cfg(test)]
mod tests {
    use super::tests_support::{Call, FakeDeliverer};
    use super::*;

    #[test]
    fn a_structured_rejection_yields_its_code() {
        let text = br#"{"error":{"code":"pane_not_found","message":"pane w99:p99 not found"}}"#;
        assert_eq!(extract_reason(text), "pane_not_found");
        let text =
            br#"{"error":{"code":"agent_not_found","message":"agent target w99:p99 not found"}}"#;
        assert_eq!(extract_reason(text), "agent_not_found");
    }

    #[test]
    fn text_that_is_not_the_structured_shape_is_kept_as_is() {
        assert_eq!(
            extract_reason(b"herdr: unknown flag --bogus\n"),
            "herdr: unknown flag --bogus"
        );
    }

    #[test]
    fn insert_args_call_herdr_pane_send_text() {
        assert_eq!(
            insert_args("w1:p2", "hello"),
            vec!["pane", "send-text", "w1:p2", "hello"]
        );
    }

    #[test]
    fn submit_args_call_herdr_agent_prompt() {
        assert_eq!(
            submit_args("w1:p2", "hello"),
            vec!["agent", "prompt", "w1:p2", "hello"]
        );
    }

    #[test]
    fn notify_args_call_herdr_notification_show_with_a_body_flag() {
        assert_eq!(
            notify_args("Delivery failed", "w1:p2: the text is in the plugin log"),
            vec![
                "notification",
                "show",
                "Delivery failed",
                "--body",
                "w1:p2: the text is in the plugin log"
            ]
        );
    }

    #[test]
    fn send_keys_args_call_herdr_pane_send_keys_with_one_key_per_argument() {
        assert_eq!(
            send_keys_args("w1:p2", &["backspace", "backspace", "backspace"]),
            vec![
                "pane",
                "send-keys",
                "w1:p2",
                "backspace",
                "backspace",
                "backspace"
            ]
        );
    }

    #[cfg(unix)]
    fn preview_for(recorder: &tests_support::RecordingHerdr) -> PreviewDeliverer {
        PreviewDeliverer::new("w1:p2", Arc::new(recorder.deliverer()))
    }

    #[cfg(unix)]
    #[test]
    fn a_growing_preview_sends_only_the_suffix_and_nothing_when_unchanged() {
        let recorder = tests_support::RecordingHerdr::new("preview-grow");
        let preview = preview_for(&recorder);
        preview.show("spawn worker").expect("first show");
        preview.show("spawn worker tasks in").expect("grow");
        preview.show("spawn worker tasks in").expect("unchanged");
        assert_eq!(
            recorder.calls(),
            vec![
                vec!["pane", "send-text", "w1:p2", "spawn worker"],
                vec!["pane", "send-text", "w1:p2", " tasks in"],
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_grown_last_word_is_erased_and_typed_whole() {
        let recorder = tests_support::RecordingHerdr::new("preview-word");
        let preview = preview_for(&recorder);
        preview.show("spawn worker tas").expect("partial");
        preview.show("spawn worker tasks in").expect("grown");
        assert_eq!(
            recorder.calls(),
            vec![
                vec!["pane", "send-text", "w1:p2", "spawn worker tas"],
                vec![
                    "pane",
                    "send-keys",
                    "w1:p2",
                    "backspace",
                    "backspace",
                    "backspace"
                ],
                vec!["pane", "send-text", "w1:p2", "tasks in"],
            ]
        );

        let single = tests_support::RecordingHerdr::new("preview-single-word");
        let preview = preview_for(&single);
        preview.show("hel").expect("partial");
        preview.show("hello").expect("grown");
        assert_eq!(
            single.calls(),
            vec![
                vec!["pane", "send-text", "w1:p2", "hel"],
                vec![
                    "pane",
                    "send-keys",
                    "w1:p2",
                    "backspace",
                    "backspace",
                    "backspace"
                ],
                vec!["pane", "send-text", "w1:p2", "hello"],
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn erasing_with_nothing_sent_makes_no_herdr_call() {
        let recorder = tests_support::RecordingHerdr::new("preview-empty-erase");
        let preview = preview_for(&recorder);
        preview.erase_all().expect("nothing to erase");
        preview.show("").expect("nothing to show");
        preview.erase_all().expect("nothing to erase");
        assert_eq!(recorder.calls(), Vec::<Vec<String>>::new());
        assert_eq!(preview.sent_graphemes(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn preview_backspaces_count_grapheme_clusters_not_chars_or_bytes() {
        let combining = tests_support::RecordingHerdr::new("preview-combining");
        let preview = preview_for(&combining);
        // "e" plus U+0301 is one grapheme cluster of two code points.
        preview.show("spawn e\u{301}").expect("first");
        preview.show("spawn x").expect("second");
        assert_eq!(
            combining.calls(),
            vec![
                vec!["pane", "send-text", "w1:p2", "spawn e\u{301}"],
                vec!["pane", "send-keys", "w1:p2", "backspace"],
                vec!["pane", "send-text", "w1:p2", "x"],
            ]
        );

        let emoji = tests_support::RecordingHerdr::new("preview-emoji");
        let emoji_preview = preview_for(&emoji);
        // A thumbs-up with a skin-tone modifier is one cluster of two code
        // points too; the space before it is the second erased grapheme.
        emoji_preview.show("ok 👍🏽").expect("first");
        emoji_preview.show("ok").expect("second");
        assert_eq!(
            emoji.calls(),
            vec![
                vec!["pane", "send-text", "w1:p2", "ok 👍🏽"],
                vec!["pane", "send-keys", "w1:p2", "backspace", "backspace"],
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn erasing_counts_graphemes_not_chars_or_bytes() {
        let recorder = tests_support::RecordingHerdr::new("preview-erase-graphemes");
        let preview = preview_for(&recorder);
        preview.show("ok 👍🏽 e\u{301}").expect("show");
        preview.erase_all().expect("erase");
        let mut erased = vec!["pane", "send-keys", "w1:p2"];
        erased.extend(vec!["backspace"; 6]);
        assert_eq!(
            recorder.calls(),
            vec![vec!["pane", "send-text", "w1:p2", "ok 👍🏽 e\u{301}"], erased,]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_shared_multibyte_prefix_is_kept_whole() {
        let combining = tests_support::RecordingHerdr::new("preview-shared-combining");
        let preview = preview_for(&combining);
        preview.show("éa").expect("first");
        preview.show("éb").expect("second");
        assert_eq!(
            combining.calls(),
            vec![
                vec!["pane", "send-text", "w1:p2", "éa"],
                vec!["pane", "send-keys", "w1:p2", "backspace"],
                vec!["pane", "send-text", "w1:p2", "b"],
            ]
        );

        let emoji = tests_support::RecordingHerdr::new("preview-shared-emoji");
        let emoji_preview = preview_for(&emoji);
        emoji_preview.show("ok 👍🏽 x").expect("first");
        emoji_preview.show("ok 👍🏽 y").expect("second");
        assert_eq!(
            emoji.calls(),
            vec![
                vec!["pane", "send-text", "w1:p2", "ok 👍🏽 x"],
                vec!["pane", "send-keys", "w1:p2", "backspace"],
                vec!["pane", "send-text", "w1:p2", "y"],
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_preview_sends_only_backspaces_and_no_control_characters() {
        let recorder = tests_support::RecordingHerdr::new("preview-keys");
        let preview = preview_for(&recorder);
        preview.show("hello\nworld\tagain\r").expect("first");
        preview.show("hello").expect("second");
        let calls = recorder.calls();
        let mut erased = vec!["pane", "send-keys", "w1:p2"];
        erased.extend(vec!["backspace"; 12]);
        assert_eq!(
            calls,
            vec![
                vec!["pane", "send-text", "w1:p2", "hello world again"],
                erased,
            ]
        );
        for call in &calls {
            match call.get(1).map(String::as_str) {
                Some("send-keys") => {
                    assert!(call[3..].iter().all(|key| key == "backspace"), "{call:?}")
                }
                Some("send-text") => assert!(!call[3].contains(['\r', '\n', '\t']), "{call:?}"),
                other => panic!("an unexpected preview call {other:?}: {call:?}"),
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_preview_send_text_is_not_counted_and_the_erase_uses_what_was_sent() {
        let recorder = tests_support::RecordingHerdr::with_policy(
            "preview-fail-text",
            "case \"$2\" in send-text) case \"$4\" in *\" tasks\"*) \
             printf '%s\\n' '{\"error\":{\"code\":\"pane_busy\",\"message\":\"busy\"}}'; \
             exit 1;; esac;; esac",
        );
        let preview = preview_for(&recorder);
        preview.show("spawn worker").expect("first");
        assert_eq!(
            preview.show("spawn worker tasks"),
            Err(DeliveryError::Rejected("pane_busy".into()))
        );
        assert_eq!(preview.sent_graphemes(), 12);
        preview.erase_all().expect("erase");
        assert_eq!(preview.sent_graphemes(), 0);
        let mut erased = vec!["pane", "send-keys", "w1:p2"];
        erased.extend(vec!["backspace"; 12]);
        assert_eq!(
            recorder.calls(),
            vec![
                vec!["pane", "send-text", "w1:p2", "spawn worker"],
                vec!["pane", "send-text", "w1:p2", " tasks"],
                erased,
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_preview_send_keys_leaves_the_successfully_sent_text_counted() {
        let recorder = tests_support::RecordingHerdr::with_policy(
            "preview-fail-keys",
            "if [ \"$2\" = send-keys ]; then \
             printf '%s\\n' '{\"error\":{\"code\":\"pane_busy\",\"message\":\"busy\"}}'; \
             exit 1; fi",
        );
        let preview = preview_for(&recorder);
        preview.show("spawn worker tas").expect("first");
        assert_eq!(
            preview.show("spawn worker tasks in"),
            Err(DeliveryError::Rejected("pane_busy".into()))
        );
        assert_eq!(preview.sent_graphemes(), 16);
        assert_eq!(
            preview.erase_all(),
            Err(DeliveryError::Rejected("pane_busy".into()))
        );
        assert_eq!(preview.sent_graphemes(), 16);
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_suffix_after_successful_backspaces_counts_only_the_common_prefix() {
        let recorder = tests_support::RecordingHerdr::with_policy(
            "preview-fail-suffix",
            "case \"$2\" in send-text) case \"$4\" in *\"tasks\"*) \
             printf '%s\\n' '{\"error\":{\"code\":\"pane_busy\",\"message\":\"busy\"}}'; \
             exit 1;; esac;; esac",
        );
        let preview = preview_for(&recorder);
        preview.show("spawn worker tas").expect("first");
        assert_eq!(
            preview.show("spawn worker tasks in"),
            Err(DeliveryError::Rejected("pane_busy".into()))
        );
        assert_eq!(preview.sent_graphemes(), 13);
        assert_eq!(
            recorder.calls(),
            vec![
                vec!["pane", "send-text", "w1:p2", "spawn worker tas"],
                vec![
                    "pane",
                    "send-keys",
                    "w1:p2",
                    "backspace",
                    "backspace",
                    "backspace"
                ],
                vec!["pane", "send-text", "w1:p2", "tasks in"],
            ]
        );
    }

    #[test]
    fn insert_only_never_calls_submit() {
        let fake = FakeDeliverer::ok();
        assert_eq!(
            deliver(&fake, false, Some("claude"), "w1:p2", "hello"),
            Ok(())
        );
        assert_eq!(
            fake.calls(),
            vec![Call::Insert("w1:p2".into(), "hello".into())]
        );
    }

    #[test]
    fn submit_calls_submit_when_an_agent_is_named() {
        let fake = FakeDeliverer::ok();
        assert_eq!(
            deliver(&fake, true, Some("claude"), "w1:p2", "hello"),
            Ok(())
        );
        assert_eq!(
            fake.calls(),
            vec![Call::Submit("w1:p2".into(), "hello".into())]
        );
    }

    #[test]
    fn submit_falls_back_to_insert_when_no_agent_is_named() {
        let fake = FakeDeliverer::ok();
        assert_eq!(deliver(&fake, true, None, "w1:p2", "hello"), Ok(()));
        assert_eq!(
            fake.calls(),
            vec![Call::Insert("w1:p2".into(), "hello".into())]
        );
    }

    #[test]
    fn submit_falls_back_to_insert_when_the_agent_is_the_empty_string() {
        // How herdr encodes "no agent" was never established: it may omit the
        // field (Option::None, already covered above) or send an empty one.
        // Defend against both, since Some("").is_some() alone would submit to
        // a pane the criterion requires only an insert into.
        let fake = FakeDeliverer::ok();
        assert_eq!(deliver(&fake, true, Some(""), "w1:p2", "hello"), Ok(()));
        assert_eq!(
            fake.calls(),
            vec![Call::Insert("w1:p2".into(), "hello".into())]
        );
    }

    #[test]
    fn a_rejected_call_is_propagated_unchanged() {
        let fake = FakeDeliverer::failing(DeliveryError::Rejected("pane_not_found".into()));
        let result = deliver(&fake, false, None, "w99:p99", "hello");
        assert_eq!(
            result,
            Err(DeliveryError::Rejected("pane_not_found".into()))
        );
    }

    /// A small program that writes the argv it was invoked with, one line
    /// each, to a file next to it — so a test can pin the whole chain: the
    /// trait method, the argument builder it calls, and the process
    /// construction that runs it, without mutating HERDR_BIN_PATH under a
    /// suite that runs in parallel. Unix needs the executable bit; Windows
    /// needs a `.cmd` (see the comment on its `recorder()` below for what
    /// actually makes that runnable).
    struct Recorder {
        dir: std::path::PathBuf,
        script: std::path::PathBuf,
        out: std::path::PathBuf,
    }

    /// Nothing removes the scratch directory otherwise: it is unique per
    /// process (the pid is in its name), so runs never collide, but a suite
    /// that leaves a directory behind on every invocation is one somebody
    /// eventually finds confusing.
    impl Drop for Recorder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    impl Recorder {
        /// Creates the scratch directory and hands ownership of it to the
        /// `Recorder` returned, in the same step — nothing fallible runs in
        /// between. An earlier version created the directory in one
        /// function and built the owning `Recorder` only after the script
        /// was written and (on Unix) made executable; a panic in either of
        /// those — a full or read-only temp directory, say — left the
        /// directory on disk with no live `Drop` to remove it. Building
        /// only the paths here, and leaving `script`'s content and mode to
        /// the platform-specific `recorder()` below, keeps this
        /// constructor itself free of anything that can fail after the
        /// directory already exists.
        fn new(tag: &str, script_name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "herdr-voice-delivery-recorder-{tag}-{}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).expect("scratch dir");
            let script = dir.join(script_name);
            let out = dir.join("record.out");
            Recorder { dir, script, out }
        }
    }

    #[cfg(unix)]
    fn recorder(tag: &str) -> Recorder {
        let recorder = Recorder::new(tag, "record.sh");
        crate::script_fixture::write_executable(
            &recorder.script,
            &format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > {:?}\n", recorder.out),
        );
        recorder
    }

    // Not run on this machine — verified by reasoning about cmd.exe's
    // argument handling, not by executing it: `for %%A in (%*) do echo
    // %%~A` iterates the arguments Command::args passed, one per token,
    // with %%~A stripping the quotes cmd added around any that contain a
    // space (both "Delivery failed" and the notify body do).
    //
    // `CreateProcess` itself cannot run a `.cmd` at all — it only starts PE
    // binaries. It is Rust's standard library that special-cases `.bat` and
    // `.cmd`, routing the command through `cmd.exe` and quoting the
    // arguments for it, a behavior that gained its current escaping after a
    // security advisory in an earlier release. Relying on `Command::new(a
    // .cmd path).args(...)` delivering arguments correctly is safe here
    // because this crate's rust-version (Cargo.toml) is at least that fixed
    // release, not because of anything CreateProcess does on its own.
    //
    // The loop's %%~A quoting is good enough for what these three tests
    // pass and no further: an argument carrying a percent sign, an embedded
    // quote, a comma or a semicolon would very likely come out split or
    // mangled. A future test adding such an argument should know that
    // before spending an hour on it.
    #[cfg(windows)]
    fn recorder(tag: &str) -> Recorder {
        let recorder = Recorder::new(tag, "record.cmd");
        // recorder.out.display() rather than the {:?} Debug form used on
        // Unix above: Debug escapes '\' to '\\', and while Windows path
        // resolution tolerates doubled separators in practice, display()
        // sidesteps the question entirely by writing the path's native
        // text unescaped, quoted by hand instead of relying on Debug's
        // quoting.
        std::fs::write(
            &recorder.script,
            format!(
                "@echo off\r\n(for %%A in (%*) do echo %%~A) > \"{}\"\r\n",
                recorder.out.display()
            ),
        )
        .expect("write recorder script");
        recorder
    }

    fn recorded_args(out: &std::path::Path) -> Vec<String> {
        std::fs::read_to_string(out)
            .expect("the recorder must have run and written its argv")
            .lines()
            .map(|l| l.to_string())
            .collect()
    }

    #[test]
    fn the_recorder_cleans_up_its_scratch_directory_when_dropped() {
        let recorder = recorder("cleanup");
        let dir = recorder.dir.clone();
        assert!(
            dir.exists(),
            "the recorder must have created its scratch directory"
        );
        drop(recorder);
        assert!(
            !dir.exists(),
            "the scratch directory must be gone once the recorder is dropped, got it still at {dir:?}"
        );
    }

    #[test]
    fn insert_runs_pane_send_text_not_agent_prompt() {
        let recorder = recorder("insert");
        let deliverer = HerdrDeliverer::with_binary(recorder.script.to_string_lossy().into_owned());
        deliverer
            .insert("w1:p2", "hello")
            .expect("the recorder always succeeds");
        assert_eq!(
            recorded_args(&recorder.out),
            vec!["pane", "send-text", "w1:p2", "hello"]
        );
    }

    #[test]
    fn submit_runs_agent_prompt_not_pane_send_text() {
        let recorder = recorder("submit");
        let deliverer = HerdrDeliverer::with_binary(recorder.script.to_string_lossy().into_owned());
        deliverer
            .submit("w1:p2", "hello")
            .expect("the recorder always succeeds");
        assert_eq!(
            recorded_args(&recorder.out),
            vec!["agent", "prompt", "w1:p2", "hello"]
        );
    }

    #[test]
    fn notify_runs_notification_show_with_a_body_flag() {
        let recorder = recorder("notify");
        let deliverer = HerdrDeliverer::with_binary(recorder.script.to_string_lossy().into_owned());
        deliverer
            .notify("Delivery failed", "w1:p2: the text is in the plugin log")
            .expect("the recorder always succeeds");
        assert_eq!(
            recorded_args(&recorder.out),
            vec![
                "notification",
                "show",
                "Delivery failed",
                "--body",
                "w1:p2: the text is in the plugin log"
            ]
        );
    }

    #[test]
    fn a_program_that_does_not_exist_keeps_the_path_sentence() {
        let deliverer = HerdrDeliverer::with_binary("herdr-voice-no-such-program");
        let error = deliverer.insert("w1:p2", "hello").expect_err("must fail");
        assert!(
            matches!(error, DeliveryError::NotFound { .. }),
            "got {error:?}"
        );
        let message = error.to_string();
        assert!(
            message.contains("herdr-voice-no-such-program"),
            "got {message}"
        );
        assert!(message.contains("not on the PATH"), "got {message}");
        assert!(message.contains("HERDR_BIN_PATH"), "got {message}");
        // The PATH that was searched is named, not an empty one.
        assert!(
            message.contains(&format!("{:?}", std::env::var("PATH").unwrap_or_default())),
            "got {message}"
        );
    }

    #[test]
    fn start_failure_reads_the_kind_the_operating_system_gave() {
        use std::io::{Error, ErrorKind};
        assert!(matches!(
            start_failure("herdr", &Error::from(ErrorKind::NotFound)),
            StartFailure::NotFound { .. }
        ));
        assert!(matches!(
            start_failure("herdr", &Error::from(ErrorKind::PermissionDenied)),
            StartFailure::NotExecutable { .. }
        ));
        assert!(matches!(
            start_failure("herdr", &Error::other("Text file busy")),
            StartFailure::Other { .. }
        ));
    }

    #[test]
    fn another_failure_to_start_carries_the_operating_systems_text_and_not_the_path_sentence() {
        let error = DeliveryError::from(start_failure(
            "/opt/herdr",
            &std::io::Error::other("Text file busy (os error 26)"),
        ));
        assert_eq!(
            error,
            DeliveryError::StartFailed {
                binary: "/opt/herdr".to_string(),
                reason: "Text file busy (os error 26)".to_string(),
            }
        );
        let message = error.to_string();
        assert!(message.contains("/opt/herdr"), "got {message}");
        assert!(
            message.contains("Text file busy (os error 26)"),
            "got {message}"
        );
        assert!(message.contains("try again"), "got {message}");
        assert!(!message.contains("PATH"), "got {message}");
    }

    #[test]
    fn a_found_program_that_cannot_be_run_says_so_and_not_the_path_sentence() {
        let message = DeliveryError::NotExecutable {
            binary: "/opt/herdr".to_string(),
        }
        .to_string();
        assert!(message.contains("/opt/herdr"), "got {message}");
        assert!(message.contains("was found"), "got {message}");
        assert!(message.contains("chmod +x"), "got {message}");
        assert!(
            message.contains("point HERDR_BIN_PATH at the herdr program itself"),
            "got {message}"
        );
        assert!(!message.contains("not on the PATH"), "got {message}");
    }

    #[cfg(unix)]
    #[test]
    fn a_file_without_the_execute_bit_is_not_executable() {
        let recorder = Recorder::new("not-executable", "herdr-without-x-bit");
        // Written and left with the mode the umask gives it: no execute bit.
        std::fs::write(&recorder.script, "#!/bin/sh\nexit 0\n").expect("write");
        let binary = recorder.script.to_string_lossy().into_owned();
        let deliverer = HerdrDeliverer::with_binary(binary.clone());
        let error = deliverer.insert("w1:p2", "hello").expect_err("must fail");
        assert_eq!(
            error,
            DeliveryError::NotExecutable { binary },
            "got {error:?}"
        );
        assert!(
            !error.to_string().contains("not on the PATH"),
            "got {error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_directory_named_as_the_program_is_not_executable() {
        let recorder = Recorder::new("directory", "unused");
        let binary = recorder.dir.to_string_lossy().into_owned();
        let deliverer = HerdrDeliverer::with_binary(binary.clone());
        let error = deliverer.insert("w1:p2", "hello").expect_err("must fail");
        assert_eq!(
            error,
            DeliveryError::NotExecutable { binary },
            "got {error:?}"
        );
        assert!(
            error
                .to_string()
                .contains("point HERDR_BIN_PATH at the herdr program itself"),
            "got {error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_program_that_starts_and_fails_is_still_a_rejection() {
        let recorder = Recorder::new("rejects", "herdr-rejecting");
        crate::script_fixture::write_executable(
            &recorder.script,
            "#!/bin/sh\necho '{\"error\":{\"code\":\"pane_not_found\",\"message\":\"gone\"}}'\nexit 1\n",
        );
        let deliverer = HerdrDeliverer::with_binary(recorder.script.to_string_lossy().into_owned());
        assert_eq!(
            deliverer.insert("w1:p2", "hello"),
            Err(DeliveryError::Rejected("pane_not_found".to_string()))
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_herdr_that_never_answers_is_stopped_and_named() {
        let binary = tests_support::herdr_that_hangs_on("hang-insert", &["pane"]);
        let deliverer =
            HerdrDeliverer::with_binary(binary.clone()).with_bound(Duration::from_millis(200));
        let started = std::time::Instant::now();
        let error = deliverer.insert("w1:p2", "hello").expect_err("must fail");
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_eq!(
            error,
            DeliveryError::TimedOut {
                binary: binary.clone(),
                bound: Duration::from_millis(200)
            }
        );
        let message = error.to_string();
        assert!(message.contains(&binary), "names herdr: {message}");
        assert!(
            message.contains("200 milliseconds"),
            "names the bound: {message}"
        );
        assert!(
            message.contains("restart"),
            "says what to do next: {message}"
        );
        assert!(
            message.contains("look there first"),
            "the text may have landed, so it says to look before dictating again: {message}"
        );
        assert!(!message.contains("daemon"), "{message}");
    }

    #[cfg(unix)]
    #[test]
    fn each_herdr_subcommand_is_bounded() {
        let binary = tests_support::herdr_that_hangs_on("hang-all", &["*"]);
        let deliverer = HerdrDeliverer::with_binary(binary).with_bound(Duration::from_millis(200));
        for result in [
            deliverer.insert("w1:p2", "hello"),
            deliverer.submit("w1:p2", "hello"),
            deliverer.notify("title", "body"),
            deliverer.send_keys("w1:p2", &["backspace"]),
        ] {
            assert!(
                matches!(result, Err(DeliveryError::TimedOut { .. })),
                "{result:?}"
            );
        }
    }

    #[test]
    fn the_bound_is_ten_seconds() {
        assert_eq!(BOUND, Duration::from_secs(10));
        assert_eq!(HerdrDeliverer::with_binary("herdr").bound, BOUND);
    }

    #[test]
    fn a_kept_preview_matches_the_whole_box_tail_or_a_deleted_prefix_only() {
        assert_eq!(
            matched_kept_prefix("spawn worker", "spawn worker"),
            KeptMatch::Whole
        );
        assert_eq!(
            matched_kept_prefix("spawn worker", "agent output\n> spawn worker"),
            KeptMatch::Whole
        );
        assert_eq!(
            matched_kept_prefix("spawn worker", "spawn wor"),
            KeptMatch::Prefix(9)
        );
        assert_eq!(
            matched_kept_prefix("spawn worker", "> spawn worke"),
            KeptMatch::Prefix(11)
        );
        assert_eq!(
            matched_kept_prefix("spawn worker", "spawn worker tasks"),
            KeptMatch::Changed
        );
        assert_eq!(
            matched_kept_prefix("spawn worker", "spawn worker and more"),
            KeptMatch::Changed
        );
        assert_eq!(
            matched_kept_prefix("spawn worker", "spawn worker spawn"),
            KeptMatch::Changed
        );
        assert_eq!(matched_kept_prefix("spawn worker", ""), KeptMatch::Changed);
        assert_eq!(
            matched_kept_prefix("spawn worker", "something else"),
            KeptMatch::Changed
        );
        assert_eq!(
            matched_kept_prefix("spawn worker", "wrote files"),
            KeptMatch::Changed
        );
        assert_eq!(
            matched_kept_prefix("spawn worker", "spawn"),
            KeptMatch::Prefix(5)
        );
        assert_eq!(matched_kept_prefix("", "anything"), KeptMatch::Changed);
    }

    #[test]
    fn a_kept_preview_prefix_counts_graphemes_not_chars_or_bytes() {
        assert_eq!(
            matched_kept_prefix("ok 👍🏽 e\u{301}", "ok 👍🏽"),
            KeptMatch::Prefix(4)
        );
        assert_eq!(
            matched_kept_prefix("spawn e\u{301}x", "spawn e\u{301}"),
            KeptMatch::Prefix(7)
        );
    }

    #[cfg(unix)]
    #[test]
    fn erasing_a_kept_prefix_sends_only_its_backspaces_and_forgets_the_preview() {
        let recorder = tests_support::RecordingHerdr::new("preview-erase-prefix");
        let preview = preview_for(&recorder);
        preview.show("spawn worker").expect("show");
        let matched = preview.kept_match("spawn wor");
        assert_eq!(matched, KeptMatch::Prefix(9));
        preview.erase_matched(matched).expect("erase");
        assert_eq!(preview.sent_graphemes(), 0);
        preview.show("hi there").expect("new preview");
        let mut erased = vec!["pane", "send-keys", "w1:p2"];
        erased.extend(vec!["backspace"; 9]);
        assert_eq!(
            recorder.calls(),
            vec![
                vec!["pane", "send-text", "w1:p2", "spawn worker"],
                erased,
                vec!["pane", "send-text", "w1:p2", "hi there"],
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn erasing_a_changed_box_sends_nothing_and_forgets_the_preview() {
        let recorder = tests_support::RecordingHerdr::new("preview-erase-changed");
        let preview = preview_for(&recorder);
        preview.show("spawn worker").expect("show");
        let matched = preview.kept_match("spawn worker tasks");
        assert_eq!(matched, KeptMatch::Changed);
        preview.erase_matched(matched).expect("erase");
        assert_eq!(preview.sent_graphemes(), 0);
        assert_eq!(
            recorder.calls(),
            vec![vec!["pane", "send-text", "w1:p2", "spawn worker"]]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_kept_erase_keeps_the_tracked_text_for_a_retry() {
        let recorder = tests_support::RecordingHerdr::with_policy(
            "preview-kept-erase-fail",
            "if [ \"$2\" = send-keys ]; then exit 1; fi",
        );
        let preview = preview_for(&recorder);
        preview.show("spawn worker").expect("show");
        assert_eq!(
            preview.erase_matched(KeptMatch::Prefix(9)),
            Err(DeliveryError::Rejected(String::new()))
        );
        assert_eq!(preview.sent_graphemes(), 12);
    }

    #[cfg(unix)]
    #[test]
    fn retaining_a_kept_prefix_makes_the_next_show_erase_only_that_prefix() {
        let recorder = tests_support::RecordingHerdr::new("preview-retain-prefix");
        let preview = preview_for(&recorder);
        preview.show("spawn worker").expect("show");
        assert_eq!(preview.kept_match("spawn wor"), KeptMatch::Prefix(9));
        preview.retain_prefix(9);
        assert_eq!(preview.sent_graphemes(), 9);
        preview.show("hi there").expect("replace");
        let mut erased = vec!["pane", "send-keys", "w1:p2"];
        erased.extend(vec!["backspace"; 9]);
        assert_eq!(
            recorder.calls(),
            vec![
                vec!["pane", "send-text", "w1:p2", "spawn worker"],
                erased,
                vec!["pane", "send-text", "w1:p2", "hi there"],
            ]
        );
    }
}
