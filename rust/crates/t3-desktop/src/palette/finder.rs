//! "Go to file" (`ProjectFilePicker.tsx`) and "Search project contents"
//! (`ProjectContentSearchDialog.tsx`): the palette's two searches of the open project's files,
//! answered by its machine as one types.

use std::ops::Range;
use std::rc::Rc;
use std::time::Duration;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext as _, Context, FontWeight, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, Task, div, point, px,
};
use serde_json::{Value, json};
use t3_client::t3_protocol::errors::RpcError;
use t3_client::t3_protocol::shell::ServerKey;

use super::{Act, Detail, Group, Item, ItemIcon, Palette, PaletteEvent, View, plain_item, search};
use crate::diff::view::{LineNames, highlighted, line_names};
use crate::i18n::t;
use crate::prefs::mono_font;
use crate::prefs::{dp, units};
use crate::theme::Theme;
use crate::ui::{Tipped as _, icon};

const DEBOUNCE: Duration = Duration::from_millis(120);
/// `PROJECT_CONTENT_SEARCH_SCAN_RETRY_MS`: nothing tells when the server's first scan ends.
const SCAN_RETRY: Duration = Duration::from_secs(30);
const FILE_LIMIT: usize = 200;
const LINE_LIMIT: usize = 500;
/// `PROJECT_SEARCH_CONTENTS_QUERY_MAX_LENGTH`.
const QUERY_MAX: usize = 256;

/// The list's padding, a file heading, a line, and the room under a file's lines.
const PAD: f32 = 8.;
const HEADING: f32 = 32.;
const LINE: f32 = 28.;
/// A row of the file list, and what is above the first one: the padding and the project's name.
const FILE_ROW: f32 = 32.;
const PICTURE_ROW: f32 = 44.;
const FILES_TOP: f32 = PAD + 28.;

/// `useActiveProjectTarget`.
#[derive(Clone)]
pub(super) struct Target {
    server: ServerKey,
    cwd: String,
    project: String,
    /// Images only, to be the project's icon; true with a file dialog for one from elsewhere.
    icon: Option<bool>,
}

#[derive(Clone, Copy, Default, PartialEq)]
struct Options {
    case: bool,
    word: bool,
    regex: bool,
}

struct Line {
    number: u64,
    text: String,
    names: LineNames,
    marks: Vec<Range<usize>>,
}

/// The lines found in one file: their places in `Found::lines`.
struct InFile {
    path: String,
    lines: Range<usize>,
}

#[derive(Default)]
struct Found {
    files: Vec<InFile>,
    lines: Vec<Line>,
    truncated: bool,
    invalid_regex: bool,
}

#[derive(Default)]
pub(super) struct Finder {
    target: Option<Target>,
    files: Vec<Item>,
    options: Options,
    found: Rc<Found>,
    selected: usize,
    pending: bool,
    error: Option<String>,
    task: Option<Task<()>>,
}

impl Found {
    fn read(answer: &Value) -> Self {
        let mut files: Vec<(String, Vec<&Value>)> = Vec::new();
        for found in answer["matches"].as_array().into_iter().flatten() {
            let path = found["path"].as_str().unwrap_or_default();
            match files.iter_mut().rev().find(|(known, _)| known == path) {
                Some((_, lines)) => lines.push(found),
                None => files.push((path.to_owned(), vec![found])),
            }
        }
        let mut lines = Vec::new();
        let files = files
            .into_iter()
            .map(|(path, found)| {
                let start = lines.len();
                let syntax = crate::highlight::syntax_for_path(&path);
                lines.extend(found.into_iter().map(|found| {
                    let (text, marks) = shown_line(found);
                    let text = [text];
                    let names = syntax.and_then(|syntax| line_names(syntax, &text).pop());
                    let [text] = text;
                    Line {
                        number: found["lineNumber"].as_u64().unwrap_or(1),
                        names: names.unwrap_or_default(),
                        text,
                        marks,
                    }
                }));
                InFile {
                    path,
                    lines: start..lines.len(),
                }
            })
            .collect();
        Self {
            files,
            lines,
            truncated: answer["truncated"] == true,
            invalid_regex: answer["regexFallbackError"].is_string(),
        }
    }

