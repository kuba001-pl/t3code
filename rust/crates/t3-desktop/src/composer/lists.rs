//! Lists that go on as they are typed (`composer-list-continuation.ts`): a new line starts the
//! next item, an empty item ends the list, and Tab moves an item in and out.

use std::collections::HashMap;
use std::ops::Range;

/// Text to put in place of `range`, and where the caret goes.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Edit {
    pub range: Range<usize>,
    pub text: String,
    pub caret: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind<'a> {
    /// The number as written, and `.` or `)`.
    Ordered(&'a str, char),
    Bullet(char),
}

#[derive(Clone, Copy)]
pub(super) struct Marker<'a> {
    indent: &'a str,
    kind: Kind<'a>,
    pub task: bool,
    /// Something separates it from the item's text.
    pub spaced: bool,
    /// Where the item's text starts in the line.
    pub end: usize,
    /// The column a nested item starts at.
    content: usize,
}

const MAX_NUMBER: u32 = 999_999_999;

fn is_blank(c: char) -> bool {
    matches!(c, ' ' | '\t')
}

/// The length of the space a marker needs after it; `None` when text follows at once.
fn space(rest: &str) -> Option<usize> {
    let trimmed = rest.trim_start_matches(is_blank);
    (trimmed.len() < rest.len() || rest.is_empty()).then(|| rest.len() - trimmed.len())
}

/// `[ ]` or `[x]` and the space after it.
fn checkbox(rest: &str) -> Option<usize> {
    let after = ["[ ]", "[x]", "[X]"]
        .iter()
        .find_map(|mark| rest.strip_prefix(mark))?;
    Some(3 + space(after)?)
}

/// Tabs go to the next stop of four columns.
fn width(text: &str, from: usize) -> usize {
    let blanks = text.chars().take_while(|c| is_blank(*c));
    blanks.fold(from, |column, c| match c {
        '\t' => column + 4 - column % 4,
        _ => column + 1,
    }) - from
}

pub(super) fn marker(line: &str) -> Option<Marker<'_>> {
    let rest = line.trim_start_matches(is_blank);
    let indent = &line[..line.len() - rest.len()];
    let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let sign = rest[digits..].chars().next()?;
    let kind = match (digits, sign) {
        (0, '-' | '*' | '+') => Kind::Bullet(sign),
        (1..=9, '.' | ')') => Kind::Ordered(&rest[..digits], sign),
        _ => return None,
    };
    let after = &rest[digits + 1..];
    let gap = space(after)?;
    let check = (gap > 0).then(|| &after[gap..]).and_then(checkbox);
    let start = width(indent, 0) + digits + 1;
    let padding = width(&after[..gap], start);
    let end = indent.len() + digits + 1 + gap + check.unwrap_or(0);
    Some(Marker {
        indent,
        kind,
        task: check.is_some(),
        spaced: match check {
            Some(length) => length > 3,
            None => gap > 0,
        },
        end,
        content: start
            + if (1..=4).contains(&padding) {
                padding
            } else {
                1
            },
    })
}

/// Where an item stands, in the widths of the web's lists: `.composer-tiptap ul`, `ol` and
/// `ul[data-type="taskList"]`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Place {
    /// How many bullet lists the item is nested in.
    pub depth: usize,
    /// From the edge of the prompt to the marker's gutter, or to the checkbox.
    pub left: f32,
    /// The gutter the marker ends in; none for a checkbox.
    pub gutter: f32,
}

const GUTTER: f32 = 20.;
const CHECKBOX: f32 = 23.2;
/// The width of a digit, `1ch`, at the prompt's 14px.
const DIGIT: f32 = 8.7;

