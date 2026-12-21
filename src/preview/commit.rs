//! Turning a sequence of partials into a committed transcript and a display
//! text.
//!
//! The committed text only ever grows at its end. A sentence-terminated prefix
//! of the partial is committed once the same prefix appears in two consecutive
//! partials; the display is the committed text plus whatever of the current
//! partial still follows it, with the words the engine repeated from the
//! overlap removed.

use super::sanitize::sanitize;

/// The committed text and the sentence-terminated prefix seen last, for one
/// take.
#[derive(Debug, Default)]
pub(crate) struct Commit {
    committed: String,
    stable: Option<String>,
}

/// What one partial changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Update {
    /// The text to show: the committed text plus the uncommitted remainder.
    pub display: String,
    /// Whether this partial committed a prefix, so the audio window moves to
    /// the live edge minus the overlap.
    pub committed: bool,
}

impl Commit {
    /// The text every request is prompted with and every display begins with.
    pub(crate) fn committed(&self) -> &str {
        &self.committed
    }

    /// Takes one engine answer as returned: sanitized, stripped of its overlap
    /// with the committed text, judged for commit, and turned into the display
    /// text.
    pub(crate) fn observe(&mut self, raw: &str) -> Update {
        let sanitized = sanitize(raw);
        let partial = strip_overlap(&self.committed, &sanitized);
        match sentence_prefix(&partial) {
            Some(p) if self.stable.as_deref() == Some(p) => {
                append(&mut self.committed, p);
                self.stable = None;
                let remainder = partial[p.len()..].trim_start();
                Update {
                    display: join(&self.committed, remainder),
                    committed: true,
                }
            }
            Some(p) => {
                self.stable = Some(p.to_string());
                Update {
                    display: join(&self.committed, &partial),
                    committed: false,
                }
            }
            None => {
                self.stable = None;
                Update {
                    display: join(&self.committed, &partial),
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

/// Whether `c` closes a sentence when it directly follows its terminator.
fn is_closing(c: char) -> bool {
    matches!(c, '"' | '\'' | ')' | ']' | '}' | '”' | '’' | '»')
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
/// compared without their sentence punctuation and without case, because a
/// second pass may punctuate or capitalize the same word differently.
/// `partial` is expected sanitized (single spaces, trimmed), so joining what is
/// left with one space returns the same text.
pub(crate) fn strip_overlap(committed: &str, partial: &str) -> String {
    let committed_words: Vec<&str> = committed.split_whitespace().collect();
    let partial_words: Vec<&str> = partial.split_whitespace().collect();
    let most = committed_words.len().min(partial_words.len());
    for k in (1..=most).rev() {
        let tail = &committed_words[committed_words.len() - k..];
        let head = &partial_words[..k];
        let same = tail
            .iter()
            .zip(head)
            .all(|(a, b)| word_core(a) == word_core(b));
        if same {
            return partial_words[k..].join(" ");
        }
    }
    partial_words.join(" ")
}

/// A word without the sentence punctuation at its ends, lower-cased.
fn word_core(word: &str) -> String {
    word.trim_matches(|c: char| matches!(c, '.' | '?' | '!' | ',' | ';' | ':'))
        .to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_overlap_words_are_stripped_from_the_beginning_of_a_partial() {
        // P4: the last k words of the committed text, repeated at the start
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
        // F2: the commit ends in punctuation; a partial repeating those words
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
        // P9, the differing half: the first partial sets the prefix, the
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
        // P9, the identical half.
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
    fn committed_text_only_ever_grows_at_its_end() {
        // P3: successive committed values form a chain of prefixes.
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
        // P5 through the commit state: control characters never reach the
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
}
