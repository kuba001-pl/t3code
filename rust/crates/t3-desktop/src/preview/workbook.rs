//! `Spreadsheet`: an Excel workbook drawn by the worker, with headers, a selection and tabs.

mod cells;
mod frame;

use std::cell::Cell as Shared;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Bounds, ClipboardItem, Context, CursorStyle, Entity, FocusHandle,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement, Pixels, Point, Render, ScrollEvent, SharedString,
    StatefulInteractiveElement, Styled, Task, Window, canvas, div, fill, point, px, rgb, size,
};
use t3_preview::protocol::{Cells, Grid, Kind, Reply, Request, SheetTab, Track};

use super::document::{SYSTEM_FONTS, installed};
use super::worker::{OPEN_TIME, REQUEST_TIME, Worker};
use super::{Source, notice, plural, redraw, texture};
use crate::i18n::t;
use crate::prefs::dp;
use crate::theme::{Theme, radius};
use crate::ui::{css_shadow, theme};
use cells::{Cell, LAST, Layout, Selection, cell, contains};
use frame::{HEADERS, Painted, Shown, Viewport};

/// The browser's scrollbars: the styled width of the upright one, and the height it gives the
/// other by itself.
const BARS: [f32; 2] = [6., 15.];
const THUMB: u32 = 0xd9_d9d9;
const HELD_THUMB: u32 = 0xbf_bfbf;
const MOST_COPIED: u64 = 200_000;

#[derive(Clone, Copy, PartialEq)]
enum Band {
    Row,
    Column,
    All,
}

/// What a held mouse button does.
#[derive(Clone, Copy)]
enum Held {
    Select {
        band: Option<Band>,
        /// The cell a press began on, whose link a release there opens.
        from: Option<Cell>,
    },
    Resize {
        track: Track,
        index: u32,
        edge: f32,
        start: f32,
        by: f32,
    },
    /// A scrollbar's thumb, and where on it the pointer is.
    Bar { side: usize, grip: f32 },
}

pub struct WorkbookView {
    source: Source,
    worker: Rc<Worker>,
    /// The worker stopped; a new one is reading the workbook, or could not.
    stopped: bool,
    tabs: Vec<SheetTab>,
    grid: Grid,
    layout: Rc<Layout>,
    /// "This sheet could not be opened."
    error: Option<&'static str>,
    notice: Option<&'static str>,
    selection: Selection,
    /// The selection with the merged cells it touches, and its first cell with its own.
    selected: [Cells; 2],
    scroll: [f32; 2],
    /// How far a jump went past the sheet's contents.
    reach: [f32; 2],
    end: Option<[f32; 2]>,
    painted: Option<Painted>,
    /// The frame that is being drawn, or that could not be.
    asked: Option<(Viewport, f32)>,
    drawing: Option<Task<()>>,
    place: Rc<Shared<Option<Bounds<Pixels>>>>,
    held: Option<Held>,
    cursor: Option<CursorStyle>,
    showing: Task<()>,
    revealing: Task<()>,
    resizing: Option<Task<()>>,
    copying: Task<()>,
    focus: FocusHandle,
    tab_focus: Vec<FocusHandle>,
    font: SharedString,
}

fn layout_of(grid: &mut Grid) -> Rc<Layout> {
    Rc::new(Layout {
        merges: std::mem::take(&mut grid.merges),
        hidden_rows: std::mem::take(&mut grid.hidden_rows),
        hidden_columns: std::mem::take(&mut grid.hidden_columns),
    })
}

impl WorkbookView {
    pub fn new(
        source: Source,
        tabs: Vec<SheetTab>,
        mut grid: Grid,
        worker: Rc<Worker>,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.on_release(|this, cx| {
            if let Some(painted) = this.painted.take() {
                cx.drop_image(painted.image, None);
            }
        })
        .detach();
        let mut this = Self {
            source,
            worker,
            stopped: false,
            tab_focus: tabs.iter().map(|_| cx.focus_handle()).collect(),
            tabs,
            layout: layout_of(&mut grid),
            scroll: grid.start,
            grid,
            error: None,
            notice: None,
            selection: Selection::default(),
            selected: <[Cells; 2]>::default(),
            reach: [0., 0.],
            end: None,
            painted: None,
            asked: None,
            drawing: None,
            place: Rc::default(),
            held: None,
            cursor: None,
            showing: Task::ready(()),
            revealing: Task::ready(()),
            resizing: None,
            copying: Task::ready(()),
            focus: cx.focus_handle(),
            font: installed(&SYSTEM_FONTS, cx),
        };
        this.select(Selection::default(), cx);
        this
    }

