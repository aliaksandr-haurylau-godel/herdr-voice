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
        let columns = |text: &str| text.graphemes(true).map(box_wide).sum::<usize>();
        let wide = box_wide;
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

    /// The next so many reads see no box; the one after shows it again.
    fn hide_for(&self, reads: usize) {
        std::fs::write(self.dir.join("hide"), reads.to_string()).expect("hide the box");
    }

    /// The box shows again at once.
    fn show_box(&self) {
        drop(std::fs::remove_file(self.dir.join("hide")));
    }

    /// How many times herdr read the box.
    fn reads(&self) -> usize {
        std::fs::read(self.dir.join("readlog")).map_or(0, |log| log.len())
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
        let (hide, log) = (desk.dir.join("hide"), desk.dir.join("readlog"));
        crate::script_fixture::write_executable(
            &herdr,
            &format!(
                "#!/bin/sh\nprintf x >> {log:?}\nif [ -f {hide:?} ]; then read -r n < {hide:?}; \
                 if [ \"$n\" -gt 0 ]; then echo $((n - 1)) > {hide:?}; exit 1; fi; fi\n\
                 if [ -f {reads:?} ]; then read -r n < {reads:?}; \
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
    /// Short waits between two looks, and limits a busy machine still keeps:
    /// a refused call is retried long enough to outlast any refusal window,
    /// and a box hidden for a few reads returns within the wait.
    fn patient() -> Self {
        Self {
            grace: Duration::from_secs(1),
            update_max: Duration::from_secs(5),
            show_max: Duration::from_secs(5),
            marker_max: Duration::from_secs(5),
            check_max: Duration::from_secs(5),
            box_max: Duration::from_secs(5),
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
/// The preview a new hold types over a kept one in the random takes.
const HOLD_TEXT: &str = "please also fix the worklog entry";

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
    /// A take with no preview text in its pane: a hold with no preview at all.
    NoPreview,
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
                self.hold().show(HOLD_TEXT);
                return Some(self.finish());
            }
            Way::NoPreview => return Some(self.deliver()),
        }
        None
    }
}

/// What the box holds decides what is erased and whether the
/// final text goes in.
#[test]
fn what_the_box_shows_decides_what_is_erased() {
    use Way::{CancelKept, CancelLive, Dictate, Final, Hold};
    const TYPED: &str = "KEEP ME the final words";
    type Edit = fn(&str) -> String;
    // With what stands in the box: whether a running take's preview goes,
    // whether a kept one does, and whether the text left needs a space ahead.
    let rows: [(&str, Edit, bool, bool, bool); 9] = [
        ("whole", |text| text.to_string(), true, true, true),
        (
            "a space behind",
            |text| format!("{text} "),
            true,
            true,
            true,
        ),
        (
            "a line break behind",
            |text| format!("{text}\n"),
            true,
            true,
            true,
        ),
        (
            "a space doubled",
            |text| text.replace("the tests", "the  tests"),
            true,
            true,
            true,
        ),
        (
            "a space gone",
            |text| text.replace("the tests", "thetests"),
            true,
            true,
            true,
        ),
        (
            "last word gone",
            |text| text.replace("parser", ""),
            true,
            false,
            false,
        ),
        (
            "typed behind",
            |text| format!("{text} in main.rs"),
            false,
            false,
            true,
        ),
        (
            "a word corrected",
            |text| text.replace("tests", "test"),
            false,
            false,
            true,
        ),
        (
            "a letter corrected",
            |text| text.replace("parser", "parsér"),
            false,
            false,
            true,
        ),
    ];
    let check = |height: usize, name: &str, edit: Edit, way: Way, goes: bool, space: bool| {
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
            (false, Dictate | Hold) => {
                format!("{left}{}the final words", if space { " " } else { "" })
            }
            (false, _) => left,
        };
        let case = format!("{name}, {way:?}, {height} lines high: {reply:?}");
        assert_eq!(rig.desk.text(), expected, "{case}");
        let refused = matches!(reply, Some(Reply::Error(_)));
        assert_eq!(refused, !goes && way == Final, "{case}");
    };
    thread::scope(|scope| {
        for &(name, edit, live, kept, space) in &rows {
            scope.spawn(move || {
                for way in [Final, CancelLive, CancelKept, Dictate, Hold] {
                    let goes = if way.is_live() { live } else { kept };
                    check(20, name, edit, way, goes, space);
                    // Too low for all of it: nobody sees that only an end went.
                    check(2, name, edit, way, goes && name != "last word gone", space);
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
/// A refusal kept up for good waits out the timing's one-second retry grace.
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
    /// The person removes the space the preview was given ahead of it.
    SpaceGone,
    /// The person types a second space beside it.
    SpaceDoubled,
}

/// What herdr does while the preview is erased.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Trouble {
    None,
    Refuses { from: usize, count: usize },
    Ignores,
    TimesOut { at: usize, taken: bool },
}

/// What the box does around the person's edit and the end of the take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hide {
    None,
    /// Out of sight for the next read only, then back.
    OneRead,
    /// Out of sight while the person types, back during the wait for it.
    Returns,
    /// Out of sight until after the take has ended.
    End,
}

/// The columns a row of the simulated box takes.
fn box_columns(text: &str) -> usize {
    text.graphemes(true).map(box_wide).sum()
}

/// The columns one grapheme takes in the real box: two for `漢`, `中`, `😀`,
/// `✅` or a cluster joined by a zero-width joiner, one for a plain character,
/// and one per consonant of a Devanagari cluster.
fn box_wide(key: &str) -> usize {
    // Every consonant of a Hindi cluster takes a column.
    let consonants = key.matches(|c| ('\u{904}'..='\u{939}').contains(&c));
    let two = key.contains(['漢', '中', '😀', '\u{200d}', '✅']);
    consonants.count().max(1 + usize::from(two))
}

/// The front the simulated box shows when a marker is typed at the cursor
/// behind `front`, with `behind` behind it.
fn looked_front(front: &str, behind: &str, width: usize, height: usize, frameless: bool) -> String {
    let mut screen = Screen::new(front, width, height);
    screen.behind = behind.to_string();
    screen.frameless = frameless;
    screen.type_in("·");
    let rows = screen.rows();
    let hidden = rows.len().saturating_sub(height);
    let shown: Vec<String> = rows[hidden..]
        .iter()
        .map(|row| row.trim_end().to_string())
        .collect();
    let joined = shown.join("\n");
    let at = joined.find('·').expect("the marker shows in the box");
    joined[..at].to_string()
}

/// The space rule, by hand: whether a box showing `front` ahead of the cursor
/// needs one space before a dictation.
fn rule_space(front: &str, width: usize) -> bool {
    let Some(last) = front.chars().next_back() else {
        return false;
    };
    if last == '\n' {
        let above = &front[..front.len() - 1];
        let row = above.rsplit('\n').next().unwrap_or_default();
        let word = !row.is_empty() && !row.chars().any(char::is_whitespace);
        return word && box_columns(row) >= width;
    }
    if last.is_whitespace() {
        return false;
    }
    let opening = "([{“‘«‹„‚「『（［｛【〈《";
    if opening.contains(last) {
        return false;
    }
    if matches!(last, '"' | '\'' | '`') {
        let mut before = &front[..front.len() - last.len_utf8()];
        loop {
            let Some(prev) = before.chars().next_back() else {
                return false;
            };
            if prev.is_whitespace() || opening.contains(prev) {
                return false;
            }
            if matches!(prev, '"' | '\'' | '`') {
                before = &before[..before.len() - prev.len_utf8()];
                continue;
            }
            return true;
        }
    }
    true
}

/// The shape the box shows before an erase types its marker into it.
fn probed_front(screen: &Screen) -> Option<crate::delivery::input_box::InputBox> {
    let mut probe = screen.clone();
    let marker = "·•¤§¶†‡".chars().find(|c| !probe.whole().contains(*c))?;
    probe.type_in(marker.encode_utf8(&mut [0; 4]));
    let shown = crate::delivery::input_box::InputBox::find(&probe.draw())?;
    let (front, _) = shown.split(marker)?;
    Some(front)
}

/// Whether the erase of `preview` from this box drops an inner space at a row
/// break, as the base program does: it then leaves the preview's first letters
/// behind, a defect the change did not introduce.
fn base_drops_inner_space(screen: &Screen, preview: &str) -> bool {
    let Some(front) = probed_front(screen) else {
        return false;
    };
    let around = crate::delivery::input_box::Around::default();
    let preview = crate::delivery::input_box::composed(preview);
    let inner = |text: &str| text.trim().chars().filter(|c| c.is_whitespace()).count();
    [preview.clone(), format!(" {preview}")]
        .into_iter()
        .any(|candidate| {
            front.whole(&around, &candidate, "").is_some_and(|found| {
                crate::delivery::input_box::bare(&found)
                    == crate::delivery::input_box::bare(&candidate)
                    && inner(&found) < inner(&candidate)
            })
        })
}

/// Whether a scrolled box cannot find `preview` because the visible end repeats
/// earlier in it, so the base program leaves the preview alone.
fn base_scrolled_repeats(screen: &Screen, preview: &str) -> bool {
    let Some(front) = probed_front(screen) else {
        return false;
    };
    if !front.scrolled {
        return false;
    }
    let shown = crate::delivery::input_box::bare(front.text.trim_end());
    let wanted = crate::delivery::input_box::bare(preview);
    !shown.ends_with(&wanted)
        && wanted
            .find(&shown)
            .is_some_and(|at| at + shown.len() != wanted.len())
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
    if ahead.is_empty() && dice.roll(2) == 0 {
        ahead = dice
            .pick(&["\"", "'", "`", "(", "[", "{", "“", "‘", "«", "（"])
            .to_string();
    } else if !ahead.is_empty() {
        ahead.push_str(dice.pick(&[
            "",
            " ",
            " ",
            "  ",
            "\n",
            "(",
            "[",
            "{",
            "“",
            "‘",
            "«",
            "‹",
            "„",
            "‚",
            "「",
            "『",
            "（",
            "［",
            "｛",
            "【",
            "〈",
            "《",
            " \"",
            " '",
            " `",
            " (\"",
            "\"NOTE\"",
            "(a)",
            "don'",
            "[Image #1]",
            "/goal",
        ]));
    }
    let count = dice.pick(&[0, 0, 1, 12]);
    let behind = dice.pick(&["", " "]).to_string() + &dice.words(count).replace("e\u{301}", "é");
    let behind = if count == 0 { String::new() } else { behind };
    let way = dice.pick(&[
        Way::Final,
        Way::Final,
        Way::CancelLive,
        Way::CancelKept,
        Way::Dictate,
        Way::Hold,
        Way::NoPreview,
    ]);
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
        SpaceGone,
        SpaceDoubled,
    ]);
    let full_word = dice.roll(if matches!(edit, SpaceGone | SpaceDoubled) {
        1
    } else {
        6
    }) == 0;
    let width = if full_word {
        dice.pick(&[12, 24, 30, 50, 60])
    } else if matches!(edit, SpaceGone | SpaceDoubled) {
        dice.pick(&[24, 30, 50, 60, 5000, 50_000])
    } else {
        dice.pick(&[50, 60, 100, 5000])
    };
    // A front of one single word that fills a line to its last column, or has
    // a line break behind it.
    let ahead = if full_word {
        let word = "a".repeat(width);
        if dice.roll(2) == 0 {
            format!("{word}\n")
        } else {
            word
        }
    } else {
        ahead
    };
    // A box that cuts off lines below the cursor is another matter.
    let height = if behind.is_empty() {
        dice.pick(&[2, 3, 4, 8, 30])
    } else {
        600
    };
    let arriving = dice.roll(4) == 0 && ahead.chars().count() > 12;
    let cut = if arriving {
        ahead.char_indices().nth_back(9).map_or(0, |(at, _)| at)
    } else {
        ahead.len()
    };
    let frameless = dice.roll(4) == 0;
    let mut screen = Screen::new(&ahead[..cut], width, height);
    screen.behind.clone_from(&behind);
    screen.frameless = frameless;
    let begin_space = rule_space(
        &looked_front(&ahead, &behind, width, height, frameless),
        width,
    );
    let edit = match edit {
        SpaceGone | SpaceDoubled if !begin_space => None,
        edit => edit,
    };
    if way == Way::NoPreview {
        let edit = match edit {
            InnerSpaceGone | InnerSpaceDoubled | LastWords | WordChanged | Begun | SpaceGone
            | SpaceDoubled => Typed,
            edit => edit,
        };
        let case = format!(
            "seed {seed}: {width}x{height}, {edit:?}, no preview, {} ahead, {} behind",
            ahead.graphemes(true).count(),
            behind.graphemes(true).count(),
        );
        let rig = Rig::with(screen, Timing::patient());
        if arriving {
            rig.desk.press(&ahead[cut..]);
        }
        rig.desk.edit(|screen| {
            let text = &mut screen.text;
            match edit {
                None | CursorMoved => {}
                Space => text.push(' '),
                Spaces => text.push_str("   "),
                LineBreak => text.push('\n'),
                Typed => text.push_str(" in main.rs"),
                AllOfIt => text.clone_from(&ahead),
                Replaced => *text = "please check this ".to_string(),
                Emptied => text.clear(),
                _ => unreachable!("a front edit"),
            }
            if matches!(edit, Replaced | Emptied) {
                screen.behind.clear();
            }
        });
        if edit == CursorMoved {
            rig.desk.press(&LEFT.repeat(1 + dice.roll(9)));
        }
        rig.desk.settle();
        // A box that cuts off the cursor's own line shows no marker.
        if edit == CursorMoved && probed_front(&held(&rig.desk.screen)).is_none() {
            return Ok(());
        }
        let (front, behind) = {
            let screen = held(&rig.desk.screen);
            (screen.text.clone(), screen.behind.clone())
        };
        let reply = rig.deliver();
        let after = rig.desk.text();
        if !matches!(reply, Reply::Ok(_)) {
            return Err(format!("{case}: rejected: {reply:?}"));
        }
        let space = rule_space(
            &looked_front(&front, &behind, width, height, frameless),
            width,
        );
        let expected = format!("{front}{}{FINAL}{behind}", if space { " " } else { "" });
        if after != expected {
            return Err(format!("{case}: box {after:?}, wanted {expected:?}"));
        }
        if journalled(&rig.journal)
            .iter()
            .any(|line| line.starts_with("typing without a look"))
        {
            return Err(format!(
                "{case}: the look failed: {:?}",
                journalled(&rig.journal)
            ));
        }
        return Ok(());
    }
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
    // Leaves out a box that ignores backspaces: the spec's accepted residuals
    // say an input box that ignores backspaces keeps the marker.
    if trouble == Trouble::Ignores {
        return Ok(());
    }
    let hide = if way.is_live() {
        dice.pick(&[
            Hide::None,
            Hide::None,
            Hide::None,
            Hide::OneRead,
            Hide::Returns,
            Hide::End,
        ])
    } else {
        Hide::None
    };
    let returns_for = 1 + dice.roll(2);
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
    // A busy test machine must not cut a wait short that the box outlasts:
    // the patient timing's box_max is long enough for a box hidden for a few
    // reads to return under load.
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
        let more = match dice.roll(3) {
            0 => 1,
            1 => 1 + dice.roll(3),
            _ => 1 + dice.roll(40),
        };
        preview = format!("{} {}", preview.trim_end(), dice.words(more))
            .trim()
            .to_string();
        rig.desk.settle();
        session.show(&preview);
        // A scrolled box whose preview hears an empty answer keeps its one
        // space: the answer touches neither the box nor herdr.
        rig.desk.settle();
        if dice.roll(4) == 0 && !held(&rig.desk.screen).draw().contains("my-session") {
            let stood = rig.desk.text();
            let calls = held(&rig.desk.calls).len();
            let reads = rig.desk.reads();
            session.show("");
            if rig.desk.text() != stood
                || held(&rig.desk.calls).len() != calls
                || rig.desk.reads() != reads
            {
                return Err(format!(
                    "seed {seed}: an empty answer touched the box or herdr"
                ));
            }
            rig.desk.settle();
            let back = 1 + dice.roll(4);
            preview = dice.words(back);
            session.show(&preview);
        }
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
    rig.desk.settle();
    // A space scrolled out of sight counts as typed, so an edit of it cannot
    // be told once the box scrolls past it.
    let tight = {
        let screen = held(&rig.desk.screen);
        screen.rows().len() >= screen.height
    };
    let edit = match edit {
        InnerSpaceGone | InnerSpaceDoubled | LastWords | WordChanged
            if tripped || !preview.contains(' ') =>
        {
            Typed
        }
        SpaceGone | SpaceDoubled if tripped || late_update || tight => None,
        edit => edit,
    };
    let case = format!(
        "seed {seed}: {width}x{height}, {edit:?}, late update {late_update}, tripped {tripped}, \
         {trouble:?}, {hide:?}, {way:?}, {begin_space} space, {} ahead, {} behind, {} of preview",
        ahead.graphemes(true).count(),
        behind.graphemes(true).count(),
        preview.graphemes(true).count()
    );
    let composed = |text: &str| text.replace("e\u{301}", "é");
    let shown = if begin_space {
        format!(" {}", composed(&preview))
    } else {
        composed(&preview)
    };
    if !tripped && rig.desk.text() != format!("{ahead}{shown}{behind}") {
        return Err(format!("{case}: the updates left {:?}", rig.desk.text()));
    }
    let begun = match (way.is_live(), preview.rfind(' ')) {
        // A running take's preview may be taken for shortened from half of it on.
        _ if tripped || preview.graphemes(true).count() < 5 => String::new(),
        (true, _) | (_, Option::None) => preview.graphemes(true).take(1).collect(),
        (_, Some(at)) => preview[..at].to_string(),
    };
    match hide {
        Hide::None => {}
        Hide::OneRead => rig.desk.hide_for(1),
        Hide::Returns => rig.desk.hide_for(1 + returns_for),
        Hide::End => rig.desk.hide_for(1_000_000),
    }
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
            (SpaceGone, _) => {
                if text.as_bytes().get(ahead.len()) == Some(&b' ') {
                    text.remove(ahead.len());
                }
            }
            (SpaceDoubled, _) => {
                if text.as_bytes().get(ahead.len()) == Some(&b' ') {
                    text.insert(ahead.len(), ' ');
                }
            }
            (_, Option::None) | (Typed, _) => text.push_str(" in main.rs"),
        }
        if matches!(edit, Replaced | Begun | Emptied) {
            screen.behind.clear();
        }
    });
    if edit == CursorMoved {
        rig.desk.press(&LEFT.repeat(1 + dice.roll(9)));
    }
    // A word changed out of sight is not the plugin's to notice.
    let shown = crate::delivery::input_box::bare(&held(&rig.desk.screen).draw());
    let changed = preview.rfind(' ').map_or("", |at| &preview[at + 1..]);
    let changed = format!("ly{}", crate::delivery::input_box::bare(changed));
    if edit == WordChanged && !shown.contains(&changed) {
        return Ok(());
    }
    let mut latest = preview.clone();
    let before_late = rig.desk.text();
    let late_calls = held(&rig.desk.calls).len();
    if late_update {
        rig.desk.settle();
        let grown = if dice.roll(2) == 0 { "" } else { "ing" };
        latest = format!("{preview}{grown} {}", dice.words(3));
        session.show(&latest);
    }
    if late_update
        && hide != Hide::None
        && (rig.desk.text() != before_late || held(&rig.desk.calls).len() != late_calls)
    {
        return Err(format!(
            "seed {seed}: {hide:?}: an update changed the hidden box: {:?}",
            rig.desk.text()
        ));
    }
    let edited = rig.desk.text();
    // A box that cuts off the cursor's own line shows no marker.
    if edit == CursorMoved && probed_front(&held(&rig.desk.screen)).is_none() {
        return Ok(());
    }
    let (cursor_text, cursor_behind) = {
        let screen = held(&rig.desk.screen);
        (screen.text.clone(), screen.behind.clone())
    };
    let scrolled = height < 60 && !held(&rig.desk.screen).draw().contains("my-session");
    let behind = if matches!(edit, Replaced | Begun | Emptied) {
        String::new()
    } else {
        behind
    };
    // What the box has to look like once the preview is gone, or `None` when it
    // was the person's to change and has to stay.
    let own = match edit {
        LastWords | AllOfIt if scrolled => Option::None,
        None | Space | Spaces | LineBreak | InnerSpaceGone | InnerSpaceDoubled | SpaceGone
        | SpaceDoubled | AllOfIt => Some(ahead.clone()),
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
        Replaced | Begun | Emptied if scrolled => Option::None,
        Replaced => Some("please check this ".to_string()),
        Begun => Some(composed(&begun)),
        Emptied => Some(String::new()),
        Typed | WordChanged | CursorMoved => Option::None,
    };
    let final_space = match &own {
        Some(own) => {
            let front = if edit == SpaceDoubled {
                format!("{own} ")
            } else {
                own.clone()
            };
            rule_space(
                &looked_front(&front, &cursor_behind, width, height, frameless),
                width,
            )
        }
        Option::None => rule_space(
            &looked_front(&cursor_text, &cursor_behind, width, height, frameless),
            width,
        ),
    };
    // An inner space that hides at a row break, or a scrolled box whose visible
    // end repeats, can leave some of the preview. The person's text and the
    // markers are checked all the same.
    let base_defect = {
        let screen = held(&rig.desk.screen).clone();
        let old =
            base_drops_inner_space(&screen, &latest) || base_scrolled_repeats(&screen, &latest);
        let new = way == Way::Hold && {
            let mut probe = screen;
            probe.type_in(HOLD_TEXT);
            base_drops_inner_space(&probe, HOLD_TEXT) || base_scrolled_repeats(&probe, HOLD_TEXT)
        };
        old || new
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
    let calls_before_go = held(&rig.desk.calls).len();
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
    let hidden_at_end = hide == Hide::End;
    if hidden_at_end {
        if rig.desk.text() != edited {
            return fail("a hidden box changed", &rig.desk.text());
        }
        if held(&rig.desk.calls).len() != calls_before_go {
            return fail("sent while hidden", &rig.desk.text());
        }
        if way == Way::Final && !matches!(reply, Some(Reply::Error(_))) {
            return fail("not reported", &rig.desk.text());
        }
    }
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
        if base_defect {
            return true;
        }
        let middle_of = text
            .strip_prefix(own.as_str())
            .and_then(|rest| rest.strip_suffix(behind.as_str()))
            .and_then(|rest| rest.strip_suffix(middle));
        let latest = composed(&latest);
        middle_of.is_some_and(|left| {
            // Three typed spaces, and one at each line that may end in a cut
            // word: two of the long paths do not fit into a narrow line. The
            // wide box has none, but one space the person doubled is theirs.
            let mut hidden = match (width, edit) {
                (5000, LineBreak) => 3,
                (50_000 | 5000, _) => 0,
                _ => 6,
            };
            if edit == SpaceDoubled {
                hidden = hidden.max(1);
            }
            // Without the preview, whitespace typed for it is the person's own.
            // Hidden spaces ahead of the preview can leave them and the
            // preview's first letters behind.
            let trimmed = left.trim_end();
            let kept = trimmed.trim_start();
            (left.graphemes(true).count() <= hidden && latest.trim_start().starts_with(kept))
                || (tripped && left.trim().is_empty())
        })
    };
    if let Some(Reply::Ok(_)) = reply {
        if marked(&after) {
            return fail("a marker stayed", &after);
        }
        let middle = format!("{}{FINAL}", if final_space { " " } else { "" });
        if own.is_some() && !clean(&after, &middle) {
            return fail("typed in the wrong place", &after);
        }
        if own.is_none() && edit != CursorMoved && !tripped && !late_update && !base_defect {
            let expected = format!(
                "{cursor_text}{}{FINAL}{cursor_behind}",
                if final_space { " " } else { "" }
            );
            if after != expected {
                return fail("typed without the space the front asks for", &after);
            }
        }
        // After a failed or a late update a moved cursor can stand right behind
        // the whole of what the box got.
        let sure = edit != CursorMoved || !(tripped || late_update);
        if own.is_none() && way == Way::Final && sure && bare_len(&preview) >= 60 {
            return fail("typed behind a changed preview", &after);
        }
        return Ok(());
    }
    if trouble == Trouble::None && reply.is_some() && !hidden_at_end {
        // What a failed update left out of sight cannot be told either, and of a
        // letter or two it left, one kept back by a hidden space is the whole.
        if own.is_some() && !(tripped && (scrolled || space_only)) && !base_defect {
            return fail("refused for nothing", &after);
        }
        if own.is_none() && after != edited {
            return fail("touched a changed preview", &after);
        }
    }
    rig.desk.policy(|_| Verdict::Take);
    rig.desk.show_box();
    rig.cancel();
    let cancelled = rig.desk.text();
    if marked(&cancelled) {
        return fail("a marker stayed", &cancelled);
    }
    if !around(&cancelled) {
        return fail("cancel ate", &cancelled);
    }
    // Once its take is over, a shortened preview is the person's text.
    let kept = edit == LastWords && (trouble != Trouble::None || hidden_at_end);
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
                // A panic in one take is named by its seed and does not hide
                // the other takes' failures.
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| random_take(seed))) {
                    Ok(Ok(())) => {}
                    Ok(Err(why)) => held(&failed).push(why),
                    Err(payload) => {
                        let why = payload
                            .downcast_ref::<&str>()
                            .map(|text| (*text).to_string())
                            .or_else(|| payload.downcast_ref::<String>().cloned())
                            .unwrap_or_else(|| "panicked".to_string());
                        held(&failed).push(format!("seed {seed}: {why}"));
                    }
                }
            });
        }
    });
    let failed = held(&failed);
    println!("{count} random takes, {} failed", failed.len());
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// The text a take recognises.
fn say(rig: &mut Rig, text: &str) {
    rig.runtime.recognition = Ok(Box::new(crate::stt::tests_support::Fake(Ok(
        text.to_string()
    ))));
}

