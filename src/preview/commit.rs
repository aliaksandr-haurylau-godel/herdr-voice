//! Turning a sequence of partials into a committed transcript and a display
//! text.
//!
//! The committed text only ever grows at its end. A sentence-terminated prefix
//! of the partial is committed once the same prefix appears in two consecutive
//! partials; the display is the committed text plus whatever of the current
//! partial still follows it, with the words the engine repeated from the
//! overlap removed. An answer loses its ellipses before any of that, so a pause
//! never ends a sentence.

use super::sanitize::sanitize;
use crate::rewrite::case::{is_closing, is_opening};

/// The committed text and the sentence-terminated prefix seen last, for one
/// take.
#[derive(Debug, Default)]
pub(crate) struct Commit {
    committed: String,
    stable: Option<String>,
    /// What the last answer left uncommitted.
    open: String,
    /// How many words the last answer had.
    words: usize,
}

/// What one partial changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Update {
    /// The text to show: the committed text plus the uncommitted remainder.
    pub display: String,
    /// Whether this partial committed a prefix, so the audio window moves up
    /// behind it.
    pub committed: bool,
}

impl Commit {
    /// The text every request is prompted with and every display begins with.
    pub(crate) fn committed(&self) -> &str {
        &self.committed
    }

    /// How much of `length`, the length of the audio the last answer was given
    /// for, the words it left open take up. An answer carries no times, so its
    /// words count as equally long.
    pub(crate) fn open_part_of(&self, length: u64) -> u64 {
        let count = |words: usize| u64::try_from(words).unwrap_or(u64::MAX);
        let open = count(self.open.split_whitespace().count());
        length.saturating_mul(open) / count(self.words).max(1)
    }

    /// Commits everything the last answer left open, and says whether there was
    /// anything.
    pub(crate) fn commit_open(&mut self) -> bool {
        if self.open.is_empty() {
            return false;
        }
        append(&mut self.committed, &std::mem::take(&mut self.open));
        self.stable = None;
        true
    }

    /// Takes one engine answer as returned: sanitized, stripped of its ellipses
    /// and of its overlap with the committed text, judged for commit, and
    /// turned into the display text.
    pub(crate) fn observe(&mut self, raw: &str) -> Update {
        let sanitized = strip_ellipses(&sanitize(raw));
        self.words = sanitized.split_whitespace().count();
        let partial = strip_overlap(&self.committed, &sanitized);
        match sentence_prefix(&partial) {
            Some(p) if self.stable.as_deref() == Some(p) => {
                append(&mut self.committed, p);
                self.stable = None;
                self.open = partial[p.len()..].trim_start().to_string();
                Update {
                    display: join(&self.committed, &self.open),
                    committed: true,
                }
            }
            Some(p) => {
                self.stable = Some(p.to_string());
                self.open = partial;
                Update {
                    display: join(&self.committed, &self.open),
                    committed: false,
                }
            }
            None => {
                self.stable = None;
                self.open = partial;
                Update {
                    display: join(&self.committed, &self.open),
                    committed: false,
                }
            }
        }
    }
}

/// One space between two pieces of text, either of which may be empty.
fn join(left: &str, right: &str) -> String {
    match (left.is_empty(), right.is_empty()) {
        (true, _) => right.to_string(),
        (false, true) => left.to_string(),
        (false, false) => format!("{left} {right}"),
    }
}

fn append(committed: &mut String, sentence: &str) {
    if !committed.is_empty() {
        committed.push(' ');
    }
    committed.push_str(sentence);
}

/// The marks around an ellipsis that go with it when they hold nothing else.
const PAIRS: [(char, char); 9] = [
    ('"', '"'),
    ('\'', '\''),
    ('`', '`'),
    ('\u{00AB}', '\u{00BB}'),
    ('\u{2018}', '\u{2019}'),
    ('\u{201C}', '\u{201D}'),
    ('\u{2039}', '\u{203A}'),
    ('(', ')'),
    ('[', ']'),
];

