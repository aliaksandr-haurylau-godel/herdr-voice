//! What an agent's input box shows, read out of `herdr pane read`, and the
//! comparison of it with the text the live preview typed there.
//!
//! Whitespace never decides a comparison: the box hides it at the end of a line
//! and a person may add or drop it. What stands in the box is counted. A preview
//! is always given with its letters composed.

use icu_normalizer::ComposingNormalizerBorrowed;
use unicode_width::UnicodeWidthStr;

/// So many characters in a row of a preview prove that some of it is left.
const TELLING: usize = 24;

/// The columns of a frame line that no text reaches: the prompt character and
/// its space, and two at the right edge (measured 2026-12-28, Claude Code
/// 2.1.358).
const MARGIN: usize = 4;

/// An input box as its lines show it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InputBox {
    /// The lines, each on one of its own. The box shows neither the spaces at
    /// the end of a line nor why the next one begins.
    pub(crate) text: String,
    /// Its beginning is out of sight.
    pub(crate) scrolled: bool,
    /// The columns of a line.
    pub(crate) width: usize,
    /// What follows right behind `text`, when that is a part of the box.
    next: String,
}

impl InputBox {
    /// The input box in a pane's recent lines, or `None` when they show none.
    pub(crate) fn find(raw: &str) -> Option<Self> {
        let lines: Vec<&str> = raw.lines().map(str::trim_end).collect();
        let bottom = lines
            .iter()
            .rposition(|line| !line.is_empty() && line.chars().all(|c| c == '─'))?;
        let (above, below) = (&lines[..bottom], &lines[bottom + 1..]);
        if below
            .iter()
            .any(|line| !line.is_empty() && !line.starts_with("  "))
        {
            return None;
        }
        let top = above
            .iter()
            .rposition(|line| line.starts_with('─') && line.ends_with('─'));
        let more = top.is_none_or(|at| above[at].contains('↑'));
        let mut rows = above[top.map_or(0, |at| at + 1)..].iter();
        let first = rows.next()?;
        let prompt = first.strip_prefix('❯');
        let mut shown = vec![match prompt {
            Some(rest) => rest.strip_prefix(['\u{a0}', ' ']).unwrap_or(rest),
            None if more => indented(first)?,
            None => return None,
        }];
        for row in rows {
            shown.push(indented(row)?);
        }
        Some(Self {
            text: composed(&shown.join("\n")),
            scrolled: prompt.is_none(),
            width: lines[bottom].chars().count().saturating_sub(MARGIN),
            next: String::new(),
        })
    }

    /// Whether the box shows `typed`, a part of a final text, at its end or
    /// ahead of `behind`.
    pub(crate) fn shows(&self, typed: &str, behind: &str) -> bool {
        let (shown, typed) = (bare(&self.text), bare(typed));
        let shown = shown.strip_suffix(bare(behind).as_str()).unwrap_or(&shown);
        shown.ends_with(&typed) || (self.scrolled && typed.ends_with(shown))
    }

    /// This box with nothing but the text ahead of `marker`, and what stands
    /// behind it.
    pub(crate) fn split(self, marker: char) -> Option<(Self, String)> {
        let (front, after) = self.text.split_once(marker)?;
        let after = after.to_string();
        let text = front.to_string();
        let next = format!("{marker}{after}");
        Some((Self { text, next, ..self }, after))
    }

    /// This box without `behind`, when it ends with that.
    pub(crate) fn without_end(&self, behind: &str) -> Self {
        let (shown, behind) = (bare(&self.text), bare(behind));
        let count = if shown.ends_with(&behind) {
            behind.chars().count()
        } else {
            0
        };
        let (text, next) = self.text.split_at(last_chars(&self.text, count));
        Self {
            text: text.to_string(),
            next: next.to_string(),
            ..*self
        }
    }