/// The journal lines that say the look ahead failed.
fn look_lines(rig: &Rig) -> Vec<String> {
    journalled(&rig.journal)
        .into_iter()
        .filter(|line| line.starts_with("typing without a look at the input box ahead:"))
        .collect()
}

/// Run one take behind `before`, with a preview (`Some`) or without one, and
/// return the box once its final text is in.
fn box_after_take(before: &str, preview: bool, text: &str) -> String {
    let mut rig = Rig::new(before, 60, 20);
    say(&mut rig, text);
    if preview {
        let session = rig.hold();
        session.show(text);
        let reply = rig.finish();
        assert!(matches!(reply, Reply::Ok(_)), "{before:?}: {reply:?}");
    } else {
        let reply = rig.dictate();
        assert!(matches!(reply, Reply::Ok(_)), "{before:?}: {reply:?}");
    }
    rig.desk.text()
}

/// A hold's preview gets one space ahead, and the final text over it keeps
/// exactly that one.
#[test]
fn a_hold_preview_gets_one_space_and_its_final_text_keeps_it() {
    let mut rig = Rig::new("NOTE", 60, 20);
    let session = rig.hold();
    session.show("fix");
    assert_eq!(rig.desk.text(), "NOTE fix");
    session.show("fix it");
    assert_eq!(rig.desk.text(), "NOTE fix it");
    say(&mut rig, "fix it");
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTE fix it");
}

