//! The deterministic spoken-quote pass that runs when no rewrite engine
//! produced the text. A pure function of the transcript: no configuration, no
//! clock, no I/O.
//!
//! `quote ... unquote`, `quote ... end quote` and a whisper-marked
//! `quote ... quote` become one pair of plain `"` marks. The English command
//! words are matched in any letter case and as whole words only: `quotes`,
//! `quoted`, `unquoted` and a word joined by a hyphen or an apostrophe to
//! another word are not commands, and a command word alone inside its own
//! marks is a mention. A stray `unquote` directly after a closing `"` is
//! deleted, and `quote unquote` with nothing between them is left alone as an
//! idiom.
//!
//! A conversion that would leave two marks in a row or an unpaired mark is
//! left as written: a missed conversion costs a retype, a wrong one loses
//! words.

/// Converts spoken quote commands in `text` into plain quotation marks.
///
/// When `quote` is said twice before the closing word, the nearest one counts.
/// A `quote ... quote` pair converts only when whisper already put its own
/// marks around the middle part; otherwise two ordinary uses of "quote" would
/// swallow the text between them. Commas, colons and spaces next to a removed
/// command word go with it on both sides, except a comma or colon standing
/// before `quote` and belonging to the sentence, which stays. A middle with no
/// letter or digit is no quotation. Whisper writes `...` at a hesitation, so
/// a whole run of `.`, `?`, `!` or `…` directly after the opening command word
/// goes with it, while one after a space starts the quotation, as in
/// `quote .env unquote`. A run directly after the closing word lands behind the
/// closing mark, without its `.` and `…` when the quotation already ends in a
/// sentence terminator, except a run that a following word, path or glob
/// continues directly (a letter, digit, `/`, `\`, `*` or `_`, as in `.env`,
/// `../notes.txt` or `.*`): that run stays part of the word, and a space
/// before it is kept. One pair of plain `"` marks comes out, never two in a
/// row, and whisper's own marks (`"`, `“`, `”`) touching the converted command
/// words or inside the span are replaced by it.
pub(crate) fn spoken_quotes(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let commands = commands(&chars);
    if commands.is_empty() {
        return text.to_string();
    }

    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    let mut pending: Option<Command> = None;
    for command in commands {
        match (command.kind, pending.take()) {
            (Kind::Quote, None) => {
                out.extend(chars[pos..command.start].iter().copied());
                pos = command.start;
                pending = Some(command);
            }
            (Kind::Quote, Some(open)) => match convert(&chars, open, command, &out) {
                Conversion::Done {
                    content,
                    wrap_open,
                    tail,
                    next,
                } => {
                    push_open_mark(&mut out, wrap_open);
                    out.push_str(&content);
                    out.push('"');
                    out.push_str(&tail);
                    pos = next;
                }
                Conversion::NotAQuotation => {
                    out.extend(chars[open.start..command.start].iter().copied());
                    pos = command.start;
                    pending = Some(command);
                }
                Conversion::UnsafeMark => leave_span(&chars, &mut out, open, command, &mut pos),
            },
            (Kind::Unquote | Kind::EndQuote, Some(open)) => {
                match convert(&chars, open, command, &out) {
                    Conversion::Done {
                        content,
                        wrap_open,
                        tail,
                        next,
                    } => {
                        push_open_mark(&mut out, wrap_open);
                        out.push_str(&content);
                        out.push('"');
                        out.push_str(&tail);
                        pos = next;
                    }
                    Conversion::NotAQuotation | Conversion::UnsafeMark => {
                        leave_span(&chars, &mut out, open, command, &mut pos);
                    }
                }
            }
            (Kind::EndQuote, None) => {
                let quote_start = quote_word_start(&chars, command);
                out.extend(chars[pos..quote_start].iter().copied());
                pos = quote_start;
                pending = Some(Command {
                    kind: Kind::Quote,
                    start: quote_start,
                    end: command.end,
                });
            }
            (Kind::Unquote, None) => {
                out.extend(chars[pos..command.start].iter().copied());
                pos = command.start;
                if let Some((kept, ends_terminator)) = closing_mark_trim(&out) {
                    if let Some((tail, next)) =
                        closer_tail(&chars, command.end, ends_terminator, false)
                    {
                        out = format!("{kept}{tail}");
                        pos = next;
                    }
                }
            }
        }
    }
    match pending {
        Some(open) => out.extend(chars[open.start..].iter().copied()),
        None => out.extend(chars[pos..].iter().copied()),
    }
    out
}

