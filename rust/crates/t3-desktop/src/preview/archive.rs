//! `BinaryViewer` for archives: its folders and files, and a picture or text file inside it.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext, Context, Entity, FocusHandle, InteractiveElement, IntoElement,
    ParentElement, Render, ScrollStrategy, StatefulInteractiveElement, Styled, Task,
    UniformListScrollHandle, Window, div, px, uniform_list,
};
use serde_json::json;
use t3_preview::protocol::{ArchiveEntry, Failure, Kind, Reply, Request};

use super::worker::{Answered, REQUEST_TIME, Worker};
use super::{
    DocumentPreview, Source, border, explained, failure_text, kind_of, loading, notice, plural,
    stopped_text, tool,
};
use crate::attachments::size_label;
use crate::files::Text;
use crate::files::view::source_preview;
use crate::i18n::t;
use crate::prefs::dp;
use crate::theme::Theme;
use crate::ui::{icon, theme};

const TEXT_LIMIT: usize = 1024 * 1024;
const ROW: f32 = 33.;

#[derive(Clone, Debug, PartialEq)]
struct Row {
    /// Where the folder or file sits; `entry` is the name the archive keeps.
    path: String,
    entry: String,
    directory: bool,
    size: u64,
    modified: Option<(i64, bool)>,
}

/// The entries of `folder` (`""`, or a path that ends in a slash), folders first.
fn rows(entries: &[ArchiveEntry], folder: &str) -> Vec<Row> {
    let mut rows: BTreeMap<(bool, String), Row> = BTreeMap::new();
    for entry in entries {
        let member = if entry.directory {
            format!("{}/", entry.path)
        } else {
            entry.path.clone()
        };
        let segments: Vec<&str> = member.split('/').collect();
        let last = segments.len() - 1;
        let segments = segments.iter().enumerate();
        // A folder keeps the empty segment its slash leaves only when nothing else does.
        let name: Vec<&str> = segments
            .filter(|(index, part)| !part.is_empty() && (**part != "." || *index == last))
            .map(|(_, part)| *part)
            .collect();
        let name = name.join("/");
        let Some(rest) = name.strip_prefix(folder).filter(|rest| !rest.is_empty()) else {
            continue;
        };
        let nested = rest.split_once('/');
        let path = match nested {
            Some((first, _)) => format!("{folder}{first}"),
            None => name.clone(),
        };
        let directory = nested.is_some() || entry.directory;
        let modified = entry.modified.map(|at| (at, entry.wall_clock));
        let key = if directory { &path } else { &entry.path };
        let own = nested.is_none() && entry.directory;
        let row = rows
            .entry((!directory, key.clone()))
            .or_insert_with(|| Row {
                path,
                entry: entry.path.clone(),
                directory,
                size: 0,
                modified,
            });
        row.size += entry.size;
        if own {
            row.modified = modified;
        }
    }
    let mut rows: Vec<Row> = rows.into_values().collect();
    rows.sort_by(|a, b| {
        let folders = b.directory.cmp(&a.directory);
        folders.then_with(|| natural(&a.path, &b.path))
    });
    rows
}

/// `localeCompare` with `numeric`: digits compare as numbers, letters without their case.
fn natural(a: &str, b: &str) -> Ordering {
    let (mut left, mut right) = (a.chars().peekable(), b.chars().peekable());
    let number = |chars: &mut std::iter::Peekable<std::str::Chars>| {
        let mut digits = String::new();
        while let Some(digit) = chars.next_if(char::is_ascii_digit) {
            if digit != '0' || !digits.is_empty() {
                digits.push(digit);
            }
        }
        digits
    };
    loop {
        let order = match (left.peek(), right.peek()) {
            (None, None) => return a.cmp(b),
            (None, _) => return Ordering::Less,
            (_, None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let (x, y) = (number(&mut left), number(&mut right));
                x.len().cmp(&y.len()).then(x.cmp(&y))
            }
            (Some(x), Some(y)) => {
                // Punctuation sorts before letters and digits.
                let rank = |c: char| (c.is_alphanumeric(), c.to_lowercase().to_string());
                let order = rank(*x).cmp(&rank(*y));
                left.next();
                right.next();
                order
            }
        };
        if order != Ordering::Equal {
            return order;
        }
    }
}

