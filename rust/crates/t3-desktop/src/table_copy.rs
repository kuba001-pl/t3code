//! The copy menu under chat markdown tables (`chat/MarkdownTable.tsx`): a ghost `icon-xs` copy
//! button at the right edge that opens Copy as Markdown / CSV / HTML / for chat apps, and shows a
//! check for 1.2 s after a copy. Serializers follow `markdown-clipboard.ts`.

use std::hash::{Hash, Hasher};
use std::time::Duration;

use gpui_kit::component::text::TableData;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, ClipboardItem, ElementId, FocusHandle, InteractiveElement, IntoElement,
    KeyDownEvent, ParentElement, StatefulInteractiveElement, Styled, Window, deferred, div, px,
};

use crate::ui::{icon, popup, theme};

/// `useCopyToClipboard({ timeout: 1200 })`.
const COPIED_FOR: Duration = Duration::from_millis(1200);

#[derive(Clone, Copy)]
enum Format {
    Markdown,
    Csv,
    Html,
    Chat,
}

const ITEMS: [(Format, &str); 4] = [
    (Format::Markdown, "Copy as Markdown"),
    (Format::Csv, "Copy as CSV"),
    (Format::Html, "Copy as HTML"),
    (Format::Chat, "Copy for chat apps"),
];

/// The `table_actions` hook for chat markdown.
pub fn actions(data: &TableData, window: &mut Window, cx: &mut App) -> AnyElement {
    let theme = theme(cx).clone();
    let key = {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        data.span.as_ref().map(|span| span.start).hash(&mut hasher);
        data.headers.hash(&mut hasher);
        hasher.finish()
    };
    let id = move |part: &str| ElementId::Name(format!("table-{key:x}-{part}").into());
    let open = window.use_keyed_state(id("open"), cx, |_, _| false);
    let copied = window.use_keyed_state(id("copied"), cx, |_, _| false);
    let focus = window.use_keyed_state(id("focus"), cx, |_, cx| cx.focus_handle());
    let is_open = *open.read(cx);
    let is_copied = *copied.read(cx);
    let focus: FocusHandle = focus.read(cx).clone();

    let hover = theme.accent;
    let trigger = div()
        .id(id("trigger"))
        .flex()
        .items_center()
        .justify_center()
        .size(px(24.))
        .rounded(px(6.))
        .cursor_pointer()
        .when(is_open, |button| button.bg(hover))
        .hover(move |style| style.bg(hover))
        .child(icon(
            if is_copied { "check" } else { "copy" },
            px(12.),
            if is_open {
                theme.foreground
            } else {
                theme.muted_foreground
            },
        ))
        .when(!is_open, |button| {
            button.tooltip(crate::ui::tip(if is_copied {
                "Copied"
            } else {
                "Copy table"
            }))
        })
        .on_click({
            let open = open.clone();
            let focus = focus.clone();
            move |_, window, cx| {
                let next = !*open.read(cx);
                open.update(cx, |open, cx| {
                    *open = next;
                    cx.notify();
                });
                if next {
                    window.focus(&focus, cx);
                }
            }
        });

    let close = {
        let open = open.clone();
        move |cx: &mut App| {
            open.update(cx, |open, cx| {
                *open = false;
                cx.notify();
            });
        }
    };
    let menu = is_open.then(|| {
        let item_hover = theme.accent;
        let close_key = close.clone();
        let rows = ITEMS.iter().enumerate().map(|(index, (format, label))| {
            let format = *format;
            let data = data.clone();
            let copied = copied.clone();
            let close = close.clone();
            div()
                .id(("table-copy-item", index))
                .flex()
                .items_center()
                .min_h(px(28.))
                .px_2()
                .py_1()
                .rounded(px(4.))
                .cursor_pointer()
                .text_sm()
                .text_color(theme.foreground)
                .hover(move |style| style.bg(item_hover))
                .child(*label)
                .on_click(move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(serialize(&data, format)));
                    close(cx);
                    copied.update(cx, |copied, cx| {
                        *copied = true;
                        cx.notify();
                    });
                    let copied = copied.downgrade();
                    cx.spawn(async move |cx| {
                        cx.background_executor().timer(COPIED_FOR).await;
                        let _ = copied.update(cx, |copied, cx| {
                            *copied = false;
                            cx.notify();
                        });
                    })
                    .detach();
                })
        });
        let close_out = close.clone();
        deferred(
            div().absolute().top(px(28.)).right_0().child(
                popup(&theme)
                    .id(id("menu"))
                    .track_focus(&focus)
                    .min_w(px(160.))
                    .p_1()
                    .on_key_down(move |event: &KeyDownEvent, _, cx| {
                        if event.keystroke.key == "escape" {
                            close_key(cx);
                        }
                    })
                    .on_mouse_down_out(move |_, _, cx| close_out(cx))
                    .children(rows),
            ),
        )
        .with_priority(1)
    });

    // `mt-0.5 -mx-1 justify-end`; the hook's row already sits 4px under the table.
    div()
        .flex()
        .justify_end()
        .mt(px(-2.))
        .mr(px(-4.))
        .child(div().relative().child(trigger).children(menu))
        .into_any_element()
}

