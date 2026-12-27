//! The right panel's Diff surface (`DiffPanel.tsx`): a thread's Git changes (branch, uncommitted,
//! a commit) or a turn's checkpoint diff, in Pierre's code view (`@pierre/diffs`), with the scope
//! menu, the base ref picker, layout and wrap toggles, hidden test files and the file tree.
//!
//! Git scopes load like the web: a metadata-only preview lists the files with their counts, the
//! first four patches load at once and the rest as they are expanded or scrolled near. Nothing
//! polls: the diff refreshes when the panel shows (at most every 10s), when a turn captures a
//! checkpoint, and on Refresh.

pub mod header;
pub mod patch;
mod tool_call;
mod tree;
pub mod view;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use gpui_kit::component::input::InputState;
use gpui_kit::{
    AnyElement, App, AppContext, Context, Entity, FocusHandle, Focusable, FontWeight,
    InteractiveElement, IntoElement, ListAlignment, ListOffset, ListState, ParentElement, Render,
    SharedString, StatefulInteractiveElement, Styled, Subscription, Task, Window, div, px,
};
use serde_json::{Value, json};

use crate::bridge;
use crate::i18n::t;
use crate::prefs::dp;
use crate::session::{Selection, Session, ThreadModel};
use crate::ui::theme;
use patch::{Change, FileDiff, Row};

/// `INITIAL_FILE_COUNT`: patches that load with the file list.
const INITIAL_FILES: usize = 4;
/// `LIVE_REFRESH_MIN_INTERVAL_MS`.
const REFRESH_FLOOR_MS: i64 = 10_000;

/// Opens the Diff surface on one file edit (`onOpenToolDiff`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenToolDiff {
    pub thread: String,
    pub item: String,
}

impl gpui_kit::EventEmitter<OpenToolDiff> for Session {}

/// `DiffPanelSelection`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Choice {
    Branch,
    Unstaged,
    LatestTurn,
    Turn(String),
    Commit(String),
    ToolCall(OpenToolDiff),
}

/// `DiffPanelDefaultScope`: what a thread without a choice of its own shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DefaultScope {
    Branch,
    Unstaged,
    LatestTurn,
}

/// A checkpoint the scope menu lists (`ThreadCheckpointSummary`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Turn {
    pub run: String,
    pub count: i64,
    pub completed: String,
}

/// What the panel shows once the choice meets the thread's turns (`diffSelection`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resolved {
    Git {
        kind: GitKind,
        base: Option<String>,
        sha: Option<String>,
    },
    Turn {
        run: String,
        count: i64,
        latest: bool,
    },
    ToolCall(OpenToolDiff),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GitKind {
    Branch,
    Unstaged,
    Commit,
}

/// The selected Git source of a preview (`ReviewDiffPreviewSource`).
#[derive(Clone, Debug, Default)]
pub struct Source {
    pub kind: String,
    pub id: String,
    pub base_ref: Option<String>,
    pub head_ref: Option<String>,
    pub merge_base: Option<String>,
    pub commit_subject: Option<String>,
}

/// One file of the shown diff.
#[derive(Clone)]
pub struct Entry {
    /// `[previousPath ?? path, path]:occurrence`, stable across refreshes.
    pub key: String,
    pub path: String,
    pub prev_path: Option<String>,
    pub change: Change,
    /// The preview's counts (lazy Git scopes).
    pub stat: Option<(usize, usize)>,
    pub change_type: Option<String>,
    pub diff: Option<Arc<FileDiff>>,
    pub requested: bool,
    pub error: bool,
    /// The file's own patch was cut at the size limit.
    pub truncated: bool,
    pub highlight: Option<Arc<view::FileHighlight>>,
    /// Both versions of the file, once a separator asked to reveal unchanged lines.
    pub contents: Option<Arc<Contents>>,
    /// Highlight names of each line of the new version, for revealed lines.
    pub contents_highlight: Option<Arc<Vec<view::LineNames>>>,
}

/// A file's new version by line (`review.getDiffFileContents`); revealed lines are unchanged, so
/// the new side holds them all.
pub struct Contents {
    pub new: Vec<String>,
}

/// Which end of a hidden range a separator reveals (`expandHunk` directions).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reveal {
    /// Below the previous hunk.
    Top,
    /// Above the next hunk.
    Bottom,
    Both,
}

/// Per hidden range of a file, the lines revealed at its top and bottom.
type Revealed = HashMap<usize, (u32, u32)>;

/// `expansionLineCount`: lines one click reveals.
pub const EXPANSION_LINES: u32 = 100;

/// The unchanged lines between hunks: new-side lines `start..end` (end unknown after the last
/// hunk until the contents load) and the old side's offset from them.
#[derive(Clone, Copy, Debug)]
pub struct GapRange {
    pub start: u32,
    pub end: Option<u32>,
    pub delta: i64,
}

/// The hidden range before hunk `gap` (`gap == hunks.len()`: after the last).
pub fn gap_range(diff: &FileDiff, gap: usize, new_len: Option<usize>) -> GapRange {
    let first = |hunk: &patch::Hunk| {
        let new = if hunk.new_count == 0 {
            hunk.new_start + 1
        } else {
            hunk.new_start
        };
        let old = if hunk.old_count == 0 {
            hunk.old_start + 1
        } else {
            hunk.old_start
        };
        (new.max(1), old.max(1))
    };
    let end_of = |hunk: &patch::Hunk| {
        let (new, old) = first(hunk);
        (new + hunk.new_count, old + hunk.old_count)
    };
    let start = match gap.checked_sub(1).and_then(|prev| diff.hunks.get(prev)) {
        Some(prev) => end_of(prev),
        None => (1, 1),
    };
    match diff.hunks.get(gap) {
        Some(next) => {
            let (new, old) = first(next);
            GapRange {
                start: start.0,
                end: Some(new.max(start.0)),
                delta: i64::from(old) - i64::from(new),
            }
        }
        None => GapRange {
            start: start.0,
            end: new_len.map(|len| (len as u32 + 1).max(start.0)),
            delta: i64::from(start.1) - i64::from(start.0),
        },
    }
}

