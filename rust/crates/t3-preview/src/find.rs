//! How Find reads a PDF's text (`pdfLayout.ts`): one space for any run of white space, straight
//! quotes for curly ones, and words broken over a line put back together.

use crate::protocol::TextRun;

fn fold(text: &str) -> impl Iterator<Item = char> + '_ {
    text.chars().flat_map(char::to_lowercase).map(|c| match c {
        'ς' => 'σ',
        '\u{2018}'..='\u{201b}' => '\'',
        '\u{201c}'..='\u{201f}' => '"',
        c => c,
    })
}

/// `pdfFindText`: the text searched and the run each of its characters came from.
fn searched(runs: &[TextRun]) -> (Vec<char>, Vec<usize>) {
    let mut chars = Vec::new();
    for (index, run) in runs.iter().enumerate() {
        chars.extend(fold(&run.text).map(|c| (c, index)));
        if run.ends_line {
            chars.push(('\n', index));
        }
    }
    let (mut text, mut owner) = (Vec::with_capacity(chars.len()), Vec::new());
    let mut index = 0;
    while let Some(&(c, run)) = chars.get(index) {
        index += 1;
        if c.is_whitespace() {
            if text.last() != Some(&' ') {
                text.push(' ');
                owner.push(run);
            }
        } else if c == '-'
            && chars.get(index).is_some_and(|(next, _)| *next == '\n')
            && text.last().is_some_and(|last: &char| last.is_alphabetic())
            && chars
                .get(index + 1)
                .is_some_and(|(next, _)| next.is_alphabetic())
        {
            index += 1;
        } else {
            text.push(c);
            owner.push(run);
        }
    }
    (text, owner)
}

fn needle(query: &str) -> Vec<char> {
    let mut needle = Vec::new();
    for c in fold(query) {
        if !c.is_whitespace() {
            needle.push(c);
        } else if needle.last() != Some(&' ') {
            needle.push(' ');
        }
    }
    if needle.iter().all(|c| *c == ' ') {
        needle.clear();
    }
    needle
}

fn position(text: &[char], needle: &[char], from: usize) -> Option<usize> {
    let first = needle.first()?;
    let last = text.len().checked_sub(needle.len())?;
    (from..=last).find(|at| text[*at] == *first && text[*at..].starts_with(needle))
}

/// A page's text as one string, ready to search again and again.
pub(crate) fn page_text(runs: &[TextRun]) -> Vec<char> {
    searched(runs).0
}

pub(crate) fn includes(text: &[char], query: &str) -> bool {
    position(text, &needle(query), 0).is_some()
}

/// `pdfFindMatchRuns`: which runs hold part of a match.
pub fn match_runs(runs: &[TextRun], query: &str) -> Vec<bool> {
    let mut hits = vec![false; runs.len()];
    let needle = needle(query);
    if needle.is_empty() {
        return hits;
    }
    let (text, owner) = searched(runs);
    let mut from = 0;
    while let Some(at) = position(&text, &needle, from) {
        from = at + needle.len();
        for run in &owner[at..from] {
            hits[*run] = true;
        }
    }
    hits
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(text: &str, ends_line: bool) -> TextRun {
        TextRun {
            text: text.into(),
            bounds: [0.; 4],
            edges: Vec::new(),
            rtl: false,
            ends_line,
        }
    }

    #[test]
    fn finds_words_across_runs_and_broken_lines() {
        let runs = [
            run("The “quick”", false),
            run(" brown", true),
            run("con-", true),
            run("tinued   ΣΑΣ", false),
        ];
        assert_eq!(
            match_runs(&runs, "\"QUICK\" br"),
            [true, true, false, false]
        );
        assert_eq!(
            match_runs(&runs, "continued σας"),
            [false, false, true, true]
        );
        assert!(includes(&page_text(&runs), "brown continued"));
        assert!(!includes(&page_text(&runs), "  "));
    }
}