fn serialize(data: &TableData, format: Format) -> String {
    match format {
        Format::Markdown => data.markdown.trim().to_owned(),
        Format::Csv => to_csv(data),
        Format::Html => to_html(data),
        Format::Chat => to_chat(data),
    }
}

fn grid(data: &TableData) -> (Vec<Vec<&str>>, usize) {
    let rows: Vec<Vec<&str>> = std::iter::once(&data.headers)
        .chain(&data.rows)
        .map(|row| row.iter().map(String::as_str).collect())
        .collect();
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
    (rows, columns)
}

/// Column alignments from the Markdown separator row (`left`, `center`, `right` or empty).
fn aligns(data: &TableData, columns: usize) -> Vec<&'static str> {
    let separator = data.markdown.lines().nth(1).unwrap_or_default();
    let mut aligns: Vec<&'static str> = separator
        .trim()
        .trim_matches('|')
        .split('|')
        .map(|cell| {
            let cell = cell.trim();
            match (cell.starts_with(':'), cell.ends_with(':') && cell.len() > 1) {
                (true, true) => "center",
                (false, true) => "right",
                (true, false) => "left",
                _ => "",
            }
        })
        .collect();
    aligns.resize(columns, "");
    aligns
}

fn csv_cell(value: &str) -> String {
    let normalized = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.contains(['"', ',', '\n']) {
        format!("\"{}\"", normalized.replace('"', "\"\""))
    } else {
        normalized
    }
}

