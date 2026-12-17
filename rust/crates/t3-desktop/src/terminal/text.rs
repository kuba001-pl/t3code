//! Reading the grid as text: logical lines (wrapped rows joined) for link detection, and find
//! (`ThreadTerminalDrawer.tsx` `changeFindQuery` / `stepFind`, `threadSearch.ts` matching).

use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::cell::Flags;

use super::emulator::Emulator;

/// One logical line: its text and the grid cell each character sits in.
pub struct LogicalLine {
    pub text: String,
    pub cells: Vec<Point>,
}

/// A find match: the grid line and the first and last column it covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Match {
    pub line: i32,
    pub start: usize,
    pub end: usize,
}

fn wraps(emulator: &Emulator, line: i32) -> bool {
    let grid = emulator.term.grid();
    let last = grid.columns().saturating_sub(1);
    grid[Line(line)][Column(last)]
        .flags
        .contains(Flags::WRAPLINE)
}

fn top_line(emulator: &Emulator) -> i32 {
    -(emulator.history_len() as i32)
}

fn bottom_line(emulator: &Emulator) -> i32 {
    emulator.size().rows as i32 - 1
}

/// The characters of one grid row and their columns (wide spacers skipped).
fn row(emulator: &Emulator, line: i32, text: &mut String, cells: &mut Vec<Point>) {
    let grid = emulator.term.grid();
    let row = &grid[Line(line)];
    for col in 0..grid.columns() {
        let cell = &row[Column(col)];
        if cell
            .flags
            .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
        {
            continue;
        }
        text.push(cell.c);
        cells.push(Point::new(Line(line), Column(col)));
    }
}

impl Emulator {
    /// The logical line through viewport row `row` (rows a soft wrap joined).
    pub fn logical_line(&self, viewport_row: usize) -> LogicalLine {
        let line = viewport_row as i32 - self.display_offset() as i32;
        let mut start = line;
        while start > top_line(self) && wraps(self, start - 1) {
            start -= 1;
        }
        let mut end = line;
        while end < bottom_line(self) && wraps(self, end) {
            end += 1;
        }
        let mut text = String::new();
        let mut cells = Vec::new();
        for line in start..=end {
            row(self, line, &mut text, &mut cells);
        }
        LogicalLine { text, cells }
    }

    /// Every match of `query` from the top of the history, line by line (`findMatches`).
    pub fn find(&self, query: &str) -> Vec<Match> {
        let mut matches = Vec::new();
        if query.is_empty() {
            return matches;
        }
        for line in top_line(self)..=bottom_line(self) {
            let mut text = String::new();
            let mut cells = Vec::new();
            row(self, line, &mut text, &mut cells);
            for (start, end) in occurrences(&text, query) {
                matches.push(Match {
                    line,
                    start: cells[start].column.0,
                    end: cells[end - 1].column.0,
                });
            }
        }
        matches
    }

    /// Scrolls a match into the middle of the view when it is outside it and selects it
    /// (`revealMatch`), which paints it in the selection colour.
    pub fn reveal(&mut self, found: Match) {
        let rows = self.size().rows as i32;
        let offset = self.display_offset() as i32;
        let top = -offset;
        if found.line < top || found.line >= top + rows {
            let wanted = (-(found.line - rows / 2)).clamp(0, self.history_len() as i32);
            self.term.scroll_display(Scroll::Delta(wanted - offset));
        }
        let mut selection = Selection::new(
            SelectionType::Simple,
            Point::new(Line(found.line), Column(found.start)),
            Side::Left,
        );
        selection.update(Point::new(Line(found.line), Column(found.end)), Side::Right);
        self.term.selection = Some(selection);
        self.version += 1;
    }

    /// The first and last screen rows (1-based from the top of history) the selection covers,
    /// trimmed to rows with text (`terminalSelectionLineRange`).
    pub fn selection_lines(&self) -> Option<(usize, usize)> {
        let range = self.term.selection.as_ref()?.to_range(&self.term)?;
        let base = top_line(self);
        let text_rows: Vec<i32> = (range.start.line.0..=range.end.line.0)
            .filter(|line| {
                let mut text = String::new();
                row(self, *line, &mut text, &mut Vec::new());
                !text.trim().is_empty()
            })
            .collect();
        let first = text_rows.first().copied().unwrap_or(range.start.line.0);
        let last = text_rows.last().copied().unwrap_or(first);
        Some(((first - base) as usize + 1, (last - base) as usize + 1))
    }
}

