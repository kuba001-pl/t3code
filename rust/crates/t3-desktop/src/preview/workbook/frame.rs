//! `sheet-paint.ts` and `sheet-viewport.ts`: a drawn frame at the current scroll position, with
//! the headers and the selection over it. The sheet is white paper in every theme.

use std::sync::Arc;

use gpui_kit::{
    App, Bounds, ContentMask, Hsla, PathBuilder, Pixels, Point, RenderImage, SharedString,
    TextAlign, TextRun, Window, fill, point, px, rgb, size,
};
use t3_preview::protocol::{Cells, SheetFrame, Track};

use super::cells::Cell;

/// The sizes of the header strips.
pub const HEADERS: [f32; 2] = [44., 20.];
const HEADER: u32 = 0xf5_f5f5;
const LABEL: u32 = 0x5c_5c5c;
const LINE: u32 = 0xd4_d4d4;
const EDGE: u32 = 0xbd_bdbd;
const CORNER: u32 = 0xc8_c8c8;
const SELECTED_HEADER: u32 = 0xd3_ecdd;
const SELECTED_LABEL: u32 = 0x18_5c37;
const ACCENT: u32 = 0x21_7346;
const LABEL_SIZE: Pixels = px(11.);

/// A part of the sheet: where it starts and its size.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Viewport {
    pub at: [f32; 2],
    pub size: [f32; 2],
}

impl Viewport {
    /// A larger part around this one, so that a little scrolling needs no new frame.
    pub fn buffered(self, end: Option<[f32; 2]>, panes: [f32; 2]) -> Self {
        let margins = [(self.size[0] / 4.).min(128.), (self.size[1] / 3.).min(256.)];
        let mut wider = self;
        for side in 0..2 {
            let at = (self.at[side] - margins[side]).max(0.);
            let most = end.map_or(f32::INFINITY, |end| end[side] + panes[side] - at);
            let size = self.size[side] + self.at[side] - at;
            wider.at[side] = at;
            wider.size[side] = (size + margins[side]).min(most.max(size));
        }
        wider
    }

    /// The position nearest to `view` that this part holds in full.
    pub fn nearest(&self, view: &Self) -> [f32; 2] {
        [0, 1].map(|side| {
            let spare = (self.size[side] - view.size[side]).max(0.);
            view.at[side].clamp(self.at[side], self.at[side] + spare)
        })
    }

    pub fn covers(&self, view: &Self) -> bool {
        (0..2).all(|side| {
            self.at[side] <= view.at[side]
                && self.at[side] + self.size[side] >= view.at[side] + view.size[side]
        })
    }
}

/// The rows or columns of a frame, and where each starts; one more offset ends the last.
#[derive(Clone, Default)]
pub struct Tracks {
    pub indices: Vec<u32>,
    pub offsets: Vec<f32>,
}

impl Tracks {
    /// The tracks past the frozen ones moved by `by`, and never under the frozen panes.
    fn shifted(&self, frozen: u32, edge: f32, by: f32) -> Self {
        let first = self.indices.iter().position(|index| *index >= frozen);
        let first = first.unwrap_or(self.indices.len());
        let offsets = self.offsets.iter().enumerate();
        let offsets = offsets.map(|(at, offset)| match frozen {
            0 => offset + by,
            _ if at <= first => *offset,
            _ => (offset + by).max(edge),
        });
        Self {
            indices: self.indices.clone(),
            offsets: offsets.collect(),
        }
    }

    /// Each track's index, start and size.
    fn iter(&self) -> impl Iterator<Item = (u32, f32, f32)> {
        let edges = self.offsets.windows(2).map(|pair| (pair[0], pair[1]));
        (self.indices.iter().copied())
            .zip(edges)
            .map(|(index, (start, end))| (index, start, end - start))
    }

    fn under(&self, at: f32) -> Option<u32> {
        self.iter()
            .find(|(_, start, size)| at >= *start && at < start + size)
            .map(|(index, ..)| index)
    }