    /// The scrolled area without its scrollbars, headers included.
    fn client(&self) -> [f32; 2] {
        let size = self.place.get().unwrap_or_default().size;
        [
            (f32::from(size.width) - BARS[0]).max(0.),
            (f32::from(size.height) - BARS[1]).max(0.),
        ]
    }

    fn view(&self) -> Viewport {
        let client = self.client();
        Viewport {
            at: self.scroll,
            size: [0, 1].map(|side| (client[side] - HEADERS[side]).max(0.)),
        }
    }

    fn panes(&self) -> [f32; 2] {
        let painted = self.painted.as_ref();
        painted.map_or([0., 0.], |painted| painted.frame.panes)
    }

    /// How far the sheet scrolls. It grows as the reader goes past its contents.
    fn furthest(&self) -> [f32; 2] {
        let (client, panes) = (self.client(), self.panes());
        [0, 1].map(|side| {
            let end = self
                .end
                .map_or(f32::INFINITY, |end| end[side] + panes[side]);
            let inside = (self.grid.content[side])
                .max(self.reach[side])
                .max(self.scroll[side] + client[side]);
            (HEADERS[side] + (inside + client[side]).min(end) - client[side]).max(0.)
        })
    }

    fn scroll_to(&mut self, to: [f32; 2]) -> bool {
        let furthest = self.furthest();
        let to = [0, 1].map(|side| to[side].clamp(0., furthest[side]));
        let moved = to != self.scroll;
        self.scroll = to;
        moved
    }

    /// Shows another sheet, or the same one again in a new worker.
    fn opened(&mut self, mut grid: Grid, target: Option<Cell>, cx: &mut Context<Self>) {
        let same = grid.sheet == self.grid.sheet && target.is_none();
        self.layout = layout_of(&mut grid);
        let start = if same { self.scroll } else { grid.start };
        self.grid = grid;
        self.forget(cx);
        self.held = None;
        self.cursor = None;
        self.error = None;
        if same {
            cx.notify();
            return;
        }
        self.notice = None;
        self.reach = [0., 0.];
        self.scroll = start;
        self.select(Selection::default(), cx);
        if let Some(target) = target {
            self.select(self.layout.select(target), cx);
            self.reveal(cx);
        }
    }

    /// The frame shown no longer fits the sheet.
    fn forget(&mut self, cx: &mut Context<Self>) {
        if let Some(painted) = self.painted.take() {
            cx.drop_image(painted.image, None);
        }
        self.drawing = None;
        self.asked = None;
        self.end = None;
    }

    fn show(&mut self, sheet: u32, target: Option<Cell>, cx: &mut Context<Self>) {
        if self.stopped {
            return self.reopen(sheet, target, None, cx);
        }
        if sheet == self.grid.sheet {
            self.showing = Task::ready(());
            return;
        }
        let request = Request::Sheet { index: sheet };
        let answer = self.worker.ask(request, Arc::default(), REQUEST_TIME);
        self.showing = cx.spawn(async move |this, cx| {
            let answer = answer.await;
            let _ = this.update(cx, |this, cx| {
                match answer {
                    Ok((Reply::Grid(grid), _)) => return this.opened(grid, target, cx),
                    Err(_) => {
                        let shown = this.grid.sheet;
                        let error = t("This sheet could not be opened.");
                        this.reopen(shown, None, Some(error), cx);
                    }
                    Ok(_) => {}
                }
                this.error = Some(t("This sheet could not be opened."));
                cx.notify();
            });
        });
    }

