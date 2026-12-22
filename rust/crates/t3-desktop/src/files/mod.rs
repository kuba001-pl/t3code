//! The right panel's Files surface (`FilePreviewPanel.tsx`, `FileBrowserPanel.tsx`,
//! `FileBreadcrumbs.tsx`): the workspace tree, loaded a folder at a time, with search, and a
//! file's preview (syntax-highlighted text or an image) under its breadcrumbs and actions, the
//! tree beside it as a resizable explorer.
//!
//! Nothing polls: folders list when they open (and again on Refresh or when the panel shows),
//! a file reads when it is shown.

pub mod model;
pub mod table;
pub(crate) mod view;

pub use view::{CODE_SIZE, CodeGutter, LINE_HEIGHT};

use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::{
    App, AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable, ListAlignment,
    ListState, Pixels, Point, Size, Subscription, Task, UniformListScrollHandle, Window, px,
};
use serde_json::{Value, json};
use t3_client::CallError;
use t3_client::t3_protocol::errors::RpcError;

use crate::bridge;
use crate::diff::view::LineNames;
use crate::session::{Selection, Session};
use model::{Entry, Listings, Row};

/// `FileExplorerPane`'s default, bounds and the room it leaves the file.
pub const EXPLORER_WIDTH: f32 = 256.;
const EXPLORER_MIN: f32 = 160.;
const EXPLORER_MAX: f32 = 560.;
const CONTENT_MIN: f32 = 256.;
/// `t3code.fileExplorerOpen`, `t3code.fileExplorerWidth`, `t3code.fileTreeExpandedDirectories`.
const EXPLORER_OPEN_KEY: &str = "fileExplorerOpen";
const EXPLORER_WIDTH_KEY: &str = "fileExplorerWidth";
const EXPANDED_KEY: &str = "fileTreeExpandedDirectories";
/// `useProjectPathSearch` asks for 200 matches.
const SEARCH_LIMIT: usize = 200;
/// "Open with" actions, one per `EDITORS` entry but the file manager (`editor:<id>`).
const OPEN_WITH: [&str; 21] = [
    "editor:cursor",
    "editor:trae",
    "editor:kiro",
    "editor:vscode",
    "editor:vscode-insiders",
    "editor:vscodium",
    "editor:zed",
    "editor:antigravity",
    "editor:idea",
    "editor:aqua",
    "editor:clion",
    "editor:datagrip",
    "editor:dataspell",
    "editor:goland",
    "editor:phpstorm",
    "editor:pycharm",
    "editor:rider",
    "editor:rubymine",
    "editor:rustrover",
    "editor:webstorm",
    "editor:devin",
];

/// What the surface shows: the workspace (`None`) or a path, and the breadcrumb trail kept
/// after moving up from a deeper path (`folderTrail`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Target {
    pub path: Option<String>,
    pub trail: Option<String>,
}

/// What the surface asks the right panel to do (`onOpenFile`, `onNavigateFolder`, …).
pub enum FilesEvent {
    /// `openFile(path, tabMode)`: `kept` false opens the preview tab.
    Open { path: String, kept: bool },
    /// `navigateFolder`: a breadcrumb moved this tab to a folder (`""` is the workspace).
    Navigate {
        path: String,
        trail: String,
        keep_source: bool,
    },
    /// `insertTextAtEnd(mention + " ")`.
    AddToChat(String),
}

impl EventEmitter<FilesEvent> for FilesPanel {}

/// A shown file.
pub struct FileView {
    pub path: String,
    pub state: FileState,
}

pub enum FileState {
    Loading,
    Text(Arc<Text>),
    Image(Arc<Picture>),
    /// The path is a folder (`file.isNotFile`).
    Folder,
    Error {
        message: String,
        attempted: Option<String>,
    },
}

pub struct Text {
    pub lines: Vec<String>,
    pub names: Vec<LineNames>,
    pub contents: String,
    pub truncated: bool,
}

pub struct Picture {
    pub image: Arc<gpui_kit::Image>,
    pub width: u32,
    pub height: u32,
}

/// The open folder-contents menu of a breadcrumb (`FolderContentsMenu`).
pub struct CrumbMenu {
    /// The crumb whose chevron opened it.
    pub crumb: String,
    /// The folder it lists now (it can move down and back).
    pub dir: String,
    pub entries: Option<Result<Vec<Entry>, String>>,
    pub highlight: Option<usize>,
}

