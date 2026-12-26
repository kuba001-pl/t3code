//! The "Rich text composer" setting: Markdown looks as it will read while it is typed
//! (`composer-rich-text.ts`, `composer-markdown-source.ts`). The text itself stays Markdown.
//! Marks that nothing needs are drawn as nothing, and those around the caret are shown.

use std::ops::Range;
use std::sync::LazyLock;

use gpui_kit::component::input::{InlineToken, TextDecoration};
use gpui_kit::{
    AnyElement, FontStyle, FontWeight, HighlightStyle, IntoElement, ParentElement, SharedString,
    StrikethroughStyle, Styled, div, px,
};
use regex::Regex;

use super::lists::{self, Place};
use crate::prefs::dp;
use crate::theme::Theme;
use crate::ui::icon;

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
struct Marks {
    bold: bool,
    italic: bool,
    strike: bool,
    code: bool,
}

/// A stretch of a line: its marks, or `None` for a delimiter.
type Piece = (Range<usize>, Option<Marks>);

/// A mark drawn as something else.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Sign {
    Nothing,
    Bullet(Place),
    /// The number of an item, against the end of its gutter.
    Number(Place),
    Task(bool, Place),
    Quote,
    /// Code between single backticks, on its own background.
    Code,
}

/// Longer code is drawn as text, which can wrap.
const CHIP_CODE: usize = 60;

#[derive(Default)]
pub(super) struct Rich {
    pub styles: Vec<TextDecoration>,
    /// In the code font.
    pub code: Vec<Range<usize>>,
    pub signs: Vec<(Range<usize>, Sign)>,
    /// The lines a list begins or ends above of.
    pub gaps: Vec<usize>,
}

/// The margin of a list in the prompt (`0.65rem`).
pub(super) const LIST_GAP: f32 = 10.4;

const PREFIX: &str = "markdown:";

impl Sign {
    pub fn token(self, source: &str) -> InlineToken {
        let id = match self {
            Self::Nothing => "nothing".to_owned(),
            Self::Bullet(place) => format!("bullet:{}", written(place)),
            Self::Number(place) => format!("number:{}", written(place)),
            Self::Task(done, place) => {
                let kind = if done { "done" } else { "open" };
                format!("{kind}:{}", written(place))
            }
            Self::Quote => "quote".to_owned(),
            Self::Code => "code".to_owned(),
        };
        InlineToken::new(format!("{PREFIX}{id}"), source.to_owned())
    }

    pub fn of(token: &InlineToken) -> Option<Self> {
        let id = token.id().strip_prefix(PREFIX)?;
        Some(match id.split_once(':') {
            Some(("bullet", place)) => Self::Bullet(place_of(place)?),
            Some(("number", place)) => Self::Number(place_of(place)?),
            Some((kind @ ("done" | "open"), place)) => Self::Task(kind == "done", place_of(place)?),
            _ if id == "quote" => Self::Quote,
            _ if id == "code" => Self::Code,
            _ => Self::Nothing,
        })
    }

    pub fn render(self, source: &str, theme: &Theme) -> AnyElement {
        match self {
            Self::Nothing => div().into_any_element(),
            // The marker stands outside the text, in the gutter.
            Self::Bullet(place) => {
                let dot = div().size(dp(5.));
                let dot = match place.depth {
                    0 => dot.rounded_full().bg(theme.foreground),
                    1 => dot.rounded_full().border_1().border_color(theme.foreground),
                    _ => dot.bg(theme.foreground),
                };
                div()
                    .flex()
                    .items_center()
                    .h_full()
                    .w(dp(place.left + place.gutter))
                    .pl(dp(place.left + 7.))
                    .child(dot)
                    .into_any_element()
            }
            Self::Number(place) => div()
                .flex()
                .items_center()
                .justify_end()
                .h_full()
                .w(dp(place.left + place.gutter))
                .child(format!("{}\u{a0}", source.trim()))
                .into_any_element(),
            Self::Task(done, place) => {
                let mark = div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(dp(15.2))
                    .rounded(dp(2.5));
                let mark = if done {
                    mark.bg(theme.primary)
                        .child(icon("check", dp(12.), theme.primary_foreground))
                } else {
                    mark.border_1().border_color(theme.muted_foreground)
                };
                div()
                    .flex()
                    .items_center()
                    .h_full()
                    .w(dp(place.left + 23.2))
                    .pl(dp(place.left))
                    .child(mark)
                    .into_any_element()
            }
            Self::Code => div()
                .flex()
                .items_center()
                .h_full()
                .child(
                    // On the baseline of the words around it, like inline code of the browser.
                    div()
                        .relative()
                        .top(dp(2.3))
                        .pt(px(1.))
                        .px(dp(3.2))
                        .rounded(dp(3.9))
                        .bg(theme.muted_foreground.opacity(0.12))
                        .font_family(crate::prefs::mono_font())
                        .text_size(dp(12.88))
                        .line_height(dp(16.3))
                        .whitespace_nowrap()
                        .text_color(theme.foreground)
                        .child(source.trim_matches('`').to_owned()),
                )
                .into_any_element(),
            Self::Quote => div()
                .w(dp(14.8))
                .h_full()
                .child(
                    div()
                        .w(px(2.))
                        .h(super::body_line())
                        .bg(theme.foreground.opacity(0.35)),
                )
                .into_any_element(),
        }
    }
}

