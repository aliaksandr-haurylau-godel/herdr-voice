//! Putting a take's text into a pane, or telling somebody it could not go
//! there. Mirrors the shape src/stt.rs uses for the transcriber.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use unicode_segmentation::UnicodeSegmentation;

use crate::bias::pane::{read_screen, BOUND as READ_BOUND};

pub(crate) mod input_box;

use input_box::{bare, composed, last_chars, Around, InputBox};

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
}

/// `[delivery] submit` and `[ui] toasts`, resolved once at daemon start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub submit: bool,
    pub toasts: bool,
}

/// `submit` is `Settings.submit`; `agent` is `Take.agent` — neither is
/// looked up again here.
pub(crate) fn deliver(
    deliverer: &dyn Deliverer,
    submit: bool,
    agent: Option<&str>,
    pane: &str,
    text: &str,
    typing: &Typing<'_>,
) -> Result<(), DeliveryError> {
    // How herdr encodes "no agent" was never established: it may omit the
    // field or send an empty string. An empty agent is treated the same as
    // no agent, so it falls back to inserting rather than submitting.
    let agent = agent.filter(|a| !a.is_empty());
    if submit && agent.is_some() {
        deliverer.submit(pane, text)
    } else {
        let mut keys = String::new();
        let mut space = false;
        let mut looked: Option<Look> = None;
        // Whether a look decided the space ahead: a box held the preview, or
        // the look at its front succeeded.
        let mut decided = false;
        match typing.ahead {
            Ahead::Front { space: ahead } => {
                space = ahead;
                decided = true;
            }
            Ahead::Unread => {}
            Ahead::Look => match look_ahead(deliverer, pane, typing.read_box, &typing.timing) {
                Ok(Some(look)) => {
                    space = input_box::needs_space(&look.front.text, look.front.width);
                    keys.push_str(BACKSPACE);
                    looked = Some(look);
                    decided = true;
                }
                Ok(None) => {}
                Err(why) => {
                    (typing.report)(&typing_without_look_line(pane, &why));
                }
            },
        }
        // Where the look decides the space ahead, the recognizer's own leading
        // whitespace is left out; its end stays as the recognizer returned it.
        // A text typed without a look, into a pane without a box or one that
        // could not be read, goes in as it is.
        let body = if decided { text.trim_start() } else { text };
        if space && !body.is_empty() {
            keys.push(' ');
        }
        let long = body.chars().count() > PIECES_OVER_CHARS;
        let behind = looked
            .as_ref()
            .map_or(typing.behind, |look| look.after.as_str());
        if long {
            type_in_pieces(deliverer, pane, body, typing, behind, &keys)
        } else {
            deliverer.insert(pane, &format!("{keys}{body}"))
        }
    }
}

/// Types `body` into `pane` in pieces, each once the box shows the one before
/// it, because an agent folds a long text that arrives at once. `prefix` goes
/// in with the first piece. A pane without a box, and what is left behind a
/// piece that does not show, get one call.
fn type_in_pieces(
    deliverer: &dyn Deliverer,
    pane: &str,
    body: &str,
    typing: &Typing<'_>,
    behind: &str,
    prefix: &str,
) -> Result<(), DeliveryError> {
    if (typing.read_box)().is_none() {
        return deliverer.insert(pane, &format!("{prefix}{body}"));
    }
    let mut rest = body;
    let mut first = true;
    while !rest.is_empty() {
        let piece = first_chars(split_graphemes(rest, CALL_GRAPHEMES).0);
        let left = &rest[piece.len()..];
        let keys = if first {
            format!("{prefix}{piece}")
        } else {
            piece.to_string()
        };
        first = false;
        send_patiently(deliverer, pane, &keys, &typing.timing)?;
        rest = left;
        if !rest.is_empty() && !typed_shows(&body[..body.len() - rest.len()], typing, behind) {
            return send_patiently(deliverer, pane, rest, &typing.timing);
        }
    }
    Ok(())
}

/// Waits until the box shows `typed`, everything sent so far, ahead of `behind`.
fn typed_shows(typed: &str, typing: &Typing<'_>, behind: &str) -> bool {
    let wait = typing.timing;
    let shows = |shown: InputBox| shown.shows(typed, behind).then_some(());
    watch(typing.read_box, wait.show_poll, wait.show_max, shows).is_ok()
}

/// Why a watched box did not get where it should.
enum Unseen {
    NoBox,
    TooLate,
}

/// Reads the box every `poll` until `judge` has an answer, at most for `limit`.
fn watch<T>(
    read: impl Fn() -> Option<InputBox>,
    poll: Duration,
    limit: Duration,
    mut judge: impl FnMut(InputBox) -> Option<T>,
) -> Result<T, Unseen> {
    let began = Instant::now();
    while let Some(shown) = read() {
        if let Some(answer) = judge(shown) {
            return Ok(answer);
        }
        if began.elapsed() >= limit {
            return Err(Unseen::TooLate);
        }
        std::thread::sleep(poll);
    }
    Err(Unseen::NoBox)
}

/// `text` cut behind its first `count` graphemes.
fn split_graphemes(text: &str, count: usize) -> (&str, &str) {
    let at = text
        .grapheme_indices(true)
        .nth(count)
        .map_or(text.len(), |(at, _)| at);
    text.split_at(at)
}

/// The whole graphemes `text` begins with that one call may type: at most
/// `PIECES_OVER_CHARS` characters, the first grapheme whatever its length.
fn first_chars(text: &str) -> &str {
    let mut chars = 0;
    let mut count = 0;
    let at = text
        .grapheme_indices(true)
        .find_map(|(at, grapheme)| {
            chars += grapheme.chars().count();
            count += 1;
            (count > 1 && chars > PIECES_OVER_CHARS).then_some(at)
        })
        .unwrap_or(text.len());
    &text[..at]
}

