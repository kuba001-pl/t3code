//! "Add a theme" (`ThemeImportDialog.tsx`, `ThemeSearchSection.tsx`): community themes from Open
//! VSX, theme files, or pasted JSON.

use std::collections::HashMap;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::base::input::{EditorState, HighlightStyleResolver, InputHighlighter};
use gpui_kit::component::Rope;
use gpui_kit::component::input::{Editor, Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext, Context, Div, ElementId, Entity, EventEmitter, ExternalPaths,
    FocusHandle, FontWeight, HighlightStyle, Hsla, Image, ImageFormat, InteractiveElement,
    IntoElement, KeyDownEvent, MouseButton, ParentElement, Render, ScrollHandle, SharedString,
    Stateful, StatefulInteractiveElement, Styled, StyledImage as _, Task, Window, deferred, div,
    img, px, rgb,
};
use serde_json::Value;

use crate::bridge::{self, Pump};
use crate::i18n::t;
use crate::open_vsx::{self, Extension, Sort};
use crate::prefs::dp;
use crate::prefs::mono_font;
use crate::settings::widgets::{
    fade, field, focus_ring, ghost_button, outline_button, select_trigger, shadow_xs,
};
use crate::theme::{Appearance, Theme, radius, radius_2xl, radius_xl};
use crate::theme_import::{self as import, label};
use crate::theme_palette as palette;
use crate::toast::{Kind, Toast};
use crate::ui::{icon, popup, scrollbar, theme};

/// Checked before a file is read: a large one would lock the window while it is highlighted.
const MAX_FILE_BYTES: u64 = 256 * 1024;
const MAX_HIGHLIGHTED: usize = 20_000;
const DEBOUNCE: Duration = Duration::from_millis(350);
const SUGGESTIONS: [&str; 4] = ["Dracula", "Catppuccin", "Nord", "Tokyo Night"];
const EXAMPLE: [&str; 6] = [
    "{",
    "  \"version\": 1,",
    "  \"name\": \"Rosewood\",",
    "  \"appearance\": \"light\",",
    "  \"colors\": { ... }",
    "}",
];

fn oversized(bytes: u64) -> Option<String> {
    (bytes > MAX_FILE_BYTES).then(|| {
        let size = crate::settings::bytes_text(bytes as f64);
        let limit = crate::settings::bytes_text(MAX_FILE_BYTES as f64);
        tr!("That file is {size}. Theme files are only a few KB, so this one was not read (limit {limit}).", size, limit)
    })
}

/// `Intl.NumberFormat("en", { notation: "compact", maximumFractionDigits: 1 })`.
fn compact(value: f64) -> String {
    let mut scaled = value;
    for unit in ["", "K", "M", "B"] {
        let rounded = if unit.is_empty() {
            scaled.round()
        } else {
            (scaled * 10.).round() / 10.
        };
        if rounded < 1000. {
            return format!("{rounded}{unit}");
        }
        scaled /= 1000.;
    }
    format!("{}T", (scaled * 10.).round() / 10.)
}

/// `highlightJson`: strings, keys, numbers and literals; comments stay plain.
struct JsonHighlighter {
    runs: Vec<(Range<usize>, Hsla)>,
    ink: JsonInk,
}

#[derive(Clone, Copy)]
struct JsonInk {
    key: Hsla,
    text: Hsla,
    literal: Hsla,
    number: Hsla,
}

impl JsonInk {
    fn new(cx: &mut App) -> Self {
        let shown = theme(cx).appearance;
        let colors = crate::theme_half(shown, cx)
            .and_then(|id| palette::definition(&id, cx))
            .and_then(|theme| palette::colors_for(&theme, shown));
        let pick = |role: &str, stock: u32| {
            colors
                .as_ref()
                .and_then(|colors| palette::to_hex(palette::color(colors, role)))
                .and_then(|hex| u32::from_str_radix(hex.get(1..7)?, 16).ok())
                .map_or_else(|| rgb(stock).into(), |hex| rgb(hex).into())
        };
        Self {
            key: pick("accent", 0x15_5d_fc),
            text: pick("messageAction", 0x00_99_66),
            literal: pick("accentSurfaceForeground", 0x7f_22_fe),
            number: pick("secondaryForeground", 0xe1_71_00),
        }
    }
}

fn json_runs(text: &str, ink: JsonInk) -> Vec<(Range<usize>, Hsla)> {
    static TOKEN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r#""(?:\\.|[^"\\])*"|//[^\r\n]*|/\*(?s:.*?)(?:\*/|\z)|-?(?:0|[1-9][0-9]*)(?:\.[0-9]+)?(?:[eE][+-]?[0-9]+)?|true|false|null"#,
        )
        .expect("pattern")
    });
    TOKEN
        .find_iter(text)
        .filter_map(|token| {
            let color = match token.as_str().as_bytes()[0] {
                b'/' => return None,
                b'"' if text[token.end()..].trim_start().starts_with(':') => ink.key,
                b'"' => ink.text,
                b't' | b'f' | b'n' => ink.literal,
                _ => ink.number,
            };
            Some((token.range(), color))
        })
        .collect()
}

impl InputHighlighter for JsonHighlighter {
    fn language(&self) -> SharedString {
        "json".into()
    }

    fn update(
        &mut self,
        _: Option<gpui_kit::base::input::InputEdit>,
        text: &Rope,
        _: bool,
        _: &mut Window,
        _: &mut Context<EditorState>,
    ) {
        self.runs = if text.len() > MAX_HIGHLIGHTED {
            Vec::new()
        } else {
            json_runs(&text.to_string(), self.ink)
        };
    }