fn written(place: Place) -> String {
    format!("{}:{}:{}", place.depth, place.left, place.gutter)
}

fn place_of(written: &str) -> Option<Place> {
    let mut parts = written.split(':');
    Some(Place {
        depth: parts.next()?.parse().ok()?,
        left: parts.next()?.parse().ok()?,
        gutter: parts.next()?.parse().ok()?,
    })
}

static TAG: LazyLock<Option<Regex>> = LazyLock::new(|| {
    let attribute = r#"\s+[A-Za-z_:][\w.:-]*(?:\s*=\s*(?:[^\s"'=<>`]+|'[^']*'|"[^"]*"))?"#;
    Regex::new(&format!(r"^<[A-Za-z][A-Za-z0-9-]*(?:{attribute})*\s*/?>")).ok()
});

/// `remark-cjk-friendly`: a neighbour in these scripts stands in for a space.
fn is_cjk(c: char) -> bool {
    matches!(c, '\u{3000}'..='\u{30FF}' | '\u{3100}'..='\u{312F}' | '\u{31A0}'..='\u{31BF}'
        | '\u{3400}'..='\u{4DBF}' | '\u{4E00}'..='\u{9FFF}' | '\u{1100}'..='\u{11FF}'
        | '\u{AC00}'..='\u{D7AF}' | '\u{F900}'..='\u{FAFF}' | '\u{FF00}'..='\u{FFEF}'
        | '\u{20000}'..='\u{323AF}')
}

fn is_punctuation(c: char) -> bool {
    !c.is_alphanumeric() && !c.is_whitespace() && !c.is_control()
}

struct Frame {
    delimiter: Range<usize>,
    sign: u8,
    mark: fn(&mut Marks),
    /// Which of the marks it is.
    kind: Marks,
    pieces: Vec<Piece>,
}

fn push(pieces: &mut Vec<Piece>, range: Range<usize>, marks: Option<Marks>) {
    if range.is_empty() {
        return;
    }
    match pieces.last_mut() {
        Some((last, same)) if last.end == range.start && *same == marks => last.end = range.end,
        _ => pieces.push((range, marks)),
    }
}

