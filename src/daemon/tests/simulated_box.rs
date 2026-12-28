//! An agent's input box in memory, behind a fake herdr that can lag, refuse,
//! time out and ignore, and the preview's erase run against it.
//!
//! The box wraps, trims and scrolls the way Claude Code 2.1.358 was measured to
//! on 2026-12-28.

use super::*;
use crate::delivery::{Deliverer, DeliveryError, Timing};
use std::sync::atomic::AtomicUsize;
use std::sync::{mpsc, Mutex, MutexGuard};
use std::time::Duration;
use unicode_segmentation::UnicodeSegmentation;

const PANE: &str = "w1:p1";
const FINAL: &str = "the final words";
const DEL: char = '\u{7f}';
const PERSON: &str = "PERSON ";

/// The keys that move the cursor by one character.
const LEFT: &str = "\u{1b}[D";
const RIGHT: &str = "\u{1b}[C";

/// What a pane shows and what was typed into it.
#[derive(Clone)]
pub(super) struct Screen {
    /// The text ahead of the cursor.
    pub(super) text: String,
    /// The text behind it.
    behind: String,
    width: usize,
    height: usize,
    /// The lines above the prompt of a shell, which has no box.
    shell: Option<String>,
    /// The upper frame line scrolls away with the text above it.
    frameless: bool,
}

impl Screen {
    pub(super) fn new(text: &str, width: usize, height: usize) -> Self {
        Self {
            text: text.to_string(),
            behind: String::new(),
            width,
            height,
            shell: None,
            frameless: false,
        }
    }

    /// Types `keys`: U+007F takes the last grapheme away, and a long text that
    /// arrives at once is folded.
    pub(super) fn type_in(&mut self, keys: &str) {
        if self.shell.is_none() && !keys.contains(DEL) && keys.chars().count() > 800 {
            self.text.push_str("[Pasted text #1]");
            return;
        }
        let mut rest = keys;
        while let Some(key) = [LEFT, RIGHT]
            .into_iter()
            .find(|arrow| rest.starts_with(arrow))
            .or_else(|| rest.graphemes(true).next())
        {
            rest = &rest[key.len()..];
            let last = self.text.grapheme_indices(true).next_back();
            let kept = last.map_or(0, |(at, _)| at);
            if key == LEFT {
                self.behind = self.text[kept..].to_string() + &self.behind;
                self.text = self.text[..kept].to_string();
            } else if key == RIGHT {
                let next = self.behind.graphemes(true).next().map_or(0, str::len);
                self.text.push_str(&self.behind[..next]);
                self.behind = self.behind[next..].to_string();
            } else if key.starts_with(DEL) {
                self.text = self.text[..kept].to_string();
            } else {
                // A letter and its mark become one character.
                self.text.push_str(&key.replace("e\u{301}", "é"));
            }
        }
    }

    /// Everything in the box.
    fn whole(&self) -> String {
        format!("{}{}", self.text, self.behind)
    }

    /// The box's lines. A word that does not fit goes to the next line, one
    /// longer than a line is cut, and a space behind a full line takes up the
    /// first column of the next. Spaces at the start of a wrapped line do not
    /// show.
    fn rows(&self) -> Vec<String> {
        let wide = |key: &str| {
            // Every consonant of a Hindi cluster takes a column.
            let consonants = key.matches(|c| ('\u{904}'..='\u{939}').contains(&c));
            let two = key.contains(['漢', '\u{200d}', '✅']);
            consonants.count().max(1 + usize::from(two))
        };
        let columns = |text: &str| text.graphemes(true).map(wide).sum::<usize>();
        let width = self.width;
        let mut shown = Vec::new();
        for line in self.whole().split('\n') {
            let mut rows = vec![String::new()];
            for (at, word) in line.split(' ').enumerate() {
                let mut used = columns(&rows[rows.len() - 1]);
                if at > 0 {
                    if used >= width {
                        rows.push(String::new());
                        used = 0;
                    }
                    rows.last_mut().expect("a line").push(' ');
                    used += 1;
                }
                let long = columns(word);
                let cut_here = 1 + (long + used).saturating_sub(width + 1) / width;
                let fits_better_below = long > width && (long - 1) / width < cut_here;
                if fits_better_below
                    || (long <= width && long > 0 && used > 0 && used + long > width)
                {
                    rows.push(String::new());
                }
                for key in word.graphemes(true) {
                    if columns(&rows[rows.len() - 1]) + wide(key) > width {
                        rows.push(String::new());
                    }
                    rows.last_mut().expect("a line").push_str(key);
                }
            }
            for (at, row) in rows.into_iter().enumerate() {
                shown.push(if at == 0 {
                    row
                } else {
                    row.trim_start().to_string()
                });
            }
        }
        shown
    }

    /// What `herdr pane read` prints.
    pub(super) fn draw(&self) -> String {
        if let Some(above) = &self.shell {
            return format!("{above}$ {}\n", self.whole().trim_end());
        }
        let bar = "─".repeat(self.width + 4);
        let mut rows = self.rows();
        if self.whole().is_empty() {
            rows = vec!["Try \"edit <filepath> to…\"".to_string()];
        }
        let hidden = rows.len().saturating_sub(self.height);
        // The conversation above holds the box's own words.
        let mut lines = vec![format!("● {PREVIEW}"), format!("  {BEFORE}{PREVIEW}")];
        if hidden == 0 {
            lines.push(format!("{}── my-session ─", "─".repeat(self.width - 11)));
        } else if self.frameless {
            lines.clear();
        } else {
            lines.push(format!(
                "─── ↑ {hidden} more {}",
                "─".repeat(self.width - 9)
            ));
        }
        for (at, row) in rows.iter().enumerate().skip(hidden) {
            let indent = if at == 0 { "❯\u{a0}" } else { "  " };
            lines.push(format!("{indent}{row}").trim_end().to_string());
        }
        lines.extend([bar, "  ⏸ manual mode on".to_string(), String::new()]);
        lines.join("\n")
    }
}

/// What the fake herdr does with a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Take,
    /// The person's keys follow so closely that the box shows both at once.
    TakeWith(&'static str),
    /// The pane's queue is full.
    Refuse,
    /// Answers ok, and the box never sees it.
    Ignore,
    TimeOutTaken,
    TimeOutLost,
}

type Policy = Box<dyn FnMut(&str) -> Verdict + Send>;
type Lag = Box<dyn FnMut(&str) -> u64 + Send>;