enum Conversion {
    Done {
        content: String,
        wrap_open: bool,
        tail: String,
        next: usize,
    },
    NotAQuotation,
    UnsafeMark,
}

/// Attempts to convert the span between `open` and `closer`, consulting `out`
/// only to see whether a whisper mark immediately before the opening word is
/// still present.
fn convert(chars: &[char], open: Command, closer: Command, out: &str) -> Conversion {
    let after_open = &chars[open.end..closer.start];
    let stuck = after_open.iter().take_while(|&&c| is_terminator(c)).count();
    let raw_middle = &after_open[stuck..];
    let middle = trim_edge(raw_middle);
    let content = match closer.kind {
        Kind::Quote => match marked_content(middle) {
            Some(content) => content,
            None => return Conversion::NotAQuotation,
        },
        Kind::Unquote | Kind::EndQuote => {
            let content = strip_marks(middle);
            if !has_letter_or_digit(&content) {
                return Conversion::NotAQuotation;
            }
            content
        }
    };
    let marks_before = out.chars().filter(|&c| is_whisper_mark(c)).count();
    let wrap_open = marks_before % 2 == 1
        && open.start >= 1
        && is_whisper_mark(chars[open.start - 1])
        && (open.start < 2
            || (!is_word_char(chars[open.start - 2]) && !is_whisper_mark(chars[open.start - 2])))
        && out.ends_with(chars[open.start - 1]);
    let marks_replaced =
        raw_middle.iter().filter(|&&c| is_whisper_mark(c)).count() + usize::from(wrap_open);
    let mark_is_open = marks_replaced % 2 == 1;
    let ends_terminator = content.ends_with(is_terminator);
    let Some((tail, next)) = closer_tail(chars, closer.end, ends_terminator, mark_is_open) else {
        return Conversion::UnsafeMark;
    };
    Conversion::Done {
        content,
        wrap_open,
        tail,
        next,
    }
}

fn leave_span(chars: &[char], out: &mut String, open: Command, closer: Command, pos: &mut usize) {
    out.extend(chars[open.start..closer.end].iter().copied());
    *pos = closer.end;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Quote,
    Unquote,
    EndQuote,
}

#[derive(Clone, Copy)]
struct Command {
    kind: Kind,
    start: usize,
    end: usize,
}

