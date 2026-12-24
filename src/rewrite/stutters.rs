//! The deterministic stutter correction that runs before any rewrite engine and
//! before the spoken-quote and sentence-case passes. A pure function of the
//! transcript: no configuration, no clock, no I/O.
//!
//! A start that is said again directly after it is deleted: the first copy goes
//! and the last copy stays with its own punctuation. Every word of the deleted
//! copy is said again in the same order in the kept one, with at most a few
//! words added, and filler words between the two copies go with the deleted
//! copy. A single word goes only when it is a closed-class word that cannot end
//! a clause (`her` and `his` never go alone, and neither does a capital `A`);
//! a phrase goes only when it starts with a closed-class word or ends in an
//! article or possessive. Without punctuation between the copies only a single
//! article or possessive goes, because a phrase said twice in one breath can
//! be nested (`a friend of a friend of mine`, `a pointer to a pointer to a
//! struct`). Between the words inside either copy stands only space, never
//! punctuation. A phrase of two or more words said three or more times in a
//! row stays as spoken, and so does a repeat whose only added words are
//! intensifiers. A second version that added a word and is followed by a comma
//! is a list item, so both stay. A sentence end is no break-off, and neither is
//! a colon or a semicolon. When the first copy began with a capital and the kept
//! word is lowercase, the kept word gets the capital.
//!
//! A word is a whole piece of text between spaces with only sentence
//! punctuation or quote marks taken off its edges; a piece holding anything
//! else (a slash, a dot inside, a leading hyphen, `@`, `_`, a digit) or
//! starting with anything but a quote mark or an ellipsis (`.env`, `:a`) is
//! never part of a correction. Two words are the same when they are spelled
//! alike, or differ only in the capital of the first letter where the capital
//! one starts a sentence: at the start of the text or after a sentence end. The
//! letter `A` is never the article `a`. A filler word keeps its place as a
//! filler with a sentence capital.
//!
//! A missed correction costs a retype and a wrong one loses words, so every
//! guard refuses when in doubt. Non-ASCII words are left as spoken.

/// A start is at most this many words.
const MAX_START_WORDS: usize = 8;

/// The kept copy may add at most this many words the deleted start lacked.
const MAX_ADDED_WORDS: usize = 2;

/// Filler words that may sit between two copies and go with the deleted one.
const FILLERS: &[&str] = &["uh", "um", "uhm", "er", "erm"];

/// Articles and possessives: a phrase that ends in one was broken off.
const ARTICLES_AND_POSSESSIVES: &[&str] = &[
    "a", "an", "the", "my", "your", "his", "her", "its", "our", "their",
];

/// Articles and possessives that may go as a single word, with or without
/// punctuation between the copies. `her` and `his` never go alone: both can end
/// a clause.
const SINGLE_ARTICLES_AND_POSSESSIVES: &[&str] =
    &["a", "an", "the", "my", "your", "its", "our", "their"];

/// Closed-class words that may go as a single word when punctuation separates
/// the copies, beside the articles and possessives.
const SINGLE_CONNECTORS: &[&str] = &["if", "and", "but", "or", "i", "we", "they", "he", "she"];

/// Negated auxiliaries: closed-class single words that cannot end a clause.
const NEGATED_AUXILIARIES: &[&str] = &[
    "ain't",
    "aren't",
    "can't",
    "cannot",
    "couldn't",
    "didn't",
    "doesn't",
    "don't",
    "hadn't",
    "hasn't",
    "haven't",
    "isn't",
    "mustn't",
    "needn't",
    "oughtn't",
    "shan't",
    "shouldn't",
    "wasn't",
    "weren't",
    "won't",
    "wouldn't",
];