/// The pane, its herdr and the person at the keyboard.
struct Desk {
    dir: std::path::PathBuf,
    screen: Arc<Mutex<Screen>>,
    /// Keys on their way to the box, each with the milliseconds it takes.
    queue: Mutex<mpsc::Sender<(u64, String)>>,
    pending: Arc<AtomicUsize>,
    lag: Mutex<Lag>,
    policy: Mutex<Policy>,
    /// What was sent, and `PERSON` with what the person typed in between.
    calls: Mutex<Vec<String>>,
    /// The word the person types behind the so-manyeth call from now on.
    word: Mutex<Option<(usize, String)>>,
    toasts: Mutex<Vec<String>>,
    submitted: Mutex<Vec<String>>,
}

fn held<T: ?Sized>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn paint(dir: &std::path::Path, screen: &Screen) {
    std::fs::write(dir.join("next"), screen.draw()).expect("draw the screen");
    std::fs::rename(dir.join("next"), dir.join("screen")).expect("show the screen");
}

impl Desk {
    fn new(screen: Screen) -> Arc<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("herdr-voice-desk-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        paint(&dir, &screen);
        let screen = Arc::new(Mutex::new(screen));
        let pending = Arc::new(AtomicUsize::new(0));
        let (queue, keys) = mpsc::channel::<(u64, String)>();
        thread::spawn({
            let (screen, pending) = (Arc::clone(&screen), Arc::clone(&pending));
            let dir = dir.clone();
            move || {
                for (wait, keys) in keys {
                    thread::sleep(Duration::from_millis(wait));
                    let mut screen = held(&screen);
                    screen.type_in(&keys);
                    paint(&dir, &screen);
                    pending.fetch_sub(1, Ordering::SeqCst);
                }
            }
        });
        Arc::new(Self {
            dir,
            screen,
            queue: Mutex::new(queue),
            pending,
            lag: Mutex::new(Box::new(|_| 0)),
            policy: Mutex::new(Box::new(|_| Verdict::Take)),
            calls: Mutex::default(),
            word: Mutex::default(),
            toasts: Mutex::default(),
            submitted: Mutex::default(),
        })
    }

    /// Whoever types, the keys go through the pane's one queue.
    fn press(&self, keys: &str) {
        let wait = (held(&self.lag))(keys);
        self.pending.fetch_add(1, Ordering::SeqCst);
        held(&self.queue)
            .send((wait, keys.to_string()))
            .expect("the box runs");
    }

    fn settle(&self) {
        while self.pending.load(Ordering::SeqCst) > 0 {
            thread::sleep(Duration::from_micros(200));
        }
    }

    fn text(&self) -> String {
        self.settle();
        held(&self.screen).whole()
    }

    fn edit(&self, change: impl FnOnce(&mut Screen)) {
        self.settle();
        let mut screen = held(&self.screen);
        change(&mut screen);
        paint(&self.dir, &screen);
    }

    /// How many erases of more than a marker were sent.
    fn erases(&self) -> usize {
        let erases = |keys: &&String| keys.matches(DEL).count() > 1;
        held(&self.calls).iter().filter(erases).count()
    }

    fn person_after(&self, calls: usize, word: &str) {
        *held(&self.word) = Some((calls, word.to_string()));
    }

    /// The box can be read so many times more.
    fn vanish_after(&self, reads: usize) {
        std::fs::write(self.dir.join("reads"), reads.to_string()).expect("limit the reads");
    }

    fn policy(&self, policy: impl FnMut(&str) -> Verdict + Send + 'static) {
        *held(&self.policy) = Box::new(policy);
    }

    fn lag(&self, lag: impl FnMut(&str) -> u64 + Send + 'static) {
        *held(&self.lag) = Box::new(lag);
    }
}

impl Drop for Desk {
    fn drop(&mut self) {
        self.settle();
        std::fs::remove_dir_all(&self.dir).unwrap_or_default();
    }
}

struct DeskHerdr(Arc<Desk>);

impl Deliverer for DeskHerdr {
    fn insert(&self, _pane: &str, text: &str) -> Result<(), DeliveryError> {
        let verdict = (held(&self.0.policy))(text);
        held(&self.0.calls).push(text.to_string());
        match verdict {
            Verdict::Take | Verdict::TimeOutTaken => self.0.press(text),
            Verdict::TakeWith(keys) => self.0.press(&format!("{text}{keys}")),
            Verdict::Refuse | Verdict::Ignore | Verdict::TimeOutLost => {}
        }
        let mut word = held(&self.0.word);
        if let Some((calls, _)) = word.as_mut() {
            *calls -= 1;
        }
        if let Some((_, word)) = word.take_if(|(calls, _)| *calls == 0) {
            held(&self.0.calls).push(format!("{PERSON}{word}"));
            self.0.press(&word);
        }
        match verdict {
            Verdict::Take | Verdict::TakeWith(_) | Verdict::Ignore => Ok(()),
            Verdict::Refuse => Err(DeliveryError::Rejected("pane_send_failed".to_string())),
            Verdict::TimeOutTaken | Verdict::TimeOutLost => Err(DeliveryError::TimedOut {
                binary: "herdr".to_string(),
                bound: crate::delivery::BOUND,
            }),
        }
    }
    fn submit(&self, _pane: &str, text: &str) -> Result<(), DeliveryError> {
        held(&self.0.submitted).push(text.to_string());
        Ok(())
    }
    fn notify(&self, title: &str, body: &str) -> Result<(), DeliveryError> {
        held(&self.0.toasts).push(format!("{title}: {body}"));
        Ok(())
    }
}

/// The daemon's preview and delivery at a desk.
struct Rig {
    runtime: Runtime,
    desk: Arc<Desk>,
    journal: Arc<RecordingJournal>,
}

impl Rig {
    fn new(before: &str, width: usize, height: usize) -> Self {
        Self::with(Screen::new(before, width, height), Timing::patient())
    }