    /// The whole `preview` as it stands at the end of this text, with the
    /// whitespace and `markers` behind it.
    pub(crate) fn whole(&self, around: &Around, preview: &str, markers: &str) -> Option<String> {
        let core = self.text.trim_end_matches(loose(markers));
        let (shown, wanted) = (bare(core), bare(preview));
        let found = shown.ends_with(&wanted) || (self.scrolled && ends_only_with(&wanted, &shown));
        if wanted.is_empty() || shown.is_empty() || !found {
            return None;
        }
        let start = last_chars(core, shown.chars().count().min(wanted.chars().count()));
        let ahead = bare(&around.ahead);
        // The text ahead can read like the preview.
        let alone = shown == ahead || (self.scrolled && ahead.ends_with(&shown));
        // A word of the person's can end like a short one.
        let edge = |c: Option<char>| !c.is_some_and(char::is_alphanumeric);
        let part_of_a_word = wanted.chars().count() < TELLING
            && !edge(core[..start].chars().next_back())
            && !edge(core[start..].chars().next())
            && !ahead.ends_with(&bare(&core[..start]));
        if alone || part_of_a_word {
            return None;
        }
        Some(self.standing(preview, start, core.len(), true))
    }

    /// The beginning of `preview` that is left of it between the text ahead and
    /// the end of this text: `TELLING` characters or half of it.
    pub(crate) fn shortened(
        &self,
        around: &Around,
        preview: &str,
        markers: &str,
    ) -> Option<String> {
        let core = self.text.trim_end_matches(loose(markers));
        let (shown, wanted) = (bare(core), bare(preview));
        let left = shown.strip_prefix(bare(&around.ahead).as_str())?;
        let (count, all) = (left.chars().count(), wanted.chars().count());
        if self.scrolled
            || left.is_empty()
            || !wanted.starts_with(left)
            || count < TELLING.min(all.div_ceil(2))
        {
            return None;
        }
        let gone = last_chars(preview, all - count);
        let start = last_chars(core, count);
        Some(self.standing(preview[..gone].trim_end(), start, core.len(), true))
    }

    /// The preview as it stands in a box that shows the text ahead, the preview
    /// and the text behind, or a part of that when it has scrolled.
    pub(crate) fn in_place(&self, around: &Around, preview: &str) -> Option<String> {
        let ahead = bare(&around.ahead);
        let end = ahead.len() + bare(preview).len();
        let all = ahead.clone() + &bare(preview) + &bare(&around.behind);
        let shown = bare(&self.text);
        let from = if self.scrolled {
            all.rfind(&shown)?
        } else {
            (all == shown).then_some(0)?
        };
        let behind = all.get(end..from + shown.len())?.chars().count();
        let visible = all.get(from.max(ahead.len())..end)?.chars().count();
        let (region, next) = self.text.split_at(last_chars(&self.text, behind));
        let core = region.trim_end();
        let between = region[core.len()..].chars();
        // The whitespace the text behind began with is still its own, and one
        // break may be a wrap or a cut word.
        let leading = |c: &char| c.is_whitespace();
        let own = match behind {
            0 => 0,
            _ => around.behind.chars().take_while(leading).count().max(1),
        };
        let typed = between.clone().count().saturating_sub(own);
        let found = Self {
            text: core.chars().chain(between.take(typed)).collect(),
            next: next.to_string(),
            ..*self
        }
        .standing(preview, last_chars(core, visible), core.len(), false);
        // Spaces at the box's end do not show: those known of are still there.
        let hidden = found.len() == found.trim_end().len();
        let known = &preview[preview.trim_end().len()..];
        Some(found + if hidden { known } else { "" })
    }