    /// A worker that stopped on one sheet leaves the others readable: the workbook opens in a
    /// new one, on the sheet to show.
    fn reopen(
        &mut self,
        sheet: u32,
        target: Option<Cell>,
        error: Option<&'static str>,
        cx: &mut Context<Self>,
    ) {
        self.stopped = true;
        self.drawing = None;
        let read = (self.source.read.clone())(u64::MAX, cx);
        let name = self.source.name.clone();
        let worker = Rc::new(Worker::start());
        let opening = async move {
            let bytes = read.await.ok()?;
            let kind = Kind::Office;
            let open = worker.ask(Request::Open { kind, name }, bytes, OPEN_TIME);
            let Ok((Reply::Workbook { grid, .. }, _)) = open.await else {
                return None;
            };
            if grid.sheet == sheet {
                return Some((worker, grid));
            }
            let request = Request::Sheet { index: sheet };
            match worker.ask(request, Arc::default(), REQUEST_TIME).await {
                Ok((Reply::Grid(grid), _)) => Some((worker, grid)),
                _ => None,
            }
        };
        self.showing = cx.spawn(async move |this, cx| {
            let opened = opening.await;
            let _ = this.update(cx, |this, cx| {
                let Some((worker, grid)) = opened else {
                    this.error = Some(t("This sheet could not be opened."));
                    cx.notify();
                    return;
                };
                this.worker = worker;
                this.stopped = false;
                this.opened(grid, target, cx);
                this.error = error;
            });
        });
    }

    /// Asks for a frame where the last one does not reach.
    fn follow(&mut self, scale: f32, cx: &Context<Self>) {
        let view = self.view();
        if self.stopped || self.drawing.is_some() || view.size.iter().any(|side| *side <= 0.) {
            return;
        }
        let fits = self.painted.as_ref().is_some_and(|painted| {
            painted.viewport.nearest(&view) == view.at && painted.asked == (view.size, scale)
        });
        if fits || self.asked == Some((view, scale)) {
            return;
        }
        self.asked = Some((view, scale));
        let wider = view.buffered(self.end, self.panes());
        let (worker, sheet) = (self.worker.clone(), self.grid.sheet);
        self.drawing = Some(cx.spawn(async move |this, cx| {
            let mut answer = Ok((Reply::Ready, Vec::new()));
            // Where the engine refuses the larger part, it draws just what shows.
            for viewport in [wider, view] {
                let request = Request::Frame {
                    sheet,
                    at: viewport.at,
                    size: viewport.size,
                    scale,
                };
                answer = worker.ask(request, Arc::default(), REQUEST_TIME).await;
                if let Ok((Reply::Frame(frame), bytes)) = answer {
                    let _ = this.update(cx, |this, cx| {
                        this.drawing = None;
                        if let Some(image) = texture(frame.width, frame.height, bytes) {
                            this.drawn(
                                Painted {
                                    viewport,
                                    asked: (view.size, scale),
                                    frame,
                                    image,
                                },
                                cx,
                            );
                        }
                        cx.notify();
                    });
                    return;
                }
                if answer.is_err() {
                    break;
                }
            }
            let _ = this.update(cx, |this, cx| {
                this.drawing = None;
                this.notice = Some(if answer.is_ok() {
                    t("These cells could not be drawn. Try scrolling to another area.")
                } else {
                    t("These cells could not be drawn.")
                });
                if answer.is_err() {
                    // Not at once on the same cells, which would stop it again.
                    this.stopped = true;
                }
                cx.notify();
            });
        }));
    }

    fn drawn(&mut self, painted: Painted, cx: &mut Context<Self>) {
        let view = self.view();
        let keep = self.painted.as_ref().is_some_and(|shown| {
            shown.asked == painted.asked
                && shown.viewport.covers(&view)
                && !painted.viewport.covers(&view)
        });
        if keep {
            cx.drop_image(painted.image, None);
            return;
        }
        self.notice = None;
        self.end = painted.frame.end;
        if let Some(old) = self.painted.replace(painted) {
            cx.drop_image(old.image, None);
        }
    }

    fn shown(&self) -> Option<Shown> {
        let frozen = self.grid.frozen;
        let painted = self.painted.as_ref();
        painted.map(|painted| painted.shown(&self.view(), frozen))
    }

    fn select(&mut self, selection: Selection, cx: &mut Context<Self>) {
        // A newer selection replaces a jump that still waits for its cell's place.
        self.revealing = Task::ready(());
        self.selection = selection;
        let anchor = Selection::at(selection.anchor);
        self.selected = [selection, anchor].map(|cells| self.layout.cover(cells.cells()));
        cx.notify();
    }