/// A take without a preview gets one space ahead too.
#[test]
fn a_take_without_a_preview_gets_one_space() {
    let mut rig = Rig::new("NOTE", 60, 20);
    say(&mut rig, "fix it");
    let reply = rig.dictate();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTE fix it");
}

/// An empty box, a front ending in whitespace and one ending in a line break
/// get no space, and two takes in a row keep exactly one space between them.
#[test]
fn an_empty_or_whitespace_front_gets_no_space_and_two_takes_stay_apart() {
    for (before, expected) in [
        ("", "fix it"),
        ("NOTE ", "NOTE fix it"),
        ("NOTE\n", "NOTE\nfix it"),
    ] {
        for preview in [false, true] {
            assert_eq!(
                box_after_take(before, preview, "fix it"),
                expected,
                "{before:?}, preview={preview}"
            );
        }
    }
    for preview in [false, true] {
        let mut rig = Rig::new("", 60, 20);
        say(&mut rig, "one");
        if preview {
            let session = rig.hold();
            session.show("one");
            rig.finish();
        } else {
            rig.dictate();
        }
        assert_eq!(rig.desk.text(), "one", "preview={preview}");
        say(&mut rig, "two");
        if preview {
            let session = rig.hold();
            session.show("two");
            rig.finish();
        } else {
            rig.dictate();
        }
        assert_eq!(rig.desk.text(), "one two", "preview={preview}");
    }
}

/// The rule's table of opening brackets and quotes, and the straight ones in
/// every position that counts as opening or closing.
#[test]
fn the_rule_table_decides_who_gets_the_space() {
    let check = |before: &str, expected: &str| {
        for preview in [false, true] {
            assert_eq!(
                box_after_take(before, preview, "fix it"),
                expected,
                "{before:?}, preview={preview}"
            );
        }
    };
    let opening = [
        '(', '[', '{', '“', '‘', '«', '‹', '„', '‚', '「', '『', '（', '［', '｛', '【', '〈', '《',
    ];
    for ch in opening {
        check(&format!("NOTE {ch}"), &format!("NOTE {ch}fix it"));
    }
    for ch in ['"', '\'', '`'] {
        check(&ch.to_string(), &format!("{ch}fix it"));
        check(&format!("say {ch}"), &format!("say {ch}fix it"));
        check(&format!("({ch}"), &format!("({ch}fix it"));
        check(&format!("{ch}{ch}"), &format!("{ch}{ch}fix it"));
    }
    for before in [
        "NOTE (", "say \"", "say '", "say `", "\"", "(\"", "\"\"", "“",
    ] {
        check(before, &format!("{before}fix it"));
    }
    for before in ["\"NOTE\"", "(a)", "don'", "[Image #1]", "/goal"] {
        check(before, &format!("{before} fix it"));
    }
}

/// `cancel` takes the preview's space with the preview, live or kept.
#[test]
fn cancel_leaves_the_front_without_a_space() {
    let rig = Rig::new("NOTE", 60, 20);
    let session = rig.hold();
    session.show("fix it");
    assert_eq!(rig.desk.text(), "NOTE fix it");
    erase_previews(&rig.runtime, &preview_sessions(&rig.runtime), Some(PANE));
    assert_eq!(rig.desk.text(), "NOTE");

    let rig = Rig::new("NOTE", 60, 20);
    let session = rig.hold();
    session.show("fix it");
    rig.fail();
    rig.cancel();
    assert_eq!(rig.desk.text(), "NOTE");
}

/// A preview that grows, shrinks, changes its first word and survives an
/// empty answer keeps exactly one space ahead of it.
#[test]
fn a_preview_keeps_one_space_as_it_changes() {
    let mut rig = Rig::new("NOTE", 60, 20);
    let session = rig.hold();
    for shown in ["fix", "fix it", "fix", "six it", "six", "", "more text"] {
        session.show(shown);
        let expected = if shown.is_empty() {
            "NOTE six".to_string()
        } else {
            format!("NOTE {shown}")
        };
        assert_eq!(rig.desk.text(), expected, "{shown:?}");
    }
    say(&mut rig, "more text");
    rig.finish();
    assert_eq!(rig.desk.text(), "NOTE more text");
}

/// The person takes the preview's space out, replaces it with a full stop, or
/// doubles it; the erase counts what the box shows.
#[test]
fn the_person_takes_the_preview_space_out_or_doubles_it() {
    fn space_gone(screen: &mut Screen) {
        screen.text.remove("NOTE".len());
    }
    fn space_dot(screen: &mut Screen) {
        screen
            .text
            .replace_range("NOTE".len().."NOTE".len() + 1, ".");
    }
    fn space_doubled(screen: &mut Screen) {
        screen.text.insert("NOTE".len(), ' ');
    }
    for (name, edit, cancel_ok, final_text) in [
        (
            "gone",
            space_gone as fn(&mut Screen),
            "NOTE".to_string(),
            "NOTE fix it",
        ),
        ("dot", space_dot, "NOTE.".to_string(), "NOTE. fix it"),
        ("doubled", space_doubled, "NOTE".to_string(), "NOTE fix it"),
    ] {
        // The live take's final text.
        let mut rig = Rig::new("NOTE", 60, 20);
        let session = rig.hold();
        session.show("fix it");
        rig.desk.edit(edit);
        say(&mut rig, "fix it");
        let reply = rig.finish();
        assert!(matches!(reply, Reply::Ok(_)), "{name} final: {reply:?}");
        assert_eq!(rig.desk.text(), final_text, "{name} final");
        // `cancel` of the live preview.
        let rig = Rig::new("NOTE", 60, 20);
        let session = rig.hold();
        session.show("fix it");
        rig.desk.edit(edit);
        erase_previews(&rig.runtime, &preview_sessions(&rig.runtime), Some(PANE));
        let left = rig.desk.text();
        if name == "doubled" {
            assert!(
                left == cancel_ok || left == format!("{cancel_ok} "),
                "{name}: {left:?}"
            );
        } else {
            assert_eq!(left, cancel_ok, "{name} live cancel");
        }
        // `cancel` of a kept preview.
        let rig = Rig::new("NOTE", 60, 20);
        let session = rig.hold();
        session.show("fix it");
        rig.fail();
        rig.desk.edit(edit);
        rig.cancel();
        let left = rig.desk.text();
        if name == "doubled" {
            assert!(
                left == cancel_ok || left == format!("{cancel_ok} "),
                "{name}: {left:?}"
            );
        } else {
            assert_eq!(left, cancel_ok, "{name} kept cancel");
        }
    }
}

/// The front the person makes during the take decides, not the one the preview
/// began behind.
#[test]
fn the_front_the_person_makes_decides_the_space() {
    for (before, shown, edited, expected) in [
        ("NOTE ", "please", "NOTE ok", "NOTE ok fix it"),
        ("NOTE", "please", "NOTE (", "NOTE (fix it"),
    ] {
        let mut rig = Rig::new(before, 60, 20);
        let session = rig.hold();
        session.show(shown);
        rig.fail();
        rig.desk.edit(|screen| screen.text = edited.to_string());
        say(&mut rig, "fix it");
        let reply = rig.dictate();
        assert!(matches!(reply, Reply::Ok(_)), "{edited:?}: {reply:?}");
        assert_eq!(rig.desk.text(), expected, "{edited:?}");
    }
}

/// The space ahead of a final text comes from the erase's last look, the one
/// behind the backspaces: a word the person typed where the preview stood
/// decides it, and a disturbed look leaves the front unknown.
#[test]
fn the_final_space_follows_the_erases_last_look() {
    for (before, typed, expected) in [
        ("NOTE ", "ok", "NOTE ok fix it"),
        ("NOTE", "(", "NOTE(fix it"),
    ] {
        let mut rig = Rig::new(before, 60, 20);
        let session = rig.hold();
        session.show("fix it");
        assert_eq!(rig.desk.text(), "NOTE fix it", "{before:?} before");
        let put = move |keys: &str| match keys.matches(DEL).count() > 1 {
            true => Verdict::TakeWith(typed),
            false => Verdict::Take,
        };
        rig.desk.policy(put);
        say(&mut rig, "fix it");
        let reply = rig.finish();
        assert!(matches!(reply, Reply::Ok(_)), "{before:?}: {reply:?}");
        assert_eq!(rig.desk.text(), expected, "{before:?} typed {typed:?}");
    }
    // The person types behind the second marker: that look is disturbed, so
    // nothing is known of the front and the text goes in without a space.
    let mut rig = Rig::new("NOTE", 60, 20);
    let session = rig.hold();
    session.show("fix it");
    rig.desk.settle();
    let mut markers = 0;
    rig.desk.policy(move |keys| match keys {
        "·" => {
            markers += 1;
            if markers == 2 {
                Verdict::TakeWith("ok")
            } else {
                Verdict::Take
            }
        }
        _ => Verdict::Take,
    });
    say(&mut rig, "fix it");
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTE·okfix it");
}