/// One `insert`, tried again while the pane's full queue refuses it whole. Any
/// other failure is final, because herdr may have taken the text.
fn send_patiently(
    deliverer: &dyn Deliverer,
    pane: &str,
    text: &str,
    timing: &Timing,
) -> Result<(), DeliveryError> {
    let began = Instant::now();
    loop {
        match deliverer.insert(pane, text) {
            Err(DeliveryError::Rejected(code))
                if code == "pane_send_failed" && began.elapsed() < timing.grace =>
            {
                std::thread::sleep(timing.retry);
            }
            outcome => return outcome,
        }
    }
}

/// An inserted text over this many characters goes into a box in pieces.
const PIECES_OVER_CHARS: usize = 700;

/// Most graphemes of one piece, and most backspaces of one call: herdr takes a
/// call whole or refuses it whole.
const CALL_GRAPHEMES: usize = 256;

/// Removes one grapheme from an input box.
const BACKSPACE: &str = "\u{7f}";

/// How `deliver` watches the box a long text goes into.
pub(crate) struct Typing<'a> {
    /// The box as it stands now, `None` when the pane shows none.
    pub(crate) read_box: &'a dyn Fn() -> Option<InputBox>,
    /// What stands behind the cursor, as far as it is known.
    pub(crate) behind: &'a str,
    pub(crate) timing: Timing,
    /// What the last look at the box showed, or that it has not been looked at.
    pub(crate) ahead: Ahead,
    /// Where a line about a failed look goes.
    pub(crate) report: &'a dyn Fn(&str),
}

/// What the last look at the input box showed about the text ahead of the
/// cursor, before a final text goes in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ahead {
    /// The front was looked at: its last character decides the space.
    Front { space: bool },
    /// No look was made for this text yet.
    Look,
    /// The box could not be read, so the text goes in as it is.
    Unread,
}

/// Written when a final text goes in without a look at the box ahead: the
/// text is typed as it is, without a space.
fn typing_without_look_line(pane: &str, why: &str) -> String {
    format!(
        "typing without a look at the input box ahead: pane={}; {}",
        pane.replace('\n', " "),
        why.replace('\n', " ")
    )
}

/// The waits around an input box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Timing {
    /// Between two tries of a call the pane's full queue refused.
    pub(crate) retry: Duration,
    /// How long such a call is tried again.
    pub(crate) grace: Duration,
    /// Between two reads before an update of the live preview and in the check
    /// behind an erase.
    pub(crate) look_poll: Duration,
    /// How long an update waits for its box.
    pub(crate) update_max: Duration,
    /// Between two reads while a marker or a piece has to show or a marker has
    /// to go.
    pub(crate) show_poll: Duration,
    /// How long a piece may take to show, and a marker to go.
    pub(crate) show_max: Duration,
    /// How long a marker may take to show.
    pub(crate) marker_max: Duration,
    /// How long the check goes on before a final text.
    pub(crate) check_max: Duration,
    /// How long an erase waits for a box to show.
    pub(crate) box_max: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            retry: Duration::from_millis(100),
            grace: Duration::from_secs(5),
            look_poll: Duration::from_millis(100),
            update_max: Duration::from_secs(1),
            show_poll: Duration::from_millis(50),
            show_max: Duration::from_secs(5),
            marker_max: Duration::from_secs(30),
            check_max: Duration::from_secs(60),
            box_max: Duration::from_secs(5),
        }
    }
}

#[cfg(test)]
impl Timing {
    /// The same rules in milliseconds.
    pub(crate) fn fast() -> Self {
        Self {
            retry: Duration::from_millis(2),
            grace: Duration::from_millis(30),
            look_poll: Duration::from_millis(2),
            update_max: Duration::from_millis(30),
            show_poll: Duration::from_millis(1),
            show_max: Duration::from_millis(100),
            marker_max: Duration::from_millis(100),
            check_max: Duration::from_millis(100),
            box_max: Duration::from_millis(100),
        }
    }
}

/// Reads the input box of `pane`; the error is why there is none to read.
pub(crate) fn read_box(pane: &str, binary: &str) -> Result<InputBox, String> {
    let raw = read_screen(pane, binary, READ_BOUND).map_err(|why| {
        format!(
            "reading the input box failed ({})",
            why.to_string().replace('\n', " ")
        )
    })?;
    InputBox::find(&raw).ok_or_else(|| "the pane shows no input box".to_string())
}

/// The live preview's hand on one pane, for as long as the daemon runs: it
/// knows what the preview put into the box and takes exactly that out again.
pub(crate) struct PreviewDeliverer {
    pane: String,
    sender: Arc<dyn Deliverer>,
    /// The herdr that reads the pane.
    binary: String,
    timing: Timing,
    typed: Mutex<Typed>,
}

/// What stands in the box because of the preview.
#[derive(Debug, Default)]
struct Typed {
    /// The preview, and what an erase found and put behind it: whitespace and
    /// markers.
    text: String,
    /// So many graphemes at the end of `text` may be missing in the box,
    /// because herdr did not answer the call that typed or erased them.
    unsure: usize,
    /// The last change that erased something and went no further. Spaces the box
    /// did not show then went in place of as many letters.
    last: Option<Rewrite>,
    /// The other text the box may hold after a call that timed out, until a
    /// look with a marker tells which of the two stands there.
    pending: Option<String>,
    /// Every marker that may stand in the box.
    markers: String,
    /// `None` until a marker has shown what stands around the cursor.
    around: Option<Around>,
}

