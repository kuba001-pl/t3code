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

pub(super) fn toggle(text: &str, selection: Range<usize>, mark: &str) -> Marked {
    let sign = mark.chars().next().unwrap_or('*');
    let size = mark.len();
    let mut portions = portions(text, &selection);
    // A selection over several lines can hold the mark at one end of a line's words only.
    for at in &mut portions {
        let words = &text[at.clone()];
        let opens = words.len() > size && holds(run(words.chars(), sign), mark);
        let closes = words.len() > size && holds(run(words.chars().rev(), sign), mark);
        if opens && !closes && holds(run(text[at.end..].chars(), sign), mark) {
            at.start += size;
        } else if closes && !opens && holds(run(text[..at.start].chars().rev(), sign), mark) {
            at.end -= size;
        }
    }
    if portions.is_empty() {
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
    }

    // The mark around the words, or inside their ends.
    let around = |at: &Range<usize>| {
        holds(run(text[..at.start].chars().rev(), sign), mark)
            && holds(run(text[at.end..].chars(), sign), mark)
    };
    let inside = |at: &Range<usize>| {
        let words = &text[at.clone()];
        words.len() > 2 * size
            && holds(run(words.chars(), sign), mark)
            && holds(run(words.chars().rev(), sign), mark)
    };
    let off = portions.iter().all(|at| around(at) || inside(at));
    let first = &portions[0];
    let start = if off && around(first) {
        first.start - size
    } else {
        first.start
    };
    let mut out = String::new();
    let mut at = start;
    let (mut from, mut to) = (start, start);
    for (index, part) in portions.iter().enumerate() {
        let words = &text[part.clone()];
        let (lead, words, end) = match (off, around(part)) {
            (false, _) => (part.start, words, part.end),
            (true, true) => (part.start - size, words, part.end + size),
            (true, false) => (part.start, &words[size..words.len() - size], part.end),
        };
        out.push_str(&text[at..lead]);
        if !off {
            out.push_str(mark);
        }
        if index == 0 {
            from = start + out.len();
        }
        out.push_str(words);
        to = start + out.len();
        if !off {
            out.push_str(mark);
        }
        at = end;
    }
    Marked {
        range: start..at,
        text: out,
        selection: from..to,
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
            ("a [word ]b", "**", "a **[word]** b"),
            ("a **[word]** b", "**", "a [word] b"),
            ("a [**word**] b", "**", "a [word] b"),
            ("a **[word]** b", "*", "a ***[word]*** b"),
            ("a ***[word]*** b", "*", "a **[word]** b"),
            ("[- one\n- two]", "`", "- `[one`\n- `two]`"),
            ("- `[one`\n- `two]`", "`", "- [one\n- two]"),
            ("say []", "*", "say *[]*"),
            ("say *[]*", "*", "say []"),
            ("say **so[]**", "**", "say **so**[]"),
            ("żółty [kąt]", "**", "żółty **[kąt]**"),
        ] {
            assert_eq!(toggled(before, mark), after, "{before} with {mark}");
        }
    }
}