/// `inlineMarkdownUnitMarks` of one line. `chips` are read as words.
fn inline(text: &str, line: Range<usize>, chips: &[Range<usize>]) -> Vec<Piece> {
    let bytes = text.as_bytes();
    let mut root: Vec<Piece> = Vec::new();
    let mut stack: Vec<Frame> = Vec::new();
    let mut at = line.start;
    let plain = Some(Marks::default());
    macro_rules! top {
        () => {
            stack
                .last_mut()
                .map_or(&mut root, |frame| &mut frame.pieces)
        };
    }
    let run_end = |at: usize| {
        let same = bytes[at..line.end].iter().take_while(|b| **b == bytes[at]);
        at + same.count()
    };
    while at < line.end {
        if let Some(chip) = chips.iter().find(|chip| chip.contains(&at)) {
            let end = chip.end.min(line.end);
            push(top!(), at..end, plain);
            at = end;
            continue;
        }
        let sign = bytes[at];
        let next = |at: usize| text[at..].chars().next().map_or(1, char::len_utf8);
        match sign {
            b'\\' => {
                let escaped = at + 1;
                let end = if escaped < line.end {
                    escaped + next(escaped)
                } else {
                    escaped
                };
                push(top!(), at..end, plain);
                at = end;
                continue;
            }
            b'<' => {
                let tag = TAG.as_ref().and_then(|tag| tag.find(&text[at..line.end]));
                let end = tag
                    .filter(|tag| tag.as_str().contains('`'))
                    .map_or(at + 1, |tag| at + tag.end());
                push(top!(), at..end, plain);
                at = end;
                continue;
            }
            b'`' => {
                let open = run_end(at);
                let mut from = open;
                let mut close = None;
                while let Some(found) = text[from..line.end].find('`') {
                    let start = from + found;
                    let end = run_end(start);
                    if end - start == open - at {
                        close = Some(start);
                        break;
                    }
                    from = end;
                }
                let length = open - at;
                match close {
                    None => {
                        push(top!(), at..open, plain);
                        at = open;
                    }
                    // Only code between single backticks is styled; longer ones stay as typed.
                    Some(close) if length == 1 => {
                        let code = Marks {
                            code: true,
                            ..Marks::default()
                        };
                        let pieces = top!();
                        push(pieces, at..open, None);
                        push(pieces, open..close, Some(code));
                        push(pieces, close..close + 1, None);
                        at = close + 1;
                    }
                    Some(close) => {
                        push(top!(), at..close + length, plain);
                        at = close + length;
                    }
                }
                continue;
            }
            b'*' | b'~' => {}
            _ => {
                let end = at + next(at);
                push(top!(), at..end, plain);
                at = end;
                continue;
            }
        }
        let end = run_end(at);
        if sign == b'~' && end - at != 2 {
            push(top!(), at..end, plain);
            at = end;
            continue;
        }
        let in_chip = |at: usize| chips.iter().any(|chip| chip.contains(&at));
        let before = text[line.start..at].chars().next_back();
        let before = before.map(|c| if in_chip(at - 1) { 'x' } else { c });
        let after = text[end..line.end].chars().next();
        let after = after.map(|c| if in_chip(end) { 'x' } else { c });
        let sharp = |c: Option<char>| c.is_some_and(|c| is_punctuation(c) && !is_cjk(c));
        let soft =
            |c: Option<char>| c.is_none_or(|c| c.is_whitespace() || is_punctuation(c) || is_cjk(c));
        let word = |c: Option<char>| c.is_some_and(|c| !c.is_whitespace());
        let closes = word(before) && (!sharp(before) || soft(after));
        let opens = word(after) && (!sharp(after) || soft(before));
        let run = at;
        while at < end {
            let nested = stack.last().is_some_and(|frame| frame.kind.italic)
                && end - at == 2
                && opens
                && sign == b'*'
                && !stack.iter().any(|frame| frame.kind.bold);
            let closing = stack.last().is_some_and(|frame| {
                frame.sign == sign
                    && frame.delimiter.start < run
                    && at + frame.delimiter.len() <= end
            });
            if closes && closing && !nested {
                let Some(frame) = stack.pop() else { break };
                let length = frame.delimiter.len();
                let pieces = top!();
                push(pieces, frame.delimiter, None);
                for (range, marks) in frame.pieces {
                    let marks = marks.map(|mut marks| {
                        (frame.mark)(&mut marks);
                        marks
                    });
                    push(pieces, range, marks);
                }
                push(pieces, at..at + length, None);
                at += length;
            } else if opens {
                let length = (end - at).min(2);
                let (mark, kind): (fn(&mut Marks), Marks) = match (sign, length) {
                    (b'~', _) => (
                        |marks| marks.strike = true,
                        Marks {
                            strike: true,
                            ..Marks::default()
                        },
                    ),
                    (_, 2) => (
                        |marks| marks.bold = true,
                        Marks {
                            bold: true,
                            ..Marks::default()
                        },
                    ),
                    _ => (
                        |marks| marks.italic = true,
                        Marks {
                            italic: true,
                            ..Marks::default()
                        },
                    ),
                };
                // A style inside itself is text, which also bounds the stack.
                if stack.iter().any(|frame| frame.kind == kind) {
                    push(top!(), at..end, plain);
                    at = end;
                    continue;
                }
                stack.push(Frame {
                    delimiter: at..at + length,
                    sign,
                    mark,
                    kind,
                    pieces: Vec::new(),
                });
                at += length;
            } else {
                push(top!(), at..end, plain);
                at = end;
            }
        }
    }
    while let Some(frame) = stack.pop() {
        let pieces = top!();
        push(pieces, frame.delimiter, plain);
        for (range, marks) in frame.pieces {
            push(pieces, range, marks);
        }
    }
    root
}