/// A change that took `removed` graphemes off `before` and typed `suffix`.
#[derive(Debug)]
struct Rewrite {
    before: String,
    removed: usize,
    suffix: String,
}

/// So many spaces at the box's end an update allows for.
const UNSEEN_SPACES: usize = 8;

impl Typed {
    /// The preview without what stands behind it.
    fn preview(&self) -> &str {
        self.strip(&self.text)
    }

    /// The preview without the space put ahead of it.
    fn body(&self) -> &str {
        let preview = self.preview();
        preview.strip_prefix(' ').unwrap_or(preview)
    }

    fn strip<'a>(&self, text: &'a str) -> &'a str {
        text.trim_end_matches(|c: char| c.is_whitespace() || self.markers.contains(c))
    }

    /// Every text the preview may stand in the box as, the likeliest first.
    /// Where two are possible after a call that timed out, the shorter first.
    fn candidates(&self) -> Vec<String> {
        let mut texts = vec![self.text.clone()];
        texts.extend(self.pending.clone());
        texts.extend(self.last.iter().flat_map(|last| {
            (0..=UNSEEN_SPACES).map(|spaces| {
                let stood = last.before.clone() + &" ".repeat(spaces);
                without_last(&stood, last.removed).to_string() + &last.suffix
            })
        }));
        let sure = texts
            .iter()
            .filter(|_| self.unsure > 0)
            .map(|text| without_last(text, self.unsure));
        let all = texts.iter().map(String::as_str).chain(sure);
        let mut all: Vec<String> = all.map(|text| self.strip(text).to_string()).collect();
        if self.pending.is_some() || self.unsure > 0 {
            all.sort_by_key(|text| text.graphemes(true).count());
        }
        all
    }
}

impl PreviewDeliverer {
    pub(crate) fn new(
        pane: impl Into<String>,
        sender: Arc<dyn Deliverer>,
        binary: impl Into<String>,
        timing: Timing,
    ) -> Self {
        Self {
            pane: pane.into(),
            sender,
            binary: binary.into(),
            timing,
            typed: Mutex::default(),
        }
    }

    /// The pane this deliverer writes to.
    pub(crate) fn pane(&self) -> &str {
        &self.pane
    }

    fn read(&self) -> Option<InputBox> {
        read_box(&self.pane, &self.binary).ok()
    }

    /// Takes the pane for one operation, from its look at the box to the last
    /// call that follows from it. Whoever else wants the pane waits.
    pub(crate) fn hold(&self) -> HeldPane<'_> {
        HeldPane {
            at: self,
            typed: self
                .typed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            behind: String::new(),
            front_space: None,
        }
    }
}

/// How an erase ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Erased {
    /// Nothing of the preview is left.
    Clear,
    /// The person changed the preview: it was left alone.
    Changed,
    /// There is no box to look at, for this reason, and nothing was sent.
    NoBox(String),
    /// Some of it may be left, for this reason; it stays tracked.
    Failed(String),
}

/// A pane's preview while one operation has the pane to itself.
pub(crate) struct HeldPane<'a> {
    at: &'a PreviewDeliverer,
    typed: MutexGuard<'a, Typed>,
    /// What the last erase found behind the cursor.
    pub(crate) behind: String,
    /// Whether the text ahead of the cursor needs a space before a final
    /// text, as the last erase look showed it: without the preview and its
    /// space. `None` until a look shows the front.
    pub(crate) front_space: Option<bool>,
}