/// Words a phrase may start with: determiners, pronouns, prepositions,
/// conjunctions, auxiliaries and question words.
const CLOSED_CLASS_START: &[&str] = &[
    "this",
    "that",
    "these",
    "those",
    "some",
    "any",
    "no",
    "every",
    "each",
    "all",
    "both",
    "either",
    "neither",
    "i",
    "me",
    "mine",
    "you",
    "yours",
    "he",
    "him",
    "she",
    "hers",
    "it",
    "we",
    "us",
    "ours",
    "they",
    "them",
    "theirs",
    "of",
    "to",
    "in",
    "on",
    "at",
    "by",
    "for",
    "from",
    "with",
    "without",
    "about",
    "above",
    "across",
    "after",
    "against",
    "along",
    "among",
    "around",
    "before",
    "behind",
    "below",
    "beneath",
    "beside",
    "between",
    "beyond",
    "during",
    "except",
    "inside",
    "into",
    "near",
    "off",
    "onto",
    "outside",
    "over",
    "past",
    "per",
    "through",
    "throughout",
    "toward",
    "towards",
    "under",
    "underneath",
    "up",
    "upon",
    "via",
    "within",
    "not",
    "and",
    "but",
    "or",
    "nor",
    "so",
    "yet",
    "if",
    "because",
    "although",
    "though",
    "while",
    "whereas",
    "unless",
    "since",
    "until",
    "till",
    "whether",
    "when",
    "where",
    "as",
    "than",
    "am",
    "is",
    "are",
    "was",
    "were",
    "be",
    "been",
    "being",
    "have",
    "has",
    "had",
    "having",
    "do",
    "does",
    "did",
    "doing",
    "done",
    "will",
    "would",
    "shall",
    "should",
    "can",
    "could",
    "may",
    "might",
    "must",
    "ought",
    "need",
    "dare",
    "what",
    "which",
    "who",
    "whom",
    "whose",
    "why",
    "how",
    "there",
    "here",
];

/// Intensifiers: when every added word is one of these, the first version stays,
/// because the repeat only strengthens what was said on purpose.
const INTENSIFIERS: &[&str] = &[
    "really",
    "very",
    "so",
    "super",
    "actually",
    "even",
    "pretty",
    "much",
    "quite",
    "too",
    "totally",
    "absolutely",
    "completely",
    "truly",
    "extremely",
    "incredibly",
    "genuinely",
    "simply",
    "literally",
    "utterly",
    "deeply",
    "highly",
    "rather",
];

/// The spans a correction deletes and the kept words whose first letter rises.
struct Plan {
    deletions: Vec<(usize, usize)>,
    capitals: Vec<usize>,
}

fn plan(chars: &[char], tokens: &[Token]) -> Plan {
    let mut deletions: Vec<(usize, usize)> = Vec::new();
    let mut capitals: Vec<usize> = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        match collapse_at(chars, tokens, i) {
            Step::Collapse { kept } => {
                deletions.push((tokens[i].start, tokens[kept].start));
                let first_starts_capital =
                    chars[tokens[i].start].is_uppercase() || capitals.contains(&tokens[i].start);
                if first_starts_capital && chars[tokens[kept].start].is_lowercase() {
                    capitals.push(tokens[kept].start);
                }
                i = kept;
            }
            Step::Skip { end } => i = end,
            Step::None => i += 1,
        }
    }
    Plan {
        deletions,
        capitals,
    }
}

/// Corrects a break-off and restart in `text`.
pub(crate) fn stutters(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let tokens = tokenize(&chars);
    if tokens.len() < 2 {
        return text.to_string();
    }
    let plan = plan(&chars, &tokens);
    if plan.deletions.is_empty() {
        return text.to_string();
    }

    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    let mut d = 0;
    let mut c = 0;
    while i < chars.len() {
        if d < plan.deletions.len() && i == plan.deletions[d].0 {
            i = plan.deletions[d].1;
            d += 1;
            continue;
        }
        while c < plan.capitals.len() && plan.capitals[c] < i {
            c += 1;
        }
        if c < plan.capitals.len() && plan.capitals[c] == i {
            c += 1;
            out.push(chars[i].to_ascii_uppercase());
        } else {
            out.push(chars[i]);
        }
        i += 1;
    }
    out
}

enum Step {
    Collapse { kept: usize },
    Skip { end: usize },
    None,
}

struct Token {
    /// Character index of the first character.
    start: usize,
    /// Character index one past the last character.
    end: usize,
    raw: String,
    lower: String,
    ascii: bool,
    /// Whether the word starts a sentence: it is the first word of the text or
    /// a sentence end lies before it.
    sentence_start: bool,
}