/// `text` without its ellipses: three or more dots in a row, or U+2026. The
/// words around one stay a space apart, a mark behind one moves up to the word
/// before it, and quotation marks that held nothing else go too.
fn strip_ellipses(text: &str) -> String {
    let text = text.replace('\u{2026}', "...");
    let mut out = String::new();
    let mut rest = text.as_str();
    while let Some((before, after)) = rest.split_once("...") {
        out = (out + before).trim_end().to_string();
        rest = after.trim_start_matches('.').trim_start();
        while let Some((before, after)) = without_pair(&out, rest) {
            rest = after.trim_start();
            out = before.trim_end().to_string();
        }
        if !moves_up(rest) {
            out.push(' ');
        }
    }
    out.push_str(rest);
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `before` and `after` without the pair of marks that meets between them. A
/// mark right behind a word closes a quotation and opens none.
fn without_pair<'a, 'b>(before: &'a str, after: &'b str) -> Option<(&'a str, &'b str)> {
    let (open, close) = (before.chars().next_back()?, after.chars().next()?);
    let before = before.strip_suffix(open)?;
    let opens = before
        .chars()
        .next_back()
        .is_none_or(|c| c.is_whitespace() || matches!(c, '(' | '['));
    (opens && PAIRS.contains(&(open, close))).then(|| (before, &after[close.len_utf8()..]))
}

/// Whether `rest`, the text behind an ellipsis, begins with a mark that belongs
/// to the word before it.
fn moves_up(rest: &str) -> bool {
    let mut chars = rest.chars();
    let Some(mark) = chars.next() else {
        return false;
    };
    let next = chars.next();
    match mark {
        // A dot in front of anything else begins a path or a file name.
        '.' => next.is_none_or(|c| c.is_whitespace() || is_closing(c)),
        // These open a quotation too, or stand for a dropped letter.
        '"' | '\'' | '`' | '\u{2019}' => !next.is_some_and(char::is_alphanumeric),
        _ => is_sentence_punctuation(mark) || is_closing(mark),
    }
}

/// The longest prefix of `partial` that ends in a sentence terminator: a `.`,
/// `?` or `!` followed by whitespace, the end, or a closing quote or bracket,
/// which is then part of the prefix too. A dot inside a word — a file name, a
/// decimal, or an ellipsis before its last dot — is not a sentence end.
pub(crate) fn sentence_prefix(partial: &str) -> Option<&str> {
    let mut end: Option<usize> = None;
    for (at, c) in partial.char_indices() {
        if !matches!(c, '.' | '?' | '!') {
            continue;
        }
        let after = at + c.len_utf8();
        let boundary = match partial[after..].chars().next() {
            None => true,
            Some(next) => next.is_whitespace() || is_closing(next),
        };
        if !boundary {
            continue;
        }
        let mut prefix_end = after;
        for next in partial[after..].chars() {
            if is_closing(next) {
                prefix_end += next.len_utf8();
            } else {
                break;
            }
        }
        end = Some(prefix_end);
    }
    end.map(|prefix_end| &partial[..prefix_end])
}

/// Drops the words at the start of `partial` that repeat the words at the end
/// of `committed`.
///
/// The window a request is made from begins `overlap_ms` before the last
/// commit, so the engine hears those words again and repeats them. Words are
/// compared without their sentence punctuation, quotation and bracket marks,
/// and without case, because a second pass may punctuate, quote or capitalize
/// the same word differently. A token with no word left in it is compared
/// without sentence punctuation at its ends only. `partial` is expected
/// sanitized (single spaces, trimmed), so joining what is left with one space
/// returns the same text.
pub(crate) fn strip_overlap(committed: &str, partial: &str) -> String {
    let committed_words: Vec<&str> = committed.split_whitespace().collect();
    let partial_words: Vec<&str> = partial.split_whitespace().collect();
    let most = committed_words.len().min(partial_words.len());
    for k in (1..=most).rev() {
        let tail = &committed_words[committed_words.len() - k..];
        let head = &partial_words[..k];
        let same = tail.iter().zip(head).all(|(a, b)| same_word(a, b));
        if same {
            return partial_words[k..].join(" ");
        }
    }
    partial_words.join(" ")
}

/// Whether two words are the same word: equal once the sentence punctuation,
/// quotation and bracket marks at their ends and case are set aside. When
/// both tokens have no word left in them, they are compared without sentence
/// punctuation at their ends only, so `?` equals `.` while `)` does not equal
/// `(`.
fn same_word(left: &str, right: &str) -> bool {
    let left_core = word_core(left);
    let right_core = word_core(right);
    if left_core.is_empty() && right_core.is_empty() {
        return punctuation_core(left) == punctuation_core(right);
    }
    left_core == right_core
}

/// A word without the sentence punctuation, quotation and bracket marks at its
/// ends, lower-cased.
fn word_core(word: &str) -> String {
    word.trim_matches(is_word_edge).to_lowercase()
}

/// A word without the sentence punctuation at its ends, lower-cased.
fn punctuation_core(word: &str) -> String {
    word.trim_matches(is_sentence_punctuation).to_lowercase()
}

/// Whether `c` is sentence punctuation or an opening or closing quotation or
/// bracket mark.
fn is_word_edge(c: char) -> bool {
    is_sentence_punctuation(c) || is_opening(c) || is_closing(c)
}

/// Whether `c` is sentence punctuation.
fn is_sentence_punctuation(c: char) -> bool {
    matches!(c, '.' | '?' | '!' | ',' | ';' | ':')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_overlap_words_are_stripped_from_the_beginning_of_a_partial() {
        // The last k words of the committed text, repeated at the start
        // of the partial, do not reach the display again.
        assert_eq!(strip_overlap("worker tasks", "worker tasks in"), "in");
        assert_eq!(
            strip_overlap("spawn worker tasks", "tasks in sequence"),
            "in sequence"
        );
        assert_eq!(
            strip_overlap("one two three", "two three four"),
            "four",
            "the longest matching run is stripped"
        );
        assert_eq!(
            strip_overlap("spawn worker tasks.", "tasks. in parallel"),
            "in parallel"
        );
        assert_eq!(
            strip_overlap("spawn worker tasks", "now do it"),
            "now do it",
            "no overlap leaves the partial alone"
        );
        assert_eq!(
            strip_overlap("hello world", "hello world"),
            "",
            "a partial that is all overlap leaves nothing"
        );
        assert_eq!(
            strip_overlap("spawn Worker tasks", "worker tasks in"),
            "in",
            "case differences do not leave a duplicate"
        );
        assert_eq!(strip_overlap("hello world.", "world. again"), "again");
        assert_eq!(
            strip_overlap("spawn worker tasks.", "worker tasks in parallel."),
            "in parallel.",
            "a punctuated commit word matches an unpunctuated partial word"
        );
        assert_eq!(
            strip_overlap("spawn worker tasks.", "tasks in sequence"),
            "in sequence"
        );
    }

    #[test]
    fn the_overlap_is_stripped_across_quotation_and_bracket_marks() {
        let rows = [
            // Equal non-empty cores match in either direction across quote,
            // bracket, sentence-punctuation and case differences.
            ("He said \"hi.\"", "hi. next", "next"),
            ("He said 'hi.'", "hi. next", "next"),
            ("He said “hi.”", "hi. next", "next"),
            ("He said ‘hi.’", "hi. next", "next"),
            ("He said «hi.»", "hi. next", "next"),
            ("see (the docs.)", "the docs. now", "now"),
            ("see [the docs.]", "the docs. now", "now"),
            ("see {the docs.}", "the docs. now", "now"),
            ("He said hi.", "\"hi.\" next", "next"),
            ("He said hi.", "“hi.” next", "next"),
            ("see the docs.", "(the docs.) now", "now"),
            ("see the docs.", "«the docs.» now", "now"),
            // Two tokens without a word match when only their sentence
            // punctuation differs, also between real words.
            ("Bonjour ?", "Bonjour ? comment", "comment"),
            ("see the docs .", "see the docs . next.", "next."),
            ("see ( the docs )", "the docs ) next", "next"),
            ("Il a dit « bonjour » .", "« bonjour » . suite", "suite"),
            ("He said ' hi '", "' hi ' next", "next"),
            ("He said \"...\"", "\"...\" next", "next"),
            ("see the docs .", ". next", "next"),
            ("see the docs .", "? next", "next"),
            ("see the docs )", ") next", "next"),
            // Different marks or a real word do not match an empty core.
            ("see the docs )", "( next", "( next"),
            ("see the docs )", "] next", "] next"),
            ("see the docs )", "next", "next"),
            ("see the docs )", "docs next", "docs next"),
        ];
        for (committed, partial, expected) in rows {
            assert_eq!(
                strip_overlap(committed, partial),
                expected,
                "committed {committed:?}, partial {partial:?}"
            );
        }
    }

    #[test]
    fn the_sentence_prefix_is_the_longest_prefix_ending_in_a_terminator() {
        assert_eq!(
            sentence_prefix("first. second? third"),
            Some("first. second?")
        );
        assert_eq!(sentence_prefix("ends."), Some("ends."));
        assert_eq!(sentence_prefix("ends!"), Some("ends!"));
        assert_eq!(sentence_prefix("what?"), Some("what?"));
        assert_eq!(sentence_prefix("what?! then"), Some("what?!"));
        assert_eq!(sentence_prefix("wait... ok"), Some("wait..."));
        assert_eq!(
            sentence_prefix("He said \"hi.\""),
            Some("He said \"hi.\""),
            "a closing quote after the terminator belongs to the prefix"
        );
        assert_eq!(
            sentence_prefix("ends.\")"),
            Some("ends.\")"),
            "a run of closing brackets stays with the sentence"
        );
        assert_eq!(
            sentence_prefix("say `hi.`"),
            Some("say `hi.`"),
            "a backtick closes a sentence"
        );
        assert_eq!(
            sentence_prefix("Il a dit ‹hi.›"),
            Some("Il a dit ‹hi.›"),
            "a single guillemet closes a sentence"
        );
        assert_eq!(
            sentence_prefix("open src/main.rs and"),
            None,
            "a dot inside a file name does not end a sentence"
        );
        assert_eq!(
            sentence_prefix("it is 3.14"),
            None,
            "a decimal point does not end a sentence"
        );
        assert_eq!(sentence_prefix("no terminator"), None);
        assert_eq!(sentence_prefix(""), None);
    }

    #[test]
    fn overlapping_words_are_stripped_even_when_punctuation_changed() {
        // The commit ends in punctuation; a partial repeating those words
        // with the punctuation dropped or moved must not duplicate them.
        let mut commit = Commit::default();
        assert!(!commit.observe("spawn worker tasks.").committed);
        assert!(commit.observe("spawn worker tasks.").committed);
        assert_eq!(commit.committed(), "spawn worker tasks.");
        let update = commit.observe("worker tasks in parallel.");
        assert_eq!(update.display, "spawn worker tasks. in parallel.");
        assert!(!update.committed);
        let update = commit.observe("worker tasks in parallel.");
        assert!(update.committed);
        assert_eq!(commit.committed(), "spawn worker tasks. in parallel.");
        assert_eq!(update.display, "spawn worker tasks. in parallel.");
    }

    #[test]
    fn a_quoted_sentence_commits_with_its_closing_quote() {
        let mut commit = Commit::default();
        assert!(!commit.observe("He said \"hi.\"").committed);
        let update = commit.observe("He said \"hi.\"");
        assert!(update.committed);
        assert_eq!(commit.committed(), "He said \"hi.\"");
        assert_eq!(update.display, "He said \"hi.\"");
    }

    #[test]
    fn two_consecutive_partials_with_a_different_prefix_do_not_commit() {
        // The first partial sets the prefix, the
        // second's prefix is longer, so nothing commits.
        let mut commit = Commit::default();
        let first = commit.observe("first. second");
        assert!(!first.committed);
        assert_eq!(first.display, "first. second");
        let second = commit.observe("first. second. third");
        assert!(!second.committed, "a differing prefix must not commit");
        assert_eq!(commit.committed(), "");
        assert_eq!(second.display, "first. second. third");
    }

    #[test]
    fn two_consecutive_partials_with_the_same_prefix_commit_it() {
        let mut commit = Commit::default();
        let first = commit.observe("hello world.");
        assert!(!first.committed, "one sighting is not enough");
        assert_eq!(commit.committed(), "");
        assert_eq!(first.display, "hello world.");
        let second = commit.observe("hello world.");
        assert!(second.committed);
        assert_eq!(commit.committed(), "hello world.");
        assert_eq!(second.display, "hello world.");
        // After committing, one more identical sighting is a first sighting
        // again and does not append the sentence a second time.
        let third = commit.observe("hello world.");
        assert!(!third.committed);
        assert_eq!(commit.committed(), "hello world.");
    }

    #[test]
    fn a_partial_without_a_terminator_breaks_the_run() {
        let mut commit = Commit::default();
        assert!(!commit.observe("a. b").committed);
        let broken = commit.observe("ab");
        assert!(!broken.committed);
        assert_eq!(broken.display, "ab");
        // The same prefix seen again is only the first of a new pair.
        let again = commit.observe("a. b");
        assert!(!again.committed);
        assert_eq!(commit.committed(), "");
        assert!(commit.observe("a. b").committed);
        assert_eq!(commit.committed(), "a.");
        assert_eq!(
            commit.observe("c"),
            Update {
                display: "a. c".to_string(),
                committed: false,
            }
        );
    }

    #[test]
    fn a_partial_without_a_terminator_never_commits() {
        let mut commit = Commit::default();
        assert!(!commit.observe("still speaking").committed);
        assert!(!commit.observe("still speaking").committed);
        assert_eq!(commit.committed(), "");
    }

    #[test]
    fn a_repeated_mark_only_partial_does_not_grow_the_committed_text() {
        let mut commit = Commit::default();
        assert!(!commit.observe(".").committed);
        assert!(commit.observe(".").committed);
        for _ in 0..4 {
            let update = commit.observe(".");
            assert!(!update.committed);
            assert_eq!(update.display, ".");
        }
        assert_eq!(commit.committed(), ".");
    }

    #[test]
    fn committed_text_only_ever_grows_at_its_end() {
        // Successive committed values form a chain of prefixes.
        let mut commit = Commit::default();
        let partials = [
            "spawn worker tasks in parallel.",
            "spawn worker tasks in parallel.",
            "in parallel. next one.",
            "in parallel. next one.",
        ];
        let mut values = vec![commit.committed().to_string()];
        let mut displays = Vec::new();
        for raw in partials {
            let update = commit.observe(raw);
            displays.push(update.display);
            values.push(commit.committed().to_string());
        }
        assert_eq!(
            values,
            [
                "",
                "",
                "spawn worker tasks in parallel.",
                "spawn worker tasks in parallel.",
                "spawn worker tasks in parallel. next one.",
            ]
        );
        for pair in values.windows(2) {
            assert!(
                pair[1].starts_with(pair[0].as_str()),
                "committed text grew somewhere other than its end: {values:?}"
            );
        }
        assert_eq!(displays[0], "spawn worker tasks in parallel.");
        assert_eq!(displays[1], "spawn worker tasks in parallel.");
        assert_eq!(
            displays[2], "spawn worker tasks in parallel. next one.",
            "the repeated overlap is stripped from the display"
        );
        assert_eq!(displays[3], "spawn worker tasks in parallel. next one.");
    }

    #[test]
    fn committing_keeps_the_remainder_of_the_partial_in_the_display() {
        let mut commit = Commit::default();
        assert!(!commit.observe("one. two").committed);
        let update = commit.observe("one. two");
        assert!(update.committed);
        assert_eq!(commit.committed(), "one.");
        assert_eq!(
            update.display, "one. two",
            "the trailing uncommitted word stays on screen"
        );
        // The next sentence, heard after the window moved, joins with one
        // space between the committed text and the new one.
        assert!(!commit.observe("two three.").committed);
        let update = commit.observe("two three.");
        assert!(update.committed);
        assert_eq!(commit.committed(), "one. two three.");
        assert_eq!(update.display, "one. two three.");
    }

    #[test]
    fn a_partial_is_sanitized_before_it_reaches_the_display() {
        // Through the commit state too, control characters never reach the
        // display text.
        let mut commit = Commit::default();
        let update = commit.observe("\tfirst\nsecond\r");
        assert_eq!(update.display, "first second");
        assert!(!update.committed);
        let empty = commit.observe("  \n\t ");
        assert_eq!(
            empty.display, "",
            "an empty partial shows only committed text"
        );
    }

    #[test]
    fn an_answer_loses_its_ellipses() {
        for (raw, expected) in [
            ("so... spawn agents", "so spawn agents"),
            ("so...spawn agents", "so spawn agents"),
            ("so\u{2026} spawn agents", "so spawn agents"),
            ("so\u{2026}spawn agents", "so spawn agents"),
            ("wait...?", "wait?"),
            ("wait ...?", "wait?"),
            ("\"hi ...\"", "\"hi\""),
            ("he said \"...\" loudly", "he said loudly"),
            ("he said \"...\", then left", "he said, then left"),
            ("he said (\"...\") loudly", "he said loudly"),
            ("\"hi\" ... \"yes\"", "\"hi\" \"yes\""),
            ("he said \" hello \" there", "he said \" hello \" there"),
            ("open ../lib/foo.rs", "open ../lib/foo.rs"),
        ] {
            assert_eq!(
                Commit::default().observe(raw).display,
                expected,
                "answer {raw:?}"
            );
        }
    }
}