impl Entry {
    pub fn pending(&self) -> bool {
        self.diff.is_none()
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Status {
    Loading,
    Ready,
    Failed(SharedString),
}

/// The loaded diff of one selection.
struct Loaded {
    key: String,
    status: Status,
    cwd: String,
    source: Option<Source>,
    entries: Vec<Entry>,
    lazy: bool,
    /// A turn's patch ended at the size limit (`CHECKPOINT_DIFF_TRUNCATED_MARKER`).
    truncated: bool,
    /// The selection resolved to an empty patch.
    empty: bool,
    /// A tool call's recorded text when it has no patch, and how many files it says it changed.
    content: Vec<(&'static str, String)>,
    recorded: usize,
    loaded_at: i64,
    generation: u64,
}

/// The menus and pickers of the header row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Menu {
    Scope,
    Turns,
    Commits,
    Base,
}

#[derive(Clone, Debug, Default)]
pub struct Commits {
    pub list: Vec<(String, String, String)>,
    pub truncated: bool,
    pub error: Option<String>,
    pub loaded: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Refs {
    pub local: Vec<Value>,
    pub remote: Vec<Value>,
    pub loaded: bool,
}

/// One thread's saved choice (`byThreadKey`) and remembered base ref.
#[derive(Clone, Debug, Default)]
struct ThreadChoice {
    choice: Option<Choice>,
    base: Option<String>,
}

pub struct DiffPanel {
    session: Entity<Session>,
    model: Entity<ThreadModel>,
    visible: bool,
    focus: FocusHandle,
    choices: HashMap<String, ThreadChoice>,
    default_scope: DefaultScope,
    /// The toolbar's whitespace toggle (`useDiffPanelSessionStore.ignoreWhitespace`).
    whitespace: Option<bool>,
    /// The toolbar's wrap toggle (`wordWrapOverride`).
    wrap: Option<bool>,
    /// Per scope, the files folded or unfolded by hand (`collapsedFileKeysByScopeKey`).
    folds: HashMap<String, HashMap<String, bool>>,
    loaded: Option<Loaded>,
    generation: u64,
    /// The file to scroll to once the chosen turn's diff is here.
    awaited: Option<String>,
    turns: Vec<Turn>,
    checkpoints_seen: usize,
    pub menu: Option<Menu>,
    pub over_trigger: bool,
    pub menu_highlight: Option<usize>,
    /// The open Turn or Commits submenu's keyboard highlight.
    pub sub_highlight: Option<usize>,
    /// The scope menu takes the keys while open (`Menu` focuses its popup).
    pub menu_focus: FocusHandle,
    pub focus_menu: bool,
    /// The scope trigger's left edge in the window, for which side a submenu opens on.
    pub scope_left: std::rc::Rc<std::cell::Cell<f32>>,
    pub commits: Commits,
    pub refs: Refs,
    pub ref_query: Entity<InputState>,
    list: ListState,
    rows: Vec<view::Item>,
    /// Horizontal scroll of each file's code when lines don't wrap.
    pub scroll_x: HashMap<String, f32>,
    /// Per scope and file, the lines revealed at the top and bottom of each hidden range.
    expansions: HashMap<String, HashMap<String, Revealed>>,
    /// A reveal waiting for its file's contents.
    pending_reveals: HashMap<String, (usize, Reveal)>,
    pub hovered_file: Option<usize>,
    tree_folds: HashSet<String>,
    /// A pull request's Code tab (`PullRequestCodeTab`): the patch from
    /// `/api/pull-requests/diff` instead of the thread's turns or Git scopes.
    pub pull_request: Option<Value>,
    selected_tree_path: Option<String>,
    tasks: Vec<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for DiffPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// `Intl.Collator(numeric)` order by path, like `sortedReviewFiles`.
fn sort_paths<T>(items: &mut [T], path: impl Fn(&T) -> &str) {
    items.sort_by(|a, b| patch::natural_cmp(path(a), path(b)));
}

fn change_of(change_type: Option<&str>, prev: Option<&str>) -> Change {
    match change_type {
        Some("new") => Change::Added,
        Some("deleted") => Change::Deleted,
        Some("rename-pure" | "rename-changed") => Change::Renamed,
        Some(_) => Change::Modified,
        None if prev.is_some() => Change::Renamed,
        None => Change::Modified,
    }
}

impl DiffPanel {
    pub fn new(session: Entity<Session>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let model = session.read(cx).thread.clone();
        let ref_query = cx.new(|cx| InputState::new(window, cx).placeholder(t("Search refs...")));
        let subscriptions = vec![
            cx.observe(&model, |this, _, cx| this.on_thread_changed(cx)),
            cx.observe(&session, |this, _, cx| {
                if this.visible {
                    this.reload_if_needed(cx);
                }
            }),
            cx.subscribe(
                &ref_query,
                |this, _, event: &gpui_kit::component::input::InputEvent, cx| {
                    if matches!(event, gpui_kit::component::input::InputEvent::Change) {
                        this.load_refs(cx);
                    }
                },
            ),
        ];
        Self {
            session,
            model,
            visible: false,
            focus: cx.focus_handle(),
            choices: HashMap::new(),
            default_scope: DefaultScope::Branch,
            whitespace: None,
            wrap: None,
            folds: HashMap::new(),
            loaded: None,
            generation: 0,
            awaited: None,
            turns: Vec::new(),
            checkpoints_seen: 0,
            menu: None,
            over_trigger: false,
            menu_highlight: None,
            sub_highlight: None,
            menu_focus: cx.focus_handle(),
            focus_menu: false,
            scope_left: std::rc::Rc::default(),
            commits: Commits::default(),
            refs: Refs::default(),
            ref_query,
            list: ListState::new(0, ListAlignment::Top, dp(600.)),
            rows: Vec::new(),
            scroll_x: HashMap::new(),
            expansions: HashMap::new(),
            pending_reveals: HashMap::new(),
            hovered_file: None,
            tree_folds: HashSet::new(),
            pull_request: None,
            selected_tree_path: None,
            tasks: Vec::new(),
            _subscriptions: subscriptions,
        }
    }

    pub fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.visible == visible {
            return;
        }
        self.visible = visible;
        if visible {
            self.refresh_turns(cx);
            // Showing revalidates (`refreshOnShow`), at most once per floor.
            let stale = self.loaded.as_ref().is_some_and(|loaded| {
                crate::time::now_ms() - loaded.loaded_at >= REFRESH_FLOOR_MS
                    && loaded.status != Status::Loading
            });
            if stale {
                self.refresh(cx);
            } else {
                self.reload_if_needed(cx);
            }
        } else {
            self.menu = None;
        }
        cx.notify();
    }

    // ----- what is shown ---------------------------------------------------------------------

    fn thread_key(&self, cx: &App) -> Option<String> {
        if let Some(reference) = &self.pull_request {
            return Some(format!("pr:{reference}"));
        }
        self.session.read(cx).surface_thread_id()
    }

    fn thread_id(&self, cx: &App) -> Option<String> {
        match &self.session.read(cx).selection {
            Selection::Thread(id) => Some(id.clone()),
            _ => None,
        }
    }

    /// `activeCwd`: the thread's worktree, else its project's folder.
    pub fn cwd(&self, cx: &App) -> Option<String> {
        self.session.read(cx).workspace_folder()
    }

    fn ignore_whitespace(&self, cx: &mut App) -> bool {
        self.whitespace.unwrap_or_else(|| {
            crate::settings::store::client_value("diffIgnoreWhitespace", cx)
                .as_bool()
                .unwrap_or(true)
        })
    }

    pub fn word_wrap(&self, cx: &mut App) -> bool {
        self.wrap.unwrap_or_else(|| {
            crate::settings::store::client_value("wordWrap", cx)
                .as_bool()
                .unwrap_or(true)
        })
    }

    pub fn split(&self, cx: &mut App) -> bool {
        crate::settings::store::client_value("diffLayout", cx).as_str() == Some("split")
    }

    fn files_collapsed_default(&self, cx: &mut App) -> bool {
        if matches!(self.choice(cx), Choice::ToolCall(_)) && self.pull_request.is_none() {
            return false;
        }
        crate::settings::store::client_value("diffFilesCollapsed", cx)
            .as_bool()
            .unwrap_or(true)
    }

    pub fn tree_open(&self, cx: &mut App) -> bool {
        crate::settings::store::client_value("diffFileTreeOpen", cx)
            .as_bool()
            .unwrap_or(false)
    }

    pub fn hide_tests(&self, cx: &mut App) -> bool {
        crate::settings::store::client_value("diffHideTestFiles", cx)
            .as_bool()
            .unwrap_or(false)
    }

    pub fn turns(&self) -> &[Turn] {
        &self.turns
    }

    fn thread_choice(&self, cx: &App) -> ThreadChoice {
        self.thread_key(cx)
            .and_then(|key| self.choices.get(&key).cloned())
            .unwrap_or_default()
    }

    /// The stored choice, or the default scope's.
    pub fn choice(&self, cx: &App) -> Choice {
        self.thread_choice(cx)
            .choice
            .unwrap_or_else(|| self.default_choice())
    }

    fn default_choice(&self) -> Choice {
        match self.default_scope {
            DefaultScope::Branch => Choice::Branch,
            DefaultScope::Unstaged => Choice::Unstaged,
            DefaultScope::LatestTurn => Choice::LatestTurn,
        }
    }

    /// `diffSelection` and `selectedTurn`.
    pub fn resolved(&self, cx: &App) -> Resolved {
        if self.pull_request.is_some() {
            return Resolved::Turn {
                run: "pull-request".into(),
                count: 0,
                latest: false,
            };
        }
        let remembered = self.thread_choice(cx).base;
        let latest = self.turns.first();
        let turn = |turn: &Turn| Resolved::Turn {
            run: turn.run.clone(),
            count: turn.count,
            latest: latest.is_some_and(|latest| latest.run == turn.run),
        };
        match self.choice(cx) {
            Choice::LatestTurn => match latest {
                Some(latest) => turn(latest),
                None => Resolved::Git {
                    kind: GitKind::Branch,
                    base: remembered,
                    sha: None,
                },
            },
            Choice::Turn(run) => match self.turns.iter().find(|t| t.run == run).or(latest) {
                Some(found) => turn(found),
                None => Resolved::Git {
                    kind: GitKind::Branch,
                    base: remembered,
                    sha: None,
                },
            },
            Choice::Branch => Resolved::Git {
                kind: GitKind::Branch,
                base: remembered,
                sha: None,
            },
            Choice::Unstaged => Resolved::Git {
                kind: GitKind::Unstaged,
                base: None,
                sha: None,
            },
            Choice::Commit(sha) => Resolved::Git {
                kind: GitKind::Commit,
                base: remembered,
                sha: Some(sha),
            },
            Choice::ToolCall(call) => Resolved::ToolCall(call),
        }
    }

    /// The scope a loaded diff belongs to (`collapseScopeKey` plus what the request read).
    fn load_key(&self, cx: &mut App) -> Option<String> {
        if let Some(reference) = &self.pull_request {
            return Some(format!("pr:{reference}"));
        }
        let thread = self.thread_key(cx)?;
        let cwd = self.cwd(cx)?;
        let whitespace = self.ignore_whitespace(cx);
        let resolved = self.resolved(cx);
        // An edit that was running when it was read is read again once it ends.
        let revision = match &resolved {
            Resolved::ToolCall(call) => self.revision(call, cx),
            _ => String::new(),
        };
        Some(format!(
            "{thread}\u{1}{cwd}\u{1}{resolved:?}\u{1}{whitespace}\u{1}{revision}"
        ))
    }

    fn revision(&self, call: &OpenToolDiff, cx: &App) -> String {
        let model = self.model.read(cx);
        let row = model
            .detail
            .iter()
            .flat_map(|detail| &detail.rows)
            .find(|row| {
                row.source_item_id.as_str() == call.item
                    && row.source_thread_id.as_str() == call.thread
            });
        row.map(|row| crate::work_log::revision(&row.item).to_owned())
            .unwrap_or_default()
    }

    /// `reviewSectionId` within the thread: the folds of one scope.
    fn fold_scope(&self, cx: &App) -> String {
        let thread = self.thread_key(cx).unwrap_or_default();
        let section = match self.resolved(cx) {
            Resolved::Turn { run, .. } => format!("turn:{run}"),
            Resolved::Git {
                kind: GitKind::Commit,
                sha,
                ..
            } => format!("commit:{}", sha.unwrap_or_default()),
            Resolved::Git {
                kind: GitKind::Unstaged,
                ..
            } => "unstaged".into(),
            Resolved::Git { .. } => "branch".into(),
            Resolved::ToolCall(call) => format!("tool-call:{}:{}", call.thread, call.item),
        };
        format!("{thread}:{section}")
    }

    // ----- turns -----------------------------------------------------------------------------

    /// `deriveThreadCheckpointSummaries`, newest first.
    fn refresh_turns(&mut self, cx: &mut Context<Self>) -> bool {
        let model = self.model.read(cx);
        let same_thread = model.thread_id.as_deref() == self.thread_id(cx).as_deref();
        let checkpoints: &[Value] = match (&model.detail, same_thread) {
            (Some(detail), true) => &detail.checkpoints,
            _ => &[],
        };
        let mut turns: Vec<Turn> = checkpoints
            .iter()
            .filter(|checkpoint| checkpoint["status"].as_str() != Some("stale"))
            .filter_map(|checkpoint| {
                Some(Turn {
                    run: checkpoint["runId"].as_str()?.to_owned(),
                    count: checkpoint["appRunOrdinal"].as_i64()?,
                    completed: checkpoint["capturedAt"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                })
            })
            .collect();
        turns.sort_by(|a, b| {
            b.count
                .cmp(&a.count)
                .then_with(|| b.completed.cmp(&a.completed))
        });
        let count = checkpoints.len();
        let grew = count > self.checkpoints_seen && self.checkpoints_seen > 0;
        self.checkpoints_seen = count;
        let changed = turns != self.turns;
        self.turns = turns;
        changed || grew
    }

    fn on_thread_changed(&mut self, cx: &mut Context<Self>) {
        let previous = self.checkpoints_seen;
        let changed = self.refresh_turns(cx);
        if self.visible && matches!(self.choice(cx), Choice::ToolCall(_)) {
            self.reload_if_needed(cx);
        }
        if !changed || !self.visible {
            return;
        }
        // A captured checkpoint means the turn wrote to the workspace: Git scopes read it again.
        let captured = self.checkpoints_seen > previous && previous > 0;
        if captured && matches!(self.resolved(cx), Resolved::Git { .. }) {
            self.refresh(cx);
        } else {
            self.reload_if_needed(cx);
        }
        cx.notify();
    }

    // ----- loading ---------------------------------------------------------------------------

    fn reload_if_needed(&mut self, cx: &mut Context<Self>) {
        if !self.visible {
            return;
        }
        let key = self.load_key(cx);
        if key.as_deref() != self.loaded.as_ref().map(|loaded| loaded.key.as_str()) {
            self.load(false, cx);
        }
    }

    /// Refresh diff (`refreshDiffFromUserAction`), and the revalidations.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.load(true, cx);
    }

    fn load(&mut self, keep: bool, cx: &mut Context<Self>) {
        self.generation += 1;
        let generation = self.generation;
        let Some(key) = self.load_key(cx) else {
            self.loaded = None;
            self.rebuild(cx);
            return;
        };
        let cwd = self.cwd(cx).unwrap_or_default();
        let whitespace = self.ignore_whitespace(cx);
        let resolved = self.resolved(cx);
        // Refreshing keeps the shown files until the new list arrives.
        let previous = self
            .loaded
            .take()
            .filter(|loaded| keep && loaded.key == key);
        self.loaded = Some(match previous {
            Some(mut loaded) => {
                loaded.status = Status::Loading;
                loaded.generation = generation;
                loaded
            }
            None => Loaded {
                key: key.clone(),
                status: Status::Loading,
                cwd: cwd.clone(),
                source: None,
                entries: Vec::new(),
                lazy: false,
                truncated: false,
                empty: false,
                content: Vec::new(),
                recorded: 0,
                loaded_at: 0,
                generation,
            },
        });
        self.rebuild(cx);
        if let Some(reference) = self.pull_request.clone() {
            self.load_pull_request(generation, resolved, reference, cx);
            return;
        }
        let Some(client) = self.session.read(cx).client().cloned() else {
            self.fail(generation, t("Not connected yet.").into(), cx);
            return;
        };
        let (method, payload) = match &resolved {
            Resolved::ToolCall(call) => {
                self.load_tool_call(generation, call, client, cx);
                return;
            }
            Resolved::Turn { count, .. } => (
                "orchestration.getTurnDiff",
                json!({
                    "threadId": self.thread_id(cx).unwrap_or_default(),
                    "fromTurnCount": (count - 1).max(0),
                    "toTurnCount": count,
                    "ignoreWhitespace": whitespace,
                }),
            ),
            Resolved::Git { kind, base, sha } => {
                let mut payload = json!({
                    "cwd": cwd,
                    "ignoreWhitespace": whitespace,
                    "metadataOnly": true,
                });
                if let Some(base) = base.as_ref().filter(|_| *kind != GitKind::Unstaged) {
                    payload["baseRef"] = json!(base);
                }
                match (kind, sha) {
                    (GitKind::Commit, Some(sha)) => payload["commitSha"] = json!(sha),
                    (GitKind::Unstaged, _) => payload["sourceKind"] = json!("working-tree"),
                    _ => payload["sourceKind"] = json!("branch-range"),
                }
                ("review.getDiffPreview", payload)
            }
        };
        let request = bridge::spawn(async move { client.call::<Value>(method, payload).await });
        self.tasks.push(cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Some(Ok(value)) => this.loaded_value(generation, &resolved, value, cx),
                    Some(Err(error)) => this.fail(generation, error_text(&error), cx),
                    None => this.fail(generation, "The request was cancelled.".into(), cx),
                }
                this.tasks.retain(|task| !task.is_ready());
            });
        }));
    }

    fn load_tool_call(
        &mut self,
        generation: u64,
        call: &OpenToolDiff,
        client: t3_client::Client,
        cx: &mut Context<Self>,
    ) {
        let input = json!({ "threadId": call.thread, "itemId": call.item });
        let root = self.cwd(cx).unwrap_or_default();
        let whitespace = self.ignore_whitespace(cx);
        let request = bridge::spawn(async move {
            let answer = client
                .call::<Value>("orchestration.getTurnItem", input)
                .await
                .map_err(|error| error_text(&error))?;
            if answer["item"].is_null() {
                return Err(t("Output is no longer available.").into());
            }
            tokio::task::spawn_blocking(move || tool_call::read(&answer["item"], &root, whitespace))
                .await
                .map_err(|_| SharedString::from("The diff could not be read."))
        });
        self.tasks.push(cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Some(Ok(edit)) => {
                        if let Some(loaded) =
                            this.loaded.as_mut().filter(|l| l.generation == generation)
                        {
                            loaded.status = Status::Ready;
                            loaded.loaded_at = crate::time::now_ms();
                            loaded.truncated = edit.truncated;
                            loaded.recorded = edit.recorded;
                            loaded.content = edit.content;
                            loaded.entries = entries_of(edit.files);
                        }
                        this.rebuild(cx);
                    }
                    Some(Err(error)) => this.fail(generation, error, cx),
                    None => this.fail(generation, "The request was cancelled.".into(), cx),
                }
                this.tasks.retain(|task| !task.is_ready());
            });
        }));
    }

    /// Shows a pull request's diff instead of the thread's (`PullRequestCodeTab`).
    pub fn show_pull_request(&mut self, reference: Value, cx: &mut Context<Self>) {
        self.pull_request = Some(reference);
        self.visible = true;
        self.load(false, cx);
    }

    /// `POST /api/pull-requests/diff`: the patch, cut by the host past its size limit.
    fn load_pull_request(
        &mut self,
        generation: u64,
        resolved: Resolved,
        reference: Value,
        cx: &mut Context<Self>,
    ) {
        let session = self.session.read(cx);
        let project = reference["projectId"].as_str().unwrap_or_default();
        let Some((base, token)) = session.machine_of_project(project).media().cloned() else {
            self.fail(generation, t("Not connected yet.").into(), cx);
            return;
        };
        let request = bridge::spawn(async move {
            t3_client::http::post_json(&base, &token, "/api/pull-requests/diff", &reference)
                .await
                .map_err(|error| error.to_string())
        });
        self.tasks.push(cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Some(Ok(value)) => {
                        let mut diff = value["patch"].as_str().unwrap_or_default().to_owned();
                        if value["truncated"] == json!(true) {
                            diff.push_str(patch::TRUNCATED_MARKER);
                        }
                        this.loaded_value(generation, &resolved, json!({ "diff": diff }), cx);
                    }
                    Some(Err(error)) => this.fail(generation, error.into(), cx),
                    None => this.fail(generation, "The request was cancelled.".into(), cx),
                }
                this.tasks.retain(|task| !task.is_ready());
            });
        }));
    }

    fn fail(&mut self, generation: u64, message: SharedString, cx: &mut Context<Self>) {
        if let Some(loaded) = self.loaded.as_mut().filter(|l| l.generation == generation) {
            loaded.status = Status::Failed(message);
            loaded.loaded_at = crate::time::now_ms();
        }
        self.rebuild(cx);
    }

    fn loaded_value(
        &mut self,
        generation: u64,
        resolved: &Resolved,
        value: Value,
        cx: &mut Context<Self>,
    ) {
        let Some(loaded) = self.loaded.as_mut().filter(|l| l.generation == generation) else {
            return;
        };
        let previous: HashMap<String, Entry> = loaded
            .entries
            .drain(..)
            .map(|entry| (entry.key.clone(), entry))
            .collect();
        loaded.status = Status::Ready;
        loaded.loaded_at = crate::time::now_ms();
        match resolved {
            Resolved::ToolCall(_) => {}
            Resolved::Turn { .. } => {
                let diff = value["diff"].as_str().unwrap_or_default();
                loaded.truncated = diff.ends_with(patch::TRUNCATED_MARKER);
                loaded.empty = diff.trim().is_empty();
                loaded.lazy = false;
                loaded.source = None;
                loaded.entries = entries_from_patch(diff);
            }
            Resolved::Git { kind, .. } => {
                loaded.cwd = value["cwd"].as_str().unwrap_or(&loaded.cwd).to_owned();
                let wanted = match kind {
                    GitKind::Unstaged => "working-tree",
                    GitKind::Commit => "commit",
                    GitKind::Branch => "branch-range",
                };
                let source = value["sources"]
                    .as_array()
                    .and_then(|sources| sources.iter().find(|s| s["kind"] == wanted))
                    .cloned()
                    .unwrap_or(Value::Null);
                let text = |key: &str| source[key].as_str().map(str::to_owned);
                loaded.source = Some(Source {
                    kind: text("kind").unwrap_or_else(|| wanted.to_owned()),
                    id: text("id").unwrap_or_default(),
                    base_ref: text("baseRef"),
                    head_ref: text("headRef"),
                    merge_base: text("mergeBase"),
                    commit_subject: text("commitSubject"),
                });
                let diff = source["diff"].as_str().unwrap_or_default();
                let files = source["files"].as_array().cloned().unwrap_or_default();
                let deferred = source["patchesDeferred"] == json!(true);
                let truncated = source["truncated"] == json!(true);
                loaded.truncated = truncated;
                loaded.lazy = (deferred || truncated) && !files.is_empty();
                loaded.empty = diff.trim().is_empty() && (!deferred || files.is_empty());
                loaded.entries = if loaded.lazy {
                    lazy_entries(&files)
                } else {
                    let mut entries = entries_from_patch(diff);
                    // Metadata names renames and counts that the patch may not.
                    for entry in &mut entries {
                        if let Some(file) = files.iter().find(|f| f["path"] == entry.path.as_str())
                        {
                            entry.stat = Some((
                                file["additions"].as_u64().unwrap_or(0) as usize,
                                file["deletions"].as_u64().unwrap_or(0) as usize,
                            ));
                        }
                    }
                    entries
                };
                // A refresh keeps the highlighting of files whose patch came back unchanged.
                for entry in &mut loaded.entries {
                    if let Some(old) = previous.get(&entry.key) {
                        if loaded.lazy {
                            entry.requested = old.requested;
                        } else if old.diff == entry.diff {
                            entry.highlight = old.highlight.clone();
                            entry.contents = old.contents.clone();
                            entry.contents_highlight = old.contents_highlight.clone();
                        }
                    }
                }
            }
        }
        if matches!(resolved, Resolved::Turn { .. }) {
            for entry in &mut loaded.entries {
                if let Some(old) = previous.get(&entry.key)
                    && old.diff == entry.diff
                {
                    entry.highlight = old.highlight.clone();
                }
            }
        }
        if loaded.lazy {
            let wanted: Vec<usize> = loaded
                .entries
                .iter()
                .enumerate()
                .filter(|(index, entry)| *index < INITIAL_FILES || entry.requested)
                .map(|(index, _)| index)
                .collect();
            for entry in &mut loaded.entries {
                entry.requested = false;
            }
            self.request_files(&wanted, cx);
        }
        self.rebuild(cx);
        if let Some(path) = self.awaited.take() {
            self.reveal(&path, cx);
        }
    }

    /// `useReviewFilePatches`' per-file reads: `review.getDiffPreview` with `file`.
    pub fn request_files(&mut self, indices: &[usize], cx: &mut Context<Self>) {
        let whitespace = self.ignore_whitespace(cx);
        let resolved = self.resolved(cx);
        let Some(client) = self.session.read(cx).client().cloned() else {
            return;
        };
        let Some(loaded) = self.loaded.as_mut().filter(|loaded| loaded.lazy) else {
            return;
        };
        let Some(source) = loaded.source.clone() else {
            return;
        };
        let generation = loaded.generation;
        let selected_base = match &resolved {
            Resolved::Git { base, .. } => base.clone(),
            Resolved::Turn { .. } | Resolved::ToolCall(_) => None,
        };
        for &index in indices {
            let Some(entry) = loaded.entries.get_mut(index) else {
                continue;
            };
            if entry.requested && !entry.error {
                continue;
            }
            entry.requested = true;
            entry.error = false;
            let base = if source.kind == "commit" {
                selected_base.clone()
            } else {
                source.base_ref.clone().or_else(|| selected_base.clone())
            };
            let mut file = json!({
                "path": entry.path,
                "previousPath": entry.prev_path,
                "sourceKind": source.kind,
            });
            if let Some(change_type) = &entry.change_type {
                file["changeType"] = json!(change_type);
            }
            let mut payload = json!({
                "cwd": loaded.cwd,
                "ignoreWhitespace": whitespace,
                "file": file,
            });
            if let Some(base) = base {
                payload["baseRef"] = json!(base);
            }
            if source.kind == "commit" {
                payload["commitSha"] = json!(source.id);
            }
            if let Some(merge_base) = &source.merge_base {
                payload["mergeBase"] = json!(merge_base);
            }
            let key = entry.key.clone();
            let path = entry.path.clone();
            let prev = entry.prev_path.clone();
            let kind = source.kind.clone();
            let client = client.clone();
            let request = bridge::spawn(async move {
                client.call::<Value>("review.getDiffPreview", payload).await
            });
            self.tasks.push(cx.spawn(async move |this, cx| {
                let result = request.await;
                let _ = this.update(cx, |this, cx| {
                    let request = FileRequest {
                        generation,
                        key,
                        path,
                        prev,
                        kind,
                    };
                    this.file_loaded(&request, result, cx);
                    this.tasks.retain(|task| !task.is_ready());
                });
            }));
        }
        self.rebuild(cx);
    }

    fn file_loaded(
        &mut self,
        request: &FileRequest,
        result: Option<Result<Value, t3_client::CallError>>,
        cx: &mut Context<Self>,
    ) {
        let FileRequest {
            generation,
            key,
            path,
            prev,
            kind,
        } = request;
        let (generation, prev, key, path) =
            (*generation, prev.clone(), key.as_str(), path.as_str());
        let Some(loaded) = self.loaded.as_mut().filter(|l| l.generation == generation) else {
            return;
        };
        let Some(entry) = loaded.entries.iter_mut().find(|entry| entry.key == key) else {
            return;
        };
        match result {
            Some(Ok(value)) => {
                let source = value["sources"]
                    .as_array()
                    .and_then(|sources| sources.iter().find(|s| s["kind"] == kind.as_str()))
                    .cloned()
                    .unwrap_or(Value::Null);
                let diff = source["diff"].as_str().unwrap_or_default();
                let mut files = patch::parse(diff);
                // One file for one stat: the stat's names win (`parsedPatchAtom`).
                if files.len() == 1 && source["files"].as_array().is_some_and(|f| f.len() == 1) {
                    files[0].path = path.to_owned();
                    files[0].prev_path = prev;
                }
                match files.into_iter().find(|file| file.path == path) {
                    Some(file) => {
                        entry.diff = Some(Arc::new(file));
                        entry.truncated = source["truncated"] == json!(true);
                        entry.error = false;
                    }
                    None => entry.error = true,
                }
            }
            _ => entry.error = true,
        }
        self.rebuild(cx);
    }

    /// The first files not yet settled, four at a time (`loadNextFiles`).
    pub fn load_next_files(&mut self, cx: &mut Context<Self>) {
        let Some(loaded) = self.loaded.as_ref().filter(|loaded| loaded.lazy) else {
            return;
        };
        let settled = loaded
            .entries
            .iter()
            .position(|entry| entry.pending() && !entry.error)
            .unwrap_or(loaded.entries.len());
        if loaded
            .entries
            .get(settled)
            .is_some_and(|entry| entry.requested)
        {
            return;
        }
        let next: Vec<usize> = (settled..(settled + 4).min(loaded.entries.len())).collect();
        self.request_files(&next, cx);
    }

    // ----- choices ---------------------------------------------------------------------------

    fn set_choice(&mut self, update: impl FnOnce(&mut ThreadChoice), cx: &mut Context<Self>) {
        let Some(key) = self.thread_key(cx) else {
            return;
        };
        update(self.choices.entry(key).or_default());
        self.menu = None;
        self.reload_if_needed(cx);
        self.rebuild(cx);
    }

    /// `selectScopeValue`.
    /// `selectDefaultScope`: the thread shows the scope new threads start with.
    pub fn select_default_scope(&mut self, cx: &mut Context<Self>) {
        self.select(self.default_choice(), cx);
    }

    /// `selectTurn` with a file.
    pub fn select_file(&mut self, run: &str, path: &str, cx: &mut Context<Self>) {
        self.select(Choice::Turn(run.to_owned()), cx);
        let key = self.load_key(cx);
        let ready = (self.loaded.as_ref()).is_some_and(|loaded| {
            loaded.status == Status::Ready && Some(&loaded.key) == key.as_ref()
        });
        if ready {
            self.reveal(path, cx);
        } else {
            self.awaited = Some(path.to_owned());
        }
    }

    pub fn select(&mut self, choice: Choice, cx: &mut Context<Self>) {
        self.awaited = None;
        match &choice {
            Choice::Branch => self.default_scope = DefaultScope::Branch,
            Choice::Unstaged => self.default_scope = DefaultScope::Unstaged,
            Choice::LatestTurn => self.default_scope = DefaultScope::LatestTurn,
            _ => {}
        }
        // Choosing the selected commit again goes back to the branch.
        let choice = match (&choice, self.choice(cx)) {
            (Choice::Commit(sha), Choice::Commit(current)) if *sha == current => Choice::Branch,
            _ => choice,
        };
        let choice = match choice {
            Choice::LatestTurn => match self.turns.first() {
                Some(latest) => Choice::Turn(latest.run.clone()),
                None => Choice::LatestTurn,
            },
            other => other,
        };
        self.set_choice(|state| state.choice = Some(choice), cx);
    }

    /// `selectBranchBaseRef`.
    pub fn select_base(&mut self, base: Option<String>, cx: &mut Context<Self>) {
        self.set_choice(
            |state| {
                state.base = base;
                if !matches!(state.choice, Some(Choice::Commit(_))) {
                    state.choice = Some(Choice::Branch);
                }
            },
            cx,
        );
    }

    pub fn set_whitespace(&mut self, ignore: bool, cx: &mut Context<Self>) {
        self.whitespace = Some(ignore);
        self.reload_if_needed(cx);
        self.rebuild(cx);
    }

    pub fn set_wrap(&mut self, wrap: bool, cx: &mut Context<Self>) {
        self.wrap = Some(wrap);
        self.rebuild(cx);
    }

    pub fn set_layout(&mut self, split: bool, cx: &mut Context<Self>) {
        crate::settings::store::set_client(
            vec![(
                "diffLayout".into(),
                Value::from(if split { "split" } else { "stacked" }),
            )],
            cx,
        );
        self.rebuild(cx);
    }

    pub fn set_tree_open(&mut self, open: bool, cx: &mut Context<Self>) {
        crate::settings::store::set_client(
            vec![("diffFileTreeOpen".into(), Value::Bool(open))],
            cx,
        );
        cx.notify();
    }

    pub fn set_hide_tests(&mut self, hide: bool, cx: &mut Context<Self>) {
        crate::settings::store::set_client(
            vec![("diffHideTestFiles".into(), Value::Bool(hide))],
            cx,
        );
        self.rebuild(cx);
    }

    // ----- folds -----------------------------------------------------------------------------

    fn collapsed(&self, entry: &Entry, scope: &str, default: bool) -> bool {
        self.folds
            .get(scope)
            .and_then(|folds| folds.get(&entry.key))
            .copied()
            .unwrap_or(default)
    }

    /// `toggleDiffFileCollapsed`: a pending file opens once it loads.
    pub fn toggle_file(&mut self, index: usize, cx: &mut Context<Self>) {
        let scope = self.fold_scope(cx);
        let default = self.files_collapsed_default(cx);
        let Some(entry) = self.shown_entries(cx).get(index).cloned() else {
            return;
        };
        let collapsed = self.collapsed(&entry, &scope, default) || entry.pending();
        self.folds
            .entry(scope)
            .or_default()
            .insert(entry.key.clone(), !collapsed);
        if collapsed && entry.pending() {
            self.request_paths(std::slice::from_ref(&entry.path), cx);
        }
        // Folding a file whose header stuck keeps its header where the file began.
        if !collapsed
            && let Some(row) = self.rows.iter().position(
                |item| matches!(item, view::Item::Row(Row::Header { file }) if *file == index),
            )
            && self.list.logical_scroll_top().item_ix > row
        {
            self.list.scroll_to(ListOffset {
                item_ix: row,
                offset_in_item: px(0.),
            });
        }
        self.rebuild(cx);
    }

    fn request_paths(&mut self, paths: &[String], cx: &mut Context<Self>) {
        let indices: Vec<usize> = self
            .loaded
            .as_ref()
            .map(|loaded| {
                loaded
                    .entries
                    .iter()
                    .enumerate()
                    .filter(|(_, entry)| paths.contains(&entry.path))
                    .map(|(index, _)| index)
                    .collect()
            })
            .unwrap_or_default();
        self.request_files(&indices, cx);
    }

    /// `toggleAllDiffFiles`.
    pub fn toggle_all(&mut self, cx: &mut Context<Self>) {
        let scope = self.fold_scope(cx);
        let default = self.files_collapsed_default(cx);
        let entries = self.shown_entries(cx);
        let all_collapsed = entries
            .iter()
            .all(|entry| self.collapsed(entry, &scope, default));
        let folds = self.folds.entry(scope).or_default();
        for entry in &entries {
            folds.insert(entry.key.clone(), !all_collapsed);
        }
        self.list.scroll_to(ListOffset {
            item_ix: 0,
            offset_in_item: px(0.),
        });
        self.rebuild(cx);
    }

    /// Git scopes can read a file's two versions to reveal unchanged lines (`loadDiffFiles`).
    pub fn expandable(&self) -> bool {
        self.loaded
            .as_ref()
            .is_some_and(|loaded| loaded.source.is_some())
    }

    /// A separator's button: reveals up to 100 lines at one end, or both ends.
    pub fn reveal_lines(
        &mut self,
        file: usize,
        gap: usize,
        reveal: Reveal,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self.shown_entries(cx).get(file).cloned() else {
            return;
        };
        let Some(contents) = entry.contents.clone() else {
            self.pending_reveals
                .insert(entry.key.clone(), (gap, reveal));
            self.load_contents(&entry, cx);
            return;
        };
        let Some(diff) = entry.diff.as_ref() else {
            return;
        };
        let range = gap_range(diff, gap, Some(contents.new.len()));
        let Some(end) = range.end else {
            return;
        };
        let scope = self.fold_scope(cx);
        let gaps = self
            .expansions
            .entry(scope)
            .or_default()
            .entry(entry.key.clone())
            .or_default();
        let (top, bottom) = gaps.entry(gap).or_insert((0, 0));
        let hidden = (end - range.start).saturating_sub(*top + *bottom);
        match reveal {
            Reveal::Top => *top += hidden.min(EXPANSION_LINES),
            Reveal::Bottom => *bottom += hidden.min(EXPANSION_LINES),
            Reveal::Both => {
                let first = hidden.min(EXPANSION_LINES);
                *top += first;
                *bottom += (hidden - first).min(EXPANSION_LINES);
            }
        }
        self.rebuild(cx);
    }

    /// `createGitDiffFileContentsLoader`: both versions, then the reveal that asked for them.
    fn load_contents(&mut self, entry: &Entry, cx: &mut Context<Self>) {
        let Some(client) = self.session.read(cx).client().cloned() else {
            return;
        };
        let Some(loaded) = self.loaded.as_ref() else {
            return;
        };
        let Some(source) = loaded.source.clone() else {
            return;
        };
        let change_type = match entry.diff.as_ref().map(|diff| diff.change) {
            Some(Change::Added) => "new",
            Some(Change::Deleted) => "deleted",
            Some(Change::Renamed) => "rename-changed",
            _ => "change",
        };
        let payload = json!({
            "cwd": loaded.cwd,
            "sourceKind": source.kind,
            "changeType": entry.change_type.clone().unwrap_or_else(|| change_type.to_owned()),
            "baseRef": source.base_ref,
            "headRef": source.head_ref,
            "oldPath": entry.prev_path.clone().unwrap_or_else(|| entry.path.clone()),
            "newPath": entry.path,
        });
        let generation = loaded.generation;
        let key = entry.key.clone();
        let path = entry.path.clone();
        let request = bridge::spawn(async move {
            client
                .call::<Value>("review.getDiffFileContents", payload)
                .await
        });
        self.tasks.push(cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| {
                this.tasks.retain(|task| !task.is_ready());
                let lines = |text: &str| -> Vec<String> {
                    text.split_inclusive('\n')
                        .map(|line| line.strip_suffix('\n').unwrap_or(line))
                        .map(|line| line.strip_suffix('\r').unwrap_or(line).to_owned())
                        .collect()
                };
                let Some(Ok(value)) = result else {
                    this.pending_reveals.remove(&key);
                    return;
                };
                let contents = Arc::new(Contents {
                    new: lines(value["newContents"].as_str().unwrap_or_default()),
                });
                let Some(loaded) = this.loaded.as_mut().filter(|l| l.generation == generation)
                else {
                    return;
                };
                let Some(target) = loaded.entries.iter_mut().find(|e| e.key == key) else {
                    return;
                };
                target.contents = Some(contents.clone());
                if let Some(syntax) = crate::highlight::syntax_for_path(&path) {
                    let job = cx.background_executor().spawn({
                        let contents = contents.clone();
                        async move { view::line_names(syntax, &contents.new) }
                    });
                    let key = key.clone();
                    this.tasks.push(cx.spawn(async move |this, cx| {
                        let names = job.await;
                        let _ = this.update(cx, |this, cx| {
                            if let Some(loaded) = this.loaded.as_mut()
                                && let Some(target) =
                                    loaded.entries.iter_mut().find(|e| e.key == key)
                            {
                                target.contents_highlight = Some(Arc::new(names));
                                cx.notify();
                            }
                            this.tasks.retain(|task| !task.is_ready());
                        });
                    }));
                }
                if let Some((gap, reveal)) = this.pending_reveals.remove(&key) {
                    let shown = this.shown_entries(cx);
                    if let Some(file) = shown.iter().position(|e| e.key == key) {
                        this.reveal_lines(file, gap, reveal, cx);
                        return;
                    }
                }
                this.rebuild(cx);
            });
        }));
    }

    pub fn all_collapsed(&self, cx: &mut App) -> bool {
        let scope = self.fold_scope(cx);
        let default = self.files_collapsed_default(cx);
        self.shown_entries(cx)
            .iter()
            .all(|entry| self.collapsed(entry, &scope, default) || entry.pending())
    }

    /// `revealDiffFile`: unfolds a file and scrolls its header to the top.
    pub fn reveal(&mut self, path: &str, cx: &mut Context<Self>) {
        let scope = self.fold_scope(cx);
        let Some(index) = self.shown_entries(cx).iter().position(|e| e.path == path) else {
            return;
        };
        let key = self.shown_entries(cx)[index].key.clone();
        self.folds.entry(scope).or_default().insert(key, false);
        self.selected_tree_path = Some(path.to_owned());
        self.request_paths(&[path.to_owned()], cx);
        self.rebuild(cx);
        if let Some(row) = self.rows.iter().position(
            |item| matches!(item, view::Item::Row(Row::Header { file }) if *file == index),
        ) {
            self.list.scroll_to(ListOffset {
                item_ix: row,
                offset_in_item: px(0.),
            });
        }
    }

    // ----- derived ---------------------------------------------------------------------------

    pub fn all_entries(&self) -> &[Entry] {
        self.loaded.as_ref().map_or(&[], |loaded| &loaded.entries)
    }

    /// Hiding test files is display-only (`isFileShown`).
    pub fn shown_entries(&self, cx: &mut App) -> Vec<Entry> {
        let hide = self.hide_tests(cx);
        self.all_entries()
            .iter()
            .filter(|entry| !hide || !patch::is_test_file(&entry.path))
            .cloned()
            .collect()
    }

    pub fn test_file_count(&self) -> usize {
        self.all_entries()
            .iter()
            .filter(|entry| patch::is_test_file(&entry.path))
            .count()
    }

    /// The header's totals: the preview's counts, else the patch's.
    pub fn line_stat(&self) -> (usize, usize) {
        self.all_entries().iter().fold((0, 0), |(a, d), entry| {
            let (add, del) = entry
                .stat
                .or_else(|| {
                    entry
                        .diff
                        .as_ref()
                        .map(|diff| (diff.additions, diff.deletions))
                })
                .unwrap_or((0, 0));
            (a + add, d + del)
        })
    }

    pub fn source(&self) -> Option<&Source> {
        self.loaded.as_ref()?.source.as_ref()
    }

    pub fn is_lazy(&self) -> bool {
        self.loaded.as_ref().is_some_and(|loaded| loaded.lazy)
    }

    pub fn is_refreshing(&self) -> bool {
        self.loaded.as_ref().is_some_and(|loaded| {
            loaded.status == Status::Loading
                || (loaded.lazy
                    && loaded
                        .entries
                        .iter()
                        .any(|entry| entry.requested && entry.pending() && !entry.error))
        })
    }

    /// Rebuilds the code view's rows and starts highlighting the files that show.
    fn rebuild(&mut self, cx: &mut Context<Self>) {
        let split = self.split(cx);
        let scope = self.fold_scope(cx);
        let default = self.files_collapsed_default(cx);
        let entries = self.shown_entries(cx);
        let expandable = self.expandable();
        let mut rows = Vec::new();
        for (index, entry) in entries.iter().enumerate() {
            let collapsed = self.collapsed(entry, &scope, default) || entry.pending();
            rows.push(view::Item::Row(Row::Header { file: index }));
            let Some(diff) = entry.diff.as_ref().filter(|_| !collapsed) else {
                continue;
            };
            if diff.hunks.is_empty() {
                continue;
            }
            let one_sided = matches!(diff.change, Change::Added | Change::Deleted);
            let file_split = split && !one_sided;
            let revealed = self
                .expansions
                .get(&scope)
                .and_then(|files| files.get(&entry.key));
            let new_len = entry.contents.as_ref().map(|contents| contents.new.len());
            for gap in 0..=diff.hunks.len() {
                if !one_sided {
                    let range = gap_range(diff, gap, new_len);
                    match range.end {
                        Some(end) => {
                            let total = end - range.start;
                            let (top, bottom) = revealed
                                .and_then(|gaps| gaps.get(&gap))
                                .copied()
                                .unwrap_or((0, 0));
                            let top = top.min(total);
                            let bottom = bottom.min(total - top);
                            let context = |new: u32| {
                                view::Item::Row(Row::Context {
                                    file: index,
                                    old: (i64::from(new) + range.delta).max(1) as u32,
                                    new,
                                })
                            };
                            rows.extend((range.start..range.start + top).map(context));
                            let hidden = total - top - bottom;
                            if hidden > 0 {
                                rows.push(view::Item::Row(Row::Separator {
                                    file: index,
                                    hunk: gap,
                                    hidden: Some(hidden),
                                }));
                            }
                            rows.extend((end - bottom..end).map(context));
                        }
                        // Without the contents, what follows the last hunk is unknown.
                        None if expandable => rows.push(view::Item::Row(Row::Separator {
                            file: index,
                            hunk: gap,
                            hidden: None,
                        })),
                        None => {}
                    }
                }
                if let Some(hunk) = diff.hunks.get(gap) {
                    rows.extend(
                        patch::hunk_rows(index, gap, hunk, file_split)
                            .into_iter()
                            .map(view::Item::Row),
                    );
                }
            }
            rows.push(view::Item::Row(Row::Gap { file: index }));
        }
        let remaining = self.loaded.as_ref().map_or(0, |loaded| {
            if !loaded.lazy {
                return 0;
            }
            let settled = loaded
                .entries
                .iter()
                .position(|entry| entry.pending() && !entry.error)
                .unwrap_or(loaded.entries.len());
            loaded.entries.len() - settled
        });
        if remaining > 0 {
            rows.push(view::Item::Footer(remaining));
        }
        if rows != self.rows {
            let top = self.list.logical_scroll_top();
            self.list.reset(rows.len());
            if top.item_ix < rows.len() {
                self.list.scroll_to(top);
            }
            self.rows = rows;
        }
        self.start_highlighting(&entries, &scope, default, cx);
        cx.notify();
    }

    /// Highlights each unfolded file's two sides off the main thread (`parse` per side).
    fn start_highlighting(
        &mut self,
        entries: &[Entry],
        scope: &str,
        default: bool,
        cx: &mut Context<Self>,
    ) {
        for entry in entries {
            let collapsed = self.collapsed(entry, scope, default);
            let Some(diff) = entry.diff.clone() else {
                continue;
            };
            if collapsed || entry.highlight.is_some() {
                continue;
            }
            let Some(syntax) = crate::highlight::syntax_for_path(&entry.path) else {
                continue;
            };
            let key = entry.key.clone();
            // Marks the file as started: an empty highlight until the real one lands.
            if let Some(loaded) = self.loaded.as_mut()
                && let Some(target) = loaded.entries.iter_mut().find(|e| e.key == key)
            {
                target.highlight = Some(Arc::new(view::FileHighlight::default()));
            }
            let generation = self.loaded.as_ref().map_or(0, |loaded| loaded.generation);
            let job = cx
                .background_executor()
                .spawn(async move { view::FileHighlight::compute(syntax, &diff) });
            self.tasks.push(cx.spawn(async move |this, cx| {
                let highlight = job.await;
                let _ = this.update(cx, |this, cx| {
                    if let Some(loaded) =
                        this.loaded.as_mut().filter(|l| l.generation == generation)
                        && let Some(target) = loaded.entries.iter_mut().find(|e| e.key == key)
                    {
                        target.highlight = Some(Arc::new(highlight));
                        cx.notify();
                    }
                    this.tasks.retain(|task| !task.is_ready());
                });
            }));
        }
    }

    /// The debug automation hook's `diff-do` verbs, through the same handlers as the UI.
    #[cfg(automation)]
    pub fn automate(
        &mut self,
        verb: &str,
        arg: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        match verb {
            "expand-all" | "collapse-all" => {
                let collapsed = self.all_collapsed(cx);
                if collapsed == (verb == "expand-all") {
                    self.toggle_all(cx);
                }
            }
            "split" | "stacked" => self.set_layout(verb == "split", cx),
            "wrap" | "nowrap" => self.set_wrap(verb == "wrap", cx),
            "tree" | "notree" => self.set_tree_open(verb == "tree", cx),
            "whitespace" | "nowhitespace" => self.set_whitespace(verb == "whitespace", cx),
            "hide-tests" | "show-tests" => self.set_hide_tests(verb == "hide-tests", cx),
            "refresh" => self.refresh(cx),
            "file" => {
                let index: usize = arg.parse().map_err(|_| "file N")?;
                self.toggle_file(index, cx);
            }
            "reveal" => self.reveal(arg, cx),
            // `gap FILE GAP`: a separator's content, revealing both ends.
            "gap" => {
                let mut numbers = arg.split_whitespace().map(str::parse::<usize>);
                let (Some(Ok(file)), Some(Ok(gap))) = (numbers.next(), numbers.next()) else {
                    return Err("gap FILE GAP".into());
                };
                self.reveal_lines(file, gap, Reveal::Both, cx);
            }
            "menu" => {
                self.menu = match arg {
                    "scope" => Some(Menu::Scope),
                    "turns" => Some(Menu::Turns),
                    "commits" => Some(Menu::Commits),
                    "base" => Some(Menu::Base),
                    _ => None,
                };
                self.menu_highlight = None;
                self.sub_highlight = None;
                match self.menu {
                    Some(Menu::Scope | Menu::Turns | Menu::Commits) => {
                        self.focus_menu = true;
                        self.load_commits(cx);
                    }
                    Some(Menu::Base) => {
                        self.refs = Refs::default();
                        self.load_refs(cx);
                        self.ref_query
                            .update(cx, |input, cx| input.focus(window, cx));
                    }
                    None => {}
                }
                cx.notify();
            }
            "base" => self.select_base((!arg.is_empty()).then(|| arg.to_owned()), cx),
            "scroll" => {
                let pixels: f32 = arg.parse().map_err(|_| "scroll PX")?;
                self.list.scroll_by(px(pixels));
                cx.notify();
            }
            "hover" => {
                self.hovered_file = arg.parse().ok();
                cx.notify();
            }
            other => return Err(format!("unknown diff verb {other}")),
        }
        Ok(())
    }
}