fn to_csv(data: &TableData) -> String {
    let (rows, columns) = grid(data);
    rows.iter()
        .map(|row| {
            (0..columns)
                .map(|column| csv_cell(row.get(column).copied().unwrap_or_default()))
                .collect::<Vec<_>>()
                .join(",")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

const HTML_CELL_STYLE: &str = "border:1px solid #d0d7de;padding:6px 12px;vertical-align:top";

fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn to_html(data: &TableData) -> String {
    let (rows, columns) = grid(data);
    let aligns = aligns(data, columns);
    let row_html = |row: &[&str], tag: &str| {
        let cells: String = row
            .iter()
            .enumerate()
            .map(|(column, text)| {
                let mut style = HTML_CELL_STYLE.to_owned();
                if tag == "th" {
                    style.push_str(";background-color:#f6f8fa;color:#1f2328;font-weight:600");
                }
                if let Some(align) = aligns.get(column).filter(|a| !a.is_empty()) {
                    style.push_str(&format!(";text-align:{align}"));
                }
                format!("<{tag} style=\"{style}\">{}</{tag}>", escape_html(text))
            })
            .collect();
        format!("    <tr>{cells}</tr>")
    };
    let mut lines = vec![r#"<table dir="ltr" style="border-collapse:collapse">"#.to_owned()];
    if let Some((header, body)) = rows.split_first() {
        lines.extend([
            "  <thead>".to_owned(),
            row_html(header, "th"),
            "  </thead>".into(),
        ]);
        if !body.is_empty() {
            lines.push("  <tbody>".into());
            lines.extend(body.iter().map(|row| row_html(row, "td")));
            lines.push("  </tbody>".into());
        }
    }
    lines.push("</table>".into());
    lines.join("\n")
}

/// CJK and emoji take two columns in chat fonts (`monospaceWidth`).
fn mono_width(text: &str) -> usize {
    text.chars()
        .map(|c| {
            let c = c as u32;
            let wide = matches!(c,
                0x1100..=0x115f | 0x2e80..=0x3029 | 0x302e..=0x3098 | 0x309b..=0xa4cf
                | 0xac00..=0xd7a3 | 0xf900..=0xfaff | 0xfe30..=0xfe4f | 0xff00..=0xff60
                | 0xffe0..=0xffe6 | 0x1f300..=0x1faff | 0x20000..=0x3fffd);
            if wide { 2 } else { 1 }
        })
        .sum()
}

fn to_chat(data: &TableData) -> String {
    let (rows, columns) = grid(data);
    if rows.is_empty() {
        return String::new();
    }
    let aligns = aligns(data, columns);
    fn cell<'a>(row: &[&'a str], column: usize) -> &'a str {
        row.get(column).copied().unwrap_or_default()
    }
    let widths: Vec<usize> = (0..columns)
        .map(|column| {
            rows.iter()
                .map(|row| mono_width(cell(row, column)))
                .max()
                .unwrap_or(0)
                .max(1)
        })
        .collect();
    let line = |row: &[&str]| {
        (0..columns)
            .map(|column| {
                let text = cell(row, column);
                let gap = widths[column] - mono_width(text);
                match aligns[column] {
                    "right" => format!("{}{text}", " ".repeat(gap)),
                    "center" => {
                        let left = gap / 2;
                        format!("{}{text}{}", " ".repeat(left), " ".repeat(gap - left))
                    }
                    _ => format!("{text}{}", " ".repeat(gap)),
                }
            })
            .collect::<Vec<_>>()
            .join("  ")
            .trim_end()
            .to_owned()
    };
    let mut lines = vec![line(&rows[0])];
    lines.push(
        widths
            .iter()
            .map(|width| "-".repeat(*width))
            .collect::<Vec<_>>()
            .join("  "),
    );
    lines.extend(rows[1..].iter().map(|row| line(row)));
    let aligned = lines.join("\n");
    let longest = aligned
        .split(|c| c != '`')
        .map(str::len)
        .filter(|run| *run >= 3)
        .max()
        .unwrap_or(0);
    let fence = "`".repeat((longest + 1).max(3));
    format!("{fence}\n{aligned}\n{fence}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table() -> TableData {
        TableData {
            headers: vec!["module".into(), "tests".into()],
            rows: vec![
                vec!["a, b".into(), "50".into()],
                vec!["c".into(), "5".into()],
            ],
            markdown: "| module | tests |\n| --- | --: |\n| a, b | 50 |\n| c | 5 |".into(),
            span: None,
        }
    }

    #[test]
    fn serializers_follow_markdown_clipboard() {
        let data = table();
        assert_eq!(to_csv(&data), "module,tests\n\"a, b\",50\nc,5");
        assert_eq!(
            to_chat(&data),
            "```\nmodule  tests\n------  -----\na, b       50\nc           5\n```"
        );
        let html = to_html(&data);
        assert!(html.starts_with(r#"<table dir="ltr" style="border-collapse:collapse">"#));
        assert!(html.contains("text-align:right\">50</td>"));
        assert!(html.contains("font-weight:600\">module</th>"));
    }
}