enum Opened {
    Loading,
    Picture(Entity<DocumentPreview>),
    Text(Arc<Text>, gpui_kit::ListState),
    Failed(String),
}

pub struct ArchiveView {
    entries: Vec<ArchiveEntry>,
    size: u64,
    worker: Rc<Worker>,
    folder: String,
    rows: Rc<Vec<Row>>,
    /// The file shown, by its place in the archive.
    opened: Option<(String, Opened)>,
    /// The row the keyboard is on.
    cursor: Option<usize>,
    scroll: UniformListScrollHandle,
    focus: FocusHandle,
    task: Task<()>,
}

impl ArchiveView {
    pub fn new(
        entries: Vec<ArchiveEntry>,
        size: u64,
        worker: Rc<Worker>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            rows: Rc::new(rows(&entries, "")),
            entries,
            size,
            worker,
            folder: String::new(),
            opened: None,
            cursor: None,
            scroll: UniformListScrollHandle::new(),
            focus: cx.focus_handle(),
            task: Task::ready(()),
        }
    }

    fn show_folder(&mut self, folder: String, cx: &mut Context<Self>) {
        self.rows = Rc::new(rows(&self.entries, &folder));
        self.folder = folder;
        self.cursor = None;
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        cx.notify();
    }

    fn back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.opened.take().is_some() {
            self.task = Task::ready(());
            cx.notify();
        } else if !self.folder.is_empty() {
            let folder = self.folder.trim_end_matches('/');
            let parent = folder.rsplit_once('/').map(|(parent, _)| parent);
            let parent = parent.map_or(String::new(), |parent| format!("{parent}/"));
            self.show_folder(parent, cx);
        }
        window.focus(&self.focus, cx);
    }

    fn activate(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(row) = self.rows.get(index).cloned() else {
            return;
        };
        self.cursor = Some(index);
        if row.directory {
            self.show_folder(format!("{}/", row.path), cx);
            return;
        }
        let request = Request::Entry { path: row.entry };
        let answer = self.worker.ask(request, Arc::default(), REQUEST_TIME);
        self.opened = Some((row.path.clone(), Opened::Loading));
        let path = row.path;
        self.task = cx.spawn(async move |this, cx| {
            let answer = answer.await;
            if let Ok((Reply::Bytes, bytes)) = &answer
                && kind_of(&path, None).is_none()
            {
                // Highlighting a large file takes a while: it runs off the main thread.
                let (name, bytes) = (path.clone(), bytes.clone());
                let text = cx
                    .background_spawn(async move { text(&name, &bytes) })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    let opened = match text {
                        Some(text) => {
                            let lines = gpui_kit::ListState::new(
                                text.lines.len(),
                                gpui_kit::ListAlignment::Top,
                                dp(400.),
                            );
                            Opened::Text(Arc::new(text), lines)
                        }
                        None => Opened::Failed(t(OTHERS).into()),
                    };
                    this.opened = Some((path, opened));
                    cx.notify();
                });
                return;
            }
            let _ = this.update(cx, |this, cx| {
                let opened = opened(&path, answer, cx);
                this.opened = Some((path, opened));
                cx.notify();
            });
        });
        cx.notify();
    }

    fn key(&mut self, event: &gpui_kit::KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        if modifiers.control || modifiers.alt || modifiers.platform || self.opened.is_some() {
            return;
        }
        let last = self.rows.len().saturating_sub(1);
        let next = match event.keystroke.key.as_str() {
            "down" => self.cursor.map_or(0, |at| (at + 1).min(last)),
            "up" => self.cursor.map_or(0, |at| at.saturating_sub(1)),
            "home" => 0,
            "end" => last,
            "enter" | "space" => {
                if let Some(at) = self.cursor {
                    self.activate(at, cx);
                    cx.stop_propagation();
                }
                return;
            }
            "backspace" => {
                self.back(window, cx);
                cx.stop_propagation();
                return;
            }
            _ => return,
        };
        self.cursor = Some(next);
        self.scroll.scroll_to_item(next, ScrollStrategy::Nearest);
        cx.stop_propagation();
        cx.notify();
    }

    fn header(&self, theme: &Theme, cx: &Context<Self>) -> AnyElement {
        let (path, label) = match &self.opened {
            Some((path, _)) => (path.as_str(), t("Back to archive")),
            None if self.folder.is_empty() => (t("Archive contents"), t("Parent folder")),
            None => (self.folder.as_str(), t("Parent folder")),
        };
        let enabled = self.opened.is_some() || !self.folder.is_empty();
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .h(dp(40.))
            .px_3()
            .border_b_1()
            .border_color(border(theme))
            .text_xs()
            .child(
                tool("archive-back", "chevron-left", label, enabled, theme)
                    .on_click(cx.listener(|this, _, window, cx| this.back(window, cx))),
            )
            .child(div().flex_1().min_w_0().truncate().child(path.to_owned()))
            .child(
                div()
                    .flex_none()
                    .text_color(theme.muted_foreground)
                    .child(format!(
                        "{} · {}",
                        plural(self.entries.len(), "entry", "entries"),
                        size_label(self.size)
                    )),
            )
            .into_any_element()
    }

    fn table(&self, theme: &Theme, window: &Window, cx: &Context<Self>) -> AnyElement {
        let cell = |width: f32| {
            div()
                .flex_none()
                .w(px(width))
                .px_3()
                .text_right()
                .whitespace_nowrap()
                .text_color(theme.muted_foreground)
        };
        let head = div()
            .flex()
            .flex_none()
            .items_center()
            .h(dp(32.))
            .px(dp(6.))
            .text_color(theme.muted_foreground)
            .child(div().flex_1().px_3().child(t("Name")))
            .child(cell(80.).child(t("Size")))
            .child(cell(112.).child(t("Modified")));
        let (rows, theme_) = (self.rows.clone(), theme.clone());
        let folder = self.folder.len();
        let cursor = self.cursor.filter(|_| self.focus.is_focused(window));
        let view = cx.entity().downgrade();
        let list = uniform_list("archive-rows", rows.len(), move |range, _, _| {
            let rows = range.map(|index| {
                let (row, theme) = (&rows[index], &theme_);
                let view = view.clone();
                let hover = theme.muted.opacity(0.4);
                let primary = theme.primary;
                let glyph = if row.directory { "folder" } else { "file" };
                div()
                    .id(("archive-row", index))
                    .flex()
                    .w_full()
                    .items_center()
                    .h(dp(ROW))
                    .border_b_1()
                    .border_color(border(theme))
                    .hover(move |style| style.bg(hover))
                    .when(cursor == Some(index), |row| {
                        row.shadow(vec![gpui_kit::BoxShadow {
                            color: theme.ring,
                            offset: gpui_kit::Point::default(),
                            blur_radius: px(0.),
                            spread_radius: dp(2.),
                            inset: true,
                        }])
                    })
                    .cursor_pointer()
                    .on_click(move |_, _, cx| {
                        let _ = view.update(cx, |this, cx| this.activate(index, cx));
                    })
                    .child(
                        div()
                            .id(("archive-name", index))
                            .flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap_2()
                            .px_3()
                            .hover(move |style| style.text_color(primary))
                            .child(icon(glyph, dp(16.), theme.muted_foreground).flex_none())
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .child(row.path[folder..].to_owned()),
                            ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .w(dp(80.))
                            .px_3()
                            .text_right()
                            .text_color(theme.muted_foreground)
                            .child(size_label(row.size)),
                    )
                    .child(
                        div()
                            .flex_none()
                            .w(dp(112.))
                            .px_3()
                            .text_right()
                            .whitespace_nowrap()
                            .text_color(theme.muted_foreground)
                            .child(modified(row.modified)),
                    )
            });
            rows.collect::<Vec<_>>()
        });
        div()
            .id("archive")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key))
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .text_xs()
            .line_height(dp(16.))
            .child(head)
            .child(if self.rows.is_empty() {
                div()
                    .p_6()
                    .text_color(theme.muted_foreground)
                    .child(t("This folder is empty."))
                    .into_any_element()
            } else {
                list.flex_1()
                    .min_h_0()
                    .px(dp(6.))
                    .track_scroll(&self.scroll)
                    .into_any_element()
            })
            .into_any_element()
    }
}

