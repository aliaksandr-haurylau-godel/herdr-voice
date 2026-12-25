//! The deterministic sentence-case pass that runs when no rewrite engine
//! produced the text. A pure function of the transcript: no configuration, no
//! clock, no I/O (`docs/design.md`, section 4 "Rewrite").

/// Sentence-cases `text`.
///
/// When the text starts with a plain lowercase word (after leading whitespace
/// and opening quotes or brackets), or the text after a sentence terminator
/// (`.`, `?` or `!`, with any closing quotes or brackets and whitespace after
/// it) starts with one, its first letter is uppercased. A leading token that is
/// not a plain word (an interior capital, a digit or a connector, as in
/// `iPhone`, `2nd`, `github.com/foo` or `http://`) is left alone, and no later
/// word in that sentence is raised. A `:` is a connector only when the
/// character directly after it is not whitespace and not an opening, closing or
/// terminator character: `http://`, `tel:+123` and `c:\x` stay one token, while
/// a `:` followed by whitespace or at the end of the text is punctuation and
/// the word ends before it (`hello:` becomes `Hello:`, `hello: world` becomes
/// `Hello: world`). A standalone lowercase `i` becomes `I`, so `i've`, `i'll`,
/// `i'm` and `i'd` become `I've`, `I'll`, `I'm` and `I'd`; a single-letter `i`
/// inside a flag, path, dotted name or identifier (`-i`, `i/o`, `foo.i`, `.i`,
/// `i.example.com`) is not standalone. Nothing else changes, and text that
/// already carries its casing comes back unchanged.
pub(crate) fn sentence_case(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    let mut at_sentence_start = true;
    let mut after_terminator = false;

    while i < chars.len() {
        let c = chars[i];
        if c == 'i' && is_standalone(&chars, i) {
            out.push('I');
            at_sentence_start = false;
            after_terminator = false;
            i += 1;
            continue;
        }
        if at_sentence_start {
            if c.is_whitespace() || is_opening(c) {
                out.push(c);
                i += 1;
                continue;
            }
            let end = word_end(&chars, i);
            if is_plain_word(&chars[i..end]) {
                out.extend(c.to_uppercase());
                after_terminator = false;
            } else {
                out.push(c);
                after_terminator = is_terminator(c);
            }
            at_sentence_start = false;
            i += 1;
            continue;
        }
        out.push(c);
        if after_terminator {
            if c.is_whitespace() {
                at_sentence_start = true;
                after_terminator = false;
            } else if !is_terminator(c) && !is_closing(c) {
                after_terminator = false;
            }
        } else if is_terminator(c) {
            after_terminator = true;
        }
        i += 1;
    }
    out
}

fn is_standalone(chars: &[char], i: usize) -> bool {
    let before = i == 0 || (is_boundary(chars[i - 1]) && chars[i - 1] != '.');
    let after = i + 1 >= chars.len()
        || (is_boundary(chars[i + 1])
            && !(chars[i + 1] == '.' && chars.get(i + 2).is_some_and(|c| c.is_alphanumeric())));
    before && after
}

/// Anything but a joiner that keeps `i` inside a token: a flag (`-i`), a path
/// (`i/o`, `github.com/i`), an identifier (`foo-i`, `i-th`) or an address (`@i`).
fn is_boundary(c: char) -> bool {
    !c.is_alphanumeric() && !matches!(c, '-' | '/' | '\\' | '@' | '_' | ':' | '+' | '#')
}

fn is_terminator(c: char) -> bool {
    matches!(c, '.' | '?' | '!')
}

pub(crate) fn is_opening(c: char) -> bool {
    matches!(
        c,
        '"' | '\'' | '(' | '[' | '{' | '`' | '\u{00AB}' | '\u{2018}' | '\u{201C}' | '\u{2039}'
    )
}

pub(crate) fn is_closing(c: char) -> bool {
    matches!(
        c,
        '"' | '\'' | ')' | ']' | '}' | '`' | '\u{00BB}' | '\u{2019}' | '\u{201D}' | '\u{203A}'
    )
}

/// Apostrophes and hyphens join a word without making it an identifier.
fn is_inner(c: char) -> bool {
    matches!(c, '\'' | '\u{2019}' | '-')
}

/// Punctuation an identifier or URL carries inside it. Kept out of a plain
/// word so `github.com/foo` is not read as a lowercase word with a first
/// letter to raise, while a trailing full stop stays outside the word.
fn is_connector(c: char) -> bool {
    matches!(c, '.' | '/' | '\\' | '@' | '_' | ':' | '+' | '#')
}

fn word_end(chars: &[char], start: usize) -> usize {
    let mut end = start;
    while end < chars.len() {
        let c = chars[end];
        if c.is_alphanumeric() || is_inner(c) || (is_connector(c) && continues_after(chars, end)) {
            end += 1;
        } else {
            break;
        }
    }
    end
}

/// A connector joins the token when the character after it is not whitespace
/// and not an opening, closing or terminator character: so `http://example.com`,
/// `tel:+123` and `c:\x` are one token, while the full stop of `first. "second"`
/// ends the word and a `:` followed by whitespace or at the end of the text is
/// punctuation, ending the word before it (`hello:`).
fn continues_after(chars: &[char], end: usize) -> bool {
    chars.get(end + 1).is_some_and(|&next| {
        !next.is_whitespace() && !is_opening(next) && !is_closing(next) && !is_terminator(next)
    })
}