/// A word is a whole piece of text between spaces with only sentence
/// punctuation or quote marks taken off its edges; a piece that starts with
/// anything but a quote mark or an ellipsis (`.env`, `:a`) is a name.
fn tokenize(chars: &[char]) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i].is_whitespace() {
            i += 1;
            continue;
        }
        let piece_start = i;
        while i < chars.len() && !chars[i].is_whitespace() {
            i += 1;
        }
        let mut start = piece_start;
        let mut end = i;
        while start < end && is_edge_punctuation(chars[start]) {
            start += 1;
        }
        while end > start && is_edge_punctuation(chars[end - 1]) {
            end -= 1;
        }
        if start == end
            || !may_lead_a_word(&chars[piece_start..start])
            || !is_word_piece(&chars[start..end])
        {
            continue;
        }
        let slice = &chars[start..end];
        tokens.push(Token {
            start,
            end,
            raw: slice.iter().collect(),
            lower: slice.iter().map(|c| c.to_ascii_lowercase()).collect(),
            ascii: slice.iter().all(|c| c.is_ascii()),
            sentence_start: false,
        });
    }
    if let Some(first) = tokens.first_mut() {
        // A piece that is no word (`.NET`, `5`) may stand before it.
        first.sentence_start = may_lead_a_text(&chars[..first.start]);
    }
    for k in 1..tokens.len() {
        let prev_end = tokens[k - 1].end;
        let start = tokens[k].start;
        let sentence_end = gap_ends_sentence(&chars[prev_end..start]);
        tokens[k].sentence_start = sentence_end;
    }
    tokens
}

/// Sentence punctuation and quote marks that may sit on the edges of a piece
/// without making it part of a word.
fn is_edge_punctuation(c: char) -> bool {
    matches!(c, '.' | ',' | '!' | '?' | ':' | ';' | '\u{2026}') || is_quote_mark(c)
}

/// Quote marks and an ellipsis may stand directly before a word; a single dot,
/// a colon or any other mark there belongs to a name.
fn may_lead_a_word(lead: &[char]) -> bool {
    let dots = lead.iter().filter(|&&c| c == '.').count();
    dots != 1
        && lead
            .iter()
            .all(|&c| matches!(c, '.' | '\u{2026}') || is_quote_mark(c))
}

/// Whether nothing but space, quote marks and an ellipsis stands before the
/// first word.
fn may_lead_a_text(before: &[char]) -> bool {
    before
        .iter()
        .all(|&c| c.is_whitespace() || matches!(c, '.' | '\u{2026}') || is_quote_mark(c))
}

fn is_quote_mark(c: char) -> bool {
    matches!(
        c,
        '"' | '\''
            | '\u{2018}'
            | '\u{2019}'
            | '\u{201C}'
            | '\u{201D}'
            | '\u{00AB}'
            | '\u{00BB}'
            | '`'
    )
}

/// A piece holds a word when it is letters with optional inner apostrophes or
/// hyphens; a digit, `/`, `.`, `@`, `_` or a leading or trailing hyphen makes
/// the piece no part of a correction.
fn is_word_piece(piece: &[char]) -> bool {
    let (Some(&first), Some(&last)) = (piece.first(), piece.last()) else {
        return false;
    };
    is_letter(first) && is_letter(last) && piece.iter().all(|&c| is_letter(c) || is_joiner(c))
}

fn is_letter(c: char) -> bool {
    c.is_alphabetic()
}

/// Apostrophes and hyphens join a word without splitting it.
fn is_joiner(c: char) -> bool {
    matches!(c, '\'' | '\u{2019}' | '-')
}

/// Whether only whitespace lies between the words of one copy.
fn only_space(chars: &[char]) -> bool {
    chars.iter().all(|c| c.is_whitespace())
}

/// Two words are the same when they are spelled alike, or differ only in the
/// capital of the first letter where the capital one starts a sentence. The
/// letter `A` is a word of its own everywhere: it is as likely a label.
fn same_word(a: &Token, b: &Token) -> bool {
    if !a.ascii || !b.ascii || a.lower != b.lower {
        return false;
    }
    if a.raw == b.raw {
        return true;
    }
    if a.lower == "a" {
        return false;
    }
    let (Some(a_first), Some(b_first)) = (a.raw.as_bytes().first(), b.raw.as_bytes().first())
    else {
        return false;
    };
    if a.raw[1..] != b.raw[1..] {
        return false;
    }
    match (a_first.is_ascii_uppercase(), b_first.is_ascii_uppercase()) {
        (true, false) => a.sentence_start,
        (false, true) => b.sentence_start,
        _ => false,
    }
}