impl HeldPane<'_> {
    /// Whether the preview has text in the box, or a marker of its own. A space
    /// it left at a line's end is neither.
    pub(crate) fn has_text(&self) -> bool {
        !self.typed.text.trim().is_empty()
    }

    /// Whether a read of the box has shown what stands around the cursor.
    pub(crate) fn is_seen(&self) -> bool {
        self.typed.around.is_some()
    }

    /// Leaves whatever stands in the box to the person.
    pub(crate) fn forget(&mut self) {
        *self.typed = Typed::default();
    }

    /// Makes the box show `text`: only the graphemes that differ are erased and
    /// only the new ones typed. `Ok(false)`: the box is not what the preview
    /// left there, and nothing was sent.
    pub(crate) fn update(&mut self, text: &str) -> Result<bool, String> {
        let mut text = crate::preview::sanitize::sanitize(text);
        if text.is_empty() {
            return Ok(true);
        }
        // While a call that timed out is unanswered, nothing more is sent:
        // only a look with a marker tells which of the two texts stands there.
        if self.typed.body() == text || self.typed.unsure > 0 || self.typed.pending.is_some() {
            return Ok(true);
        }
        // Without an erase right before, only a look tells what stands ahead.
        if self.typed.preview().is_empty() && self.front_space.is_none() {
            if let Some(shown) = self.at.read() {
                return self.begin(&shown, composed(&text));
            }
        }
        if self.typed.around.is_some() {
            // The box gives letters back composed, and that is compared.
            text = composed(&text);
        }
        match self.in_step() {
            Some(false) => return Ok(false),
            None => return Ok(true),
            Some(true) => {}
        }
        let space = if self.typed.preview().is_empty() {
            // An erase has just looked at the box: the front it showed decides
            // the space.
            self.front_space == Some(true)
        } else {
            self.typed.text.starts_with(' ')
        };
        let text = if space { format!(" {text}") } else { text };
        let old = self.typed.text.clone();
        let mut common = common_prefix_end(&old, &text);
        // A last word the new text extends is rewritten whole only when that
        // types further than the word stands: a word that fills a call goes on
        // from where it ends.
        if text.starts_with(&old) && first_chars(&text[common..]).len() <= old.len() - common {
            common = old.len();
        }
        if common == old.len() {
            self.typed.last = None;
            let tail = first_chars(&text[common..]);
            let tracked = format!("{old}{tail}");
            self.type_text(tail, tracked)?;
            return Ok(true);
        }
        self.rewrite(&old, common, &text)
    }

    /// Sends `old[common..]` as backspaces and at most 700 new characters of
    /// `text[common..]` after them, 256 backspaces per call.
    fn rewrite(&mut self, old: &str, common: usize, text: &str) -> Result<bool, String> {
        let suffix = first_chars(&text[common..]);
        let removed = old[common..].graphemes(true).count();
        let typed = format!("{}{suffix}", &old[..common]);
        let last = |before: &str, removed, suffix: &str| Rewrite {
            before: before.to_string(),
            removed,
            suffix: suffix.to_string(),
        };
        let mut left = removed;
        while left > 0 {
            let batch = left.min(CALL_GRAPHEMES);
            let tail = if left == batch { suffix } else { "" };
            let keys = format!("{}{tail}", BACKSPACE.repeat(batch));
            let sent = send_patiently(&*self.at.sender, &self.at.pane, &keys, &self.at.timing);
            if let Err(why) = sent {
                if matches!(why, DeliveryError::TimedOut { .. }) {
                    self.typed.last = Some(last(&self.typed.text, batch, tail));
                    self.typed.pending =
                        Some(without_last(&self.typed.text, batch).to_string() + tail);
                }
                return Err(why.to_string());
            }
            left -= batch;
            self.typed.text = without_last(&self.typed.text, batch).to_string();
        }
        self.typed.last = Some(last(old, removed, suffix));
        self.typed.text = typed;
        Ok(true)
    }

    /// Types the first characters of a preview. A marker shows what stands
    /// around the cursor, and goes with the call that types them. One space
    /// goes ahead of the text when the front needs one.
    fn begin(&mut self, shown: &InputBox, text: String) -> Result<bool, String> {
        let Some(look) = self.look(shown)? else {
            // The person is typing right now: the next update looks again.
            self.forget();
            return Ok(true);
        };
        let markers = self.markers_at_the_end(&look.front.text).to_string();
        let front = &look.front.text[..look.front.text.len() - markers.len()];
        let space = !text.is_empty() && input_box::needs_space(front, look.front.width);
        let text = if space { format!(" {text}") } else { text };
        let text = first_chars(&text).to_string();
        self.typed.around = Some(Around::of(&look.front.text, &markers, &look.after));
        let taken_off = BACKSPACE.repeat(markers.chars().count() + 1);
        self.type_text(&(taken_off + &text), text)?;
        Ok(true)
    }

    /// Sends `keys`, behind which the box shows `text` as the preview.
    fn type_text(&mut self, keys: &str, text: String) -> Result<(), String> {
        if keys.is_empty() {
            return Ok(());
        }
        let sent = self.at.sender.insert(&self.at.pane, keys);
        if let Err(DeliveryError::TimedOut { .. }) = &sent {
            self.typed.unsure = keys
                .graphemes(true)
                .count()
                .min(text.graphemes(true).count());
        }
        if matches!(sent, Ok(()) | Err(DeliveryError::TimedOut { .. })) {
            self.typed.text = text;
        }
        sent.map_err(|why| why.to_string())
    }

    /// Waits until the box shows what the preview left there, and tracks it with
    /// the whitespace it stands there with. A pane without a box counts as in
    /// step, except a seen preview's: `None` is that one in a hidden box.
    fn in_step(&mut self) -> Option<bool> {
        if self.typed.text.is_empty() {
            return Some(true);
        }
        let at = self.at;
        let wait = at.timing;
        let mut differed = false;
        let seen = watch(
            || at.read(),
            wait.look_poll,
            wait.update_max,
            |shown| {
                let found = self.in_place(&shown);
                differed |= found.is_none();
                found
            },
        );
        match seen {
            Ok(found) => {
                self.typed.markers.retain(|marker| found.contains(marker));
                self.typed.text = found;
                self.typed.last = None;
                Some(true)
            }
            Err(Unseen::NoBox) if !differed => self.typed.around.is_none().then_some(true),
            Err(_) => Some(false),
        }
    }

    fn in_place(&mut self, shown: &InputBox) -> Option<String> {
        let tail = self.typed.text[self.typed.preview().len()..].to_string();
        let mut candidates = self.typed.candidates();
        candidates[0].push_str(&tail);
        if self.typed.around.is_none() {
            // The pane showed no box when the preview began.
            let found = candidates
                .iter()
                .find_map(|preview| shown.whole(&Around::default(), preview, ""))?;
            self.typed.around = Some(Around::of(&shown.text, &found, ""));
            return Some(found);
        }
        let around = self.typed.around.as_ref()?;
        candidates
            .iter()
            .find_map(|preview| shown.in_place(around, preview))
    }

    /// Erases the preview when it stands whole in front of the cursor, or, of a
    /// running take (`live`), a beginning of it, and nothing otherwise. Ahead of
    /// a final text (`checked`) the box has to lose it first. With `wait`, a box
    /// out of sight is waited for up to `box_max`, the read that shows it first.
    pub(crate) fn erase(&mut self, live: bool, checked: bool, wait: bool) -> Erased {
        let began = Instant::now();
        let mut read = read_box(&self.at.pane, &self.at.binary);
        while wait && read.is_err() && began.elapsed() < self.at.timing.box_max {
            std::thread::sleep(self.at.timing.look_poll);
            read = read_box(&self.at.pane, &self.at.binary);
        }
        let shown = match read {
            Ok(shown) => shown,
            Err(why) => return Erased::NoBox(why),
        };
        let look = match self.look(&shown) {
            Ok(Some(look)) => look,
            Ok(None) => {
                self.forget();
                return Erased::Changed;
            }
            Err(why) => return Erased::Failed(why),
        };
        let around = self.typed.around.take().unwrap_or_default();
        let found = self.find(&look, &around, live);
        let ended = match &found {
            Some(_) => Erased::Clear,
            None if look.front.scrolled => Erased::Changed,
            None if look
                .front
                .holds_some_of(&around, &look.after, self.typed.preview()) =>
            {
                Erased::Changed
            }
            None => Erased::Clear,
        };
        let erased = found
            .as_deref()
            .map(|found| self.typed.strip(found).to_string());
        let ours = found.unwrap_or_else(|| self.markers_at_the_end(&look.front.text).to_string());
        let mut front = input_box::front_before(&look.front.text, &ours);
        if look.front.scrolled && front.is_empty() {
            // The preview fills the box and the front scrolled off it: the
            // last look that showed the front still says what it ends in.
            front.clone_from(&around.ahead);
        }
        self.front_space = Some(input_box::needs_space(&front, look.front.width));
        let mut now = Around::of(&look.front.text, &ours, &look.after);
        if look.front.scrolled && bare(&around.ahead).ends_with(&bare(&now.ahead)) {
            // An earlier look saw more of it.
            now.ahead = around.ahead;
        }
        self.typed.around = Some(now);
        self.behind = look.after;
        (self.typed.unsure, self.typed.last, self.typed.pending) = (0, None, None);
        self.typed.text = format!("{ours}{}", look.marker);
        let all = (self.typed.text.clone(), self.typed.markers.clone());
        let count = all.0.graphemes(true).count();
        if let Err(why) = self.backspace(count) {
            self.typed.last = Some(Rewrite {
                removed: count - self.typed.text.graphemes(true).count(),
                before: all.0,
                suffix: String::new(),
            });
            return Erased::Failed(why.to_string());
        }
        let gone = match erased.filter(|erased| checked && !erased.is_empty()) {
            Some(erased) => self.check(&erased, look.marker),
            None => self.loses(look.marker, checked),
        };
        if let Err((why, all_there)) = gone {
            if all_there {
                let (text, markers) = all;
                self.typed.text = text + &self.typed.text;
                self.typed.markers = markers + &self.typed.markers;
            }
            return Erased::Failed(why);
        }
        ended
    }

    /// Whether `marker` leaves the box: one that ignores its backspaces keeps it.
    /// The error comes with whether everything still stands there.
    fn loses(&self, marker: char, checked: bool) -> Result<(), (String, bool)> {
        let wait = self.at.timing;
        let limit = if checked {
            wait.check_max
        } else {
            wait.show_max
        };
        let gone = |shown: InputBox| (!shown.text.contains(marker)).then_some(());
        match watch(|| self.at.read(), wait.show_poll, limit, gone) {
            Err(Unseen::TooLate) => Err((NOT_ERASED.to_string(), true)),
            Ok(()) | Err(Unseen::NoBox) => Ok(()),
        }
    }

    /// The preview as it stands in front of the cursor.
    fn find(&self, look: &Look, around: &Around, live: bool) -> Option<String> {
        let front = &look.front;
        let markers = self.typed.markers.as_str();
        let mut candidates = self.typed.candidates();
        // One that fills all the room behind the text ahead comes first.
        let room = bare(self.typed.strip(&front.text));
        let ahead = bare(&around.ahead);
        candidates.sort_by_key(|preview| room != ahead.clone() + &bare(preview));
        candidates
            .iter()
            .find_map(|preview| front.whole(around, preview, markers))
            .or_else(|| {
                // With more behind the marker the cursor stands inside it.
                let ends_here = bare(&look.after) == bare(&around.behind);
                let mut previews = candidates.iter().filter(|_| live && ends_here);
                previews.find_map(|preview| front.shortened(around, preview, markers))
            })
    }

    /// Whether the box lost `erased` and the `marker` behind it. A second marker
    /// behind the backspaces shows that all of them are worked off. It is typed
    /// only once the box looks empty of the preview, because everything the
    /// person types behind it keeps it from being taken off again. The error
    /// comes with whether everything still stands there.
    fn check(&mut self, erased: &str, marker: char) -> Result<(), (String, bool)> {
        let wait = self.at.timing;
        let around = self.typed.around.clone().unwrap_or_default();
        let markers = marker.to_string();
        let left = |shown: &InputBox| {
            shown.text.contains(marker) || shown.still_holds(&around, erased, &markers)
        };
        let mut last = None;
        let seen = watch(
            || self.at.read(),
            wait.show_poll,
            wait.check_max,
            |shown| {
                let front = shown.without_end(&around.behind);
                let gone = !left(&front);
                last = Some(shown);
                gone.then_some(())
            },
        );
        let late = matches!(seen, Err(Unseen::TooLate));
        let (Some(shown), Ok(()) | Err(Unseen::TooLate)) = (last, seen) else {
            // The pane shows no box any more.
            return Ok(());
        };
        let Some(look) = self.look(&shown).map_err(|why| (why, late))? else {
            // The person typed behind the marker in this moment: nothing is
            // known of the front, so no space goes ahead of the text.
            self.typed.text.clear();
            self.front_space = None;
            return Ok(());
        };
        if left(&look.front) {
            return Err((NOT_ERASED.to_string(), true));
        }
        let ours = self.markers_at_the_end(&look.front.text);
        let front = input_box::front_before(&look.front.text, ours);
        self.front_space = Some(input_box::needs_space(&front, look.front.width));
        self.backspace(1).map_err(|why| (why.to_string(), false))
    }

    /// The markers `text` ends with.
    fn markers_at_the_end<'b>(&self, text: &'b str) -> &'b str {
        let own = text.trim_end_matches(|c: char| self.typed.markers.contains(c));
        &text[own.len()..]
    }

    /// Types a marker into the box `before` and waits until it shows. `None`:
    /// the person typed behind it, so it stays where it is.
    fn look(&mut self, before: &InputBox) -> Result<Option<Look>, String> {
        let taken = |c: &char| before.text.contains(*c) || self.typed.text.contains(*c);
        let marker = marker_for(taken).ok_or(NOT_ERASED)?;
        self.type_marker(marker).map_err(|why| why.to_string())?;
        let look = wait_for_marker(
            || self.at.read(),
            &self.at.timing,
            marker,
            self.at.timing.marker_max,
        )
        .map_err(|_| NOT_ERASED)?;
        // With nothing typed behind it, the marker stands in front of what is
        // known to stand there, or between texts that stood side by side.
        let behind = self
            .typed
            .around
            .as_ref()
            .map(|around| around.behind.as_str());
        if !stood_alone(&before.text, &look, behind, self.typed.markers.as_str()) {
            return Ok(None);
        }
        Ok(Some(look))
    }

    /// Erases the preview by the count of what was typed, in a pane without a
    /// box to look at. Of two texts a call that timed out leaves possible,
    /// never more than the shorter one.
    pub(crate) fn erase_counted(&mut self) -> Result<(), DeliveryError> {
        self.typed.text = without_last(&self.typed.text, self.typed.unsure).to_string();
        self.typed.unsure = 0;
        if let Some(other) = self.typed.pending.take() {
            if other.graphemes(true).count() < self.typed.text.graphemes(true).count() {
                self.typed.text = other;
            }
        }
        let count = self.typed.text.graphemes(true).count();
        self.backspace(count)
    }

    fn type_marker(&mut self, marker: char) -> Result<(), DeliveryError> {
        let sent = send_marker(&*self.at.sender, &self.at.pane, marker, &self.at.timing);
        if matches!(sent, Ok(()) | Err(DeliveryError::TimedOut { .. })) {
            if sent.is_err() || self.typed.unsure > 0 {
                self.typed.unsure += 1;
            }
            self.typed.text.push(marker);
            if let Some(last) = &mut self.typed.last {
                last.suffix.push(marker);
            }
            self.typed.markers.push(marker);
        }
        sent
    }

    /// Sends `count` backspaces and takes what every accepted call erased off
    /// the tracked text.
    fn backspace(&mut self, count: usize) -> Result<(), DeliveryError> {
        let mut left = count;
        while left > 0 {
            let batch = left.min(CALL_GRAPHEMES);
            let keys = BACKSPACE.repeat(batch);
            match send_patiently(&*self.at.sender, &self.at.pane, &keys, &self.at.timing) {
                Ok(()) => {
                    self.typed.text = without_last(&self.typed.text, batch).to_string();
                    self.typed.unsure = self.typed.unsure.saturating_sub(batch);
                    left -= batch;
                }
                Err(why) => {
                    if matches!(why, DeliveryError::TimedOut { .. }) {
                        self.typed.unsure = self.typed.unsure.max(batch);
                    }
                    return Err(why);
                }
            }
        }
        if self.typed.text.is_empty() {
            self.typed.markers.clear();
        }
        Ok(())
    }
}