/// One file's patch read: what it was asked for.
struct FileRequest {
    generation: u64,
    key: String,
    path: String,
    prev: Option<String>,
    kind: String,
}

/// A failed call's message (`error.message`).
fn error_text(error: &t3_client::CallError) -> SharedString {
    crate::device_panel::error_message(error)
}

/// Files of a whole patch, sorted by path (`renderableFiles` without a lazy source).
fn entries_from_patch(diff: &str) -> Vec<Entry> {
    entries_of(patch::parse(diff))
}

fn entries_of(mut files: Vec<FileDiff>) -> Vec<Entry> {
    sort_paths(&mut files, |file| &file.path);
    with_keys(
        files
            .into_iter()
            .map(|file| Entry {
                key: String::new(),
                path: file.path.clone(),
                prev_path: file.prev_path.clone(),
                change: file.change,
                stat: None,
                change_type: None,
                diff: Some(Arc::new(file)),
                requested: true,
                error: false,
                truncated: false,
                highlight: None,
                contents: None,
                contents_highlight: None,
            })
            .collect(),
    )
}

/// What the provider recorded of an edit without a diff.
fn recorded_content<'a>(
    content: impl Iterator<Item = &'a (&'static str, String)>,
    wraps: bool,
    theme: &crate::theme::Theme,
) -> impl IntoElement {
    let blocks = content.map(|(label, text)| {
        let text = if text.is_empty() {
            t("Empty content.").to_owned()
        } else {
            text.clone()
        };
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(div().text_color(theme.muted_foreground).child(*label))
            .child(
                div()
                    .id(*label)
                    .overflow_x_scroll()
                    .font_family(crate::prefs::mono_font())
                    .text_size(dp(11.))
                    .line_height(dp(16.))
                    .map(|block| {
                        if wraps {
                            block
                        } else {
                            block.whitespace_nowrap()
                        }
                    })
                    .child(text),
            )
    });
    div()
        .id("diff-recorded")
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .gap_3()
        .overflow_y_scroll()
        .p_3()
        .text_xs()
        .child(
            div()
                .text_color(theme.muted_foreground)
                .child(t("The provider recorded file content without a diff.")),
        )
        .children(blocks)
}

