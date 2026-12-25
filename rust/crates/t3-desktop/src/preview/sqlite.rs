//! `BinaryViewer` for databases: a table's rows, a page at a time.

use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FocusHandle, InteractiveElement, IntoElement, ParentElement, Render,
    ScrollHandle, StatefulInteractiveElement, Styled, Task, Window, deferred, div, px,
};
use t3_preview::protocol::{Kind, Reply, Request, Table};

use super::worker::{Answered, REQUEST_TIME, Worker};
use super::{
    border, explained, failure_text, loading, notice, plural, scroll_key, stopped_text, tool,
};
use crate::attachments::size_label;
use crate::i18n::t;
use crate::locale;
use crate::prefs::dp;
use crate::settings::widgets::{menu_item, select_row_fill, select_step, select_trigger};
use crate::theme::Theme;
use crate::ui::theme;

/// `SQLITE_PAGE_SIZE`.
const PAGE: u64 = 50;

enum Rows {
    Loading,
    Shown {
        columns: Vec<String>,
        rows: Vec<Vec<String>>,
        /// Each column's width.
        widths: Vec<f32>,
    },
    Failed(String),
}

pub struct SqliteView {
    tables: Vec<Table>,
    size: u64,
    worker: Rc<Worker>,
    table: usize,
    page: u64,
    rows: Rows,
    picker: bool,
    highlight: Option<usize>,
    picker_focus: FocusHandle,
    trigger_focus: FocusHandle,
    scroll: ScrollHandle,
    focus: FocusHandle,
    task: Task<()>,
}

impl SqliteView {
    pub fn new(tables: Vec<Table>, size: u64, worker: Rc<Worker>, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            tables,
            size,
            worker,
            table: 0,
            page: 0,
            rows: Rows::Loading,
            picker: false,
            highlight: None,
            picker_focus: cx.focus_handle(),
            trigger_focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            focus: cx.focus_handle(),
            task: Task::ready(()),
        };
        this.load(0, 0, cx);
        this
    }

    fn busy(&self) -> bool {
        matches!(self.rows, Rows::Loading)
    }

    fn load(&mut self, table: usize, page: u64, cx: &mut Context<Self>) {
        let Some(name) = self.tables.get(table).map(|table| table.name.clone()) else {
            return;
        };
        (self.table, self.page) = (table, page);
        self.rows = Rows::Loading;
        self.scroll.set_offset(gpui_kit::Point::default());
        let request = Request::Rows { table: name, page };
        let answer = self.worker.ask(request, Arc::default(), REQUEST_TIME);
        self.task = cx.spawn(async move |this, cx| {
            let answer = answer.await;
            let _ = this.update(cx, |this, cx| {
                this.rows = shown(answer);
                cx.notify();
            });
        });
        cx.notify();
    }

    fn open_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy() {
            return;
        }
        self.picker = !self.picker;
        self.highlight = Some(self.table);
        if self.picker {
            window.focus(&self.picker_focus, cx);
        }
        cx.notify();
    }

    fn pick(&mut self, table: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.picker = false;
        window.focus(&self.trigger_focus, cx);
        self.load(table, 0, cx);
    }

    fn picker_key(
        &mut self,
        event: &gpui_kit::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let all: Vec<usize> = (0..self.tables.len()).collect();
        match event.keystroke.key.as_str() {
            "enter" | "space" => {
                if let Some(at) = self.highlight {
                    self.pick(at, window, cx);
                }
            }
            "escape" | "tab" => {
                self.picker = false;
                window.focus(&self.trigger_focus, cx);
            }
            key => {
                let Some(next) = select_step(&all, self.highlight, key) else {
                    return;
                };
                self.highlight = Some(next);
            }
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn label(table: &Table) -> String {
        let rows = plural(table.count as usize, "row", "rows");
        format!("{} ({rows})", table.name)
    }

    fn toolbar(&self, table: &Table, theme: &Theme, cx: &Context<Self>) -> AnyElement {
        let busy = self.busy();
        let trigger = select_trigger("sqlite-table", None, Self::label(table), 0., theme)
            .w_full()
            .h(dp(24.))
            .text_xs()
            .line_height(dp(16.))
            .track_focus(&self.trigger_focus)
            .on_click(cx.listener(|this, _, window, cx| this.open_picker(window, cx)));
        let popup = self.picker.then(|| {
            let rows = self.tables.iter().enumerate().map(|(index, table)| {
                let row = menu_item(
                    ("sqlite-table", index),
                    None,
                    Self::label(table),
                    false,
                    false,
                    theme,
                );
                select_row_fill(
                    row,
                    self.highlight == Some(index),
                    index == self.table,
                    theme,
                )
                .on_click(cx.listener(move |this, _, window, cx| this.pick(index, window, cx)))
            });
            deferred(
                div().absolute().top(dp(28.)).left_0().child(
                    crate::ui::popup(theme)
                        .id("sqlite-tables")
                        .track_focus(&self.picker_focus)
                        .on_key_down(cx.listener(Self::picker_key))
                        .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                            this.picker = false;
                            cx.notify();
                        }))
                        .max_h(dp(320.))
                        .overflow_y_scroll()
                        .p_1()
                        .min_w(dp(160.))
                        .children(rows),
                ),
            )
            .with_priority(1)
        });
        let range = if table.count == 0 {
            t("0 rows").to_owned()
        } else {
            tr!(
                "{start}–{end} of {total}",
                start = locale::number(self.page * PAGE + 1),
                end = locale::number(table.count.min((self.page + 1) * PAGE)),
                total = locale::number(table.count)
            )
        };
        let (back, next) = (
            !busy && self.page > 0,
            !busy && (self.page + 1) * PAGE < table.count,
        );
        let (at, page) = (self.table, self.page);
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .min_h(dp(40.))
            .px_3()
            .py_1()
            .border_b_1()
            .border_color(border(theme))
            .text_xs()
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_w(dp(128.))
                    .child(trigger)
                    .children(popup),
            )
            .child(
                tool(
                    "sqlite-back",
                    "chevron-left",
                    t("Previous rows"),
                    back,
                    theme,
                )
                .when(back, |button| {
                    button.on_click(cx.listener(move |this, _, _, cx| {
                        this.load(at, page - 1, cx);
                    }))
                }),
            )
            .child(div().flex_none().child(range))
            .child(
                tool("sqlite-next", "chevron-right", t("Next rows"), next, theme).when(
                    next,
                    |button| {
                        button.on_click(cx.listener(move |this, _, _, cx| {
                            this.load(at, page + 1, cx);
                        }))
                    },
                ),
            )
            .into_any_element()
    }

    fn table(
        &self,
        columns: &[String],
        rows: &[Vec<String>],
        widths: &[f32],
        theme: &Theme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let edge = border(theme);
        let cell = |index: usize, text: &str| {
            let mut cell = div();
            // A table spreads its spare room over the columns by their width.
            cell.style().flex_grow = Some(widths[index]);
            cell.flex_shrink_0()
                .flex_basis(px(widths[index]))
                .min_w_0()
                .px_3()
                .border_r_1()
                .border_b_1()
                .border_color(edge)
                .child(text.to_owned())
        };
        let head = columns.iter().enumerate().map(|(index, name)| {
            cell(index, name)
                .py_2()
                .whitespace_nowrap()
                .font_weight(gpui_kit::FontWeight::MEDIUM)
        });
        let body = rows.iter().enumerate().map(|(at, row)| {
            div()
                .flex()
                .when(at % 2 == 1, |line| line.bg(theme.muted.opacity(0.3)))
                .children(
                    row.iter()
                        .take(widths.len())
                        .enumerate()
                        .map(|(index, text)| cell(index, text).py(dp(6.))),
                )
        });
        let width: f32 = widths.iter().sum();
        let down = self.scroll.clone();
        div()
            .id("sqlite-rows")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event, _, cx| {
                if scroll_key(event, &this.scroll) {
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .flex_1()
            .min_h_0()
            .px(dp(6.))
            .overflow_scroll()
            .track_scroll(&self.scroll)
            .text_xs()
            .line_height(dp(16.))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .w(px(width))
                    .min_w_full()
                    .child(
                        // `sticky top-0`: the header is moved down by what is scrolled.
                        deferred(
                            div()
                                .flex()
                                .relative()
                                .top(-down.offset().y)
                                .bg(theme.background)
                                .children(head),
                        )
                        .with_priority(0),
                    )
                    .children(body)
                    .when(rows.is_empty(), |view| {
                        view.child(
                            div()
                                .p_6()
                                .text_color(theme.muted_foreground)
                                .child(t("This table is empty.")),
                        )
                    }),
            )
            .into_any_element()
    }
}