/// A kept preview under a new hold or a `dictate` takes gets one space ahead,
/// whether the front ended in a letter or in a space.
#[test]
fn a_kept_preview_under_a_new_take_keeps_one_space() {
    for (front, expected) in [("NOTE", "NOTE fix it"), ("NOTE ", "NOTE fix it")] {
        let mut rig = Rig::new(front, 60, 20);
        let first = rig.hold();
        first.show("old");
        rig.fail();
        let second = rig.hold();
        second.show("mid");
        assert_eq!(rig.desk.text(), "NOTE mid", "{front:?} during hold");
        say(&mut rig, "fix it");
        let reply = rig.finish();
        assert!(matches!(reply, Reply::Ok(_)), "{front:?} hold: {reply:?}");
        assert_eq!(rig.desk.text(), expected, "{front:?} hold");

        let mut rig = Rig::new(front, 60, 20);
        let first = rig.hold();
        first.show("old");
        rig.fail();
        say(&mut rig, "fix it");
        let reply = rig.dictate();
        assert!(
            matches!(reply, Reply::Ok(_)),
            "{front:?} dictate: {reply:?}"
        );
        assert_eq!(rig.desk.text(), expected, "{front:?} dictate");
    }
    // The person changed the kept preview before the new hold: the look the
    // erase made decides the space, whether they replaced the preview, kept
    // the front alone, or emptied the box.
    for (edited, during, end) in [
        ("NOTE ok", "NOTE ok mid", "NOTE ok fix it"),
        ("NOTE", "NOTE mid", "NOTE fix it"),
        ("", "mid", "fix it"),
    ] {
        let mut rig = Rig::new("NOTE", 60, 20);
        let first = rig.hold();
        first.show("old");
        rig.fail();
        rig.desk.edit(|screen| screen.text = edited.to_string());
        let second = rig.hold();
        second.show("mid");
        assert_eq!(rig.desk.text(), during, "{edited:?} during hold");
        say(&mut rig, "fix it");
        let reply = rig.finish();
        assert!(matches!(reply, Reply::Ok(_)), "{edited:?}: {reply:?}");
        assert_eq!(rig.desk.text(), end, "{edited:?} hold");
    }
    // A pane without a box: the new take's preview goes behind the kept one
    // as it stands there, with no space and no marker.
    let mut screen = Screen::new("", 60, 20);
    screen.shell = Some("$ ls\nsrc  tests\n".to_string());
    let rig = Rig::with(screen, Timing::patient());
    rig.hold().show("old");
    rig.fail();
    let second = rig.hold();
    second.show("mid");
    assert_eq!(rig.desk.text(), "oldmid", "no box during hold");
    // The first update after the erase is empty: the next one looks again and
    // decides the space from the front.
    let rig = Rig::new("NOTE", 60, 20);
    let first = rig.hold();
    first.show("old");
    rig.fail();
    let second = rig.hold();
    second.show("");
    assert_eq!(rig.desk.text(), "NOTE", "empty first update");
    second.show("mid");
    assert_eq!(rig.desk.text(), "NOTE mid", "after an empty first update");
}

/// Fronts that fill a line, wrap, cut a word or scroll keep the space ahead
/// and come back from `cancel`.
#[test]
fn a_full_wrapped_or_scrolled_front_gets_a_space_and_cancel_restores_it() {
    let single = "a".repeat(24);
    let longer = "b".repeat(60);
    let scrolled: String = (0..12)
        .map(|at| format!("w{at}"))
        .collect::<Vec<_>>()
        .join(" ");
    // Behind a line filled by one single word the box cannot tell a hidden
    // space from one the person took out, so the erase counts none there:
    // `cancel` may leave that one space, and the final text's own space then
    // stands beside it.
    let cases: [(&str, usize, usize, bool); 5] = [
        ("one two three four", 18, 20, false),
        (&single, 24, 20, true),
        (&longer, 24, 20, false),
        ("alpha beta gamma delta epsilon", 24, 20, false),
        (&scrolled, 24, 3, false),
    ];
    for (index, (front, width, height, one_space)) in cases.iter().enumerate() {
        let rig = Rig::new(front, *width, *height);
        let session = rig.hold();
        session.show("fix it");
        assert_eq!(
            rig.desk.text(),
            format!("{front} fix it"),
            "case {index} during"
        );
        erase_previews(&rig.runtime, &preview_sessions(&rig.runtime), Some(PANE));
        let cancel = if *one_space {
            format!("{front} ")
        } else {
            front.to_string()
        };
        assert_eq!(rig.desk.text(), cancel, "case {index} cancel");

        let mut rig = Rig::new(front, *width, *height);
        let session = rig.hold();
        session.show("fix it");
        say(&mut rig, "fix it");
        let reply = rig.finish();
        assert!(matches!(reply, Reply::Ok(_)), "case {index}: {reply:?}");
        let end = if *one_space {
            format!("{front}  fix it")
        } else {
            format!("{front} fix it")
        };
        assert_eq!(rig.desk.text(), end, "case {index} final");
    }
}

/// A line that one single word fills to its last column hides the space ahead
/// of a preview the same way with and without that space: taking it out
/// leaves the word and its line break whole on `cancel` and on the final text.
#[test]
fn a_space_taken_out_behind_a_full_word_leaves_the_word_whole() {
    let single = "a".repeat(24);
    let longer = "b".repeat(48);
    let sixty = "q".repeat(60);
    let enter = format!("{}\n", "a".repeat(24));
    let cases = [
        (single.as_str(), 24),
        (longer.as_str(), 24),
        (sixty.as_str(), 60),
        (enter.as_str(), 24),
    ];
    for (front, width) in cases {
        let mut rig = Rig::new(front, width, 20);
        let session = rig.hold();
        session.show("fix it");
        assert_eq!(
            rig.desk.text(),
            format!("{front} fix it"),
            "{width}×{}: during",
            front.chars().count()
        );
        rig.desk.edit(|screen| {
            assert_eq!(
                screen.text.as_bytes().get(front.len()),
                Some(&b' '),
                "{width}: the space ahead of the preview"
            );
            screen.text.remove(front.len());
        });
        assert_eq!(rig.desk.text(), format!("{front}fix it"), "{width}: edited");
        say(&mut rig, "fix it");
        let reply = rig.finish();
        assert!(matches!(reply, Reply::Ok(_)), "{width}: {reply:?}");
        assert_eq!(rig.desk.text(), format!("{front} fix it"), "{width}: final");

        let rig = Rig::new(front, width, 20);
        let session = rig.hold();
        session.show("fix it");
        rig.desk.edit(|screen| {
            screen.text.remove(front.len());
        });
        erase_previews(&rig.runtime, &preview_sessions(&rig.runtime), Some(PANE));
        assert_eq!(rig.desk.text(), front, "{width}: cancel");
    }
    // A wrap that moved a whole word down still counts its hidden space:
    // without the space the two words would stand together as one.
    let rig = Rig::new("one two three four", 20, 20);
    let session = rig.hold();
    session.show("fix it");
    assert_eq!(rig.desk.text(), "one two three four fix it");
    erase_previews(&rig.runtime, &preview_sessions(&rig.runtime), Some(PANE));
    assert_eq!(rig.desk.text(), "one two three four");
}

/// A space that scrolled out of sight counts as typed: growing updates,
/// `cancel`, an emptied preview that comes back and a final text all leave
/// exactly one space.
#[test]
fn a_space_scrolled_out_of_sight_counts_as_typed() {
    let front = "alpha beta gamma delta";
    let words: Vec<String> = (0..90)
        .map(|at| {
            let first = char::from(b'a' + (at / 26) as u8);
            let second = char::from(b'a' + (at % 26) as u8);
            format!("{first}{second}")
        })
        .collect();
    let grow = |count: usize| words[..count].join(" ");
    for height in [2, 3, 8] {
        // Row by row past the box: one row holds eight of these words.
        let rows = height + 2;
        let counts: Vec<usize> = (1..=rows).flat_map(|row| [8 * row - 1, 8 * row]).collect();
        let rig = Rig::new(front, 24, height);
        let session = rig.hold();
        for &count in &counts {
            let preview = grow(count);
            rig.desk.settle();
            session.show(&preview);
            assert_eq!(
                rig.desk.text(),
                format!("{front} {preview}"),
                "height {height}, {count} words"
            );
        }
        erase_previews(&rig.runtime, &preview_sessions(&rig.runtime), Some(PANE));
        assert_eq!(rig.desk.text(), front, "height {height} cancel");

        // An empty answer leaves the grown preview, and the next words keep
        // its one space.
        let rig = Rig::new(front, 24, height);
        let session = rig.hold();
        for &count in &counts {
            let preview = grow(count);
            rig.desk.settle();
            session.show(&preview);
        }
        rig.desk.settle();
        session.show("");
        assert_eq!(
            rig.desk.text(),
            format!("{front} {}", grow(*counts.last().unwrap())),
            "height {height} emptied"
        );
        rig.desk.settle();
        session.show("more text");
        assert_eq!(
            rig.desk.text(),
            format!("{front} more text"),
            "height {height} back"
        );

        // The final text over the grown preview.
        let mut rig = Rig::new(front, 24, height);
        let session = rig.hold();
        for &count in &counts {
            let preview = grow(count);
            rig.desk.settle();
            session.show(&preview);
        }
        rig.desk.settle();
        say(&mut rig, "fix it");
        let reply = rig.finish();
        assert!(matches!(reply, Reply::Ok(_)), "height {height}: {reply:?}");
        assert_eq!(
            rig.desk.text(),
            format!("{front} fix it"),
            "height {height} final"
        );
    }
    // A box two rows high whose visible rows begin at the preview's first word.
    let preview = "fixitnow andmoretext here";
    let rig = Rig::new(front, 24, 2);
    let session = rig.hold();
    session.show(preview);
    assert_eq!(rig.desk.text(), format!("{front} {preview}"));
    erase_previews(&rig.runtime, &preview_sessions(&rig.runtime), Some(PANE));
    assert_eq!(rig.desk.text(), front, "scrolled cancel");

    let mut rig = Rig::new(front, 24, 2);
    let session = rig.hold();
    session.show(preview);
    rig.desk.settle();
    say(&mut rig, "fix it");
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), format!("{front} fix it"), "scrolled final");
}

/// The columns the box uses decide whether a row is full: wide characters and
/// emoji take two, a combining mark none, and `…`, `—` and curly quotes one.
#[test]
fn the_box_columns_decide_whether_a_row_is_full() {
    let dashes = "alpha—beta—gamma—delta—epsilon—zeta—eta—theta—iota—kappa";
    assert_eq!(box_columns(dashes), 56, "56 of 60 columns");
    let cases = [
        (format!("{dashes}\n"), 60, false),
        (format!("{}\n", "…".repeat(85)), 170, false),
        (format!("{}\n", "—".repeat(85)), 170, false),
        (format!("{}\n", "’".repeat(85)), 170, false),
        (format!("{}\n", "…".repeat(170)), 170, true),
        (format!("{}\n", "e\u{301}".repeat(170)), 170, true),
        (format!("{}\n", "e\u{301}".repeat(169)), 170, false),
        (format!("{}\n", "é".repeat(170)), 170, true),
        (format!("{}\n", "é".repeat(169)), 170, false),
        (format!("{}\n", "中".repeat(85)), 170, true),
        (format!("{}\n", "中".repeat(84)), 170, false),
        (format!("{}\n", "😀".repeat(85)), 170, true),
        (format!("{}\n", "😀".repeat(84)), 170, false),
        (
            format!("{}\n", "👨\u{200d}👩\u{200d}👧".repeat(85)),
            170,
            true,
        ),
        (
            format!("{}\n", "👨\u{200d}👩\u{200d}👧".repeat(84)),
            170,
            false,
        ),
        (format!("{}\n", "a".repeat(170)), 170, true),
        (format!("{}\n", "a".repeat(169)), 170, false),
    ];
    for (index, (front, width, space)) in cases.into_iter().enumerate() {
        let mut rig = Rig::new(&front, width, 20);
        say(&mut rig, "fix it");
        let reply = rig.dictate();
        assert!(matches!(reply, Reply::Ok(_)), "case {index}: {reply:?}");
        let expected = format!("{front}{}fix it", if space { " " } else { "" });
        assert_eq!(
            rig.desk.text(),
            expected,
            "case {index}: width {width}, {space} space"
        );
    }
}