    fn with(screen: Screen, timing: Timing) -> Self {
        let desk = Desk::new(screen);
        let herdr = desk.dir.join("herdr");
        let (shown, reads) = (desk.dir.join("screen"), desk.dir.join("reads"));
        crate::script_fixture::write_executable(
            &herdr,
            &format!(
                "#!/bin/sh\nif [ -f {reads:?} ]; then read -r n < {reads:?}; \
                 [ \"$n\" -gt 0 ] || exit 1; echo $((n - 1)) > {reads:?}; fi\nexec cat {shown:?}\n"
            ),
        );
        let (mut runtime, journal) =
            runtime_reading_back(crate::delivery::tests_support::FakeDeliverer::ok(), true);
        runtime.deliverer = Arc::new(DeskHerdr(Arc::clone(&desk)));
        runtime.herdr_binary = herdr.display().to_string();
        runtime.preview_timing = timing;
        runtime.preview.journal = Arc::new(TestJournal(Arc::clone(&journal)));
        runtime.sentence_case = false;
        runtime.recognition = Ok(Box::new(crate::stt::tests_support::Fake(Ok(
            FINAL.to_string()
        ))));
        Self {
            runtime,
            desk,
            journal,
        }
    }

    /// The key goes down: what `start_preview` does without a recorder.
    fn hold(&self) -> Arc<PreviewSession> {
        let session = new_preview_session(&self.runtime, PANE);
        held(&self.runtime.preview_sessions).insert(PANE.to_string(), Arc::clone(&session));
        session
    }

    /// The key comes up and recognition fails, so the preview stays.
    fn fail(&self) {
        *held(&self.runtime.hold) = crate::ptt::HoldState::Idle;
    }

    /// The hold ends and its text is delivered.
    fn deliver(&self) -> Reply {
        *held(&self.runtime.hold) = crate::ptt::HoldState::Ending(crate::ptt::Hold {
            target: PANE.to_string(),
            cwd: None,
            agent: None,
            tab: None,
            began: 0,
            last_poke: 400,
            pokes: 2,
        });
        let reply = self.take();
        *held(&self.runtime.hold) = crate::ptt::HoldState::Idle;
        reply
    }

    fn take(&self) -> Reply {
        let mut take = take_for_recording("unused");
        take.target = PANE.to_string();
        take.agent = Some("claude".to_string());
        take.path = self.desk.dir.join("take.wav");
        std::fs::write(&take.path, b"sound").expect("write the take");
        let reply = transcribe_take(&self.runtime, &take, "").0;
        if matches!(reply, Reply::Error(_)) {
            assert!(take.path.exists(), "the take is kept");
            assert!(!held(&self.desk.toasts).is_empty(), "a toast says so");
        }
        reply
    }

    /// Like `deliver`, with `FINAL`. A refused text has to be reachable.
    fn finish(&self) -> Reply {
        self.reachable(self.deliver())
    }

    /// A `dictate` take without a preview of its own.
    fn dictate(&self) -> Reply {
        self.reachable(self.take())
    }

    fn reachable(&self, reply: Reply) -> Reply {
        if let Reply::Error(why) = &reply {
            assert!(why.contains(FINAL), "the reply holds the text: {why}");
            let lines = journalled(&self.journal);
            for start in [format!("delivering: {FINAL}"), "delivery failed:".into()] {
                assert!(
                    lines.iter().any(|line| line.starts_with(&start)),
                    "{lines:?}"
                );
            }
        }
        reply
    }

    fn cancel(&self) {
        // Nothing records here, so the recorder's part is left out.
        erase_previews(&self.runtime, &preview_sessions(&self.runtime), None);
    }
}

impl Timing {
    /// Short waits between two looks, and limits a busy machine still keeps.
    fn patient() -> Self {
        Self {
            update_max: Duration::from_secs(5),
            show_max: Duration::from_secs(5),
            marker_max: Duration::from_secs(5),
            check_max: Duration::from_secs(5),
            ..Self::fast()
        }
    }

    /// For an update that finds an edited box, which it waits for in vain.
    fn hasty() -> Self {
        Self {
            update_max: Duration::from_millis(200),
            ..Self::patient()
        }
    }
}

const BEFORE: &str = "KEEP ME ";
const PREVIEW: &str = "so spawn agents and write the tests for the parser";

/// The way a take reaches the preview in the box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Way {
    /// The hold's own final text.
    Final,
    /// `cancel` of the hold's own preview.
    CancelLive,
    /// `cancel` of a preview kept from a failed take.
    CancelKept,
    /// A `dictate` take over a kept preview.
    Dictate,
    /// A new hold over a kept preview, up to its final text.
    Hold,
}

impl Way {
    fn is_live(self) -> bool {
        matches!(self, Self::Final | Self::CancelLive)
    }
}

impl Rig {
    fn go(&self, way: Way) -> Option<Reply> {
        match way {
            Way::Final => return Some(self.finish()),
            Way::CancelLive => {
                erase_previews(&self.runtime, &preview_sessions(&self.runtime), Some(PANE));
            }
            Way::CancelKept => self.cancel(),
            Way::Dictate => return Some(self.dictate()),
            Way::Hold => {
                self.hold().show("please also fix the worklog entry");
                return Some(self.finish());
            }
        }
        None
    }
}

/// The spec's table: what the box holds decides what is erased and whether the
/// final text goes in.
#[test]
fn what_the_box_shows_decides_what_is_erased() {
    use Way::{CancelKept, CancelLive, Dictate, Final, Hold};
    const TYPED: &str = "KEEP ME the final words";
    type Edit = fn(&str) -> String;
    // With what stands in the box: whether a running take's preview goes, and
    // whether a kept one does.
    let rows: [(&str, Edit, bool, bool); 9] = [
        ("whole", |text| text.to_string(), true, true),
        ("a space behind", |text| format!("{text} "), true, true),
        (
            "a line break behind",
            |text| format!("{text}\n"),
            true,
            true,
        ),
        (
            "a space doubled",
            |text| text.replace("the tests", "the  tests"),
            true,
            true,
        ),
        (
            "a space gone",
            |text| text.replace("the tests", "thetests"),
            true,
            true,
        ),
        (
            "last word gone",
            |text| text.replace("parser", ""),
            true,
            false,
        ),
        (
            "typed behind",
            |text| format!("{text} in main.rs"),
            false,
            false,
        ),
        (
            "a word corrected",
            |text| text.replace("tests", "test"),
            false,
            false,
        ),
        (
            "a letter corrected",
            |text| text.replace("parser", "parsér"),
            false,
            false,
        ),
    ];
    let check = |height: usize, name: &str, edit: Edit, way: Way, goes: bool| {
        let rig = Rig::new(BEFORE, 24, height);
        rig.hold().show(PREVIEW);
        if !way.is_live() {
            rig.fail();
        }
        rig.desk.edit(|screen| screen.text = edit(&screen.text));
        let left = rig.desk.text();
        let reply = rig.go(way);
        let expected = match (goes, way) {
            (true, CancelLive | CancelKept) => BEFORE.to_string(),
            (true, _) => TYPED.to_string(),
            (false, Dictate | Hold) => format!("{left}the final words"),
            (false, _) => left,
        };
        let case = format!("{name}, {way:?}, {height} lines high: {reply:?}");
        assert_eq!(rig.desk.text(), expected, "{case}");
        let refused = matches!(reply, Some(Reply::Error(_)));
        assert_eq!(refused, !goes && way == Final, "{case}");
    };
    thread::scope(|scope| {
        for &(name, edit, live, kept) in &rows {
            scope.spawn(move || {
                for way in [Final, CancelLive, CancelKept, Dictate, Hold] {
                    let goes = if way.is_live() { live } else { kept };
                    check(20, name, edit, way, goes);
                    // Too low for all of it: nobody sees that only an end went.
                    check(2, name, edit, way, goes && name != "last word gone");
                }
            });
        }
    });
}