/// The places of the items of `text` and which of its lists they are in, by the start of their
/// line.
pub(super) fn places(text: &str) -> HashMap<usize, (Place, usize)> {
    struct Item {
        at: usize,
        content: usize,
        parent: Option<usize>,
        list: usize,
        task: bool,
        digits: Option<usize>,
    }
    let mut items: Vec<Item> = Vec::new();
    let mut open: Vec<usize> = Vec::new();
    let mut lists: Vec<usize> = Vec::new();
    let (mut at, mut after_blank) = (0, false);
    for line in text.split('\n') {
        let start = at;
        at += line.len() + 1;
        let blank = line.trim().is_empty();
        let columns = width(line, 0);
        let Some(item) = marker(line).filter(|item| item.spaced) else {
            if after_blank && !blank {
                open.retain(|item| items[*item].content <= columns);
            }
            after_blank = blank;
            continue;
        };
        after_blank = false;
        let mut sibling = None;
        while let Some(last) = open.last().copied()
            && items[last].content > columns
        {
            sibling = open.pop();
        }
        let digits = match item.kind {
            Kind::Ordered(number, _) => Some(number.len() + 1),
            Kind::Bullet(_) => None,
        };
        let task = item.task && digits.is_none();
        let sibling = sibling
            .map(|sibling| &items[sibling])
            .filter(|sibling| sibling.digits.is_some() == digits.is_some() && sibling.task == task);
        let list = match (sibling, digits) {
            (Some(sibling), Some(digits)) => {
                lists[sibling.list] = lists[sibling.list].max(digits);
                sibling.list
            }
            (Some(sibling), None) => sibling.list,
            (None, digits) => {
                lists.push(digits.unwrap_or(0));
                lists.len() - 1
            }
        };
        let parent = open.last().copied();
        open.push(items.len());
        items.push(Item {
            at: start,
            content: item.content,
            parent,
            list,
            task,
            digits,
        });
    }
    // An item's own text, which its nested lists start from, and the bullet lists around that.
    let mut texts: Vec<(f32, usize)> = Vec::with_capacity(items.len());
    let mut places = HashMap::with_capacity(items.len());
    for item in &items {
        let (edge, depth) = item.parent.map_or((0., 0), |parent| texts[parent]);
        let inner = item.parent.is_some_and(|parent| items[parent].task);
        #[allow(clippy::cast_precision_loss)]
        let place = match (item.digits, item.task) {
            (Some(_), _) => Place {
                depth,
                left: edge,
                gutter: GUTTER.max((lists[item.list] + 1) as f32 * DIGIT),
            },
            (None, true) => Place {
                depth,
                left: edge + if inner { 22. } else { 0. },
                gutter: 0.,
            },
            (None, false) => Place {
                depth,
                left: edge,
                gutter: GUTTER,
            },
        };
        let text = place.left + if item.task { CHECKBOX } else { place.gutter };
        texts.push((text, depth + usize::from(item.digits.is_none())));
        places.insert(item.at, (place, item.list));
    }
    places
}

fn next_number(number: &str) -> String {
    let next = number.parse::<u32>().unwrap_or(MAX_NUMBER) + 1;
    let next = format!("{next:0>width$}", width = number.len());
    if next.len() <= 9 { next } else { number.into() }
}

impl Marker<'_> {
    fn columns(&self) -> usize {
        width(self.indent, 0)
    }

    /// What starts the item after it.
    fn next(&self) -> String {
        let check = if self.task { "[ ] " } else { "" };
        match self.kind {
            Kind::Ordered(number, sign) => {
                format!("{}{}{sign} {check}", self.indent, next_number(number))
            }
            Kind::Bullet(sign) => format!("{}{sign} {check}", self.indent),
        }
    }
}

fn line_at(text: &str, at: usize) -> Range<usize> {
    let start = text[..at].rfind('\n').map_or(0, |at| at + 1);
    let end = text[at..].find('\n').map_or(text.len(), |end| at + end);
    start..end
}

/// The list items over a line, nearest first, as far as every line is one.
fn above(text: &str, line: usize) -> impl Iterator<Item = Marker<'_>> {
    let lines = (line > 0).then(|| text[..line - 1].rsplit('\n'));
    lines.into_iter().flatten().map_while(marker)
}

fn parent<'a>(text: &'a str, line: usize, item: &Marker<'_>) -> Option<Marker<'a>> {
    let columns = item.columns();
    above(text, line).find(|above| above.columns() < columns)
}