pub struct FilesPanel {
    session: Entity<Session>,
    pub visible: bool,
    pub focus: FocusHandle,
    /// The workspace the tree lists (`environment:cwd`) and its folder.
    root: Option<String>,
    cwd: Option<String>,
    generation: u64,
    pub target: Target,
    pub listings: Listings,
    pub loading: HashSet<String>,
    pub list_error: Option<String>,
    pub expanded: HashSet<String>,
    /// Expand-all is on until a folder closes (`expandAll`).
    expand_all: bool,
    /// The keyboard cursor (`focusedPath`) and the selected row.
    pub cursor: Option<String>,
    /// The pointer is over the tree, which shows every indent guide.
    pub tree_hovered: bool,
    pub selected: Option<String>,
    pub search: Entity<InputState>,
    pub query: String,
    /// The last search answer: its query, matches and whether more exist.
    pub search_result: Option<(String, Vec<Entry>, bool)>,
    pub search_pending: bool,
    pub file: Option<FileView>,
    pub explorer_open: bool,
    pub explorer_width: f32,
    pub explorer_drag: Option<(f32, f32)>,
    pub explorer_drag_width: Option<f32>,
    /// The surface's width and the image pane's size, measured at paint (a change re-renders).
    pub panel_width: Rc<Cell<Option<Pixels>>>,
    pub image_viewport: Rc<Cell<Option<Size<Pixels>>>>,
    /// The code's sideways scroll when it does not wrap.
    pub scroll_x: f32,
    pub wrap_override: Option<bool>,
    /// The shown text as a table, for the text it was made from.
    pub table: Option<(Arc<Text>, Entity<table::TablePreview>)>,
    /// The editor's caret line (1-based), drawn as the current line.
    pub active_line: usize,
    pub code: ListState,
    pub tree_scroll: UniformListScrollHandle,
    pub crumb_menu: Option<CrumbMenu>,
    pub editor_menu: bool,
    pub copied: bool,
    /// `None` fits the image; else its scale.
    pub zoom: Option<f32>,
    /// Showing the bare tree focuses its search field at the next frame.
    pub focus_search: bool,
    /// A file opened by a click takes focus from the tree (the web focuses its editor).
    pub code_focus: FocusHandle,
    pub focus_code: bool,
    /// The breadcrumb menu takes the keyboard while it is open.
    pub crumb_focus: FocusHandle,
    /// The editor menu holds focus while open, as the web's menu popup does.
    pub editor_focus: FocusHandle,
    pub focus_crumb: bool,
    /// A tree row's right-click menu and the row it acts on.
    pub row_menu: Option<(crate::context_menu::MenuState, Row)>,
    tasks: Vec<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for FilesPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl FilesPanel {
    pub fn new(session: Entity<Session>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search files"));
        let subscriptions = vec![
            cx.subscribe(&search, |this, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.query = input.read(cx).value().to_string();
                    this.run_search(cx);
                    this.focus_first_match();
                    cx.notify();
                }
            }),
            cx.observe(&session, |this, _, cx| {
                if this.visible {
                    this.sync_root(cx);
                }
            }),
        ];
        let explorer_open =
            crate::settings::store::client_value(EXPLORER_OPEN_KEY, cx) != Value::Bool(false);
        let explorer_width = crate::settings::store::client_value(EXPLORER_WIDTH_KEY, cx)
            .as_f64()
            .map_or(EXPLORER_WIDTH, |width| width as f32);
        Self {
            session,
            visible: false,
            focus: cx.focus_handle(),
            root: None,
            cwd: None,
            generation: 0,
            target: Target::default(),
            listings: Listings::default(),
            loading: HashSet::new(),
            list_error: None,
            expanded: HashSet::new(),
            expand_all: false,
            cursor: None,
            tree_hovered: false,
            selected: None,
            search,
            query: String::new(),
            search_result: None,
            search_pending: false,
            file: None,
            explorer_open,
            explorer_width,
            explorer_drag: None,
            explorer_drag_width: None,
            panel_width: Rc::default(),
            image_viewport: Rc::default(),
            scroll_x: 0.,
            wrap_override: None,
            table: None,
            active_line: 1,
            code: ListState::new(0, ListAlignment::Top, px(800.)),
            tree_scroll: UniformListScrollHandle::new(),
            crumb_menu: None,
            editor_menu: false,
            copied: false,
            zoom: None,
            focus_search: false,
            code_focus: cx.focus_handle(),
            focus_code: false,
            crumb_focus: cx.focus_handle(),
            editor_focus: cx.focus_handle(),
            focus_crumb: false,
            row_menu: None,
            tasks: Vec::new(),
            _subscriptions: subscriptions,
        }
    }

    /// `activeCwd`: the thread's worktree, else its project's folder.
    pub fn workspace(&self, cx: &App) -> Option<(String, String)> {
        let session = self.session.read(cx);
        let (worktree, project) = match &session.selection {
            Selection::Thread(id) => {
                let thread = session.shell.threads.get(id)?;
                (thread.worktree_path.clone(), thread.project_id.clone())
            }
            Selection::Draft { project, .. } => (None, project.clone()),
            Selection::None => return None,
        };
        let name = session
            .shell
            .projects
            .iter()
            .find(|p| p.id == project)
            .map(|p| p.title.clone())?;
        let cwd = worktree
            .filter(|path| !path.is_empty())
            .or_else(|| session.project_root(&project))
            .filter(|path| !path.is_empty())?;
        Some((cwd, name))
    }

    pub fn absolute(&self, path: &str) -> Option<String> {
        let cwd = self.cwd.as_ref()?;
        Some(if path.is_empty() {
            cwd.clone()
        } else {
            format!("{}/{path}", cwd.trim_end_matches('/'))
        })
    }

    /// Shows or hides the surface; showing it on a target loads what it needs.
    pub fn show(&mut self, target: Option<Target>, cx: &mut Context<Self>) {
        let Some(target) = target else {
            if self.visible {
                self.visible = false;
                self.crumb_menu = None;
                self.editor_menu = false;
                cx.notify();
            }
            return;
        };
        let was_visible = self.visible;
        self.visible = true;
        self.sync_root(cx);
        if !was_visible && self.listings.is_listed("") {
            // Showing again revalidates the open folders (`revalidate` on render).
            self.refresh_tree(cx);
        }
        if self.target != target || !was_visible {
            let path_changed = self.target.path != target.path;
            self.target = target;
            self.crumb_menu = None;
            self.editor_menu = false;
            if path_changed || self.file.is_none() {
                self.load_file(cx);
            }
            if let Some(path) = self.target.path.clone() {
                self.reveal(&path, cx);
            }
            // The bare tree takes focus in its search field (`data-workspace-focus-default`).
            if self.target.path.is_none() && !was_visible {
                self.focus_search = true;
            }
        }
        cx.notify();
    }

    /// Follows the selected thread's workspace; a new one starts a fresh tree.
    fn sync_root(&mut self, cx: &mut Context<Self>) {
        let Some((cwd, _)) = self.workspace(cx) else {
            return;
        };
        let environment = self
            .session
            .read(cx)
            .environment_id()
            .unwrap_or_default()
            .to_owned();
        let root = format!("{environment}:{cwd}");
        if self.root.as_deref() == Some(root.as_str()) {
            return;
        }
        self.generation += 1;
        self.root = Some(root);
        self.cwd = Some(cwd);
        self.listings = Listings::default();
        self.loading.clear();
        self.list_error = None;
        self.expanded = self.saved_expanded(cx);
        self.expand_all = false;
        self.cursor = None;
        self.selected = None;
        self.search_result = None;
        self.tasks.clear();
        self.list("", cx);
        let open: Vec<String> = self.expanded.iter().cloned().collect();
        for dir in open {
            self.list(&dir, cx);
        }
    }

    fn saved_expanded(&self, cx: &mut App) -> HashSet<String> {
        let root = self.root.clone().unwrap_or_default();
        crate::settings::store::client_value(EXPANDED_KEY, cx)
            .as_array()
            .into_iter()
            .flatten()
            .find(|entry| entry["root"].as_str() == Some(root.as_str()))
            .and_then(|entry| entry["paths"].as_array())
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|path| path.trim_end_matches('/').to_owned())
            .collect()
    }

    /// `writeExpandedDirectories`: the open folders of this root, newest root first, at most 20.
    fn save_expanded(&self, cx: &mut App) {
        let Some(root) = self.root.clone() else {
            return;
        };
        let mut paths: Vec<String> = self.expanded.iter().map(|p| format!("{p}/")).collect();
        paths.sort();
        let mut saved: Vec<Value> = crate::settings::store::client_value(EXPANDED_KEY, cx)
            .as_array()
            .cloned()
            .unwrap_or_default();
        saved.retain(|entry| entry["root"].as_str() != Some(root.as_str()));
        if !paths.is_empty() {
            saved.insert(0, json!({"root": root, "paths": paths}));
        }
        saved.truncate(20);
        crate::settings::store::set_client(vec![(EXPANDED_KEY.into(), Value::Array(saved))], cx);
    }

    fn call(
        &mut self,
        method: &'static str,
        payload: Value,
        cx: &mut Context<Self>,
        done: impl FnOnce(&mut Self, Result<Value, CallError>, &mut Context<Self>) + 'static,
    ) {
        let Some(client) = self.session.read(cx).client().cloned() else {
            return;
        };
        let generation = self.generation;
        let request = bridge::spawn(async move { client.call::<Value>(method, payload).await });
        self.tasks.push(cx.spawn(async move |this, cx| {
            let result = request.await.unwrap_or(Err(CallError::Interrupted));
            let _ = this.update(cx, |this, cx| {
                this.tasks.retain(|task| !task.is_ready());
                if this.generation == generation {
                    done(this, result, cx);
                    cx.notify();
                }
            });
        }));
    }

    /// `projects.listEntries` for one folder (`""` is the workspace).
    pub fn list(&mut self, dir: &str, cx: &mut Context<Self>) {
        let Some(cwd) = self.cwd.clone() else {
            return;
        };
        if !self.loading.insert(dir.to_owned()) {
            return;
        }
        let dir = dir.to_owned();
        let payload = json!({"cwd": cwd, "directoryPath": dir});
        self.call(
            "projects.listEntries",
            payload,
            cx,
            move |this, result, cx| {
                this.loading.remove(&dir);
                match result {
                    Ok(value) => {
                        let entries = value["entries"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Entry::from_json)
                            .collect();
                        this.listings.set(&dir, entries);
                        if dir.is_empty() {
                            this.list_error = None;
                        }
                        this.after_listing(&dir, cx);
                    }
                    Err(error) if dir.is_empty() => this.list_error = Some(error_message(&error)),
                    // A folder that no longer lists closes (`requested` drops it).
                    Err(_) => {
                        this.expanded.remove(&dir);
                    }
                }
            },
        );
    }

    /// A listed folder: its only-child folder opens with it, expand-all reaches its children,
    /// and a pending reveal continues.
    fn after_listing(&mut self, dir: &str, cx: &mut Context<Self>) {
        if let Some([only]) = self.listings.children.get(dir).map(Vec::as_slice)
            && only.dir
            && !only.ignored
            && self.expanded.contains(dir)
            && !self.expanded.contains(&only.path)
        {
            let path = only.path.clone();
            self.expanded.insert(path.clone());
            self.list(&path, cx);
        }
        if self.expand_all {
            let children: Vec<String> = self.listings.children[dir]
                .iter()
                .filter(|e| e.dir && !e.ignored)
                .map(|e| e.path.clone())
                .collect();
            for child in children {
                if self.expanded.insert(child.clone()) {
                    self.list(&child, cx);
                }
            }
        }
        if let Some(path) = self.target.path.clone()
            && (path == dir || path.starts_with(&format!("{dir}/")) || dir.is_empty())
        {
            self.reveal(&path, cx);
        }
    }

    /// Opens a path's folders and selects it (`loadFileAncestors` + the reveal effect).
    fn reveal(&mut self, path: &str, cx: &mut Context<Self>) {
        let mut ancestor = String::new();
        for segment in path
            .split('/')
            .collect::<Vec<_>>()
            .split_last()
            .map_or(&[][..], |(_, rest)| rest)
        {
            if !ancestor.is_empty() {
                ancestor.push('/');
            }
            ancestor.push_str(segment);
            if self.expanded.insert(ancestor.clone()) || !self.listings.is_listed(&ancestor) {
                self.list(&ancestor, cx);
            }
        }
        if self.selected.as_deref() != Some(path) {
            self.selected = Some(path.to_owned());
            self.cursor = Some(path.to_owned());
            if let Some(index) = self.rows().iter().position(|row| row.path == path) {
                self.tree_scroll
                    .scroll_to_item(index, gpui_kit::ScrollStrategy::Center);
            }
        }
    }

    /// The tree's visible rows: the search's matches while it has an answer, else the open
    /// folders.
    pub fn rows(&self) -> Vec<Row> {
        self.search_view()
            .map(|(rows, _)| rows)
            .unwrap_or_else(|| self.listings.rows(&self.expanded))
    }

    /// The search's rows and first match: the listed tree, plus the server's answer once in.
    fn search_view(&self) -> Option<(Vec<Row>, String)> {
        let query = self.query.trim();
        if query.is_empty() {
            return None;
        }
        let extra = match &self.search_result {
            Some((answered, entries, _)) if answered == query && !self.search_pending => {
                entries.as_slice()
            }
            _ => &[],
        };
        model::search_rows(&self.listings, extra, query)
    }

    /// `hasNoSearchMatches`: a query that matches nothing hides the tree.
    pub fn no_matches(&self) -> bool {
        self.searching() && self.search_view().is_none()
    }

    /// A search moves the tree's focus to its first match.
    fn focus_first_match(&mut self) {
        if let Some((_, first)) = self.search_view() {
            self.cursor = Some(first);
        }
    }

    pub fn searching(&self) -> bool {
        !self.query.trim().is_empty()
    }

    fn run_search(&mut self, cx: &mut Context<Self>) {
        let query: String = self.query.trim().chars().take(256).collect();
        if query.is_empty() {
            self.search_result = None;
            self.search_pending = false;
            return;
        }
        let Some(cwd) = self.cwd.clone() else {
            return;
        };
        self.search_pending = true;
        let payload = json!({"cwd": cwd, "query": query, "limit": SEARCH_LIMIT});
        self.call(
            "projects.searchEntries",
            payload,
            cx,
            move |this, result, _| {
                if this.query.trim() != query {
                    return;
                }
                this.search_pending = false;
                match result {
                    Ok(value) => {
                        let entries = value["entries"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Entry::from_json)
                            .collect();
                        let truncated = value["truncated"].as_bool().unwrap_or(false);
                        this.search_result = Some((query, entries, truncated));
                        this.focus_first_match();
                    }
                    Err(error) => this.list_error = Some(error_message(&error)),
                }
            },
        );
    }

    pub fn clear_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.query.clear();
        self.search_result = None;
        self.search_pending = false;
        cx.notify();
    }

    /// A folder row: open or close it.
    pub fn toggle_folder(&mut self, path: &str, cx: &mut Context<Self>) {
        if self.expanded.remove(path) {
            self.expand_all = false;
        } else {
            self.expanded.insert(path.to_owned());
            self.list(path, cx);
        }
        self.save_expanded(cx);
        cx.notify();
    }

    /// `toggleAllDirectories`.
    pub fn toggle_all(&mut self, cx: &mut Context<Self>) {
        if self.all_expanded() {
            self.expand_all = false;
            self.expanded.clear();
        } else {
            self.expand_all = true;
            for dir in self.listings.expandable() {
                if self.expanded.insert(dir.clone()) || !self.listings.is_listed(&dir) {
                    self.list(&dir, cx);
                }
            }
        }
        self.save_expanded(cx);
        cx.notify();
    }

    /// `collapsesAll`: expand-all is on, or every listed folder is open.
    pub fn all_expanded(&self) -> bool {
        self.expand_all
            || self
                .listings
                .expandable()
                .iter()
                .all(|dir| self.expanded.contains(dir))
                && !self.listings.expandable().is_empty()
    }

    /// `handleRefresh`: the listed folders, the search and the shown file read again.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.refresh_tree(cx);
        if self.searching() {
            self.run_search(cx);
        }
        self.load_file(cx);
        cx.notify();
    }

    fn refresh_tree(&mut self, cx: &mut Context<Self>) {
        let mut dirs: Vec<String> = self.listings.children.keys().cloned().collect();
        dirs.sort();
        for dir in dirs {
            self.list(&dir, cx);
        }
        if !self.listings.is_listed("") {
            self.list("", cx);
        }
    }

    /// A row was activated: a folder toggles, a file opens (`preview` on a single click).
    pub fn activate(&mut self, row: &Row, kept: bool, cx: &mut Context<Self>) {
        self.cursor = Some(row.path.clone());
        if row.dir {
            self.selected = Some(row.path.clone());
            self.toggle_folder(&row.path, cx);
            return;
        }
        self.selected = Some(row.path.clone());
        cx.emit(FilesEvent::Open {
            path: row.path.clone(),
            kept,
        });
        cx.notify();
    }

    /// The tree's keys (`FileTreeView`'s handler).
    pub fn tree_key(&mut self, key: &str, cx: &mut Context<Self>) -> bool {
        let rows = self.rows();
        if rows.is_empty() {
            return false;
        }
        let index = self
            .cursor
            .as_ref()
            .and_then(|cursor| rows.iter().position(|row| &row.path == cursor));
        let row = index.map(|index| rows[index].clone());
        let next = match key {
            "down" => Some(index.map_or(0, |i| (i + 1).min(rows.len() - 1))),
            "up" => Some(index.map_or(0, |i| i.saturating_sub(1))),
            "home" => Some(0),
            "end" => Some(rows.len() - 1),
            "right" => match &row {
                Some(row) if row.dir && !row.expanded => {
                    self.toggle_folder(&row.path.clone(), cx);
                    index
                }
                _ => Some(index.map_or(0, |i| (i + 1).min(rows.len() - 1))),
            },
            "left" => match &row {
                Some(row) if row.dir && row.expanded => {
                    self.toggle_folder(&row.path.clone(), cx);
                    index
                }
                Some(row) => {
                    let depth = row.depth;
                    index
                        .and_then(|i| {
                            rows[..i]
                                .iter()
                                .rposition(|r| r.dir && r.depth + 1 == depth)
                        })
                        .or(index)
                }
                None => Some(0),
            },
            "enter" | "space" => {
                if let Some(row) = row {
                    self.activate(&row, false, cx);
                }
                return true;
            }
            _ => return false,
        };
        if let Some(next) = next {
            self.cursor = Some(rows[next].path.clone());
            self.tree_scroll
                .scroll_to_item(next, gpui_kit::ScrollStrategy::Top);
        }
        cx.notify();
        true
    }

    /// `projects.readFile` (or the image's bytes) for the shown path.
    fn load_file(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.target.path.clone() else {
            self.file = None;
            return;
        };
        let Some(cwd) = self.cwd.clone() else {
            return;
        };
        let reload = self.file.as_ref().is_some_and(|file| file.path == path);
        if !reload {
            self.file = Some(FileView {
                path: path.clone(),
                state: FileState::Loading,
            });
            self.active_line = 1;
            self.zoom = None;
            self.copied = false;
            self.scroll_x = 0.;
            self.code.reset(0);
        }
        if is_image(&path) {
            self.load_image(path, cwd, cx);
            return;
        }
        let payload = json!({"cwd": cwd, "relativePath": path});
        let requested = path.clone();
        self.call("projects.readFile", payload, cx, move |this, result, cx| {
            if this.file.as_ref().map(|f| f.path.as_str()) != Some(requested.as_str()) {
                return;
            }
            let state = match result {
                Ok(value) => {
                    // Highlighting a large file takes a while: it runs off the main thread.
                    let generation = this.generation;
                    let path = requested.clone();
                    let build = cx.background_spawn(async move { Text::new(&path, &value) });
                    this.tasks.retain(|task| !task.is_ready());
                    this.tasks.push(cx.spawn(async move |this, cx| {
                        let text = build.await;
                        let _ = this.update(cx, |this, cx| {
                            if this.generation != generation {
                                return;
                            }
                            let count = text.lines.len();
                            if this.code.item_count() != count {
                                this.code.reset(count);
                            }
                            this.set_file_state(&requested, FileState::Text(Arc::new(text)));
                            cx.notify();
                        });
                    }));
                    return;
                }
                Err(CallError::Failed(error)) if failure(&error) == Some("path_not_file") => {
                    FileState::Folder
                }
                Err(error) => {
                    let attempted = match &error {
                        CallError::Failed(error) => match error.as_ref() {
                            RpcError::Other(value) => value["resolvedPath"]
                                .as_str()
                                .or_else(|| value["operationPath"].as_str())
                                .map(str::to_owned),
                            _ => None,
                        },
                        _ => None,
                    };
                    FileState::Error {
                        message: read_error_message(&error),
                        attempted,
                    }
                }
            };
            this.set_file_state(&requested, state);
        });
    }

    /// `WorkspaceImagePreview`: a signed asset URL, then its bytes over HTTP.
    fn load_image(&mut self, path: String, cwd: String, cx: &mut Context<Self>) {
        let Some(thread) = (match &self.session.read(cx).selection {
            Selection::Thread(id) => Some(id.clone()),
            _ => None,
        }) else {
            self.set_file_state(&path, image_error());
            return;
        };
        let Some((base, token)) = self.session.read(cx).media().cloned() else {
            return;
        };
        let absolute = format!("{}/{path}", cwd.trim_end_matches('/'));
        let payload =
            json!({"resource": {"_tag": "media-file", "threadId": thread, "path": absolute}});
        let requested = path.clone();
        self.call("assets.createUrl", payload, cx, move |this, result, cx| {
            let Some(url) = result
                .ok()
                .and_then(|value| value["relativeUrl"].as_str().map(str::to_owned))
                .and_then(|url| base.join(&url).ok())
            else {
                this.set_file_state(&requested, image_error());
                return;
            };
            let format = image_format(&requested);
            let fetch = bridge::spawn(async move {
                let response = reqwest::Client::new()
                    .get(url)
                    .bearer_auth(token)
                    .send()
                    .await
                    .ok()?;
                if !response.status().is_success() {
                    return None;
                }
                let bytes = response.bytes().await.ok()?.to_vec();
                let (width, height) = image::ImageReader::new(std::io::Cursor::new(&bytes))
                    .with_guessed_format()
                    .ok()?
                    .into_dimensions()
                    .ok()?;
                Some((bytes, width, height))
            });
            let generation = this.generation;
            this.tasks.push(cx.spawn(async move |this, cx| {
                let fetched = fetch.await.flatten();
                let _ = this.update(cx, |this, cx| {
                    if this.generation != generation {
                        return;
                    }
                    let state = match (fetched, format) {
                        (Some((bytes, width, height)), Some(format)) => {
                            FileState::Image(Arc::new(Picture {
                                image: Arc::new(gpui_kit::Image::from_bytes(format, bytes)),
                                width,
                                height,
                            }))
                        }
                        _ => image_error(),
                    };
                    this.set_file_state(&requested, state);
                    cx.notify();
                });
            }));
        });
    }

    fn set_file_state(&mut self, path: &str, state: FileState) {
        if let Some(file) = self.file.as_mut().filter(|file| file.path == path) {
            file.state = state;
        }
    }

    pub fn toggle_explorer(&mut self, cx: &mut Context<Self>) {
        self.explorer_open = !self.explorer_open;
        crate::settings::store::set_client(
            vec![(EXPLORER_OPEN_KEY.into(), Value::Bool(self.explorer_open))],
            cx,
        );
        cx.notify();
    }

    /// The explorer's width within the row (`FileExplorerPane`'s measure).
    pub fn explorer_width(&self, row: f32) -> f32 {
        let max = (row - CONTENT_MIN).clamp(EXPLORER_MIN, EXPLORER_MAX);
        self.explorer_width.clamp(EXPLORER_MIN, max)
    }

    pub fn save_explorer_width(&mut self, width: f32, cx: &mut Context<Self>) {
        self.explorer_width = width.clamp(EXPLORER_MIN, EXPLORER_MAX);
        crate::settings::store::set_client(
            vec![(
                EXPLORER_WIDTH_KEY.into(),
                Value::from(self.explorer_width.round()),
            )],
            cx,
        );
    }

    pub fn word_wrap(&self, cx: &mut App) -> bool {
        self.wrap_override.unwrap_or_else(|| view::word_wrap(cx))
    }

    /// Copy contents: the check shows for a moment (`useCopyToClipboard`'s 2s).
    pub fn copy_contents(&mut self, cx: &mut Context<Self>) {
        let Some(FileView {
            state: FileState::Text(text),
            ..
        }) = &self.file
        else {
            return;
        };
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text.contents.clone()));
        self.copied = true;
        let generation = self.generation;
        self.tasks.push(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_secs(2))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.generation == generation {
                    this.copied = false;
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    pub fn copy_path(&self, path: &str, cx: &mut Context<Self>) {
        if let Some(absolute) = self.absolute(path) {
            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(absolute));
        }
    }

    /// Presses the header's open button when it shows; false when it doesn't.
    pub fn open_favorite(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(path) = self.target.path.clone() else {
            return false;
        };
        self.open_in_editor(&path, cx);
        true
    }

    pub fn open_in_editor(&self, path: &str, cx: &mut Context<Self>) {
        if let Some(absolute) = self.absolute(path) {
            self.session
                .update(cx, |session, cx| session.open_in_editor(absolute, cx));
        }
    }

    /// `FolderContentsMenu`: lists the crumb's folder.
    pub fn open_crumb_menu(&mut self, crumb: &str, cx: &mut Context<Self>) {
        if self
            .crumb_menu
            .as_ref()
            .is_some_and(|menu| menu.crumb == crumb)
        {
            self.crumb_menu = None;
            cx.notify();
            return;
        }
        self.crumb_menu = Some(CrumbMenu {
            crumb: crumb.to_owned(),
            dir: crumb.to_owned(),
            entries: None,
            highlight: None,
        });
        self.focus_crumb = true;
        self.load_crumb_dir(crumb.to_owned(), cx);
        cx.notify();
    }

    /// The folder "Back to …" opens: the shown folder's parent, while it stays inside the crumb.
    pub fn crumb_parent(&self) -> Option<String> {
        let menu = self.crumb_menu.as_ref()?;
        if menu.dir.is_empty() || menu.dir == menu.crumb {
            return None;
        }
        let parent = model::parent_of(&menu.dir).to_owned();
        (menu.crumb.is_empty()
            || parent == menu.crumb
            || parent.starts_with(&format!("{}/", menu.crumb)))
        .then_some(parent)
    }

    /// The menu's keys (`Menu`): arrows, Home/End, Enter/Space, Escape, and Left to go back.
    pub fn crumb_key(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(menu) = self.crumb_menu.as_mut() else {
            return false;
        };
        let entries: Vec<Entry> = match &menu.entries {
            Some(Ok(entries)) => entries.clone(),
            _ => Vec::new(),
        };
        let count = entries.len();
        match key {
            "down" | "up" | "home" | "end" if count > 0 => {
                menu.highlight = Some(match (key, menu.highlight) {
                    ("down", Some(at)) => (at + 1) % count,
                    ("up", Some(at)) => (at + count - 1) % count,
                    ("up" | "end", _) => count - 1,
                    _ => 0,
                });
            }
            "enter" | "space" => {
                let Some(entry) = menu.highlight.and_then(|at| entries.get(at)) else {
                    return true;
                };
                if entry.dir {
                    self.crumb_menu_dir(&entry.path, cx);
                } else {
                    self.open_path(&entry.path, cx);
                    window.focus(&self.code_focus, cx);
                }
            }
            "left" => {
                if let Some(parent) = self.crumb_parent() {
                    self.crumb_menu_dir(&parent, cx);
                }
            }
            "escape" | "tab" => {
                self.crumb_menu = None;
                window.focus(&self.code_focus, cx);
            }
            _ => return false,
        }
        cx.notify();
        true
    }

    pub fn crumb_menu_dir(&mut self, dir: &str, cx: &mut Context<Self>) {
        if let Some(menu) = self.crumb_menu.as_mut() {
            menu.dir = dir.to_owned();
            menu.entries = None;
            menu.highlight = None;
        }
        self.load_crumb_dir(dir.to_owned(), cx);
        cx.notify();
    }

    fn load_crumb_dir(&mut self, dir: String, cx: &mut Context<Self>) {
        if let Some(entries) = self.listings.children.get(&dir) {
            let entries = entries.clone();
            if let Some(menu) = self.crumb_menu.as_mut() {
                menu.entries = Some(Ok(entries));
            }
            return;
        }
        let Some(cwd) = self.cwd.clone() else {
            return;
        };
        let payload = json!({"cwd": cwd, "directoryPath": dir});
        self.call(
            "projects.listEntries",
            payload,
            cx,
            move |this, result, _| {
                let Some(menu) = this.crumb_menu.as_mut().filter(|menu| menu.dir == dir) else {
                    return;
                };
                menu.entries = Some(match result {
                    Ok(value) => {
                        let mut entries: Vec<Entry> = value["entries"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Entry::from_json)
                            .filter(|entry| model::parent_of(&entry.path) == dir)
                            .collect();
                        entries.sort_by(model::compare);
                        Ok(entries)
                    }
                    Err(error) => Err(error_message(&error)),
                });
            },
        );
    }

    /// `navigateToFolder`: a breadcrumb moves this tab up to a folder, keeping the trail.
    pub fn navigate(&mut self, path: &str, cx: &mut Context<Self>) {
        let current = self.target.path.clone().unwrap_or_default();
        let trail = self.target.trail.clone().unwrap_or(current);
        let keep_source = !matches!(
            self.file.as_ref().map(|f| &f.state),
            Some(FileState::Folder) | None
        );
        let trail = if trail == path || trail.starts_with(&format!("{path}/")) || path.is_empty() {
            trail
        } else {
            path.to_owned()
        };
        cx.emit(FilesEvent::Navigate {
            path: path.to_owned(),
            trail,
            keep_source,
        });
    }

    /// Opens a file from a breadcrumb menu (a kept tab, as `onOpenFile(path)`).
    pub fn open_path(&mut self, path: &str, cx: &mut Context<Self>) {
        self.crumb_menu = None;
        cx.emit(FilesEvent::Open {
            path: path.to_owned(),
            kept: true,
        });
    }

    pub fn add_to_chat(&self, path: &str, cx: &mut Context<Self>) {
        cx.emit(FilesEvent::AddToChat(crate::mentions::file_link(path)));
    }

    /// `useFileDownload`: the server's copy of the file, saved where the user picks.
    pub fn download(&mut self, path: &str, cx: &mut Context<Self>) {
        let (Some((cwd, _)), Some((base, token))) =
            (self.workspace(cx), self.session.read(cx).media().cloned())
        else {
            return;
        };
        let name = model::name_of(path).to_owned();
        let payload = json!({"resource": {
            "_tag": "draft-workspace-file",
            "cwd": cwd,
            "path": path,
            "disposition": "attachment",
        }});
        let failed = |cx: &mut App, message: &str| {
            crate::toast::show(
                crate::toast::Toast::new(crate::toast::Kind::Error, "Could not download file")
                    .description(message.to_owned()),
                cx,
            );
        };
        self.session.update(cx, |session, cx| {
            session.rpc("assets.createUrl", payload, cx, move |_, result, cx| {
                let Some(url) = result
                    .ok()
                    .and_then(|value| value["relativeUrl"].as_str().map(str::to_owned))
                    .and_then(|url| base.join(&url).ok())
                else {
                    failed(cx, "The file could not be loaded. Try again.");
                    return;
                };
                let fetch = bridge::spawn(async move {
                    let response = reqwest::Client::new()
                        .get(url)
                        .bearer_auth(token)
                        .send()
                        .await
                        .ok()?;
                    if !response.status().is_success() {
                        return None;
                    }
                    Some(response.bytes().await.ok()?.to_vec())
                });
                let downloads = std::env::var_os("HOME")
                    .map(|home| std::path::PathBuf::from(home).join("Downloads"))
                    .unwrap_or_default();
                let prompt = cx.prompt_for_new_path(&downloads, Some(&name));
                cx.spawn(async move |_, cx| {
                    let bytes = fetch.await.flatten();
                    let Ok(Ok(Some(target))) = prompt.await else {
                        return;
                    };
                    let saved = bytes.is_some_and(|bytes| std::fs::write(target, bytes).is_ok());
                    if !saved {
                        cx.update(|cx| failed(cx, "Please try again."));
                    }
                })
                .detach();
            });
        });
    }

    /// The tree's entry menu (`showEntryContextMenu`).
    pub fn open_row_menu(&mut self, row: Row, position: Point<Pixels>, cx: &mut Context<Self>) {
        use crate::context_menu::{Item, MenuState};
        let config = &self.session.read(cx).server_config;
        let file_manager = config["availableEditors"]
            .as_array()
            .is_some_and(|editors| editors.iter().any(|e| e == "file-manager"));
        let editors: Vec<Item> = config["availableEditors"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|editor| {
                let action = OPEN_WITH
                    .iter()
                    .find(|action| Some(&action["editor:".len()..]) == editor.as_str())?;
                Some(Item::new(
                    *action,
                    crate::editors::label(&action["editor:".len()..]),
                ))
            })
            .collect();
        let mut items = Vec::new();
        if file_manager {
            items.push(Item::new("open", "Open").icon("pencil"));
            if config["shellRevealInFileManager"] == true {
                let label = match config["shellRevealInFileManagerKind"].as_str() {
                    Some("finder") => "Reveal in Finder",
                    Some("file-explorer") => "Reveal in File Explorer",
                    Some(_) => "Reveal in Files",
                    None => match config["environment"]["platform"]["os"].as_str() {
                        Some("darwin") => "Reveal in Finder",
                        Some("windows") => "Reveal in File Explorer",
                        _ => "Reveal in Files",
                    },
                };
                items.push(Item::new("reveal-in-folder", label).icon("folder-tree"));
            }
        }
        if !editors.is_empty() {
            items.push(Item::new("open-with", "Open with").submenu(editors));
        }
        if !row.dir {
            items.push(Item::new("download", "Download"));
        }
        items.push(Item::new("copy-path", "Copy path"));
        items.push(Item::new("copy-mention", "Copy mention"));
        items.push(Item::new("add-to-chat", "Add to chat"));
        self.cursor = Some(row.path.clone());
        self.row_menu = Some((MenuState::new(items, position), row));
        cx.notify();
    }

    /// A key for the open row menu; false when no menu is open.
    pub fn row_menu_key(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        use crate::context_menu::KeyOutcome;
        let Some((menu, _)) = self.row_menu.as_mut() else {
            return false;
        };
        match menu.key(key) {
            KeyOutcome::Pick(id) => self.run_row_menu(&id, window, cx),
            KeyOutcome::Dismiss => self.row_menu = None,
            KeyOutcome::Moved | KeyOutcome::Ignored => {}
        }
        cx.notify();
        true
    }

    pub fn run_row_menu(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some((_, row)) = self.row_menu.take() else {
            return;
        };
        window.focus(&self.focus, cx);
        match id {
            "open" | "reveal-in-folder" => {
                if let Some(absolute) = self.absolute(&row.path) {
                    let mut payload =
                        serde_json::json!({"cwd": absolute, "editor": "file-manager"});
                    if id == "reveal-in-folder" {
                        payload["reveal"] = true.into();
                    }
                    let title = if id == "open" {
                        "Could not open file"
                    } else {
                        "Unable to reveal file"
                    };
                    self.session.update(cx, |session, cx| {
                        session.rpc("shell.openInEditor", payload, cx, move |_, result, cx| {
                            if result.is_err() {
                                crate::toast::show(
                                    crate::toast::Toast::new(crate::toast::Kind::Error, title)
                                        .description(absolute),
                                    cx,
                                );
                            }
                        });
                    });
                }
            }
            editor if editor.starts_with("editor:") => {
                if let Some(absolute) = self.absolute(&row.path) {
                    let editor = &editor["editor:".len()..];
                    let title = format!("Could not open in {}", crate::editors::label(editor));
                    let payload = serde_json::json!({ "cwd": absolute, "editor": editor });
                    self.session.update(cx, |session, cx| {
                        session.rpc("shell.openInEditor", payload, cx, move |_, result, cx| {
                            if result.is_err() {
                                crate::toast::show(
                                    crate::toast::Toast::new(crate::toast::Kind::Error, title)
                                        .description(absolute),
                                    cx,
                                );
                            }
                        });
                    });
                }
            }
            "download" => self.download(&row.path, cx),
            "copy-path" => self.copy_path(&row.path, cx),
            "copy-mention" => cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(
                crate::mentions::file_link(&row.path),
            )),
            "add-to-chat" => self.add_to_chat(&row.path, cx),
            _ => {}
        }
        cx.notify();
    }

    /// The debug automation hook's `files-do` verbs, through the same handlers as the UI.
    #[cfg(automation)]
    pub fn automate(
        &mut self,
        verb: &str,
        arg: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        match verb {
            "click" => {
                let row = self
                    .rows()
                    .into_iter()
                    .find(|row| row.path == arg)
                    .ok_or("no such row")?;
                self.focus.focus(window, cx);
                self.focus_code = !row.dir && !is_image(&row.path);
                self.activate(&row, false, cx);
            }
            "key" => {
                self.focus.focus(window, cx);
                if !self.row_menu_key(arg, window, cx) {
                    self.tree_key(arg, cx);
                }
            }
            "search" => {
                self.search
                    .update(cx, |input, cx| input.set_value(arg.to_owned(), window, cx));
                self.query = arg.to_owned();
                self.run_search(cx);
                self.focus_first_match();
                self.search.update(cx, |input, cx| input.focus(window, cx));
            }
            "explorer" => self.toggle_explorer(cx),
            "toggle-all" => self.toggle_all(cx),
            "collapse" => {
                self.expand_all = false;
                self.expanded.clear();
                self.cursor = None;
                self.selected = None;
                self.save_expanded(cx);
            }
            "wrap" => self.wrap_override = Some(arg != "off"),
            "crumb" => self.open_crumb_menu(arg, cx),
            "refresh" => self.refresh(cx),
            // `menu PATH [ID|-] [X,Y]`: the row's menu (at X,Y, else the window's middle),
            // picking ID if given.
            "menu" => {
                let mut words = arg.split_whitespace();
                let path = words.next().unwrap_or_default();
                let id = words.next().unwrap_or_default();
                let at = words.next().and_then(|at| {
                    let (x, y) = at.split_once(',')?;
                    Some(Point::new(px(x.parse().ok()?), px(y.parse().ok()?)))
                });
                let row = self
                    .rows()
                    .into_iter()
                    .find(|row| row.path == path)
                    .ok_or("no such row")?;
                let middle = window.viewport_size().map(|side| side / 2.);
                let at = at.unwrap_or(Point::new(middle.width, middle.height));
                self.open_row_menu(row, at, cx);
                let picked = self.row_menu.as_ref().and_then(|(menu, _)| {
                    menu.items
                        .iter()
                        .flat_map(|item| std::iter::once(item).chain(&item.children))
                        .find(|item| item.id == id)
                        .map(|item| item.id.clone())
                });
                if let Some(id) = picked {
                    self.run_row_menu(&id, window, cx);
                }
            }
            _ => return Err(format!("unknown files verb {verb}")),
        }
        cx.notify();
        Ok(())
    }
}