const OTHERS: &str = "Only UTF-8 text and images can be opened inside an archive.";

/// `formatArchiveModifiedDate`: "12/3/2026", or "-" without a date.
fn modified(at: Option<(i64, bool)>) -> String {
    let Some((at, wall_clock)) = at else {
        return "-".into();
    };
    // A ZIP keeps the clock of the machine that wrote it; other formats keep a moment.
    crate::time::day_of(at, !wall_clock)
}

fn text(name: &str, bytes: &[u8]) -> Option<Text> {
    let mut end = bytes.len().min(TEXT_LIMIT);
    while end < bytes.len() && end > 0 && bytes[end] & 0xc0 == 0x80 {
        end -= 1;
    }
    let text = std::str::from_utf8(&bytes[..end]).ok()?;
    let truncated = end < bytes.len();
    let contents = json!({ "contents": text, "truncated": truncated });
    (!text.contains('\0')).then(|| Text::new(name, &contents))
}

fn opened(path: &str, answer: Answered, cx: &mut Context<ArchiveView>) -> Opened {
    let bytes = match answer {
        Ok((Reply::Bytes, bytes)) => bytes,
        Ok((Reply::Error { failure }, _)) => return Opened::Failed(explained(&failure)),
        Ok(_) => return Opened::Failed(explained(&Failure::PreviewFailed)),
        Err(stopped) => return Opened::Failed(stopped_text(stopped, Kind::Archive)),
    };
    if kind_of(path, None) != Some(Kind::Image) {
        return Opened::Failed(t(OTHERS).into());
    }
    let bytes: Arc<[u8]> = bytes.into();
    let source = Source {
        unavailable: None,
        save: None,
        name: path.to_owned(),
        kind: Kind::Image,
        local: true,
        key: String::new(),
        read: Rc::new(move |_, _| {
            let bytes = bytes.clone();
            Box::pin(async move { Ok(bytes) })
        }),
    };
    Opened::Picture(cx.new(|cx| DocumentPreview::new(source, cx)))
}