/// A final text in the middle of the box leans on the text ahead, and a long
/// one stays readable with text behind the cursor.
#[test]
fn a_final_text_in_the_middle_stays_whole_with_text_behind() {
    let mut rig = Rig::new("NOTE more", 60, 20);
    rig.desk.press(&LEFT.repeat(5));
    rig.desk.settle();
    say(&mut rig, "fix it");
    let reply = rig.dictate();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTE fix it more");

    let long: String = (0..150).map(|at| format!("word{at} ")).collect();
    let long = long.trim();
    let mut rig = Rig::new("NOTE more", 60, 20);
    rig.desk.press(&LEFT.repeat(5));
    rig.desk.settle();
    say(&mut rig, long);
    let reply = rig.dictate();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), format!("NOTE {long} more"));

    let mut rig = Rig::new("NOTE", 60, 20);
    say(&mut rig, long);
    let reply = rig.dictate();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), format!("NOTE {long}"));
    let calls = held(&rig.desk.calls).clone();
    let first = calls
        .iter()
        .find(|keys| keys.contains("word0"))
        .expect("a text call");
    assert!(first.starts_with("\u{7f} "), "{first:?}");
}

/// A pane without a box and a submitted text get no look, no marker, no space
/// and no journal line.
#[test]
fn a_pane_without_a_box_and_a_submitted_text_get_no_look() {
    let mut screen = Screen::new("", 60, 20);
    screen.shell = Some("$ ls\nsrc  tests\n".to_string());
    let mut rig = Rig::with(screen, Timing::patient());
    say(&mut rig, "fix it");
    let reply = rig.dictate();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "fix it");
    assert_eq!(*held(&rig.desk.calls), vec!["fix it".to_string()]);
    assert_eq!(look_lines(&rig), Vec::<String>::new());

    let mut rig = Rig::new("NOTE", 60, 20);
    rig.runtime.delivery_settings.submit = true;
    say(&mut rig, "fix it");
    let reply = rig.dictate();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(*held(&rig.desk.submitted), vec!["fix it".to_string()]);
    assert_eq!(rig.desk.text(), "NOTE");
    assert_eq!(*held(&rig.desk.calls), Vec::<String>::new());
    assert_eq!(look_lines(&rig), Vec::<String>::new());
}

/// Whitespace the recognizer put at the beginning of a final text is left out
/// when the look decides the space ahead; its end stays as it came. A pane
/// without a box and a submitted text get the text byte for byte.
#[test]
fn leading_whitespace_is_left_out_where_the_look_decides_the_space() {
    for preview in [false, true] {
        let mut rig = Rig::new("NOTE", 60, 20);
        say(&mut rig, " fix it\n");
        let reply = if preview {
            let session = rig.hold();
            session.show("fix it");
            rig.finish()
        } else {
            rig.dictate()
        };
        assert!(matches!(reply, Reply::Ok(_)), "{preview}: {reply:?}");
        assert_eq!(rig.desk.text(), "NOTE fix it\n", "preview={preview}");
    }
    for (before, text) in [("", " fix it\n"), ("NOTE ", " fix it\n")] {
        let mut rig = Rig::new(before, 60, 20);
        say(&mut rig, text);
        let reply = rig.dictate();
        assert!(matches!(reply, Reply::Ok(_)), "{before:?}: {reply:?}");
        assert_eq!(rig.desk.text(), format!("{before}fix it\n"), "{before:?}");
    }

    let mut screen = Screen::new("", 60, 20);
    screen.shell = Some("$ ls\nsrc  tests\n".to_string());
    let mut rig = Rig::with(screen, Timing::patient());
    say(&mut rig, " fix it\n");
    let reply = rig.dictate();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), " fix it\n");
    assert_eq!(*held(&rig.desk.calls), vec![" fix it\n".to_string()]);

    let mut rig = Rig::new("NOTE", 60, 20);
    rig.runtime.delivery_settings.submit = true;
    say(&mut rig, " fix it\n");
    let reply = rig.dictate();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(*held(&rig.desk.submitted), vec![" fix it\n".to_string()]);
    assert_eq!(rig.desk.text(), "NOTE");
}

/// A failed look: the text goes in as it is, the reply is ok, and one journal
/// line says why there was no look. A refused marker waits out the timing's
/// one-second retry grace.
#[test]
fn a_failed_look_types_the_text_as_it_is_with_one_journal_line() {
    // The marker is refused: the text goes in without a look.
    let mut rig = Rig::new("NOTE", 60, 20);
    rig.desk.policy(|keys| match keys {
        "·" => Verdict::Refuse,
        _ => Verdict::Take,
    });
    say(&mut rig, "fix it");
    let reply = rig.dictate();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTEfix it");
    assert_eq!(look_lines(&rig).len(), 1, "{:?}", journalled(&rig.journal));

    // The marker call times out and herdr took it: the look goes on as if
    // taken, and the marker comes off with the text.
    let mut rig = Rig::new("NOTE", 60, 20);
    rig.desk.policy(|keys| match keys {
        "·" => Verdict::TimeOutTaken,
        _ => Verdict::Take,
    });
    say(&mut rig, "fix it");
    let reply = rig.dictate();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTE fix it");
    assert!(
        look_lines(&rig).is_empty(),
        "{:?}",
        journalled(&rig.journal)
    );

    // The marker call times out and herdr lost it: the wait ends, the text
    // goes in as it is.
    let mut rig = Rig::new("NOTE", 60, 20);
    rig.runtime.preview_timing.show_max = Duration::from_millis(150);
    rig.desk.policy(|keys| match keys {
        "·" => Verdict::TimeOutLost,
        _ => Verdict::Take,
    });
    say(&mut rig, "fix it");
    let reply = rig.dictate();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTEfix it");
    assert_eq!(look_lines(&rig).len(), 1, "{:?}", journalled(&rig.journal));

    // The marker never shows within the wait.
    let mut rig = Rig::new("NOTE", 60, 20);
    rig.runtime.preview_timing.show_max = Duration::from_millis(150);
    rig.desk.policy(|keys| match keys {
        "·" => Verdict::Ignore,
        _ => Verdict::Take,
    });
    say(&mut rig, "fix it");
    let reply = rig.dictate();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTEfix it");
    assert_eq!(look_lines(&rig).len(), 1, "{:?}", journalled(&rig.journal));

    // The person typed behind the marker before it showed alone: it stays
    // and the text goes behind what they typed.
    let mut rig = Rig::new("NOTE", 60, 20);
    rig.desk.policy(|keys| match keys {
        "·" => Verdict::TakeWith("wait "),
        _ => Verdict::Take,
    });
    say(&mut rig, "fix it");
    let reply = rig.dictate();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTE·wait fix it");
    assert_eq!(look_lines(&rig).len(), 1, "{:?}", journalled(&rig.journal));

    // The pane shows no box any more while the marker is awaited.
    let mut rig = Rig::new("NOTE", 60, 20);
    rig.desk.vanish_after(1);
    say(&mut rig, "fix it");
    let reply = rig.dictate();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTE·fix it");
    assert_eq!(look_lines(&rig).len(), 1, "{:?}", journalled(&rig.journal));
}