/// What a marker showed.
struct Look {
    /// The box up to the marker.
    front: InputBox,
    /// What stands behind it.
    after: String,
    marker: char,
}

/// One character that may serve as a marker: none of `taken`.
fn marker_for(taken: impl Fn(&char) -> bool) -> Option<char> {
    "·•¤§¶†‡".chars().chain('①'..='⓿').find(|c| !taken(c))
}

/// Whether the box, `stood` before the marker was typed and `look` once it
/// showed, shows the marker stood alone: nothing typed behind it and nothing
/// changed ahead. `behind` is what is known to stand behind the cursor.
fn stood_alone(stood: &str, look: &Look, behind: Option<&str>, markers: &str) -> bool {
    let own = |text: &str| bare(text).replace(|c| markers.contains(c), "");
    let (stood, after_it) = (own(stood), own(&look.after));
    match behind {
        Some(behind) if after_it == own(behind) => true,
        // Text ahead may still have been on its way.
        None if stood.ends_with(&after_it) => true,
        _ => {
            stood.contains(&(own(&look.front.text[last_chars(&look.front.text, 24)..]) + &after_it))
        }
    }
}

/// Types one marker character into `pane`.
fn send_marker(
    deliverer: &dyn Deliverer,
    pane: &str,
    marker: char,
    timing: &Timing,
) -> Result<(), DeliveryError> {
    let mut buf = [0; 4];
    send_patiently(deliverer, pane, marker.encode_utf8(&mut buf), timing)
}

