//! Excel files (`spreadsheet.worker.ts`, `sheet-frame.ts`): the cells of a viewport drawn as
//! the app scrolls, and where their rows and columns are.

use betteroffice_xlsx::{
    CalculationOptions, CellPosition, CellRange, CellRef, CellValue, GridMeta, HyperlinkRegion,
    MAX_COLS, MAX_ROWS, Op, PngTarget, RangeAddress, RangeTarget, ReadRequest, RenderOptions,
    SheetId, Viewport, Workbook, XlsxSheetVisibility,
};

use super::is_external;
use crate::image::swap_red_blue;
use crate::protocol::{
    CellLink, Cells, Failure, Grid, Reply, Request, SheetFrame, SheetTab, Track,
};
use crate::{Answer, Document, Opened};

const LAST_ROW: u32 = MAX_ROWS - 1;
const LAST_COLUMN: u32 = MAX_COLS - 1;
/// How far before a frame its cells are drawn from: the engine draws only the cells from a
/// viewport's first row and column on, so text that reaches into the frame would be cut.
const REACH: [f32; 2] = [1024., 512.];
/// What a part of a frame overlaps the one before it by: the engine draws lines at the edges.
const SEAM: f32 = 8.;
const MAX_SPLITS: u8 = 6;
const MAX_PIXELS: f32 = 16. * 1024. * 1024.;
const MAX_COPIED: u64 = 200_000;
const MIN_TRACK: f32 = 16.;
const MAX_WIDTH: f32 = 255.;
const MAX_HEIGHT: f32 = 409.5 * 4. / 3.;

struct Sheets {
    book: Workbook,
    /// Where the shown sheet's last cell ends, past its frozen panes.
    end: Option<[f32; 2]>,
}

pub fn open(bytes: &[u8]) -> Opened {
    let mut book = Workbook::open(bytes).map_err(|_| Failure::OfficeInvalid)?;
    let catalog = book.read_cells(&ReadRequest { ranges: Vec::new() });
    let catalog = catalog
        .ok()
        .and_then(Result::ok)
        .ok_or(Failure::OfficeInvalid)?;
    let hidden = |visibility| {
        matches!(
            visibility,
            XlsxSheetVisibility::Hidden | XlsxSheetVisibility::VeryHidden
        )
    };
    let tabs: Vec<SheetTab> = (0..)
        .zip(catalog.sheets)
        .filter(|(_, sheet)| !hidden(sheet.visibility))
        .map(|(index, sheet)| SheetTab {
            index,
            name: sheet.name,
        })
        .collect();
    // A workbook saved on a hidden sheet opens on the first visible one, as Excel does.
    let active = book.active_sheet().0;
    let first = (tabs.iter().find(|tab| tab.index == active))
        .or(tabs.first())
        .ok_or(Failure::WorkbookNoSheets)?
        .index;
    let grid = show(&mut book, first)?;
    let sheets = Sheets { book, end: None };
    let reply = Reply::Workbook { tabs, grid };
    Ok((Box::new(sheets), reply, Vec::new()))
}

impl Document for Sheets {
    fn answer(&mut self, request: Request) -> Answer {
        let reply = match request {
            Request::Sheet { index } => {
                let before = self.book.active_sheet().0;
                let grid = show(&mut self.book, index).inspect_err(|_| {
                    // The other sheets stay readable.
                    let _ = show(&mut self.book, before);
                })?;
                self.end = None;
                Reply::Grid(grid)
            }
            Request::Frame {
                sheet,
                at,
                size,
                scale,
            } => {
                self.activate(sheet)?;
                return self.frame(at, size, scale);
            }
            Request::Cell { sheet, row, column } => {
                let place = |row: u32, column: u32| {
                    let cell = CellRef::new(row.min(LAST_ROW), column.min(LAST_COLUMN));
                    let place = self.book.cell_scroll_position(SheetId(sheet), cell);
                    place.map_err(|_| Failure::PreviewFailed)
                };
                let (start, next) = (place(row, column)?, place(row + 1, column + 1)?);
                Reply::Cell {
                    start: start.into(),
                    next: next.into(),
                }
            }
            Request::Resize {
                sheet,
                track,
                index,
                by,
            } => {
                self.activate(sheet)?;
                self.resize(track, index, by)?;
                self.end = None;
                Reply::Grid(grid(&self.book)?)
            }
            Request::Copy { sheet, cells } => {
                let text = self.copy(sheet, cells)?;
                return Ok((Reply::Bytes, text.into_bytes()));
            }
            _ => return Err(Failure::PreviewFailed),
        };
        Ok((reply, Vec::new()))
    }
}