/// Only a token that is a word of lowercase letters joined by apostrophes or
/// hyphens is raised. An uppercase letter inside (`iPhone`) or a connector
/// (`github.com`, `http:/`) marks a name or identifier the pass must leave
/// alone.
fn is_plain_word(word: &[char]) -> bool {
    let Some(first) = word.first() else {
        return false;
    };
    if !first.is_alphabetic() || !first.is_lowercase() {
        return false;
    }
    word.iter()
        .all(|c| (c.is_alphabetic() && c.is_lowercase()) || is_inner(*c))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The signature admits no configuration, runtime or clock argument and the
    /// pass is deterministic. Purity in the larger sense (no I/O and no clock
    /// read inside) is a residual no behavioural test observes; it is checked
    /// by reading the module.
    #[test]
    fn the_pass_takes_only_the_transcript_and_is_deterministic() {
        let pass: fn(&str) -> String = sentence_case;
        assert_eq!(pass("i think so"), "I think so");
        assert_eq!(pass("i think so"), pass("i think so"));
    }

    #[test]
    fn an_empty_or_letterless_text_comes_back_as_it_went_in() {
        for text in ["", " ", "...", "123 456", "?!"] {
            assert_eq!(sentence_case(text), text, "{text:?}");
        }
    }

    #[test]
    fn a_terminator_inside_a_word_does_not_start_a_sentence() {
        assert_eq!(
            sentence_case("check HTTP/2 and github.com/foo"),
            "Check HTTP/2 and github.com/foo"
        );
    }

    #[test]
    fn closing_quotes_and_brackets_before_the_whitespace_do_not_hide_the_next_sentence() {
        assert_eq!(
            sentence_case("He said \"hi.\" then left."),
            "He said \"hi.\" Then left."
        );
        assert_eq!(sentence_case("first.) second"), "First.) Second");
        assert_eq!(sentence_case("first... second"), "First... Second");
        assert_eq!(sentence_case("first.\nsecond"), "First.\nSecond");
    }

    #[test]
    fn enough_whitespace_or_an_opening_quote_still_starts_the_next_sentence() {
        assert_eq!(sentence_case("first.  second"), "First.  Second");
        assert_eq!(sentence_case("first. \"second\""), "First. \"Second\"");
        assert_eq!(sentence_case("(hello) world"), "(Hello) world");
    }

    #[test]
    fn every_contraction_of_i_is_raised_and_nothing_else_is() {
        for (input, expected) in [
            ("i've", "I've"),
            ("i'll", "I'll"),
            ("i'm", "I'm"),
            ("i'd", "I'd"),
            ("i", "I"),
            ("i think so", "I think so"),
            ("iPhone", "iPhone"),
            ("i18n", "i18n"),
        ] {
            assert_eq!(sentence_case(input), expected, "{input:?}");
        }
    }

    #[test]
    fn a_url_at_a_sentence_start_keeps_its_scheme() {
        for text in [
            "http://example.com",
            "https://example.com/path?q=1",
            "file:///tmp/x",
            "tel:+123",
            "http://",
            "https://",
            "file://",
            "file:// /tmp",
        ] {
            assert_eq!(sentence_case(text), text, "{text:?}");
        }
        assert_eq!(
            sentence_case("first. http://example.com"),
            "First. http://example.com"
        );
        assert_eq!(
            sentence_case("First. http://example.com"),
            "First. http://example.com"
        );
    }

    #[test]
    fn a_colon_followed_by_whitespace_or_end_of_text_is_punctuation() {
        for (input, expected) in [
            ("hello:", "Hello:"),
            ("i:", "I:"),
            ("details:", "Details:"),
            ("first. hello:", "First. Hello:"),
            ("hello: world", "Hello: world"),
            ("http: example.com", "Http: example.com"),
            ("tel:", "Tel:"),
        ] {
            assert_eq!(sentence_case(input), expected, "{input:?}");
        }
    }

    #[test]
    fn a_single_letter_i_inside_a_flag_path_or_identifier_is_not_standalone() {
        for text in ["-i", "i/o", "github.com/i", "@i"] {
            assert_eq!(sentence_case(text), text, "{text:?}");
        }
        assert_eq!(sentence_case("foo-i"), "Foo-i");
        assert_eq!(sentence_case("say foo-i"), "Say foo-i");
        assert_eq!(sentence_case("say i-th"), "Say i-th");
        assert_eq!(sentence_case("run git add -i"), "Run git add -i");
        assert_eq!(sentence_case("and i."), "And I.");
        assert_eq!(sentence_case("foo.i"), "foo.i");
        assert_eq!(sentence_case("visit i.example.com"), "Visit i.example.com");
        assert_eq!(sentence_case("example.i"), "example.i");
        assert_eq!(sentence_case("Visit foo.i here"), "Visit foo.i here");
        assert_eq!(sentence_case("i.e. this is it"), "i.e. This is it");
        assert_eq!(sentence_case("x. i"), "X. I");
        assert_eq!(sentence_case(".i"), ".i");
        assert_eq!(sentence_case("x .i"), "X .i");
        assert_eq!(sentence_case("(.i)"), "(.i)");
    }

    #[test]
    fn a_leading_token_that_is_not_a_plain_word_is_left_alone() {
        for text in [
            "- hello",
            "123 hello",
            ".hello",
            "foo.bar is here",
            "first.second",
        ] {
            assert_eq!(sentence_case(text), text, "{text:?}");
        }
    }
}