fn is_filler(token: &Token) -> bool {
    if !token.ascii || !FILLERS.contains(&token.lower.as_str()) {
        return false;
    }
    if token.raw == token.lower {
        return true;
    }
    // A sentence capital keeps a filler a filler; an all-caps word does not.
    token.sentence_start
        && token
            .raw
            .as_bytes()
            .first()
            .is_some_and(|first| first.is_ascii_uppercase())
        && token.raw[1..] == token.lower[1..]
}

/// Whether the characters between two words are only whitespace or break
/// punctuation, and whether any break punctuation is present. A lone full stop,
/// question mark or exclamation mark is a sentence end, not a break-off, and a
/// colon or a semicolon is no break-off.
fn gap_ok(chars: &[char]) -> Option<bool> {
    let mut has_punct = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
        } else if c == '.' {
            let start = i;
            while i < chars.len() && chars[i] == '.' {
                i += 1;
            }
            if i - start == 1 {
                return None;
            }
            has_punct = true;
        } else if matches!(c, ',' | '-' | '\u{2013}' | '\u{2014}' | '\u{2026}') {
            has_punct = true;
            i += 1;
        } else {
            return None;
        }
    }
    Some(has_punct)
}

/// Whether the text between two words holds a sentence end: a lone full stop,
/// question mark or exclamation mark.
fn gap_ends_sentence(chars: &[char]) -> bool {
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '.' {
            let start = i;
            while i < chars.len() && chars[i] == '.' {
                i += 1;
            }
            if i - start == 1 && chars.get(i).is_none_or(|next| !next.is_alphanumeric()) {
                return true;
            }
        } else if matches!(c, '!' | '?') {
            i += 1;
            while i < chars.len() && matches!(chars[i], '!' | '?') {
                i += 1;
            }
            if chars.get(i).is_none_or(|next| !next.is_alphanumeric()) {
                return true;
            }
        } else {
            i += 1;
        }
    }
    false
}

/// The first non-filler word after `last`, when only allowed punctuation and
/// filler words lie between them. Also reports whether any punctuation lay
/// between.
fn next_copy_start(chars: &[char], tokens: &[Token], last: usize) -> Option<(usize, bool)> {
    let mut k = last + 1;
    let mut has_punct = false;
    loop {
        if k >= tokens.len() {
            return None;
        }
        has_punct |= gap_ok(&chars[tokens[k - 1].end..tokens[k].start])?;
        if is_filler(&tokens[k]) {
            k += 1;
            continue;
        }
        return Some((k, has_punct));
    }
}

struct KeptCopy {
    /// Token index of the first word of the kept copy.
    start: usize,
    /// Token index one past the last matched word of the kept copy.
    end: usize,
    added: Vec<String>,
    has_punct: bool,
}

/// Matches the next copy of `tokens[source_start..source_start + source_len]`
/// directly after `after`: the first word matches exactly, later words may have
/// up to `MAX_ADDED_WORDS` added words before them. Between the words inside
/// either copy stands only space, never punctuation.
fn match_copy(
    chars: &[char],
    tokens: &[Token],
    source_start: usize,
    source_len: usize,
    after: usize,
) -> Option<KeptCopy> {
    for offset in 1..source_len {
        let gap =
            &chars[tokens[source_start + offset - 1].end..tokens[source_start + offset].start];
        if !only_space(gap) {
            return None;
        }
    }
    let (start, has_punct) = next_copy_start(chars, tokens, after)?;
    let mut pos = start;
    let mut added = Vec::new();
    for offset in 0..source_len {
        let wanted = &tokens[source_start + offset];
        if !wanted.ascii {
            return None;
        }
        loop {
            if pos >= tokens.len() {
                return None;
            }
            if pos > start {
                let gap = &chars[tokens[pos - 1].end..tokens[pos].start];
                if !only_space(gap) {
                    return None;
                }
            }
            let token = &tokens[pos];
            if !token.ascii {
                return None;
            }
            if same_word(wanted, token) {
                pos += 1;
                break;
            }
            if offset == 0 || added.len() >= MAX_ADDED_WORDS {
                return None;
            }
            added.push(token.lower.clone());
            pos += 1;
        }
    }
    Some(KeptCopy {
        start,
        end: pos,
        added,
        has_punct,
    })
}