/// Gives the items after `from` their numbers again: where the change ends and its text.
fn renumber(text: &str, from: usize, item: &Marker<'_>, first: u32) -> Option<(usize, String)> {
    let Kind::Ordered(_, sign) = item.kind else {
        return None;
    };
    let base = item.columns();
    let (mut expected, mut at, mut copied) = (first, from, from);
    let mut changed = String::new();
    while at < text.len() && expected <= MAX_NUMBER {
        let line = line_at(text, at + 1);
        at = line.end;
        let content = &text[line.clone()];
        let columns = width(content, 0);
        if content.trim().is_empty() || columns < base {
            break;
        }
        if columns > base {
            continue;
        }
        let Some(marker) = marker(content) else { break };
        let Kind::Ordered(number, _) = marker.kind else {
            break;
        };
        if marker.kind != Kind::Ordered(number, sign) {
            break;
        }
        let start = line.start + marker.indent.len();
        let next = if number.starts_with('0') {
            format!("{expected:0>width$}", width = number.len())
        } else {
            expected.to_string()
        };
        if next != number {
            changed.push_str(&text[copied..start]);
            changed.push_str(&next);
            copied = start + number.len();
        }
        expected += 1;
    }
    (!changed.is_empty()).then_some((copied, changed))
}

fn after(item: &Marker<'_>, by: u32) -> u32 {
    match item.kind {
        Kind::Ordered(number, _) => number.parse().unwrap_or(MAX_NUMBER).saturating_add(by),
        Kind::Bullet(_) => MAX_NUMBER + 1,
    }
}

/// A new line in a list: the next item, or out of the list from an empty one.
pub(super) fn enter(text: &str, caret: usize) -> Option<Edit> {
    let line = line_at(text, caret);
    let item = marker(&text[line.clone()])?;
    let end = line.start + item.end;
    if !item.spaced || caret < end {
        return None;
    }
    if text[end..line.end].trim().is_empty() {
        let parent = parent(text, line.start, &item);
        let mut next = parent.map(|parent| parent.next()).unwrap_or_default();
        let caret_after = line.start + next.len();
        let mut end = end.max(caret);
        let numbered =
            parent.and_then(|parent| renumber(text, line.end, &parent, after(&parent, 2)));
        if let Some((to, numbers)) = numbered {
            next.push_str(&text[end..line.end]);
            next.push_str(&numbers);
            end = to;
        }
        return Some(Edit {
            range: line.start..end,
            text: next,
            caret: caret_after,
        });
    }
    let mut next = format!("\n{}", item.next());
    let caret_after = caret + next.len();
    let mut end = caret;
    if let Some((to, numbers)) = renumber(text, line.end, &item, after(&item, 2)) {
        next.push_str(&text[caret..line.end]);
        next.push_str(&numbers);
        end = to;
    }
    Some(Edit {
        range: caret..end,
        text: next,
        caret: caret_after,
    })
}

/// The number an item takes under `before`, the last item at its new depth.
fn number_under(item: &Marker<'_>, before: Option<&Marker<'_>>) -> (usize, String) {
    let Kind::Ordered(number, sign) = item.kind else {
        return (0, String::new());
    };
    let next = before.and_then(|before| match before.kind {
        Kind::Ordered(before, same) if same == sign => Some(next_number(before)),
        _ => None,
    });
    (number.len(), next.unwrap_or_else(|| "1".into()))
}

/// Puts an item at another depth.
fn moved(
    text: &str,
    caret: usize,
    line: &Range<usize>,
    item: &Marker<'_>,
    indent: &str,
    (replaced, number): (usize, String),
    numbers: Option<(usize, String)>,
) -> Edit {
    let mut end = line.start + item.indent.len() + replaced;
    let mut next = format!("{indent}{number}");
    let caret = if caret < end {
        line.start + indent.len()
    } else {
        caret - end + line.start + next.len()
    };
    if let Some((to, numbers)) = numbers {
        next.push_str(&text[end..line.end]);
        next.push_str(&numbers);
        end = to;
    }
    Edit {
        range: line.start..end,
        text: next,
        caret,
    }
}