/// The call that types the text fails: the delivery fails as it does today,
/// the text reachable.
#[test]
fn a_failed_text_call_after_the_look_fails_the_delivery() {
    let rig = Rig::new("NOTE", 60, 20);
    rig.desk.policy(|keys| match keys.contains(FINAL) {
        true => Verdict::Refuse,
        false => Verdict::Take,
    });
    let reply = rig.dictate();
    assert!(matches!(reply, Reply::Error(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTE·");
    let lines = journalled(&rig.journal);
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("delivery failed:")),
        "{lines:?}"
    );
    assert!(look_lines(&rig).is_empty(), "{lines:?}");
}

/// A refused call with a preview's first characters leaves the marker in the
/// box: the next update still puts the space ahead of the preview.
#[test]
fn a_refused_first_preview_call_still_gets_its_space() {
    let mut rig = Rig::new("NOTE", 60, 20);
    let session = rig.hold();
    let mut once = true;
    rig.desk.policy(move |keys| {
        if once && keys.contains("fix") {
            once = false;
            Verdict::Refuse
        } else {
            Verdict::Take
        }
    });
    session.show("fix");
    assert_eq!(rig.desk.text(), "NOTE·");
    session.show("fix it");
    assert_eq!(rig.desk.text(), "NOTE fix it");
    say(&mut rig, "fix it");
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTE fix it");
}

/// Where the box cannot tell a hidden space from one the person took out, an
/// erase counts none: the front stays whole.
#[test]
fn a_space_taken_out_where_the_box_cuts_a_word_keeps_the_front_whole() {
    fn drop_space(screen: &mut Screen, at: usize) {
        assert_eq!(screen.text.as_bytes().get(at), Some(&b' '));
        screen.text.remove(at);
    }
    let cases = vec![
        (
            "fix src/daemon/tests/simulated_box.rs".to_string(),
            37,
            "please also",
        ),
        ("漢".repeat(12), 25, "漢字 it"),
        ("漢".repeat(12), 24, "漢字 it"),
        (
            "one two three four".to_string(),
            18,
            "https://example.com/a/b it",
        ),
        ("one two three four".to_string(), 18, "fix it"),
    ];
    for (front, width, preview) in cases {
        let case = format!("{width}: {front:?} {preview:?}");

        let rig = Rig::new(&front, width, 20);
        let session = rig.hold();
        session.show(preview);
        rig.desk.edit(|screen| drop_space(screen, front.len()));
        erase_previews(&rig.runtime, &preview_sessions(&rig.runtime), Some(PANE));
        assert_eq!(rig.desk.text(), front, "{case}: live cancel");

        let rig = Rig::new(&front, width, 20);
        let session = rig.hold();
        session.show(preview);
        rig.fail();
        rig.desk.edit(|screen| drop_space(screen, front.len()));
        rig.cancel();
        assert_eq!(rig.desk.text(), front, "{case}: kept cancel");

        let rig = Rig::new(&front, width, 20);
        let session = rig.hold();
        session.show(preview);
        rig.desk.edit(|screen| drop_space(screen, front.len()));
        let reply = rig.finish();
        assert!(matches!(reply, Reply::Ok(_)), "{case}: {reply:?}");
        assert_eq!(
            rig.desk.text(),
            format!("{front} the final words"),
            "{case}: final"
        );
    }
}

/// A wrap that hides the space looks at the text behind the cursor too.
#[test]
fn a_wrapped_space_before_text_behind_is_taken_out() {
    for width in [25, 26] {
        let front = "(alpha beta gamma del";
        let end = "(alpha beta gamma del)";

        let mut screen = Screen::new(front, width, 20);
        screen.behind = ")".to_string();
        let rig = Rig::with(screen, Timing::patient());
        let session = rig.hold();
        session.show("fix");
        erase_previews(&rig.runtime, &preview_sessions(&rig.runtime), Some(PANE));
        assert_eq!(rig.desk.text(), end, "{width}: live cancel");

        let mut screen = Screen::new(front, width, 20);
        screen.behind = ")".to_string();
        let rig = Rig::with(screen, Timing::patient());
        let session = rig.hold();
        session.show("fix");
        rig.fail();
        rig.cancel();
        assert_eq!(rig.desk.text(), end, "{width}: kept cancel");

        let mut screen = Screen::new(front, width, 20);
        screen.behind = ")".to_string();
        let mut rig = Rig::with(screen, Timing::patient());
        let session = rig.hold();
        session.show("fix");
        say(&mut rig, FINAL);
        let reply = rig.finish();
        assert!(matches!(reply, Reply::Ok(_)), "{width}: {reply:?}");
        assert_eq!(
            rig.desk.text(),
            "(alpha beta gamma del the final words)",
            "{width}: final"
        );
    }
}

/// A marker that was typed stays tracked while the engine answers empty, so
/// the next look, the final text or `cancel` takes it off.
#[test]
fn a_marker_stays_tracked_after_a_failed_look_and_an_empty_update() {
    for end in ["final", "cancel"] {
        for then in ["", "fix it"] {
            let mut rig = Rig::new("NOTE", 60, 20);
            let session = rig.hold();
            rig.desk.vanish_after(1);
            session.show("you");
            std::fs::remove_file(rig.desk.dir.join("reads")).unwrap();
            session.show("");
            assert_eq!(rig.desk.text(), "NOTE·", "{end} then {then:?}");
            if !then.is_empty() {
                session.show(then);
                assert_eq!(rig.desk.text(), "NOTE fix it", "{end} then {then:?}");
            }
            if end == "final" {
                say(&mut rig, FINAL);
                let reply = rig.finish();
                assert!(matches!(reply, Reply::Ok(_)), "{then:?}: {reply:?}");
                assert_eq!(rig.desk.text(), "NOTE the final words", "{then:?}");
            } else {
                erase_previews(&rig.runtime, &preview_sessions(&rig.runtime), Some(PANE));
                assert_eq!(rig.desk.text(), "NOTE", "{then:?}");
            }
        }
    }
}

/// A preview that began in a pane nobody could read is unseen: it gets no
/// space ahead, and an erase by count counts every grapheme it typed.
#[test]
fn an_unseen_preview_is_erased_by_the_count_of_what_was_typed() {
    let rig = Rig::new("NOTE", 60, 20);
    rig.desk.vanish_after(0);
    let session = rig.hold();
    session.show("fix it");
    assert_eq!(rig.desk.text(), "NOTEfix it");
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTEthe final words");

    let rig = Rig::new("NOTE", 60, 20);
    rig.desk.vanish_after(0);
    let session = rig.hold();
    session.show("fix it");
    erase_previews(&rig.runtime, &preview_sessions(&rig.runtime), Some(PANE));
    assert_eq!(rig.desk.text(), "NOTE");
}

/// The first call of a new hold over a kept preview is refused: the next
/// update still puts the space ahead.
#[test]
fn a_refused_first_call_over_a_kept_preview_still_gets_its_space() {
    let rig = Rig::new("NOTE", 60, 20);
    rig.hold().show("old words");
    rig.fail();
    let session = rig.hold();
    let mut once = true;
    rig.desk.policy(move |keys| {
        if keys.contains("fix") && std::mem::take(&mut once) {
            Verdict::Refuse
        } else {
            Verdict::Take
        }
    });
    session.show("fix");
    assert_eq!(rig.desk.text(), "NOTE");
    session.show("fix it");
    assert_eq!(rig.desk.text(), "NOTE fix it");
}

/// A seen preview in a hidden box is left alone by updates, and the box comes
/// back to the words the server last sent.
#[test]
fn a_hidden_box_keeps_a_seen_preview_and_the_next_update_compares_again() {
    for (keys, during) in [
        ("ok", "NOTE fix itok"),
        ("\u{7f}", "NOTE fix i"),
        ("", "NOTE fix it"),
    ] {
        for empty in [false, true] {
            let mut rig = Rig::new("NOTE", 60, 20);
            let session = rig.hold();
            session.show("fix it");
            assert_eq!(rig.desk.text(), "NOTE fix it");
            rig.desk.vanish_after(0);
            rig.desk.edit(|screen| screen.type_in(keys));
            let calls = held(&rig.desk.calls).len();
            if empty {
                session.show("");
            }
            session.show("more");
            let case = format!("{keys:?} empty={empty}");
            assert_eq!(rig.desk.text(), during, "{case}");
            assert_eq!(
                held(&rig.desk.calls).len(),
                calls,
                "{case}: sent while hidden"
            );
            if keys.is_empty() {
                std::fs::remove_file(rig.desk.dir.join("reads")).unwrap();
                session.show("more words");
                assert_eq!(rig.desk.text(), "NOTE more words", "{case}: box back");
                say(&mut rig, FINAL);
                let reply = rig.finish();
                assert!(matches!(reply, Reply::Ok(_)), "{case}: {reply:?}");
                assert_eq!(rig.desk.text(), "NOTE the final words", "{case}");
            }
        }
    }
}

/// A preview in a hidden box that the person changed is not erased, and the
/// final text is not typed.
#[test]
fn a_changed_preview_behind_a_returning_box_is_not_erased() {
    for answer in [false, true] {
        let mut rig = Rig::with(Screen::new("NOTE", 60, 20), Timing::hasty());
        let session = rig.hold();
        session.show("fix it");
        rig.desk.vanish_after(0);
        rig.desk.edit(|screen| screen.type_in(" ok"));
        std::fs::remove_file(rig.desk.dir.join("reads")).unwrap();
        if answer {
            session.show("more words");
        }
        assert_eq!(session.has_text(), !answer, "answer={answer}: stopped");
        say(&mut rig, FINAL);
        let reply = rig.finish();
        let Reply::Error(why) = reply else {
            panic!("answer={answer}: {reply:?}")
        };
        assert!(
            why.contains("the input box changed during dictation"),
            "{why}"
        );
        assert!(why.contains(FINAL), "{why}");
        assert_eq!(rig.desk.text(), "NOTE fix it ok", "answer={answer}");
    }
}

/// The final text over a seen preview in a hidden box waits for a box and
/// fails without one, naming where the text is.
#[test]
fn the_final_text_of_a_seen_preview_waits_for_a_box_and_fails_without_one() {
    for submit in [false, true] {
        let mut rig = Rig::new("NOTE", 60, 20);
        rig.runtime.delivery_settings.submit = submit;
        rig.runtime.preview_timing.box_max = Duration::from_millis(120);
        rig.runtime.preview_timing.look_poll = Duration::from_millis(5);
        let session = rig.hold();
        session.show("fix it");
        assert_eq!(rig.desk.text(), "NOTE fix it");
        rig.desk.vanish_after(0);
        let calls = held(&rig.desk.calls).len();
        let lines = journalled(&rig.journal).len();
        say(&mut rig, FINAL);
        let began = std::time::Instant::now();
        let reply = rig.finish();
        let waited = began.elapsed();
        assert!(
            waited >= Duration::from_millis(120),
            "submit={submit}: {waited:?}"
        );
        assert_eq!(held(&rig.desk.calls).len(), calls, "submit={submit}: sent");
        assert!(held(&rig.desk.submitted).is_empty(), "submit={submit}");
        let Reply::Error(why) = reply else {
            panic!("submit={submit}: {reply:?}")
        };
        assert!(why.contains(crate::delivery::NOT_ERASED), "{why}");
        assert!(why.contains(FINAL), "{why}");
        assert_eq!(rig.desk.text(), "NOTE fix it", "submit={submit}");
        assert_eq!(
            *held(&rig.desk.toasts),
            [
                "Delivery failed: w1:p1: the live preview could not be erased; press cancel to \
              clear it. The text is in the plugin log"
            ],
            "submit={submit}"
        );
        let added: Vec<String> = journalled(&rig.journal)[lines..].to_vec();
        assert!(
            added
                .iter()
                .any(|line| line.starts_with("preview not erased: pane=w1:p1;")),
            "{added:?}"
        );
        assert!(
            added
                .iter()
                .any(|line| line.starts_with("delivery failed: pane=w1:p1")),
            "{added:?}"
        );
        std::fs::remove_file(rig.desk.dir.join("reads")).unwrap();
        rig.cancel();
        assert_eq!(rig.desk.text(), "NOTE", "submit={submit}: cancel");
    }
}

/// A box back during the wait gets the final text as if it never hid, and the
/// read that showed it is the erase's first read.
#[test]
fn a_box_back_during_the_wait_gets_the_final_text_as_usual() {
    // Four fifths of a two-second wait: the test must take that long.
    let mut rig = Rig::new("NOTE", 60, 20);
    rig.runtime.preview_timing.box_max = Duration::from_secs(2);
    rig.runtime.preview_timing.look_poll = Duration::from_millis(5);
    let session = rig.hold();
    session.show("fix it");
    rig.desk.vanish_after(0);
    let dir = rig.desk.dir.clone();
    say(&mut rig, FINAL);
    thread::scope(|scope| {
        scope.spawn(move || {
            thread::sleep(Duration::from_millis(1600));
            std::fs::remove_file(dir.join("reads")).unwrap();
        });
        let reply = rig.finish();
        assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    });
    assert_eq!(rig.desk.text(), "NOTE the final words");

    // One read of the wait shows the box and the next read fails: the read
    // that showed it is the erase's first read, so no letter typed is lost.
    let mut rig = Rig::new("NOTE", 60, 20);
    rig.runtime.preview_timing.box_max = Duration::from_millis(200);
    rig.runtime.preview_timing.look_poll = Duration::from_millis(5);
    let session = rig.hold();
    session.show("fix it");
    rig.desk.vanish_after(0);
    rig.desk.edit(|screen| screen.type_in(" ok"));
    rig.desk.vanish_after(1);
    say(&mut rig, FINAL);
    let reply = rig.finish();
    let Reply::Error(why) = reply else {
        panic!("{reply:?}")
    };
    assert!(why.contains(crate::delivery::NOT_ERASED), "{why}");
    assert_eq!(rig.desk.erases(), 0);
    assert_eq!(rig.desk.text(), "NOTE fix it ok·");
}

/// `cancel` of a seen preview in a hidden box waits, sends nothing and keeps
/// the preview tracked; a `cancel` once the box is back clears it.
#[test]
fn a_cancel_in_a_hidden_box_leaves_a_seen_preview_tracked() {
    for keys in ["", " ok"] {
        let mut rig = Rig::new("NOTE", 60, 20);
        rig.runtime.preview_timing.box_max = Duration::from_millis(120);
        rig.runtime.preview_timing.look_poll = Duration::from_millis(5);
        let session = rig.hold();
        session.show("fix it");
        rig.desk.vanish_after(0);
        rig.desk.edit(|screen| screen.type_in(keys));
        let calls = held(&rig.desk.calls).len();
        let began = std::time::Instant::now();
        erase_previews(&rig.runtime, &preview_sessions(&rig.runtime), Some(PANE));
        assert!(began.elapsed() >= Duration::from_millis(120), "{keys:?}");
        assert_eq!(held(&rig.desk.calls).len(), calls, "{keys:?}: sent");
        let during = format!("NOTE fix it{keys}");
        assert_eq!(rig.desk.text(), during, "{keys:?}");
        let lines = journalled(&rig.journal);
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("preview not erased: pane=w1:p1;")),
            "{lines:?}"
        );
        assert!(preview_has_text(&rig.runtime, Some(PANE)), "{keys:?}");
        std::fs::remove_file(rig.desk.dir.join("reads")).unwrap();
        rig.cancel();
        let expected = if keys.is_empty() {
            "NOTE".to_string()
        } else {
            "NOTE fix it ok".to_string()
        };
        assert_eq!(rig.desk.text(), expected, "{keys:?}: second cancel");
        assert!(!preview_has_text(&rig.runtime, Some(PANE)), "{keys:?}");
    }
}

/// A pane without a box gets every update as one call, and no call for an
/// empty answer.
#[test]
fn a_pane_without_a_box_gets_one_call_per_update_and_none_for_an_empty_answer() {
    let mut screen = Screen::new("", 60, 20);
    screen.shell = Some("$ ls\nsrc  tests\n".to_string());
    let rig = Rig::with(screen, Timing::patient());
    let session = rig.hold();
    session.show("fix it");
    session.show("fix it now");
    session.show("");
    session.show("more");
    assert_eq!(
        *held(&rig.desk.calls),
        vec![
            "fix it".to_string(),
            " now".to_string(),
            format!("{}more", DEL.to_string().repeat(10)),
        ]
    );
    assert_eq!(rig.desk.text(), "more");
    assert_eq!(look_lines(&rig), Vec::<String>::new());
    assert_eq!(journalled(&rig.journal), Vec::<String>::new());
}