fn single_allowed(word: &str, has_punct: bool) -> bool {
    if SINGLE_ARTICLES_AND_POSSESSIVES.contains(&word) {
        return true;
    }
    has_punct && (SINGLE_CONNECTORS.contains(&word) || NEGATED_AUXILIARIES.contains(&word))
}

fn starts_closed_class(word: &str) -> bool {
    ARTICLES_AND_POSSESSIVES.contains(&word)
        || NEGATED_AUXILIARIES.contains(&word)
        || CLOSED_CLASS_START.contains(&word)
}

/// Without punctuation between the copies a phrase never goes: it can be
/// nested, as in `a pointer to a pointer to a struct`.
fn phrase_allowed(words: &[&str], has_punct: bool) -> bool {
    has_punct
        && (starts_closed_class(words[0])
            || ARTICLES_AND_POSSESSIVES.contains(&words[words.len() - 1]))
}

/// A single word repeated directly after itself, with any punctuation and
/// fillers between copies. Returns the token index of the last copy.
fn single_word_kept(chars: &[char], tokens: &[Token], i: usize) -> Option<(usize, bool)> {
    if !tokens[i].ascii {
        return None;
    }
    let mut kept = i;
    let mut copies = 1;
    let mut has_punct = false;
    loop {
        match next_copy_start(chars, tokens, kept) {
            Some((j, punct)) if same_word(&tokens[i], &tokens[j]) => {
                has_punct |= punct;
                kept = j;
                copies += 1;
            }
            _ => break,
        }
    }
    (copies >= 2).then_some((kept, has_punct))
}

fn count_copies(
    chars: &[char],
    tokens: &[Token],
    i: usize,
    len: usize,
    first: &KeptCopy,
) -> (usize, usize) {
    let mut copies = 2;
    let mut last_end = first.end;
    while let Some(next) = match_copy(chars, tokens, i, len, last_end - 1) {
        copies += 1;
        last_end = next.end;
    }
    (copies, last_end)
}

fn collapse_at(chars: &[char], tokens: &[Token], i: usize) -> Step {
    if let Some((kept, has_punct)) = single_word_kept(chars, tokens, i) {
        // `A, A` is a label said twice, never a repeated article.
        if tokens[i].raw != "A" && single_allowed(&tokens[i].lower, has_punct) {
            return Step::Collapse { kept };
        }
    }

    let max_len = MAX_START_WORDS.min(tokens.len() - i);
    // A phrase of two or more words said three or more times in a row stays
    // as spoken; skip the whole run so no later copy in it is collapsed as a
    // fresh pair.
    for len in 2..=max_len {
        let Some(copy) = match_copy(chars, tokens, i, len, i + len - 1) else {
            continue;
        };
        let (copies, last_end) = count_copies(chars, tokens, i, len, &copy);
        if copies >= 3 {
            return Step::Skip { end: last_end };
        }
    }

    for len in (2..=max_len).rev() {
        let Some(copy) = match_copy(chars, tokens, i, len, i + len - 1) else {
            continue;
        };
        let (copies, last_end) = count_copies(chars, tokens, i, len, &copy);
        if copies >= 3 {
            return Step::Skip { end: last_end };
        }
        let words: Vec<&str> = tokens[i..i + len]
            .iter()
            .map(|t| t.lower.as_str())
            .collect();
        if !phrase_allowed(&words, copy.has_punct) {
            continue;
        }
        if !copy.added.is_empty()
            && copy
                .added
                .iter()
                .all(|w| INTENSIFIERS.contains(&w.as_str()))
        {
            continue;
        }
        // A second version that added a word and is followed by a comma is a
        // list item, not a restart.
        if !copy.added.is_empty() && followed_by_comma(chars, tokens, copy.end) {
            continue;
        }
        return Step::Collapse { kept: copy.start };
    }
    Step::None
}

