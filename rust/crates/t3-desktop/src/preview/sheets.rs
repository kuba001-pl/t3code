//! `OfficeViewer` for spreadsheets: the values of each sheet's cells.

use std::sync::Arc;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext as _, Context, Entity, IntoElement, ParentElement, Render, Styled, Window, div,
};
use t3_preview::protocol::Sheet;

use super::{border, notice, pager, picker, plural};
use crate::attachments::size_label;
use crate::files::table::TablePreview;
use crate::i18n::t;
use crate::prefs::dp;
use crate::ui::theme;

pub struct SheetsView {
    sheets: Vec<Sheet>,
    /// Each sheet's table, made when it is first shown.
    tables: Vec<Option<Entity<TablePreview>>>,
    sheet: usize,
    size: u64,
    picker: bool,
}

impl SheetsView {
    pub fn new(sheets: Vec<Sheet>, size: u64, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            tables: sheets.iter().map(|_| None).collect(),
            sheets,
            sheet: 0,
            size,
            picker: false,
        };
        this.show(0, cx);
        this
    }

    fn show(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(sheet) = self.sheets.get_mut(index) else {
            return;
        };
        self.sheet = index;
        self.picker = false;
        if !sheet.rows.is_empty() {
            let columns = (0..sheet.columns).map(|at| {
                let numbers = sheet.column_numbers.as_ref();
                let number = numbers.and_then(|numbers| numbers.get(at)).copied();
                column_label(number.unwrap_or(at as u64))
            });
            let mut rows = vec![columns.collect()];
            rows.append(&mut sheet.rows);
            let numbers = sheet.row_numbers.take();
            let table = cx.new(|_| TablePreview::sheet(Arc::new(rows), numbers));
            self.tables[index] = Some(table);
        }
        cx.notify();
    }

    fn name(&self, index: usize) -> String {
        let name = self.sheets.get(index).and_then(|sheet| sheet.name.clone());
        name.unwrap_or_else(|| tr!("Sheet {number}", number = index + 1))
    }
}

/// `columnLabel`: A to Z, then AA.
pub fn column_label(mut index: u64) -> String {
    let mut label = Vec::new();
    loop {
        label.push(char::from(b'A' + (index % 26) as u8));
        if index < 26 {
            break;
        }
        index = index / 26 - 1;
    }
    label.iter().rev().collect()
}

impl Render for SheetsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let count = self.sheets.len();
        let rows = self.picker.then(|| {
            let row = |index| (self.name(index), index == self.sheet);
            (0..count).map(row).collect()
        });
        let select = picker(
            "sheet",
            self.name(self.sheet),
            rows,
            &theme,
            cx,
            |this, open, cx| {
                this.picker = open;
                cx.notify();
            },
            Self::show,
        );
        let select = div().flex_1().min_w_0().flex().child(select);
        let ends = [self.sheet > 0, self.sheet + 1 < count];
        let turn = |this: &mut Self, by: isize, cx: &mut Context<Self>| {
            this.show(this.sheet.saturating_add_signed(by), cx);
        };
        let pager = pager(
            [t("Previous sheet"), t("Next sheet")],
            ends,
            select,
            &theme,
            cx,
            turn,
        );
        let frame = div().flex().flex_col().flex_1().min_h_0().child(pager);
        let Some(sheet) = self.sheets.get(self.sheet) else {
            return frame;
        };
        let table = self.tables.get(self.sheet).cloned().flatten();
        let rows = table.as_ref().map_or(0, |table| table.read(cx).rows());
        let status = format!(
            "{} · {} · {} · {}",
            tr!("Sheet {page} of {count}", page = self.sheet + 1, count),
            plural(rows, "row", "rows"),
            plural(sheet.columns, "column", "columns"),
            size_label(self.size)
        );
        let limits = if sheet.truncated {
            t(
                "Cell values only. Charts, images, and formatting are not shown. Limited to 500 rows and 50 columns.",
            )
        } else {
            t("Cell values only. Charts, images, and formatting are not shown.")
        };
        let empty = if sheet.truncated {
            t("This sheet has values beyond the previewed columns.")
        } else {
            t("This sheet is empty.")
        };
        frame
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .min_h(dp(40.))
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
            .when(table.is_none(), |frame| {
                frame.child(
                    div()
                        .p_6()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(empty),
                )
            })
            .children(table)
    }
}

#[cfg(test)]
mod tests {
    use super::column_label;

    #[test]
    fn columns_go_on_after_z() {
        let labels = [0, 25, 26, 51, 52, 701, 702].map(column_label);
        assert_eq!(labels, ["A", "Z", "AA", "AZ", "BA", "ZZ", "AAA"]);
    }
}