    /// Scrolls as little as it takes to show the selection's moving end.
    fn reveal(&mut self, cx: &mut Context<Self>) {
        if self.stopped {
            return;
        }
        let Cell { row, column } = self.selection.focus;
        let sheet = self.grid.sheet;
        let request = Request::Cell { sheet, row, column };
        let answer = self.worker.ask(request, Arc::default(), REQUEST_TIME);
        self.revealing = cx.spawn(async move |this, cx| {
            let Ok((Reply::Cell { start, next }, _)) = answer.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                let (view, client, panes) = (this.view(), this.client(), this.panes());
                let [rows, columns] = this.grid.frozen;
                let fixed = [column < columns, row < rows];
                let to = [0, 1].map(|side| {
                    let (now, visible) = (this.scroll[side], view.size[side] - panes[side]);
                    if fixed[side] {
                        now
                    } else if start[side] < now {
                        start[side]
                    } else if next[side] > now + visible {
                        next[side] - visible
                    } else {
                        now
                    }
                });
                for side in 0..2 {
                    this.reach[side] = this.reach[side].max(to[side] + client[side]);
                }
                this.scroll_to(to);
                cx.notify();
            });
        });
    }

    /// A place in the window, from the first cell's corner.
    fn inside(&self, at: Point<Pixels>) -> [f32; 2] {
        let from = at - self.place.get().unwrap_or_default().origin;
        [
            f32::from(from.x) - HEADERS[0],
            f32::from(from.y) - HEADERS[1],
        ]
    }

    /// The cell under the pointer; past an edge, the last one there.
    fn hit(&self, at: [f32; 2]) -> Option<Cell> {
        let size = self.view().size;
        let within = [0, 1].map(|side| at[side].min(size[side] - 1.).max(0.));
        self.shown()?.cell(within)
    }

    /// A scrollbar's thumb: where it starts and its length, past the bar's own start.
    fn thumb(&self, side: usize) -> Option<[f32; 2]> {
        let (client, furthest) = (self.client()[side], self.furthest()[side]);
        if furthest <= 0. || client <= 0. {
            return None;
        }
        let length = (client * client / (client + furthest)).clamp(18_f32.min(client), client);
        Some([(client - length) * self.scroll[side] / furthest, length])
    }

    /// The scrollbar under a place in the area, and how far along it that is.
    fn bar(&self, at: Point<Pixels>) -> Option<(usize, f32)> {
        let from = at - self.place.get()?.origin;
        let (x, y, client) = (f32::from(from.x), f32::from(from.y), self.client());
        if x >= client[0] {
            Some((1, y))
        } else if y >= client[1] {
            Some((0, x))
        } else {
            None
        }
    }

    fn press(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((side, at)) = self.bar(event.position) {
            let Some([start, length]) = self.thumb(side) else {
                return;
            };
            if (start..=start + length).contains(&at) {
                let grip = at - start;
                self.held = Some(Held::Bar { side, grip });
            } else {
                // A press beside the thumb turns a page.
                let page = self.client()[side] * 0.875;
                let mut to = self.scroll;
                to[side] += if at < start { -page } else { page };
                self.scroll_to(to);
            }
            cx.notify();
            return;
        }
        let at = self.inside(event.position);
        window.focus(&self.focus, cx);
        let edge = self.shown().filter(|_| self.resizing.is_none());
        if let Some((track, index, edge)) = edge.and_then(|shown| shown.edge(at)) {
            let start = match track {
                Track::Column => event.position.x,
                Track::Row => event.position.y,
            };
            self.held = Some(Held::Resize {
                track,
                index,
                edge,
                start: start.into(),
                by: 0.,
            });
            cx.notify();
            return;
        }
        let Some(found) = self.hit(at) else {
            return;
        };
        let band = match at {
            [x, y] if x < 0. && y < 0. => Some(Band::All),
            [x, _] if x < 0. => Some(Band::Row),
            [_, y] if y < 0. => Some(Band::Column),
            _ => None,
        };
        let shift = event.modifiers.shift;
        let from = (band.is_none() && !shift).then_some(found);
        self.held = Some(Held::Select { band, from });
        let lines = |anchor, focus| Selection { anchor, focus };
        let selection = match band {
            Some(Band::All) => lines(LAST, cell(0, 0)),
            Some(Band::Row) => lines(cell(found.row, LAST.column), cell(found.row, 0)),
            Some(Band::Column) => lines(cell(LAST.row, found.column), cell(0, found.column)),
            None if shift => self.layout.extend(self.selection, found),
            None => self.layout.select(found),
        };
        self.select(selection, cx);
    }

    /// The pointer moved, wherever it is while a button is held.
    fn point(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        let at = self.inside(event.position);
        match &mut self.held {
            None => {
                let over = self.bar(event.position).is_none() && self.resizing.is_none();
                let edge = self
                    .shown()
                    .filter(|_| over)
                    .and_then(|shown| shown.edge(at));
                let cursor = edge.map(|(track, ..)| match track {
                    Track::Column => CursorStyle::ResizeColumn,
                    Track::Row => CursorStyle::ResizeRow,
                });
                if std::mem::replace(&mut self.cursor, cursor) != cursor {
                    cx.notify();
                }
            }
            Some(Held::Resize {
                track, start, by, ..
            }) => {
                let now = match track {
                    Track::Column => event.position.x,
                    Track::Row => event.position.y,
                };
                let moved = (f32::from(now) - *start).round();
                if std::mem::replace(by, moved) != moved {
                    cx.notify();
                }
            }
            Some(Held::Bar { side, grip }) => {
                let (side, grip) = (*side, *grip);
                let from = event.position - self.place.get().unwrap_or_default().origin;
                let at = f32::from(if side == 0 { from.x } else { from.y });
                let Some([_, length]) = self.thumb(side) else {
                    return;
                };
                let room = (self.client()[side] - length).max(1.);
                let mut to = self.scroll;
                to[side] = (at - grip) / room * self.furthest()[side];
                if self.scroll_to(to) {
                    cx.notify();
                }
            }
            Some(Held::Select { band, .. }) => {
                let band = *band;
                let Some(found) = self.hit(at).filter(|_| band != Some(Band::All)) else {
                    return;
                };
                let from = self.selection;
                let selection = match band {
                    Some(Band::Column) => Selection {
                        focus: cell(0, found.column),
                        ..from
                    },
                    Some(_) => Selection {
                        focus: cell(found.row, 0),
                        ..from
                    },
                    None => self.layout.extend(from, found),
                };
                if selection != from {
                    self.select(selection, cx);
                }
            }
        }
    }

    fn release(&mut self, event: &MouseUpEvent, cx: &mut Context<Self>) {
        cx.notify();
        match self.held.take() {
            Some(Held::Resize {
                track, index, by, ..
            }) => {
                self.cursor = None;
                if by != 0. {
                    self.resize(track, index, by, cx);
                }
            }
            Some(Held::Select {
                from: Some(from), ..
            }) if self.hit(self.inside(event.position)) == Some(from) => self.follow_link(from, cx),
            _ => {}
        }
    }

    fn follow_link(&mut self, at: Cell, cx: &mut Context<Self>) {
        let merge = self.layout.merge(at);
        let at = merge.map_or(at, |merge| cell(merge.top, merge.left));
        let links = self.painted.iter().flat_map(|shown| &shown.frame.links);
        let Some(link) = links.into_iter().find(|link| contains(&link.cells, at)) else {
            return;
        };
        if let Some(url) = &link.url {
            return cx.open_url(url);
        }
        let Some((sheet, row, column)) = link.place else {
            return;
        };
        if sheet != self.grid.sheet {
            if self.tabs.iter().any(|tab| tab.index == sheet) {
                self.show(sheet, Some(cell(row, column)), cx);
            }
            return;
        }
        self.select(self.layout.select(cell(row, column)), cx);
        self.reveal(cx);
    }

    fn resize(&mut self, track: Track, index: u32, by: f32, cx: &mut Context<Self>) {
        if self.stopped {
            return;
        }
        self.notice = Some(t("Resizing preview..."));
        let sheet = self.grid.sheet;
        let request = Request::Resize {
            sheet,
            track,
            index,
            by,
        };
        let answer = self.worker.ask(request, Arc::default(), REQUEST_TIME);
        self.resizing = Some(cx.spawn(async move |this, cx| {
            let answer = answer.await;
            let _ = this.update(cx, |this, cx| {
                this.resizing = None;
                cx.notify();
                if this.grid.sheet != sheet {
                    return;
                }
                match answer {
                    Ok((Reply::Grid(mut grid), _)) => {
                        this.layout = layout_of(&mut grid);
                        this.grid = grid;
                        this.forget(cx);
                    }
                    answer => {
                        this.stopped |= answer.is_err();
                        this.notice = Some(t("This row or column could not be resized."));
                    }
                }
            });
        }));
    }

    fn copy(&mut self, cx: &mut Context<Self>) {
        let [selected, _] = self.selected;
        let used = self.grid.used.unwrap_or_default();
        let cells = Cells {
            bottom: selected.bottom.min(used.bottom.max(selected.top)),
            right: selected.right.min(used.right.max(selected.left)),
            ..selected
        };
        let rows = u64::from(cells.bottom - cells.top) + 1;
        if rows * (u64::from(cells.right - cells.left) + 1) > MOST_COPIED {
            self.notice = Some(t("Select fewer than 200,000 cells to copy."));
            cx.notify();
            return;
        }
        let sheet = self.grid.sheet;
        let request = Request::Copy { sheet, cells };
        let answer = self.worker.ask(request, Arc::default(), REQUEST_TIME);
        self.copying = cx.spawn(async move |this, cx| {
            let answer = answer.await;
            let _ = this.update(cx, |this, cx| {
                this.stopped |= answer.is_err();
                let text = match answer {
                    Ok((Reply::Bytes, bytes)) => String::from_utf8(bytes).ok(),
                    _ => None,
                };
                match text {
                    Some(text) => cx.write_to_clipboard(ClipboardItem::new_string(text)),
                    None => {
                        this.notice = Some(t("The selected cells could not be copied."));
                        cx.notify();
                    }
                }
            });
        });
    }

    fn key(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let (key, modifiers) = (event.keystroke.key.as_str(), event.keystroke.modifiers);
        let resizing = matches!(self.held, Some(Held::Resize { .. }));
        if key == "escape" && (resizing || event.is_held) {
            if resizing {
                self.held = None;
                self.cursor = None;
                cx.notify();
            }
            cx.stop_propagation();
            return;
        }
        if modifiers.alt || modifiers.function {
            return;
        }
        let command = modifiers.control || modifiers.platform;
        if command && !modifiers.shift && key == "c" {
            cx.stop_propagation();
            return self.copy(cx);
        }
        let page = ((self.client()[1] - HEADERS[1]) / 20.).max(1.) as u32;
        let mods = [modifiers.shift, command];
        let used = self.grid.used;
        let next = self.layout.key(self.selection, key, mods, used, page);
        if let Some(next) = next {
            cx.stop_propagation();
            self.select(next, cx);
            self.reveal(cx);
        }
    }

    fn wheel(&mut self, event: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        let mut delta = event.delta.pixel_delta(window.line_height());
        if event.modifiers.shift && delta.x == px(0.) {
            delta = point(delta.y, px(0.));
        }
        let to = [
            self.scroll[0] - f32::from(delta.x),
            self.scroll[1] - f32::from(delta.y),
        ];
        if self.scroll_to(to) {
            cx.stop_propagation();
            cx.notify();
        }
    }

    fn tab_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let focused = (self.tab_focus.iter()).position(|focus| focus.is_focused(window));
        let (Some(at), false) = (focused, event.keystroke.modifiers.modified()) else {
            return;
        };
        let count = self.tabs.len();
        let next = match event.keystroke.key.as_str() {
            "right" => (at + 1) % count,
            "left" => (at + count - 1) % count,
            "home" => 0,
            "end" => count - 1,
            _ => return,
        };
        cx.stop_propagation();
        window.focus(&self.tab_focus[next], cx);
        self.show(self.tabs[next].index, None, cx);
    }

    fn tab_row(&self, theme: &Theme, cx: &Context<Self>) -> impl IntoElement + use<> {
        let tabs = self.tabs.iter().zip(&self.tab_focus).enumerate();
        let tabs = tabs.map(|(at, (tab, focus))| {
            let (index, chosen) = (tab.index, tab.index == self.grid.sheet);
            let ring = css_shadow(theme.ring, 0., 0., 2.);
            let (accent, ink) = (theme.accent, theme.foreground);
            div()
                .id(("workbook-tab", at))
                .track_focus(focus)
                .tab_index(0)
                .tab_stop(chosen)
                .flex()
                .flex_none()
                .items_center()
                .h(dp(28.))
                .rounded(radius())
                .px(dp(10.))
                .text_xs()
                .line_height(dp(16.))
                .whitespace_nowrap()
                .text_color(theme.muted_foreground)
                .when(chosen, |tab| tab.bg(accent).text_color(ink))
                .hover(move |style| style.bg(accent))
                .focus_visible(move |style| style.shadow(vec![ring]))
                .child(tab.name.clone())
                .on_click(cx.listener(move |this, _, _, cx| this.show(index, None, cx)))
        });
        div()
            .id("workbook-tabs")
            .flex()
            .flex_none()
            .items_center()
            .gap_1()
            .h(dp(36.))
            .px_2()
            .border_t_1()
            .border_color(theme.border)
            .overflow_x_scroll()
            .on_key_down(cx.listener(Self::tab_key))
            .children(tabs)
    }

    /// The sheet, painted from what the view knows now, and the pointer while a button is held.
    fn canvas(&self, cx: &Context<Self>) -> AnyElement {
        let (view, place) = (cx.entity(), self.place.clone());
        let (shown, selected, font) = (self.shown(), self.selected, self.font.clone());
        let guide = match self.held {
            Some(Held::Resize {
                track, edge, by, ..
            }) => Some((track, edge + by)),
            _ => None,
        };
        let client = self.client();
        let held = self.held.is_some();
        let grip = match self.held {
            Some(Held::Bar { side, .. }) => Some(side),
            _ => None,
        };
        let thumbs = [0, 1].map(|side| {
            let color = if grip == Some(side) {
                HELD_THUMB
            } else {
                THUMB
            };
            self.thumb(side).map(|thumb| (thumb, color))
        });
        let weak = view.downgrade();
        canvas(
            move |bounds, window, cx| {
                if place.replace(Some(bounds)).map(|old| old.size) != Some(bounds.size) {
                    redraw(&weak, window, cx);
                }
            },
            move |bounds, (), window, cx| {
                let sheet = Bounds::new(bounds.origin, size(px(client[0]), px(client[1])));
                if let Some(shown) = shown {
                    let [selected, active] = &selected;
                    shown.paint(sheet, [selected, active], guide, &font, window, cx);
                }
                for (side, thumb) in thumbs.into_iter().enumerate() {
                    let Some(([start, length], color)) = thumb else {
                        continue;
                    };
                    let (along, across) = (client[1 - side], BARS[1 - side]);
                    let area = if side == 0 {
                        [start, along, length, across]
                    } else {
                        [along, start, across, length]
                    };
                    let [x, y, w, h] = area.map(px);
                    let area = Bounds::new(bounds.origin + point(x, y), size(w, h));
                    window.paint_quad(fill(area, rgb(color)).corner_radii(px(3.)));
                }
                if held {
                    follow_pointer(&view, window);
                }
            },
        )
        .absolute()
        .size_full()
        .into_any_element()
    }
}

