//! `DelimitedTablePreview`: a CSV or TSV file as a table (`delimitedPreview.ts`,
//! `VirtualTablePreview.tsx`).

use std::sync::Arc;

use gpui_kit::{
    AnyElement, Bounds, Context, FontFeatures, FontWeight, IntoElement, ListAlignment, ListState,
    Pixels, Render, ScrollHandle, SharedString, Task, Window, canvas, div, list, prelude::*, px,
};

use crate::locale;
use crate::prefs::dp;
use crate::theme::Theme;
use crate::ui::{Tipped, icon, text_width, theme};

const ROW_HEADER: f32 = 56.;
const MAX_COLUMNS: usize = 1024;
/// Wider tables size every column alike and draw only the columns in view.
const MEASURED_COLUMNS: usize = 30;

/// `filePreviewDelimiter`: how a file's cells are split, for a file shown as a table.
pub fn delimiter(name: &str, mime: Option<&str>) -> Option<char> {
    let extension = name.rsplit_once('.').map(|(_, of)| of.to_ascii_lowercase());
    let by_name = match extension.as_deref() {
        Some("csv") => Some(','),
        Some("tsv") => Some('\t'),
        _ => None,
    };
    let mime = mime
        .and_then(|mime| mime.split(';').next())
        .map(|mime| mime.trim().to_ascii_lowercase());
    match mime.as_deref() {
        Some("text/csv") => Some(','),
        Some("text/tab-separated-values") => Some('\t'),
        Some("application/vnd.ms-excel") => by_name.filter(|of| *of == ','),
        None | Some("" | "text/plain" | "application/octet-stream" | "binary/octet-stream") => {
            by_name
        }
        Some(_) => None,
    }
}

fn split(text: &str, delimiter: char, max_rows: usize) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut cell = String::new();
    let (mut quoted, mut open) = (false, false);
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '"' {
            if quoted && chars.peek() == Some(&'"') {
                cell.push('"');
                chars.next();
                continue;
            }
            if quoted || cell.is_empty() {
                quoted = !quoted;
                open = true;
                continue;
            }
        }
        if !quoted && (c == delimiter || c == '\n' || c == '\r') {
            row.push(std::mem::take(&mut cell));
            open = c == delimiter;
            if c != delimiter {
                rows.push(std::mem::take(&mut row));
                if c == '\r' && chars.peek() == Some(&'\n') {
                    chars.next();
                }
                if rows.len() == max_rows {
                    return rows;
                }
            }
        } else {
            cell.push(c);
            open = true;
        }
    }
    if open {
        row.push(cell);
        rows.push(row);
    }
    rows
}

/// `createCsvPreviewDetector`: a `.csv` file can be split by semicolons. Records are compared
/// with the header until one tells the two apart; a lasting tie keeps commas.
fn detect(text: &str) -> char {
    const SAMPLE: usize = 200;
    let semicolons = split(text, ';', SAMPLE);
    let commas = split(text, ',', SAMPLE);
    let width = |rows: &[Vec<String>], at: usize| rows.get(at).map_or(1, Vec::len);
    let (header_semicolons, header_commas) = (width(&semicolons, 0), width(&commas, 0));
    if header_semicolons == 1 {
        return ',';
    }
    let filled = |row: &Vec<String>| row.len() > 1 || !row[0].is_empty();
    let records = semicolons.len().max(commas.len());
    for at in (1..records).filter(|at| semicolons.get(*at).is_none_or(filled)) {
        if width(&semicolons, at) != header_semicolons {
            return ',';
        }
        if header_commas == 1 || width(&commas, at) != header_commas {
            return ';';
        }
    }
    if records <= 1 && header_semicolons > header_commas {
        ';'
    } else {
        ','
    }
}

fn parse(text: &str, delimiter: char) -> Vec<Vec<String>> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let text = text.trim_start_matches(['\r', '\n']);
    let delimiter = if delimiter == ',' {
        detect(text)
    } else {
        delimiter
    };
    split(text, delimiter, usize::MAX)
}

pub struct TablePreview {
    rows: Option<Arc<Vec<Vec<String>>>>,
    columns: usize,
    bytes: usize,
    list: ListState,
    scroll: ScrollHandle,
    /// The width the columns were measured for, and theirs.
    sizes: (Pixels, Arc<Vec<f32>>),
    bounds: Bounds<Pixels>,
    /// A sheet of a workbook, whose view says the rest about it; with the rows' own places.
    sheet: Option<Option<Vec<u64>>>,
    _parse: Task<()>,
}