    /// Where each file starts in the list, with the height it takes.
    fn places(&self) -> impl Iterator<Item = (&InFile, f32, f32)> {
        self.files.iter().scan(PAD, |y, file| {
            let height = HEADING + LINE * file.lines.len() as f32 + PAD;
            let top = *y;
            *y += height;
            Some((file, top, height))
        })
    }
}

/// A found line with its tabs drawn as spaces, and the bytes that matched (the server counts
/// UTF-16 units).
fn shown_line(found: &Value) -> (String, Vec<Range<usize>>) {
    let line = found["lineContent"].as_str().unwrap_or_default();
    let mut text = String::with_capacity(line.len());
    let mut column = 0;
    let mut at = Vec::with_capacity(line.len() + 1);
    for c in line.chars() {
        at.extend(std::iter::repeat_n(text.len(), c.len_utf16()));
        if c == '\t' {
            let width = 4 - column % 4;
            text.extend(std::iter::repeat_n(' ', width));
            column += width;
        } else {
            text.push(c);
            column += 1;
        }
    }
    at.push(text.len());
    let place = |unit: &Value| {
        let unit = unit.as_u64().unwrap_or_default() as usize;
        at[unit.min(at.len() - 1)]
    };
    let marks = found["matchRanges"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|range| place(&range["start"])..place(&range["end"]))
        .filter(|range| !range.is_empty())
        .collect();
    (text, marks)
}

impl Palette {
    pub(super) fn finding(&self) -> bool {
        matches!(self.view, View::Files | View::Contents)
    }

    /// `filePicker.toggle` and `projectSearch.toggle`: opens a search over the palette, or
    /// closes the one that is open.
    pub fn toggle_finder(
        &mut self,
        contents: bool,
        window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        let view = if contents {
            View::Contents
        } else {
            View::Files
        };
        if self.view == view {
            cx.emit(PaletteEvent::Close {
                focus_composer: false,
            });
            return;
        }
        self.stack = vec![(View::Root, String::new())];
        self.show(view, String::new(), window, cx);
    }

    /// `ProjectFaviconPickerDialog`: the project's images, to pick its icon from.
    pub fn open_icon_files(
        &mut self,
        (server, cwd, project): (ServerKey, String, String),
        elsewhere: bool,
        window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        self.icon_target = Some(Target {
            server,
            cwd,
            project,
            icon: Some(elsewhere),
        });
        self.stack.clear();
        self.show(View::Files, String::new(), window, cx);
    }

    /// Whether a project's icon is being picked, and whether from elsewhere too.
    pub(super) fn picking_icon(&self) -> Option<bool> {
        self.finder.target.as_ref().and_then(|target| target.icon)
    }

    /// Asks for the pictures of the rows on screen.
    pub(super) fn load_pictures(&self, items: &[Item], cx: &mut Context<Self>) {
        let Some(target) = self
            .finder
            .target
            .as_ref()
            .filter(|target| target.icon.is_some())
        else {
            return;
        };
        let paths = items.iter().filter_map(|item| match &item.icon {
            ItemIcon::Picture(key, path) if !crate::project_icon::favicon_known(key) => {
                Some((key.clone(), path.clone()))
            }
            _ => None,
        });
        let paths: Vec<(String, String)> = paths.collect();
        if !paths.is_empty() {
            let (server, cwd) = (target.server, target.cwd.clone());
            self.session.update(cx, |session, cx| {
                session.load_pictures(server, &cwd, paths, cx);
            });
        }
    }

    /// Goes from a file search to the commands; false when none is open.
    pub fn leave_finder(&mut self, window: &mut gpui_kit::Window, cx: &mut Context<Self>) -> bool {
        let open = self.finding();
        if open {
            self.stack.clear();
            self.back(window, cx);
        }
        open
    }