/// Whether a comma follows the kept copy before the next word that is no
/// filler.
fn followed_by_comma(chars: &[char], tokens: &[Token], copy_end: usize) -> bool {
    let after = tokens[copy_end - 1].end;
    let until = tokens[copy_end..]
        .iter()
        .find(|token| !is_filler(token))
        .map_or(chars.len(), |next| next.start);
    chars[after..until].contains(&',')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_acceptance_table_corrects_each_start() {
        for (input, expected) in [
            (
                "Maybe open the PRs for the changes, for the local changes.",
                "Maybe open the PRs for the local changes.",
            ),
            (
                "The file is in, the file is still in the repo",
                "The file is still in the repo",
            ),
            (
                "Like if, if all caches are off",
                "Like if all caches are off",
            ),
            (
                "Change the background of the, of the model itself",
                "Change the background of the model itself",
            ),
            ("The, the, the header", "The header"),
            ("And the the header", "And the header"),
            (
                "This probably isn't, isn't okay.",
                "This probably isn't okay.",
            ),
            ("Change the, uh, the header", "Change the header"),
            ("of the, um, of the model", "of the model"),
            ("But... But the header", "But the header"),
            ("my — my header", "my header"),
            ("Change the, change the header", "Change the header"),
            (
                "and less words, and less words on the slides",
                "and less words on the slides",
            ),
            // K20's edge: an exact repeat followed by a comma is no list item.
            ("and the, and the header, too", "and the header, too"),
        ] {
            assert_eq!(stutters(input), expected, "{input:?}");
        }
    }

    #[test]
    fn the_unchanged_table_leaves_each_input_alone() {
        for input in [
            "It is very, very good.",
            "No, no, stop.",
            "a major, major issue",
            "I tried it, it works.",
            "I like that, that is good.",
            "what it's for, for example",
            "if you want to, to be fair",
            "log in in the morning",
            "I had had enough.",
            "I know that that is it.",
            "I told you you should.",
            "on and on and on",
            "more and more and more",
            "step by step by step",
            "again and again",
            "Meow, meow, meow.",
            "Be quick, be quick, be quick.",
            "Done. Done.",
            "for the red one, for the blue one",
            "rounded borders, I mean corners",
            "This is the end. This is the end of it.",
            "These are nice, these are really nice.",
            "It was good, it was very good.",
            // K11: her and his can end a clause.
            "I told her, her dog is cute.",
            "I told her her dog is cute.",
            "It's his, his car.",
            // K12: a colon or a semicolon is no break-off.
            "This is the file: the file is big.",
            "Read the log; the log is long.",
            // K13: ER is a word, only a hesitation is a filler.
            "I went to the ER, the wait was long.",
            "the big ER, the big file",
            // K14: the letter A and the article a are two words.
            "Choose option A, a safe default.",
            "I need an A, a B, and a C.",
            // K15: a flag, path, file name or address is one word, never its
            // letters.
            "run it with -i, I think",
            "link libfoo.a, a static library",
            "cd ./the, the file",
            "open http://x/a, a page",
            // K16: the second version never crosses a sentence end.
            "Check the file, the one. File it under docs.",
            // K17: a name with a leading mark is one word.
            "Link .a, a static library.",
            "Use :a, a vim label.",
            ".NET The, the docs",
            // K18: a capital A on its own is never taken for the article.
            "Which one? A, a safe default.",
            "Compare B vs. A, a common pick.",
            "5 A, a high current",
            "Which blood type? A positive, a positive result is rare.",
            // K19: nested, not restarted.
            "He is a friend of a friend of mine.",
            "Find the parent of the parent of the node.",
            "It is a pointer to a pointer to a struct.",
            // K20: a list item added a word and a comma follows it.
            "Update the header, the table header, and the footer.",
            "Check the config, the test config, the docs.",
            "Update the header, the table header um, and the footer.",
            "",
            "hello",
            "one two three",
            "привет мир",
            "Продолжение следует... Продолжение следует...",
            "cd ./a, then --all",
        ] {
            assert_eq!(stutters(input), input, "{input:?}");
        }
    }

    #[test]
    fn the_kept_word_gets_the_first_copys_capital_only_when_it_is_lowercase() {
        for (input, expected) in [
            ("The, the header", "The header"),
            ("the, the header", "the header"),
            ("We, we should go", "We should go"),
            ("we, we should go", "we should go"),
            ("The, the, the red one, the red one", "The red one"),
            ("Finish the, finish the header", "Finish the header"),
            ("Finish the, Finish the header", "Finish the header"),
        ] {
            assert_eq!(stutters(input), expected, "{input:?}");
        }
    }

    #[test]
    fn no_cut_lands_inside_a_multibyte_character() {
        for input in [
            "да, да",
            "café, café",
            "naïve, naïve",
            "🔥, 🔥 header",
            "да the, да the header",
        ] {
            assert_eq!(stutters(input), input, "{input:?}");
        }
        assert_eq!(stutters("the, the привет"), "the привет");
        assert_eq!(stutters("привет the, the world"), "привет the world");
    }

    struct OwnWord {
        start: usize,
        end: usize,
        raw: String,
        lower: String,
    }

    /// Splits text into words for the generated-input check without calling
    /// `tokenize`: whitespace-separated pieces with sentence punctuation and
    /// quote marks taken off their edges. A single leading dot stays part of a
    /// name (`.a`), and the case stays as written.
    fn own_words(chars: &[char]) -> Vec<OwnWord> {
        let mut words = Vec::new();
        let mut i = 0;
        while i < chars.len() {
            if chars[i].is_whitespace() {
                i += 1;
                continue;
            }
            let piece_start = i;
            while i < chars.len() && !chars[i].is_whitespace() {
                i += 1;
            }
            let mut start = piece_start;
            let mut end = i;
            while end > start && own_edge_punctuation(chars[end - 1]) {
                end -= 1;
            }
            while start < end && own_edge_punctuation(chars[start]) {
                if start == piece_start
                    && chars[start] == '.'
                    && start + 1 < end
                    && chars[start + 1].is_alphabetic()
                {
                    break;
                }
                start += 1;
            }
            let slice = &chars[start..end];
            if !slice.iter().any(|c| c.is_alphanumeric()) {
                continue;
            }
            let raw: String = slice.iter().collect();
            words.push(OwnWord {
                start,
                end,
                lower: raw.to_ascii_lowercase(),
                raw,
            });
        }
        words
    }

    fn own_edge_punctuation(c: char) -> bool {
        matches!(
            c,
            '.' | ','
                | '!'
                | '?'
                | ':'
                | ';'
                | '\u{2026}'
                | '"'
                | '\''
                | '\u{2018}'
                | '\u{2019}'
                | '\u{201C}'
                | '\u{201D}'
                | '\u{00AB}'
                | '\u{00BB}'
                | '`'
        )
    }

    fn is_own_filler(word: &OwnWord) -> bool {
        word.raw == word.lower && FILLERS.contains(&word.lower.as_str())
    }

    #[test]
    fn generated_inputs_delete_only_repeated_words_and_fillers() {
        let pool = [
            "the", "if", "and", "we", "for", "of", "to", "file", "local", "okay", "isn't",
            // Flags and paths are never split into words; a name with a leading
            // dot is one word, and one-letter labels and all-caps words carry the
            // capital rule.
            "-i", "--all", "./the", "libfoo.a", ".a", "A", "a", "B", "ER", "OK",
        ];
        let separators = [
            ", ",
            "... ",
            " — ",
            " ",
            ", uh, ",
            ", um, ",
            " uh ",
            " — uh — ",
            ". ",
            "! ",
            "? ",
            ", ER, ",
            ", A, ",
            ", a, ",
            "? A, ",
            ". A, ",
            ", -i, ",
            ", ./the, ",
        ];
        let addable = ["", "really", "local", "still", "very", "the"];
        let suffixes = ["", " header", " model itself", ". The file", "! OK"];
        let mut seed: u64 = 0x5eed;
        let mut next = |limit: usize| -> usize {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((seed >> 33) as usize) % limit
        };
        let mut changed = 0;
        let mut saw_dotted_name = 0;
        let mut saw_sentence_label = 0;
        for _ in 0..6000 {
            let start_len = 1 + next(4);
            let start: Vec<&str> = (0..start_len).map(|_| pool[next(pool.len())]).collect();
            let sep = separators[next(separators.len())];
            let suffix = suffixes[next(suffixes.len())];
            let first = start.join(" ");
            if stutters(&first) != first {
                continue;
            }
            let input = if next(6) == 0 {
                format!("prefix {first}{suffix}")
            } else if next(4) == 0 {
                format!("prefix {first}{sep}{first}{sep}{first}{suffix}")
            } else {
                let mut second: Vec<String> = start.iter().map(|w| w.to_string()).collect();
                let add = addable[next(addable.len())];
                if !add.is_empty() {
                    let at = 1 + next(start.len());
                    second.insert(at, add.to_string());
                }
                let second = second.join(" ");
                if stutters(&second) != second {
                    continue;
                }
                format!("prefix {first}{sep}{second}{suffix}")
            };
            if input.contains(".a") {
                saw_dotted_name += 1;
            }
            if input.contains("? A,") || input.contains(". A,") {
                saw_sentence_label += 1;
            }
            let output = stutters(&input);
            let chars: Vec<char> = input.chars().collect();
            let words = own_words(&chars);
            let out_chars: Vec<char> = output.chars().collect();
            let out_words: Vec<String> = own_words(&out_chars)
                .into_iter()
                .map(|word| word.raw)
                .collect();
            let tokens = tokenize(&chars);
            let edits = plan(&chars, &tokens);
            let mut deleted = vec![false; words.len()];
            for &(start, end) in &edits.deletions {
                for (w, word) in words.iter().enumerate() {
                    if word.start < end && start < word.end {
                        deleted[w] = true;
                    }
                }
            }
            let kept_words: Vec<String> = words
                .iter()
                .enumerate()
                .filter(|(w, _)| !deleted[*w])
                .map(|(_, word)| word.raw.clone())
                .collect();
            if !words.is_empty() {
                assert!(!output.is_empty(), "empty output for {input:?}");
                assert!(!kept_words.is_empty(), "all words deleted: {input:?}");
                assert_eq!(
                    out_words, kept_words,
                    "output words differ from kept words: {input:?} -> {output:?}"
                );
            }
            if !deleted.iter().any(|d| *d) {
                continue;
            }
            changed += 1;
            // A deleted filler sits between two non-filler words, and the word
            // before it is said again after it.
            for (p, word) in words.iter().enumerate() {
                if !deleted[p] || !is_own_filler(word) {
                    continue;
                }
                let previous = (0..p).rev().find(|&q| !is_own_filler(&words[q]));
                let next = (p + 1..words.len()).find(|&q| !is_own_filler(&words[q]));
                assert!(
                    previous.is_some() && next.is_some(),
                    "filler at an edge: {input:?}"
                );
                let before = &words[previous.unwrap()].raw;
                let limit = MAX_START_WORDS + MAX_ADDED_WORDS + 1;
                let repeated = words[p + 1..]
                    .iter()
                    .filter(|word| !is_own_filler(word))
                    .take(limit)
                    .any(|word| word.raw == *before);
                assert!(
                    repeated,
                    "filler not between repeated words: {input:?} -> {output:?}"
                );
            }
            // A deleted non-filler run is a copy said again directly after it.
            let entries: Vec<(String, bool)> = words
                .iter()
                .enumerate()
                .filter(|(_, word)| !is_own_filler(word))
                .map(|(p, word)| (word.raw.clone(), deleted[p]))
                .collect();
            let mut k = 0;
            while k < entries.len() {
                if !entries[k].1 {
                    k += 1;
                    continue;
                }
                let start = k;
                while k < entries.len() && entries[k].1 {
                    k += 1;
                }
                let run: Vec<&str> = entries[start..k].iter().map(|(w, _)| w.as_str()).collect();
                let after: Vec<&str> = entries[k..]
                    .iter()
                    .filter(|(_, d)| !*d)
                    .take(run.len() + MAX_ADDED_WORDS)
                    .map(|(w, _)| w.as_str())
                    .collect();
                let chain =
                    run.iter().all(|w| *w == run[0]) && after.first().is_some_and(|w| *w == run[0]);
                if chain {
                    continue;
                }
                let mut pos = 0;
                for word in &run {
                    while pos < after.len() && after[pos] != *word {
                        pos += 1;
                    }
                    assert!(
                        pos < after.len(),
                        "deleted word not said again directly after: {input:?} -> {output:?}"
                    );
                    pos += 1;
                }
            }
        }
        assert!(changed > 0, "the generator produced no corrected input");
        assert!(
            saw_dotted_name > 0,
            "the generator produced no leading-dot name"
        );
        assert!(
            saw_sentence_label > 0,
            "the generator produced no sentence label"
        );
    }

    #[test]
    fn the_correction_is_idempotent() {
        for input in [
            "Maybe open the PRs for the changes, for the local changes.",
            "The, the, the header",
            "Change the, uh, the header",
            "Write the, the quote hello unquote.",
            "for the red one, for the blue one",
        ] {
            let once = stutters(input);
            assert_eq!(stutters(&once), once, "{input:?}");
        }
    }
}