/// Waits until `marker` shows in the box, at most for `limit`.
fn wait_for_marker(
    read_box: impl Fn() -> Option<InputBox>,
    timing: &Timing,
    marker: char,
    limit: Duration,
) -> Result<Look, Unseen> {
    let (front, after) = watch(read_box, timing.show_poll, limit, |shown| {
        shown.split(marker)
    })?;
    Ok(Look {
        front,
        after,
        marker,
    })
}

/// Looks at a box that has not been looked at: types a marker, waits at most
/// `show_max` for it to show alone, and returns what it showed. `Ok(None)`
/// when the pane shows no box to look at; `Err(why)` when the look failed.
fn look_ahead(
    deliverer: &dyn Deliverer,
    pane: &str,
    read_box: &dyn Fn() -> Option<InputBox>,
    timing: &Timing,
) -> Result<Option<Look>, String> {
    let Some(before) = read_box() else {
        return Ok(None);
    };
    let marker = marker_for(|c| before.text.contains(*c))
        .ok_or_else(|| "the input box holds every marker character".to_string())?;
    match send_marker(deliverer, pane, marker, timing) {
        Ok(()) | Err(DeliveryError::TimedOut { .. }) => {}
        Err(why) => return Err(why.to_string()),
    }
    let look =
        wait_for_marker(read_box, timing, marker, timing.show_max).map_err(
            |unseen| match unseen {
                Unseen::NoBox => "the pane stopped showing an input box".to_string(),
                Unseen::TooLate => "the marker did not show in the input box".to_string(),
            },
        )?;
    if !stood_alone(&before.text, &look, None, "") {
        return Err("the input box changed behind the marker".to_string());
    }
    Ok(Some(look))
}