/// `foldThreadSearchCase` per character, so offsets stay character offsets.
fn fold(text: &str) -> Vec<char> {
    text.chars()
        .map(|c| {
            let mut lower = c.to_lowercase();
            let first = lower.next().unwrap_or(c);
            let folded = if lower.next().is_some() { c } else { first };
            match folded {
                'ς' => 'σ',
                '‘' | '’' => '\'',
                '“' | '”' => '"',
                other => other,
            }
        })
        .collect()
}

/// `scanThreadSearchOccurrences`: case-folded, and whitespace in the query matches any run of
/// whitespace. Character ranges, `end` exclusive.
pub fn occurrences(text: &str, query: &str) -> Vec<(usize, usize)> {
    let haystack = fold(text);
    let needle = fold(query);
    let mut out = Vec::new();
    if haystack.is_empty() || needle.is_empty() {
        return out;
    }
    let words: Vec<Vec<char>> = needle
        .split(|c| c.is_whitespace())
        .map(<[char]>::to_vec)
        .collect();
    if words.len() > 1 {
        let leading_space = words[0].is_empty();
        let mut start = 0;
        while start < haystack.len() {
            if leading_space && start > 0 && haystack[start - 1].is_whitespace() {
                start += 1;
                continue;
            }
            if let Some(end) = match_words(&haystack, start, &words) {
                out.push((start, end));
                start = end.max(start + 1);
            } else {
                start += 1;
            }
        }
        return out;
    }
    let mut start = 0;
    while start + needle.len() <= haystack.len() {
        if haystack[start..start + needle.len()] == needle[..] {
            out.push((start, start + needle.len()));
            start += needle.len();
        } else {
            start += 1;
        }
    }
    out
}

/// Matches `words` joined by whitespace runs at `start`; the end, exclusive.
fn match_words(haystack: &[char], start: usize, words: &[Vec<char>]) -> Option<usize> {
    let mut at = start;
    for (index, word) in words.iter().enumerate() {
        if index > 0 {
            let run = haystack[at..]
                .iter()
                .take_while(|c| c.is_whitespace())
                .count();
            if run == 0 {
                return None;
            }
            at += run;
        }
        if haystack.len() < at + word.len() || haystack[at..at + word.len()] != word[..] {
            return None;
        }
        at += word.len();
    }
    (at > start).then_some(at)
}

/// `formatThreadFindCount`.
pub fn count_label(active: Option<usize>, total: usize) -> String {
    if total == 0 {
        "0/0".to_owned()
    } else {
        format!("{}/{total}", active.unwrap_or(0).min(total - 1) + 1)
    }
}

#[cfg(test)]
mod tests {
    use super::super::emulator::GridSize;
    use super::*;

    #[test]
    fn occurrences_fold_case_and_whitespace() {
        assert_eq!(
            occurrences("Foo foo FOO", "foo"),
            vec![(0, 3), (4, 7), (8, 11)]
        );
        assert_eq!(occurrences("a   b ab", "a b"), vec![(0, 5)]);
        assert_eq!(occurrences("it’s", "it's"), vec![(0, 4)]);
        assert!(occurrences("abc", "").is_empty());
    }

    #[test]
    fn find_reveals_matches_in_history() {
        let mut emulator = Emulator::new(GridSize { cols: 20, rows: 3 });
        for n in 0..10 {
            emulator.advance(&format!("line {n}\r\n"));
        }
        let matches = emulator.find("line 2");
        assert_eq!(matches.len(), 1);
        emulator.reveal(matches[0]);
        assert!(emulator.display_offset() > 0);
        assert_eq!(emulator.selection_text().as_deref(), Some("line 2"));
        assert_eq!(count_label(Some(0), 1), "1/1");
        assert_eq!(count_label(None, 0), "0/0");
    }

    #[test]
    fn wrapped_rows_join_into_one_line() {
        let mut emulator = Emulator::new(GridSize { cols: 10, rows: 4 });
        emulator.advance("see https://example.com/abc\r\n");
        let line = emulator.logical_line(1);
        assert!(line.text.starts_with("see https://example.com/abc"));
        assert_eq!(line.cells[12].line.0, 1);
    }
}