/// The person emptied the box: what they typed since stays, also when it reads
/// like the beginning of a kept preview or holds a short one inside a word.
#[test]
fn an_emptied_box_gets_the_final_text_behind_the_new_words() {
    for (preview, words, ways) in [
        (
            PREVIEW,
            "please check this ",
            &[Way::Final, Way::Dictate, Way::Hold][..],
        ),
        (PREVIEW, "so spawn ", &[Way::Dictate, Way::Hold]),
        ("to", "look into ", &[Way::Final, Way::Dictate]),
        ("edit", "", &[Way::Final]),
    ] {
        for &way in ways {
            let rig = Rig::new(BEFORE, 40, 20);
            rig.hold().show(preview);
            if !way.is_live() {
                rig.fail();
            }
            rig.desk.edit(|screen| screen.text = words.to_string());
            let reply = rig.go(way);
            let case = format!("{preview:?} gave way to {words:?}, {way:?}: {reply:?}");
            assert_eq!(rig.desk.text(), format!("{words}{FINAL}"), "{case}");
        }
    }
}

/// The person dictates into the middle of a sentence.
#[test]
fn a_preview_in_the_middle_of_a_text_leaves_both_sides_alone() {
    let long: String = (0..200).map(|at| format!("word{at} ")).collect();
    for way in [
        Way::Final,
        Way::CancelLive,
        Way::CancelKept,
        Way::Dictate,
        Way::Hold,
    ] {
        for final_text in [FINAL, long.trim()] {
            let mut rig = Rig::new("fix the bug", 40, 60);
            rig.runtime.recognition = Ok(Box::new(crate::stt::tests_support::Fake(Ok(
                final_text.to_string()
            ))));
            rig.desk.press(&LEFT.repeat(3));
            let session = rig.hold();
            session.show("so spawn age");
            session.show(PREVIEW);
            assert_eq!(rig.desk.text(), format!("fix the {PREVIEW}bug"));
            if !way.is_live() {
                rig.fail();
            }
            let reply = match way {
                Way::Final if final_text != FINAL => Some(rig.deliver()),
                _ => rig.go(way),
            };
            let expected = match reply {
                Some(_) => format!("fix the {final_text}bug"),
                None => "fix the bug".to_string(),
            };
            assert_eq!(rig.desk.text(), expected, "{way:?}: {reply:?}");
            if way != Way::Final {
                break;
            }
        }
    }
}

/// A shell has no box: this take's own preview goes by its count, unless the
/// person changed it, and one kept from an earlier take is left alone.
#[test]
fn a_pane_without_a_box_loses_only_this_takes_preview() {
    let bar = "─".repeat(64);
    let shells = [
        "$ ls\nsrc  tests\n".to_string(),
        format!("$ cargo nextest run\n{bar}\n        PASS [ 0.004s] a::b\n{bar}\n     Summary\n"),
        format!("{bar}\n❯\u{a0}so spawn agents\n{bar}\n  ⏸ manual mode on\n\n"),
    ];
    for above in shells {
        for (way, expected) in [
            (Way::Final, "the final words".to_string()),
            (Way::CancelLive, String::new()),
            (Way::CancelKept, PREVIEW.to_string()),
            (Way::Dictate, format!("{PREVIEW}the final words")),
        ] {
            let mut screen = Screen::new("", 60, 20);
            screen.shell = Some(above.clone());
            let rig = Rig::with(screen, Timing::patient());
            let session = rig.hold();
            session.show("so spawn");
            session.show(PREVIEW);
            if !way.is_live() {
                rig.fail();
            }
            rig.go(way);
            assert_eq!(rig.desk.text(), expected, "{way:?} under {above}");
        }
    }
}

/// The person typed behind the preview, and then no box can be read any more:
/// an erase by count would take their words.
#[test]
fn a_changed_preview_is_not_counted_when_the_box_cannot_be_read() {
    for way in [Way::Final, Way::CancelLive] {
        let rig = Rig::with(Screen::new(BEFORE, 60, 20), Timing::hasty());
        let session = rig.hold();
        session.show(PREVIEW);
        rig.desk.press(" in main.rs");
        rig.desk.settle();
        // The next update still sees the box once.
        rig.desk.vanish_after(1);
        session.show(&format!("{PREVIEW} today"));
        let reply = rig.go(way);
        let left = format!("{BEFORE}{PREVIEW} in main.rs");
        assert_eq!(rig.desk.text(), left, "{way:?}: {reply:?}");
    }
}

/// The box does not show a space at its end, so the update that follows takes it
/// for a letter of the preview.
#[test]
fn a_space_typed_while_the_preview_goes_on_leaves_with_it() {
    for typed in [" ", "   ", "\n"] {
        let rig = Rig::new(BEFORE, 60, 20);
        let session = rig.hold();
        session.show("so spawn agent");
        rig.desk.press(typed);
        rig.desk.settle();
        session.show("so spawn agents and");
        session.show(PREVIEW);
        let reply = rig.finish();
        assert_eq!(rig.desk.text(), "KEEP ME the final words", "{reply:?}");
    }
}