/// Columns as wide as their longest line, between `min-w-32` and `max-w-80`.
fn widths(columns: &[String], rows: &[Vec<String>]) -> Vec<f32> {
    let length = |text: &str| {
        let lines = text.lines().map(|line| line.chars().count());
        lines.max().unwrap_or(0) as f32
    };
    let columns = columns.iter().enumerate().map(|(index, name)| {
        let cells = rows.iter().filter_map(|row| row.get(index));
        let longest = cells.map(|cell| length(cell)).fold(length(name), f32::max);
        // Inter's digits and lower-case letters average 6.7px at 12px.
        (longest * 6.7 + 25.).clamp(128., 320.)
    });
    columns.collect()
}

fn shown(answer: Answered) -> Rows {
    match answer {
        Ok((Reply::Rows { columns, rows }, _)) => Rows::Shown {
            widths: widths(&columns, &rows),
            columns,
            rows,
        },
        Ok((Reply::Error { failure }, _)) => Rows::Failed(explained(&failure)),
        Ok(_) => Rows::Failed(t("Could not preview this file.").into()),
        Err(stopped) => Rows::Failed(stopped_text(stopped, Kind::Sqlite)),
    }
}

impl Render for SqliteView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let frame = div().flex().flex_col().flex_1().min_h_0().overflow_hidden();
        let Some(table) = self.tables.get(self.table) else {
            return frame.child(
                div()
                    .p_6()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(t("This database has no readable tables.")),
            );
        };
        let columns = match &self.rows {
            Rows::Shown { columns, .. } => plural(columns.len(), "column", "columns"),
            _ => t("… columns").into(),
        };
        let status = format!(
            "{} · {columns} · {}",
            plural(table.count as usize, "row", "rows"),
            size_label(self.size)
        );
        let body = match &self.rows {
            Rows::Loading => loading(&theme).into_any_element(),
            Rows::Failed(message) => failure_text(message.clone(), &theme).into_any_element(),
            Rows::Shown {
                columns,
                rows,
                widths,
            } => self.table(columns, rows, widths, &theme, cx),
        };
        let limits = t(
            "Read-only. Up to 50 columns and 1,024 characters per cell. Blob contents are omitted.",
        );
        frame
            .child(self.toolbar(table, &theme, cx))
            .child(
                div()
                    .flex_none()
                    .px_3()
                    .py_2()
                    .border_b_1()
                    .border_color(border(&theme))
                    .text_xs()
                    .line_height(dp(16.))
                    .text_color(theme.muted_foreground)
                    .child(status),
            )
            .child(notice(limits, &theme))
            .child(body)
    }
}