    /// Starts the search `view` is for, or drops the one that was open.
    pub(super) fn open_finder(&mut self, cx: &mut Context<Self>) {
        self.finder = Finder::default();
        if !self.finding() {
            return;
        }
        let session = self.session.read(cx);
        self.finder.target = self.icon_target.clone().or_else(|| {
            session.workspace().map(|(cwd, project)| Target {
                server: session.current,
                cwd,
                project,
                icon: None,
            })
        });
        self.highlight_cleared = false;
        self.find(Duration::ZERO, cx);
    }

    pub(super) fn finder_placeholder(&self) -> String {
        match (&self.finder.target, self.view) {
            (_, View::Files) if self.picking_icon().is_some() => t("Search image files…").into(),
            (_, View::Files) => t("Search files…").into(),
            (Some(target), _) => tr!("Search in {project}", project = target.project),
            (None, _) => t("Search project contents…").into(),
        }
    }

    pub(super) fn has_target(&self) -> bool {
        self.finder.target.is_some()
    }

    pub(super) fn finder_typed(&mut self, cx: &mut Context<Self>) {
        self.highlight_cleared = false;
        self.find(DEBOUNCE, cx);
    }

    /// Asks for what is typed after `delay`; what was found last stays until the answer.
    fn find(&mut self, delay: Duration, cx: &mut Context<Self>) {
        let Some(target) = self.finder.target.clone() else {
            return;
        };
        let typed = self.query(cx);
        let contents = self.view == View::Contents;
        let blank = typed.trim().is_empty();
        self.finder.task = None;
        self.finder.error = None;
        self.finder.pending = false;
        cx.notify();
        if contents && (blank || typed.encode_utf16().count() > QUERY_MAX) {
            self.finder.found = Rc::default();
            self.finder.selected = 0;
            self.finder.error = (!blank).then(|| {
                tr!(
                    "Search is limited to {count} characters.",
                    count = QUERY_MAX
                )
            });
            return;
        }
        let (method, payload, query) = if contents {
            let Options { case, word, regex } = self.finder.options;
            let payload = json!({
                "cwd": target.cwd,
                "query": typed,
                "limit": LINE_LIMIT,
                "caseSensitive": case,
                "wholeWord": word,
                "useRegex": regex,
            });
            ("projects.searchContents", payload, typed)
        } else {
            let query: String = typed.trim().chars().take(QUERY_MAX).collect();
            let mut payload = json!({
                "cwd": target.cwd,
                "query": query,
                "limit": FILE_LIMIT,
                "kind": "file",
            });
            if target.icon.is_some() {
                payload["imageOnly"] = true.into();
            }
            ("projects.searchEntries", payload, query)
        };
        self.finder.pending = true;
        self.finder.task = Some(cx.spawn(async move |this, cx| {
            if !delay.is_zero() {
                cx.background_executor().timer(delay).await;
            }
            loop {
                let Ok(answer) = this.update(cx, |this, cx| {
                    let session = this.session.read(cx);
                    session.call_on(target.server, method, payload.clone())
                }) else {
                    return;
                };
                let answer = match answer.await {
                    Ok(answer) if contents => {
                        let read = cx.background_spawn(async move { Found::read(&answer) });
                        Ok((read.await, Vec::new()))
                    }
                    Ok(answer) => {
                        let mut files = file_items(&answer, &query);
                        if target.icon.is_some() {
                            files.iter_mut().for_each(|item| picture_item(item, &target));
                        }
                        Ok((Found::default(), files))
                    }
                    Err(failure) => Err(failure),
                };
                let scanning = matches!(
                    &answer,
                    Err(failure) if matches!(
                        failure.error.as_deref(),
                        Some(RpcError::Other(error)) if error["failure"] == "search_index_scan_timed_out"
                    )
                );
                let shown = this.update(cx, |this, cx| {
                    let finder = &mut this.finder;
                    finder.pending = false;
                    finder.selected = 0;
                    let (found, files) = match answer {
                        Ok(answer) => answer,
                        Err(failure) => {
                            finder.error = Some(failure.message);
                            Default::default()
                        }
                    };
                    finder.found = Rc::new(found);
                    finder.files = files;
                    this.scroll.set_offset(point(px(0.), px(0.)));
                    cx.notify();
                });
                if shown.is_err() || !(contents && scanning) {
                    return;
                }
                cx.background_executor().timer(SCAN_RETRY).await;
                let _ = this.update(cx, |this, cx| {
                    this.finder.pending = true;
                    this.finder.error = None;
                    cx.notify();
                });
            }
        }));
    }

