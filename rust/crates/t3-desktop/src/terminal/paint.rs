//! Draws a terminal grid the way the web's Canvas renderer does (`terminal/ghostty/renderer.ts`):
//! merged background spans per row, then text batched into style runs, then the cursor. A frame
//! costs a few dozen shaped runs, not one element per cell; GPUI's line cache reuses unchanged
//! rows' shaping from the previous frame.

use alacritty_terminal::index::Point;
use alacritty_terminal::term::TermMode;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor, Rgb};
use gpui_kit::{
    App, BorderStyle, Bounds, Font, FontFallbacks, FontStyle, FontWeight, Hsla, Pixels,
    SharedString, TextAlign, TextRun, Window, fill, font, outline, point, px, size,
};

use super::emulator::Emulator;
use crate::assets::MONO_FONT;

/// `CONTENT_PADDING` (surface.ts): the inset around the rows.
pub const PADDING: Pixels = px(4.);
/// `fontSizeCode`'s default; the terminal uses it unless advanced typography is on.
pub const FONT_SIZE: Pixels = px(13.);

/// The web's VS Code palettes and cursor/selection colours (`ThreadTerminalDrawer.tsx`).
pub struct TerminalColors {
    pub background: Hsla,
    pub foreground: Hsla,
    pub cursor: Hsla,
    pub selection: Hsla,
    pub ansi: [Hsla; 16],
}

const LIGHT_ANSI: [u32; 16] = [
    0x000000, 0xcd3131, 0x107c10, 0x949800, 0x0451a5, 0xbc05bc, 0x0598bc, 0x555555, 0x666666,
    0xcd3131, 0x14ce14, 0xb5ba00, 0x0451a5, 0xbc05bc, 0x0598bc, 0xa5a5a5,
];
const DARK_ANSI: [u32; 16] = [
    0x000000, 0xcd3131, 0x0dbc79, 0xe5e510, 0x2472c8, 0xbc3fbc, 0x11a8cd, 0xe5e5e5, 0x666666,
    0xf14c4c, 0x23d18b, 0xf5f543, 0x3b8eea, 0xd670d6, 0x29b8db, 0xe5e5e5,
];

fn rgb(value: u32) -> Hsla {
    gpui_kit::rgb(value).into()
}

fn rgba(r: u8, g: u8, b: u8, a: f32) -> Hsla {
    let mut color: Hsla = gpui_kit::Rgba {
        r: f32::from(r) / 255.,
        g: f32::from(g) / 255.,
        b: f32::from(b) / 255.,
        a: 1.,
    }
    .into();
    color.a = a;
    color
}

impl TerminalColors {
    pub fn new(theme: &crate::theme::Theme) -> Self {
        let dark = theme.is_dark();
        let palette = if dark { DARK_ANSI } else { LIGHT_ANSI };
        Self {
            // `--terminal-background` / `--terminal-foreground` alias the app's tokens.
            background: theme.background,
            foreground: theme.foreground,
            cursor: if dark {
                rgba(180, 203, 255, 1.)
            } else {
                rgba(38, 56, 78, 1.)
            },
            selection: if dark {
                rgba(180, 203, 255, 0.25)
            } else {
                rgba(37, 63, 99, 0.2)
            },
            ansi: palette.map(rgb),
        }
    }

    fn indexed(&self, index: u8) -> Hsla {
        match index {
            0..=15 => self.ansi[usize::from(index)],
            16..=231 => {
                let level = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
                let i = index - 16;
                rgba(level(i / 36), level((i / 6) % 6), level(i % 6), 1.)
            }
            _ => {
                let v = 8 + (index - 232) * 10;
                rgba(v, v, v, 1.)
            }
        }
    }

    fn resolve(&self, color: Color, overrides: &Colors) -> Hsla {
        let from_rgb = |c: Rgb| rgba(c.r, c.g, c.b, 1.);
        match color {
            Color::Spec(c) => from_rgb(c),
            Color::Indexed(index) => {
                overrides[usize::from(index)].map_or_else(|| self.indexed(index), from_rgb)
            }
            Color::Named(named) => {
                if let Some(c) = overrides[named as usize] {
                    return from_rgb(c);
                }
                match named {
                    NamedColor::Foreground
                    | NamedColor::BrightForeground
                    | NamedColor::DimForeground => self.foreground,
                    NamedColor::Background => self.background,
                    NamedColor::Cursor => self.cursor,
                    NamedColor::DimBlack => self.ansi[0],
                    NamedColor::DimRed => self.ansi[1],
                    NamedColor::DimGreen => self.ansi[2],
                    NamedColor::DimYellow => self.ansi[3],
                    NamedColor::DimBlue => self.ansi[4],
                    NamedColor::DimMagenta => self.ansi[5],
                    NamedColor::DimCyan => self.ansi[6],
                    NamedColor::DimWhite => self.ansi[7],
                    other => self.ansi[(other as usize).min(15)],
                }
            }
        }
    }
}