    fn styles(
        &self,
        range: &Range<usize>,
        _: &dyn HighlightStyleResolver,
    ) -> Vec<(Range<usize>, HighlightStyle)> {
        let from = self.runs.partition_point(|(run, _)| run.end <= range.start);
        let mut styles = Vec::new();
        let mut cursor = range.start;
        for (run, color) in &self.runs[from..] {
            let (start, end) = (run.start.max(cursor), run.end.min(range.end));
            if start >= range.end {
                break;
            }
            if cursor < start {
                styles.push((cursor..start, HighlightStyle::default()));
            }
            styles.push((
                start..end,
                HighlightStyle {
                    color: Some(*color),
                    ..Default::default()
                },
            ));
            cursor = end;
        }
        if cursor < range.end {
            styles.push((cursor..range.end, HighlightStyle::default()));
        }
        styles
    }

    fn fold_ranges(&self, _: &Rope) -> Vec<gpui_kit::base::input::FoldRange> {
        Vec::new()
    }
}

struct File {
    name: String,
    text: Result<String, String>,
}

fn read_files(paths: &[PathBuf]) -> Vec<File> {
    paths
        .iter()
        .map(|path| {
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let text = match std::fs::metadata(path) {
                Ok(facts) => oversized(facts.len()).map_or_else(
                    || {
                        std::fs::read(path)
                            .map(|bytes| {
                                String::from_utf8_lossy(&bytes)
                                    .trim_start_matches('\u{feff}')
                                    .to_owned()
                            })
                            .map_err(|_| unreadable())
                    },
                    Err,
                ),
                Err(_) => Err(unreadable()),
            };
            File { name, text }
        })
        .collect()
}

fn unreadable() -> String {
    t("Could not read that file. Paste the JSON below instead.").into()
}

fn picture(bytes: Vec<u8>) -> Option<Arc<Image>> {
    let format = match bytes.get(..12)? {
        [0x89, b'P', b'N', b'G', ..] => ImageFormat::Png,
        [0xff, 0xd8, ..] => ImageFormat::Jpeg,
        [b'G', b'I', b'F', ..] => ImageFormat::Gif,
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P'] => ImageFormat::Webp,
        [b'<', ..] => ImageFormat::Svg,
        _ => return None,
    };
    Some(Arc::new(Image::from_bytes(format, bytes)))
}

fn theme_id(theme: &Value) -> &str {
    theme["id"].as_str().unwrap_or_default()
}

fn is_taken(id: &str, cx: &mut App) -> bool {
    palette::custom(cx).iter().any(|theme| theme["id"] == id)
}

/// `versionedCopy`: `theme` under `preferred`, or numbered, whichever id is free.
fn copy_of(theme: &Value, preferred: Option<&str>, cx: &mut App) -> Result<Value, String> {
    if let Some(name) = preferred {
        let name = import::truncate(name).trim_end();
        let id = palette::id_from_name(name);
        if !name.is_empty()
            && name.to_lowercase() != label(theme).to_lowercase()
            && !palette::RESERVED.contains(&id.as_str())
        {
            let copy = palette::rename(theme, name)?;
            if !is_taken(theme_id(&copy), cx) {
                return Ok(copy);
            }
        }
    }
    for number in 1..100 {
        let name = import::numbered(label(theme), &format!(" ({number})"));
        let copy = palette::rename(theme, &name)?;
        if !is_taken(theme_id(&copy), cx) {
            return Ok(copy);
        }
    }
    Err(tr!("Too many copies of \"{label}\".", label = label(theme)))
}

pub enum ThemeAddEvent {
    Close,
}

struct Conflicts {
    themes: Vec<Value>,
    file: Option<String>,
}

pub struct ThemeAdd {
    focus: FocusHandle,
    scroll: ScrollHandle,
    search: Entity<InputState>,
    query: String,
    sort: Sort,
    sort_open: bool,
    results: Option<Vec<Extension>>,
    icons: HashMap<String, Option<Arc<Image>>>,
    searching: bool,
    search_error: Option<String>,
    /// The request or install on its way: dropping it stops it.
    request: Option<(Pump, Task<()>)>,
    debounce: Option<Task<()>>,
    shown: Option<(String, Sort)>,
    installing: Option<String>,
    updating: Option<Extension>,
    editor: Entity<EditorState>,
    file: Option<String>,
    reading: bool,
    error: Option<String>,
    conflicts: Option<Conflicts>,
    files: Option<Task<()>>,
}

impl EventEmitter<ThemeAddEvent> for ThemeAdd {}

/// Runs `work` on the network until the returned pump is dropped.
fn stoppable<T: Send + 'static>(
    work: impl Future<Output = T> + Send + 'static,
) -> (Pump, tokio::sync::oneshot::Receiver<T>) {
    let (done, answer) = tokio::sync::oneshot::channel();
    let pump = bridge::spawn_task(async move {
        let _ = done.send(work.await);
    });
    (pump, answer)
}