/// Tab: under the item above it.
pub(super) fn indent(text: &str, caret: usize) -> Option<Edit> {
    let line = line_at(text, caret);
    let item = marker(&text[line.clone()])?;
    let columns = item.columns();
    let mut child: Option<Marker<'_>> = None;
    for above in above(text, line.start) {
        let depth = above.columns();
        if depth < columns {
            break;
        }
        if depth > columns {
            if child.is_none_or(|child| depth < child.columns()) {
                child = Some(above);
            }
            continue;
        }
        let indent = child.map_or_else(
            || format!("{}{}", above.indent, " ".repeat(above.content - depth)),
            |child| child.indent.to_owned(),
        );
        let number = number_under(&item, child.as_ref());
        let numbers = renumber(text, line.end, &item, after(&item, 0));
        return Some(moved(text, caret, &line, &item, &indent, number, numbers));
    }
    Some(Edit {
        range: line.start..line.start,
        text: "  ".into(),
        caret: caret + 2,
    })
}

/// Shift+Tab: beside the item it was under.
pub(super) fn outdent(text: &str, caret: usize) -> Option<Edit> {
    let line = line_at(text, caret);
    let item = marker(&text[line.clone()]).filter(|item| !item.indent.is_empty())?;
    let parent = parent(text, line.start, &item);
    let step = match item.indent.as_bytes() {
        [b' ', b' ', ..] => 2,
        _ => 1,
    };
    let indent = parent.map_or(&item.indent[step..], |parent| parent.indent);
    let same = |parent: &Marker<'_>| match (parent.kind, item.kind) {
        (Kind::Ordered(_, one), Kind::Ordered(_, other)) => one == other,
        _ => false,
    };
    let continued = parent.filter(same);
    let number = continued.map_or((0, String::new()), |parent| {
        number_under(&item, Some(&parent))
    });
    let numbers = continued.and_then(|parent| renumber(text, line.end, &parent, after(&parent, 2)));
    Some(moved(text, caret, &line, &item, indent, number, numbers))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn items_stand_where_the_lists_of_the_web_put_them() {
        let text = "- a\n  - b\n1. c\n10. d\n    - [ ] e\n      - [x] f\n\ng\n  - h";
        let places = places(text);
        let mut lines: Vec<_> = places.iter().collect();
        lines.sort_by_key(|(at, _)| **at);
        let found: Vec<_> = (lines.iter())
            .map(|(_, (place, _))| (place.depth, place.left.round(), place.gutter.round()))
            .collect();
        assert_eq!(
            found,
            [
                (0, 0., 20.),
                (1, 20., 20.),
                // Both numbers end where the wider one needs it.
                (0, 0., 35.),
                (0, 0., 35.),
                (0, 35., 0.),
                (1, 80., 0.),
                (0, 0., 20.),
            ]
        );
    }

    /// Applies `edit` at `|`.
    fn run(edit: fn(&str, usize) -> Option<Edit>, text: &str) -> Option<String> {
        let caret = text.find('|').expect("a caret");
        let text = text.replacen('|', "", 1);
        let edit = edit(&text, caret)?;
        let mut text = text;
        text.replace_range(edit.range, &edit.text);
        text.insert(edit.caret, '|');
        Some(text)
    }

    #[test]
    fn a_new_line_goes_on_with_the_list() {
        for (before, after) in [
            ("- one|", "- one\n- |"),
            ("  * one| two", "  * one\n  * | two"),
            ("- [x] done|", "- [x] done\n- [ ] |"),
            ("1. a|\n2. b\n3. c", "1. a\n2. |\n3. b\n4. c"),
            ("09) a|", "09) a\n10) |"),
            ("- one\n- |", "- one\n|"),
            ("1. a\n   - |\n2. b", "1. a\n2. |\n3. b"),
        ] {
            assert_eq!(run(enter, before).as_deref(), Some(after), "{before}");
        }
        for plain in ["one|", "-one|", "-| one", "1234567890. a|"] {
            assert_eq!(run(enter, plain), None, "{plain}");
        }
    }

    #[test]
    fn tab_moves_an_item_under_the_one_above() {
        for (inside, outside) in [
            ("- a\n  - b|", "- a\n- b|"),
            ("1. a\n   1. b|\n2. c", "1. a\n2. b|\n3. c"),
            ("1. a\n   1. x\n   2. b|", "1. a\n   1. x\n2. b|"),
        ] {
            assert_eq!(run(indent, outside).as_deref(), Some(inside), "{outside}");
            assert_eq!(run(outdent, inside).as_deref(), Some(outside), "{inside}");
        }
        assert_eq!(run(outdent, "- a|"), None);
    }
}