/// Why a preview is still in the box, where herdr gave no reason of its own.
pub(crate) const NOT_ERASED: &str = "the live preview could not be erased";

/// `text` without its last `count` graphemes.
fn without_last(text: &str, count: usize) -> &str {
    let at = text
        .grapheme_indices(true)
        .rev()
        .take(count)
        .last()
        .map_or(text.len(), |(at, _)| at);
    &text[..at]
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
}

#[cfg(test)]
mod tests {
    use super::tests_support::{Call, FakeDeliverer};
    use super::*;

    /// `deliver` of a text short enough for one call, whose box was not
    /// looked at.
    fn deliver_now(
        deliverer: &dyn Deliverer,
        submit: bool,
        agent: Option<&str>,
        pane: &str,
        text: &str,
    ) -> Result<(), DeliveryError> {
        let typing = Typing {
            read_box: &|| panic!("a text with no look reads no box"),
            behind: "",
            timing: Timing::fast(),
            ahead: Ahead::Unread,
            report: &|_| {},
        };
        deliver(deliverer, submit, agent, pane, text, &typing)
    }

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

    #[cfg(unix)]
    fn preview_for(recorder: &tests_support::RecordingHerdr) -> PreviewDeliverer {
        PreviewDeliverer::new(
            "w1:p2",
            Arc::new(recorder.deliverer()),
            "/no/herdr/to/read/the/box/with",
            Timing::fast(),
        )
    }

    #[cfg(unix)]
    fn tracked(preview: &PreviewDeliverer) -> usize {
        preview.hold().typed.text.graphemes(true).count()
    }

