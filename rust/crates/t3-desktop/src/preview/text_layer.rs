//! The text over a document's drawn pages: what the pointer is over, what is selected and what
//! a copy takes.

use std::collections::HashMap;
use std::rc::Rc;

use gpui_kit::{App, ClipboardItem};
use t3_preview::protocol::PageText;

/// A character of a page: its run and its place in the run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Caret {
    page: usize,
    run: usize,
    at: usize,
}

/// A place on a page, as fractions of its size, and that size on screen.
#[derive(Clone, Copy)]
pub struct Spot {
    pub page: usize,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

#[derive(Default)]
pub struct TextLayer {
    pub texts: HashMap<usize, Rc<PageText>>,
    selection: Option<(Caret, Caret)>,
    selecting: bool,
    pub over_text: bool,
}

impl TextLayer {
    /// The character at a spot. Without `near`, only one the pointer is over.
    fn caret(&self, spot: Spot, near: bool) -> Option<Caret> {
        let Spot {
            page,
            x,
            y,
            width,
            height,
        } = spot;
        let text = self.texts.get(&page)?;
        let outside =
            |at: f32, start: f32, length: f32| (start - at).max(at - start - length).max(0.);
        let far = |[left, top, wide, tall]: [f32; 4]| {
            // Lines count more than the distance along one.
            outside(y, top, tall) * height * 8. + outside(x, left, wide) * width
        };
        let runs = text.runs.iter().enumerate();
        let (run, distance) = runs
            .map(|(index, run)| (index, far(run.bounds)))
            .min_by(|a, b| a.1.total_cmp(&b.1))?;
        if !near && distance > 0. {
            return None;
        }
        let [left, _, wide, _] = text.runs[run].bounds;
        let within = (x - left) / wide.max(f32::EPSILON);
        let within = if text.runs[run].rtl {
            1. - within
        } else {
            within
        };
        let edges = &text.runs[run].edges;
        let mut start = 0.;
        let at = edges.iter().position(|edge| {
            let middle = f32::midpoint(start, *edge);
            start = *edge;
            within < middle
        });
        Some(Caret {
            page,
            run,
            at: at.unwrap_or(edges.len()),
        })
    }

    /// The selected part of a run, as character places.
    fn selected(&self, page: usize, run: usize, length: usize) -> Option<(usize, usize)> {
        let (a, b) = self.selection?;
        let (start, end) = (a.min(b), a.max(b));
        let here = (page, run);
        if here < (start.page, start.run) || here > (end.page, end.run) {
            return None;
        }
        let from = if here == (start.page, start.run) {
            start.at
        } else {
            0
        };
        let to = if here == (end.page, end.run) {
            end.at
        } else {
            length
        };
        (from < to).then_some((from, to))
    }

    /// The selected boxes of a page, as fractions of it.
    pub fn marks(&self, page: usize) -> Vec<[f32; 4]> {
        let runs = self.texts.get(&page).into_iter();
        let runs = runs.flat_map(|text| text.runs.iter().enumerate());
        let mark = |(at, run): (usize, &t3_preview::protocol::TextRun)| {
            let (from, to) = self.selected(page, at, run.edges.len())?;
            let [x, y, w, h] = run.bounds;
            let start = if from == 0 { 0. } else { run.edges[from - 1] };
            let end = run.edges[to - 1];
            let left = if run.rtl { 1. - end } else { start };
            Some([x + w * left, y, w * (end - start), h])
        };
        runs.filter_map(mark).collect()
    }

    pub fn has_selection(&self) -> bool {
        self.selection.is_some()
    }

    /// Forgets the text of pages that are neither `near` nor selected.
    pub fn keep(&mut self, near: impl Fn(usize) -> bool) {
        let pages = (self.selection).map(|(a, b)| a.min(b).page..=a.max(b).page);
        let selected = |page: &usize| pages.as_ref().is_some_and(|pages| pages.contains(page));
        self.texts.retain(|page, _| near(*page) || selected(page));
    }