/// The preview's file list, each pending until its patch loads.
fn lazy_entries(files: &[Value]) -> Vec<Entry> {
    let mut entries: Vec<Entry> = files
        .iter()
        .filter_map(|file| {
            let path = file["path"].as_str()?.to_owned();
            let prev_path = file["previousPath"].as_str().map(str::to_owned);
            let change_type = file["changeType"].as_str().map(str::to_owned);
            Some(Entry {
                key: String::new(),
                change: change_of(change_type.as_deref(), prev_path.as_deref()),
                stat: Some((
                    file["additions"].as_u64().unwrap_or(0) as usize,
                    file["deletions"].as_u64().unwrap_or(0) as usize,
                )),
                path,
                prev_path,
                change_type,
                diff: None,
                requested: false,
                error: false,
                truncated: false,
                highlight: None,
                contents: None,
                contents_highlight: None,
            })
        })
        .collect();
    sort_paths(&mut entries, |entry| &entry.path);
    with_keys(entries)
}

/// `fileKey`: the path pair and its occurrence.
fn with_keys(mut entries: Vec<Entry>) -> Vec<Entry> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    for entry in &mut entries {
        let pair = format!(
            "{}\u{1}{}",
            entry.prev_path.as_deref().unwrap_or(&entry.path),
            entry.path
        );
        let occurrence = seen.entry(pair.clone()).or_insert(0);
        entry.key = format!("{pair}:{occurrence}");
        *occurrence += 1;
    }
    entries
}