fn commands(chars: &[char]) -> Vec<Command> {
    let mut commands = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if !is_word_char(chars[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len() && is_word_char(chars[i]) {
            i += 1;
        }
        if joined_to_word(chars, start, i) {
            continue;
        }
        match lowercase(&chars[start..i]).as_str() {
            "quote" => {
                if !is_mention(chars, start, i) {
                    commands.push(Command {
                        kind: Kind::Quote,
                        start,
                        end: i,
                    });
                }
            }
            "unquote" => {
                if !is_mention(chars, start, i) {
                    commands.push(Command {
                        kind: Kind::Unquote,
                        start,
                        end: i,
                    });
                }
            }
            "end" => {
                let mut j = i;
                while j < chars.len() && chars[j].is_whitespace() {
                    j += 1;
                }
                let word_start = j;
                while j < chars.len() && is_word_char(chars[j]) {
                    j += 1;
                }
                if j > word_start
                    && lowercase(&chars[word_start..j]) == "quote"
                    && !joined_to_word(chars, word_start, j)
                {
                    if !is_mention(chars, start, j) {
                        commands.push(Command {
                            kind: Kind::EndQuote,
                            start,
                            end: j,
                        });
                    }
                    i = j;
                }
            }
            _ => {}
        }
    }
    commands
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn is_joiner(c: char) -> bool {
    matches!(c, '-' | '\'' | '\u{2019}')
}

/// A word joined by a hyphen or an apostrophe to another word is not a command
/// word, so `back-end quote`, `quote's` and `quote-based` stay ordinary text.
fn joined_to_word(chars: &[char], start: usize, end: usize) -> bool {
    let joined_left = start >= 2 && is_joiner(chars[start - 1]) && is_word_char(chars[start - 2]);
    let joined_right = chars.get(end).is_some_and(|&c| is_joiner(c))
        && chars.get(end + 1).is_some_and(|&c| is_word_char(c));
    joined_left || joined_right
}

/// A command word alone inside its own whisper marks is a mention, not a
/// command.
fn is_mention(chars: &[char], start: usize, end: usize) -> bool {
    start > 0
        && is_whisper_mark(chars[start - 1])
        && chars.get(end).is_some_and(|&c| is_whisper_mark(c))
}

/// Where the `quote` word of an `end quote` command begins.
fn quote_word_start(chars: &[char], command: Command) -> usize {
    let mut i = command.start;
    while i < command.end && is_word_char(chars[i]) {
        i += 1;
    }
    while i < command.end && chars[i].is_whitespace() {
        i += 1;
    }
    i
}

fn lowercase(chars: &[char]) -> String {
    chars
        .iter()
        .copied()
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Whitespace, commas and colons whisper leaves beside a command word go with
/// it. Trimming both edges leaves the sentence's own comma or colon before
/// `quote` untouched, because the opener's left side is never rewritten.
fn trim_edge(chars: &[char]) -> &[char] {
    let mut start = 0;
    let mut end = chars.len();
    while start < end && is_edge_char(chars[start]) {
        start += 1;
    }
    while start < end && is_edge_char(chars[end - 1]) {
        end -= 1;
    }
    &chars[start..end]
}

fn is_edge_char(c: char) -> bool {
    c.is_whitespace() || matches!(c, ',' | ':')
}

fn is_terminator(c: char) -> bool {
    matches!(c, '.' | '?' | '!' | '\u{2026}')
}

fn is_whisper_mark(c: char) -> bool {
    matches!(c, '"' | '\u{201c}' | '\u{201d}')
}

/// A `quote ... quote` middle converts only when whisper's own marks wrap it.
fn marked_content(middle: &[char]) -> Option<String> {
    if middle.len() < 2 || !is_whisper_mark(middle[0]) || !is_whisper_mark(middle[middle.len() - 1])
    {
        return None;
    }
    let content = strip_marks(middle);
    if !has_letter_or_digit(&content) {
        return None;
    }
    Some(content)
}

fn has_letter_or_digit(text: &str) -> bool {
    text.chars().any(char::is_alphanumeric)
}

/// Removes whisper's own marks from the converted span and trims punctuation
/// or space left at its edges, so one plain pair of quotes replaces them.
fn strip_marks(chars: &[char]) -> String {
    let stripped: Vec<char> = chars
        .iter()
        .copied()
        .filter(|c| !is_whisper_mark(*c))
        .collect();
    trim_edge(&stripped).iter().copied().collect()
}

fn push_open_mark(out: &mut String, wrap_open: bool) {
    if wrap_open {
        out.pop();
    } else if out.ends_with('"') || out.ends_with('\u{201d}') {
        out.push(' ');
    }
    out.push('"');
}

/// Decides what follows the closing quote mark and where plain text resumes.
/// Returns `None` when a whisper mark cannot be replaced without leaving two
/// marks in a row or an unpaired mark: a mark there closes the converted span
/// only when `mark_is_open`, and otherwise belongs to the text that follows.
/// A terminator run touching the closing word lands behind the closing mark
/// unless a following word, path or glob continues it directly, as in `.env`,
/// `../notes.txt` or `.*`: such a run stays in the text, and a space before it
/// is kept.
fn closer_tail(
    chars: &[char],
    closer_end: usize,
    ends_terminator: bool,
    mark_is_open: bool,
) -> Option<(String, usize)> {
    let mut tail = String::new();
    let mut i = skip_mark(chars, closer_end, mark_is_open)?;
    if chars.get(i).is_some_and(|&c| matches!(c, ',' | ':')) {
        i += 1;
    }
    if !terminator_run_starts_word(chars, i) {
        while let Some(&c) = chars.get(i).filter(|&&c| is_terminator(c)) {
            if !(ends_terminator && matches!(c, '.' | '\u{2026}')) {
                tail.push(c);
            }
            i += 1;
        }
    }
    i = skip_mark(chars, i, mark_is_open)?;
    let space_start = i;
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    let keep_space = i > space_start
        && chars
            .get(i)
            .is_some_and(|&c| !is_terminator(c) || terminator_run_starts_word(chars, i));
    if keep_space {
        tail.push(' ');
    }
    Some((tail, i))
}

/// Consumes one whisper mark at `i` when it may be replaced by the closing
/// mark of the converted span, returning the position after it. Any other
/// mark there cannot be replaced without leaving two marks in a row or an
/// unpaired mark.
fn skip_mark(chars: &[char], i: usize, mark_is_open: bool) -> Option<usize> {
    match mark_run(chars, i) {
        0 => Some(i),
        1 if mark_is_open => Some(i + 1),
        _ => None,
    }
}

/// Whether the terminator run starting at `start` belongs to a word, path or
/// glob such as `.env`, `../notes.txt`, `.\notes.txt` or `.*`: a letter,
/// digit, `/`, `\`, `*` or `_` directly after the run continues it, while a
/// run followed by space, the end or a quote mark is punctuation.
fn terminator_run_starts_word(chars: &[char], start: usize) -> bool {
    let mut end = start;
    while chars.get(end).is_some_and(|&c| is_terminator(c)) {
        end += 1;
    }
    end > start
        && chars
            .get(end)
            .is_some_and(|&c| is_word_char(c) || matches!(c, '/' | '\\' | '*'))
}

fn mark_run(chars: &[char], mut i: usize) -> usize {
    let start = i;
    while i < chars.len() && is_whisper_mark(chars[i]) {
        i += 1;
    }
    i - start
}

/// Finds a closing whisper mark at the end of `out`, ignoring trailing spaces
/// and command punctuation, and returns the text up to and including it and
/// whether the quoted text inside already ends in a sentence terminator.
fn closing_mark_trim(out: &str) -> Option<(&str, bool)> {
    let kept = out.trim_end_matches(is_edge_char);
    let quoted = kept.strip_suffix(['"', '\u{201d}'])?;
    Some((kept, quoted.ends_with(is_terminator)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_request_checks_convert_exactly() {
        for (input, expected) in [
            (
                "Could we do the text as, quote, \"Hello, meow,\" unquote.",
                "Could we do the text as, \"Hello, meow\".",
            ),
            (
                "Could we do the text as, quote, hello, meow, unquote.",
                "Could we do the text as, \"hello, meow\".",
            ),
            (
                "This is a quoting test. Quote: \"Hello there.\" Quote:",
                "This is a quoting test. \"Hello there.\"",
            ),
            (
                "\"Hello there\" Quote \"I like you\" Unquote",
                "\"Hello there\" \"I like you\"",
            ),
            (
                "Do the \"to be compacted\" in quotes, but instead say \"to be compacted again\" unquote.",
                "Do the \"to be compacted\" in quotes, but instead say \"to be compacted again\".",
            ),
            (
                "Get a quote from them, then write quote hello meow end quote.",
                "Get a quote from them, then write \"hello meow\".",
            ),
            (
                "Name it, quote, try again?, unquote, please.",
                "Name it, \"try again?\" please.",
            ),
            ("Get a quote from them.", "Get a quote from them."),
            (
                "Get a quote from them and a quote from us.",
                "Get a quote from them and a quote from us.",
            ),
            ("That was the quote unquote fix.", "That was the quote unquote fix."),
            ("Put it in quotes.", "Put it in quotes."),
            (
                "That was the quote-unquote fix.",
                "That was the quote-unquote fix.",
            ),
            (
                "That was the quote. Unquote fix.",
                "That was the quote. Unquote fix.",
            ),
            (
                "Don't quote me on the back-end quote.",
                "Don't quote me on the back-end quote.",
            ),
            (
                "He said quote the quote's fine unquote.",
                "He said \"the quote's fine\".",
            ),
            (
                "Type \"unquote\" in the box.",
                "Type \"unquote\" in the box.",
            ),
            (
                "Replace \"unquote\" with \"end quote\".",
                "Replace \"unquote\" with \"end quote\".",
            ),
            (
                "The words \"quote\" and \"unquote\" are commands.",
                "The words \"quote\" and \"unquote\" are commands.",
            ),
            (
                "The word \"quote\" and the word \"quote\" is repeated.",
                "The word \"quote\" and the word \"quote\" is repeated.",
            ),
            ("\"quote hello unquote\"", "\"hello\""),
            ("Say \"quote hello unquote\".", "Say \"hello\"."),
            (
                "He said, \"quote hello meow unquote.\"",
                "He said, \"hello meow\".",
            ),
            (
                "He said, \u{201c}quote hello meow unquote.\u{201d}",
                "He said, \"hello meow\".",
            ),
            (
                "He said \"quote hello\" unquote.",
                "He said \"hello\".",
            ),
            ("Quote \"hello meow unquote\".", "\"hello meow\"."),
            ("Quote. Hello, meow. Unquote.", "\"Hello, meow.\""),
            (
                "At the end quote hello unquote.",
                "At the end \"hello\".",
            ),
            ("Quote... hello unquote.", "\"hello\"."),
            ("Write quote? hello unquote", "Write \"hello\""),
            (
                "Quote... Hello, meow... Unquote...",
                "\"Hello, meow...\"",
            ),
            (
                "Quote\u{2026} Hello, meow\u{2026} Unquote\u{2026}",
                "\"Hello, meow\u{2026}\"",
            ),
            ("quote .env unquote", "\".env\""),
            (
                "He said: quote hello unquote!",
                "He said: \"hello\"!",
            ),
            ("say quote hello unquote...", "say \"hello\"..."),
            ("Say \"quote hello unquote...\"", "Say \"hello\"..."),
            ("quote hello unquote .env", "\"hello\" .env"),
            (
                "open quote hello unquote ../notes.txt",
                "open \"hello\" ../notes.txt",
            ),
            ("say \"hello\" unquote .env", "say \"hello\" .env"),
            ("quote hello unquote . Next", "\"hello\". Next"),
            ("quote hello unquote ?", "\"hello\"?"),
            ("quote hello unquote ...", "\"hello\"..."),
        ] {
            assert_eq!(spoken_quotes(input), expected, "{input:?}");
        }
    }

    #[test]
    fn the_nearest_quote_before_the_closing_word_counts() {
        assert_eq!(
            spoken_quotes("say quote one, quote two unquote"),
            "say quote one, \"two\""
        );
    }

    #[test]
    fn commands_match_any_letter_case_but_only_as_whole_words() {
        assert_eq!(
            spoken_quotes("Say QUOTE hello meow END QUOTE."),
            "Say \"hello meow\"."
        );
        assert_eq!(
            spoken_quotes("say Quote hello meow Unquote."),
            "say \"hello meow\"."
        );
        for text in [
            "Say quotes hello unquotes.",
            "Say quoted hello unquoted.",
            "Say QUOTES hello UNQUOTED.",
        ] {
            assert_eq!(spoken_quotes(text), text, "{text:?}");
        }
    }

    #[test]
    fn whisper_marks_inside_the_converted_span_become_one_plain_pair() {
        assert_eq!(
            spoken_quotes("say quote \u{201c}hello\u{201d} unquote"),
            "say \"hello\""
        );
        assert_eq!(spoken_quotes("Quote \"hello\" Quote"), "\"hello\"");
    }

    #[test]
    fn a_quote_pair_without_whisper_marks_stays_as_written() {
        assert_eq!(
            spoken_quotes("This is a quote test. Quote hello there Quote"),
            "This is a quote test. Quote hello there Quote"
        );
    }

    #[test]
    fn punctuation_and_spacing_next_to_commands_leave_no_stray_space() {
        assert_eq!(
            spoken_quotes("Write: quote, hello unquote, please."),
            "Write: \"hello\" please."
        );
        assert_eq!(
            spoken_quotes("Write quote hello unquote. Next"),
            "Write \"hello\". Next"
        );
        assert_eq!(
            spoken_quotes("\"one\"Quote \"two\" Unquote"),
            "\"one\" \"two\""
        );
    }

    #[test]
    fn a_stray_unquote_follows_only_a_closing_mark_to_be_deleted() {
        assert_eq!(spoken_quotes("say \"hello\" unquote."), "say \"hello\".");
        assert_eq!(spoken_quotes("say unquote hello."), "say unquote hello.");
    }

    #[test]
    fn text_without_commands_is_unchanged() {
        for text in ["", " ", "hello world", "no commands here?"] {
            assert_eq!(spoken_quotes(text), text, "{text:?}");
        }
    }
}