fn show(book: &mut Workbook, sheet: u32) -> Result<Grid, Failure> {
    let failed = |_| Failure::SheetFailed;
    book.set_active_sheet(SheetId(sheet)).map_err(failed)?;
    grid(book)
}

fn cells(range: CellRange) -> Cells {
    Cells {
        top: range.start.row.min(range.end.row),
        left: range.start.col.min(range.end.col),
        bottom: range.start.row.max(range.end.row),
        right: range.start.col.max(range.end.col),
    }
}

/// What the grid of the shown sheet needs before its first frame.
fn grid(book: &Workbook) -> Result<Grid, Failure> {
    let id = book.active_sheet();
    let info = book.sheet_info().map_err(|_| Failure::SheetFailed)?;
    let sheet = book.sheet(id).map_err(|_| Failure::SheetFailed)?;
    let charts = book.charts(id).unwrap_or_default();
    // The corner cell holds the chart's edge somewhere inside it.
    let corners = charts.iter().filter_map(|chart| {
        let range = Cells::parse(chart.anchor_range.as_deref()?)?;
        let past = CellRef::new(
            (range.bottom + 1).min(LAST_ROW),
            (range.right + 1).min(LAST_COLUMN),
        );
        book.cell_scroll_position(id, past).ok()
    });
    let (width, height) = corners.fold(
        (info.content_width, info.content_height),
        |(width, height), (x, y)| (width.max(x), height.max(y)),
    );
    Ok(Grid {
        sheet: id.0,
        name: sheet.name.clone(),
        content: [width, height],
        frozen: [info.frozen_rows, info.frozen_cols],
        start: [info.initial_scroll_x, info.initial_scroll_y],
        used: sheet.used_range().map(cells),
        merges: sheet.merges.iter().copied().map(cells).collect(),
        hidden_rows: sheet.hidden_row_spans(0..=LAST_ROW).collect(),
        hidden_columns: sheet.hidden_col_spans(0..=LAST_COLUMN).collect(),
    })
}

/// The size of the frozen panes in a frame: where the first track past them starts.
fn pane(offsets: &[f32], start: u32, indices: Option<&[u32]>, frozen: u32) -> f32 {
    if frozen == 0 {
        return 0.;
    }
    let tracks = offsets.len().saturating_sub(1);
    let index = |place: usize| match indices {
        Some(indices) => indices.get(place).copied().unwrap_or(u32::MAX),
        None => start.saturating_add(place as u32),
    };
    let first = (0..tracks).find(|place| index(*place) >= frozen);
    let edge = offsets.get(first.unwrap_or(tracks)).copied();
    edge.unwrap_or_default().max(0.)
}

/// Pixels as the engine drew them.
struct Drawn {
    width: usize,
    height: usize,
    pixels: Vec<u8>,
}

impl Sheets {
    fn activate(&mut self, sheet: u32) -> Result<(), Failure> {
        if self.book.active_sheet() != SheetId(sheet) {
            show(&mut self.book, sheet)?;
            self.end = None;
        }
        Ok(())
    }

    fn meta(&self, viewport: Viewport) -> Option<(GridMeta, Vec<HyperlinkRegion>)> {
        let list = self
            .book
            .display_list_for(self.book.active_sheet(), &viewport);
        let list = list.ok().filter(|list| !list.truncated)?;
        Some((list.grid, list.hyperlinks))
    }