impl Render for DiffPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let header = header::render(self, &theme, window, cx);
        let body = self.body(&theme, window, cx);
        div()
            .id("diff-panel")
            .track_focus(&self.focus)
            .flex()
            .flex_col()
            .size_full()
            .min_w_0()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(header)
            .child(body)
    }
}

impl DiffPanel {
    fn message(text: impl Into<SharedString>, theme: &crate::theme::Theme) -> AnyElement {
        div()
            .flex()
            .flex_1()
            .items_center()
            .justify_center()
            .px_5()
            .text_center()
            .text_xs()
            .text_color(theme.muted_foreground.opacity(0.7))
            .child(text.into())
            .into_any_element()
    }

    fn body(
        &mut self,
        theme: &crate::theme::Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if self.thread_key(cx).is_none() {
            return Self::message(t("Select a thread to inspect turn diffs."), theme);
        }
        let resolved = self.resolved(cx);
        if self.pull_request.is_none()
            && matches!(self.choice(cx), Choice::Turn(_))
            && self.turns.is_empty()
        {
            return Self::message(t("No completed turns yet."), theme);
        }
        let Some(loaded) = self.loaded.as_ref() else {
            return Self::message(t("No patch available for this selection."), theme);
        };
        let loading_label = match &resolved {
            Resolved::Turn { .. } if self.pull_request.is_some() => {
                t("Loading pull request diff...")
            }
            Resolved::Turn { .. } => t("Loading checkpoint diff..."),
            Resolved::ToolCall(_) => t("Loading tool call diff..."),
            Resolved::Git {
                kind: GitKind::Unstaged,
                ..
            } => t("Loading uncommitted changes..."),
            Resolved::Git {
                kind: GitKind::Commit,
                ..
            } => t("Loading commit..."),
            Resolved::Git { .. } => t("Loading changes..."),
        };
        let mut column = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .overflow_hidden()
            .bg(theme.background);
        let notice = |text: SharedString| {
            div()
                .flex_none()
                .border_b_1()
                .border_color(theme.border.opacity(0.7))
                .bg(theme.muted.opacity(0.4))
                .px_3()
                .py(dp(6.))
                .text_size(dp(11.))
                .line_height(dp(16.))
                .text_color(theme.muted_foreground)
                .child(text)
        };
        if loaded.truncated && !loaded.lazy {
            column = column.child(notice(SharedString::from(
                if matches!(resolved, Resolved::Git { .. }) && loaded.source.is_some() {
                    t("This preview exceeds the size limit. Changes shown are incomplete. Totals include all changes.")
                } else {
                    t("This preview exceeds the size limit. Changes shown are incomplete.")
                },
            )));
        }
        if matches!(resolved, Resolved::ToolCall(_)) {
            let (recorded, shown) = (loaded.recorded, loaded.entries.len());
            if shown > 0 && recorded > shown {
                column = column.child(notice(
                    tr!("This tool call changed {recorded} files. The recorded patch omits {omitted} of them.", recorded, omitted = recorded - shown)
                    .into(),
                ));
            }
            if !loaded.content.is_empty() {
                let wraps = self.word_wrap(cx);
                let content = self.loaded.iter().flat_map(|loaded| &loaded.content);
                return column
                    .child(recorded_content(content, wraps, theme))
                    .into_any_element();
            }
        }
        if let Status::Failed(error) = &loaded.status
            && loaded.entries.is_empty()
        {
            return column
                .child(
                    div().px_3().child(
                        div()
                            .mb_2()
                            .text_size(dp(11.))
                            .text_color(theme.error_foreground.opacity(0.8))
                            .child(error.clone()),
                    ),
                )
                .child(Self::message(
                    t("No patch available for this selection."),
                    theme,
                ))
                .into_any_element();
        }
        if loaded.entries.is_empty() {
            if loaded.status == Status::Loading {
                return column
                    .child(view::loading_state(loading_label, theme))
                    .into_any_element();
            }
            return column
                .child(Self::message(
                    if loaded.empty {
                        t("No net changes in this selection.")
                    } else {
                        t("No patch available for this selection.")
                    },
                    theme,
                ))
                .into_any_element();
        }
        let shown = self.shown_entries(cx);
        if shown.is_empty() {
            let count = self.test_file_count();
            let label = tr!("{count} test files hidden", count);
            return column
                .child(
                    div()
                        .flex()
                        .flex_1()
                        .flex_wrap()
                        .items_center()
                        .justify_center()
                        .gap_2()
                        .px_3()
                        .py_2()
                        .text_xs()
                        .text_color(theme.muted_foreground.opacity(0.7))
                        .child(label)
                        .child(
                            div()
                                .id("show-test-files")
                                .cursor_pointer()
                                .text_color(theme.foreground)
                                .font_weight(FontWeight::MEDIUM)
                                .hover(Styled::underline)
                                .child(t("Show test files"))
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.set_hide_tests(false, cx)),
                                ),
                        ),
                )
                .into_any_element();
        }
        let code = view::code_view(self, &shown, theme, window, cx);
        let tree_open = self.tree_open(cx);
        column
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .child(code)
                    .when(tree_open, |row| {
                        row.child(tree::render(self, &shown, theme, cx))
                    }),
            )
            .into_any_element()
    }
}

use gpui_kit::prelude::FluentBuilder as _;