    pub(super) fn file_group(&self) -> Option<Group> {
        let items = self.finder.files.clone();
        (!items.is_empty()).then_some(Group {
            label: t("Files"),
            items,
        })
    }

    /// What a group is headed with: the files found, by their project.
    pub(super) fn group_name(&self, group: &Group) -> SharedString {
        match (&self.finder.target, self.view) {
            (Some(target), View::Files) => target.project.clone().into(),
            _ => group.label.into(),
        }
    }

    /// Rows answer the earlier query while one is on its way, so none opens.
    pub(super) fn finder_waits(&self) -> bool {
        self.finder.pending
    }

    pub(super) fn files_message(&self, cx: &gpui_kit::App) -> SharedString {
        let searching = !self.query(cx).trim().is_empty();
        if !self.has_target() {
            return t("Open a project to search its files.").into();
        }
        let icon = self.picking_icon().is_some();
        match (&self.finder.error, self.finder.pending, searching) {
            (Some(error), ..) => error.clone().into(),
            (None, true, true) if icon => t("Searching project files…").into(),
            (None, true, false) if icon => t("Indexing project files…").into(),
            (None, false, true) if icon => t("No matching image files.").into(),
            (None, false, false) if icon => t("No image files found.").into(),
            (None, true, true) => t("Searching workspace files…").into(),
            (None, true, false) => t("Indexing workspace files…").into(),
            (None, false, true) => t("No matching files.").into(),
            (None, false, false) => t("No files found.").into(),
        }
    }

    /// The part of the list on screen, from its top, and a little around it.
    fn on_screen(&self) -> Range<f32> {
        let top = -units(self.scroll.offset().y);
        let height = units(self.scroll.bounds().size.height);
        let height = if height > 0. {
            height
        } else {
            super::DIALOG_MAX_HEIGHT
        };
        top - LINE..top + height + LINE
    }

    /// The file rows on screen, of `count`: the others only keep their room.
    pub(super) fn files_on_screen(&self, count: usize) -> Range<usize> {
        let shown = self.on_screen();
        let row = |y: f32| ((y - FILES_TOP) / self.file_row()).max(0.) as usize;
        let start = row(shown.start).min(count);
        start..(row(shown.end) + 1).clamp(start, count)
    }

    fn file_row(&self) -> f32 {
        if self.picking_icon().is_some() {
            PICTURE_ROW
        } else {
            FILE_ROW
        }
    }

    pub(super) fn file_spacer(&self, rows: usize) -> AnyElement {
        div()
            .flex_none()
            .h(dp(self.file_row() * rows as f32))
            .into_any_element()
    }

    /// Scrolls the least that shows `top..bottom` of the list with `above` and `below` around.
    fn reveal(&self, top: f32, bottom: f32, above: f32, below: f32) {
        let height = self.scroll.bounds().size.height;
        let at = -self.scroll.offset().y;
        let next = if dp(top - above) < at {
            dp(top - above).max(px(0.))
        } else {
            at.max(dp(bottom + below) - height)
        };
        self.scroll.set_offset(point(px(0.), -next));
    }