/// A preview that began unseen in a pane without a box follows rules 1 to 3
/// once a look finds it whole in a box.
#[test]
fn a_preview_begun_unseen_follows_the_rules_once_a_box_shows_it() {
    let mut rig = Rig::new("", 60, 20);
    rig.runtime.preview_timing.box_max = Duration::from_millis(100);
    rig.runtime.preview_timing.look_poll = Duration::from_millis(5);
    rig.desk.vanish_after(0);
    let session = rig.hold();
    session.show("fix it");
    assert_eq!(rig.desk.text(), "fix it");
    std::fs::remove_file(rig.desk.dir.join("reads")).unwrap();
    session.show("more words");
    assert_eq!(rig.desk.text(), "more words");
    rig.desk.vanish_after(0);
    let calls = held(&rig.desk.calls).len();
    session.show("again");
    assert_eq!(rig.desk.text(), "more words");
    assert_eq!(held(&rig.desk.calls).len(), calls);
    let began = std::time::Instant::now();
    erase_previews(&rig.runtime, &preview_sessions(&rig.runtime), Some(PANE));
    assert!(began.elapsed() >= Duration::from_millis(100));
    assert_eq!(rig.desk.text(), "more words");
    assert!(preview_has_text(&rig.runtime, Some(PANE)));
    std::fs::remove_file(rig.desk.dir.join("reads")).unwrap();
    rig.cancel();
    assert_eq!(rig.desk.text(), "");
}

/// A preview that has stopped keeps today's outcome in a hidden box and does
/// not wait for one.
#[test]
fn a_stopped_preview_keeps_todays_outcome_in_a_hidden_box_without_a_wait() {
    for way in [Way::Final, Way::CancelLive] {
        let mut rig = Rig::with(Screen::new("NOTE", 60, 20), Timing::hasty());
        rig.runtime.preview_timing.box_max = Duration::from_secs(3);
        let session = rig.hold();
        session.show("fix it");
        rig.desk.edit(|screen| screen.type_in(" ok"));
        session.show("more words");
        assert!(!session.has_text(), "{way:?}: stopped");
        rig.desk.vanish_after(0);
        let calls = held(&rig.desk.calls).len();
        say(&mut rig, FINAL);
        let began = std::time::Instant::now();
        let reply = rig.go(way);
        assert!(began.elapsed() < Duration::from_secs(2), "{way:?}: waited");
        assert_eq!(held(&rig.desk.calls).len(), calls, "{way:?}: sent");
        assert_eq!(rig.desk.text(), "NOTE fix it ok", "{way:?}");
        if way == Way::Final {
            match reply {
                Some(Reply::Error(why)) => {
                    assert!(
                        why.contains("the input box changed during dictation"),
                        "{why}"
                    );
                }
                other => panic!("{way:?}: {other:?}"),
            }
        } else {
            assert!(reply.is_none(), "{way:?}: {reply:?}");
            let lines = journalled(&rig.journal);
            assert!(
                lines
                    .iter()
                    .any(|line| line == &preview_left_in_place_line(PANE)),
                "{lines:?}"
            );
        }
    }
}

/// An empty answer sends nothing, reads nothing, stops nothing, and the first
/// update of a hold still replaces a kept preview.
#[test]
fn an_empty_answer_sends_and_reads_nothing_and_stops_nothing() {
    let rig = Rig::new("NOTE", 60, 20);
    let session = rig.hold();
    session.show("fix it");
    assert_eq!(rig.desk.text(), "NOTE fix it");
    let calls = held(&rig.desk.calls).len();
    let reads = rig.desk.reads();
    let lines = journalled(&rig.journal).len();
    session.show("");
    assert_eq!(rig.desk.text(), "NOTE fix it");
    assert_eq!(held(&rig.desk.calls).len(), calls);
    assert_eq!(rig.desk.reads(), reads);
    assert_eq!(journalled(&rig.journal).len(), lines);
    session.show("fix it now");
    assert_eq!(rig.desk.text(), "NOTE fix it now");

    // While the box shows something else, an empty answer does not stop it.
    rig.desk
        .edit(|screen| screen.text = "NOTE other".to_string());
    let calls = held(&rig.desk.calls).len();
    let reads = rig.desk.reads();
    session.show("");
    assert_eq!(rig.desk.text(), "NOTE other");
    assert_eq!(held(&rig.desk.calls).len(), calls);
    assert_eq!(rig.desk.reads(), reads);
    rig.desk
        .edit(|screen| screen.text = "NOTE fix it now".to_string());
    session.show("more");
    assert_eq!(rig.desk.text(), "NOTE more");

    // An empty first answer types nothing.
    let rig = Rig::new("NOTE", 60, 20);
    let session = rig.hold();
    session.show("");
    assert_eq!(rig.desk.text(), "NOTE");
    assert!(held(&rig.desk.calls).is_empty());
    assert_eq!(rig.desk.reads(), 0);
    session.show("fix it");
    assert_eq!(rig.desk.text(), "NOTE fix it");

    // A kept preview is still replaced when the first answer is empty.
    let rig = Rig::new("NOTE", 60, 20);
    rig.hold().show("old");
    rig.fail();
    let session = rig.hold();
    session.show("");
    assert_eq!(rig.desk.text(), "NOTE");
    session.show("new");
    assert_eq!(rig.desk.text(), "NOTE new");
}

/// An update that replaces words is one `pane send-text` call, with 256
/// backspaces in each call before the last.
#[test]
fn an_update_that_replaces_words_is_one_call() {
    let rig = Rig::new("NOTE", 60, 20);
    let session = rig.hold();
    session.show("fix it");
    let calls = held(&rig.desk.calls).len();
    session.show("more");
    let added: Vec<String> = held(&rig.desk.calls)[calls..].to_vec();
    assert_eq!(added, [format!("{}more", DEL.to_string().repeat(6))]);
    assert_eq!(rig.desk.text(), "NOTE more");

    let mut screen = Screen::new("", 60, 20);
    screen.shell = Some("$ ls\nsrc  tests\n".to_string());
    let rig = Rig::with(screen, Timing::patient());
    let session = rig.hold();
    session.show("fix it");
    let calls = held(&rig.desk.calls).len();
    session.show("more");
    let added: Vec<String> = held(&rig.desk.calls)[calls..].to_vec();
    assert_eq!(added, [format!("{}more", DEL.to_string().repeat(6))]);
    assert_eq!(rig.desk.text(), "more");

    let rig = Rig::new("NOTE", 60, 30);
    let session = rig.hold();
    session.show(&"x".repeat(512));
    let calls = held(&rig.desk.calls).len();
    session.show("more");
    let added: Vec<String> = held(&rig.desk.calls)[calls..].to_vec();
    assert_eq!(
        added,
        [
            DEL.to_string().repeat(256),
            format!("{}more", DEL.to_string().repeat(256)),
        ]
    );
    assert_eq!(rig.desk.text(), "NOTE more");
}

/// A refused update leaves the box and what is tracked as the call before it
/// left them, and the next update, `cancel` and the final text go on from the
/// old words. Each refused call waits out the timing's one-second retry grace.
#[test]
fn a_refused_update_leaves_the_old_words_and_the_next_update_and_final_go_on() {
    // The call for `more` is refused; the next answer goes on from the old words.
    let rig = Rig::new("NOTE", 60, 20);
    let session = rig.hold();
    session.show("fix it");
    rig.desk.policy(|keys| match keys.contains(DEL) {
        true => Verdict::Refuse,
        false => Verdict::Take,
    });
    session.show("more");
    assert_eq!(rig.desk.text(), "NOTE fix it");
    rig.desk.policy(|_| Verdict::Take);
    session.show("more text");
    assert_eq!(rig.desk.text(), "NOTE more text");
    erase_previews(&rig.runtime, &preview_sessions(&rig.runtime), Some(PANE));
    assert_eq!(rig.desk.text(), "NOTE");

    // The final text right after a refusal still finds the old preview.
    let mut rig = Rig::new("NOTE", 60, 20);
    let session = rig.hold();
    session.show("fix it");
    rig.desk.policy(|keys| match keys.contains(DEL) {
        true => Verdict::Refuse,
        false => Verdict::Take,
    });
    session.show("more");
    assert_eq!(rig.desk.text(), "NOTE fix it");
    rig.desk.policy(|_| Verdict::Take);
    say(&mut rig, FINAL);
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTE the final words");
}

/// A refused batch of a long erasure leaves the prefix the calls before it
/// made stand, and the update, `cancel` and the final text go on from there.
/// Each of the nine refused calls waits out the timing's one-second retry
/// grace, as herdr's full queue would.
#[test]
fn a_refused_batch_of_a_long_erasure_leaves_its_prefix() {
    let old = "x".repeat(600);
    for (refused, left) in [(1, 600), (2, 344), (3, 88)] {
        for next in ["update", "cancel", "final"] {
            let mut rig = Rig::new("NOTE", 60, 30);
            let session = rig.hold();
            session.show(&old);
            assert_eq!(rig.desk.text(), format!("NOTE {old}"));
            let mut accepted = 0;
            let mut hit = false;
            rig.desk.policy(move |keys| {
                if keys.contains(DEL) && (hit || accepted == refused - 1) {
                    hit = true;
                    return Verdict::Refuse;
                }
                if keys.contains(DEL) {
                    accepted += 1;
                }
                Verdict::Take
            });
            session.show("more");
            rig.desk.policy(|_| Verdict::Take);
            let case = format!("refused {refused}, {next}");
            let stood = format!("NOTE {}", "x".repeat(left));
            assert_eq!(rig.desk.text(), stood, "{case}");
            match next {
                "update" => {
                    session.show("more text");
                    assert_eq!(rig.desk.text(), "NOTE more text", "{case}");
                }
                "cancel" => {
                    erase_previews(&rig.runtime, &preview_sessions(&rig.runtime), Some(PANE));
                    assert_eq!(rig.desk.text(), "NOTE", "{case}");
                }
                _ => {
                    say(&mut rig, FINAL);
                    let reply = rig.finish();
                    assert!(matches!(reply, Reply::Ok(_)), "{case}: {reply:?}");
                    assert_eq!(rig.desk.text(), "NOTE the final words", "{case}");
                }
            }
        }
    }
}

/// The marker and the space ahead stay whole through empty answers, after a
/// refused first call and after a failed read behind a full line.
#[test]
fn empty_answers_leave_the_marker_and_the_space_ahead_whole() {
    // The first call with `you` is refused, an empty answer follows.
    let mut rig = Rig::new("NOTE", 60, 20);
    let session = rig.hold();
    let mut once = true;
    rig.desk.policy(move |keys| {
        if once && keys.contains("you") {
            once = false;
            Verdict::Refuse
        } else {
            Verdict::Take
        }
    });
    session.show("you");
    assert_eq!(rig.desk.text(), "NOTE·");
    session.show("");
    assert_eq!(rig.desk.text(), "NOTE·");
    say(&mut rig, FINAL);
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTE the final words");

    // A word that fills its line, empty answers and a failed read.
    let front = "a".repeat(24);
    let rig = Rig::new(&front, 24, 20);
    let session = rig.hold();
    session.show("fix it");
    assert_eq!(rig.desk.text(), format!("{front} fix it"));
    session.show("");
    rig.desk.vanish_after(0);
    session.show("fix it more");
    assert_eq!(rig.desk.text(), format!("{front} fix it"));
    std::fs::remove_file(rig.desk.dir.join("reads")).unwrap();
    session.show("");
    session.show("again");
    assert_eq!(rig.desk.text(), format!("{front} again"));
}