    /// Where the tracks between two indices start, and how long they are together.
    fn span(&self, from: u32, to: u32) -> Option<[f32; 2]> {
        let mut inside = self
            .iter()
            .filter(|(index, ..)| (from..=to).contains(index));
        let first = inside.next()?;
        let last = inside.last().unwrap_or(first);
        Some([first.1, last.1 + last.2 - first.1])
    }

    /// The track whose far edge is under the pointer, and where that edge is.
    fn edge(&self, at: f32) -> Option<(u32, f32)> {
        self.iter()
            .map(|(index, start, size)| (index, start + size, size))
            .find(|(_, edge, size)| *edge > 0. && *size > 0. && (at - edge).abs() <= 4.)
            .map(|(index, edge, _)| (index, edge))
    }
}

/// A frame from the worker, and the part of the sheet it shows.
pub struct Painted {
    pub viewport: Viewport,
    /// What the frame was asked for: the view's size and the screen's scale.
    pub asked: ([f32; 2], f32),
    pub frame: SheetFrame,
    pub image: Arc<RenderImage>,
}

/// A frame moved to the scroll position.
#[derive(Clone)]
pub struct Shown {
    pub image: Arc<RenderImage>,
    image_size: [f32; 2],
    panes: [f32; 2],
    shift: [f32; 2],
    pub columns: Tracks,
    pub rows: Tracks,
}

impl Painted {
    pub fn shown(&self, view: &Viewport, frozen: [u32; 2]) -> Shown {
        let at = self.viewport.nearest(view);
        let shift = [0, 1].map(|side| self.viewport.at[side] - at[side]);
        let tracks = |(indices, offsets): &(Vec<u32>, Vec<f32>)| Tracks {
            indices: indices.clone(),
            offsets: offsets.clone(),
        };
        let panes = self.frame.panes;
        Shown {
            image: self.image.clone(),
            image_size: [self.frame.width as f32, self.frame.height as f32]
                .map(|side| side / self.asked.1),
            panes,
            shift,
            columns: tracks(&self.frame.columns).shifted(frozen[1], panes[0], shift[0]),
            rows: tracks(&self.frame.rows).shifted(frozen[0], panes[1], shift[1]),
        }
    }
}

impl Shown {
    /// The cell at a place past the headers, unless the frame has none there yet.
    pub fn cell(&self, at: [f32; 2]) -> Option<Cell> {
        let blank = |side: usize| {
            let start = self.panes[side];
            at[side] >= start && at[side] < start + self.shift[side]
        };
        if blank(0) || blank(1) {
            return None;
        }
        Some(Cell {
            row: self.rows.under(at[1])?,
            column: self.columns.under(at[0])?,
        })
    }

    /// The row or column a press at a header's edge resizes: its index and where the edge is.
    pub fn edge(&self, at: [f32; 2]) -> Option<(Track, u32, f32)> {
        if at[0] >= 0. && at[1] < 0. {
            let (index, edge) = self.columns.edge(at[0])?;
            return Some((Track::Column, index, edge));
        }
        if at[1] >= 0. && at[0] < 0. {
            let (index, edge) = self.rows.edge(at[1])?;
            return Some((Track::Row, index, edge));
        }
        None
    }

    fn area(&self, cells: &Cells) -> Option<[f32; 4]> {
        let [x, w] = self.columns.span(cells.left, cells.right)?;
        let [y, h] = self.rows.span(cells.top, cells.bottom)?;
        Some([x, y, w, h])
    }

    pub fn paint(
        &self,
        bounds: Bounds<Pixels>,
        [selected, active]: [&Cells; 2],
        guide: Option<(Track, f32)>,
        font: &SharedString,
        window: &mut Window,
        cx: &mut App,
    ) {
        let origin = bounds.origin + point(px(HEADERS[0]), px(HEADERS[1]));
        let room = [
            f32::from(bounds.size.width) - HEADERS[0],
            f32::from(bounds.size.height) - HEADERS[1],
        ];
        let cells = Bounds::new(origin, size(px(room[0]), px(room[1])));
        window.with_content_mask(Some(ContentMask { bounds: cells }), |window| {
            self.paint_cells(origin, room, window);
            self.paint_selection(origin, selected, active, window);
        });
        self.paint_headers(bounds, selected, font, window, cx);
        if let Some((track, edge)) = guide {
            paint_guide(bounds, track, edge, window);
        }
    }