    /// Whether some of `preview` is left where it was typed or anywhere behind:
    /// `TELLING` characters of it in a row, or the whole of a shorter one as
    /// words of its own.
    pub(crate) fn holds_some_of(&self, around: &Around, after: &str, preview: &str) -> bool {
        let words = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
        let known = |text: String, side: &str| match text.strip_prefix(side) {
            Some(rest) => rest.to_string(),
            None => text,
        };
        let own_after = if bare(after) == bare(&around.behind) {
            String::new()
        } else {
            words(after)
        };
        let front = known(words(&self.text), &words(&around.ahead));
        let rest = format!("{front} {own_after}");
        let wanted: Vec<char> = bare(preview).chars().collect();
        if wanted.len() >= TELLING {
            let rest = bare(&rest);
            return wanted
                .windows(TELLING)
                .any(|part| rest.contains(&part.iter().collect::<String>()));
        }
        let preview = words(preview);
        let edge = |c: Option<char>| !c.is_some_and(char::is_alphanumeric);
        !preview.is_empty()
            && rest.match_indices(&preview).any(|(at, found)| {
                edge(rest[..at].chars().next_back())
                    && edge(rest[at + found.len()..].chars().next())
            })
    }

    /// Whether the whole of `erased`, or `TELLING` characters of its beginning,
    /// still stands at the end of this text.
    pub(crate) fn still_holds(&self, around: &Around, erased: &str, markers: &str) -> bool {
        let shown = bare(self.text.trim_end_matches(loose(markers)));
        let (ahead, erased) = (bare(&around.ahead), bare(erased));
        // Of a text ahead that scrolls, one look may show more than another.
        let alone = shown == ahead
            || (self.scrolled
                && !ahead.is_empty()
                && (ahead.ends_with(&shown) || shown.ends_with(&ahead)));
        if alone || shown.is_empty() {
            return false;
        }
        let ends = erased.char_indices().map(|(at, c)| at + c.len_utf8());
        ends.enumerate()
            .filter(|&(count, end)| count + 1 >= TELLING || end == erased.len())
            .any(|(_, end)| {
                let left = &erased[..end];
                shown.ends_with(left) || (self.scrolled && left.ends_with(&shown))
            })
    }

    /// `preview` as `self.text[start..end]` shows it, with everything behind
    /// that. The box may show only its end. Inside a line the box's whitespace
    /// counts, at a line break the preview's own, unless a count has to be `sure`
    /// not to take more than stands there.
    fn standing(&self, preview: &str, start: usize, end: usize, sure: bool) -> String {
        let preview = preview.trim_end();
        let shown = &self.text[start..end];
        let hidden = last_chars(preview, bare(shown).chars().count());
        let lead = &preview[..hidden];
        let mut found = if lead.chars().any(|c| !c.is_whitespace()) {
            lead.to_string()
        } else {
            self.lead_shown(start, &preview[hidden..], lead, sure)
        };
        let (mut own, mut seen) = (&preview[hidden..], shown);
        while let Some(c) = seen.chars().next() {
            found.push(c);
            (own, seen) = (&own[c.len_utf8()..], &seen[c.len_utf8()..]);
            let (own_space, own_rest) = own.split_at(leading_space(own));
            let (space, seen_rest) = seen.split_at(leading_space(seen));
            if seen_rest.is_empty() {
                break;
            }
            let at = end - seen.len();
            let wrap = !own_space.contains('\n');
            match space.split_once('\n') {
                None => found.push_str(space),
                // Ahead of a word longer than a line a wrap can show as two breaks.
                Some((_, typed)) if wrap && self.cuts_at(at, seen_rest) => {
                    found.push_str(if sure { typed } else { own_space });
                }
                // A wrap takes the place of the preview's own whitespace.
                Some((_, "")) if wrap => found.push_str(own_space),
                // Whatever else shows was typed, and the break with it. It stands
                // for one of the characters, so the next look counts no more.
                Some((_, typed)) => {
                    let own = match own_space.split_once('\n') {
                        Some((before, _)) => before,
                        None => own_space
                            .strip_suffix(char::is_whitespace)
                            .unwrap_or_default(),
                    };
                    found.extend([own, "\n", typed]);
                }
            }
            (own, seen) = (own_rest, seen_rest);
        }
        let behind = self.text[end..].char_indices();
        let shown = |(at, c): (usize, char)| {
            let cut = c == '\n' && self.cuts_at(end + at, &self.text[end + at..]);
            (!cut).then_some(c)
        };
        found.extend(behind.filter_map(shown));
        found
    }