/// How `text` is drawn with `selection` in it. `chips` are the references it holds.
pub(super) fn format(
    text: &str,
    selection: &Range<usize>,
    chips: &[Range<usize>],
    theme: &Theme,
) -> Rich {
    let mut rich = Rich::default();
    let muted = HighlightStyle {
        color: Some(theme.muted_foreground.opacity(0.75)),
        ..HighlightStyle::default()
    };
    let code = HighlightStyle {
        background_color: Some(theme.muted_foreground.opacity(0.12)),
        ..HighlightStyle::default()
    };
    let places = lists::places(text);
    // The list of the line above; none after a blank line, which keeps text and lists apart itself.
    let mut above: Option<Option<usize>> = None;
    // The length of the fence that closes the block.
    let mut fence: Option<(char, usize)> = None;
    let mut start = 0;
    for (row, content) in text.split('\n').enumerate() {
        let line = start..start + content.len();
        start = line.end + 1;
        let list = places.get(&line.start).map(|(_, list)| *list);
        let blank = content.trim().is_empty();
        if !blank && above.is_some_and(|above| above != list) {
            rich.gaps.push(row);
        }
        above = (!blank).then_some(list);
        let trimmed = content.trim_start_matches(' ');
        let ticks = |sign: char| trimmed.len() - trimmed.trim_start_matches(sign).len();
        if let Some((sign, length)) = fence {
            let closing = ticks(sign) >= length && trimmed.trim_matches([sign, ' ']).is_empty();
            if !line.is_empty() {
                let style = if closing {
                    fence = None;
                    muted
                } else {
                    code
                };
                rich.styles.push(TextDecoration::new(line.clone(), style));
                rich.code.push(line);
            }
            continue;
        }
        let opening = ['`', '~'].into_iter().find(|sign| {
            ticks(*sign) >= 3 && (*sign == '~' || !trimmed[ticks(*sign)..].contains('`'))
        });
        if let Some(sign) = opening.filter(|_| content.len() - trimmed.len() < 4) {
            fence = Some((sign, ticks(sign)));
            rich.styles.push(TextDecoration::new(line.clone(), muted));
            rich.code.push(line);
            continue;
        }
        let mut body = line.start;
        let mut base = HighlightStyle::default();
        // A caret in the mark, as while it is being typed, shows it.
        let mut sign = |range: Range<usize>, sign: Sign| {
            let inside = |at: usize| range.start < at && at < range.end;
            if !range.is_empty() && !inside(selection.start) && !inside(selection.end) {
                rich.signs.push((range, sign));
            }
        };
        let hashes = content.len() - content.trim_start_matches('#').len();
        if (1..=6).contains(&hashes) && content[hashes..].starts_with(' ') {
            body = line.start + hashes + 1;
            sign(line.start..body, Sign::Nothing);
            base.font_weight = Some(FontWeight::SEMIBOLD);
            if hashes == 6 {
                base.color = Some(theme.muted_foreground);
            }
        } else if let Some(rest) = content.strip_prefix("> ") {
            body = line.end - rest.len();
            sign(line.start..body, Sign::Quote);
        } else if let Some((item, place)) =
            lists::marker(content).zip(places.get(&line.start).map(|(place, _)| *place))
        {
            let trimmed = content.trim_start();
            body = line.start + item.end;
            let kind = if trimmed.starts_with(|c: char| c.is_ascii_digit()) {
                Sign::Number(place)
            } else if item.task {
                Sign::Task(!content[..item.end].contains("[ ]"), place)
            } else {
                Sign::Bullet(place)
            };
            sign(line.start..body, kind);
        }
        let pieces = inline(text, body..line.end, chips);
        let styled = |piece: &Piece| piece.1 != Some(Marks::default());
        let mut region = 0;
        while region < pieces.len() {
            let mut end = region + 1;
            let first = &pieces[region];
            while end < pieces.len() && styled(&pieces[end]) == styled(first) {
                end += 1;
            }
            let whole = first.0.start..pieces[end - 1].0.end;
            let shown = if selection.is_empty() {
                whole.start <= selection.start && selection.start <= whole.end
            } else {
                selection.start < whole.end && whole.start < selection.end
            };
            let only_code = Marks {
                code: true,
                ..Marks::default()
            };
            if let [(_, None), (inner, Some(marks)), (_, None)] = &pieces[region..end]
                && *marks == only_code
                && !shown
                && inner.len() <= CHIP_CODE
                && base == HighlightStyle::default()
            {
                rich.signs.push((whole, Sign::Code));
                region = end;
                continue;
            }
            for (range, marks) in &pieces[region..end] {
                let Some(marks) = marks else {
                    if shown {
                        rich.styles.push(TextDecoration::new(range.clone(), muted));
                    } else {
                        rich.signs.push((range.clone(), Sign::Nothing));
                    }
                    continue;
                };
                let mut style = base;
                if marks.bold {
                    style.font_weight = Some(FontWeight::SEMIBOLD);
                }
                if marks.italic {
                    style.font_style = Some(FontStyle::Italic);
                }
                if marks.strike {
                    style.strikethrough = Some(StrikethroughStyle {
                        thickness: px(1.),
                        color: None,
                    });
                }
                if marks.code {
                    style.background_color = code.background_color;
                    rich.code.push(range.clone());
                }
                if style != HighlightStyle::default() {
                    rich.styles.push(TextDecoration::new(range.clone(), style));
                }
            }
            region = end;
        }
    }
    rich
}