    fn frame(&mut self, at: [f32; 2], size: [f32; 2], scale: f32) -> Answer {
        let failed = Failure::CellsFailed;
        let fits = at
            .iter()
            .chain(&size)
            .chain([&scale])
            .all(|v| v.is_finite());
        let pixels = size.map(|side| (side * scale).ceil());
        if !fits || at[0] < 0. || at[1] < 0. || pixels[0] < 1. || pixels[1] < 1. || scale <= 0. {
            return Err(failed);
        }
        if pixels[0] * pixels[1] > MAX_PIXELS {
            return Err(failed);
        }
        let [x, y] = at;
        let [width, height] = size;
        // One row and one column of the viewport give its tracks.
        let columns = self.meta(Viewport {
            x,
            y,
            width,
            height: 1.,
        });
        let rows = self.meta(Viewport {
            x,
            y,
            width: 1.,
            height,
        });
        let (Some((columns, _)), Some((rows, _))) = (columns, rows) else {
            return Err(failed);
        };
        let info = self.book.sheet_info().map_err(|_| Failure::CellsFailed)?;
        let panes = [
            pane(
                &columns.col_offsets,
                columns.start_col,
                columns.col_indices.as_deref(),
                info.frozen_cols,
            ),
            pane(
                &rows.row_offsets,
                rows.start_row,
                rows.row_indices.as_deref(),
                info.frozen_rows,
            ),
        ];

        let [w, h] = pixels.map(|side| side as usize);
        let mut out = Drawn {
            width: w,
            height: h,
            pixels: vec![255; w * h * 4],
        };
        let mut links = Vec::new();
        self.part(&mut out, &mut links, at, [0., 0.], size, panes, scale, 0)?;
        swap_red_blue(&mut out.pixels);
        if self.end.is_none() {
            self.end = self.measure_end(panes);
        }
        links.dedup();
        let reply = Reply::Frame(SheetFrame {
            width: w as u32,
            height: h as u32,
            columns: tracks(columns.start_col, columns.col_indices, columns.col_offsets),
            rows: tracks(rows.start_row, rows.row_indices, rows.row_offsets),
            panes,
            end: self.end,
            links: links.iter().filter_map(|link| self.link(link)).collect(),
        });
        Ok((reply, out.pixels))
    }

    /// Draws the part of a frame between `from` and `to`, in halves where the engine refuses it
    /// whole. `at` is the frame's scroll position; its frozen panes stay in its top left corner.
    #[allow(clippy::too_many_arguments)]
    fn part(
        &self,
        out: &mut Drawn,
        links: &mut Vec<HyperlinkRegion>,
        at: [f32; 2],
        from: [f32; 2],
        to: [f32; 2],
        panes: [f32; 2],
        scale: f32,
        splits: u8,
    ) -> Result<(), Failure> {
        // Where a part past the panes begins in the sheet, and the cells before it that are
        // drawn along; whole device pixels, so that nothing is drawn between two of them.
        let axis = |i: usize| {
            let start = if from[i] > panes[i] {
                from[i] - panes[i]
            } else {
                0.
            };
            let behind = (at[i] + start).min(REACH[i]);
            let behind = (behind * scale).floor() / scale;
            (at[i] + start - behind, behind, start)
        };
        let ((x, behind_x, start_x), (y, behind_y, start_y)) = (axis(0), axis(1));
        let viewport = Viewport {
            x,
            y,
            width: to[0] - start_x + behind_x,
            height: to[1] - start_y + behind_y,
        };
        let sheet = self.book.active_sheet();
        let options = RenderOptions {
            scale,
            ..RenderOptions::default()
        };
        let whole = self.book.display_list_for(sheet, &viewport).ok();
        let whole = whole.filter(|list| !list.truncated).and_then(|list| {
            let target = PngTarget::Viewport { sheet, viewport };
            let drawn = self.book.render_png(target, &options).ok()?;
            let png = ::image::ImageFormat::Png;
            let image = ::image::load_from_memory_with_format(&drawn.bytes, png).ok()?;
            Some((list.hyperlinks, image.into_rgba8()))
        });
        let Some((found, image)) = whole else {
            if splits == MAX_SPLITS {
                return Err(Failure::CellsFailed);
            }
            let side = usize::from(to[1] - from[1] > to[0] - from[0]);
            let middle = f32::midpoint(from[side], to[side]).round();
            let seam = if middle > panes[side] + SEAM {
                middle
            } else {
                panes[side] + SEAM
            };
            if seam >= to[side] {
                return Err(Failure::CellsFailed);
            }
            let (mut first_end, mut second) = (to, from);
            first_end[side] = seam;
            second[side] = seam;
            self.part(out, links, at, from, first_end, panes, scale, splits + 1)?;
            return self.part(out, links, at, second, to, panes, scale, splits + 1);
        };
        links.extend(found);

        let drawn = Drawn {
            width: image.width() as usize,
            height: image.height() as usize,
            pixels: image.into_raw(),
        };
        let bands = |i: usize, behind: f32, start: f32| {
            let shift = ((behind - start) * scale).round() as isize;
            let edge = (panes[i] * scale).round() as isize;
            let [from, to] = [from[i], to[i]].map(|side| (side * scale).round() as isize);
            [(from, edge.min(to), 0), (from.max(edge), to, shift)]
        };
        for (top, bottom, down) in bands(1, behind_y, start_y) {
            for (left, right, along) in bands(0, behind_x, start_x) {
                copy(out, &drawn, [left, top], [right, bottom], [along, down]);
            }
        }
        Ok(())
    }