    /// The whitespace `preview` begins with, as the box shows it ahead of
    /// `start`: the space it shows, or one a wrap hides there. Nothing when
    /// the box shows something else, because counting one it does not show
    /// would take a letter of the person's. At a break where the box may have
    /// cut a word, a hidden space and one the person took out look the same,
    /// and a count that has to be `sure` takes none.
    fn lead_shown(&self, start: usize, rest: &str, lead: &str, sure: bool) -> String {
        if lead.is_empty() {
            return String::new();
        }
        let before = &self.text[..start];
        // The space's place scrolled out of sight: it counts as it was typed,
        // like every other part of the preview nobody can see.
        if self.scrolled && before.is_empty() {
            return lead.to_string();
        }
        let spaces = before.chars().rev().take_while(|&c| c == ' ').count();
        if spaces > 0 {
            let count = spaces.min(lead.chars().filter(|&c| c == ' ').count());
            return " ".repeat(count);
        }
        if before.ends_with('\n') && lead.contains(' ') {
            let count = lead.chars().filter(|&c| c == ' ').count();
            // One word may go on behind the break: a hidden space and one the
            // person took out look the same.
            if self.cuts_at(start - 1, rest) {
                return if sure {
                    String::new()
                } else {
                    " ".repeat(count)
                };
            }
            if self.wraps_at(start, rest) {
                return " ".repeat(count);
            }
        }
        String::new()
    }

    /// The line of the box that ends at the break just before `start`.
    fn line_before(&self, start: usize) -> &str {
        let before = &self.text[..start];
        before
            .strip_suffix('\n')
            .unwrap_or(before)
            .rsplit('\n')
            .next()
            .unwrap_or_default()
    }

    /// Whether the word that begins with `rest`, with what stands right behind
    /// it, does not fit behind the line above: a wrap hides the space there.
    fn wraps_at(&self, start: usize, rest: &str) -> bool {
        let rest = format!("{rest}{}", self.next);
        let word = rest.split_whitespace().next().unwrap_or_default();
        columns(self.line_before(start)) + 1 + columns(word) > self.width
    }

    /// Whether the line that ends at `at` may end inside a word that goes on
    /// with `rest`: a word longer than a line is cut where the line is full.
    /// Then no space stood there, and to count one would erase too much.
    fn cuts_at(&self, at: usize, rest: &str) -> bool {
        let line = self.text[..at].rsplit('\n').next().unwrap_or_default();
        let word = line.rsplit(' ').next().unwrap_or_default();
        let rest = format!("{rest}{}", self.next);
        let next = rest.split_whitespace().next().unwrap_or_default();
        // A space that the line before took no room for takes a column here.
        columns_bound(line) + 2 >= self.width
            && columns_bound(word) + columns_bound(next) > self.width
    }
}

/// The most columns a text takes: no letter before the Hangul block takes
/// two. For the cut-word check, where too much is the safe direction.
fn columns_bound(text: &str) -> usize {
    text.chars().map(|c| 1 + usize::from(c >= '\u{1100}')).sum()
}

/// The columns `text` takes in the box's lines, as measured in Claude Code
/// 2.1.358: 85 `中` and 85 `😀` fill 170, 170 `é` fill 170, and `…`, `—` and
/// curly quotes take one.
fn columns(text: &str) -> usize {
    text.width()
}

/// The opening brackets and quotes that need no space behind them.
const OPENING: &str = "([{“‘«‹„‚「『（［｛【〈《";