/// herdr answers ok to every backspace and the box ignores them: the final text
/// goes nowhere, and `cancel` clears everything once they count again.
#[test]
fn a_box_that_ignores_the_backspaces_gets_no_final_text() {
    let ignoring = |keys: &str| match keys.contains(DEL) {
        true => Verdict::Ignore,
        false => Verdict::Take,
    };
    for (before, height) in [(BEFORE, 20), (BEFORE, 2), (" KEEP  ME", 2)] {
        for submit in [false, true] {
            let mut rig = Rig::new(before, 40, height);
            rig.runtime.delivery_settings.submit = submit;
            rig.runtime.preview_timing.check_max = Duration::from_millis(40);
            rig.hold().show(PREVIEW);
            rig.desk.policy(ignoring);
            let reply = rig.finish();
            assert!(matches!(reply, Reply::Error(_)), "{reply:?}");
            assert_eq!(
                *held(&rig.desk.toasts),
                [
                    "Delivery failed: w1:p1: the live preview could not be erased; press cancel to \
                     clear it. The text is in the plugin log"
                ]
            );
            assert!(held(&rig.desk.submitted).is_empty());
            assert!(!rig.desk.text().contains(FINAL));
            rig.desk.policy(|_| Verdict::Take);
            rig.cancel();
            assert_eq!(rig.desk.text(), before, "submit={submit}");
        }
    }
}

/// The visible end of a phrase said over and over also shows when the person
/// deleted some of it, and an erase by count would reach into their text.
#[test]
fn a_scrolled_preview_that_repeats_itself_is_left_alone() {
    let rig = Rig::new(BEFORE, 40, 3);
    rig.hold().show(&"go on and ".repeat(40));
    rig.desk
        .edit(|screen| screen.text = screen.text.replacen("go on and ", "", 2));
    let left = rig.desk.text();
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Error(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), left);
}

/// The person deletes the preview, and their own text reads like it.
#[test]
fn a_text_ahead_that_reads_like_the_preview_stays() {
    let before = format!("{PREVIEW} ");
    for (deleted, expected) in [(false, true), (true, true)] {
        let rig = Rig::new(&before, 40, 20);
        rig.hold().show(PREVIEW);
        if deleted {
            rig.desk.edit(|screen| screen.text = before.clone());
        }
        let reply = rig.finish();
        assert_eq!(matches!(reply, Reply::Ok(_)), expected, "{reply:?}");
        assert_eq!(rig.desk.text(), format!("{before}{FINAL}"));
    }
}

/// The person types while the box still works off the backspaces, the preview's
/// own first letters included.
#[test]
fn words_typed_during_the_check_stay_and_nothing_hangs() {
    for (way, words) in [
        (Way::Final, "wait "),
        (Way::Final, "so "),
        (Way::CancelKept, "so "),
    ] {
        let rig = Rig::new(BEFORE, 40, 20);
        rig.hold().show(PREVIEW);
        if way == Way::CancelKept {
            rig.fail();
        }
        rig.desk.lag(|keys| match keys.matches(DEL).count() {
            0 | 1 => 0,
            _ => 150,
        });
        thread::scope(|scope| {
            scope.spawn(|| {
                wait_until_ready("the backspaces", || rig.desk.erases() > 0);
                // A person is slower than the next read of the box.
                thread::sleep(Duration::from_millis(50));
                rig.desk.press(words);
            });
            let began = std::time::Instant::now();
            rig.go(way);
            assert!(began.elapsed() < Duration::from_secs(4), "{way:?} hung");
        });
        rig.cancel();
        let end = if way == Way::Final {
            "the final words"
        } else {
            ""
        };
        assert_eq!(rig.desk.text(), format!("{BEFORE}{words}{end}"));
    }
}

/// The person goes back into the preview, changes a space and leaves the cursor
/// there: the marker lands in the middle, and comes off again.
#[test]
fn a_marker_in_the_middle_of_a_changed_preview_comes_off() {
    for way in [Way::Final, Way::CancelLive, Way::CancelKept] {
        for (keys, left) in [
            (
                " ",
                "KEEP ME so spawn agents and write the tests for  the parser",
            ),
            (
                "\u{7f}",
                "KEEP ME so spawn agents and write the tests forthe parser",
            ),
        ] {
            let rig = Rig::new(BEFORE, 40, 20);
            rig.hold().show(PREVIEW);
            if !way.is_live() {
                rig.fail();
            }
            rig.desk.press(&(LEFT.repeat("the parser".len()) + keys));
            rig.desk.settle();
            let reply = rig.go(way);
            assert_eq!(rig.desk.text(), left, "{way:?}: {reply:?}");
            assert_eq!(reply.is_some(), way == Way::Final);
            assert!(!matches!(reply, Some(Reply::Ok(_))), "{reply:?}");
        }
    }
}

/// The person types right behind the marker, before the box showed it alone: a
/// backspace would take their letters.
#[test]
fn words_typed_behind_the_marker_stay() {
    for way in [Way::Final, Way::CancelLive] {
        let rig = Rig::new(BEFORE, 60, 20);
        rig.hold().show(PREVIEW);
        rig.desk.settle();
        rig.desk.policy(|keys| match keys {
            "·" => Verdict::TakeWith("wait "),
            _ => Verdict::Take,
        });
        let reply = rig.go(way);
        let left = format!("{BEFORE}{PREVIEW}·wait ");
        assert_eq!(rig.desk.text(), left, "{way:?}: {reply:?}");
        assert!(!matches!(reply, Some(Reply::Ok(_))), "{reply:?}");
    }
}

/// The key goes down again while `cancel` still works in the pane: neither
/// holds the daemon up, and the new preview waits for its turn.
#[test]
fn a_new_hold_waits_for_the_cancel_at_work_in_its_pane() {
    let rig = Rig::new(BEFORE, 40, 20);
    rig.hold().show(PREVIEW);
    rig.fail();
    rig.desk.lag(|keys| match keys.matches(DEL).count() {
        0 | 1 => 0,
        _ => 80,
    });
    let recorder = silent_recorder();
    thread::scope(|scope| {
        scope.spawn(|| cancel(&recorder, &rig.runtime));
        wait_until_ready("the backspaces", || rig.desk.erases() > 0);
        drop(rig.runtime.hold.try_lock().expect("the hold guard is free"));
        drop(
            rig.runtime
                .preview_sessions
                .try_lock()
                .expect("the sessions are free"),
        );
        rig.hold().show("please also fix the parser");
    });
    assert_eq!(rig.desk.text(), "KEEP ME please also fix the parser");
    rig.finish();
    assert_eq!(rig.desk.text(), "KEEP ME the final words");
}