/// A held button follows the pointer out of the sheet, as pointer capture does.
fn follow_pointer(view: &Entity<WorkbookView>, window: &mut Window) {
    let moving = view.clone();
    window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx: &mut App| {
        if phase.capture() {
            moving.update(cx, |view, cx| view.point(event, cx));
        }
    });
    let ending = view.clone();
    window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx: &mut App| {
        if phase.capture() && event.button == MouseButton::Left {
            ending.update(cx, |view, cx| view.release(event, cx));
        }
    });
}

impl Render for WorkbookView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        self.follow(window.scale_factor(), cx);
        let ringed = self.focus.is_focused(window) && window.last_input_was_keyboard();
        let sheet = div()
            .id("workbook-sheet")
            .track_focus(&self.focus)
            .tab_index(0)
            .relative()
            .size_full()
            .overflow_hidden()
            .bg(gpui_kit::white())
            .when_some(self.cursor, |sheet, cursor| sheet.cursor(cursor))
            .on_key_down(cx.listener(Self::key))
            .on_scroll(cx.listener(Self::wheel))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::press))
            .when(self.held.is_none(), |sheet| {
                sheet.on_mouse_move(cx.listener(|this, event, _, cx| this.point(event, cx)))
            })
            .child(self.canvas(cx))
            .when(ringed, |sheet| {
                let ring = div().absolute().inset_0().border_2();
                sheet.child(ring.border_color(theme.ring))
            });
        let told = self.notice.map(|text| {
            div()
                .absolute()
                .left(dp(12.))
                .right(dp(12.))
                .bottom(dp(12.))
                .rounded(radius())
                .bg(theme.background)
                .p_2()
                .text_xs()
                .line_height(dp(16.))
                .text_color(theme.foreground)
                .shadow(vec![
                    css_shadow(gpui_kit::black().opacity(0.1), 4., 6., -1.),
                    css_shadow(gpui_kit::black().opacity(0.1), 2., 4., -2.),
                ])
                .child(text)
        });
        let count = plural(self.tabs.len(), "sheet", "sheets");
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(super::details(&theme).child(count))
            .children(self.error.map(|error| notice(error, &theme)))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(sheet)
                    .children(told),
            )
            .child(self.tab_row(&theme, cx))
    }
}