    /// The panes stay where they are; the cells past them follow the scroll position.
    fn paint_cells(&self, origin: Point<Pixels>, room: [f32; 2], window: &mut Window) {
        let bands = |side: usize| {
            let pane = self.panes[side].min(room[side]);
            let start = self.panes[side] + self.shift[side].max(0.);
            [(0., pane, 0.), (start, room[side], self.shift[side])]
        };
        let scale = window.scale_factor();
        // Whole device pixels, so that a frame lands exactly where its cells were drawn.
        let snap = |length: f32| px((length * scale).round() / scale);
        for (top, bottom, down) in bands(1) {
            for (left, right, along) in bands(0) {
                let area = Bounds::from_corners(
                    origin + point(snap(left), snap(top)),
                    origin + point(snap(right), snap(bottom)),
                );
                if left >= right || top >= bottom {
                    continue;
                }
                let [width, height] = self.image_size.map(px);
                let place = origin + point(snap(along), snap(down));
                let image = Bounds::new(place, size(width, height));
                window.with_content_mask(Some(ContentMask { bounds: area }), |window| {
                    let corners = gpui_kit::Corners::default();
                    let drawn = self.image.clone();
                    let _ = window.paint_image(image, image, corners, drawn, 0, false);
                });
            }
        }
    }

    fn paint_selection(
        &self,
        origin: Point<Pixels>,
        selected: &Cells,
        active: &Cells,
        window: &mut Window,
    ) {
        let Some([x, y, w, h]) = self.area(selected).filter(|[.., w, h]| *w > 0. && *h > 0.) else {
            return;
        };
        let quad = |x: f32, y: f32, w: f32, h: f32| {
            Bounds::new(origin + point(px(x), px(y)), size(px(w), px(h)))
        };
        if selected != active {
            let tint = Hsla::from(rgb(ACCENT)).opacity(0.12);
            // The tint leaves the active cell clear.
            let (right, bottom) = (x + w, y + h);
            let [ax, ay, aw, ah] = self.area(active).unwrap_or([x, y, 0., 0.]);
            let parts = [
                [x, y, w, ay - y],
                [x, ay + ah, w, bottom - ay - ah],
                [x, ay, ax - x, ah],
                [ax + aw, ay, right - ax - aw, ah],
            ];
            for [x, y, w, h] in parts.into_iter().filter(|[.., w, h]| *w > 0. && *h > 0.) {
                window.paint_quad(fill(quad(x, y, w, h), tint));
            }
        }
        let line = rgb(ACCENT);
        for [x, y, w, h] in [
            [x - 1., y - 1., w + 2., 2.],
            [x - 1., y + h - 1., w + 2., 2.],
            [x - 1., y + 1., 2., h - 2.],
            [x + w - 1., y + 1., 2., h - 2.],
        ] {
            window.paint_quad(fill(quad(x, y, w, h), line));
        }
    }