impl ThemeAdd {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(t("Search themes...")));
        search.update(cx, |search, cx| search.focus(window, cx));
        let editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("json")
                .folding(false)
                .line_number(false)
                .indent_guides(false)
                .active_line_only_when_focused(true)
                .soft_wrap(true)
        });
        let ink = JsonInk::new(cx);
        editor.update(cx, |editor, cx| {
            editor.set_highlighter_factory(
                std::rc::Rc::new(move |_| {
                    Some(Box::new(JsonHighlighter {
                        runs: Vec::new(),
                        ink,
                    }) as _)
                }),
                cx,
            );
        });
        cx.subscribe(&editor, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.error = None;
                cx.notify();
            }
        })
        .detach();
        cx.subscribe(
            &search,
            |this, search, event: &InputEvent, cx| match event {
                InputEvent::Change => {
                    let query = search.read(cx).value().trim().to_owned();
                    this.query_changed(query, cx);
                }
                InputEvent::PressEnter { .. } if !this.searching && this.installing.is_none() => {
                    this.search_now(cx);
                }
                _ => {}
            },
        )
        .detach();
        Self {
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            search,
            query: String::new(),
            sort: Sort::Downloads,
            sort_open: false,
            results: None,
            icons: HashMap::new(),
            searching: false,
            search_error: None,
            request: None,
            debounce: None,
            shown: None,
            installing: None,
            updating: None,
            editor,
            file: None,
            reading: false,
            error: None,
            conflicts: None,
            files: None,
        }
    }

    fn close(&self, cx: &mut Context<Self>) {
        cx.emit(ThemeAddEvent::Close);
    }

    fn query_changed(&mut self, query: String, cx: &mut Context<Self>) {
        if query == self.query {
            return;
        }
        self.query = query;
        self.debounce = None;
        if self.query.is_empty() {
            if self.installing.is_none() {
                self.clear(cx);
            }
            return;
        }
        self.debounce = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DEBOUNCE).await;
            let _ = this.update(cx, |this, cx| {
                this.debounce = None;
                this.settle(cx);
            });
        }));
    }

    fn clear(&mut self, cx: &mut Context<Self>) {
        self.request = None;
        self.results = None;
        self.shown = None;
        self.search_error = None;
        self.searching = false;
        cx.notify();
    }

    /// Searches unless the shown results already are for this query and order.
    fn settle(&mut self, cx: &mut Context<Self>) {
        if self.installing.is_some() || self.query.is_empty() {
            return;
        }
        if self.shown.as_ref() == Some(&(self.query.clone(), self.sort)) {
            self.request = None;
            self.searching = false;
            cx.notify();
        } else {
            self.search_now(cx);
        }
    }

    fn search_now(&mut self, cx: &mut Context<Self>) {
        if self.installing.is_some() || self.query.is_empty() {
            return;
        }
        self.debounce = None;
        self.search_error = None;
        self.searching = true;
        let key = (self.query.clone(), self.sort);
        let (pump, answer) = stoppable(open_vsx::search(key.0.clone(), key.1));
        let task = cx.spawn(async move |this, cx| {
            let answer = answer.await;
            let _ = this.update(cx, |this, cx| {
                this.searching = false;
                match answer {
                    Ok(Ok(found)) => {
                        this.load_icons(&found, cx);
                        this.results = Some(found);
                        this.shown = Some(key);
                    }
                    Ok(Err(message)) => {
                        this.results = None;
                        this.shown = None;
                        this.search_error = Some(message);
                    }
                    Err(_) => {}
                }
                cx.notify();
            });
        });
        self.request = Some((pump, task));
        cx.notify();
    }

    fn load_icons(&mut self, found: &[Extension], cx: &mut Context<Self>) {
        for url in found.iter().filter_map(|theme| theme.icon_url.clone()) {
            if self.icons.contains_key(&url) {
                continue;
            }
            self.icons.insert(url.clone(), None);
            let from = url.clone();
            let request = bridge::spawn(async move {
                let response = reqwest::get(from).await.ok()?.error_for_status().ok()?;
                let bytes = response.bytes().await.ok()?;
                picture(bytes.to_vec())
            });
            cx.spawn(async move |this, cx| {
                if let Some(picture) = request.await.flatten() {
                    let _ = this.update(cx, |this, cx| {
                        this.icons.insert(url, Some(picture));
                        cx.notify();
                    });
                }
            })
            .detach();
        }
    }

    fn install(&mut self, extension: Extension, allow_update: bool, cx: &mut Context<Self>) {
        if self.installing.is_some() {
            return;
        }
        self.search_error = None;
        let before = palette::collection(&extension.collection, cx);
        let updated = !before.is_empty();
        if updated && !allow_update {
            self.updating = Some(extension);
            cx.notify();
            return;
        }
        self.searching = false;
        self.installing = Some(extension.id.clone());
        let collection = extension.collection.clone();
        let (pump, answer) = stoppable(open_vsx::import(extension));
        let task = cx.spawn(async move |this, cx| {
            let answer = answer.await;
            let _ = this.update(cx, |this, cx| {
                this.installing = None;
                let result = match answer {
                    Ok(result) => result.and_then(|themes| {
                        palette::replace_collection(&collection, &themes, &before, cx)?;
                        Ok(themes)
                    }),
                    Err(_) => return,
                };
                match result {
                    Ok(themes) => {
                        announce(&themes, updated, cx);
                        this.close(cx);
                    }
                    Err(message) => {
                        this.search_error = Some(message);
                        if this.query.is_empty() {
                            this.results = None;
                        }
                        cx.notify();
                    }
                }
            });
        });
        self.request = Some((pump, task));
        cx.notify();
    }

    fn choose_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: None,
        });
        self.files = Some(cx.spawn_in(window, async move |this, cx| {
            let paths = match picked.await {
                Ok(Ok(Some(paths))) => paths,
                Ok(Ok(None)) | Err(_) => return,
                Ok(Err(error)) => {
                    let _ = this.update(cx, |this, cx| {
                        this.error = Some(format!("Couldn't open the file picker: {error}"));
                        cx.notify();
                    });
                    return;
                }
            };
            let _ = this.update_in(cx, |this, window, cx| this.read(paths, window, cx));
        }));
    }

    /// One file fills the editor; several are installed together.
    pub fn read(&mut self, paths: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        if paths.is_empty() {
            return;
        }
        self.reading = true;
        cx.notify();
        let read = cx
            .background_executor()
            .spawn(async move { read_files(&paths) });
        self.files = Some(cx.spawn_in(window, async move |this, cx| {
            let mut files = read.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.reading = false;
                if files.len() > 1 {
                    this.install_files(files, cx);
                } else if let Some(file) = files.pop() {
                    match file.text {
                        Ok(text) => {
                            this.editor
                                .update(cx, |editor, cx| editor.set_value(text, window, cx));
                            this.file = Some(file.name);
                            this.error = None;
                        }
                        Err(message) => this.error = Some(message),
                    }
                }
                cx.notify();
            });
        }));
    }

    fn install_files(&mut self, files: Vec<File>, cx: &mut Context<Self>) {
        let mut failures = Vec::new();
        let mut parsed = Vec::new();
        for File { name, text } in files {
            match text.and_then(|text| import::parse(&text)) {
                Ok(theme) => parsed.push((theme, Some(name))),
                Err(message) => failures.push(format!("{name}: {message}")),
            }
        }
        let (mut installed, mut taken) = (Vec::new(), Vec::new());
        for theme in import::pair(import::resolve_collisions(parsed), None) {
            if is_taken(theme_id(&theme), cx) {
                taken.push(theme);
                continue;
            }
            match palette::install(theme.clone(), cx) {
                Ok(()) => installed.push(theme),
                Err(message) => failures.push(format!("{}: {message}", label(&theme))),
            }
        }
        if !installed.is_empty() {
            announce(&installed, false, cx);
        }
        let clean = failures.is_empty();
        self.error = (!clean).then(|| failures.join("; "));
        if !taken.is_empty() {
            self.conflicts = Some(Conflicts {
                themes: taken,
                file: None,
            });
        } else if clean && !installed.is_empty() {
            self.close(cx);
        }
    }

    fn resolve(&mut self, update: bool, cx: &mut Context<Self>) {
        let Some(Conflicts { themes, file }) = self.conflicts.take() else {
            return;
        };
        let preferred = file
            .filter(|_| themes.len() == 1)
            .map(|file| import::humanize(import::file_stem(&file)));
        let (mut resolved, mut failures) = (Vec::new(), Vec::new());
        for theme in themes {
            let result = if update {
                let mut next = theme.clone();
                let saved = palette::definition(theme_id(&theme), cx);
                if let Some(collection) = saved.as_ref().and_then(|saved| saved.get("collection")) {
                    next["collection"] = collection.clone();
                }
                palette::replace(next.clone(), None, cx).map(|()| next)
            } else {
                copy_of(&theme, preferred.as_deref(), cx)
                    .and_then(|copy| palette::install(copy.clone(), cx).map(|()| copy))
            };
            match result {
                Ok(theme) => resolved.push(theme),
                Err(message) => failures.push(format!("{}: {message}", label(&theme))),
            }
        }
        if !resolved.is_empty() {
            announce(&resolved, update, cx);
        }
        if failures.is_empty() && self.error.is_none() {
            self.close(cx);
        } else if !failures.is_empty() {
            let messages: Vec<String> = self.error.take().into_iter().chain(failures).collect();
            self.error = Some(messages.join("; "));
        }
        cx.notify();
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        let source = self.editor.read(cx).value().to_string();
        if source.trim().is_empty() || self.reading {
            return;
        }
        cx.notify();
        if let Some(message) = oversized(source.len() as u64) {
            self.error = Some(message);
            return;
        }
        let theme = match import::parse(&source) {
            Ok(theme) => theme,
            Err(message) => {
                self.error = Some(message);
                return;
            }
        };
        if is_taken(theme_id(&theme), cx) {
            self.error = None;
            self.conflicts = Some(Conflicts {
                themes: vec![theme],
                file: self.file.clone(),
            });
            return;
        }
        if let Err(message) = palette::install(theme.clone(), cx) {
            self.error = Some(message);
            return;
        }
        let id = theme_id(&theme).to_owned();
        let light = crate::theme_half(Appearance::Light, cx);
        let dark = crate::theme_half(Appearance::Dark, cx);
        let (halves, note) = match palette::modes(&theme)[..] {
            [Appearance::Light] => ((Some(id), dark), t("It’s now your light theme.")),
            [Appearance::Dark] => ((light, Some(id)), t("It’s now your dark theme.")),
            _ => ((Some(id.clone()), Some(id)), t("It’s now active.")),
        };
        crate::settings::set_halves(halves.0, halves.1, cx);
        crate::toast::show(
            Toast::new(Kind::Success, tr!("{label} added", label = label(&theme)))
                .description(note),
            cx,
        );
        self.close(cx);
    }

    /// `[search <text> | sort <index> | install <index> | confirm | file <path>... | json <text> |
    /// add | update | copy | back | scroll <y> | close]`.
    #[cfg(automation)]
    pub fn automate(&mut self, command: &str, window: &mut Window, cx: &mut Context<Self>) {
        let (verb, rest) = command.split_once(' ').unwrap_or((command, ""));
        let index = rest.parse::<usize>().unwrap_or(0);
        match verb {
            "search" => self.search_for(rest.to_owned(), window, cx),
            "sort" => self.sort_open = !self.sort_open,
            "install" => {
                if let Some(theme) = self.results.iter().flatten().nth(index).cloned() {
                    self.install(theme, false, cx);
                }
            }
            "confirm" => self.confirm_update(cx),
            "file" => self.read(rest.split(' ').map(PathBuf::from).collect(), window, cx),
            "json" => {
                let text = rest.to_owned();
                self.editor
                    .update(cx, |editor, cx| editor.set_value(text, window, cx));
            }
            "add" => self.submit(cx),
            "update" => self.resolve(true, cx),
            "copy" => self.resolve(false, cx),
            "back" => self.conflicts = None,
            "scroll" => self
                .scroll
                .set_offset(gpui_kit::point(px(0.), px(-(index as f32)))),
            "close" => self.close(cx),
            _ => {}
        }
        cx.notify();
    }

    fn search_for(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.query == text {
            self.search_now(cx);
            return;
        }
        self.search
            .update(cx, |search, cx| search.set_value(text.clone(), window, cx));
        self.query_changed(text, cx);
        cx.notify();
    }

    fn confirm_update(&mut self, cx: &mut Context<Self>) {
        if let Some(extension) = self.updating.take() {
            self.install(extension, true, cx);
        }
        cx.notify();
    }
}