impl TablePreview {
    pub fn new(text: Arc<super::Text>, delimiter: char, cx: &mut Context<Self>) -> Self {
        let bytes = text.contents.len();
        let rows = cx.background_spawn(async move { parse(&text.contents, delimiter) });
        let parse = cx.spawn(async move |this, cx| {
            let rows = rows.await;
            let _ = this.update(cx, |this, cx| {
                this.columns = rows.iter().map(Vec::len).max().unwrap_or(0);
                this.list.reset(rows.len().saturating_sub(1));
                this.rows = Some(Arc::new(rows));
                cx.notify();
            });
        });
        Self {
            rows: None,
            columns: 0,
            bytes,
            list: ListState::new(0, ListAlignment::Top, dp(200.)),
            scroll: ScrollHandle::new(),
            sizes: (px(0.), Arc::default()),
            bounds: Bounds::default(),
            sheet: None,
            _parse: parse,
        }
    }

    /// A workbook's sheet: its columns' letters, then its rows.
    pub fn sheet(rows: Arc<Vec<Vec<String>>>, numbers: Option<Vec<u64>>) -> Self {
        Self {
            columns: rows.first().map_or(0, Vec::len),
            bytes: 0,
            list: ListState::new(rows.len().saturating_sub(1), ListAlignment::Top, dp(200.)),
            rows: Some(rows),
            scroll: ScrollHandle::new(),
            sizes: (px(0.), Arc::default()),
            bounds: Bounds::default(),
            sheet: Some(numbers),
            _parse: Task::ready(()),
        }
    }

    /// How many rows there are under the header.
    pub fn rows(&self) -> usize {
        let rows = self.rows.as_ref().map_or(0, |rows| rows.len());
        rows.saturating_sub(1)
    }

    /// The widths a browser gives an auto-layout table of the header and the first rows, each
    /// column between 128 and 320 before the spare room is shared out.
    fn measure(&mut self, rows: &[Vec<String>], window: &Window) -> Arc<Vec<f32>> {
        let width = self.bounds.size.width;
        if self.sizes.0 == width && !self.sizes.1.is_empty() {
            return self.sizes.1.clone();
        }
        let count = self.columns.min(MAX_COLUMNS);
        let view = f32::from(width);
        let sizes = if self.sheet.is_some() {
            let width = (view - ROW_HEADER) / count.clamp(1, 6) as f32;
            vec![width.clamp(128., 320.); count]
        } else if count > MEASURED_COLUMNS {
            vec![((view - ROW_HEADER) / 6.).clamp(128., 320.); count]
        } else {
            let measure = |text: &str| f32::from(text_width(text, dp(12.), window)) + 24.;
            let (mut least, mut most) = (vec![128f32; count], vec![128f32; count]);
            for (index, row) in rows.iter().take(20).enumerate() {
                for (column, cell) in row.iter().enumerate().take(count) {
                    let line = cell.lines().map(measure).fold(0., f32::max);
                    let word = if index == 0 {
                        line
                    } else {
                        cell.split_whitespace().map(measure).fold(0., f32::max)
                    };
                    least[column] = least[column].max(word.min(320.));
                    most[column] = most[column].max(line.min(320.));
                }
            }
            let room = (view - ROW_HEADER).max(count as f32 * 128.);
            let (low, high) = (least.iter().sum::<f32>(), most.iter().sum::<f32>());
            if high <= room {
                most.iter().map(|most| most * room / high).collect()
            } else if low < room {
                let share = (room - low) / (high - low);
                let columns = least.iter().zip(&most);
                columns
                    .map(|(low, high)| low + (high - low) * share)
                    .collect()
            } else {
                least
            }
        };
        self.sizes = (width, Arc::new(sizes));
        self.list.remeasure();
        self.sizes.1.clone()
    }