/// The font code is typed in, for the ranges that are code.
pub(super) fn families(code: Vec<Range<usize>>) -> Vec<(Range<usize>, SharedString)> {
    let mono = crate::prefs::mono_font();
    let ranges = code.into_iter();
    ranges.map(|range| (range, mono.clone())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every mark left out, bold as `B`, italic as `I`, struck as `S` and code as `C`.
    fn read(text: &str) -> String {
        let mut out = String::new();
        for (range, marks) in inline(text, 0..text.len(), &[]) {
            let Some(marks) = marks else { continue };
            let names = [
                (marks.bold, 'B'),
                (marks.italic, 'I'),
                (marks.strike, 'S'),
                (marks.code, 'C'),
            ];
            let names: String = names.iter().filter(|(on, _)| *on).map(|(_, n)| n).collect();
            if names.is_empty() {
                out.push_str(&text[range]);
            } else {
                out.push_str(&format!("{names}({})", &text[range]));
            }
        }
        out
    }

    #[test]
    fn lists_keep_room_around_them() {
        let theme = Theme::dark();
        let text = "intro\n- a\n- b\n  - c\n- d\n1. e\n2. f\n\nend\nmore\n\n- g";
        let rich = format(text, &(0..0), &[], &theme);
        assert_eq!(rich.gaps, [1, 3, 4, 5]);
    }

    #[test]
    fn inline_marks_read_as_on_the_web() {
        for (text, expected) in [
            ("a **b** c", "a B(b) c"),
            ("*a* and ~~b~~", "I(a) and S(b)"),
            ("***a***", "BI(a)"),
            ("`*a*` *b `c`*", "C(*a*) I(b )IC(c)"),
            ("2 * 3 * 4", "2 * 3 * 4"),
            ("2*(a+b)*c", "2*(a+b)*c"),
            ("**重要。**请", "B(重要。)请"),
            (r"\*a* ``b`` **c", r"\*a* ``b`` **c"),
            ("snake_case_name ~a~", "snake_case_name ~a~"),
        ] {
            assert_eq!(read(text), expected, "{text}");
        }
    }

    #[test]
    fn marks_show_only_around_the_caret() {
        let theme = Theme::dark();
        let signs = |text: &str, caret: usize| format(text, &(caret..caret), &[], &theme).signs;
        assert_eq!(signs("a **b** c", 0).len(), 2);
        assert!(signs("a **b** c", 7).is_empty());
        let edge = Place {
            depth: 0,
            left: 0.,
            gutter: 0.,
        };
        assert_eq!(signs("- [x] a", 7), [(0..6, Sign::Task(true, edge))]);
        let kept = Sign::of(&Sign::Task(true, edge).token("- [x] "));
        assert_eq!(kept, Some(Sign::Task(true, edge)));
        assert_eq!(signs("a `b` c", 0), [(2..5, Sign::Code)]);
        assert!(signs("a `b` c", 3).is_empty());
        assert_eq!(
            signs("```\n- **a**\n```\n# b", 19),
            [(16..18, Sign::Nothing)]
        );
    }
}