/// The toast for several themes, or for updates, which do not change the active theme.
fn announce(themes: &[Value], updated: bool, cx: &mut App) {
    if updated {
        crate::set_appearance_mode(crate::appearance_mode(cx), cx);
    }

    let names: Vec<&str> = themes.iter().map(label).collect();
    let (count, label) = (names.len(), names.first().copied().unwrap_or_default());
    let title = if updated {
        tr!("{count} themes updated", count, label)
    } else {
        tr!("{count} themes added", count, label)
    };
    crate::toast::show(
        Toast::new(Kind::Success, title).description(names.join(", ")),
        cx,
    );
}

/// `Button`'s default size (32px), and its ghost variant.
fn wide_button(
    id: impl Into<ElementId>,
    glyph: Option<&'static str>,
    text: &'static str,
    primary: bool,
    enabled: bool,
    theme: &Theme,
) -> Stateful<Div> {
    let faded = |color: Hsla| {
        if enabled {
            color
        } else {
            theme.background.blend(color.opacity(0.64))
        }
    };
    let ink = faded(if primary {
        theme.primary_foreground
    } else {
        theme.foreground
    });
    let hover = if primary {
        theme.primary_hover
    } else {
        theme.accent
    };
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .gap(dp(6.))
        .h(dp(32.))
        .px(dp(if glyph.is_some() { 10. } else { 12. }))
        .rounded(radius())
        .text_sm()
        .line_height(dp(20.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(ink)
        .when(primary, |button| button.bg(faded(theme.primary)))
        .when(enabled, |button| {
            button.cursor_pointer().hover(move |style| style.bg(hover))
        })
        .children(glyph.map(|glyph| icon(glyph, dp(16.), ink)))
        .child(text)
}

/// `Alert variant="error"`.
fn alert(message: String, soft: bool, theme: &Theme) -> Div {
    let line = theme.destructive;
    div()
        .rounded(radius_xl())
        .border_1()
        .border_color(line.opacity(0.32))
        .bg(line.opacity(if theme.is_dark() { 0.16 } else { 0.08 }))
        .px(dp(14.))
        .py_3()
        .text_sm()
        .line_height(dp(20.))
        .text_color(if soft {
            theme.error_foreground.opacity(0.8)
        } else {
            theme.error_foreground
        })
        .child(message)
}

fn note(text: impl IntoElement, theme: &Theme) -> Div {
    div()
        .text_xs()
        .line_height(dp(16.))
        .text_color(theme.muted_foreground)
        .child(text)
}

fn strong(text: impl IntoElement, theme: &Theme) -> Div {
    div()
        .text_sm()
        .line_height(dp(20.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.foreground)
        .child(text)
}

/// `DialogPopup`'s surface.
fn card(id: &'static str, width: f32, theme: &Theme) -> Stateful<Div> {
    div()
        .id(id)
        .relative()
        .flex()
        .flex_col()
        .w_full()
        .max_w(dp(width))
        .max_h_full()
        .rounded(radius_2xl())
        .border_1()
        .border_color(if theme.is_dark() {
            gpui_kit::white().opacity(0.08)
        } else {
            theme.foreground.opacity(0.1)
        })
        .bg(theme.background)
        .shadow(vec![crate::ui::css_shadow(
            gpui_kit::black().opacity(0.65),
            24.,
            64.,
            -24.,
        )])
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
}

fn title(text: impl IntoElement, theme: &Theme) -> Div {
    div()
        .text_xl()
        .line_height(dp(27.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.foreground)
        .child(text)
}

impl ThemeAdd {
    fn search_section(&self, theme: &Theme, window: &Window, cx: &mut Context<Self>) -> Div {
        use gpui_kit::Focusable as _;
        let busy = self.installing.is_some();
        let focused = self.search.focus_handle(cx).is_focused(window);
        let glyph = if self.searching {
            "loader-circle"
        } else {
            "search"
        };
        let box_ = field(theme, None)
            .h(dp(36.))
            .w_full()
            .pl(dp(9.))
            .gap(dp(6.))
            .child(icon(glyph, dp(16.), theme.foreground.opacity(0.8)));
        let box_ = box_.child(
            div().flex_1().min_w_0().child(
                Input::new(&self.search)
                    .appearance(false)
                    .px_0()
                    .h(dp(34.))
                    .text_sm(),
            ),
        );
        let box_ = if focused {
            focus_ring(box_, theme)
        } else {
            box_
        };
        let found = self.results.as_ref().is_some_and(|found| !found.is_empty());
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .child(strong(t("Search community themes"), theme))
                    .child(note(t("Find open-source themes from Open VSX."), theme).mt(dp(2.))),
            )
            .child(
                div()
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                        if event.keystroke.key == "escape" && !this.query.is_empty() {
                            cx.stop_propagation();
                            this.search_for(String::new(), window, cx);
                        }
                    }))
                    .child(box_),
            )
            .when(!self.searching || self.results.is_some(), |section| {
                section.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .child(note(t("Popular"), theme))
                                .children(SUGGESTIONS.map(|name| {
                                    ghost_button(name, None, Some(name.into()), 24., theme)
                                        .when(busy, |button| button.opacity(0.64))
                                        .when(!busy, |button| {
                                            button.on_click(cx.listener(
                                                move |this, _, window, cx| {
                                                    this.search_for(name.into(), window, cx);
                                                },
                                            ))
                                        })
                                })),
                        )
                        .when(found, |row| row.child(self.sort_select(theme, cx))),
                )
            })
            .children(
                self.search_error
                    .clone()
                    .map(|message| alert(message, true, theme)),
            )
            .when(self.searching && self.results.is_none(), |section| {
                section.child(
                    div()
                        .flex()
                        .min_h(dp(80.))
                        .items_center()
                        .justify_center()
                        .gap_2()
                        .text_sm()
                        .line_height(dp(20.))
                        .text_color(theme.muted_foreground)
                        .child(icon("loader-circle", dp(24.), theme.muted_foreground))
                        .child(t("Searching themes...")),
                )
            })
            .children(self.results.as_ref().map(|found| {
                if found.is_empty() {
                    return div()
                        .flex()
                        .flex_col()
                        .min_h(dp(160.))
                        .items_center()
                        .justify_center()
                        .rounded(radius_2xl())
                        .border_1()
                        .border_dashed()
                        .border_color(theme.border)
                        .child(strong(t("No supported open-source themes found"), theme))
                        .child(note(t("Try a broader search."), theme).mt_1());
                }
                let saved = palette::custom(cx);
                let mut rows = div().flex().flex_col().gap_2();
                for (row, pair) in found.chunks(2).enumerate() {
                    let cards: Vec<_> = pair
                        .iter()
                        .enumerate()
                        .map(|(column, theme_found)| {
                            let installed = saved.iter().any(|saved| {
                                saved["collection"]["id"] == theme_found.collection.as_str()
                            });
                            self.result(row * 2 + column, theme_found, installed, theme, cx)
                        })
                        .collect();
                    let blank = cards.len() == 1;
                    rows = rows.child(
                        div()
                            .flex()
                            .gap_2()
                            .children(cards)
                            .when(blank, |row| row.child(div().flex_1().min_w_0())),
                    );
                }
                rows
            }))
    }

    fn sort_select(&self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let busy = self.installing.is_some();
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .child(note(t("Sort"), theme))
            .child(
                div()
                    .relative()
                    .child(
                        select_trigger("theme-sort", None, self.sort.label(), 160., theme)
                            .when(busy, |trigger| trigger.opacity(0.64))
                            .when(!busy, |trigger| {
                                trigger.on_click(cx.listener(|this, _, _, cx| {
                                    this.sort_open = !this.sort_open;
                                    cx.notify();
                                }))
                            }),
                    )
                    .when(self.sort_open, |select| {
                        select.child(
                            deferred(
                                div().absolute().top(dp(32.)).right_0().child(
                                    popup(theme)
                                        .id("theme-sort-popup")
                                        .w(dp(160.))
                                        .p_1()
                                        .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                                            this.sort_open = false;
                                            cx.notify();
                                        }))
                                        .children(Sort::ALL.map(|sort| {
                                            let hover = theme.accent;
                                            div()
                                                .id(sort.label())
                                                .flex()
                                                .items_center()
                                                .h(dp(28.))
                                                .px_2()
                                                .rounded(dp(6.))
                                                .text_sm()
                                                .line_height(dp(20.))
                                                .text_color(theme.foreground)
                                                .cursor_pointer()
                                                .when(sort == self.sort, |row| row.bg(hover))
                                                .hover(move |style| style.bg(hover))
                                                .child(sort.label())
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.sort = sort;
                                                    this.sort_open = false;
                                                    if this.debounce.is_none() {
                                                        this.settle(cx);
                                                    }
                                                    cx.notify();
                                                }))
                                        })),
                                ),
                            )
                            .with_priority(1),
                        )
                    }),
            )
    }

    fn result(
        &self,
        index: usize,
        found: &Extension,
        installed: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let busy = self.installing.is_some();
        let this_one = self.installing.as_ref() == Some(&found.id);
        let hover = fade(theme.accent, 0.2);
        let downloads = format!(
            "{} · {} {}",
            found.publisher,
            compact(found.downloads),
            if found.downloads == 1. {
                "download"
            } else {
                "downloads"
            }
        );
        let picture = found
            .icon_url
            .as_ref()
            .and_then(|url| self.icons.get(url).cloned().flatten());
        let about = if found.description.is_empty() {
            t("A community color theme for your editor.").to_owned()
        } else {
            found.description.clone()
        };
        let (glyph, action) = match (this_one, installed) {
            (true, true) => ("loader-circle", t("Updating...")),
            (true, false) => ("loader-circle", t("Installing...")),
            (false, true) => ("refresh-cw", t("Update")),
            (false, false) => ("package-plus", t("Install")),
        };
        let extension = found.clone();
        let accent = theme.accent;
        div()
            .id(("theme-result", index))
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .gap_3()
            .p_3()
            .rounded(radius_xl())
            .border_1()
            .border_color(fade(theme.border, 0.7))
            .bg(fade(theme.card, 0.6))
            .hover(move |style| style.bg(hover))
            .child(
                div()
                    .flex()
                    .min_w_0()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .justify_center()
                            .size(dp(40.))
                            .overflow_hidden()
                            .rounded(radius())
                            .bg(theme.muted)
                            .map(|frame| match picture {
                                Some(picture) => frame.child(
                                    img(picture)
                                        .size_full()
                                        .rounded(radius())
                                        .object_fit(gpui_kit::ObjectFit::Cover),
                                ),
                                None => {
                                    frame.child(icon("palette", dp(16.), theme.muted_foreground))
                                }
                            }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(strong(found.name.clone(), theme).truncate())
                            .child(note(downloads, theme).truncate()),
                    ),
            )
            .child(
                note(about, theme)
                    .min_h(dp(32.))
                    .line_clamp(2)
                    .text_ellipsis(),
            )
            .child(
                div()
                    .flex()
                    .mt_auto()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(div().children(found.source_url.clone().map(|url| {
                        let glyph = match crate::ui::host_of_url(&url) {
                            Some(host) => {
                                crate::ui::host_mark(host, dp(14.), theme.muted_foreground)
                            }
                            None => icon("external-link", dp(14.), theme.muted_foreground)
                                .into_any_element(),
                        };
                        div()
                            .id(("theme-source", index))
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(dp(20.))
                            .rounded(dp(6.))
                            .cursor_pointer()
                            .hover(move |style| style.bg(accent))
                            .child(glyph)
                            .on_click(move |_, _, cx| cx.open_url(&url))
                    })))
                    .child(
                        outline_button(("theme-install", index), Some(glyph), action, true, theme)
                            .when(busy, |button| button.opacity(0.64))
                            .when(!busy, |button| {
                                button.on_click(cx.listener(move |this, _, _, cx| {
                                    this.install(extension.clone(), false, cx);
                                }))
                            }),
                    ),
            )
            .into_any_element()
    }

    fn json_field(&self, theme: &Theme, window: &Window, cx: &mut Context<Self>) -> Div {
        use gpui_kit::Focusable as _;
        const LINE: f32 = 20.;
        let empty = self.editor.read(cx).text().len() == 0;
        let focused = self.editor.focus_handle(cx).is_focused(window);
        let editor = self.editor.clone();
        let theme = theme.clone();
        let sized = crate::ui::resizable("theme-json", (178., 10_000.), move |height| {
            let frame = div()
                .relative()
                .flex()
                .w_full()
                .overflow_hidden()
                .rounded(radius_xl())
                .border_1()
                .border_color(theme.input)
                .bg(theme.background)
                .shadow(shadow_xs(&theme))
                .h(height.unwrap_or(dp(178.)))
                .font_family(mono_font())
                .text_xs()
                .line_height(dp(LINE))
                .text_color(theme.foreground);
            let frame = if focused {
                focus_ring(frame, &theme)
            } else {
                frame
            };
            frame
                .py(dp(4.))
                .child(
                    Editor::new(&editor)
                        .appearance(false)
                        .text_xs()
                        .h(gpui_kit::relative(1.)),
                )
                .when(empty, |frame| {
                    frame.child(
                        div()
                            .absolute()
                            .left_3()
                            .top_3()
                            .text_color(theme.muted_foreground)
                            .children(EXAMPLE.map(|line| {
                                let indent = line.len() - line.trim_start().len();
                                div().whitespace_nowrap().child(format!(
                                    "{}{}",
                                    "\u{a0}".repeat(indent),
                                    line.trim_start()
                                ))
                            })),
                    )
                })
                .into_any_element()
        });
        div().child(sized)
    }

    fn import_section(&self, theme: &Theme, window: &Window, cx: &mut Context<Self>) -> Div {
        let ready = !self.reading && self.editor.read(cx).value().trim() != "";
        let ring = theme.ring;
        let over = fade(theme.accent, 0.2);
        let under = self
            .file
            .clone()
            .unwrap_or_else(|| t("Drop T3 Code or VS Code .json files").into());
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .id("theme-drop")
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .rounded(radius_xl())
                    .border_1()
                    .border_dashed()
                    .border_color(fade(theme.border, 0.8))
                    .bg(fade(theme.muted, 0.2))
                    .p_3()
                    .drag_over::<ExternalPaths>(move |style, _, _, _| {
                        style.border_color(ring).bg(over)
                    })
                    .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                        this.read(paths.paths().to_vec(), window, cx);
                    }))
                    .child(
                        div()
                            .min_w_0()
                            .child(strong(t("Theme file"), theme))
                            .child(note(under, theme).truncate()),
                    )
                    .child(
                        outline_button(
                            "theme-files",
                            Some("download"),
                            if self.reading {
                                t("Reading…")
                            } else {
                                t("Choose files")
                            },
                            false,
                            theme,
                        )
                        .when(self.reading, |button| button.opacity(0.64))
                        .when(!self.reading, |button| {
                            button.on_click(cx.listener(|this, _, window, cx| {
                                this.choose_files(window, cx);
                            }))
                        }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(strong(t("Theme JSON"), theme))
                    .child(self.json_field(theme, window, cx)),
            )
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        wide_button("theme-add-cancel", None, t("Cancel"), false, true, theme)
                            .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
                    )
                    .child(
                        wide_button(
                            "theme-add-submit",
                            Some("plus"),
                            t("Add theme"),
                            true,
                            ready,
                            theme,
                        )
                        .when(ready, |button| {
                            button.on_click(cx.listener(|this, _, _, cx| this.submit(cx)))
                        }),
                    ),
            )
    }

    fn conflict_section(
        &self,
        conflicts: &Conflicts,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        use crate::ui::{ButtonKind, button};
        let names: Vec<&str> = conflicts.themes.iter().map(label).collect();
        let quiet = |id: &'static str, text: &'static str| {
            ghost_button(id, None, Some(text.into()), 28., theme)
                .px(dp(10.))
                .text_sm()
                .line_height(dp(20.))
        };
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .rounded(radius_xl())
                    .border_1()
                    .border_color(fade(theme.border, 0.7))
                    .bg(fade(theme.muted, 0.2))
                    .p_3()
                    .child(strong(t("Already installed"), theme))
                    .child(note(names.join(", "), theme).mt_1()),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        button(
                            "theme-update",
                            t("Update existing"),
                            ButtonKind::Primary,
                            theme,
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.resolve(true, cx))),
                    )
                    .child(
                        outline_button("theme-keep", None, t("Keep both"), false, theme)
                            .on_click(cx.listener(|this, _, _, cx| this.resolve(false, cx))),
                    )
                    .child(quiet("theme-back", t("Back")).on_click(cx.listener(
                        |this, _, _, cx| {
                            this.conflicts = None;
                            cx.notify();
                        },
                    )))
                    .child(
                        quiet("theme-conflict-cancel", t("Cancel"))
                            .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
                    ),
            )
    }

    fn update_dialog(&self, name: &str, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        div()
            .id("theme-update-dialog")
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .p_4()
            .bg(crate::ui::backdrop(theme))
            .child(crate::ui::frost())
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                card("theme-update-card", 512., theme)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .p_6()
                            .child(title(tr!("Update “{}”?", _ = name), theme))
                            .child(
                                div()
                                    .text_sm()
                                    .line_height(dp(20.))
                                    .text_color(theme.muted_foreground)
                                    .child(t("This replaces its installed variants, including any local edits. Variants no longer in the extension will be removed.")),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap_2()
                            .px_6()
                            .py_4()
                            .border_t_1()
                            .border_color(theme.border)
                            .bg(fade(theme.muted, 0.72))
                            .rounded_b(radius_2xl() - px(1.))
                            .child(
                                outline_button("theme-update-cancel", None, t("Cancel"), false, theme)
                                    .h(dp(32.))
                                    .px(dp(11.))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.updating = None;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                wide_button(
                                    "theme-update-confirm",
                                    None,
                                    t("Update theme"),
                                    true,
                                    true,
                                    theme,
                                )
                                .on_click(cx.listener(|this, _, _, cx| this.confirm_update(cx))),
                            ),
                    ),
            )
            .into_any_element()
    }
}