impl Text {
    pub(crate) fn new(path: &str, value: &Value) -> Self {
        let contents = value["contents"].as_str().unwrap_or_default().to_owned();
        let mut lines: Vec<String> = contents.split('\n').map(str::to_owned).collect();
        for line in &mut lines {
            if line.ends_with('\r') {
                line.pop();
            }
        }
        // Pierre's editor shows the empty line after a final newline.
        let names = crate::highlight::syntax_for_path(path)
            .map(|syntax| crate::diff::view::line_names(syntax, &lines))
            .unwrap_or_default();
        Self {
            lines,
            names,
            contents,
            truncated: value["truncated"].as_bool().unwrap_or(false),
        }
    }
}

fn failure(error: &RpcError) -> Option<&str> {
    match error {
        RpcError::Other(value) => value["failure"].as_str(),
        _ => None,
    }
}

fn error_message(error: &CallError) -> String {
    match error {
        CallError::Failed(error) => error.message().unwrap_or("An error occurred.").to_owned(),
        other => other.to_string(),
    }
}

/// `filePreviewReadErrorMessage`.
fn read_error_message(error: &CallError) -> String {
    let CallError::Failed(failed) = error else {
        return error_message(error);
    };
    match failure(failed) {
        Some("binary_file") => "The file is binary and cannot be displayed as text.".into(),
        Some("workspace_path_outside_root") => {
            "The requested path is outside the workspace.".into()
        }
        Some("resolved_path_outside_root") => {
            "The path resolves to a location outside the workspace.".into()
        }
        Some("operation_failed") => {
            let root = matches!(failed.as_ref(), RpcError::Other(value) if value["operation"] == "realpath-workspace-root");
            if root {
                "The workspace folder could not be accessed.".into()
            } else {
                "The file could not be accessed or read. It may be missing or inaccessible.".into()
            }
        }
        _ => error_message(error),
    }
}

fn image_error() -> FileState {
    FileState::Error {
        message: "Unable to load workspace image.".into(),
        attempted: None,
    }
}

/// `isWorkspaceImagePreviewPath` for the formats GPUI decodes.
pub fn is_image(path: &str) -> bool {
    image_format(path).is_some()
}

fn image_format(path: &str) -> Option<gpui_kit::ImageFormat> {
    use gpui_kit::ImageFormat;
    let extension = path.rsplit('.').next()?.to_ascii_lowercase();
    Some(match extension.as_str() {
        "png" => ImageFormat::Png,
        "jpg" | "jpeg" => ImageFormat::Jpeg,
        "gif" => ImageFormat::Gif,
        "webp" => ImageFormat::Webp,
        "bmp" => ImageFormat::Bmp,
        _ => return None,
    })
}