    pub(super) fn reveal_file(&self, index: usize) {
        let top = if index == 0 {
            0.
        } else {
            FILES_TOP + self.file_row() * index as f32
        };
        let bottom = FILES_TOP + self.file_row() * (index + 1) as f32;
        self.reveal(top, bottom, PAD, PAD);
    }

    /// The keys of the contents search; false for one its field keeps.
    pub(super) fn contents_key(&mut self, key: &str, cx: &mut Context<Self>) -> bool {
        let count = self.finder.found.lines.len();
        match key {
            "up" | "down" if count > 0 => {
                let step = if key == "down" { 1 } else { count - 1 };
                let selected = (self.finder.selected + step) % count;
                self.finder.selected = selected;
                let found = self.finder.found.clone();
                let place = found
                    .places()
                    .find(|(file, ..)| file.lines.contains(&selected));
                if let Some((file, top, _)) = place {
                    let top = top + HEADING + LINE * (selected - file.lines.start) as f32;
                    // `scroll-mt-2` and the area's 24px, which is the heading's height above.
                    self.reveal(top, top + LINE, HEADING, 24.);
                }
                cx.notify();
            }
            "enter" => self.open_line(self.finder.selected, cx),
            _ => return false,
        }
        true
    }

    fn can_open_lines(&self) -> bool {
        !self.finder.pending && self.finder.error.is_none()
    }

    fn open_line(&self, index: usize, cx: &mut Context<Self>) {
        let found = &self.finder.found;
        let file = found.files.iter().find(|file| file.lines.contains(&index));
        if let Some(file) = file.filter(|_| self.can_open_lines()) {
            cx.emit(PaletteEvent::OpenFile {
                path: file.path.clone(),
                line: Some(found.lines[index].number as usize),
            });
        }
    }