    /// Where the sheet's last cell ends. A viewport past it makes the engine fail.
    fn measure_end(&self, panes: [f32; 2]) -> Option<[f32; 2]> {
        let last = CellRef::new(LAST_ROW, LAST_COLUMN);
        let (x, y) = (self.book)
            .cell_scroll_position(self.book.active_sheet(), last)
            .ok()?;
        // A viewport one pixel past the frozen panes, on the last cell, shows where it ends.
        let meta = self.meta(Viewport {
            x,
            y,
            width: panes[0] + 1.,
            height: panes[1] + 1.,
        });
        let edges = meta.map_or([0., 0.], |(grid, _)| {
            let end = |offsets: &[f32]| offsets.last().copied().unwrap_or_default();
            [end(&grid.col_offsets), end(&grid.row_offsets)]
        });
        // The engine works in single precision there, so stay a little short of the edge.
        Some([
            x + (edges[0] - panes[0]).max(0.) - 2.,
            y + (edges[1] - panes[1]).max(0.) - 2.,
        ])
    }

    fn resize(&mut self, track: Track, index: u32, by: f32) -> Result<(), Failure> {
        let failed = |_| Failure::TrackFailed;
        let sheet = self.book.active_sheet();
        let last = match track {
            Track::Row => LAST_ROW,
            Track::Column => LAST_COLUMN,
        };
        if index > last || !by.is_finite() {
            return Err(Failure::TrackFailed);
        }
        match track {
            Track::Row => {
                let cell = CellRef::new(index, 0);
                let now = self.book.cell_rect(sheet, cell).map_err(failed)?.h;
                let height = (now + by).clamp(MIN_TRACK, MAX_HEIGHT);
                self.apply(Op::SetRowHeight {
                    sheet,
                    row: index,
                    height: Some(f64::from(height) * 0.75),
                })
            }
            Track::Column => {
                let cell = CellRef::new(0, index);
                let now = self.book.cell_rect(sheet, cell).map_err(failed)?.w;
                let set = |width: f64| Op::SetColWidth {
                    sheet,
                    col: index,
                    width: Some(width),
                };
                // Widths count digits of the workbook's own font, whose size this shows.
                self.apply(set(100.))?;
                let digit = self.book.cell_rect(sheet, cell).map_err(failed)?.w / 100.;
                let width = (now + by).round().clamp(MIN_TRACK, MAX_WIDTH * digit);
                self.apply(set(f64::from(width / digit)))
            }
        }
    }

    fn apply(&mut self, op: Op) -> Result<(), Failure> {
        let done = self.book.apply_ops(vec![op], CalculationOptions::default());
        done.map(|_| ()).map_err(|_| Failure::TrackFailed)
    }

    /// The cells as they show, as tab-separated text.
    fn copy(&self, sheet: u32, cells: Cells) -> Result<String, Failure> {
        let rows = u64::from(cells.bottom.saturating_sub(cells.top)) + 1;
        let columns = u64::from(cells.right.saturating_sub(cells.left)) + 1;
        if rows * columns > MAX_COPIED {
            return Err(Failure::CellsNotCopied);
        }
        let ids = self.book.sheet_ids();
        let target = RangeTarget {
            sheet_id: (ids.get(sheet as usize))
                .ok_or(Failure::CellsNotCopied)?
                .clone(),
            range: RangeAddress::RowCol {
                start: CellPosition {
                    row: cells.top,
                    col: cells.left,
                },
                end: CellPosition {
                    row: cells.bottom,
                    col: cells.right,
                },
            },
        };
        let read = self.book.read_cells(&ReadRequest {
            ranges: vec![target],
        });
        let read = read.ok().and_then(Result::ok);
        let range = read.and_then(|read| read.ranges.into_iter().next());
        let rows = range.ok_or(Failure::CellsNotCopied)?.cells;
        let rows = rows.iter().map(|row| {
            let cells = row.iter().map(|cell| {
                let number = matches!(cell.value, CellValue::Number { .. });
                pasted(&cell.display_text, number)
            });
            cells.collect::<Vec<_>>().join("\t")
        });
        Ok(rows.collect::<Vec<_>>().join("\r\n"))
    }