/// Cell geometry for the terminal font (`renderer.ts` `measureCell`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Metrics {
    pub cell_width: Pixels,
    pub cell_height: Pixels,
}

pub fn terminal_font(weight: FontWeight, italic: bool) -> Font {
    let mut font = font(MONO_FONT);
    font.weight = weight;
    font.style = if italic {
        FontStyle::Italic
    } else {
        FontStyle::Normal
    };
    // The web appends Nerd Font fallbacks so prompt glyphs render.
    font.fallbacks = Some(FontFallbacks::from_fonts(vec![
        "Symbols Nerd Font Mono".into(),
        "CaskaydiaCove Nerd Font Mono".into(),
        "JetBrainsMono Nerd Font".into(),
        "DejaVu Sans Mono".into(),
        "Noto Sans Mono".into(),
    ]));
    font
}

pub fn metrics(window: &Window) -> Metrics {
    let text = window.text_system();
    let font_id = text.resolve_font(&terminal_font(FontWeight::NORMAL, false));
    let cell_width = text
        .advance(font_id, FONT_SIZE, 'M')
        .map_or(px(7.8), |advance| advance.width);
    let glyph_height = text.ascent(font_id, FONT_SIZE) + text.descent(font_id, FONT_SIZE).abs();
    let cell_height = px((f32::from(FONT_SIZE) * 1.35)
        .round()
        .max(f32::from(glyph_height).ceil())
        .max(1.));
    Metrics {
        cell_width,
        cell_height,
    }
}

/// Columns and rows that fit `bounds` (`floor((w − 8) / cellW)`).
pub fn fit(bounds: Bounds<Pixels>, metrics: Metrics) -> (usize, usize) {
    let width = f32::from(bounds.size.width - PADDING * 2.);
    let height = f32::from(bounds.size.height - PADDING * 2.);
    let cols = (width / f32::from(metrics.cell_width)).floor().max(1.) as usize;
    let rows = (height / f32::from(metrics.cell_height)).floor().max(1.) as usize;
    (cols, rows)
}

/// Where row 0 is drawn: rows anchor to the bottom once there is scrollback.
pub fn origin_y(bounds: Bounds<Pixels>, rows: usize, metrics: Metrics, anchor: bool) -> Pixels {
    if !anchor {
        return PADDING;
    }
    let slack = bounds.size.height - PADDING * 2. - metrics.cell_height * rows as f32;
    PADDING + slack.max(px(0.))
}

/// A span of one row's text drawn with one style, starting at `col`.
struct Run {
    col: usize,
    style: Style,
    start: usize,
    end: usize,
    ascii: bool,
}

#[derive(Clone, PartialEq)]
struct Style {
    color: Hsla,
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
}

/// A cell to draw: row, column, glyph, zero-width extras, style and whether it is wide.
type TextCell = (i32, usize, char, Option<Vec<char>>, Style, bool);