    /// Match case, whole word and regular expression, at the end of the search field.
    pub(super) fn search_options(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let options = self.finder.options;
        let button = |id: &'static str,
                      glyph: &'static str,
                      label: &'static str,
                      on: bool,
                      flip: fn(&mut Options)| {
            let foreground = theme.foreground;
            let (hover, pressed) = if theme.is_dark() {
                (theme.input.opacity(0.32), theme.input.opacity(0.72))
            } else {
                (theme.background.opacity(0.55), theme.background)
            };
            div()
                .id(id)
                .flex()
                .items_center()
                .h(dp(24.))
                .px(dp(10.))
                .rounded(dp(6.))
                .border_1()
                .border_color(gpui_kit::transparent_black())
                .font_family(mono_font())
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .map(|button| {
                    if on {
                        let shadow = gpui_kit::black().opacity(0.1);
                        button
                            .bg(pressed)
                            .shadow(vec![crate::ui::css_shadow(shadow, 1., 2., 0.)])
                            .text_color(foreground)
                    } else {
                        button
                            .text_color(theme.muted_foreground)
                            .hover(move |style| style.bg(hover).text_color(foreground))
                    }
                })
                .when(self.has_target(), |button| {
                    button
                        .cursor_pointer()
                        .on_mouse_down(gpui_kit::MouseButton::Left, |_, window, _| {
                            window.prevent_default();
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            flip(&mut this.finder.options);
                            // What was found answers the other options.
                            this.finder.found = Rc::default();
                            this.find(Duration::ZERO, cx);
                        }))
                })
                .when(!self.has_target(), |button| button.opacity(0.64))
                .child(
                    div()
                        .when(glyph == "ab", |text| text.underline().text_decoration_2())
                        .child(glyph),
                )
                .tip(label)
        };
        let row = [
            button(
                "find-case",
                "Aa",
                t("Match case"),
                options.case,
                |options| {
                    options.case = !options.case;
                },
            ),
            button(
                "find-word",
                "ab",
                t("Match whole word"),
                options.word,
                |options| options.word = !options.word,
            ),
            button(
                "find-regex",
                ".*",
                t("Use regular expression"),
                options.regex,
                |options| options.regex = !options.regex,
            ),
        ];
        div()
            .absolute()
            .right(dp(2.))
            .top(dp(3.))
            .flex()
            .items_center()
            .gap(dp(2.))
            .p(dp(2.))
            .rounded(crate::theme::radius())
            .border_1()
            .border_color(theme.border)
            .bg(theme.muted.opacity(0.3))
            .children(row)
            .into_any_element()
    }

    /// Under the search field: how many lines were found, then the lines by file.
    pub(super) fn contents(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let finder = &self.finder;
        let found = &finder.found;
        let searching = !self.query(cx).trim().is_empty();
        let muted = theme.muted_foreground;
        let status = (searching && self.has_target()).then(|| {
            let (text, color) = if finder.pending {
                ("Searching\u{2026}".to_owned(), muted)
            } else if let Some(error) = &finder.error {
                (error.clone(), theme.destructive)
            } else if finder.options.regex && found.invalid_regex {
                (t("Invalid regular expression").into(), theme.destructive)
            } else {
                let (lines, files) = (found.lines.len(), found.files.len());
                let text = if found.truncated {
                    tr!(
                        "{results}+ results in {files} files",
                        results = lines,
                        files,
                        fileCount = files
                    )
                } else {
                    tr!(
                        "{results} results in {files} files",
                        results = lines,
                        resultCount = lines,
                        files,
                        fileCount = files
                    )
                };
                (text, muted)
            };
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap_2()
                .h(dp(36.))
                .px_3()
                .border_b_1()
                .border_color(theme.border)
                .text_xs()
                .line_height(dp(16.))
                .text_color(color)
                .when(finder.pending, |row| {
                    row.child(icon("loader-circle", dp(14.), muted))
                })
                .child(text)
        });
        let body = if found.lines.is_empty() {
            let text = if !self.has_target() {
                t("Open a project to search its files.")
            } else if searching && !finder.pending && finder.error.is_none() {
                t("No results found.")
            } else {
                t("Type to search across your project.")
            };
            div()
                .flex()
                .flex_1()
                .items_center()
                .justify_center()
                .px_6()
                .text_sm()
                .line_height(dp(20.))
                .text_color(muted)
                .child(text)
                .into_any_element()
        } else {
            self.lines(theme, cx)
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .children(status)
            .child(body)
            .into_any_element()
    }

    /// The lines on screen, each file's name staying at the top while its lines pass.
    fn lines(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let found = self.finder.found.clone();
        let shown = self.on_screen();
        let scrolled = -units(self.scroll.offset().y);
        let colors = crate::highlight::palette();
        let mut rows = Vec::new();
        let mut headings = Vec::new();
        let mut end = PAD;
        for (file, top, height) in found.places() {
            end = top + height;
            if end < shown.start || top > shown.end {
                continue;
            }
            for index in file.lines.clone() {
                let y = top + HEADING + LINE * (index - file.lines.start) as f32;
                if y + LINE > shown.start && y < shown.end {
                    rows.push(self.line(&found.lines[index], index, y, &colors, theme, cx));
                }
            }
            let y = scrolled.clamp(top, end - HEADING);
            headings.push(heading(file, y, theme));
        }
        div()
            .group("command-palette-list-area")
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(
                div()
                    .id("command-palette-lines")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .child(
                        div()
                            .relative()
                            .w_full()
                            .h(dp(end + PAD))
                            .children(rows)
                            .children(headings),
                    ),
            )
            .child(crate::ui::scroll_fades(&self.scroll, 24., theme.background))
            .child(crate::ui::scrollbar(
                &self.scroll,
                "command-palette-list-area",
                theme,
            ))
            .into_any_element()
    }

    fn line(
        &self,
        line: &Line,
        index: usize,
        y: f32,
        colors: &crate::highlight::Palette,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let hover = theme.accent.opacity(0.6);
        placed(y, LINE)
            .id(("found-line", index))
            .gap_3()
            .font_family(mono_font())
            .text_xs()
            .line_height(dp(16.))
            .when(index == self.finder.selected, |row| row.bg(theme.accent))
            .when(self.can_open_lines(), |row| {
                row.cursor_pointer()
                    .hover(move |style| style.bg(hover))
                    .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                        if *hovered && this.finder.selected != index {
                            this.finder.selected = index;
                            cx.notify();
                        }
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| this.open_line(index, cx)))
            })
            .child(
                div()
                    .flex_none()
                    .w(dp(40.))
                    .text_right()
                    .text_color(theme.muted_foreground.opacity(0.7))
                    .child(line.number.to_string()),
            )
            .child(div().flex_1().min_w_0().truncate().child(highlighted(
                &line.text,
                &line.names,
                &line.marks,
                theme.primary.opacity(0.25),
                colors,
            )))
            .into_any_element()
    }
}