/// Whether a dictation typed at a box whose text ahead is `front` needs one
/// space ahead: it does unless the front is empty, ends in whitespace or an
/// opening bracket or quote. `width` is the columns of one line, for a break
/// that may hide a space: the line above is full to its last column with one
/// single word as long as the line or longer.
pub(crate) fn needs_space(front: &str, width: usize) -> bool {
    let Some(last) = front.chars().next_back() else {
        return false;
    };
    if last == '\n' {
        let above = &front[..front.len() - 1];
        let row = above.rsplit('\n').next().unwrap_or_default();
        let word = !row.is_empty() && !row.chars().any(char::is_whitespace);
        return word && columns(row) >= width;
    }
    if last.is_whitespace() || OPENING.contains(last) {
        return false;
    }
    if matches!(last, '"' | '\'' | '`') {
        return !quote_opens(&front[..front.len() - last.len_utf8()]);
    }
    true
}

/// Whether a straight quote or backtick behind `before` counts as opening: at
/// the start of the front, behind whitespace, behind an opening bracket or
/// quote, or behind another of these that counts as opening.
fn quote_opens(before: &str) -> bool {
    let Some(prev) = before.chars().next_back() else {
        return true;
    };
    if prev.is_whitespace() || OPENING.contains(prev) {
        return true;
    }
    matches!(prev, '"' | '\'' | '`') && quote_opens(&before[..before.len() - prev.len_utf8()])
}

/// The text ahead of a preview in `front`: what stands before the preview's
/// first non-whitespace character, without the space the preview was given
/// ahead of it. Where a wrap hid that space, the break goes with it.
pub(crate) fn front_before(front: &str, found: &str) -> String {
    let start = last_chars(front, bare(found).chars().count());
    let ahead = &front[..start];
    if found.starts_with(' ') {
        if let Some(rest) = ahead.strip_suffix(' ') {
            return rest.to_string();
        }
        if let Some(rest) = ahead.strip_suffix('\n') {
            return rest.to_string();
        }
    }
    ahead.to_string()
}

/// What stands on either side of a preview.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Around {
    pub(crate) ahead: String,
    pub(crate) behind: String,
}

impl Around {
    /// The text ahead of `ours` at the end of `front`, and `behind`.
    pub(crate) fn of(front: &str, ours: &str, behind: &str) -> Self {
        let start = last_chars(front, bare(ours).chars().count());
        Self {
            ahead: front[..start].to_string(),
            behind: behind.to_string(),
        }
    }
}

/// A line of the box without the indent every line behind the first carries.
fn indented(row: &str) -> Option<&str> {
    if row.is_empty() {
        Some(row)
    } else {
        row.strip_prefix("  ")
    }
}

/// Whitespace, or one of `markers`.
fn loose(markers: &str) -> impl Fn(char) -> bool + '_ {
    move |c| c.is_whitespace() || markers.contains(c)
}

/// `text` with letters and their combining marks as one character, the way the
/// box gives them back.
pub(crate) fn composed(text: &str) -> String {
    ComposingNormalizerBorrowed::new_nfc()
        .normalize(text)
        .into_owned()
}

/// `text` without its whitespace.
pub(crate) fn bare(text: &str) -> String {
    composed(text).split_whitespace().collect()
}

/// Where the last `count` characters of `text` that are no whitespace begin.
pub(crate) fn last_chars(text: &str, count: usize) -> usize {
    text.char_indices()
        .rev()
        .filter(|(_, c)| !c.is_whitespace())
        .take(count)
        .last()
        .map_or(text.len(), |(at, _)| at)
}

/// The length of the whitespace `text` begins with.
fn leading_space(text: &str) -> usize {
    text.len() - text.trim_start().len()
}

/// Whether `text` holds `end` at its end and nowhere else. The visible end of a
/// text that repeats itself also shows when some of its end was deleted.
fn ends_only_with(text: &str, end: &str) -> bool {
    text.find(end)
        .is_some_and(|at| at + end.len() == text.len())
}