#[allow(clippy::too_many_arguments)]
pub fn paint(
    emulator: &Emulator,
    bounds: Bounds<Pixels>,
    metrics: Metrics,
    colors: &TerminalColors,
    focused: bool,
    link: Option<(Point, Point)>,
    window: &mut Window,
    cx: &mut App,
) {
    window.paint_quad(fill(bounds, colors.background));
    // `inHoveredLink`: the hovered link's cells are underlined in their own colour.
    let in_link = |at: Point| link.is_some_and(|(start, end)| start <= at && at <= end);
    let grid = emulator.size();
    let content = emulator.term.renderable_content();
    let display_offset = content.display_offset as i32;
    let anchor = emulator.history_len() > 0;
    let left = bounds.origin.x + PADDING;
    let top = bounds.origin.y + origin_y(bounds, grid.rows, metrics, anchor);
    let cell_w = metrics.cell_width;
    let cell_h = metrics.cell_height;
    let selection = content.selection;
    let overrides = content.colors;
    let cursor = content.cursor;
    let cursor_row = cursor.point.line.0 + display_offset;
    let cell_origin =
        |col: usize, row: usize| point(left + cell_w * col as f32, top + cell_h * row as f32);

    // One pass collects each row's background spans and text runs.
    let mut row_text = String::new();
    let mut runs: Vec<Run> = Vec::new();
    let mut current_row: i32 = i32::MIN;
    let mut bg_span: Option<(usize, usize, Hsla)> = None; // (start col, end col, colour)
    let mut cursor_cell: Option<(char, Hsla, bool)> = None;

    let flush_row = |row: i32,
                     row_text: &mut String,
                     runs: &mut Vec<Run>,
                     window: &mut Window,
                     cx: &mut App| {
        if row < 0 {
            runs.clear();
            row_text.clear();
            return;
        }
        let y = top + cell_h * row as f32;
        for Run {
            col,
            style,
            start,
            end,
            ..
        } in runs.drain(..)
        {
            let text = &row_text[start..end];
            if text.trim().is_empty() {
                continue;
            }
            let x = left + cell_w * col as f32;
            let weight = if style.bold {
                FontWeight::BOLD
            } else {
                FontWeight::NORMAL
            };
            let run = TextRun {
                len: text.len(),
                font: terminal_font(weight, style.italic),
                color: style.color,
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            let width = cell_w * text.chars().count() as f32;
            let shaped = window.text_system().shape_line(
                SharedString::from(text.to_owned()),
                FONT_SIZE,
                &[run],
                None,
            );
            let _ = shaped.paint(point(x, y), cell_h, TextAlign::Left, None, window, cx);
            if style.underline {
                window.paint_quad(fill(
                    Bounds::new(point(x, y + cell_h - px(2.)), size(width, px(1.))),
                    style.color,
                ));
            }
            if style.strike {
                window.paint_quad(fill(
                    Bounds::new(
                        point(x, y + px((f32::from(cell_h) * 0.55).floor())),
                        size(width, px(1.)),
                    ),
                    style.color,
                ));
            }
        }
        row_text.clear();
    };

    let paint_bg = |span: (usize, usize, Hsla), row: i32, window: &mut Window| {
        let (start, end, color) = span;
        let origin = cell_origin(start, row as usize);
        window.paint_quad(fill(
            Bounds::new(origin, size(cell_w * (end - start) as f32, cell_h)),
            color,
        ));
    };

    // Backgrounds and selection paint first, so all text sits on top of them.
    let mut text_cells: Vec<TextCell> = Vec::new();
    for indexed in content.display_iter {
        let row = indexed.point.line.0 + display_offset;
        if row < 0 || row as usize >= grid.rows {
            continue;
        }
        let col = indexed.point.column.0;
        let cell = indexed.cell;
        if row != current_row {
            if let Some(span) = bg_span.take() {
                paint_bg(span, current_row, window);
            }
            current_row = row;
        }
        if cell
            .flags
            .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
        {
            continue;
        }
        let mut fg = colors.resolve(cell.fg, overrides);
        let mut bg = colors.resolve(cell.bg, overrides);
        if cell.flags.contains(Flags::INVERSE) {
            std::mem::swap(&mut fg, &mut bg);
        }
        if cell.flags.contains(Flags::DIM) {
            fg = blend(fg, bg, 155. / 255.);
        }
        let wide = cell.flags.contains(Flags::WIDE_CHAR);
        let width = if wide { 2 } else { 1 };
        if bg != colors.background {
            match &mut bg_span {
                Some((_, end, color)) if *end == col && *color == bg => *end = col + width,
                _ => {
                    if let Some(span) = bg_span.take() {
                        paint_bg(span, row, window);
                    }
                    bg_span = Some((col, col + width, bg));
                }
            }
        } else if let Some(span) = bg_span.take() {
            paint_bg(span, row, window);
        }
        if selection.is_some_and(|range| {
            range.contains(Point::new(indexed.point.line, indexed.point.column))
        }) {
            window.paint_quad(fill(
                Bounds::new(
                    cell_origin(col, row as usize),
                    size(cell_w * width as f32, cell_h),
                ),
                colors.selection,
            ));
        }
        let is_cursor = row == cursor_row && col == cursor.point.column.0;
        if is_cursor {
            cursor_cell = Some((cell.c, bg, wide));
        }
        if cell.flags.contains(Flags::HIDDEN) {
            continue;
        }
        let style = Style {
            color: fg,
            bold: cell.flags.contains(Flags::BOLD),
            italic: cell.flags.contains(Flags::ITALIC),
            underline: cell.flags.intersects(Flags::ALL_UNDERLINES)
                || in_link(Point::new(indexed.point.line, indexed.point.column)),
            strike: cell.flags.contains(Flags::STRIKEOUT),
        };
        let zero = cell.zerowidth().map(<[char]>::to_vec);
        text_cells.push((row, col, cell.c, zero, style, wide));
    }
    if let Some(span) = bg_span.take() {
        paint_bg(span, current_row, window);
    }

    // Text: contiguous ASCII cells with one style share a run; any other glyph is its own run,
    // pinned to its cell so fallback fonts can't shift the columns after it.
    current_row = i32::MIN;
    let mut next_col = usize::MAX;
    for (row, col, ch, zero, style, wide) in text_cells {
        if row != current_row {
            flush_row(current_row, &mut row_text, &mut runs, window, cx);
            current_row = row;
            next_col = usize::MAX;
        }
        let simple = ch.is_ascii() && zero.is_none() && !wide;
        let extends = simple
            && next_col == col
            && runs
                .last()
                .is_some_and(|last| last.ascii && last.style == style);
        let start = row_text.len();
        row_text.push(ch);
        if let Some(zero) = zero {
            row_text.extend(zero);
        }
        if extends {
            if let Some(last) = runs.last_mut() {
                last.end = row_text.len();
            }
        } else {
            runs.push(Run {
                col,
                style,
                start,
                end: row_text.len(),
                ascii: simple,
            });
        }
        next_col = if simple { col + 1 } else { usize::MAX };
    }
    flush_row(current_row, &mut row_text, &mut runs, window, cx);

    // Cursor (`renderer.ts` drawCursor): only on the live screen, not scrolled-back history.
    if cursor.shape == CursorShape::Hidden
        || !content.mode.contains(TermMode::SHOW_CURSOR)
        || cursor_row < 0
        || cursor_row as usize >= grid.rows
    {
        return;
    }
    let (ch, cell_bg, wide) = cursor_cell.unwrap_or((' ', colors.background, false));
    let origin = cell_origin(cursor.point.column.0, cursor_row as usize);
    let width = cell_w * if wide { 2. } else { 1. };
    let shape = if focused {
        cursor.shape
    } else {
        CursorShape::HollowBlock
    };
    match shape {
        CursorShape::Block => {
            window.paint_quad(fill(
                Bounds::new(origin, size(width, cell_h)),
                colors.cursor,
            ));
            if !ch.is_whitespace() {
                let text = ch.to_string();
                let run = TextRun {
                    len: text.len(),
                    font: terminal_font(FontWeight::NORMAL, false),
                    color: cell_bg,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let shaped = window
                    .text_system()
                    .shape_line(text.into(), FONT_SIZE, &[run], None);
                let _ = shaped.paint(origin, cell_h, TextAlign::Left, None, window, cx);
            }
        }
        CursorShape::Beam => {
            window.paint_quad(fill(
                Bounds::new(origin, size(px(2.), cell_h)),
                colors.cursor,
            ));
        }
        CursorShape::Underline => window.paint_quad(fill(
            Bounds::new(
                point(origin.x, origin.y + cell_h - px(2.)),
                size(width, px(2.)),
            ),
            colors.cursor,
        )),
        CursorShape::HollowBlock | CursorShape::Hidden => {
            window.paint_quad(outline(
                Bounds::new(
                    point(origin.x + px(0.5), origin.y + px(0.5)),
                    size(width - px(1.), cell_h - px(1.)),
                ),
                colors.cursor,
                BorderStyle::Solid,
            ));
        }
    }
}

/// `(fg * w + bg * (1 − w))` in RGB, as the web's faint text.
fn blend(fg: Hsla, bg: Hsla, weight: f32) -> Hsla {
    let fg = fg.to_rgb();
    let bg = bg.to_rgb();
    gpui_kit::Rgba {
        r: fg.r * weight + bg.r * (1. - weight),
        g: fg.g * weight + bg.g * (1. - weight),
        b: fg.b * weight + bg.b * (1. - weight),
        a: 1.,
    }
    .into()
}

/// The overlay scrollbar (`surface.ts`): a 6px track inset 4px top and bottom, 1px from the
/// right edge, with an 18px minimum thumb; hidden when there is no history.
pub fn paint_scrollbar(
    emulator: &Emulator,
    bounds: Bounds<Pixels>,
    theme: &crate::theme::Theme,
    window: &mut Window,
) {
    let history = emulator.history_len();
    if history == 0 {
        return;
    }
    let rows = emulator.size().rows;
    let total = (history + rows) as f32;
    let max_offset = history as f32;
    let track_top = bounds.origin.y + px(4.);
    let track_height = bounds.size.height - px(8.);
    if track_height <= px(0.) {
        return;
    }
    let thumb_height = (track_height * (rows as f32 / total))
        .max(px(18.))
        .min(track_height);
    let travel = track_height - thumb_height;
    // Offset from the top of the history, as the web measures it.
    let offset = max_offset - emulator.display_offset() as f32;
    let thumb_top = track_top + travel * (offset / max_offset);
    let color = if theme.is_dark() {
        rgba(255, 255, 255, 0.36)
    } else {
        rgba(217, 217, 217, 1.)
    };
    // `inset-x-px` inside the 6px track that sits 1px from the right edge.
    let x = bounds.origin.x + bounds.size.width - px(6.);
    let mut thumb = fill(
        Bounds::new(point(x, thumb_top), size(px(4.), thumb_height)),
        color,
    );
    thumb.corner_radii = px(3.).into();
    window.paint_quad(thumb);
}