/// A full-width row of the list at `y`.
fn placed(y: f32, height: f32) -> gpui_kit::Div {
    div()
        .absolute()
        .left_0()
        .right_0()
        .top(dp(y))
        .h(dp(height))
        .flex()
        .items_center()
        .px_3()
}

fn heading(file: &InFile, y: f32, theme: &Theme) -> AnyElement {
    let (directory, name) = file.path.rsplit_once('/').unwrap_or(("", &file.path));
    placed(y, HEADING)
        .gap_2()
        .bg(theme.popover)
        .text_xs()
        .line_height(dp(16.))
        .child(crate::file_icons::entry_icon(&file.path, dp(14.), theme))
        .child(
            div()
                .flex_none()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child(name.to_owned()),
        )
        .when(!directory.is_empty(), |row| {
            row.child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(theme.muted_foreground)
                    .child(directory.to_owned()),
            )
        })
        .child(
            div()
                .flex_none()
                .ml_auto()
                .rounded_full()
                .bg(theme.muted)
                .px(dp(6.))
                .py(dp(2.))
                .text_size(dp(10.))
                .line_height(dp(15.))
                .text_color(theme.muted_foreground)
                .child(file.lines.len().to_string()),
        )
        .into_any_element()
}

/// The row of an image that can be the project's icon, with its picture.
fn picture_item(item: &mut Item, target: &Target) {
    if let Act::OpenFile(path) = &item.act {
        let key = format!("{}\u{0}{}\u{0}file:{path}", target.server, target.cwd);
        item.icon = ItemIcon::Picture(key, path.clone());
        item.detail = Detail::Inline(path.clone());
    }
}

/// `getProjectFilePickerMatches`: the server's order, with the letters that matched.
fn file_items(answer: &Value, query: &str) -> Vec<Item> {
    // `PATH_QUERY_PREFIX_PATTERN`: a leading `@`, `/`, `./` or `../`.
    let mut letters = query.trim();
    while let Some(rest) = letters.strip_prefix(['@', '/']).or_else(|| {
        let rest = letters.trim_start_matches('.');
        let dots = letters.len() - rest.len();
        (matches!(dots, 1 | 2) && (rest.is_empty() || rest.starts_with('/'))).then_some(rest)
    }) {
        letters = rest;
    }
    let letters: String = letters.split_whitespace().collect();
    let paths = answer["entries"].as_array().into_iter().flatten();
    paths
        .filter(|entry| entry["kind"] == "file")
        .filter_map(|entry| entry["path"].as_str())
        .map(|path| {
            let name = path.rsplit('/').next().unwrap_or(path);
            Item {
                icon: ItemIcon::File(path.to_owned()),
                detail: Detail::File {
                    name: search::letters(name, &letters),
                    path: path.to_owned(),
                    marks: search::letters(path, &letters),
                    searched: !query.trim().is_empty(),
                },
                ..plain_item(
                    &format!("file:{path}"),
                    "file",
                    name,
                    &[],
                    None,
                    Act::OpenFile(path.to_owned()),
                )
            }
        })
        .collect()
}
