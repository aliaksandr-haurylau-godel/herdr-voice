//! What a preview answer may show: one line of plain text.
//!
//! The endpoint returns whatever the model emitted, newlines and control
//! characters included; the display is one line in the pane's input box, so
//! every control character and whitespace run becomes a single space and the
//! ends are trimmed.

/// The partial in the shape the display takes: control characters and
/// whitespace runs become one space, and leading and trailing whitespace goes.
pub(crate) fn sanitize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for c in text.chars() {
        if c.is_control() || c.is_whitespace() {
            pending_space = !out.is_empty();
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_characters_and_whitespace_runs_become_single_spaces() {
        // P5: newlines, tabs, carriage returns and other control characters
        // all reach the display as one space, with runs collapsed and ends
        // trimmed.
        assert_eq!(sanitize("\thello\tworld\r\n"), "hello world");
        assert_eq!(sanitize("hello\n\nworld"), "hello world");
        assert_eq!(sanitize("one\r\ntwo\tthree"), "one two three");
        assert_eq!(sanitize("\u{7}bell\u{1}inside"), "bell inside");
        assert_eq!(sanitize("  spaced \t out  "), "spaced out");
        assert_eq!(sanitize("\u{0}\u{1}\u{1f}"), "");
        assert_eq!(sanitize(""), "");
        assert_eq!(sanitize("   \n\t "), "");
    }

    #[test]
    fn ordinary_text_is_untouched() {
        assert_eq!(
            sanitize("spawn worker tasks in parallel."),
            "spawn worker tasks in parallel."
        );
        assert_eq!(sanitize("one two"), "one two");
        assert_eq!(sanitize("привет мир"), "привет мир");
        assert_eq!(sanitize("x=1, y=2"), "x=1, y=2");
    }
}