    fn link(&self, link: &HyperlinkRegion) -> Option<CellLink> {
        let external = link.external_target.as_deref();
        let url = external.filter(|url| is_external(url)).map(|url| {
            let place = link
                .location
                .as_deref()
                .map(|place| place.trim_start_matches('#'));
            match place.filter(|place| !place.is_empty() && !url.contains('#')) {
                Some(place) => format!("{url}#{place}"),
                None => url.to_owned(),
            }
        });
        let place = link.location.as_deref().and_then(|location| {
            let location = location.trim_start_matches('#');
            let current = self.book.active_sheet().0;
            let (sheet, cell) = match location.rsplit_once('!') {
                Some((name, cell)) => {
                    let quoted = name
                        .strip_prefix('\'')
                        .and_then(|name| name.strip_suffix('\''));
                    let name = quoted.map_or(name.to_owned(), |name| name.replace("''", "'"));
                    let name = name.to_lowercase();
                    let sheets = &self.book.model().sheets;
                    let found = sheets
                        .iter()
                        .position(|sheet| sheet.name.to_lowercase() == name);
                    (u32::try_from(found?).ok()?, cell)
                }
                None => (current, location),
            };
            let cell = Cells::parse(cell.split(':').next()?)?;
            Some((sheet, cell.top, cell.left))
        });
        (url.is_some() || place.is_some()).then_some(CellLink {
            cells: Cells {
                top: link.top,
                left: link.left,
                bottom: link.bottom,
                right: link.right,
            },
            url,
            place,
        })
    }
}

/// A sheet's rows or columns in a frame: each with where it starts, and where the last ends.
fn tracks(start: u32, indices: Option<Vec<u32>>, offsets: Vec<f32>) -> (Vec<u32>, Vec<f32>) {
    let count = offsets.len().saturating_sub(1);
    let indices = indices.unwrap_or_else(|| (0..count as u32).map(|i| start + i).collect());
    (indices, offsets)
}

/// Copies what lies between two corners of `to` from `shift` further on in `from`.
fn copy(to: &mut Drawn, from: &Drawn, start: [isize; 2], end: [isize; 2], shift: [isize; 2]) {
    let left = start[0].max(0).max(-shift[0]);
    let right = end[0]
        .min(to.width as isize)
        .min(from.width as isize - shift[0]);
    let top = start[1].max(0).max(-shift[1]);
    let bottom = end[1]
        .min(to.height as isize)
        .min(from.height as isize - shift[1]);
    if left >= right {
        return;
    }
    let length = (right - left) as usize * 4;
    for row in top..bottom {
        let at = (row as usize * to.width + left as usize) * 4;
        let source = ((row + shift[1]) as usize * from.width + (left + shift[0]) as usize) * 4;
        to.pixels[at..at + length].copy_from_slice(&from.pixels[source..source + length]);
    }
}

/// A cell as pasted text (`toTsv`): what a spreadsheet would run as a formula stays text.
fn pasted(text: &str, number: bool) -> String {
    let signed = number && {
        let digits = |c: char| {
            c.is_ascii_digit()
                || c.is_whitespace()
                || matches!(c, '.' | ',' | '%' | 'e' | 'E' | '+' | '-')
                || matches!(c, '$' | '\u{a2}'..='\u{a5}' | '\u{20a0}'..='\u{20cf}')
        };
        text.len() > 1 && text.starts_with(['+', '-']) && text.chars().all(digits)
    };
    let risky = !signed && text.starts_with(['=', '+', '-', '@', '\t', '\r', '\n']);
    let text = if risky {
        format!("'{text}")
    } else {
        text.to_owned()
    };
    if text.contains(['\t', '\n', '\r', '"']) {
        return format!("\"{}\"", text.replace('"', "\"\""));
    }
    text
}