impl Render for ThemeAdd {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let line = || div().h(px(1.)).flex_1().bg(theme.border);
        let body = match &self.conflicts {
            Some(conflicts) => self.conflict_section(conflicts, &theme, cx),
            None => self.import_section(&theme, window, cx),
        };
        let search = self.search_section(&theme, window, cx);
        let updating = self
            .updating
            .as_ref()
            .map(|extension| self.update_dialog(&extension.name, &theme, cx));
        div()
            .id("theme-add-dialog")
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .p_4()
            .bg(crate::ui::backdrop(&theme))
            .child(crate::ui::frost())
            .occlude()
            .track_focus(&self.focus)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.close(cx)),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    if this.updating.take().is_none() {
                        this.close(cx);
                    }
                    cx.notify();
                }
            }))
            .child(
                card("theme-add-card", 768., &theme)
                    .child(div().p_6().pb_3().child(title(t("Add a theme"), &theme)))
                    .child(
                        div()
                            .relative()
                            .group("theme-add-scroll")
                            .flex()
                            .flex_col()
                            .min_h_0()
                            .child(
                                div()
                                    .id("theme-add-panel")
                                    .min_h_0()
                                    .overflow_y_scroll()
                                    .track_scroll(&self.scroll)
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap_4()
                                            .px_6()
                                            .pt_1()
                                            .pb_6()
                                            .child(search)
                                            .child(
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .gap_3()
                                                    .child(line())
                                                    .child(
                                                        div()
                                                            .text_size(dp(11.))
                                                            .line_height(dp(16.))
                                                            .text_color(theme.muted_foreground)
                                                            .child(crate::settings::tracked(
                                                                &t("or import a file")
                                                                    .to_uppercase(),
                                                                0.05,
                                                            )),
                                                    )
                                                    .child(line()),
                                            )
                                            .child(body)
                                            .children(
                                                self.error
                                                    .clone()
                                                    .map(|message| alert(message, false, &theme)),
                                            ),
                                    ),
                            )
                            .child(scrollbar(&self.scroll, "theme-add-scroll", &theme)),
                    )
                    .child(
                        div().absolute().top_2().right_2().child(
                            ghost_button("theme-add-close", Some("x"), None, 28., &theme)
                                .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
                        ),
                    ),
            )
            .children(updating)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downloads_are_written_short() {
        for (value, text) in [
            (0., "0"),
            (999., "999"),
            (1_250., "1.3K"),
            (999_960., "1M"),
            (12_345_678., "12.3M"),
        ] {
            assert_eq!(compact(value), text);
        }
    }

    #[test]
    fn json_is_coloured_by_what_it_is() {
        let [key, text, literal, number] =
            [1., 2., 3., 4.].map(|h| gpui_kit::hsla(h / 10., 1., 0.5, 1.));
        let ink = JsonInk {
            key,
            text,
            literal,
            number,
        };
        let runs = json_runs("{\"a\" : \"b\", // \"c\"\n\"d\": [1.5, null]}", ink);
        let colors: Vec<Hsla> = runs.into_iter().map(|(_, color)| color).collect();
        assert_eq!(colors, [key, text, key, number, literal]);
    }
}