    fn paint_headers(
        &self,
        bounds: Bounds<Pixels>,
        selected: &Cells,
        font: &SharedString,
        window: &mut Window,
        cx: &mut App,
    ) {
        let [left, top] = HEADERS;
        let (width, height) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
        paint_box(bounds, [0., 0., width, top], HEADER, window);
        paint_box(bounds, [0., 0., left, height], HEADER, window);

        let columns = Bounds::new(
            bounds.origin + point(px(left), px(0.)),
            size(px(width - left), px(top)),
        );
        window.with_content_mask(Some(ContentMask { bounds: columns }), |window| {
            for (index, start, size) in self.columns.iter().filter(|(.., size)| *size > 0.) {
                let chosen = (selected.left..=selected.right).contains(&index);
                let x = left + start;
                if chosen {
                    paint_box(bounds, [x, 0., size, top], SELECTED_HEADER, window);
                    paint_box(bounds, [x, top - 2., size, 2.], ACCENT, window);
                }
                let name = super::super::sheets::column_label(index.into());
                paint_label(
                    bounds,
                    [x, 0., size, top],
                    name,
                    chosen,
                    true,
                    font,
                    window,
                    cx,
                );
                paint_box(bounds, [x + size - 0.5, 0., 1., top], LINE, window);
            }
        });
        let rows = Bounds::new(
            bounds.origin + point(px(0.), px(top)),
            size(px(left), px(height - top)),
        );
        window.with_content_mask(Some(ContentMask { bounds: rows }), |window| {
            for (index, start, size) in self.rows.iter().filter(|(.., size)| *size > 0.) {
                let chosen = (selected.top..=selected.bottom).contains(&index);
                let y = top + start;
                if chosen {
                    paint_box(bounds, [0., y, left, size], SELECTED_HEADER, window);
                    paint_box(bounds, [left - 2., y, 2., size], ACCENT, window);
                }
                if size >= 9. {
                    let name = (index + 1).to_string();
                    paint_label(
                        bounds,
                        [0., y, left, size],
                        name,
                        chosen,
                        false,
                        font,
                        window,
                        cx,
                    );
                }
                paint_box(bounds, [0., y + size - 0.5, left, 1.], LINE, window);
            }
        });

        paint_box(bounds, [0., top - 0.5, width, 1.], EDGE, window);
        paint_box(bounds, [left - 0.5, 0., 1., height], EDGE, window);
        let at = |x: f32, y: f32| bounds.origin + point(px(left - x), px(top - y));
        let mut corner = PathBuilder::fill();
        corner.move_to(at(4., 12.));
        corner.line_to(at(4., 4.));
        corner.line_to(at(12., 4.));
        corner.close();
        if let Ok(corner) = corner.build() {
            window.paint_path(corner, rgb(CORNER));
        }
    }
}

/// `[x, y, width, height]` inside `bounds`.
fn paint_box(bounds: Bounds<Pixels>, area: [f32; 4], color: u32, window: &mut Window) {
    let [x, y, w, h] = area.map(px);
    let area = Bounds::new(bounds.origin + point(x, y), size(w, h));
    window.paint_quad(fill(area, rgb(color)));
}

#[allow(clippy::too_many_arguments)]
fn paint_label(
    bounds: Bounds<Pixels>,
    [x, y, w, h]: [f32; 4],
    text: String,
    selected: bool,
    fits: bool,
    font: &SharedString,
    window: &mut Window,
    cx: &mut App,
) {
    let run = TextRun {
        len: text.len(),
        font: gpui_kit::font(font.clone()),
        color: rgb(if selected { SELECTED_LABEL } else { LABEL }).into(),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let text = SharedString::from(text);
    let line = window
        .text_system()
        .shape_line(text, LABEL_SIZE, &[run], None);
    // A track too small for its label shows none, rather than labels piled over each other.
    if fits && f32::from(line.width) + 2. > w {
        return;
    }
    let place = point(px(x) + (px(w) - line.width) / 2., px(y + 0.5));
    let _ = line.paint(
        bounds.origin + place,
        px(h),
        TextAlign::Left,
        None,
        window,
        cx,
    );
}

/// The dashed line a resized row or column will end at.
fn paint_guide(bounds: Bounds<Pixels>, track: Track, edge: f32, window: &mut Window) {
    let along = match track {
        Track::Column => bounds.size.height,
        Track::Row => bounds.size.width,
    };
    let dashes = (f32::from(along) / 7.).ceil() as usize;
    window.with_content_mask(Some(ContentMask { bounds }), |window| {
        for dash in (0..dashes).map(|dash| dash as f32 * 7.) {
            let area = match track {
                Track::Column => [HEADERS[0] + edge - 0.5, dash, 1., 4.],
                Track::Row => [dash, HEADERS[1] + edge - 0.5, 4., 1.],
            };
            paint_box(bounds, area, ACCENT, window);
        }
    });
}