    fn table(&mut self, rows: Arc<Vec<Vec<String>>>, theme: &Theme, window: &Window) -> AnyElement {
        let sizes = self.measure(&rows, window);
        let left = -f32::from(self.scroll.offset().x);
        let view = f32::from(self.bounds.size.width);
        let mut edges = vec![0.];
        for size in sizes.iter() {
            edges.push(edges[edges.len() - 1] + size);
        }
        let total = edges[sizes.len()];
        let shown = if sizes.len() <= MEASURED_COLUMNS {
            0..sizes.len()
        } else {
            let first = edges
                .partition_point(|edge| *edge <= left)
                .saturating_sub(2);
            let last = edges.partition_point(|edge| *edge < left + view) + 1;
            first..last.min(sizes.len())
        };
        let lead = edges[shown.start];
        let header = rows[0].clone();
        let numbers = self.sheet.clone().flatten();
        let (border, background) = (theme.border, theme.background);
        let (muted, stripe) = (theme.muted_foreground, theme.muted.opacity(0.3));
        let head = div()
            .flex()
            .flex_none()
            .min_h(dp(29.))
            .border_b_1()
            .border_color(border)
            .bg(theme.muted.opacity(0.6))
            .font_weight(FontWeight::MEDIUM)
            .child(div().flex_none().w(px(ROW_HEADER + lead)))
            .children(shown.clone().map(|column| {
                let label: SharedString = header.get(column).cloned().unwrap_or_default().into();
                div()
                    .id(("table-head", column))
                    .flex_none()
                    .w(px(sizes[column]))
                    .px_3()
                    .py(dp(6.))
                    .border_r_1()
                    .border_color(border.opacity(0.4))
                    .truncate()
                    .child(label.clone())
                    .tip(label)
            }))
            .child(
                div()
                    .absolute()
                    .left(px(left))
                    .top_0()
                    .bottom_0()
                    .w(px(ROW_HEADER))
                    .border_r_1()
                    .border_color(border)
                    .bg(background),
            )
            .relative();
        let body = list(self.list.clone(), move |index, _, _| {
            let row = &rows[index + 1];
            let own = numbers.as_ref().and_then(|numbers| numbers.get(index));
            let number = own.map_or(index as u64, |own| *own) + 1;
            div()
                .relative()
                .flex()
                .min_h(dp(29.))
                .border_b_1()
                .border_color(border.opacity(0.6))
                .when(index % 2 == 1, |line| line.bg(stripe))
                .child(div().flex_none().w(px(ROW_HEADER + lead)))
                .children(shown.clone().map(|column| {
                    div()
                        .flex_none()
                        .w(px(sizes[column]))
                        .px_3()
                        .py(dp(6.))
                        .border_r_1()
                        .border_color(border.opacity(0.4))
                        .children(row.get(column).filter(|cell| !cell.is_empty()).cloned())
                }))
                .child(
                    div()
                        .absolute()
                        .left(px(left))
                        .top_0()
                        .bottom_0()
                        .w(px(ROW_HEADER))
                        .px_2()
                        .py(dp(6.))
                        .border_r_1()
                        .border_color(border)
                        .bg(background)
                        .text_right()
                        .text_color(muted)
                        .child(number.to_string()),
                )
                .into_any_element()
        });
        div()
            .id("table-scroll")
            .flex_1()
            .min_h_0()
            .overflow_x_scroll()
            .restrict_scroll_to_axis()
            .track_scroll(&self.scroll)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .h_full()
                    .w(px(view.max(total + ROW_HEADER)))
                    .child(head)
                    .child(body.flex_1().min_h_0()),
            )
            .into_any_element()
    }
}

impl Render for TablePreview {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let frame = div()
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .text_xs()
            .line_height(dp(16.))
            .font_features(FontFeatures(Arc::new(vec![("tnum".into(), 1)])));
        let Some(rows) = self.rows.clone() else {
            return frame.items_center().justify_center().child(icon(
                "loader-circle",
                dp(24.),
                theme.muted_foreground,
            ));
        };
        let plural = |count: usize, noun: &str| {
            let end = if count == 1 { "" } else { "s" };
            format!("{} {noun}{end}", locale::number(count))
        };
        let size = match self.bytes {
            0 => "0 bytes".to_owned(),
            bytes => crate::attachments::size_label(bytes as u64),
        };
        let summary = format!(
            "{} · {} · {size}",
            plural(rows.len().saturating_sub(1), "row"),
            plural(self.columns.min(MAX_COLUMNS), "column"),
        );
        let view = cx.entity().downgrade();
        let measured = self.bounds.size.width > px(0.);
        let of_workbook = self.sheet.is_some();
        frame
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let _ = view.update(cx, |this, cx| {
                            if this.bounds != bounds {
                                this.bounds = bounds;
                                crate::preview::redraw(&cx.entity().downgrade(), window, cx);
                            }
                        });
                    },
                    |_, (), _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .when(!of_workbook, |frame| {
                frame.child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .min_h(dp(40.))
                        .px_3()
                        .py_2()
                        .border_b_1()
                        .border_color(theme.border.opacity(0.6))
                        .text_color(theme.muted_foreground)
                        .child(summary),
                )
            })
            .when(self.columns > MAX_COLUMNS, |frame| {
                frame.child(
                    div()
                        .flex_none()
                        .px_3()
                        .py(dp(6.))
                        .border_b_1()
                        .border_color(theme.warning.opacity(0.2))
                        .text_color(theme.warning_foreground)
                        .child(
                            "Showing the first 1,024 columns. Source and Save retain every column.",
                        ),
                )
            })
            .map(|frame| {
                if rows.is_empty() {
                    frame.child(
                        div()
                            .flex()
                            .flex_1()
                            .items_center()
                            .justify_center()
                            .p_6()
                            .text_color(theme.muted_foreground)
                            .child("This file is empty."),
                    )
                } else if measured {
                    frame.child(self.table(rows, &theme, window))
                } else {
                    frame
                }
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_line_ends_and_semicolons_split_as_the_web_splits_them() {
        let rows = parse("\u{feff}\r\na,\"b, \"\"c\"\"\nd\",e\r\n1,,\"\"\n", ',');
        assert_eq!(rows, [vec!["a", "b, \"c\"\nd", "e"], vec!["1", "", ""]]);
        assert_eq!(parse("a;b\n1,5;2\n", ','), [["a", "b"], ["1,5", "2"]]);
        assert_eq!(parse("a;x,b\n1,2\n", ','), [["a;x", "b"], ["1", "2"]]);
        assert_eq!(parse("a\tb", '\t'), [["a", "b"]]);
    }
}
