//! `sheet-cells.ts` and the engine's `selectionKeyReducer`: which cells a press or key selects.

use t3_preview::protocol::Cells;

/// The sheet's last cell: row 1,048,576 in column XFD.
pub const LAST: Cell = Cell {
    row: 1_048_575,
    column: 16_383,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cell {
    pub row: u32,
    pub column: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Selection {
    pub anchor: Cell,
    pub focus: Cell,
}

/// Runs of hidden rows or columns, with their last one.
type Spans = [(u32, u32)];

/// What a sheet's selection has to go around.
#[derive(Clone, Debug, Default)]
pub struct Layout {
    pub merges: Vec<Cells>,
    pub hidden_rows: Vec<(u32, u32)>,
    pub hidden_columns: Vec<(u32, u32)>,
}

pub fn cell(row: u32, column: u32) -> Cell {
    Cell { row, column }
}

impl Selection {
    pub fn at(cell: Cell) -> Self {
        Self {
            anchor: cell,
            focus: cell,
        }
    }

    pub fn cells(&self) -> Cells {
        Cells {
            top: self.anchor.row.min(self.focus.row),
            left: self.anchor.column.min(self.focus.column),
            bottom: self.anchor.row.max(self.focus.row),
            right: self.anchor.column.max(self.focus.column),
        }
    }

    fn single(&self) -> bool {
        self.anchor == self.focus
    }
}

pub fn contains(cells: &Cells, cell: Cell) -> bool {
    (cells.top..=cells.bottom).contains(&cell.row)
        && (cells.left..=cells.right).contains(&cell.column)
}

fn overlaps(a: &Cells, b: &Cells) -> bool {
    a.left <= b.right && a.right >= b.left && a.top <= b.bottom && a.bottom >= b.top
}

fn union(a: Cells, b: &Cells) -> Cells {
    Cells {
        top: a.top.min(b.top),
        left: a.left.min(b.left),
        bottom: a.bottom.max(b.bottom),
        right: a.right.max(b.right),
    }
}

fn hidden(index: u32, spans: &Spans) -> Option<(u32, u32)> {
    spans
        .iter()
        .copied()
        .find(|(start, end)| (*start..=*end).contains(&index))
}

/// The next index in a direction, inside `0..=last`.
fn step(index: u32, forward: bool, last: u32) -> Option<u32> {
    if forward {
        (index < last).then(|| index + 1)
    } else {
        index.checked_sub(1)
    }
}

/// The first visible index from here on in a direction.
fn seen(from: Option<u32>, forward: bool, spans: &Spans, last: u32) -> Option<u32> {
    let mut at = from;
    while let Some(index) = at {
        let Some((start, end)) = hidden(index, spans) else {
            return Some(index);
        };
        at = step(if forward { end } else { start }, forward, last);
    }
    None
}

/// Where a move along one axis lands once past any hidden run it ended in.
fn clear(from: u32, to: u32, spans: &Spans, last: u32) -> u32 {
    let Some((start, end)) = hidden(to, spans).filter(|_| to != from) else {
        return to;
    };
    let forward = to > from;
    if let Some(on) = seen(
        step(if forward { end } else { start }, forward, last),
        forward,
        spans,
        last,
    ) {
        return on;
    }
    // At a hidden edge: the nearest visible one back toward where it started.
    let back = step(if forward { start } else { end }, !forward, last);
    seen(back, !forward, spans, last)
        .filter(|back| if forward { *back > from } else { *back < from })
        .unwrap_or(from)
}

impl Layout {
    /// The merged cell that holds a cell.
    pub fn merge(&self, cell: Cell) -> Option<&Cells> {
        self.merges.iter().find(|merge| contains(merge, cell))
    }

    fn same_merge(&self, a: Cell, b: Cell) -> bool {
        self.merges
            .iter()
            .any(|merge| contains(merge, a) && contains(merge, b))
    }

    /// Grows a range until it covers every merged cell it touches.
    pub fn cover(&self, range: Cells) -> Cells {
        let mut grown = range;
        for _ in 0..2 {
            let touched = self.merges.iter().fold(grown, |grown, merge| {
                if overlaps(&grown, merge) {
                    union(grown, merge)
                } else {
                    grown
                }
            });
            if touched == grown {
                return grown;
            }
            grown = touched;
        }
        self.sweep(grown)
    }

    /// Each side of an overlap comes true once as the range grows, so sorted edges find a long
    /// chain of merged cells without reading them all again for every link.
    fn sweep(&self, mut grown: Cells) -> Cells {
        type Edge = fn(&Cells) -> i64;
        let sides: [(Edge, Edge); 4] = [
            (|merge| merge.top.into(), |range| range.bottom.into()),
            (
                |merge| -i64::from(merge.bottom),
                |range| -i64::from(range.top),
            ),
            (|merge| merge.left.into(), |range| range.right.into()),
            (
                |merge| -i64::from(merge.right),
                |range| -i64::from(range.left),
            ),
        ];
        let mut sweeps = sides.map(|(edge, reach)| {
            let edges = self.merges.iter().enumerate();
            let mut edges: Vec<(i64, usize)> = edges.map(|(at, merge)| (edge(merge), at)).collect();
            edges.sort_unstable();
            (edges.into_iter().peekable(), reach)
        });
        let mut crossed = vec![0_u8; self.merges.len()];
        loop {
            let before = grown;
            for (edges, reach) in &mut sweeps {
                while let Some((_, at)) = edges.next_if(|(edge, _)| *edge <= reach(&grown)) {
                    crossed[at] += 1;
                    if crossed[at] == 4 {
                        grown = union(grown, &self.merges[at]);
                    }
                }
            }
            if before == grown {
                return grown;
            }
        }
    }

    /// Selects a cell, or the first visible cell of the merged cell that holds it.
    pub fn select(&self, cell: Cell) -> Selection {
        let first = |range: &Cells| {
            let visible = |start, spans: &Spans, last| {
                seen(Some(start), true, spans, last)
                    .or_else(|| seen(step(start, false, last), false, spans, last))
                    .unwrap_or(start)
            };
            Cell {
                row: visible(range.top, &self.hidden_rows, LAST.row),
                column: visible(range.left, &self.hidden_columns, LAST.column),
            }
        };
        let landed = first(self.merge(cell).unwrap_or(&Selection::at(cell).cells()));
        Selection::at(self.merge(landed).map_or(landed, first))
    }

    /// Extends a selection as a drag or Shift+click does; a cell in the anchor's own merged cell
    /// selects just that.
    pub fn extend(&self, from: Selection, cell: Cell) -> Selection {
        let focus = if self.same_merge(from.anchor, cell) {
            from.anchor
        } else {
            cell
        };
        Selection {
            anchor: from.anchor,
            focus,
        }
    }

    /// The first cell of a merged cell, unless that is hidden.
    fn focus(&self, cell: Cell, merge: Option<&Cells>) -> Cell {
        merge
            .filter(|merge| {
                hidden(merge.top, &self.hidden_rows).is_none()
                    && hidden(merge.left, &self.hidden_columns).is_none()
            })
            .map_or(cell, |merge| Cell {
                row: merge.top,
                column: merge.left,
            })
    }

    /// Moves a selection around merged cells. `extend` is false for the moves that jump.
    fn settle(&self, previous: Selection, next: Selection, extend: bool) -> Selection {
        if !next.single() {
            return if extend {
                self.step_range(previous, next)
            } else {
                next
            };
        }
        let Some(merge) = self.merge(next.focus) else {
            return next;
        };
        if previous.anchor == next.focus
            || (!extend && !previous.single())
            || !contains(merge, previous.focus)
        {
            return Selection::at(self.focus(next.focus, Some(merge)));
        }
        let over = |from: u32, to: u32, low: u32, high: u32, last: u32| {
            past(from, to, low, high).clamp(0, last.into()) as u32
        };
        let (from, to) = (previous.focus, next.focus);
        let cell = Cell {
            row: over(from.row, to.row, merge.top, merge.bottom, LAST.row),
            column: over(from.column, to.column, merge.left, merge.right, LAST.column),
        };
        Selection::at(self.focus(cell, self.merge(cell)))
    }

    /// One Shift+arrow step of a range. A step that merged cells swallow goes past the covered
    /// edge when growing, or back to the farthest focus that drops a merged cell when shrinking.
    fn step_range(&self, previous: Selection, next: Selection) -> Selection {
        let Selection { anchor, focus } = next;
        let alone = Selection::at(anchor);
        let rows = focus.row != previous.focus.row;
        if rows == (focus.column != previous.focus.column) {
            return next;
        }
        let along = |cell: Cell| if rows { cell.row } else { cell.column };
        let ends = |cells: &Cells| {
            if rows {
                (cells.top, cells.bottom)
            } else {
                (cells.left, cells.right)
            }
        };
        let at = |index: u32| Selection {
            anchor,
            focus: if rows {
                cell(index, focus.column)
            } else {
                cell(focus.row, index)
            },
        };
        let cover = |index: u32| self.cover(at(index).cells());
        let (from, to, start) = (along(previous.focus), along(focus), along(anchor));
        let covered = cover(from);
        let inside = self.same_merge(anchor, focus);
        if covered != cover(to) {
            return if inside { alone } else { next };
        }
        let growing = if to > from { to > start } else { to < start };
        if !growing && inside {
            return alone;
        }
        let (low, high) = ends(&covered);
        let step_past = || {
            let edge = u32::try_from(past(from, to, low, high)).ok();
            edge.filter(|edge| *edge <= along(LAST))
                .map_or(previous, at)
        };
        if growing {
            return step_past();
        }
        if covered == cover(start) {
            // Only the anchor's own merged cell turns the range to its far side.
            let own = self.merge(anchor).map(ends);
            return if own == Some((low, high)) {
                step_past()
            } else {
                next
            };
        }
        // The covered range only grows with the distance from the anchor.
        let (mut near, mut far) = (start, to);
        while far.abs_diff(near) > 1 {
            let middle = u32::midpoint(near, far);
            if covered == cover(middle) {
                far = middle;
            } else {
                near = middle;
            }
        }
        if self.same_merge(anchor, at(near).focus) {
            alone
        } else {
            at(near)
        }
    }

    /// Moves a selection's focus off hidden rows and columns, on in the direction it moved.
    fn skip_hidden(&self, from: Cell, selection: Selection) -> Selection {
        let to = selection.focus;
        let focus = Cell {
            row: clear(from.row, to.row, &self.hidden_rows, LAST.row),
            column: clear(from.column, to.column, &self.hidden_columns, LAST.column),
        };
        if focus == to {
            return selection;
        }
        if selection.single() {
            let merge = self.merge(focus);
            if merge.is_some_and(|merge| contains(merge, from)) {
                return Selection::at(from);
            }
            return Selection::at(self.focus(focus, merge));
        }
        self.extend(selection, focus)
    }

    /// What a key selects, if it moves the selection. `used` is the sheet's last used cell.
    pub fn key(
        &self,
        from: Selection,
        key: &str,
        [shift, command]: [bool; 2],
        used: Option<Cells>,
        page: u32,
    ) -> Option<Selection> {
        let used = used.unwrap_or_default();
        let last = cell(
            used.bottom.max(from.focus.row),
            used.right.max(from.focus.column),
        );
        let Cell { row, column } = from.focus;
        let down = |by: u32| cell((row + by).min(last.row), column);
        let up = |by: u32| cell(row.saturating_sub(by), column);
        let (to, extend) = match key {
            "up" if command => (cell(0, column), shift),
            "down" if command => (cell(last.row, column), shift),
            "left" if command => (cell(row, 0), shift),
            "right" if command => (cell(row, last.column), shift),
            "up" => (up(1), shift),
            "down" => (down(1), shift),
            "left" => (cell(row, column.saturating_sub(1)), shift),
            "right" => (cell(row, (column + 1).min(last.column)), shift),
            "enter" if shift => (up(1), false),
            "enter" => (down(1), false),
            "home" => (cell(if command { 0 } else { row }, 0), false),
            "pagedown" => (down(page), shift),
            "pageup" => (up(page), shift),
            "a" if command => {
                let all = Selection {
                    anchor: cell(0, 0),
                    focus: last,
                };
                return Some(self.moved(from, all, false));
            }
            _ => return None,
        };
        let next = Selection {
            anchor: if extend { from.anchor } else { to },
            focus: to,
        };
        Some(self.moved(from, next, !command))
    }

    fn moved(&self, from: Selection, next: Selection, extend: bool) -> Selection {
        self.skip_hidden(from.focus, self.settle(from, next, extend))
    }
}

/// One step along an axis: past the merged cell's far edge in the direction of the move.
fn past(from: u32, to: u32, low: u32, high: u32) -> i64 {
    match to.cmp(&from) {
        std::cmp::Ordering::Greater => i64::from(high) + 1,
        std::cmp::Ordering::Less => i64::from(low) - 1,
        std::cmp::Ordering::Equal => from.into(),
    }
}

/// The web's own cases (`sheet-cells.test.ts`).
#[cfg(test)]
mod tests {
    use super::*;

    fn area(top: u32, left: u32, bottom: u32, right: u32) -> Cells {
        Cells {
            top,
            left,
            bottom,
            right,
        }
    }

    fn merged(merges: &[Cells]) -> Layout {
        Layout {
            merges: merges.to_vec(),
            ..Layout::default()
        }
    }

    fn whole() -> Cells {
        area(0, 0, LAST.row, LAST.column)
    }

    fn press(layout: &Layout, from: Selection, keys: &[&str], mods: [bool; 2]) -> Selection {
        press_in(layout, from, keys, mods, whole())
    }

    fn press_in(
        layout: &Layout,
        from: Selection,
        keys: &[&str],
        mods: [bool; 2],
        used: Cells,
    ) -> Selection {
        keys.iter().fold(from, |from, key| {
            layout.key(from, key, mods, Some(used), 10).unwrap()
        })
    }

    fn range(anchor: Cell, focus: Cell) -> Selection {
        Selection { anchor, focus }
    }

    const SHIFT: [bool; 2] = [true, false];

    #[test]
    fn a_press_finds_the_visible_cell_of_a_merge() {
        let mut layout = merged(&[area(4, 2, 4, 4)]);
        layout.hidden_rows = vec![(2, 3)];
        assert_eq!(layout.select(cell(2, 3)), Selection::at(cell(4, 2)));
        layout.merges.insert(0, area(2, 3, 3, 4));
        assert_eq!(layout.select(cell(2, 3)), Selection::at(cell(4, 2)));
        let mut end = merged(&[area(LAST.row - 3, 2, LAST.row - 2, 4)]);
        end.hidden_rows = vec![(LAST.row - 1, LAST.row)];
        let landed = Selection::at(cell(LAST.row - 3, 2));
        assert_eq!(end.select(cell(LAST.row, 3)), landed);
    }

    #[test]
    fn a_range_steps_past_merges_and_back() {
        let layout = merged(&[area(0, 0, 0, 2), area(0, 4, 0, 6)]);
        let start = Selection::at(cell(0, 0));
        let to_d1 = press(&layout, start, &["right"], SHIFT);
        assert_eq!(to_d1, range(cell(0, 0), cell(0, 3)));
        let to_h1 = press(&layout, to_d1, &["right", "right"], SHIFT);
        assert_eq!(to_h1, range(cell(0, 0), cell(0, 7)));
        assert_eq!(press(&layout, to_h1, &["left", "left"], SHIFT), to_d1);
        assert_eq!(press(&layout, to_d1, &["left"], SHIFT), start);
        let all = range(cell(0, 0), cell(0, 2));
        assert_eq!(press(&layout, all, &["left"], SHIFT), start);
        // Without Shift, an arrow leaves the merged cell the range ended in.
        let to_e1 = range(cell(0, 0), cell(0, 4));
        let out = press(&layout, to_e1, &["right"], [false, false]);
        assert_eq!(out, Selection::at(cell(0, 7)));

        let layout = merged(&[area(1, 1, 2, 3)]);
        let to_e4 = press(
            &layout,
            Selection::at(cell(1, 1)),
            &["right", "down"],
            SHIFT,
        );
        assert_eq!(to_e4, range(cell(1, 1), cell(3, 4)));
        let keys = ["up", "up", "down", "left", "left"];
        let back = press(&layout, to_e4, &keys, SHIFT);
        assert_eq!(back, range(cell(1, 1), cell(1, 0)));
    }

    #[test]
    fn a_range_shrinks_out_of_merges_it_does_not_start_in() {
        let layout = merged(&[area(0, 2, 0, 4), area(1, 3, 1, 5)]);
        let from = range(cell(0, 0), cell(1, 5));
        let shrunk = press(&layout, from, &["left"], SHIFT);
        assert_eq!(shrunk, range(cell(0, 0), cell(1, 1)));

        let layout = merged(&[area(0, 2, 0, 4)]);
        let used = area(0, 0, 1, 4);
        let from = Selection::at(cell(1, 3));
        let to_e1 = press_in(&layout, from, &["up"], SHIFT, used);
        let jumped = press_in(&layout, to_e1, &["right"], [true, true], used);
        let back = press_in(&layout, jumped, &["left"], SHIFT, used);
        assert_eq!(back, range(cell(1, 3), cell(0, 3)));
    }

    #[test]
    fn a_range_skips_hidden_columns_and_stops_at_the_edge() {
        let mut layout = merged(&[area(0, 0, 0, 2)]);
        layout.hidden_columns = vec![(3, 3)];
        let to = press(&layout, Selection::at(cell(0, 0)), &["right"], SHIFT);
        assert_eq!(to, range(cell(0, 0), cell(0, 4)));

        let start = Selection::at(cell(0, LAST.column - 2));
        let layout = merged(&[area(0, LAST.column - 2, 0, LAST.column)]);
        assert_eq!(press(&layout, start, &["right"], SHIFT), start);
    }

    #[test]
    fn a_drag_inside_a_merge_selects_just_it() {
        let layout = merged(&[area(0, 1, 0, 3)]);
        let b1 = Selection::at(cell(0, 1));
        assert_eq!(layout.extend(b1, cell(0, 2)), b1);
        let left = press(&layout, b1, &["left"], [false, false]);
        assert_eq!(left, Selection::at(cell(0, 0)));
        let extended = press(&layout, b1, &["left"], SHIFT);
        assert_eq!(extended, range(cell(0, 1), cell(0, 0)));
    }

    #[test]
    fn a_jump_keeps_its_range() {
        let used = area(0, 0, 19, 4);
        let jump = [true, true];
        let title = merged(&[area(0, 0, 0, 4)]);
        let from = Selection::at(cell(0, 0));
        let column = press_in(&title, from, &["down"], jump, used);
        let table = press_in(&title, column, &["right"], jump, used);
        assert_eq!(table, range(cell(0, 0), cell(19, 4)));

        let layout = merged(&[area(0, 1, 0, 4)]);
        let to_b1 = press(&layout, from, &["right"], SHIFT);
        let landed = press_in(&layout, to_b1, &["right"], [false, true], used);
        assert_eq!(landed, Selection::at(cell(0, 1)));
    }

    #[test]
    fn a_range_covers_a_chain_of_merges() {
        // Listed against the way the range grows, so that no single pass finds them all.
        let chain: Vec<Cells> = (0..1000)
            .rev()
            .map(|at| area(at, at, at + 1, at + 1))
            .collect();
        let covered = merged(&chain).cover(area(0, 0, 0, 0));
        assert_eq!(covered, area(0, 0, 1000, 1000));
    }
}