    #[cfg(unix)]
    #[test]
    fn a_growing_preview_sends_only_the_suffix_and_nothing_when_unchanged() {
        let recorder = tests_support::RecordingHerdr::new("preview-grow");
        let preview = preview_for(&recorder);
        preview.hold().update("spawn worker").expect("first show");
        preview
            .hold()
            .update("spawn worker tasks in")
            .expect("grow");
        preview
            .hold()
            .update("spawn worker tasks in")
            .expect("unchanged");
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
        preview.hold().update("spawn worker tas").expect("partial");
        preview
            .hold()
            .update("spawn worker tasks in")
            .expect("grown");
        assert_eq!(
            recorder.calls(),
            vec![
                vec!["pane", "send-text", "w1:p2", "spawn worker tas"],
                vec!["pane", "send-text", "w1:p2", "\u{7f}\u{7f}\u{7f}tasks in"],
            ]
        );

        let single = tests_support::RecordingHerdr::new("preview-single-word");
        let preview = preview_for(&single);
        preview.hold().update("hel").expect("partial");
        preview.hold().update("hello").expect("grown");
        assert_eq!(
            single.calls(),
            vec![
                vec!["pane", "send-text", "w1:p2", "hel"],
                vec!["pane", "send-text", "w1:p2", "\u{7f}\u{7f}\u{7f}hello"],
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn erasing_with_nothing_sent_makes_no_herdr_call() {
        let recorder = tests_support::RecordingHerdr::new("preview-empty-erase");
        let preview = preview_for(&recorder);
        preview.hold().erase_counted().expect("nothing to erase");
        preview.hold().update("").expect("nothing to show");
        preview.hold().erase_counted().expect("nothing to erase");
        assert_eq!(recorder.calls(), Vec::<Vec<String>>::new());
        assert_eq!(tracked(&preview), 0);
    }

    #[cfg(unix)]
    #[test]
    fn preview_backspaces_count_grapheme_clusters_not_chars_or_bytes() {
        let combining = tests_support::RecordingHerdr::new("preview-combining");
        let preview = preview_for(&combining);
        // "e" plus U+0301 is one grapheme cluster of two code points.
        preview.hold().update("spawn e\u{301}").expect("first");
        preview.hold().update("spawn x").expect("second");
        assert_eq!(
            combining.calls(),
            vec![
                vec!["pane", "send-text", "w1:p2", "spawn e\u{301}"],
                vec!["pane", "send-text", "w1:p2", "\u{7f}x"],
            ]
        );

        let emoji = tests_support::RecordingHerdr::new("preview-emoji");
        let emoji_preview = preview_for(&emoji);
        // A thumbs-up with a skin-tone modifier is one cluster of two code
        // points too; the space before it is the second erased grapheme.
        emoji_preview.hold().update("ok 👍🏽").expect("first");
        emoji_preview.hold().update("ok").expect("second");
        assert_eq!(
            emoji.calls(),
            vec![
                vec!["pane", "send-text", "w1:p2", "ok 👍🏽"],
                vec!["pane", "send-text", "w1:p2", "\u{7f}\u{7f}"],
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn erasing_counts_graphemes_not_chars_or_bytes() {
        let recorder = tests_support::RecordingHerdr::new("preview-erase-graphemes");
        let preview = preview_for(&recorder);
        preview.hold().update("ok 👍🏽 e\u{301}").expect("show");
        preview.hold().erase_counted().expect("erase");
        let keys = BACKSPACE.repeat(6);
        let erased = vec!["pane", "send-text", "w1:p2", &keys];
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
        preview.hold().update("éa").expect("first");
        preview.hold().update("éb").expect("second");
        assert_eq!(
            combining.calls(),
            vec![
                vec!["pane", "send-text", "w1:p2", "éa"],
                vec!["pane", "send-text", "w1:p2", "\u{7f}b"],
            ]
        );

        let emoji = tests_support::RecordingHerdr::new("preview-shared-emoji");
        let emoji_preview = preview_for(&emoji);
        emoji_preview.hold().update("ok 👍🏽 x").expect("first");
        emoji_preview.hold().update("ok 👍🏽 y").expect("second");
        assert_eq!(
            emoji.calls(),
            vec![
                vec!["pane", "send-text", "w1:p2", "ok 👍🏽 x"],
                vec!["pane", "send-text", "w1:p2", "\u{7f}y"],
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_preview_types_no_control_character_but_its_backspaces() {
        let recorder = tests_support::RecordingHerdr::new("preview-keys");
        let preview = preview_for(&recorder);
        preview
            .hold()
            .update("hello\nworld\tagain\r")
            .expect("first");
        preview.hold().update("hello").expect("second");
        let keys = BACKSPACE.repeat(12);
        let erased = vec!["pane", "send-text", "w1:p2", &keys];
        assert_eq!(
            recorder.calls(),
            vec![
                vec!["pane", "send-text", "w1:p2", "hello world again"],
                erased,
            ]
        );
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
        preview.hold().update("spawn worker").expect("first");
        assert_eq!(
            preview.hold().update("spawn worker tasks"),
            Err("pane_busy".to_string())
        );
        assert_eq!(tracked(&preview), 12);
        preview.hold().erase_counted().expect("erase");
        assert_eq!(tracked(&preview), 0);
        let keys = BACKSPACE.repeat(12);
        let erased = vec!["pane", "send-text", "w1:p2", &keys];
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
    fn a_failed_erase_leaves_the_successfully_sent_text_counted() {
        let recorder = tests_support::RecordingHerdr::with_policy(
            "preview-fail-keys",
            "case \"$4\" in *\"$(printf '\\177')\"*) \
             printf '%s\\n' '{\"error\":{\"code\":\"pane_busy\",\"message\":\"busy\"}}'; \
             exit 1;; esac",
        );
        let preview = preview_for(&recorder);
        preview.hold().update("spawn worker tas").expect("first");
        assert_eq!(
            preview.hold().update("spawn worker tasks in"),
            Err("pane_busy".to_string())
        );
        assert_eq!(tracked(&preview), 16);
        assert_eq!(
            preview.hold().erase_counted(),
            Err(DeliveryError::Rejected("pane_busy".into()))
        );
        assert_eq!(tracked(&preview), 16);
    }

    #[cfg(unix)]
    #[test]
    fn a_refused_update_leaves_the_box_and_what_was_tracked_as_before() {
        let recorder = tests_support::RecordingHerdr::with_policy(
            "preview-fail-suffix",
            "case \"$2\" in send-text) case \"$4\" in *\"$(printf '\\177')\"*) \
             printf '%s\\n' '{\"error\":{\"code\":\"pane_busy\",\"message\":\"busy\"}}'; \
             exit 1;; esac;; esac",
        );
        let preview = preview_for(&recorder);
        preview.hold().update("spawn worker tas").expect("first");
        assert_eq!(
            preview.hold().update("spawn worker tasks in"),
            Err("pane_busy".to_string())
        );
        assert_eq!(tracked(&preview), 16);
        assert_eq!(
            recorder.calls(),
            vec![
                vec!["pane", "send-text", "w1:p2", "spawn worker tas"],
                vec!["pane", "send-text", "w1:p2", "\u{7f}\u{7f}\u{7f}tasks in"],
            ]
        );
    }

    #[test]
    fn insert_only_never_calls_submit() {
        let fake = FakeDeliverer::ok();
        assert_eq!(
            deliver_now(&fake, false, Some("claude"), "w1:p2", "hello"),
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
            deliver_now(&fake, true, Some("claude"), "w1:p2", "hello"),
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
        assert_eq!(deliver_now(&fake, true, None, "w1:p2", "hello"), Ok(()));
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
        assert_eq!(deliver_now(&fake, true, Some(""), "w1:p2", "hello"), Ok(()));
        assert_eq!(
            fake.calls(),
            vec![Call::Insert("w1:p2".into(), "hello".into())]
        );
    }

    #[test]
    fn a_rejected_call_is_propagated_unchanged() {
        let fake = FakeDeliverer::failing(DeliveryError::Rejected("pane_not_found".into()));
        let result = deliver_now(&fake, false, None, "w99:p99", "hello");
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
}