impl Render for ArchiveView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let mut cut = false;
        let body = match &self.opened {
            None => self.table(&theme, window, cx),
            Some((_, Opened::Loading)) => loading(&theme).into_any_element(),
            Some((_, Opened::Picture(view))) => view.clone().into_any_element(),
            Some((_, Opened::Failed(message))) => {
                failure_text(message.clone(), &theme).into_any_element()
            }
            Some((_, Opened::Text(text, lines))) => {
                cut = text.truncated;
                let (text, lines) = (text.clone(), lines.clone());
                source_preview(text, lines, None, [0; 2], |_, _| {}, |_, _| {}, &theme)
            }
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .child(self.header(&theme, cx))
            .when(cut, |view| {
                view.child(notice(t("Preview limited to the first 1 MB."), &theme))
            })
            .child(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_come_from_the_paths_and_sort_like_a_file_manager() {
        let file = |path: &str, size| ArchiveEntry {
            path: path.into(),
            size,
            modified: None,
            wall_clock: false,
            directory: false,
        };
        let entries = [
            file("./src/b10.rs", 1),
            file("src/b9.rs", 2),
            file("Readme.md", 3),
            file("a.txt", 4),
            file("src/deep/x", 5),
        ];
        let names = |folder: &str| -> Vec<(String, u64)> {
            let rows = rows(&entries, folder).into_iter();
            rows.map(|row| (row.path, row.size)).collect()
        };
        assert_eq!(
            names(""),
            [
                ("src".into(), 8),
                ("a.txt".into(), 4),
                ("Readme.md".into(), 3)
            ]
        );
        assert_eq!(
            names("src/"),
            [
                ("src/deep".into(), 5),
                ("src/b9.rs".into(), 2),
                ("src/b10.rs".into(), 1)
            ]
        );
    }
}