    pub fn select_all(&mut self) {
        let with_text = self.texts.iter().filter(|(_, text)| !text.runs.is_empty());
        let pages: Vec<usize> = with_text.map(|(page, _)| *page).collect();
        let (Some(first), Some(last)) = (pages.iter().min(), pages.iter().max()) else {
            return;
        };
        let runs = &self.texts[last].runs;
        let start = Caret {
            page: *first,
            run: 0,
            at: 0,
        };
        let end = Caret {
            page: *last,
            run: runs.len() - 1,
            at: runs[runs.len() - 1].edges.len(),
        };
        self.selection = Some((start, end));
    }

    fn text(&self) -> String {
        let mut pages: Vec<_> = self.texts.iter().collect();
        pages.sort_by_key(|(page, _)| **page);
        let mut copied = String::new();
        for (page, text) in pages {
            for (index, run) in text.runs.iter().enumerate() {
                let Some((from, to)) = self.selected(*page, index, run.edges.len()) else {
                    continue;
                };
                copied.extend(run.text.chars().skip(from).take(to - from));
                if run.ends_line && to == run.edges.len() {
                    copied.push('\n');
                }
            }
        }
        copied
    }

    pub fn copy(&self, cx: &mut App) {
        let copied = self.text();
        if !copied.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(copied.trim_end().to_owned()));
        }
    }

    pub fn press(&mut self, spot: Option<Spot>, clicks: usize) {
        let caret = spot.and_then(|spot| self.caret(spot, false));
        self.selecting = caret.is_some();
        self.selection = caret.map(|caret| (caret, caret));
        if clicks > 1
            && let Some(caret) = caret
            && let Some(text) = self.texts.get(&caret.page)
        {
            // A double click takes the word.
            let chars: Vec<char> = text.runs[caret.run].text.chars().collect();
            let word = |c: &char| c.is_alphanumeric() || *c == '_';
            let at = caret.at.min(chars.len());
            let before = chars[..at].iter().rev().take_while(|c| word(c)).count();
            let after = chars[at..].iter().take_while(|c| word(c)).count();
            let whole = |at| Caret { at, ..caret };
            self.selection = Some((whole(at - before), whole(at + after)));
            self.selecting = false;
        }
    }

    /// Whether the pointer's move changed what shows.
    pub fn drag(&mut self, spot: Option<Spot>) -> bool {
        if self.selecting {
            let caret = spot.and_then(|spot| self.caret(spot, true));
            if let (Some(caret), Some((_, end))) = (caret, &mut self.selection)
                && *end != caret
            {
                *end = caret;
                return true;
            }
            return false;
        }
        let over = spot.is_some_and(|spot| self.caret(spot, false).is_some());
        std::mem::replace(&mut self.over_text, over) != over
    }

    /// Whether the release changed what shows.
    pub fn release(&mut self) -> bool {
        self.selecting = false;
        let empty = self.selection.is_some_and(|(a, b)| a == b);
        if empty {
            self.selection = None;
        }
        empty
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use t3_preview::protocol::TextRun;

    #[test]
    fn selects_and_copies_across_runs_in_both_directions() {
        let run = |text: &str, x: f32, rtl: bool, ends_line: bool| TextRun {
            text: text.into(),
            bounds: [x, 0.1, 0.4, 0.1],
            edges: vec![0.25, 0.5, 0.75, 1.],
            rtl,
            ends_line,
        };
        let mut layer = TextLayer::default();
        let runs = vec![run("abcd", 0., false, false), run("efgh", 0.5, true, true)];
        let text = PageText {
            runs,
            links: Vec::new(),
        };
        layer.texts.insert(0, Rc::new(text));
        let spot = |x| {
            Some(Spot {
                page: 0,
                x,
                y: 0.15,
                width: 100.,
                height: 100.,
            })
        };
        layer.press(spot(0.2), 1);
        // The second run reads from its right side, so this takes only its first character.
        assert!(layer.drag(spot(0.8)));
        assert!(!layer.release());
        assert_eq!(layer.text(), "cde");
        let marks = layer.marks(0);
        assert_eq!(marks[0], [0.2, 0.1, 0.2, 0.1]);
        assert!((marks[1][0] - 0.8).abs() < 1e-6, "{marks:?}");
        layer.press(spot(0.45), 1);
        assert!(!layer.has_selection());
    }
}