/// After an update call that timed out, no further update sends or reads
/// anything: the erase's look with a marker clears the right one of the two
/// possible previews, in a box that shows all of it, in a scrolled box (the
/// shorter one) and in a pane without a box (an erase by count takes the
/// shorter one). The call may land at once, only after the next answer, or
/// never; `cancel` and the final text both clear it. The late rows hold
/// their call 300 ms in the desk's queue, so the test must take that long.
#[test]
fn a_timed_out_update_sends_nothing_more_until_the_erase_looks_with_a_marker() {
    for (verdict, late, taken) in [
        (Verdict::TimeOutTaken, false, true),
        (Verdict::TimeOutTaken, true, true),
        (Verdict::TimeOutLost, false, false),
    ] {
        for end in ["final", "cancel"] {
            let mut rig = Rig::new("NOTE", 60, 20);
            let session = rig.hold();
            session.show("fix it");
            assert_eq!(rig.desk.text(), "NOTE fix it");
            if late {
                rig.desk
                    .lag(|keys| if keys.contains(DEL) { 300 } else { 0 });
            }
            rig.desk.policy(move |keys| match keys.contains(DEL) {
                true => verdict,
                false => Verdict::Take,
            });
            session.show("more");
            rig.desk.policy(|_| Verdict::Take);
            let case = format!("taken={taken} late={late} {end}");
            let (calls, reads) = (held(&rig.desk.calls).len(), rig.desk.reads());
            for answer in ["more", "fix it now"] {
                session.show(answer);
                assert_eq!(
                    held(&rig.desk.calls).len(),
                    calls,
                    "{case} {answer:?}: sent"
                );
                assert_eq!(rig.desk.reads(), reads, "{case} {answer:?}: read");
            }
            let after = if taken { "NOTE more" } else { "NOTE fix it" };
            assert_eq!(rig.desk.text(), after, "{case}");
            rig.desk.lag(|_| 0);
            if end == "final" {
                say(&mut rig, FINAL);
                let reply = rig.finish();
                assert!(matches!(reply, Reply::Ok(_)), "{case}: {reply:?}");
                assert_eq!(rig.desk.text(), "NOTE the final words", "{case}");
            } else {
                erase_previews(&rig.runtime, &preview_sessions(&rig.runtime), Some(PANE));
                assert_eq!(rig.desk.text(), "NOTE", "{case}");
            }
        }
    }

    for end in ["final", "cancel"] {
        let mut rig = Rig::new("NOTE ok", 11, 1);
        let session = rig.hold();
        session.show("please fix it");
        rig.desk.policy(|keys| match keys.contains(DEL) {
            true => Verdict::TimeOutTaken,
            false => Verdict::Take,
        });
        session.show("fix it");
        rig.desk.policy(|_| Verdict::Take);
        assert_eq!(rig.desk.text(), "NOTE ok fix it");
        let calls = held(&rig.desk.calls).len();
        session.show("fix it now");
        assert_eq!(rig.desk.text(), "NOTE ok fix it", "{end}: next answer");
        assert_eq!(held(&rig.desk.calls).len(), calls, "{end}: sent");
        if end == "final" {
            say(&mut rig, FINAL);
            let reply = rig.finish();
            assert!(matches!(reply, Reply::Ok(_)), "{end}: {reply:?}");
            assert_eq!(rig.desk.text(), "NOTE ok the final words", "{end}");
        } else {
            erase_previews(&rig.runtime, &preview_sessions(&rig.runtime), Some(PANE));
            assert_eq!(rig.desk.text(), "NOTE ok", "{end}");
        }
    }

    for (shell, before, after) in [
        (true, "git add ", "git add the final words"),
        (false, "NOTE ", "NOTE the final words"),
    ] {
        for end in ["final", "cancel"] {
            let mut screen = Screen::new(before, 60, 20);
            if shell {
                screen.shell = Some("$ ls\nsrc  tests\n".to_string());
            }
            let mut rig = Rig::with(screen, Timing::patient());
            if !shell {
                rig.desk.vanish_after(0);
            }
            let session = rig.hold();
            session.show("fix it");
            rig.desk.policy(|keys| match keys.contains(DEL) {
                true => Verdict::TimeOutTaken,
                false => Verdict::Take,
            });
            session.show("more");
            rig.desk.policy(|_| Verdict::Take);
            let case = format!("no box shell={shell} {end}");
            assert_eq!(rig.desk.text(), format!("{before}more"), "{case}");
            for answer in ["more", "more text", ""] {
                let (calls, reads) = (held(&rig.desk.calls).len(), rig.desk.reads());
                session.show(answer);
                assert_eq!(
                    rig.desk.text(),
                    format!("{before}more"),
                    "{case} {answer:?}"
                );
                assert_eq!(
                    held(&rig.desk.calls).len(),
                    calls,
                    "{case} {answer:?}: sent"
                );
                assert_eq!(rig.desk.reads(), reads, "{case} {answer:?}: read");
            }
            if end == "final" {
                say(&mut rig, FINAL);
                let reply = rig.finish();
                assert!(matches!(reply, Reply::Ok(_)), "{case}: {reply:?}");
                assert_eq!(rig.desk.text(), after, "{case}");
            } else {
                erase_previews(&rig.runtime, &preview_sessions(&rig.runtime), Some(PANE));
                assert_eq!(rig.desk.text(), before, "{case}");
            }
        }
    }
}

/// An update types at most 700 new characters: what does not fit is not
/// tracked as typed and comes with the next answers, or with the final text.
#[test]
fn an_update_types_at_most_700_new_characters_and_the_next_answers_bring_the_rest() {
    let preview = "x".repeat(40);
    let full = format!("{preview}{}", " a".repeat(1000));
    let new_chars = |keys: &str| keys.chars().filter(|c| *c != DEL).count();
    let within = |keys: &str| new_chars(keys) <= 700;

    let mut rig = Rig::new("NOTE", 60, 600);
    let session = rig.hold();
    session.show(&preview);
    assert_eq!(rig.desk.text(), format!("NOTE {preview}"));
    rig.desk.vanish_after(0);
    session.show(&full);
    assert_eq!(rig.desk.text(), format!("NOTE {preview}"), "hidden");
    std::fs::remove_file(rig.desk.dir.join("reads")).unwrap();
    let mut shown = preview.len();
    for round in 0..3 {
        let calls = held(&rig.desk.calls).len();
        session.show(&full);
        let added: Vec<String> = held(&rig.desk.calls)[calls..].to_vec();
        assert_eq!(added.len(), 1, "round {round}: one call");
        assert!(
            within(&added[0]),
            "round {round}: {} new",
            new_chars(&added[0])
        );
        shown += new_chars(&added[0]);
        assert_eq!(
            rig.desk.text(),
            format!("NOTE {}", &full[..shown]),
            "round {round}"
        );
    }
    assert_eq!(shown, full.len());
    say(&mut rig, FINAL);
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTE the final words");
    assert!(held(&rig.desk.calls).iter().all(|keys| within(keys)));

    let mut rig = Rig::new("NOTE", 60, 600);
    let session = rig.hold();
    session.show(&preview);
    rig.desk.vanish_after(0);
    session.show(&full);
    std::fs::remove_file(rig.desk.dir.join("reads")).unwrap();
    session.show(&full);
    assert_eq!(
        rig.desk.text(),
        format!("NOTE {}", &full[..preview.len() + 700])
    );
    say(&mut rig, FINAL);
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTE the final words");

    let mut rig = Rig::new("NOTE", 60, 600);
    let session = rig.hold();
    session.show("short words");
    let calls = held(&rig.desk.calls).len();
    session.show(&full);
    let added: Vec<String> = held(&rig.desk.calls)[calls..].to_vec();
    assert_eq!(added.len(), 1, "replace: one call");
    assert_eq!(new_chars(&added[0]), 700, "replace: new characters");
    assert_eq!(rig.desk.text(), format!("NOTE {}", &full[..700]));
    for shown in [1400, full.len()] {
        session.show(&full);
        assert_eq!(rig.desk.text(), format!("NOTE {}", &full[..shown]));
    }
    say(&mut rig, FINAL);
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTE the final words");
}

/// The erase's wait for a box counts the time of its first read, and waits
/// for a read under way when it ends: a herdr whose read takes 300 ms against
/// a 100 ms wait is read once, not twice. The test must take that read's time.
#[test]
fn the_erase_wait_counts_the_first_read() {
    let mut rig = Rig::new("NOTE", 60, 20);
    rig.runtime.preview_timing.box_max = Duration::from_millis(100);
    rig.runtime.preview_timing.look_poll = Duration::from_millis(5);
    let session = rig.hold();
    session.show("fix it");
    let herdr = rig.runtime.herdr_binary.clone();
    let log = rig.desk.dir.join("readlog");
    crate::script_fixture::write_executable(
        std::path::Path::new(&herdr),
        &format!("#!/bin/sh\nprintf x >> {log:?}\nsleep 0.3\nexit 1\n"),
    );
    say(&mut rig, FINAL);
    let before = rig.desk.reads();
    let began = std::time::Instant::now();
    let reply = rig.finish();
    let waited = began.elapsed();
    assert_eq!(
        rig.desk.reads() - before,
        1,
        "the first read's time is in the wait"
    );
    assert!(waited >= Duration::from_millis(300), "{waited:?}");
    let Reply::Error(why) = reply else {
        panic!("{reply:?}")
    };
    assert!(why.contains(crate::delivery::NOT_ERASED), "{why}");
    assert_eq!(rig.desk.text(), "NOTE fix it");
}

/// A script whose graphemes take several characters each and a text without a
/// space: an update types at most 700 new characters, counted in characters
/// and not graphemes, so the preview folds nothing and what does not fit comes
/// with the next answers until it is whole.
#[test]
fn an_update_types_at_most_700_new_characters_of_any_script() {
    let hindi = |words: usize| {
        let all = [
            "नमस्ते",
            "दुनिया",
            "यह",
            "हिंदी",
            "में",
            "बोलना",
            "प्रोग्राम",
            "अच्छा",
            "है",
        ];
        (0..words)
            .map(|at| all[at % all.len()])
            .collect::<Vec<_>>()
            .join(" ")
    };
    let cjk = |count: usize| {
        "今日天気我們去公園散步然後回家吃飯看書寫字"
            .chars()
            .cycle()
            .take(count)
            .collect::<String>()
    };
    let new_chars = |keys: &str| keys.chars().filter(|c| *c != DEL).count();
    for (name, preview, full) in [
        ("hindi", hindi(3), hindi(164)),
        ("no spaces", cjk(40), cjk(2100)),
        (
            "emoji",
            "ok 👍🏽".to_string(),
            format!("ok 👍🏽 {}", "👨‍👩‍👧‍👦".repeat(200)),
        ),
        (
            "combining",
            "a".repeat(40),
            format!("{}x\u{301}{}", "a".repeat(699), "b".repeat(500)),
        ),
    ] {
        let mut rig = Rig::new("NOTE", 60, 900);
        let session = rig.hold();
        session.show(&preview);
        rig.desk.vanish_after(0);
        session.show(&full);
        assert_eq!(rig.desk.text(), format!("NOTE {preview}"), "{name}: hidden");
        std::fs::remove_file(rig.desk.dir.join("reads")).unwrap();
        let whole = format!("NOTE {full}");
        let mut was = rig.desk.text().chars().count();
        for round in 0..10 {
            if rig.desk.text() == whole {
                break;
            }
            let calls = held(&rig.desk.calls).len();
            session.show(&full);
            let added: Vec<String> = held(&rig.desk.calls)[calls..].to_vec();
            assert_eq!(added.len(), 1, "{name} round {round}: one call");
            let added = new_chars(&added[0]);
            assert!(
                added > 0 && added <= 700,
                "{name} round {round}: {added} new characters"
            );
            let box_ = rig.desk.text();
            assert!(
                whole.starts_with(&box_),
                "{name} round {round}: box {box_:?} is not the start of the text"
            );
            assert!(
                box_.chars().count() > was,
                "{name} round {round}: the preview stopped at {} characters",
                box_.chars().count()
            );
            was = box_.chars().count();
        }
        assert_eq!(rig.desk.text(), whole, "{name}: the preview caught up");
        say(&mut rig, FINAL);
        let reply = rig.finish();
        assert!(matches!(reply, Reply::Ok(_)), "{name}: {reply:?}");
        assert_eq!(rig.desk.text(), "NOTE the final words", "{name}");
    }
}

/// A final text whose graphemes take several characters each goes in pieces
/// under the fold's length too: 256 family emoji are 1792 characters.
#[test]
fn a_long_final_text_of_multi_character_graphemes_is_not_folded() {
    let long = "👨‍👩‍👧‍👦".repeat(300);
    let mut rig = Rig::new(BEFORE, 60, 8);
    rig.runtime.recognition = Ok(Box::new(crate::stt::tests_support::Fake(Ok(long.clone()))));
    rig.hold().show(PREVIEW);
    let reply = rig.deliver();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), format!("{BEFORE}{long}"));
}
