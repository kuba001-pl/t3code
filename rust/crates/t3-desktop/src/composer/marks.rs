//! Mod+B, Mod+I and Mod+E in the rich text composer: the mark goes around the words selected, or
//! comes off them. With nothing selected it opens a pair to type in, or leaves the one around.

use std::ops::Range;

use super::lists;

pub(super) struct Marked {
    pub range: Range<usize>,
    pub text: String,
    pub selection: Range<usize>,
}

/// The mark of a formatting shortcut (`isRichTextFormattingShortcut`).
pub(super) fn of(key: &str) -> Option<&'static str> {
    match key {
        "b" => Some("**"),
        "i" => Some("*"),
        "e" => Some("`"),
        _ => None,
    }
}

/// How long the run of `sign` that ends (or starts) here is.
fn run(signs: impl Iterator<Item = char>, sign: char) -> usize {
    signs.take_while(|at| *at == sign).count()
}

/// Whether a run that long holds the mark: three asterisks are both bold and italic.
fn holds(count: usize, mark: &str) -> bool {
    match mark {
        "**" => count >= 2,
        "*" => count % 2 == 1,
        _ => count == 1,
    }
}

/// What of the selection each line holds, without the space at its ends and its list marker.
fn portions(text: &str, selection: &Range<usize>) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut start = 0;
    for line in text.split_inclusive('\n') {
        let words = start
            + lists::marker(line)
                .filter(|marker| marker.spaced)
                .map_or(0, |marker| marker.end);
        let from = selection.start.max(words);
        let to = selection.end.min(start + line.len());
        start += line.len();
        if from >= to {
            continue;
        }
        let part = &text[from..to];
        let from = from + part.len() - part.trim_start().len();
        let part = part.trim();
        if !part.is_empty() {
            out.push(from..from + part.len());
        }
    }
    out
}

/// Words between the marks that open and close in the same order: both ends of `**\`words\`**`.
struct Nest {
    words: Range<usize>,
    marks: String,
}

impl Nest {
    fn around(text: &str, part: Range<usize>, mark: &str) -> Self {
        let is_mark = |at: char| matches!(at, '*' | '_' | '~' | '`');
        let nested = |words: Range<usize>| {
            let before = text[..words.start].chars().rev();
            let after = text[words.end..].chars();
            let marks: String = (before.zip(after))
                .take_while(|(open, close)| open == close && is_mark(*open))
                .map(|(open, _)| open)
                .collect();
            Self {
                words,
                marks: marks.chars().rev().collect(),
            }
        };
        let selected = &text[part.clone()];
        let from = part.start + selected.len() - selected.trim_start_matches(is_mark).len();
        let to = part.start + selected.trim_end_matches(is_mark).len();
        if from < to && !text[from..to].contains(mark) {
            let nest = nested(from..to);
            let outer = nest.outer();
            // Signs that belong to a part of the words only stay where they are.
            if outer.start <= part.start && outer.end >= part.end {
                return nest;
            }
        }
        nested(part)
    }

    fn outer(&self) -> Range<usize> {
        self.words.start - self.marks.len()..self.words.end + self.marks.len()
    }

    /// Where the run of this mark's sign starts, when it holds the mark.
    fn holds(&self, mark: &str) -> Option<usize> {
        let sign = mark.chars().next()?;
        let at = self.marks.find(sign)?;
        holds(run(self.marks[at..].chars(), sign), mark).then_some(at)
    }

    fn without(&mut self, mark: &str) {
        if let Some(at) = self.holds(mark) {
            self.marks.replace_range(at..at + mark.len(), "");
        }
    }

    /// Code goes inside the other marks, which mean nothing in it.
    fn with(&mut self, mark: &str) {
        let at = if mark == "`" { self.marks.len() } else { 0 };
        self.marks.insert_str(at, mark);
    }
}

pub(super) fn toggle(text: &str, selection: Range<usize>, mark: &str) -> Marked {
    let sign = mark.chars().next().unwrap_or('*');
    let size = mark.len();
    let mut nests: Vec<Nest> = portions(text, &selection)
        .into_iter()
        .map(|part| Nest::around(text, part, mark))
        .collect();
    let (Some(first), Some(last)) = (nests.first(), nests.last()) else {
        let caret = selection.end;
        let before = run(text[..caret].chars().rev(), sign);
        let after = run(text[caret..].chars(), sign);
        if holds(after, mark) && holds(before, mark) {
            return Marked {
                range: caret - size..caret + size,
                text: String::new(),
                selection: caret - size..caret - size,
            };
        }
        let line = text[..caret].rfind('\n').map_or(0, |at| at + 1);
        if holds(after, mark) && text[line..caret].matches(mark).count() % 2 == 1 {
            return Marked {
                range: caret..caret,
                text: String::new(),
                selection: caret + size..caret + size,
            };
        }
        return Marked {
            range: caret..caret,
            text: mark.repeat(2),
            selection: caret + size..caret + size,
        };
    };

    let range = first.outer().start..last.outer().end;
    let off = nests.iter().all(|nest| nest.holds(mark).is_some());
    let mut out = String::new();
    let mut at = range.start;
    for nest in &mut nests {
        let outer = nest.outer();
        let mut words = text[nest.words.clone()].to_owned();
        if off {
            nest.without(mark);
        } else if nest.holds(mark).is_none() {
            nest.with(mark);
            // The parts that had the mark are joined by the new one.
            if mark != "*" {
                words = words.replace(mark, "");
            }
        }
        out.push_str(&text[at..outer.start]);
        out.push_str(&nest.marks);
        out.push_str(&words);
        out.extend(nest.marks.chars().rev());
        at = outer.end;
    }
    // The marks that show are selected with their words (`revealStyledText`).
    let selection = range.start..range.start + out.len();
    Marked {
        range,
        text: out,
        selection,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toggled(source: &str, mark: &str) -> String {
        let start = source.find('[').unwrap();
        let end = source.find(']').unwrap() - 1;
        let mut text = source.replace(['[', ']'], "");
        let marked = toggle(&text, start..end, mark);
        text.replace_range(marked.range, &marked.text);
        text.insert(marked.selection.end, ']');
        text.insert(marked.selection.start, '[');
        text
    }

    #[test]
    fn marks_go_on_and_come_off() {
        for (before, mark, after) in [
            ("a [word ]b", "**", "a [**word**] b"),
            ("a **[word]** b", "**", "a [word] b"),
            ("a [**word**] b", "**", "a [word] b"),
            ("a [**word**] b", "*", "a [***word***] b"),
            ("a [***word***] b", "*", "a [**word**] b"),
            ("a [**word**] b", "`", "a [**`word`**] b"),
            ("a [**`word`**] b", "**", "a [`word`] b"),
            ("a [`word`] b", "**", "a [**`word`**] b"),
            ("[a **b**]", "*", "[*a **b***]"),
            ("[**a** **b**]", "**", "[**a b**]"),
            ("[- one\n- two]", "`", "- [`one`\n- `two`]"),
            ("- [`one`\n- `two`]", "`", "- [one\n- two]"),
            ("- `[one`\n- `two]`", "`", "- [one\n- two]"),
            ("say []", "*", "say *[]*"),
            ("say *[]*", "*", "say []"),
            ("say **so[]**", "**", "say **so**[]"),
            ("żółty [kąt]", "**", "żółty [**kąt**]"),
        ] {
            assert_eq!(toggled(before, mark), after, "{before} with {mark}");
        }
    }
}