/// A long final text goes in readable, whole and once, whatever herdr refuses.
#[test]
fn a_long_final_text_is_typed_in_pieces_the_box_shows() {
    let long: String = (0..400).map(|at| format!("word{at} ")).collect();
    let refuse = |from: usize, count: usize| {
        let mut pieces = 0;
        move |keys: &str| {
            pieces += usize::from(keys.contains("word"));
            match keys.contains("word") && (from..from + count).contains(&pieces) {
                true => Verdict::Refuse,
                false => Verdict::Take,
            }
        }
    };
    for (name, from, count) in [
        ("none", 1, 0),
        ("the second, twice", 2, 2),
        ("for good", 3, 99_999),
    ] {
        let mut rig = Rig::new(BEFORE, 60, 8);
        rig.runtime.recognition = Ok(Box::new(crate::stt::tests_support::Fake(Ok(long.clone()))));
        rig.hold().show(PREVIEW);
        rig.desk.policy(refuse(from, count));
        let reply = rig.deliver();
        let text = rig.desk.text();
        let whole = format!("KEEP ME {long}");
        if count < 99 {
            assert_eq!(text, whole, "{name}");
        } else {
            assert_eq!(text, whole[..BEFORE.len() + 512], "{name}");
            let Reply::Error(why) = reply else {
                panic!("a refused text is reported")
            };
            assert!(why.contains(long.trim()));
        }
    }
}

/// A small random number generator, so a seed names a case for good.
pub(super) struct Dice(pub(super) u64);

impl Dice {
    pub(super) fn roll(&mut self, sides: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from((self.0 >> 11) % 1_000_003).expect("a small number") % sides
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.roll(from.len())]
    }

    pub(super) fn words(&mut self, count: usize) -> String {
        const WORDS: [&str; 28] = [
            "so",
            "spawn",
            "agents",
            "and",
            "write",
            "the",
            "tests",
            "for",
            "a",
            "parser",
            "that",
            "we",
            "talked",
            "about",
            "I",
            "think",
            "it",
            "is",
            "ok.",
            "No,",
            "wait?",
            "e\u{301}te\u{301}",
            "кот",
            "👨\u{200d}👩\u{200d}👧",
            "漢漢漢",
            "https://example.com/a/b",
            "नमस्ते",
            "src/a/path/that/is/longer/than/half/a/line.rs",
        ];
        let words: Vec<&str> = (0..count).map(|_| self.pick(&WORDS)).collect();
        words.join(" ")
    }
}

/// What the person did to the box before the preview is erased.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Edit {
    None,
    Space,
    Spaces,
    LineBreak,
    InnerSpaceGone,
    InnerSpaceDoubled,
    LastWords,
    AllOfIt,
    Typed,
    WordChanged,
    Replaced,
    /// Emptied, and words typed that the preview begins with.
    Begun,
    Emptied,
    CursorMoved,
}

/// What herdr does while the preview is erased.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Trouble {
    None,
    Refuses { from: usize, count: usize },
    Ignores,
    TimesOut { at: usize, taken: bool },
}

/// One random take from its first update to the last `cancel`. The error says
/// what the person would have lost or been left with.
fn random_take(seed: u64) -> Result<(), String> {
    use Edit::*;
    let mut dice = Dice(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    for _ in 0..5 {
        dice.roll(2);
    }
    // Before: the text on both sides of the cursor, some of it still arriving.
    let count = dice.pick(&[0, 2, 8, 60]);
    let mut ahead = dice.words(count).replace("e\u{301}", "é");
    if !ahead.is_empty() {
        ahead.push_str(dice.pick(&["", " ", " ", "  ", "\n"]));
    }
    let count = dice.pick(&[0, 0, 1, 12]);
    let behind = dice.pick(&["", " "]).to_string() + &dice.words(count).replace("e\u{301}", "é");
    let behind = if count == 0 { String::new() } else { behind };
    let width = dice.pick(&[50, 60, 100, 5000]);
    // A box that cuts off lines below the cursor is another matter.
    let height = if behind.is_empty() {
        dice.pick(&[4, 8, 30])
    } else {
        60
    };
    let arriving = dice.roll(4) == 0 && ahead.chars().count() > 12;
    let cut = if arriving {
        ahead.char_indices().nth_back(9).map_or(0, |(at, _)| at)
    } else {
        ahead.len()
    };
    let mut screen = Screen::new(&ahead[..cut], width, height);
    screen.behind.clone_from(&behind);
    screen.frameless = dice.roll(4) == 0;

    let edit = dice.pick(&[
        None,
        None,
        Space,
        Spaces,
        LineBreak,
        InnerSpaceGone,
        InnerSpaceDoubled,
        LastWords,
        AllOfIt,
        Typed,
        WordChanged,
        Replaced,
        Begun,
        Emptied,
        CursorMoved,
    ]);
    // An update after the edit goes on only when the preview still stands there.
    let late_update = dice.roll(3) == 0;
    let trouble = match dice.roll(5) {
        0 => Trouble::Refuses {
            from: 1 + dice.roll(5),
            count: 4,
        },
        1 => Trouble::Refuses {
            from: 1 + dice.roll(5),
            count: 99_999,
        },
        2 => Trouble::Ignores,
        3 => Trouble::TimesOut {
            at: 1 + dice.roll(5),
            taken: dice.roll(2) == 0,
        },
        _ => Trouble::None,
    };
    let way = dice.pick(&[
        Way::Final,
        Way::Final,
        Way::CancelLive,
        Way::CancelKept,
        Way::Dictate,
        Way::Hold,
    ]);
    let space_only = matches!(
        edit,
        Space | Spaces | LineBreak | InnerSpaceGone | InnerSpaceDoubled
    );
    let mut rig = Rig::with(
        screen,
        if late_update && !space_only {
            Timing::hasty()
        } else {
            Timing::patient()
        },
    );
    if trouble == Trouble::Ignores {
        // This box never empties, and nobody has to wait for it.
        rig.runtime.preview_timing.check_max = Duration::from_millis(300);
    }
    let lags = [
        dice.roll(3) as u64,
        dice.roll(3) as u64,
        dice.roll(12) as u64,
    ];
    let mut call = 0;
    rig.desk.lag(move |_| {
        call += 1;
        lags[call % 3]
    });

    let count = 1 + dice.pick(&[0, 2, 8, 30]);
    let mut preview = dice.words(count);
    let session = rig.hold();
    if arriving {
        rig.desk.press(&ahead[cut..]);
    }
    session.show(&preview);
    for _ in 0..dice.roll(4) {
        if dice.roll(3) == 0 {
            let all = preview.graphemes(true).count();
            let kept = all - dice.roll(all);
            preview = preview.graphemes(true).take(kept).collect();
        }
        let more = 1 + dice.roll(40);
        preview = format!("{} {}", preview.trim_end(), dice.words(more))
            .trim()
            .to_string();
        rig.desk.settle();
        session.show(&preview);
    }
    // One call of one more update may fail before the person edits anything.
    let tripped = dice.roll(4) == 0;
    if tripped {
        let at = 1 + dice.roll(2);
        let verdict = dice.pick(&[Verdict::Refuse, Verdict::TimeOutTaken, Verdict::TimeOutLost]);
        let mut calls = 0;
        rig.desk.policy(move |_| {
            calls += 1;
            if calls == at {
                verdict
            } else {
                Verdict::Take
            }
        });
        let kept = preview.graphemes(true).count().saturating_sub(5);
        preview = preview.graphemes(true).take(kept).collect::<String>() + " tripped here";
        rig.desk.settle();
        session.show(&preview);
        rig.desk.policy(|_| Verdict::Take);
    }
    // Behind a failed update stands what it left: only whole edits make sense.
    let edit = match edit {
        InnerSpaceGone | InnerSpaceDoubled | LastWords | WordChanged
            if tripped || !preview.contains(' ') =>
        {
            Typed
        }
        edit => edit,
    };
    let case = format!(
        "seed {seed}: {width}x{height}, {edit:?}, late update {late_update}, tripped {tripped}, \
         {trouble:?}, {way:?}, {} ahead, {} behind, {} of preview",
        ahead.graphemes(true).count(),
        behind.graphemes(true).count(),
        preview.graphemes(true).count()
    );
    let composed = |text: &str| text.replace("e\u{301}", "é");
    if !tripped && rig.desk.text() != format!("{ahead}{}{behind}", composed(&preview)) {
        return Err(format!("{case}: the updates left {:?}", rig.desk.text()));
    }
    let begun = match (way.is_live(), preview.rfind(' ')) {
        // A running take's preview may be taken for shortened from half of it on.
        _ if tripped || preview.graphemes(true).count() < 5 => String::new(),
        (true, _) | (_, Option::None) => preview.graphemes(true).take(1).collect(),
        (_, Some(at)) => preview[..at].to_string(),
    };
    rig.desk.edit(|screen| {
        let text = &mut screen.text;
        // Words changed out of sight are not the plugin's to notice, so an edit
        // inside the preview is at its last space, which always shows.
        let inner = text[ahead.len()..].rfind(' ').map(|at| ahead.len() + at);
        match (edit, inner) {
            (None, _) => {}
            (Space, _) => text.push(' '),
            (Spaces, _) => text.push_str("   "),
            (LineBreak, _) => text.push('\n'),
            (AllOfIt, _) => text.clone_from(&ahead),
            (Replaced, _) => *text = "please check this ".to_string(),
            (Begun, _) => *text = composed(&begun),
            (Emptied, _) => text.clear(),
            (CursorMoved, _) => {}
            (InnerSpaceGone, Some(at)) => drop(text.remove(at)),
            (InnerSpaceDoubled, Some(at)) => text.insert(at, ' '),
            (LastWords, Some(at)) => *text = text[..=at].to_string(),
            (WordChanged, Some(at)) => text.insert_str(at, "ly"),
            (_, Option::None) | (Typed, _) => text.push_str(" in main.rs"),
        }
        if matches!(edit, Replaced | Begun | Emptied) {
            screen.behind.clear();
        }
    });
    if edit == CursorMoved {
        rig.desk.press(&LEFT.repeat(1 + dice.roll(9)));
    }
    let mut latest = preview.clone();
    if late_update {
        rig.desk.settle();
        let grown = if dice.roll(2) == 0 { "" } else { "ing" };
        latest = format!("{preview}{grown} {}", dice.words(3));
        session.show(&latest);
    }
    let edited = rig.desk.text();
    let scrolled = height < 60 && !held(&rig.desk.screen).draw().contains("my-session");
    let behind = if matches!(edit, Replaced | Begun | Emptied) {
        String::new()
    } else {
        behind
    };
    // What the box has to look like once the preview is gone, or `None` when it
    // was the person's to change and has to stay.
    let own = match edit {
        None | Space | Spaces | LineBreak | InnerSpaceGone | InnerSpaceDoubled => {
            Some(ahead.clone())
        }
        LastWords | AllOfIt if scrolled => Option::None,
        LastWords if way.is_live() => {
            // Less than this is no beginning of the preview any more.
            let whole = composed(&preview);
            let left = whole.rsplit_once(' ').map_or(0, |(left, _)| bare_len(left));
            let enough = left >= bare_len(&whole).div_ceil(2).min(24);
            let front = edited.strip_suffix(&behind).unwrap_or(&edited);
            Some(if enough {
                ahead.clone()
            } else {
                front.to_string()
            })
        }
        LastWords => Option::None,
        AllOfIt => Some(ahead.clone()),
        Replaced | Begun | Emptied if scrolled => Option::None,
        Replaced => Some("please check this ".to_string()),
        Begun => Some(composed(&begun)),
        Emptied => Some(String::new()),
        Typed | WordChanged | CursorMoved => Option::None,
    };
    if !way.is_live() {
        rig.fail();
    }

    // The erase, with a herdr in trouble and a person who types a word.
    let mut calls = 0;
    rig.desk.policy(move |keys| {
        calls += 1;
        match trouble {
            Trouble::Refuses { from, count } if (from..from + count).contains(&calls) => {
                Verdict::Refuse
            }
            Trouble::Ignores if keys.contains(DEL) => Verdict::Ignore,
            Trouble::TimesOut { at, taken } if at == calls => {
                if taken {
                    Verdict::TimeOutTaken
                } else {
                    Verdict::TimeOutLost
                }
            }
            _ => Verdict::Take,
        }
    });
    let typing = dice.roll(3) == 0 && edit != CursorMoved;
    let first: String = latest.graphemes(true).take(2).collect();
    let word = if dice.roll(2) == 0 {
        "QX1 ".to_string()
    } else {
        composed(&first) + " "
    };
    if typing {
        rig.desk.person_after(1 + dice.roll(6), &word);
    }
    let reply = rig.go(way);
    let after = rig.desk.text();
    let calls = held(&rig.desk.calls).clone();
    *held(&rig.desk.word) = Option::None;
    let end = |text: &str| -> String {
        let from = text.char_indices().rev().nth(70).map_or(0, |(at, _)| at);
        text[from..].to_string()
    };
    let fail = |what: &str, text: &str| {
        let calls: Vec<String> = calls
            .iter()
            .rev()
            .take(9)
            .rev()
            .map(|keys| match keys.matches(DEL).count() {
                0 => end(keys),
                count => format!("DEL {count} {}", end(keys).replace(DEL, "")),
            })
            .collect();
        Err(format!(
            "{case}: {what}: {:?}, after the edit {:?}, own {own:?}, {reply:?}, {calls:?}",
            end(text),
            end(&edited)
        ))
    };
    // A word typed in the moment between a look and its backspaces may lose
    // letters to them. Every other one stays.
    let typed_at = calls.iter().position(|keys| keys.starts_with(PERSON));
    let unlucky = typed_at.is_some_and(|at| calls[at + 1..].iter().any(|keys| keys.contains(DEL)));
    let marked = |text: &str| text.contains(['·', '•', '¤', '§', '¶', '†', '‡']);
    let cleared = matches!(edit, Replaced | Begun | Emptied);
    let around = |text: &str| {
        let front = match &own {
            Some(own) => own.clone(),
            // The cursor went back over at most this much.
            Option::None if edit == CursorMoved => {
                let kept = ahead.graphemes(true).count().saturating_sub(10);
                ahead.graphemes(true).take(kept).collect()
            }
            // What a failed update left can be the preview's.
            Option::None if tripped && !cleared => ahead.clone(),
            Option::None => edited.strip_suffix(&behind).unwrap_or(&edited).to_string(),
        };
        text.starts_with(front.trim_end()) && text.ends_with(behind.trim_start())
    };
    if !around(&after) {
        return fail("ate", &after);
    }
    if typed_at.is_some() && !unlucky && !after.contains(word.trim()) {
        return fail("ate the word", &after);
    }
    if typed_at.is_some() {
        // The rest is about a person who watches.
        return Ok(());
    }
    // A space that a wrap or a line break hides leaves a letter or two.
    let clean = |text: &str, middle: &str| {
        let Some(own) = &own else { return false };
        let middle_of = text
            .strip_prefix(own.as_str())
            .and_then(|rest| rest.strip_suffix(behind.as_str()))
            .and_then(|rest| rest.strip_suffix(middle));
        let latest = composed(&latest);
        middle_of.is_some_and(|left| {
            // Three typed spaces, and one at each line that may end in a cut
            // word: two of the long paths do not fit into a narrow line.
            let hidden = match width {
                5000 if edit != LineBreak => 0,
                5000 => 3,
                _ => 6,
            };
            // Without the preview, whitespace typed for it is the person's own.
            (left.graphemes(true).count() <= hidden
                && latest.trim_start().starts_with(left.trim_end()))
                || (tripped && left.trim().is_empty())
        })
    };
    if let Some(Reply::Ok(_)) = reply {
        if marked(&after) {
            return fail("a marker stayed", &after);
        }
        if own.is_some() && !clean(&after, FINAL) {
            return fail("typed in the wrong place", &after);
        }
        // After a failed or a late update a moved cursor can stand right behind
        // the whole of what the box got.
        let sure = edit != CursorMoved || !(tripped || late_update);
        if own.is_none() && way == Way::Final && sure && bare_len(&preview) >= 60 {
            return fail("typed behind a changed preview", &after);
        }
        return Ok(());
    }
    if trouble == Trouble::None && reply.is_some() {
        // What a failed update left out of sight cannot be told either, and of a
        // letter or two it left, one kept back by a hidden space is the whole.
        if own.is_some() && !(tripped && (scrolled || space_only)) {
            return fail("refused for nothing", &after);
        }
        if own.is_none() && after != edited {
            return fail("touched a changed preview", &after);
        }
    }
    rig.desk.policy(|_| Verdict::Take);
    rig.cancel();
    let cancelled = rig.desk.text();
    if marked(&cancelled) {
        return fail("a marker stayed", &cancelled);
    }
    if !around(&cancelled) {
        return fail("cancel ate", &cancelled);
    }
    // Once its take is over, a shortened preview is the person's text.
    let kept = edit == LastWords && trouble != Trouble::None;
    if own.is_some() && !kept && !cancelled.contains(FINAL) && !clean(&cancelled, "") {
        return fail("cancel left some of the preview", &cancelled);
    }
    Ok(())
}

fn bare_len(text: &str) -> usize {
    text.chars().filter(|c| !c.is_whitespace()).count()
}

/// Random edits, sizes, lags and herdr failures, a cursor anywhere and a person
/// who types at any moment: the person's text is never touched, a final text
/// stands only behind it, a refused one is reachable (`Rig::take`), and a
/// `cancel` leaves no marker.
///
/// A few seconds long, because each take waits for a box that works off its keys
/// on a thread of its own. `FUZZ_CASES` and `FUZZ_FROM` run other takes.
///
/// What the takes leave out, because the box cannot show it: words changed where
/// a scrolled box hides them, a running take's preview typed again from its
/// beginning, and an edited box that herdr cannot read.
#[test]
fn no_random_take_eats_the_persons_text() {
    let number = |name: &str, default: u64| {
        let given = std::env::var(name).ok();
        given.map_or(default, |value| value.parse().expect("a number"))
    };
    let (first, count) = (number("FUZZ_FROM", 1), number("FUZZ_CASES", 100));
    let next = std::sync::atomic::AtomicU64::new(first);
    let failed = Mutex::new(Vec::new());
    thread::scope(|scope| {
        for _ in 0..12 {
            scope.spawn(|| loop {
                let seed = next.fetch_add(1, Ordering::SeqCst);
                if seed >= first + count {
                    return;
                }
                if let Err(why) = random_take(seed) {
                    held(&failed).push(why);
                }
            });
        }
    });
    let failed = held(&failed);
    println!("{count} random takes, {} failed", failed.len());
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}
