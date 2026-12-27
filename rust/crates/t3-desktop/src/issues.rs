//! The Issues page (`IssuesPage.tsx`, `IssueRow.tsx`, `IssueDetailPanel.tsx`,
//! `IssueCommentComposer.tsx`, `IssueThreadLinks.tsx`): the trackers' issues grouped per tracker,
//! filtered and searched on the server, and the picked issue in a panel beside the list with its
//! description, fields, linked pull requests, activity, state menu, thread link and a comment box.
//!
//! The Filters menu (`IssueFiltersMenu`) holds the state, involvement, project, label and
//! assignee filters, and the Views menu keeps named sets of them (`SavedViewsMenu`).
//!
//! The panel edits the title and description, changes labels and assignees through their
//! pickers (written when a picker closes), reacts, and reads older comments a page at a time.
//!
//! Not ported: comment audiences, the description editor's completions, the pickers' busy
//! spinner and loading ghosts, and the panel's resize handle and tab context menu.

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use gpui_kit::Focusable as _;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext, ClickEvent, Context, Div, ElementId, Entity, FontWeight, Hsla,
    InteractiveElement, IntoElement, KeyDownEvent, ParentElement, Render, ScrollHandle,
    SharedString, Stateful, StatefulInteractiveElement, Styled, Subscription, Task, Window,
    deferred, div, px,
};
use serde_json::{Value, json};

use crate::bridge;
use crate::i18n::{Word, t};
use crate::list_states;
use crate::menu;
use crate::palette::search::normalize;
use crate::prefs::dp;
use crate::prefs::mono_font;
use crate::project_groups;
use crate::saved_views::{self, SavedViewsHost as _};
use crate::session::{CallFailure, Machine, Page, Selection, Session};
use crate::settings::widgets::{fade, field_bg, ghost_muted_button, shadow_xs};
use crate::theme::{TOPBAR_HEIGHT, Theme, radius, radius_2xl};
use crate::ui::{Tipped, host_mark, icon, theme};
use crate::voice::field::{Field, Target};
use t3_client::t3_protocol::common::ThreadId;
use t3_client::t3_protocol::shell::{ProjectShell, ServerKey, ThreadShell};

const PAGE_SIZE: u64 = 50;
const STATE_OPTIONS: [menu::Choice; 3] = [
    (
        "open",
        Word::meaning(0x0b5f_d614_f5e2_d41c, "Open"),
        "circle-dot",
    ),
    (
        "closed",
        Word::meaning(0xaafd_11c2_573b_140b, "Closed"),
        "circle-check",
    ),
    ("all", Word::meaning(0x8093_4a4c_6acd_ae70, "All"), "layers"),
];
const INVOLVEMENT_OPTIONS: [menu::Choice; 4] = [
    ("all", Word::plain("Everyone"), "users"),
    ("assigned", Word::plain("Assigned to me"), "user-check"),
    ("authored", Word::plain("Opened by me"), "pen-line"),
    ("mentioned", Word::plain("Mentioning me"), "at-sign"),
];
const SORT_OPTIONS: [menu::Choice; 2] = [
    ("updated", Word::plain("Recently updated"), "clock"),
    (
        "created",
        Word::meaning(0xb09a_d1ea_73a1_d76c, "Newest"),
        "calendar-arrow-down",
    ),
];
/// `VISIBLE_CHOICES` of the label and assignee pickers.
const VISIBLE_CHOICES: usize = 30;
/// The Projects submenu gets a search field past this many projects.
const PROJECT_SEARCH_THRESHOLD: usize = 8;
/// `ISSUE_CANDIDATES_QUERY_MAX_LENGTH`.
const CANDIDATES_QUERY_MAX: usize = 320;
/// The server takes at most this many labels (`IssueListInput.labels`).
const LABELS_MAX: usize = 20;
/// The list keeps this much width when the panel opens (`RightPanelTabs` clamps to it).
const LIST_MIN_WIDTH: f32 = 360.;

/// A picked issue (`IssueRef` with its host): what the panel reads.
#[derive(Clone, Debug, PartialEq)]
struct IssueRef {
    project_id: String,
    tracker: String,
    host: String,
    scope: String,
    key: String,
}

impl IssueRef {
    fn of(entry: &Value) -> Option<Self> {
        Some(Self {
            project_id: entry["projectId"].as_str()?.to_owned(),
            tracker: entry["tracker"].as_str()?.to_owned(),
            host: entry["host"].as_str().unwrap_or_default().to_owned(),
            scope: entry["scope"].as_str()?.to_owned(),
            key: entry["key"].as_str()?.to_owned(),
        })
    }

    fn input(&self) -> Value {
        let mut input = json!({
            "projectId": self.project_id,
            "tracker": self.tracker,
            "scope": self.scope,
            "key": self.key,
        });
        if !self.host.is_empty() {
            input["host"] = json!(self.host);
        }
        input
    }
}

/// `useIssueFilterCandidates` merged over the list's scopes.
#[derive(Default)]
struct Candidates {
    /// The scopes read, so a new listing with the same scopes reads nothing again.
    scopes: Vec<Value>,
    pending: bool,
    failed: bool,
    truncated: bool,
    labels: Vec<Value>,
    assignees: Vec<Value>,
    /// The scopes whose tracker searches people by text (`assigneeSearch`).
    search: Vec<Value>,
}

/// What the panel is editing in place.
#[derive(Clone, Copy, PartialEq)]
enum Edit {
    Title,
    Body,
}

/// The panel's candidate pickers (`IssueLabelPicker`, `IssueAssigneePicker`).
#[derive(Clone, Copy, PartialEq)]
enum Picker {
    Labels,
    Assignees,
}

#[derive(Clone, Copy, PartialEq)]
enum Menu {
    Sort,
    Filters,
    Views,
    Host,
    State,
}

pub struct IssuesView {
    session: Entity<Session>,
    /// Only the picked issue, without the list (`IssueDetailPanel` beside a workflow run).
    alone: bool,
    search: Entity<InputState>,
    /// The search the list was read with (`useDebouncedValue(q, 300)`).
    query: String,
    /// The picked issue's machine lets this app only read it.
    write_denied: bool,
    debounce: Option<Task<()>>,
    /// `status`: open, closed or all.
    state: &'static str,
    /// `who`: all, assigned, authored or mentioned.
    who: &'static str,
    /// `order`: updated or created.
    order: &'static str,
    host: Option<String>,
    /// `label`: labels every row carries.
    labels: Vec<String>,
    assignee: Option<String>,
    /// `hideProjects`: (environment, project) pairs left out of the list.
    hidden: Vec<(String, String)>,
    submenus: menu::Submenus,
    saved: saved_views::SavedViews,
    /// The open searchable submenu's field.
    facet_query: Entity<InputState>,
    facet_debounce: Option<Task<()>>,
    candidates: Candidates,
    candidates_task: Option<Task<()>>,
    /// The trackers' own people search for the typed text: the text and what it found.
    searched: Option<(String, Result<Vec<Value>, ()>)>,
    searched_task: Option<Task<()>>,
    /// Each machine's listing, with the pages "Load more" added.
    answers: BTreeMap<ServerKey, Value>,
    /// The machines the last listing asked.
    asked: Vec<ServerKey>,
    pending: usize,
    error: Option<String>,
    list_tasks: Vec<Task<()>>,
    /// The machine and tracker host whose next page is being read.
    loading_more: Option<(ServerKey, String)>,
    menu: Option<Menu>,
    over_trigger: bool,
    selected: Option<IssueRef>,
    panel_open: bool,
    slide: crate::motion::Slide<()>,
    detail: Option<Value>,
    runs_about: Entity<crate::workflows::RunsAbout>,
    detail_loading: bool,
    detail_error: Option<String>,
    detail_task: Option<Task<()>>,
    description_open: bool,
    linked_open: bool,
    activity_open: bool,
    linked_threads: usize,
    editing: Option<Edit>,
    title_draft: Entity<InputState>,
    body_draft: Entity<TextareaState>,
    /// Whether the open title or body editor holds focus (read each frame in `render`).
    draft_focused: bool,
    body_preview: bool,
    saving: bool,
    write_task: Option<Task<()>>,
    candidates_open: Option<Picker>,
    candidates_query: Entity<InputState>,
    /// `issues.candidates` for the shown issue's scope.
    issue_candidates: Option<Result<Value, String>>,
    /// The tracker's own people search: the text and what it found.
    issue_people: Option<(String, Result<Vec<Value>, String>)>,
    issue_candidates_task: Option<Task<()>>,
    people_task: Option<Task<()>>,
    /// Rows toggled since the picker opened: the key and whether it is now picked.
    picks: Vec<(String, bool)>,
    over_candidates_trigger: bool,
    /// The reaction bar whose picker is open.
    reacting: Option<String>,
    /// Older comments read so far, and the cursor past them (`None` until a page is read).
    older: Vec<Value>,
    older_next: Option<Option<String>>,
    loading_older: bool,
    older_task: Option<Task<()>>,
    comment: Entity<TextareaState>,
    /// Dictation into it.
    voice: Field,
    sending: bool,
    picker: Option<Entity<InputState>>,
    list_scroll: ScrollHandle,
    detail_scroll: ScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl IssuesView {
    /// The open issue's link, once it has loaded.
    pub fn open_url(&self) -> Option<&str> {
        self.detail.as_ref()?["url"]
            .as_str()
            .filter(|url| !url.is_empty())
    }

    pub fn new(session: Entity<Session>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut this = Self::unread(session, window, cx);
        this.load(cx);
        this
    }

    /// The picked issue's state, once read.
    pub fn state_glyph(&self, theme: &Theme) -> Option<(&'static str, Hsla)> {
        let detail = self.detail.as_ref()?;
        Some(state_glyph(&detail["state"], theme))
    }

    /// One issue on its own: `entry` holds what is known of it, as a list row does.
    pub fn single(
        session: Entity<Session>,
        entry: Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self::unread(session, window, cx);
        this.alone = true;
        this.select(entry, cx);
        this
    }

    fn unread(session: Entity<Session>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(t("Search issues")));
        let comment = cx.new(|cx| TextareaState::new(window, cx).auto_grow(1, 12));
        let facet_query = cx.new(|cx| InputState::new(window, cx).placeholder(t("Search")));
        let title_draft = cx.new(|cx| InputState::new(window, cx));
        let body_draft = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(6, 20)
                .placeholder(t("Description"))
        });
        let candidates_query = cx.new(|cx| InputState::new(window, cx).placeholder(t("Search")));
        let subscriptions = vec![
            cx.subscribe_in(
                &title_draft,
                window,
                |this, _, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.save_title(window, cx);
                    }
                },
            ),
            cx.observe(&session, |this, session, cx| {
                let listed = !this.alone && session.read(cx).page == Page::Issues;
                if listed && this.targets(cx) != this.asked {
                    this.load(cx);
                }
            }),
            cx.subscribe(&candidates_query, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                    if this.candidates_open == Some(Picker::Assignees) {
                        this.facet_debounce = Some(cx.spawn(async move |this, cx| {
                            cx.background_executor()
                                .timer(Duration::from_millis(250))
                                .await;
                            let _ = this.update(cx, IssuesView::search_issue_people);
                        }));
                    }
                }
            }),
            cx.subscribe(&facet_query, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                    if this.submenus.is_open("assignee") {
                        this.facet_debounce = Some(cx.spawn(async move |this, cx| {
                            cx.background_executor()
                                .timer(Duration::from_millis(250))
                                .await;
                            let _ = this.update(cx, IssuesView::search_people);
                        }));
                    }
                }
            }),
            cx.subscribe(&search, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.debounce_query(cx);
                } else if matches!(event, InputEvent::PressEnter { .. }) {
                    this.query = this.search.read(cx).value().trim().to_owned();
                    this.load(cx);
                }
            }),
            cx.subscribe_in(
                &comment,
                window,
                |this, _, event: &InputEvent, window, cx| match event {
                    InputEvent::PressEnter {
                        secondary: true,
                        shift: false,
                    } => this.send_comment(window, cx),
                    InputEvent::Change => cx.notify(),
                    _ => {}
                },
            ),
        ];
        Self {
            voice: Field::new(comment.clone(), cx),
            runs_about: cx.new(|_| crate::workflows::RunsAbout::new(session.clone())),
            session,
            alone: false,
            search,
            query: String::new(),
            write_denied: false,
            debounce: None,
            state: "open",
            who: "all",
            order: "updated",
            host: None,
            labels: Vec::new(),
            assignee: None,
            hidden: Vec::new(),
            submenus: menu::Submenus::default(),
            saved: saved_views::SavedViews::new(&saved_views::ISSUES, window, cx),
            facet_query,
            facet_debounce: None,
            candidates: Candidates::default(),
            candidates_task: None,
            searched: None,
            searched_task: None,
            answers: BTreeMap::new(),
            asked: Vec::new(),
            pending: 0,
            error: None,
            list_tasks: Vec::new(),
            loading_more: None,
            menu: None,
            over_trigger: false,
            selected: None,
            panel_open: false,
            slide: crate::motion::Slide::default(),
            detail: None,
            detail_loading: false,
            detail_error: None,
            detail_task: None,
            description_open: true,
            linked_open: true,
            activity_open: true,
            linked_threads: 0,
            editing: None,
            title_draft,
            body_draft,
            body_preview: false,
            saving: false,
            draft_focused: false,
            write_task: None,
            candidates_open: None,
            candidates_query,
            issue_candidates: None,
            issue_people: None,
            issue_candidates_task: None,
            people_task: None,
            picks: Vec::new(),
            over_candidates_trigger: false,
            reacting: None,
            older: Vec::new(),
            older_next: None,
            loading_older: false,
            older_task: None,
            comment,
            sending: false,
            picker: None,
            list_scroll: ScrollHandle::new(),
            detail_scroll: ScrollHandle::new(),
            _subscriptions: subscriptions,
        }
    }

    fn debounce_query(&mut self, cx: &mut Context<Self>) {
        self.debounce = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(300))
                .await;
            let _ = this.update(cx, |this, cx| {
                let query = this.search.read(cx).value().trim().to_owned();
                if query != this.query {
                    this.query = query;
                    this.load(cx);
                }
            });
        }));
        cx.notify();
    }

    /// The machine the picked issue's project is on.
    fn machine<'a>(&self, cx: &'a App) -> &'a Machine {
        let session = self.session.read(cx);
        match &self.selected {
            Some(reference) => session.machine_of_project(&reference.project_id),
            None => session,
        }
    }

    fn client(&self, cx: &App) -> Option<t3_client::Client> {
        self.machine(cx).client().cloned()
    }

    /// The machines that list issues.
    fn machines<'a>(&self, session: &'a Session) -> Vec<&'a Machine> {
        let mut machines = session.connected_machines();
        machines.retain(|machine| machine.supports("issues"));
        machines
    }

    /// `issueFilterProjects`.
    fn projects<'a>(&self, session: &'a Session) -> Vec<&'a ProjectShell> {
        let machines: Vec<_> = self.machines(session).iter().map(|held| held.key).collect();
        let projects = session.shell.projects.iter();
        projects
            .filter(|project| machines.contains(&project.server))
            .collect()
    }

    /// `issueListTargets`: a machine with every project hidden is not read.
    fn targets(&self, cx: &App) -> Vec<ServerKey> {
        let session = self.session.read(cx);
        let machines = self.machines(session).into_iter();
        let wanted = machines.filter(|machine| {
            let projects = session.shell.projects.iter();
            let mut own = projects.filter(|project| project.server == machine.key);
            let empty = own.clone().next().is_none();
            empty || !own.all(|project| self.is_hidden(&project.id))
        });
        wanted.map(|machine| machine.key).collect()
    }

    fn is_hidden(&self, project: &str) -> bool {
        self.hidden.iter().any(|(_, hidden)| hidden == project)
    }

    /// `IssueListInput` for one machine.
    fn input(&self, server: ServerKey, cx: &App) -> Value {
        let mut input = json!({ "state": self.state, "involvement": self.who, "limit": PAGE_SIZE });
        if let Some(host) = &self.host {
            input["host"] = json!(host);
        }
        if !self.query.is_empty() {
            input["query"] = json!(self.query);
        }
        if self.order == "created" {
            input["sort"] = json!("created");
        }
        if !self.labels.is_empty() {
            input["labels"] = json!(self.labels);
        }
        if let Some(assignee) = &self.assignee {
            input["assignee"] = json!(assignee);
        }
        let environment = self.session.read(cx).machine(server).environment_id();
        let hidden = self.hidden.iter();
        let hidden: Vec<&String> = hidden
            .filter(|(held, _)| Some(held.as_str()) == environment)
            .map(|(_, id)| id)
            .collect();
        if !hidden.is_empty() {
            input["excludeProjectIds"] = json!(hidden);
        }
        input
    }

    /// `issues.list` from every machine.
    pub fn load(&mut self, cx: &mut Context<Self>) {
        let targets = self.targets(cx);
        self.answers.retain(|server, _| targets.contains(server));
        self.error = None;
        self.loading_more = None;
        self.list_tasks.clear();
        for &server in &targets {
            let input = self.input(server, cx);
            let request = self.session.read(cx).call_on(server, "issues.list", input);
            self.list_tasks.push(cx.spawn(async move |this, cx| {
                let result = request.await;
                let _ = this.update(cx, |this, cx| {
                    this.pending -= 1;
                    match result {
                        Ok(answer) => {
                            this.answers.insert(server, answer);
                        }
                        Err(error) => this.error = Some(error.message),
                    }
                    if this.menu == Some(Menu::Filters)
                        && this.filter_scopes() != this.candidates.scopes
                    {
                        this.read_candidates(cx);
                    }
                    cx.notify();
                });
            }));
        }
        self.pending = targets.len();
        self.asked = targets;
        cx.notify();
    }

    /// Carries one tracker's rows of one machine on from their cursors.
    fn load_more(&mut self, server: ServerKey, host: String, cx: &mut Context<Self>) {
        let cursors = self.cursors(server, &host);
        if cursors.is_empty() || self.loading_more.is_some() {
            return;
        }
        let mut input = self.input(server, cx);
        input["cursors"] = Value::Object(cursors.clone());
        let request = self.session.read(cx).call_on(server, "issues.list", input);
        self.loading_more = Some((server, host));
        self.list_tasks.push(cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| {
                this.loading_more = None;
                match (result, this.answers.get_mut(&server)) {
                    (Ok(page), Some(answer)) => append_page(answer, page, &cursors),
                    (Err(error), _) => {
                        let title = t("The next page failed.");
                        failed(title, error.message, cx);
                    }
                    _ => {}
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// Where a tracker's scopes on one machine carry on.
    fn cursors(&self, server: ServerKey, host: &str) -> serde_json::Map<String, Value> {
        let answer = self.answers.get(&server);
        let held = answer.and_then(|answer| answer["nextCursors"].as_object());
        let prefix = format!("{host} ");
        (held.into_iter().flatten())
            .filter(|(scope, _)| scope.starts_with(&prefix))
            .map(|(scope, cursor)| (scope.clone(), cursor.clone()))
            .collect()
    }

    /// Every machine's trackers once, one that can be read before the same one that cannot.
    fn trackers(&self) -> Vec<&Value> {
        let mut trackers: Vec<&Value> = Vec::new();
        let answers = self.answers.values();
        for tracker in answers
            .filter_map(|answer| answer["trackers"].as_array())
            .flatten()
        {
            let same = |held: &&Value| {
                held["tracker"] == tracker["tracker"] && held["host"] == tracker["host"]
            };
            match trackers.iter().position(same) {
                None => trackers.push(tracker),
                Some(at) if trackers[at]["configured"] == false => trackers[at] = tracker,
                Some(_) => {}
            }
        }
        let text = |value: &Value| value.as_str().unwrap_or_default().to_lowercase();
        trackers.sort_by_cached_key(|tracker| (text(&tracker["tracker"]), text(&tracker["host"])));
        trackers
    }

    /// "<project>: <why>" of each project a tracker could not list. One that names no tracker
    /// of the page is shown with the first.
    fn project_errors(&self, tracker: &Value, trackers: &[&Value]) -> Vec<String> {
        let mut errors = Vec::new();
        for error in (self.answers.values())
            .filter_map(|answer| answer["errors"].as_array())
            .flatten()
        {
            let project = error["projectId"].as_str().unwrap_or_default();
            if self.is_hidden(project) {
                continue;
            }
            let lists = |tracker: &Value| {
                let projects = tracker["projectIds"].as_array().into_iter().flatten();
                projects.into_iter().any(|id| id.as_str() == Some(project))
            };
            let owner = trackers.iter().find(|tracker| lists(tracker));
            if owner
                .or(trackers.first())
                .is_none_or(|owner| **owner != *tracker)
            {
                continue;
            }
            let text = |key: &str| error[key].as_str().unwrap_or_default();
            let line = format!("{}: {}", text("projectTitle"), text("message"));
            if !errors.contains(&line) {
                errors.push(line);
            }
        }
        errors
    }

    /// Every machine's rows, an issue that several have once, newest first.
    fn entries(&self) -> Vec<Value> {
        let mut listed = HashSet::new();
        let answers = self.answers.values();
        let mut entries: Vec<&Value> = answers
            .filter_map(|answer| answer["entries"].as_array())
            .flatten()
            .filter(|entry| entry["url"].as_str().is_none_or(|url| listed.insert(url)))
            .filter(|entry| !(entry["projectId"].as_str()).is_some_and(|id| self.is_hidden(id)))
            .collect();
        let date = if self.order == "created" {
            "createdAt"
        } else {
            "updatedAt"
        };
        entries.sort_by(|a, b| b[date].as_str().cmp(&a[date].as_str()));
        entries.into_iter().cloned().collect()
    }

    /// Picks a row: the panel opens on it (`openIssue`).
    #[cfg_attr(not(automation), allow(dead_code))]
    pub fn select_index(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(entry) = self.entries().get(index) {
            self.select(entry.clone(), cx);
        }
    }

    pub fn select(&mut self, entry: Value, cx: &mut Context<Self>) {
        let Some(reference) = IssueRef::of(&entry) else {
            return;
        };
        self.panel_open = true;
        if self.selected.as_ref() == Some(&reference) {
            cx.notify();
            return;
        }
        self.selected = Some(reference);
        self.editing = None;
        self.candidates_open = None;
        self.reacting = None;
        self.forget_older();
        // The list row stands in until the detail answers (`listEntry`).
        self.detail = Some(entry);
        self.detail_error = None;
        self.linked_threads = 0;
        self.detail_scroll = ScrollHandle::new();
        self.load_detail(false, cx);
    }

    fn load_detail(&mut self, refresh: bool, cx: &mut Context<Self>) {
        let (Some(reference), Some(client)) = (self.selected.clone(), self.client(cx)) else {
            return;
        };
        let mut input = reference.input();
        if refresh {
            input["refresh"] = json!(true);
        }
        let mut key = json!({
            "tracker": reference.tracker,
            "host": reference.host,
            "scope": reference.scope,
            "key": reference.key,
        });
        self.detail_loading = true;
        let request = bridge::spawn(async move {
            let detail = client.call::<Value>("issues.detail", input).await;
            if key["host"] == ""
                && let Ok(detail) = &detail
            {
                key["host"] = detail["host"].clone();
            }
            let threads = client.call::<Value>("issues.linkedThreads", key).await;
            (detail, threads)
        });
        self.detail_task = Some(cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| {
                this.detail_loading = false;
                match result {
                    Some((Ok(detail), threads)) => {
                        // A fresh read starts the comment pages again (`createIssueCommentPager`).
                        this.forget_older();
                        let mut issue = reference.input();
                        if issue["host"].is_null() {
                            issue["host"] = detail["host"].clone();
                        }
                        let about = json!({"subject": detail["url"], "issue": issue});
                        let server = this.machine(cx).key;
                        this.runs_about
                            .update(cx, |runs, cx| runs.show(server, about, cx));
                        this.detail = Some(detail);
                        this.detail_error = None;
                        this.linked_threads = threads
                            .ok()
                            .and_then(|value| value["threads"].as_array().map(Vec::len))
                            .unwrap_or(0);
                    }
                    Some((Err(error), _)) => this.detail_error = Some(error.to_string()),
                    None => this.detail_error = Some("The server did not answer.".into()),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn forget_older(&mut self) {
        self.older.clear();
        self.older_next = None;
        self.loading_older = false;
        self.older_task = None;
    }

    /// The cursor of the next older page: past the pages read, else the detail's own.
    fn older_cursor(&self) -> Option<String> {
        match &self.older_next {
            Some(next) => next.clone(),
            None => self
                .detail
                .as_ref()
                .and_then(|detail| detail["commentsCursor"].as_str())
                .map(str::to_owned),
        }
    }

    /// `pager.loadOlder`: `issues.comments` past the cursor, prepended to what is shown.
    fn load_older(&mut self, cx: &mut Context<Self>) {
        let (Some(reference), Some(client), Some(cursor)) =
            (self.selected.clone(), self.client(cx), self.older_cursor())
        else {
            return;
        };
        if self.loading_older || self.detail_loading {
            return;
        }
        let mut input = reference.input();
        input["cursor"] = json!(cursor);
        self.loading_older = true;
        let request =
            bridge::spawn(async move { client.call::<Value>("issues.comments", input).await });
        self.older_task = Some(cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| {
                this.loading_older = false;
                match result {
                    Some(Ok(page)) => {
                        let mut older: Vec<Value> =
                            page["comments"].as_array().cloned().unwrap_or_default();
                        older.retain(|comment| {
                            !this.older.iter().any(|held| held["id"] == comment["id"])
                        });
                        older.append(&mut this.older);
                        this.older = older;
                        this.older_next = Some(page["nextCursor"].as_str().map(str::to_owned));
                    }
                    _ => failed(t("Older comments could not be read"), String::new(), cx),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// `issueWriteAccess`, for a viewer holding the write scope.
    fn may(&self, detail: &Value, what: &str) -> bool {
        !self.write_denied
            && detail["writable"] != false
            && detail["capabilities"][what] == true
            && (what == "reactions" || detail["viewerPermissions"][what] == true)
    }

    fn start_edit(&mut self, edit: Edit, window: &mut Window, cx: &mut Context<Self>) {
        let Some(detail) = self.detail.as_ref() else {
            return;
        };
        if edit == Edit::Title {
            let title = detail["title"].as_str().unwrap_or_default().to_owned();
            self.title_draft
                .update(cx, |input, cx| input.set_value(title, window, cx));
            let handle = self.title_draft.read(cx).focus_handle(cx);
            window.focus(&handle, cx);
        } else {
            let body = detail["body"].as_str().unwrap_or_default().to_owned();
            self.body_draft
                .update(cx, |input, cx| input.set_value(body, window, cx));
            self.body_preview = false;
            let handle = self.body_draft.read(cx).focus_handle(cx);
            window.focus(&handle, cx);
        }
        self.editing = Some(edit);
        cx.notify();
    }

    fn cancel_edit(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if !self.saving {
            self.editing = None;
            cx.notify();
        }
    }

    fn save_title(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = self.title_draft.read(cx).value().trim().to_owned();
        let current = self
            .detail
            .as_ref()
            .and_then(|detail| detail["title"].as_str())
            .unwrap_or_default();
        if next.is_empty() || next == current {
            self.cancel_edit(window, cx);
            return;
        }
        self.write(
            json!({ "title": next }),
            t("The issue could not be updated"),
            true,
            cx,
        );
    }

    fn save_body(&mut self, cx: &mut Context<Self>) {
        let next = self.body_draft.read(cx).value().to_string();
        self.write(
            json!({ "body": next }),
            t("The issue could not be updated"),
            true,
            cx,
        );
    }

    /// `issues.update` with `patch`, then the detail and the list read again.
    fn write(&mut self, patch: Value, failure: &'static str, edit: bool, cx: &mut Context<Self>) {
        let (Some(reference), Some(client)) = (self.selected.clone(), self.client(cx)) else {
            return;
        };
        if edit && self.saving {
            return;
        }
        let mut input = reference.input();
        if let (Some(input), Some(patch)) = (input.as_object_mut(), patch.as_object()) {
            input.extend(patch.clone());
        }
        if edit {
            self.saving = true;
        }
        let request =
            bridge::spawn(async move { client.call::<Value>("issues.update", input).await });
        self.write_task = Some(cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| {
                if edit {
                    this.saving = false;
                }
                match result {
                    Some(Ok(_)) => {
                        if edit {
                            this.editing = None;
                        }
                        this.load_detail(true, cx);
                        this.load(cx);
                    }
                    Some(Err(error)) => failed(failure, error.to_string(), cx),
                    None => failed(failure, t("The tracker refused it.").into(), cx),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// `issues.react` on the issue, or on one comment.
    fn react(
        &mut self,
        subject: Option<String>,
        content: &'static str,
        reacted: bool,
        cx: &mut Context<Self>,
    ) {
        let (Some(reference), Some(client)) = (self.selected.clone(), self.client(cx)) else {
            return;
        };
        let mut input = reference.input();
        if let Some(subject) = subject {
            input["subjectId"] = json!(subject);
        }
        input["content"] = json!(content);
        input["reacted"] = json!(reacted);
        let request =
            bridge::spawn(async move { client.call::<Value>("issues.react", input).await });
        self.write_task = Some(cx.spawn(async move |this, cx| {
            let result = request.await;
            // `ReactionBar` reports a failure without the reason.
            let _ = this.update(cx, |this, cx| match result {
                Some(Ok(_)) => this.load_detail(true, cx),
                _ => failed(t("The reaction could not be saved"), String::new(), cx),
            });
        }));
    }

    fn toggle_candidates(&mut self, picker: Picker, window: &mut Window, cx: &mut Context<Self>) {
        if self.candidates_open == Some(picker) {
            self.close_candidates(cx);
            return;
        }
        if self.candidates_open.is_some() {
            self.close_candidates(cx);
        }
        let (Some(reference), Some(client)) = (self.selected.clone(), self.client(cx)) else {
            return;
        };
        self.candidates_open = Some(picker);
        self.picks.clear();
        self.issue_people = None;
        self.candidates_query.update(cx, |input, cx| {
            input.set_value(String::new(), window, cx);
            input.set_placeholder(
                if picker == Picker::Labels {
                    t("Search labels")
                } else {
                    t("Search people")
                },
                window,
                cx,
            );
        });
        let mut input = reference.input();
        if let Some(input) = input.as_object_mut() {
            input.remove("key");
        }
        let request =
            bridge::spawn(async move { client.call::<Value>("issues.candidates", input).await });
        self.issue_candidates = None;
        self.issue_candidates_task = Some(cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| {
                this.issue_candidates = Some(match result {
                    Some(Ok(answer)) => Ok(answer),
                    Some(Err(error)) => Err(error.to_string()),
                    None => Err(String::new()),
                });
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// The tracker's own people search for the typed text (`assigneeSearch`).
    fn search_issue_people(&mut self, cx: &mut Context<Self>) {
        let query = self.candidates_query.read(cx).value().trim().to_owned();
        let searchable =
            matches!(&self.issue_candidates, Some(Ok(answer)) if answer["assigneeSearch"] == true);
        let (Some(reference), Some(client)) = (self.selected.clone(), self.client(cx)) else {
            return;
        };
        if !searchable || query.is_empty() || query.chars().count() > CANDIDATES_QUERY_MAX {
            self.issue_people = None;
            self.people_task = None;
            cx.notify();
            return;
        }
        let mut input = reference.input();
        if let Some(input) = input.as_object_mut() {
            input.remove("key");
        }
        input["query"] = json!(query);
        let request =
            bridge::spawn(async move { client.call::<Value>("issues.candidates", input).await });
        self.people_task = Some(cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| {
                let found = match result {
                    Some(Ok(answer)) => {
                        Ok(answer["assignees"].as_array().cloned().unwrap_or_default())
                    }
                    Some(Err(error)) => Err(error.to_string()),
                    None => Err(String::new()),
                };
                this.issue_people = Some((query, found));
                cx.notify();
            });
        }));
    }

    /// What the issue holds now: label names or assignee logins.
    fn applied(&self, picker: Picker) -> Vec<String> {
        let Some(detail) = &self.detail else {
            return Vec::new();
        };
        let (list, field) = match picker {
            Picker::Labels => (&detail["labels"], "name"),
            Picker::Assignees => (&detail["assignees"], "login"),
        };
        list.as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| item[field].as_str().map(str::to_owned))
            .collect()
    }

    fn picked(&self, picker: Picker, key: &str) -> bool {
        self.picks
            .iter()
            .find(|(held, _)| held == key)
            .map(|(_, picked)| *picked)
            .unwrap_or_else(|| self.applied(picker).iter().any(|held| held == key))
    }

    fn toggle_pick(&mut self, key: String, cx: &mut Context<Self>) {
        let Some(picker) = self.candidates_open else {
            return;
        };
        let next = !self.picked(picker, &key);
        self.picks.retain(|(held, _)| *held != key);
        self.picks.push((key, next));
        cx.notify();
    }

    /// The open picker's rows: each candidate's key and the candidate.
    fn candidate_rows(&self, cx: &App) -> Vec<(String, Value)> {
        let (Some(picker), Some(Ok(answer))) = (self.candidates_open, &self.issue_candidates)
        else {
            return Vec::new();
        };
        let query = self.candidates_query.read(cx).value().trim().to_owned();
        let needle = query.to_lowercase();
        match picker {
            Picker::Labels => answer["labels"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|label| matches_query(&needle, &[&label["name"], &label["description"]]))
                .map(|label| {
                    (
                        label["name"].as_str().unwrap_or_default().to_owned(),
                        label.clone(),
                    )
                })
                .collect(),
            Picker::Assignees => {
                let searched = match &self.issue_people {
                    Some((held, Ok(people))) if *held == query => people.clone(),
                    _ => Vec::new(),
                };
                let known = answer["assignees"].as_array().cloned().unwrap_or_default();
                assignee_choices(&known, None, &query, &searched)
                    .into_iter()
                    .map(|actor| {
                        (
                            actor["login"].as_str().unwrap_or_default().to_owned(),
                            actor,
                        )
                    })
                    .collect()
            }
        }
    }

    /// Closing a picker writes what it changed (`issueWriteAfterPicks`).
    fn close_candidates(&mut self, cx: &mut Context<Self>) {
        let Some(picker) = self.candidates_open.take() else {
            return;
        };
        let applied = self.applied(picker);
        let mut next = applied.clone();
        for (key, picked) in std::mem::take(&mut self.picks) {
            let held = next.iter().position(|item| *item == key);
            match (picked, held) {
                (true, None) => next.push(key),
                (false, Some(index)) => {
                    next.remove(index);
                }
                _ => {}
            }
        }
        let mut sorted_next = next.clone();
        sorted_next.sort();
        let mut sorted_applied = applied;
        sorted_applied.sort();
        if sorted_next != sorted_applied {
            match picker {
                Picker::Labels => self.write(
                    json!({ "labels": next }),
                    t("Could not change labels"),
                    false,
                    cx,
                ),
                Picker::Assignees => self.write(
                    json!({ "assignees": next }),
                    t("Could not change assignees"),
                    false,
                    cx,
                ),
            }
        }
        cx.notify();
    }

    fn toggle_menu(&mut self, menu: Menu, cx: &mut Context<Self>) {
        self.menu = (self.menu != Some(menu)).then_some(menu);
        self.submenus.close();
        // The pickers' choices are read when the menu opens, not with every listing.
        if self.menu == Some(Menu::Filters) && self.filter_scopes() != self.candidates.scopes {
            self.read_candidates(cx);
        }
        cx.notify();
    }

    fn close_menu(&mut self) {
        self.menu = None;
        self.submenus.close();
    }

    #[cfg_attr(not(automation), allow(dead_code))]
    pub fn automation(
        &mut self,
        verb: &str,
        rest: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match verb {
            "select" => self.select_index(rest.parse().unwrap_or(0), cx),
            "menu" => {
                let menu = match rest {
                    "sort" => Menu::Sort,
                    "filters" => Menu::Filters,
                    "views" => Menu::Views,
                    "host" => Menu::Host,
                    _ => Menu::State,
                };
                self.toggle_menu(menu, cx);
            }
            "search" => self.search.update(cx, |search, cx| {
                search.set_value(rest.to_owned(), window, cx);
            }),
            "state" => self.set_state(rest.to_owned(), cx),
            "filter" => {
                self.state = match rest {
                    "closed" => "closed",
                    "all" => "all",
                    _ => "open",
                };
                self.load(cx);
            }
            "comment" => {
                self.comment.update(cx, |input, cx| {
                    input.set_value(rest.to_owned(), window, cx);
                });
                cx.notify();
            }
            "send" => self.send_comment(window, cx),
            "link" => self.open_picker(window, cx),
            "link-pick" => {
                let query = self
                    .picker
                    .as_ref()
                    .map(|input| input.read(cx).value().to_string())
                    .unwrap_or_default();
                let session = self.session.read(cx);
                let rows = link_rows(session, self.machine(cx).key, &query, |thread| {
                    self.is_linked(thread)
                });
                let row = rows.unwrap_or_default().into_iter();
                if let Some(row) = row.filter(|row| !row.linked).nth(rest.parse().unwrap_or(0)) {
                    self.link_thread(row.id, cx);
                }
            }
            "close" => {
                self.panel_open = false;
                cx.notify();
            }
            // `submenu <key>`: opens a Filters submenu as a hover would.
            "submenu" => {
                let key: &'static str = match rest {
                    "state" => "state",
                    "involvement" => "involvement",
                    "projects" => "projects",
                    "labels" => "labels",
                    _ => "assignee",
                };
                self.submenus.open = Some(key.into());
                menu::HasSubmenus::submenu_opened(self, key, window, cx);
                cx.notify();
            }
            "facet" => self.facet_query.update(cx, |input, cx| {
                input.set_value(rest.to_owned(), window, cx);
            }),
            // `label <name>` / `assignee <login>`: picks as a click on that row would.
            "label" => {
                self.toggle_label(rest.to_owned());
                self.load(cx);
            }
            "assignee" => {
                self.assignee = (!rest.is_empty()).then(|| rest.to_owned());
                self.load(cx);
            }
            "hide" => {
                if let Some(project) = self
                    .session
                    .read(cx)
                    .shell
                    .projects
                    .get(rest.parse().unwrap_or(0))
                {
                    let id = project.id.clone();
                    self.toggle_hidden(id, cx);
                }
            }
            "view-save" => saved_views::open_editor(self, None, rest.to_owned(), window, cx),
            // `edit title|body [text]`: opens the editor, with the draft replaced when given.
            "edit" => {
                let (what, text) = rest.split_once(' ').unwrap_or((rest, ""));
                self.start_edit(
                    if what == "body" {
                        Edit::Body
                    } else {
                        Edit::Title
                    },
                    window,
                    cx,
                );
                if !text.is_empty() {
                    if what == "body" {
                        self.body_draft
                            .update(cx, |input, cx| input.set_value(text.to_owned(), window, cx));
                    } else {
                        self.title_draft
                            .update(cx, |input, cx| input.set_value(text.to_owned(), window, cx));
                    }
                }
            }
            "edit-save" => match self.editing {
                Some(Edit::Title) => self.save_title(window, cx),
                Some(Edit::Body) => self.save_body(cx),
                None => {}
            },
            "edit-preview" => {
                self.body_preview = !self.body_preview;
                cx.notify();
            }
            "edit-cancel" => self.cancel_edit(window, cx),
            // `pick labels|assignees`, then `pick-row <n>` and `pick-close`.
            "pick" => {
                let picker = if rest == "assignees" {
                    Picker::Assignees
                } else {
                    Picker::Labels
                };
                self.toggle_candidates(picker, window, cx);
            }
            "pick-row" => {
                let rows = self.candidate_rows(cx);
                if let Some((key, _)) = rows.get(rest.parse().unwrap_or(0)) {
                    let key = key.clone();
                    self.toggle_pick(key, cx);
                }
            }
            "pick-close" => self.close_candidates(cx),
            "react-open" => {
                self.reacting = Some(if rest.is_empty() {
                    "issue-react".into()
                } else {
                    rest.to_owned()
                });
                cx.notify();
            }
            "older" => self.load_older(cx),
            "view-confirm" => saved_views::save(self, cx),
            _ => {}
        }
    }

    /// `issues.setState` to one of the detail's `states`, then a fresh read.
    fn set_state(&mut self, state: String, cx: &mut Context<Self>) {
        self.menu = None;
        let (Some(reference), Some(client)) = (self.selected.clone(), self.client(cx)) else {
            return;
        };
        let mut input = reference.input();
        input["state"] = json!(state);
        let request =
            bridge::spawn(async move { client.call::<Value>("issues.setState", input).await });
        cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| match result {
                Some(Ok(detail)) => {
                    if detail.is_object() && detail.get("title").is_some() {
                        this.detail = Some(detail);
                    }
                    this.load_detail(true, cx);
                    this.load(cx);
                }
                Some(Err(error)) => failed("Could not change the state", error.to_string(), cx),
                None => failed("Could not change the state", String::new(), cx),
            });
        })
        .detach();
        cx.notify();
    }

    fn can_comment(&self, detail: &Value) -> bool {
        detail["viewerPermissions"]["comment"].as_bool() == Some(true)
            && !self.write_denied
            && detail["writable"].as_bool() != Some(false)
    }

    fn follow_dictation(&mut self, cx: &mut Context<Self>) {
        let server = self.machine(cx).key;
        let takes = (self.panel_open || self.alone)
            && (self.detail.as_ref()).is_some_and(|detail| self.can_comment(detail));
        let selected = self.selected.as_ref().filter(|_| takes);
        let target = selected.map(|reference| Target {
            owner: format!("issue-comment:{server}:{}", reference.input()).into(),
            server,
            project: Some(reference.project_id.clone()),
        });
        self.voice.follow(target, cx);
    }

    /// `issues.comment` with the composer's text and what is still being said
    /// (`IssueCommentComposer`).
    fn send_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.voice.submit_after(window, cx, Self::send_comment) {
            return;
        }
        let body = self.comment.read(cx).value().trim().to_owned();
        if body.is_empty() || self.sending {
            return;
        }
        let (Some(reference), Some(client)) = (self.selected.clone(), self.client(cx)) else {
            return;
        };
        let mut input = reference.input();
        input["body"] = json!(body);
        self.sending = true;
        let request =
            bridge::spawn(async move { client.call::<Value>("issues.comment", input).await });
        cx.spawn_in(window, async move |this, cx| {
            let result = request.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.sending = false;
                match result {
                    Some(Ok(_)) => {
                        this.comment
                            .update(cx, |input, cx| input.set_value("", window, cx));
                        this.load_detail(true, cx);
                    }
                    Some(Err(error)) => {
                        failed(t("Could not post the comment"), error.to_string(), cx);
                    }
                    None => failed(t("Could not post the comment"), String::new(), cx),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn open_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx
            .new(|cx| InputState::new(window, cx).placeholder(t("Search threads or projects...")));
        let handle = input.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
        cx.subscribe(&input, |_, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        })
        .detach();
        self.picker = Some(input);
        cx.notify();
    }

    /// The tracker's host; an issue opened from an old link learns it from the detail.
    fn issue_host(&self) -> Option<&str> {
        Some(self.selected.as_ref()?.host.as_str())
            .filter(|host| !host.is_empty())
            .or_else(|| self.detail.as_ref()?["host"].as_str())
    }

    /// The open thread this panel sits beside, and whether the issue is linked to it.
    fn beside_thread(&self, cx: &App) -> Option<(ThreadId, bool)> {
        let session = self.session.read(cx);
        let Selection::Thread(id) = &session.selection else {
            return None;
        };
        if !self.alone || session.page != Page::Chat {
            return None;
        }
        let thread = session.shell.threads.get(id)?;
        self.selected.as_ref()?;
        Some((id.clone(), self.is_linked(thread)))
    }

    /// Whether the open issue is among the thread's (`threadIssueKeysEqual`).
    fn is_linked(&self, thread: &ThreadShell) -> bool {
        let (Some(reference), Some(host)) = (&self.selected, self.issue_host()) else {
            return false;
        };
        let same = |link: &Value, name: &str, value: &str| {
            link[name]
                .as_str()
                .is_some_and(|text| text.trim().eq_ignore_ascii_case(value.trim()))
        };
        (thread.extra.get("issues").and_then(Value::as_array))
            .into_iter()
            .flatten()
            .any(|link| {
                same(link, "tracker", &reference.tracker)
                    && same(link, "host", host)
                    && same(link, "scope", &reference.scope)
                    && link["key"].as_str().map(str::trim) == Some(reference.key.trim())
            })
    }

    fn unlink_thread(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        let Some(reference) = &self.selected else {
            return;
        };
        let fields = json!({
            "tracker": reference.tracker,
            "host": self.issue_host(),
            "scope": reference.scope,
            "key": reference.key,
        });
        let view = cx.entity();
        self.session.update(cx, |session, cx| {
            session.thread_command(
                "thread.issue.unlink",
                &thread_id,
                fields,
                cx,
                move |_, error, cx| {
                    cx.defer(move |cx| {
                        view.update(cx, |this, cx| match error {
                            None => this.load_detail(false, cx),
                            Some(error) => failed(t("Could not unlink the issue"), error, cx),
                        });
                    });
                },
            );
        });
    }

    /// `thread.issue.link` (`source: "manual"`), then the linked-thread count re-reads.
    fn link_thread(&mut self, thread_id: String, cx: &mut Context<Self>) {
        let (Some(reference), Some(detail), Some(client)) =
            (self.selected.clone(), self.detail.clone(), self.client(cx))
        else {
            return;
        };
        let command = json!({
            "type": "thread.issue.link",
            "commandId": uuid_v4(),
            "threadId": thread_id,
            "tracker": reference.tracker,
            "host": reference.host,
            "scope": reference.scope,
            "key": reference.key,
            "projectId": reference.project_id,
            "url": detail["url"],
            "displayKey": detail["displayKey"],
            "title": detail["title"],
            "source": "manual",
            "createdAt": crate::time::iso_from_ms(crate::time::now_ms()),
        });
        self.picker = None;
        let request = bridge::spawn(async move {
            client
                .call::<Value>("orchestration.dispatchCommand", command)
                .await
        });
        cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| match result {
                Some(Ok(_)) => this.load_detail(false, cx),
                Some(Err(error)) => failed(t("Could not link the issue"), error.to_string(), cx),
                None => failed(t("Could not link the issue"), String::new(), cx),
            });
        })
        .detach();
        cx.notify();
    }

    fn panel_width(&self, window: &Window) -> gpui_kit::Pixels {
        let total = window.viewport_size().width;
        let sidebar = crate::theme::sidebar_room(window);
        let available = total - sidebar;
        (total / 2.)
            .min(available - px(LIST_MIN_WIDTH))
            .max(dp(280.))
    }
}

fn failed(title: &str, detail: String, cx: &mut Context<IssuesView>) {
    let mut toast = crate::toast::Toast::new(crate::toast::Kind::Error, title.to_owned());
    if !detail.is_empty() {
        toast = toast.description(detail);
    }
    crate::toast::show(toast, cx);
    cx.notify();
}

pub(crate) fn uuid_v4() -> String {
    uuid::Uuid::new_v4().to_string()
}

// --- presentation helpers --------------------------------------------------------------------

/// `issueStatePresentation`: open wears the open pull request's ink, closed-as-completed the
/// merged ink, closed any other way the draft's grey.
pub fn state_glyph(state: &Value, theme: &Theme) -> (&'static str, Hsla) {
    let category = state["category"].as_str().unwrap_or("open");
    let reason = state["closeReason"].as_str();
    let (_, ink) = crate::branch_toolbar::pr_state_glyph(
        match (category, reason) {
            ("open", _) => "open",
            (_, Some(reason)) if reason != "completed" => "draft",
            _ => "merged",
        },
        theme,
    );
    let glyph = match (category, reason) {
        ("open", _) => "circle-dot",
        (_, Some(reason)) if reason != "completed" => "circle-slash",
        _ => "circle-check",
    };
    (glyph, ink)
}

/// `PullRequestActorAvatar` without a loadable image: the login's first letter on `bg-muted`.
pub fn avatar(login: &str, size: f32, theme: &Theme) -> Div {
    let letter = login
        .chars()
        .next()
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "?".into());
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(size))
        .rounded_full()
        .bg(theme.muted)
        .text_size(dp(10.))
        .line_height(dp(14.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.muted_foreground)
        .child(letter)
}

/// `PullRequestLabelChip`: the label's colour mixed into the surface and the text.
pub fn label_chip(label: &Value, large: bool, theme: &Theme) -> Option<Div> {
    let name = label["name"].as_str()?.to_owned();
    let color = label["color"]
        .as_str()
        .and_then(|hex| u32::from_str_radix(hex.trim_start_matches('#'), 16).ok());
    let chip = div()
        .flex()
        .flex_none()
        .items_center()
        .rounded(dp(4.))
        .border_1()
        .border_color(gpui_kit::transparent_black())
        .font_weight(FontWeight::MEDIUM)
        .whitespace_nowrap()
        .when(large, |chip| {
            chip.h(dp(18.)).px(dp(3.)).text_xs().line_height(dp(16.))
        })
        .when(!large, |chip| {
            chip.h(dp(16.))
                .px(dp(3.))
                .text_size(dp(10.))
                .line_height(dp(10.))
        });
    let Some(rgb) = color else {
        return Some(
            chip.bg(theme.muted)
                .text_color(theme.foreground)
                .child(name),
        );
    };
    let label: Hsla = gpui_kit::rgb(rgb).into();
    let dark = theme.is_dark();
    let bg = label.opacity(if dark { 0.12 } else { 0.08 });
    let ink = mix_srgb(label, theme.foreground, if dark { 0.45 } else { 0.3 });
    Some(chip.bg(bg).text_color(ink).child(name))
}

/// `color-mix(in srgb, a p%, b)`.
pub(crate) fn mix_srgb(a: Hsla, b: Hsla, p: f32) -> Hsla {
    let a = a.to_rgb();
    let b = b.to_rgb();
    gpui_kit::Rgba {
        r: a.r * p + b.r * (1. - p),
        g: a.g * p + b.g * (1. - p),
        b: a.b * p + b.b * (1. - p),
        a: 1.,
    }
    .into()
}

/// `Button variant="outline"` at the default size: 32px, 14px medium text, a 16px icon.
pub fn page_button(
    id: impl Into<ElementId>,
    icon_name: &'static str,
    label: Option<&str>,
    theme: &Theme,
) -> Stateful<Div> {
    let lead = icon(icon_name, dp(16.), theme.muted_foreground).mx(dp(-2.));
    marked_button(id, lead, label, theme)
}

/// [`page_button`] led by any mark.
pub fn marked_button(
    id: impl Into<ElementId>,
    lead: impl IntoElement,
    label: Option<&str>,
    theme: &Theme,
) -> Stateful<Div> {
    let hover = if theme.is_dark() {
        fade(theme.input, 0.64)
    } else {
        theme.accent
    };
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .gap_2()
        .h(dp(32.))
        .when(label.is_some(), |button| button.px(dp(11.)))
        .when(label.is_none(), |button| button.w(dp(32.)))
        .rounded(radius())
        .border_1()
        .border_color(theme.input)
        .bg(field_bg(theme))
        .shadow(shadow_xs(theme))
        .text_sm()
        .line_height(dp(20.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.foreground)
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .child(lead)
        .children(label.map(|label| SharedString::from(label.to_owned())))
}

/// A 24px ghost icon button (`size="icon-xs" variant="ghost"`).
pub(crate) fn icon_button(
    id: impl Into<ElementId>,
    icon_name: &'static str,
    label: &'static str,
    theme: &Theme,
) -> Stateful<Div> {
    let hover = theme.accent;
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(dp(24.))
        .rounded(dp(6.))
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .tip(label)
        .child(icon(icon_name, dp(14.), theme.muted_foreground))
}

pub(crate) fn dot(theme: &Theme) -> Div {
    div()
        .flex_none()
        .text_color(theme.muted_foreground.opacity(0.5))
        .child("·")
}

/// `PullRequestActorLabel`: avatar, then the login in medium foreground.
pub(crate) fn actor(login: &str, theme: &Theme) -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap(dp(6.))
        .child(avatar(login, 16., theme))
        .child(
            div()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child(login.to_owned()),
        )
}

/// `PullRequestMarkdown` renders through the chat's `ChatMarkdown`: the same code cards, file
/// chips and quotes.
pub(crate) fn markdown(id: impl Into<ElementId>, text: &str, theme: &Theme) -> AnyElement {
    div()
        .w_full()
        .min_w_0()
        .text_sm()
        .line_height(dp(22.75))
        .text_color(theme.foreground.opacity(0.9))
        .child(
            crate::thread_view::chat_markdown(id.into(), text.to_owned(), theme)
                .markdown_extensions(crate::code_block::extensions())
                .table_actions(crate::table_copy::actions),
        )
        .into_any_element()
}

/// `pullRequestReactionEmoji`.
pub(crate) fn reaction_emoji(content: &str) -> &'static str {
    match content {
        "thumbs-up" => "👍",
        "thumbs-down" => "👎",
        "laugh" => "😄",
        "hooray" => "🎉",
        "confused" => "😕",
        "heart" => "❤️",
        "rocket" => "🚀",
        "eyes" => "👀",
        _ => "•",
    }
}

// --- rendering ---------------------------------------------------------------------------------

impl IssuesView {
    fn header(&self, list_only: bool, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let available = self.selected.is_some();
        let open = self.panel_open;
        let hover = theme.accent;
        div()
            .flex()
            .flex_none()
            .items_center()
            .h(TOPBAR_HEIGHT)
            .pl(crate::theme::gutter_start())
            .pr(dp(13.))
            .bg(theme.background)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.foreground)
                    .child(t("Issues")),
            )
            .when(list_only || open, |header| {
                header.child(
                    div()
                        .id("issues-panel-toggle")
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(dp(28.))
                        .rounded(radius())
                        .when(open, |button| button.bg(theme.accent))
                        .when(available, |button| {
                            button
                                .cursor_pointer()
                                .hover(move |style| style.bg(hover))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.panel_open = !this.panel_open;
                                    cx.notify();
                                }))
                        })
                        .tip(if available {
                            t("Toggle right panel")
                        } else {
                            t("Select an issue first")
                        })
                        .child(icon(
                            "panel-right",
                            dp(16.),
                            if available {
                                theme.muted_foreground
                            } else {
                                theme.muted_foreground.opacity(0.64)
                            },
                        )),
                )
            })
    }

    fn toolbar(
        &self,
        narrow: bool,
        facet_focused: bool,
        search_focused: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let filter_count = self.filter_count();
        let (views_name, modified) = self.saved.trigger(&self.view_preferences());
        let views_label = if modified {
            format!("{views_name} *")
        } else {
            views_name.to_string()
        };
        let track = |this: &mut Self, hovered: &bool, cx: &mut Context<Self>| {
            this.over_trigger = *hovered;
            cx.notify();
        };
        let menu_button = |menu: Menu,
                           id: &'static str,
                           icon_name: &'static str,
                           label: String,
                           chevron: bool,
                           cx: &mut Context<Self>| {
            let open = self.menu == Some(menu);
            div()
                .relative()
                .flex_none()
                .child(
                    page_button(id, icon_name, Some(&label), theme)
                        .when(open, |button| button.bg(theme.accent))
                        .when(menu == Menu::Filters && filter_count > 0, |button| {
                            button.child(
                                div()
                                    .px(dp(6.))
                                    .rounded_full()
                                    .bg(theme.muted)
                                    .text_xs()
                                    .line_height(dp(16.))
                                    .font_weight(FontWeight::NORMAL)
                                    .text_color(theme.muted_foreground)
                                    .child(filter_count.to_string()),
                            )
                        })
                        .when(chevron, |button| {
                            button.child(
                                icon("chevron-down", dp(14.), theme.muted_foreground).mx(dp(-2.)),
                            )
                        })
                        .on_hover(cx.listener(move |this, hovered, _, cx| track(this, hovered, cx)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_menu(menu, cx);
                        })),
                )
                .children(open.then(|| {
                    deferred(
                        div()
                            .absolute()
                            .top(dp(36.))
                            // `align="end"` for Filters; Host turns over at the window's edge.
                            .map(|popup| {
                                let last = menu == Menu::Host && !narrow;
                                if menu == Menu::Filters || last {
                                    popup.right_0()
                                } else {
                                    popup.left_0()
                                }
                            })
                            .child(self.menu_popup(menu, theme, facet_focused, cx)),
                    )
                    .with_priority(1)
                }))
        };
        let host_label = self
            .host
            .clone()
            .unwrap_or_else(|| crate::i18n::meaning(0x8093_4a4c_6acd_ae70, "All").into());
        let has_hosts =
            self.host.is_some() || (!self.every_project_hidden(cx) && !self.trackers().is_empty());
        let refresh = page_button("issues-refresh", "refresh-cw", None, theme)
            .tip(t("Refresh issues"))
            .on_click(cx.listener(|this, _, _, cx| this.load(cx)));
        let search = div()
            .flex()
            .items_center()
            .h(dp(34.))
            .pl(dp(9.))
            .rounded(radius())
            .border_1()
            .border_color(if search_focused {
                theme.ring
            } else {
                theme.input
            })
            .bg(field_bg(theme))
            .shadow(field_shadow(search_focused, theme))
            .text_sm()
            .child(icon("search", dp(16.), theme.muted_foreground))
            .child(
                div().flex_1().min_w_0().child(
                    Input::new(&self.search)
                        .appearance(false)
                        .h(dp(32.))
                        .pl(dp(5.))
                        .pr(dp(11.)),
                ),
            )
            .map(|search| {
                if narrow {
                    search.w_full()
                } else {
                    search.flex_1().min_w(dp(192.))
                }
            });
        let mut row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(search);
        row = row
            .child(menu_button(
                Menu::Sort,
                "issues-sort",
                "arrow-down-up",
                crate::i18n::meaning(0x690e_dedd_fdb2_26e2, "Sort").into(),
                false,
                cx,
            ))
            .child(menu_button(
                Menu::Filters,
                "issues-filters",
                "list-filter",
                t("Filters").into(),
                false,
                cx,
            ))
            .child(menu_button(
                Menu::Views,
                "issues-views",
                "bookmark",
                views_label,
                true,
                cx,
            ))
            // `hostOptions.length > 1`: "All" and at least one tracker (or a remembered host).
            .when(has_hosts, |row| {
                row.child(menu_button(
                    Menu::Host,
                    "issues-host",
                    "plug-2",
                    host_label,
                    false,
                    cx,
                ))
            })
            .child(refresh);
        row
    }

    /// The toolbar's menus (`PullRequestCompactFilterMenu`, `IssueFiltersMenu`, `FilterMenu`).
    fn menu_popup(
        &self,
        menu: Menu,
        theme: &Theme,
        facet_focused: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let body: Vec<AnyElement> = match menu {
            Menu::Sort => {
                let options = SORT_OPTIONS.iter().map(menu::PickRow::choice).collect();
                let pick = |this: &mut Self, order: Option<String>, cx: &mut Context<Self>| {
                    let order = SORT_OPTIONS
                        .iter()
                        .find(|held| Some(held.0) == order.as_deref());
                    this.order = order.unwrap_or(&SORT_OPTIONS[0]).0;
                    this.load(cx);
                };
                menu::pick_rows("sort", options, Some(self.order), false, theme, cx, pick)
            }
            Menu::Filters => self.filters_menu(theme, facet_focused, cx),
            Menu::Views => saved_views::menu_rows(self, theme, cx),
            Menu::Host => {
                let trackers = self.trackers().into_iter().map(|tracker| {
                    let kind = tracker["tracker"].as_str().unwrap_or_default().to_owned();
                    let host = tracker["host"].as_str().unwrap_or_default().to_owned();
                    let name = tracker_name(&kind);
                    let label = if name.eq_ignore_ascii_case(&host) {
                        host.clone()
                    } else {
                        format!("{name} ({host})")
                    };
                    menu::PickRow {
                        value: Some(host),
                        label: label.into(),
                        mark: Box::new(move |ink| host_mark(&kind, dp(14.), ink)),
                        unavailable: None,
                    }
                });
                let all = menu::PickRow::all(
                    crate::i18n::meaning(0x8093_4a4c_6acd_ae70, "All"),
                    "plug-2",
                );
                let options = std::iter::once(all).chain(trackers).collect();
                let pick = |this: &mut Self, host, cx: &mut Context<Self>| {
                    this.host = host;
                    this.load(cx);
                };
                let host = self.host.as_deref();
                menu::pick_rows("hosts", options, host, false, theme, cx, pick)
            }
            Menu::State => {
                let current = self
                    .detail
                    .as_ref()
                    .and_then(|detail| detail["state"]["name"].as_str())
                    .unwrap_or_default()
                    .to_owned();
                let states = self
                    .detail
                    .as_ref()
                    .and_then(|detail| detail["states"].as_array())
                    .cloned()
                    .unwrap_or_default();
                states
                    .into_iter()
                    .filter(|state| state["name"].as_str() != Some(current.as_str()))
                    .map(|state| {
                        let name = state["name"].as_str().unwrap_or_default().to_owned();
                        let (glyph, ink) = state_glyph(&state, theme);
                        let hover = theme.accent;
                        let pick = name.clone();
                        let row = div()
                            .id(ElementId::Name(format!("state-{name}").into()))
                            .flex()
                            .items_center()
                            .gap_2()
                            .h(dp(32.))
                            .px_2()
                            .rounded(dp(4.))
                            .cursor_pointer()
                            .text_sm()
                            .text_color(theme.foreground)
                            .hover(move |style| style.bg(hover))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.set_state(pick.clone(), cx);
                            }))
                            .child(icon(glyph, dp(14.), ink))
                            .child(name.clone());
                        menu::reachable(row, name, hover).into_any_element()
                    })
                    .collect()
            }
        };
        menu::surface(theme)
            .id("issues-menu")
            .on_escape(cx.listener(|this, (), _, cx| {
                this.close_menu();
                cx.notify();
            }))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                if !this.over_trigger && !this.submenus.pointer_inside() {
                    this.close_menu();
                    cx.notify();
                }
            }))
            .children(body)
            .into_any_element()
    }

    fn list_body(&self, theme: &Theme, now: i64, cx: &mut Context<Self>) -> AnyElement {
        let mark = crate::ui::empty_media("circle-dot", theme)
            .mb_6()
            .into_any_element();
        if self.every_project_hidden(cx) {
            let show_all = div()
                .id("issues-show-all-projects")
                .flex()
                .items_center()
                .h(dp(32.))
                .px(dp(11.))
                .rounded(radius())
                .border_1()
                .border_color(theme.input)
                .bg(field_bg(theme))
                .shadow(shadow_xs(theme))
                .font_weight(FontWeight::MEDIUM)
                .cursor_pointer()
                .child(t("Show all projects"))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.hidden.clear();
                    this.load(cx);
                }));
            return list_states::empty(
                mark,
                t("Every project is hidden"),
                None,
                vec![show_all],
                theme,
            );
        }
        let session = self.session.read(cx);
        let busy = self.pending > 0;
        if self.answers.is_empty() {
            let known = !session.connected_machines().is_empty();
            if known && self.machines(session).is_empty() {
                let text = t("Update this environment's T3 Code server to browse issues.");
                return list_states::unavailable(t("Issues unavailable"), text, None, theme);
            }
            let Some(error) = &self.error else {
                return list_states::ghost(7, None, theme);
            };
            let mut retry =
                list_states::action("issues-retry", "refresh-cw", t("Retry"), busy, theme);
            if !busy {
                retry = retry.on_click(cx.listener(|this, _, _, cx| this.load(cx)));
            }
            let title = t("Could not load pull requests");
            return list_states::unavailable(title, error.clone(), Some(retry), theme);
        }
        let trackers = self.trackers();
        let entries = self.entries();
        if trackers.is_empty() {
            let text = t("Add a project whose remote is on a supported tracker.");
            return list_states::empty(
                mark,
                t("No trackers to read"),
                Some(text.into()),
                vec![],
                theme,
            );
        }
        let show_tracker = trackers.len() > 1;
        let selected = self.selected.clone();
        let mut groups = Vec::new();
        for tracker in &trackers {
            let kind = tracker["tracker"].as_str().unwrap_or_default();
            let host = tracker["host"].as_str().unwrap_or_default();
            let name = tracker_name(kind);
            let count = tracker["projectCount"].as_u64().unwrap_or(0);
            let rows: Vec<&Value> = entries
                .iter()
                .filter(|entry| {
                    entry["tracker"] == tracker["tracker"] && entry["host"] == tracker["host"]
                })
                .collect();
            let scopes: HashSet<String> = rows
                .iter()
                .filter_map(|row| row["scope"].as_str().map(str::to_lowercase))
                .collect();
            let show_scope = scopes.len() > 1;
            let header = div()
                .flex()
                .min_w_0()
                .items_center()
                .gap(dp(6.))
                .px_3()
                .whitespace_nowrap()
                .text_xs()
                .line_height(dp(16.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.muted_foreground)
                .child(host_mark(kind, dp(14.), theme.muted_foreground))
                .child(div().flex_none().child(name.clone()))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_weight(FontWeight::NORMAL)
                        .child(format!(
                            "{}· {}",
                            if name.to_lowercase() != host {
                                format!("· {host} ")
                            } else {
                                String::new()
                            },
                            tr!("{count} projects", count)
                        )),
                );
            let configured = tracker["configured"].as_bool() != Some(false);
            let errors = self.project_errors(tracker, &trackers);
            let empty = configured && rows.is_empty() && errors.is_empty();
            let row_elements: Vec<AnyElement> = rows
                .iter()
                .map(|row| {
                    let selected = selected.as_ref().is_some_and(|picked| {
                        IssueRef::of(row).as_ref() == Some(picked) && self.panel_open
                    });
                    self.row(row, selected, show_scope, show_tracker, theme, now, cx)
                })
                .collect();
            let errors = errors.into_iter().map(|error| {
                let line = div().px_3().text_xs().line_height(dp(16.));
                line.text_color(theme.error_foreground).child(error)
            });
            let more: Vec<_> = (self.answers.keys())
                .filter(|server| !self.cursors(**server, host).is_empty())
                .map(|&server| {
                    let host = host.to_owned();
                    let reading = self.loading_more == Some((server, host.clone()));
                    let label = if reading {
                        t("Loading…")
                    } else {
                        t("Load more")
                    };
                    let id = SharedString::from(format!("issues-more-{server}-{host}"));
                    let button = ghost_muted_button(id, None, Some(label.into()), 28., theme);
                    let button = button.self_start();
                    if self.loading_more.is_some() {
                        return button.opacity(0.64).cursor_default();
                    }
                    button.on_click(cx.listener(move |this, _, _, cx| {
                        this.load_more(server, host.clone(), cx);
                    }))
                })
                .collect();
            let group = div()
                .flex()
                .flex_col()
                .gap_1()
                .child(header)
                .when(!configured, |group| {
                    let detail = tracker["detail"].as_str();
                    let detail = detail.unwrap_or(t("This tracker cannot be read right now."));
                    group.child(
                        div()
                            .px_3()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(detail.to_owned()),
                    )
                })
                .children(errors)
                .when(empty, |group| {
                    group.child(
                        div()
                            .px_3()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(if self.query.is_empty() {
                                t("No issues under these filters.")
                            } else {
                                t("Nothing matches that.")
                            }),
                    )
                })
                .children(row_elements)
                .children(more);
            groups.push(group);
        }
        div()
            .flex()
            .flex_col()
            .gap_6()
            .children(self.error.as_ref().map(|error| {
                let text = tr!("{} Showing the issues that loaded.", _ = error);
                let retry = |button: Stateful<Div>| {
                    button.on_click(cx.listener(|this, _, _, cx| this.load(cx)))
                };
                list_states::notice(text, retry, theme)
            }))
            .children(groups)
            .into_any_element()
    }

    /// `IssueRow`: glyph, key and title over author, labels and age.
    #[allow(clippy::too_many_arguments)]
    fn row(
        &self,
        entry: &Value,
        selected: bool,
        show_scope: bool,
        show_tracker: bool,
        theme: &Theme,
        now: i64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (glyph, ink) = state_glyph(&entry["state"], theme);
        let key = entry["displayKey"].as_str().unwrap_or_default().to_owned();
        let title = entry["title"].as_str().unwrap_or_default().to_owned();
        let author = entry["author"]["login"]
            .as_str()
            .unwrap_or("ghost")
            .to_owned();
        let assignees: Vec<String> = entry["assignees"]
            .as_array()
            .into_iter()
            .flatten()
            .take(3)
            .filter_map(|a| a["login"].as_str().map(str::to_owned))
            .collect();
        let comments = entry["commentCount"].as_u64().unwrap_or(0);
        let labels = entry["labels"].as_array().cloned().unwrap_or_default();
        let updated = entry["updatedAt"]
            .as_str()
            .map(|at| crate::time::relative_ago(at, now))
            .unwrap_or_default();
        let hover = theme.accent.opacity(0.6);
        let id = format!(
            "issue-{}-{}",
            entry["scope"].as_str().unwrap_or_default(),
            key
        );
        let pick = entry.clone();
        let wide = !self.panel_open;
        let status = div()
            .ml_auto()
            .flex()
            .flex_none()
            .items_center()
            .gap(dp(6.))
            .text_size(dp(11.))
            .line_height(dp(16.))
            .when(!assignees.is_empty(), |status| {
                status.child(
                    div()
                        .flex()
                        .children(assignees.iter().map(|login| avatar(login, 16., theme))),
                )
            })
            .when(comments > 0, |status| {
                status.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(dp(2.))
                        .child(icon("message-square", dp(12.), theme.foreground))
                        .child(comments.to_string()),
                )
            });
        let meta = div()
            .flex()
            .min_w_0()
            .items_center()
            .gap(dp(6.))
            .overflow_hidden()
            .text_size(dp(11.))
            .line_height(dp(16.))
            .text_color(theme.muted_foreground)
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_1()
                    .child(avatar(&author, 14., theme))
                    .child(author),
            )
            .when(show_tracker, |meta| {
                meta.child(host_mark(
                    entry["tracker"].as_str().unwrap_or_default(),
                    dp(12.),
                    theme.muted_foreground,
                ))
            })
            .when(show_scope, |meta| {
                meta.child(
                    div()
                        .truncate()
                        .child(entry["scope"].as_str().unwrap_or_default().to_owned()),
                )
            })
            .children(crate::pull_requests::machine_name(
                entry,
                self.session.read(cx),
            ))
            // `@xl/issue-row-meta:flex`: labels only while the row is wide.
            .when(wide && !labels.is_empty(), |meta| {
                let more = labels.len().saturating_sub(3);
                meta.child(
                    div().flex().min_w_0().items_center().gap_1().children(
                        labels
                            .iter()
                            .take(3)
                            .enumerate()
                            .filter_map(|(index, label)| {
                                label_chip(label, false, theme).map(|chip| {
                                    chip.when(index == 2 && more > 0, |chip| {
                                        chip.child(format!(" +{more}"))
                                    })
                                })
                            }),
                    ),
                )
            })
            .child(
                div()
                    .ml_auto()
                    .flex_none()
                    .whitespace_nowrap()
                    .child(updated),
            );
        div()
            .id(ElementId::Name(id.into()))
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .py(dp(10.))
            .rounded(dp(6.))
            .cursor_pointer()
            .when(selected, |row| row.bg(theme.accent))
            .when(!selected, |row| row.hover(move |style| style.bg(hover)))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.select(pick.clone(), cx)))
            .child(icon(glyph, dp(16.), ink))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .min_w_0()
                            .items_center()
                            .gap(dp(6.))
                            .h(dp(20.))
                            .child(
                                div()
                                    .flex_none()
                                    .font_family(mono_font())
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(key),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_sm()
                                    .text_color(theme.foreground)
                                    .child(title),
                            )
                            .child(status),
                    )
                    .child(meta),
            )
            .into_any_element()
    }

    /// `RightPanelTabs` with one issue tab, then `IssueDetailPanel`.
    fn panel(
        &self,
        width: gpui_kit::Pixels,
        theme: &Theme,
        now: i64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let detail = self.detail.clone().unwrap_or(Value::Null);
        let (glyph, ink) = state_glyph(&detail["state"], theme);
        let key = detail["displayKey"].as_str().unwrap_or_default().to_owned();
        let tab = div()
            .flex()
            .items_center()
            .gap_1()
            .h(dp(24.))
            .px(dp(6.))
            .rounded(dp(6.))
            .bg(theme.accent)
            .text_xs()
            .line_height(dp(16.))
            .text_color(theme.foreground)
            .child(div().p(dp(2.)).child(icon(glyph, dp(12.), ink)))
            .child(key.clone());
        let tabs = div()
            .flex()
            .flex_none()
            .items_center()
            .h(TOPBAR_HEIGHT)
            .px_2()
            .child(tab);
        div()
            .relative()
            .flex()
            .flex_col()
            .flex_none()
            .w(width)
            .h_full()
            .border_l_1()
            .border_color(theme.border)
            .bg(theme.background)
            .child(tabs)
            .child(self.panel_body(&detail, theme, now, cx))
            .into_any_element()
    }

    fn panel_body(&self, detail: &Value, theme: &Theme, now: i64, cx: &mut Context<Self>) -> Div {
        div()
            .relative()
            .flex_1()
            .min_h_0()
            .child(
                div()
                    .id("issue-detail-scroll")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.detail_scroll)
                    .pb(dp(128.))
                    .child(self.detail_body(detail, theme, now, cx)),
            )
            .child(self.comment_box(detail, theme, cx))
    }

    fn section(
        &self,
        id: &'static str,
        title: String,
        open: bool,
        theme: &Theme,
        toggle: fn(&mut Self),
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        div()
            .id(id)
            .flex()
            .items_center()
            .gap(dp(6.))
            .h(dp(40.))
            .px_4()
            .cursor_pointer()
            .bg(theme.background)
            .text_xs()
            .line_height(dp(16.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.muted_foreground)
            .on_click(cx.listener(move |this, _, _, cx| {
                toggle(this);
                cx.notify();
            }))
            .child(title)
            .child(icon(
                if open {
                    "chevron-down"
                } else {
                    "chevron-right"
                },
                dp(14.),
                theme.muted_foreground.opacity(0.6),
            ))
    }

    fn detail_body(
        &self,
        detail: &Value,
        theme: &Theme,
        now: i64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if detail.is_null() {
            return div().into_any_element();
        }
        let (glyph, ink) = state_glyph(&detail["state"], theme);
        let scope = detail["scope"].as_str().unwrap_or_default().to_owned();
        let key = detail["displayKey"].as_str().unwrap_or_default().to_owned();
        let url = detail["url"].as_str().unwrap_or_default().to_owned();
        let state_name = detail["state"]["name"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let can_set_state = detail["viewerPermissions"]["setState"].as_bool() == Some(true)
            && !self.write_denied
            && detail["writable"].as_bool() != Some(false)
            && detail["states"]
                .as_array()
                .is_some_and(|states| states.len() > 1);
        let author = detail["author"]["login"]
            .as_str()
            .unwrap_or("ghost")
            .to_owned();
        let opened = detail["createdAt"]
            .as_str()
            .map(|at| crate::time::relative_ago(at, now))
            .unwrap_or_default();
        let hover = theme.accent;
        let state_open = self.menu == Some(Menu::State);
        let state_button = div()
            .relative()
            .flex_none()
            .child(
                div()
                    .id("issue-state")
                    .flex()
                    .items_center()
                    .gap_1()
                    .h(dp(24.))
                    .px(dp(7.))
                    .rounded(radius())
                    .border_1()
                    .border_color(theme.input)
                    .bg(field_bg(theme))
                    .shadow(shadow_xs(theme))
                    .text_xs()
                    .line_height(dp(16.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.foreground)
                    .when(state_open, |button| button.bg(theme.accent))
                    .when(can_set_state, |button| {
                        button
                            .cursor_pointer()
                            .hover(move |style| style.bg(hover))
                            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                                this.over_trigger = *hovered;
                                cx.notify();
                            }))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_menu(Menu::State, cx);
                            }))
                    })
                    .child(icon(glyph, dp(14.), ink).mx(dp(-2.)))
                    .child(state_name)
                    .when(can_set_state, |button| {
                        button.child(
                            icon("chevron-down", dp(12.), theme.muted_foreground).mx(dp(-2.)),
                        )
                    }),
            )
            .children(state_open.then(|| {
                deferred(
                    div()
                        .absolute()
                        .top(dp(28.))
                        .right_0()
                        .child(self.menu_popup(Menu::State, theme, false, cx)),
                )
                .with_priority(1)
            }));
        let open_url = url.clone();
        let head = div()
            .px_4()
            .pb_1()
            .child(
                div()
                    .flex()
                    .min_w_0()
                    .items_center()
                    .gap_1()
                    .h(dp(28.))
                    .text_xs()
                    .line_height(dp(16.))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.muted_foreground)
                            .child(scope),
                    )
                    .child(
                        div()
                            .id("issue-link")
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap(dp(2.))
                            .cursor_pointer()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(ink)
                            .hover(Styled::underline)
                            .on_click(move |_, _, cx| cx.open_url(&open_url))
                            .child(key)
                            .child(icon("external-link", dp(10.), ink)),
                    )
                    .child(div().flex_1())
                    .child(state_button)
                    .when(self.linked_threads > 0, |row| {
                        row.child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .h(dp(24.))
                                .px_2()
                                .text_xs()
                                .text_color(theme.foreground)
                                .child(icon("message-square", dp(14.), theme.muted_foreground))
                                .child(self.linked_threads.to_string()),
                        )
                    })
                    .child({
                        let thread = self.beside_thread(cx);
                        let (glyph, label) = match &thread {
                            None => ("link-2", t("Link to thread")),
                            Some((_, false)) => (
                                "link-2",
                                crate::i18n::meaning(0x882a_7614_e3ca_a566, "Link to this thread"),
                            ),
                            Some((_, true)) => ("link-2-off", t("Unlink from this thread")),
                        };
                        icon_button("issue-link-thread", glyph, label, theme).on_click(cx.listener(
                            move |this, _, window, cx| match thread.clone() {
                                None => this.open_picker(window, cx),
                                Some((id, false)) => this.link_thread(id, cx),
                                Some((id, true)) => this.unlink_thread(id, cx),
                            },
                        ))
                    })
                    .child(
                        icon_button("issue-refresh", "refresh-cw", t("Refresh"), theme)
                            .on_click(cx.listener(|this, _, _, cx| this.load_detail(true, cx))),
                    ),
            )
            .child(self.title_row(detail, theme, cx))
            .child(
                div()
                    .mt_2()
                    .flex()
                    .items_center()
                    .gap(dp(6.))
                    .h(dp(20.))
                    .text_xs()
                    .line_height(dp(16.))
                    .text_color(theme.muted_foreground)
                    .child(actor(&author, theme))
                    .child(dot(theme))
                    .child(tr!("opened {}", _ = opened)),
            )
            .child(self.runs_about.clone());
        let description = self.description(detail, theme, cx);
        let field = |icon_name: &'static str, label: &'static str, value: AnyElement| {
            div()
                .flex()
                .items_center()
                .min_h(dp(24.))
                .text_xs()
                .line_height(dp(16.))
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .w(dp(96.))
                        .items_center()
                        .gap(dp(6.))
                        .text_color(theme.muted_foreground)
                        .child(icon(icon_name, dp(14.), theme.muted_foreground))
                        .child(label),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .ml_2()
                        .text_color(theme.foreground)
                        .child(value),
                )
        };
        let labels = detail["labels"].as_array().cloned().unwrap_or_default();
        let assignees: Vec<String> = detail["assignees"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|a| a["login"].as_str().map(str::to_owned))
            .collect();
        let fields = div()
            .px_4()
            .pb_3()
            .flex()
            .flex_col()
            .gap_2()
            .child(field(
                "tag",
                t("Labels"),
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1()
                    .when(labels.is_empty(), |row| {
                        row.child(
                            div()
                                .text_color(theme.muted_foreground)
                                .child(crate::i18n::meaning(0xb6a2_9fff_7c7c_0808, "None")),
                        )
                    })
                    .children(
                        labels
                            .iter()
                            .filter_map(|label| label_chip(label, true, theme)),
                    )
                    .when(detail["capabilities"]["labels"] == true, |row| {
                        row.child(self.candidate_picker(Picker::Labels, detail, theme, cx))
                    })
                    .into_any_element(),
            ))
            .child(field(
                "users",
                t("Assignees"),
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(dp(6.))
                    .when(assignees.is_empty(), |row| {
                        row.child(
                            div()
                                .text_color(theme.muted_foreground)
                                .child(crate::i18n::meaning(0xb6a2_9fff_7c7c_0808, "None")),
                        )
                    })
                    .children(assignees.iter().map(|login| actor(login, theme)))
                    .when(detail["capabilities"]["assignees"] == true, |row| {
                        row.child(self.candidate_picker(Picker::Assignees, detail, theme, cx))
                    })
                    .into_any_element(),
            ));
        let linked = detail["linkedPullRequests"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let linked_section = (!linked.is_empty()).then(|| {
            div()
                .child(self.section(
                    "issue-linked",
                    t("Linked pull requests").into(),
                    self.linked_open,
                    theme,
                    |this| this.linked_open = !this.linked_open,
                    cx,
                ))
                .when(self.linked_open, |section| {
                    section.child(div().px_4().pb_4().flex().flex_col().gap_1().children(
                        linked.iter().enumerate().map(|(index, pr)| {
                            let state = if pr["isDraft"].as_bool() == Some(true) {
                                "draft"
                            } else {
                                pr["state"].as_str().unwrap_or("open")
                            };
                            let (glyph, ink) = crate::branch_toolbar::pr_state_glyph(state, theme);
                            let url = pr["url"].as_str().unwrap_or_default().to_owned();
                            let hover = theme.accent;
                            div()
                                .id(("issue-pr", index))
                                .flex()
                                .items_center()
                                .gap_2()
                                .h(dp(32.))
                                .px_2()
                                .rounded(dp(6.))
                                .cursor_pointer()
                                .hover(move |style| style.bg(hover))
                                .on_click(move |_, _, cx| cx.open_url(&url))
                                .child(icon(glyph, dp(16.), ink))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_sm()
                                        .text_color(theme.foreground)
                                        .child(pr["title"].as_str().unwrap_or_default().to_owned()),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_none()
                                        .items_center()
                                        .gap(dp(6.))
                                        .text_xs()
                                        .line_height(dp(16.))
                                        .text_color(theme.muted_foreground)
                                        .when(pr["closesIssue"].as_bool() == Some(true), |row| {
                                            row.child(t("Closes this issue")).child(dot(theme))
                                        })
                                        .child(format!("#{}", pr["number"].as_u64().unwrap_or(0))),
                                )
                        }),
                    ))
                })
        });
        let mut comments = self.older.clone();
        for comment in detail["comments"].as_array().into_iter().flatten() {
            if !comments.iter().any(|held| held["id"] == comment["id"]) {
                comments.push(comment.clone());
            }
        }
        let events = detail["events"].as_array().cloned().unwrap_or_default();
        let count = detail["commentCount"]
            .as_u64()
            .unwrap_or(comments.len() as u64);
        let mut activity: Vec<(String, AnyElement)> = Vec::new();
        for (index, event) in events.iter().enumerate() {
            let at = event["createdAt"].as_str().unwrap_or_default().to_owned();
            let login = event["actor"]["login"]
                .as_str()
                .unwrap_or("ghost")
                .to_owned();
            let sentence = event_sentence(event);
            let reference = event["reference"]
                .is_object()
                .then(|| event["detail"].as_str().unwrap_or_default().to_owned());
            let line = div()
                .id(("issue-event", index))
                .flex()
                .min_w_0()
                .items_center()
                .gap(dp(6.))
                .px_1()
                .text_xs()
                .line_height(dp(16.))
                .text_color(theme.muted_foreground)
                .child(actor(&login, theme))
                .child(dot(theme))
                .child(div().flex_none().child(sentence))
                .when_some(reference, |line, reference| {
                    line.child(
                        div()
                            .flex_none()
                            .font_weight(FontWeight::MEDIUM)
                            .child(reference),
                    )
                })
                .child(dot(theme))
                .child(crate::time::relative_ago(&at, now))
                .into_any_element();
            activity.push((at, line));
        }
        for (index, comment) in comments.iter().enumerate() {
            let at = comment["createdAt"].as_str().unwrap_or_default().to_owned();
            let login = comment["author"]["login"]
                .as_str()
                .unwrap_or("ghost")
                .to_owned();
            let card = div()
                .flex()
                .flex_col()
                .gap_2()
                .p_3()
                .rounded(radius())
                .border_1()
                .border_color(theme.border.opacity(0.6))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(dp(6.))
                        .text_xs()
                        .line_height(dp(16.))
                        .text_color(theme.muted_foreground)
                        .child(actor(&login, theme))
                        .child(dot(theme))
                        .child(
                            div()
                                .font_weight(FontWeight::MEDIUM)
                                .child(crate::time::relative_ago(&at, now)),
                        ),
                )
                .child(markdown(
                    ElementId::Name(format!("issue-comment-{index}").into()),
                    comment["body"].as_str().unwrap_or_default(),
                    theme,
                ))
                .children(self.reaction_bar(
                    format!("issue-react-{index}"),
                    comment["id"].as_str().map(str::to_owned),
                    &comment["reactions"],
                    detail,
                    theme,
                    cx,
                ))
                .into_any_element();
            activity.push((at, card));
        }
        activity.sort_by(|a, b| a.0.cmp(&b.0));
        let older = self.older_cursor().is_some();
        let can_load_older = !self.loading_older && !self.detail_loading;
        let activity_section = div()
            .child(self.section(
                "issue-activity",
                tr!("Activity ({count})", count),
                self.activity_open,
                theme,
                |this| this.activity_open = !this.activity_open,
                cx,
            ))
            .when(self.activity_open, |section| {
                section.child(
                    div()
                        .px_4()
                        .pb_4()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .when(older, |list| {
                            list.child(
                                div().flex().child(
                                    crate::settings::widgets::outline_button(
                                        "issue-older",
                                        None,
                                        if self.loading_older {
                                            t("Loading…")
                                        } else {
                                            t("Load older comments")
                                        },
                                        false,
                                        theme,
                                    )
                                    .when(!can_load_older, |button| button.opacity(0.64))
                                    .on_click(cx.listener(|this, _, _, cx| this.load_older(cx))),
                                ),
                            )
                        })
                        .children(activity.into_iter().map(|(_, element)| element)),
                )
            });
        div()
            .flex()
            .flex_col()
            .child(head)
            .child(description)
            .child(fields)
            .children(linked_section)
            .child(activity_section)
            .when_some(self.detail_error.clone(), |body, error| {
                body.child(
                    div()
                        .px_4()
                        .text_xs()
                        .text_color(theme.error_foreground)
                        .child(error),
                )
            })
            .into_any_element()
    }

    /// `IssueCommentComposer`: the chat composer's surface pinned to the panel's bottom.
    fn comment_box(&self, detail: &Value, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        if !self.can_comment(detail) {
            return div().into_any_element();
        }
        let hints = self.comment.read(cx).value().is_empty() && !self.voice.covers(cx);
        let send_enabled = self.voice.sends(cx) && !self.sending;
        let send = div()
            .id("issue-comment-send")
            .flex()
            .items_center()
            .justify_center()
            .size(dp(32.))
            .rounded_full()
            .map(|send| {
                if send_enabled {
                    send.bg(theme.primary)
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, window, cx| this.send_comment(window, cx)))
                } else {
                    send.bg(theme.foreground.opacity(0.12))
                }
            })
            .child(icon(
                "arrow-up",
                dp(16.),
                if send_enabled {
                    theme.primary_foreground
                } else {
                    theme.muted_foreground
                },
            ));
        div()
            .absolute()
            .left_0()
            .right_0()
            .bottom_0()
            .px_3()
            .pb_5()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .rounded(radius_2xl())
                    .border_1()
                    .border_color(theme.composer_border)
                    .bg(theme.composer)
                    .shadow(shadow_xs(theme))
                    .child({
                        let framed = div()
                            .relative()
                            // `min-h-[2lh]` with the padding in it, and the room a browser leaves
                            // for descenders under a text area. The web draws the box's outline
                            // over it, so every inset here is a pixel less.
                            .min_h(dp(45.))
                            .text_sm()
                            .line_height(dp(20.))
                            .when(hints, |parent| {
                                let hint = t("Leave a comment");
                                parent.child(crate::ui::textarea_hint(hint, 13., 11., theme))
                            })
                            .child(
                                Textarea::new(&self.comment)
                                    .appearance(false)
                                    // With its own padding of 8 by 2px, the web's.
                                    .small()
                                    .px(dp(5.))
                                    .pt(dp(9.))
                                    .pb(dp(2.)),
                            );
                        let framed = self.voice.cover(framed, 12., theme, cx);
                        self.voice.answers_shortcut(framed, self.sending)
                    })
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_end()
                            .gap_2()
                            .px(dp(9.))
                            .pb(dp(9.))
                            .children(self.voice.controls(self.sending, theme, cx))
                            .child(send),
                    ),
            )
            .into_any_element()
    }
}

/// A thread `ThreadLinkPicker` offers.
pub(crate) struct LinkRow {
    id: ThreadId,
    title: String,
    project: String,
    linked: bool,
}

/// What an empty picker says.
enum NoThreads {
    /// Only another machine has a match, and a link cannot leave its own.
    Elsewhere,
    Nowhere,
}

/// `threadLinkCandidates`: the machine's active threads matching the search, newest first.
fn link_rows(
    session: &Session,
    server: ServerKey,
    query: &str,
    is_linked: impl Fn(&ThreadShell) -> bool,
) -> Result<Vec<LinkRow>, NoThreads> {
    let query = normalize(query);
    let shell = &session.shell;
    let project = |thread: &ThreadShell| {
        let project = shell
            .projects
            .iter()
            .find(|one| one.id == thread.project_id);
        project.map_or("", |project| project.title.as_str())
    };
    let mut threads: Vec<&ThreadShell> = (shell.threads.values())
        .filter(|thread| crate::palette::searchable(thread))
        .filter(|thread| {
            let text = format!("{} {}", thread.title, project(thread));
            normalize(&text).contains(&query)
        })
        .collect();
    let any = !threads.is_empty();
    threads.retain(|thread| thread.server == server);
    if threads.is_empty() {
        return Err(if any {
            NoThreads::Elsewhere
        } else {
            NoThreads::Nowhere
        });
    }
    threads.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    let row = |thread: &ThreadShell| LinkRow {
        id: thread.id.clone(),
        title: match thread.title.as_str() {
            "" => t("Untitled thread").into(),
            title => title.to_owned(),
        },
        project: project(thread).to_owned(),
        linked: is_linked(thread),
    };
    Ok(threads.into_iter().map(row).collect())
}

/// `ThreadLinkPicker` in a dialog: search, then the active threads.
#[allow(clippy::too_many_arguments)]
pub(crate) fn link_picker<T: 'static>(
    session: &Entity<Session>,
    server: ServerKey,
    input: &Entity<InputState>,
    window: &Window,
    cx: &mut Context<T>,
    is_linked: impl Fn(&ThreadShell) -> bool,
    on_pick: fn(&mut T, String, &mut Context<T>),
    on_close: fn(&mut T, &mut Context<T>),
) -> AnyElement {
    let theme = &theme(cx).clone();
    let query = input.read(cx).value();
    let threads = link_rows(session.read(cx), server, &query, is_linked);
    let field = input.read(cx).focus_handle(cx);
    let empty = threads.as_ref().err().map(|why| match why {
        NoThreads::Nowhere => t("No active threads found.").to_owned(),
        NoThreads::Elsewhere => {
            let machine = session.read(cx).machine(server);
            let label = machine.environment_label();
            if query.trim().is_empty() {
                tr!("No active threads on {}. Threads on other environments can't be linked here.", _ = label)
            } else {
                tr!("No matching active threads on {}. Threads on other environments can't be linked here.", _ = label)
            }
        }
    });
    let threads = threads.unwrap_or_default();
    let first = threads.iter().position(|thread| !thread.linked);
    let rows: Vec<AnyElement> = threads
        .iter()
        .enumerate()
        .map(
            |(
                index,
                LinkRow {
                    id,
                    title,
                    project,
                    linked,
                },
            )| {
                let (id, linked) = (id.clone(), *linked);
                let hover = theme.accent;
                let name = title.clone();
                let row = div()
                    .id(("link-thread", index))
                    .flex()
                    .items_center()
                    .gap_2()
                    .h(dp(32.))
                    .px_2()
                    .rounded(dp(6.))
                    .when(linked, |row| row.opacity(0.64))
                    .when(first == Some(index), |row| row.bg(hover))
                    .when(!linked, |row| {
                        row.cursor_pointer()
                            .hover(move |style| style.bg(hover))
                            .on_click(
                                cx.listener(move |this, _, _, cx| on_pick(this, id.clone(), cx)),
                            )
                    })
                    .child(icon("message-square", dp(16.), theme.muted_foreground))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .text_color(theme.foreground)
                            .child(title.clone()),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(project.clone()),
                    );
                if linked {
                    return row
                        .child(icon("check", dp(14.), theme.foreground))
                        .child(
                            div()
                                .flex_none()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(crate::i18n::meaning(0x6095_e59d_af8a_c2d6, "Linked")),
                        )
                        .into_any_element();
                }
                menu::reachable(row, name, hover).into_any_element()
            },
        )
        .collect();
    let viewport = window.viewport_size();
    // The dialog covers the window, sidebar included (`DialogPopup` renders at the root).
    let overlay = div()
        .id("issue-link-backdrop")
        .w(viewport.width)
        .h(viewport.height)
        .flex()
        .items_center()
        .justify_center()
        .bg(crate::ui::backdrop(theme))
        .child(crate::ui::frost())
        .on_mouse_down(
            gpui_kit::MouseButton::Left,
            cx.listener(move |this, _, _, cx| {
                on_close(this, cx);
                cx.notify();
            }),
        )
        .child(
            menu::panel(theme)
                .searched_by(field, true)
                .on_escape(cx.listener(move |this, (): &(), _, cx| {
                    on_close(this, cx);
                    cx.notify();
                }))
                .id("issue-link-picker")
                .w(dp(448.))
                .rounded(radius_2xl())
                .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .px(dp(18.))
                        .h(dp(48.))
                        .text_sm()
                        .child(icon("search", dp(16.), theme.muted_foreground))
                        .child(
                            div()
                                .flex_1()
                                .child(Input::new(input).appearance(false).px_0()),
                        ),
                )
                .child(
                    menu::List::new("issue-link-list")
                        .px_2()
                        .pb_2()
                        .max_h(dp(320.))
                        .flex()
                        .flex_col()
                        .children(empty.map(|empty| {
                            div()
                                .px_3()
                                .py_6()
                                .text_center()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child(empty)
                        }))
                        .children(rows),
                ),
        );
    deferred(
        gpui_kit::anchored()
            .position(gpui_kit::point(px(0.), px(0.)))
            .child(overlay),
    )
    .with_priority(2)
    .into_any_element()
}

/// `issueEventSentence`; a reference names its source after the sentence.
/// `PullRequestEditButton`: a ghost pencil shown while its group is hovered.
fn edit_button(
    id: &'static str,
    label: &'static str,
    group: &'static str,
    theme: &Theme,
) -> Stateful<Div> {
    let hover = theme.accent;
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(dp(24.))
        .rounded(dp(6.))
        .cursor_pointer()
        .opacity(0.)
        .group_hover(group, |style| style.opacity(1.))
        .hover(move |style| style.bg(hover).opacity(1.))
        .tip(label)
        .child(icon("pencil", dp(12.), theme.muted_foreground))
}

/// The title editor's field (`Input`), 32px with the focus ring of the web's.
fn text_field(
    input: &Entity<InputState>,
    focused: bool,
    disabled: bool,
    theme: &Theme,
) -> AnyElement {
    div()
        .flex_1()
        .min_w_0()
        .h(dp(32.))
        .rounded(radius())
        .border_1()
        .border_color(if focused { theme.ring } else { theme.input })
        .bg(field_bg(theme))
        .shadow(field_shadow(focused, theme))
        .text_sm()
        .text_color(theme.foreground)
        .when(disabled, |field| field.opacity(0.64))
        .child(Input::new(input).appearance(false).h(dp(30.)).px(dp(11.)))
        .into_any_element()
}

/// A field's shadow: the 3px inset focus ring while focused, else `shadow-xs/5`. GPUI insets from
/// the border box and CSS from the padding box, so the spread counts the 1px border too.
pub(crate) fn field_shadow(focused: bool, theme: &Theme) -> Vec<gpui_kit::BoxShadow> {
    if focused {
        vec![gpui_kit::BoxShadow {
            color: theme.ring.opacity(0.24),
            offset: gpui_kit::point(px(0.), px(0.)),
            blur_radius: px(0.),
            spread_radius: dp(4.),
            inset: true,
        }]
    } else {
        shadow_xs(theme)
    }
}

/// `matchesIssueFilterQuery`: any field holds the (lowercased) needle.
fn matches_query(needle: &str, fields: &[&Value]) -> bool {
    needle.is_empty()
        || fields
            .iter()
            .filter_map(|field| field.as_str())
            .any(|field| field.to_lowercase().contains(needle))
}

/// `issueFilterLabelChoices`: picks no known label carries lead, so they can still be cleared.
fn label_choices(known: &[Value], selected: &[String], query: &str) -> Vec<Value> {
    let needle = query.trim().to_lowercase();
    let mut combined: Vec<Value> = Vec::new();
    for name in selected {
        let offered = known
            .iter()
            .any(|label| label["name"].as_str() == Some(name));
        if !offered
            && !combined
                .iter()
                .any(|label| label["name"].as_str() == Some(name))
        {
            combined.push(json!({ "name": name, "description": null, "color": null }));
        }
    }
    combined.extend(known.iter().cloned());
    combined
        .into_iter()
        .filter(|label| matches_query(&needle, &[&label["name"], &label["description"]]))
        .take(VISIBLE_CHOICES)
        .collect()
}

/// `issueFilterAssigneeChoices`: people the tracker's own search found match whatever the query
/// reads, such as an email.
fn assignee_choices(
    known: &[Value],
    selected: Option<&str>,
    query: &str,
    searched: &[Value],
) -> Vec<Value> {
    let needle = query.trim().to_lowercase();
    let login = |actor: &Value| actor["login"].as_str().unwrap_or_default().to_owned();
    let found: HashSet<String> = searched.iter().map(login).collect();
    let listed: HashSet<String> = known.iter().map(login).collect();
    let mut combined: Vec<Value> = Vec::new();
    if let Some(selected) = selected
        && !listed.contains(selected)
        && !found.contains(selected)
    {
        combined.push(json!({ "login": selected, "name": null }));
    }
    combined.extend(known.iter().cloned());
    combined.extend(
        searched
            .iter()
            .filter(|actor| !listed.contains(&login(actor)))
            .cloned(),
    );
    combined
        .into_iter()
        .filter(|actor| {
            found.contains(&login(actor))
                || matches_query(&needle, &[&actor["login"], &actor["name"]])
        })
        .take(VISIBLE_CHOICES)
        .collect()
}

impl saved_views::SavedViewsHost for IssuesView {
    fn saved_views(&mut self) -> &mut saved_views::SavedViews {
        &mut self.saved
    }

    fn saved_views_ref(&self) -> &saved_views::SavedViews {
        &self.saved
    }

    /// `issueListPreferences`, with the lists sorted as `issueViewMatches` compares them.
    fn view_preferences(&self) -> Value {
        let mut preferences = json!({ "who": self.who, "status": self.state });
        if !self.hidden.is_empty() {
            let mut pairs = self.hidden.clone();
            pairs.sort();
            preferences["hideProjects"] = json!(pairs);
        }
        if let Some(host) = &self.host {
            preferences["host"] = json!(host);
        }
        if !self.query.is_empty() {
            preferences["q"] = json!(self.query);
        }
        if !self.labels.is_empty() {
            let mut labels = self.labels.clone();
            labels.sort();
            preferences["label"] = json!(labels);
        }
        if let Some(assignee) = &self.assignee {
            preferences["assignee"] = json!(assignee);
        }
        if self.order == "created" {
            preferences["order"] = json!("created");
        }
        preferences
    }

    fn apply_view(&mut self, preferences: Value, window: &mut Window, cx: &mut Context<Self>) {
        let pick = |options: &[menu::Choice], key: &str| {
            options
                .iter()
                .map(|option| option.0)
                .find(|value| preferences[key].as_str() == Some(*value))
        };
        let text = |key: &str| {
            preferences[key]
                .as_str()
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
        };
        self.state = pick(&STATE_OPTIONS, "status").unwrap_or("open");
        self.who = pick(&INVOLVEMENT_OPTIONS, "who").unwrap_or("all");
        self.order = if preferences["order"] == "created" {
            "created"
        } else {
            "updated"
        };
        self.hidden = preferences["hideProjects"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|pair| Some((pair[0].as_str()?.to_owned(), pair[1].as_str()?.to_owned())))
            .collect();
        self.host = text("host");
        self.labels = preferences["label"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|label| label.as_str().map(str::to_owned))
            .take(LABELS_MAX)
            .collect();
        self.assignee = text("assignee");
        let query = text("q").unwrap_or_default();
        self.query = query.clone();
        self.search
            .update(cx, |search, cx| search.set_value(query, window, cx));
        self.load(cx);
    }

    fn close_views_menu(&mut self) {
        self.close_menu();
    }
}

impl menu::HasSubmenus for IssuesView {
    fn submenus(&mut self) -> &mut menu::Submenus {
        &mut self.submenus
    }

    fn submenu_opened(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        let placeholder = match key {
            "labels" => t("Search labels"),
            "assignee" => t("Search people"),
            "projects" if self.projects(self.session.read(cx)).len() > PROJECT_SEARCH_THRESHOLD => {
                t("Search projects")
            }
            _ => return,
        };
        self.searched = None;
        self.searched_task = None;
        self.facet_query.update(cx, |input, cx| {
            input.set_value(String::new(), window, cx);
            input.set_placeholder(placeholder, window, cx);
        });
        let handle = self.facet_query.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
    }
}

impl IssuesView {
    fn every_project_hidden(&self, cx: &App) -> bool {
        let projects = self.projects(self.session.read(cx));
        !projects.is_empty() && projects.iter().all(|project| self.is_hidden(&project.id))
    }

    fn toggle_hidden(&mut self, id: String, cx: &mut Context<Self>) {
        let held = self.hidden.len();
        self.hidden.retain(|(_, hidden)| *hidden != id);
        if self.hidden.len() == held {
            self.hidden.push(self.hidden_pair(&id, cx));
        }
        self.load(cx);
    }

    /// How a view keeps a hidden project: its environment's id and its own.
    fn hidden_pair(&self, project: &str, cx: &App) -> (String, String) {
        let machine = self.session.read(cx).machine_of_project(project);
        let environment = machine.environment_id().unwrap_or_default();
        (environment.to_owned(), project.to_owned())
    }

    fn toggle_label(&mut self, name: String) {
        if let Some(index) = self.labels.iter().position(|held| *held == name) {
            self.labels.remove(index);
        } else if self.labels.len() < LABELS_MAX {
            self.labels.push(name);
        }
    }

    /// The Filters button's count.
    fn filter_count(&self) -> usize {
        [
            self.state != "open",
            self.who != "all",
            !self.hidden.is_empty(),
            self.assignee.is_some(),
        ]
        .into_iter()
        .filter(|set| *set)
        .count()
            + self.labels.len()
    }

    /// `issueFilterScopes`: each tracker scope the listing covered whose tracker lists labels
    /// or people, once per host.
    fn filter_scopes(&self) -> Vec<Value> {
        let trackers = self.trackers();
        let lower = |value: &Value| value.as_str().unwrap_or_default().to_lowercase();
        let mut scopes: Vec<Value> = Vec::new();
        let covered = self.answers.values();
        for scope in covered
            .filter_map(|answer| answer["scopes"].as_array())
            .flatten()
        {
            if scope["projectId"]
                .as_str()
                .is_some_and(|id| self.is_hidden(id))
            {
                continue;
            }
            let host = lower(&scope["host"]);
            let Some(tracker) = trackers
                .iter()
                .find(|t| t["tracker"] == scope["tracker"] && lower(&t["host"]) == host)
            else {
                continue;
            };
            let capabilities = &tracker["capabilities"];
            if tracker["configured"] != true
                || (capabilities["labels"] != true && capabilities["assignees"] != true)
            {
                continue;
            }
            let name = lower(&scope["scope"]);
            if scopes
                .iter()
                .any(|held| lower(&held["scope"]) == name && lower(&held["host"]) == host)
            {
                continue;
            }
            scopes.push(json!({
                "projectId": scope["projectId"],
                "tracker": scope["tracker"],
                "host": scope["host"],
                "scope": scope["scope"],
            }));
        }
        scopes
    }

    fn ask_candidates(
        &self,
        input: Value,
        cx: &App,
    ) -> impl Future<Output = Result<Value, CallFailure>> + use<> {
        let session = self.session.read(cx);
        let project = input["projectId"].as_str().unwrap_or_default();
        let server = session.machine_of_project(project).key;
        session.call_on(server, "issues.candidates", input)
    }

    /// `issues.candidates` for every scope, merged (`mergedIssueCandidates`).
    fn read_candidates(&mut self, cx: &mut Context<Self>) {
        let scopes = self.filter_scopes();
        self.candidates = Candidates {
            scopes: scopes.clone(),
            pending: !scopes.is_empty(),
            ..Candidates::default()
        };
        self.searched = None;
        let requests: Vec<_> = scopes
            .into_iter()
            .map(|scope| (scope.clone(), self.ask_candidates(scope, cx)))
            .collect();
        self.candidates_task = Some(cx.spawn(async move |this, cx| {
            let mut merged = Candidates::default();
            for (scope, request) in requests {
                match request.await {
                    Ok(answer) => {
                        merged.truncated |= answer["truncated"] == true;
                        if answer["assigneeSearch"] == true {
                            merged.search.push(scope.clone());
                        }
                        for label in answer["labels"].as_array().into_iter().flatten() {
                            if !merged
                                .labels
                                .iter()
                                .any(|held| held["name"] == label["name"])
                            {
                                merged.labels.push(label.clone());
                            }
                        }
                        for actor in answer["assignees"].as_array().into_iter().flatten() {
                            if !merged
                                .assignees
                                .iter()
                                .any(|held| held["login"] == actor["login"])
                            {
                                merged.assignees.push(actor.clone());
                            }
                        }
                    }
                    _ => merged.failed = true,
                }
                merged.scopes.push(scope);
            }
            let _ = this.update(cx, |this, cx| {
                this.candidates = merged;
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// The trackers' own people search for the typed text, on the scopes that offer one.
    fn search_people(&mut self, cx: &mut Context<Self>) {
        let query = self.facet_query.read(cx).value().trim().to_owned();
        self.searched = None;
        self.searched_task = None;
        if query.is_empty()
            || query.chars().count() > CANDIDATES_QUERY_MAX
            || self.candidates.search.is_empty()
        {
            cx.notify();
            return;
        }
        let requests: Vec<_> = (self.candidates.search.iter())
            .map(|scope| {
                let mut input = scope.clone();
                input["query"] = json!(query);
                self.ask_candidates(input, cx)
            })
            .collect();
        self.searched_task = Some(cx.spawn(async move |this, cx| {
            let mut people: Vec<Value> = Vec::new();
            let mut failed = false;
            for request in requests {
                match request.await {
                    Ok(answer) => {
                        for actor in answer["assignees"].as_array().into_iter().flatten() {
                            if !people.iter().any(|held| held["login"] == actor["login"]) {
                                people.push(actor.clone());
                            }
                        }
                    }
                    _ => failed = true,
                }
            }
            let _ = this.update(cx, |this, cx| {
                let found = if failed && people.is_empty() {
                    Err(())
                } else {
                    Ok(people)
                };
                this.searched = Some((query, found));
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// The title, or its editor (`editing === "title"`).
    fn title_row(&self, detail: &Value, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        if self.editing == Some(Edit::Title) {
            let focused = self.draft_focused;
            return div()
                .mt_1()
                .flex()
                .items_center()
                .gap_2()
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" {
                        cx.stop_propagation();
                        this.cancel_edit(window, cx);
                    }
                }))
                .child(text_field(&self.title_draft, focused, self.saving, theme))
                .child(
                    crate::ui::button(
                        "issue-title-save",
                        t("Save"),
                        crate::ui::ButtonKind::Primary,
                        theme,
                    )
                    // `size="sm"`: 9px padding inside the 1px border.
                    .px(dp(9.))
                    .border_1()
                    .border_color(theme.primary)
                    .when(self.saving, |button| button.opacity(0.64))
                    .on_click(cx.listener(|this, _, window, cx| this.save_title(window, cx))),
                )
                .child(
                    crate::ui::button(
                        "issue-title-cancel",
                        t("Cancel"),
                        crate::ui::ButtonKind::Outline,
                        theme,
                    )
                    .px(dp(9.))
                    .when(self.saving, |button| button.opacity(0.64))
                    .on_click(cx.listener(|this, _, window, cx| this.cancel_edit(window, cx))),
                )
                .into_any_element();
        }
        div()
            .group("issue-title")
            .mt_1()
            .flex()
            .items_start()
            .gap_1()
            .min_h(dp(24.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_base()
                    .line_height(dp(22.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.foreground)
                    .child(detail["title"].as_str().unwrap_or_default().to_owned()),
            )
            .when(self.may(detail, "edit"), |row| {
                row.child(
                    edit_button("issue-edit-title", t("Edit title"), "issue-title", theme)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.start_edit(Edit::Title, window, cx);
                        })),
                )
            })
            .into_any_element()
    }

    /// The Description section: the body or its editor, and the issue's reactions.
    fn description(&self, detail: &Value, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let editing = self.editing == Some(Edit::Body);
        let head = self
            .section(
                "issue-description",
                t("Description").into(),
                self.description_open,
                theme,
                |this| this.description_open = !this.description_open,
                cx,
            )
            .group("issue-description-head")
            .when(self.may(detail, "edit") && !editing, |head| {
                head.child(div().flex_1()).child(
                    edit_button(
                        "issue-edit-body",
                        t("Edit description"),
                        "issue-description-head",
                        theme,
                    )
                    .on_click(cx.listener(|this, _, window, cx| {
                        cx.stop_propagation();
                        this.description_open = true;
                        this.start_edit(Edit::Body, window, cx);
                    })),
                )
            });
        let body = detail["body"].as_str().unwrap_or_default().to_owned();
        let content = if editing {
            self.body_editor(theme, cx)
        } else if body.trim().is_empty() {
            markdown("issue-body", t("_No description provided._"), theme)
        } else {
            markdown("issue-body", &body, theme)
        };
        div()
            .child(head)
            .when(self.description_open, |section| {
                section.child(
                    div()
                        .px_4()
                        .pb_4()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(content)
                        .children(self.reaction_bar(
                            "issue-react".into(),
                            None,
                            &detail["reactions"],
                            detail,
                            theme,
                            cx,
                        )),
                )
            })
            .into_any_element()
    }

    /// `PullRequestMarkdownEditor`: Write and Preview, the field, Cancel and Save.
    fn body_editor(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let draft = self.body_draft.read(cx).value().to_string();
        let toggle = |preview: bool, label: &'static str, cx: &mut Context<Self>| {
            let active = self.body_preview == preview;
            let hover = theme.foreground;
            div()
                .id(label)
                .flex()
                .items_center()
                .justify_center()
                .h(dp(24.))
                .px(dp(11.))
                .rounded(dp(6.))
                .text_sm()
                .line_height(dp(20.))
                .font_weight(FontWeight::MEDIUM)
                .cursor_pointer()
                .when(active, |toggle| {
                    toggle
                        .bg(crate::diff::header::segmented_active(theme))
                        .text_color(theme.foreground)
                        .shadow(vec![crate::ui::css_shadow(
                            gpui_kit::black().opacity(0.1),
                            1.,
                            2.,
                            0.,
                        )])
                })
                .when(!active, |toggle| {
                    toggle
                        .text_color(theme.muted_foreground)
                        .hover(move |style| style.text_color(hover))
                })
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.body_preview = preview;
                    cx.notify();
                }))
        };
        let field = if self.body_preview {
            div()
                .rounded(radius())
                .border_1()
                .border_color(theme.border.opacity(0.6))
                .px_3()
                .py_2()
                .child(if draft.trim().is_empty() {
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(t("Nothing to preview."))
                        .into_any_element()
                } else {
                    markdown("issue-body-preview", &draft, theme)
                })
                .into_any_element()
        } else {
            div()
                .rounded(radius())
                .border_1()
                .border_color(if self.draft_focused {
                    theme.ring
                } else {
                    theme.input
                })
                .bg(field_bg(theme))
                .shadow(field_shadow(self.draft_focused, theme))
                .text_sm()
                .line_height(dp(20.))
                .child(crate::ui::resizable("issue-body-resize", (128., 254.), {
                    let field = self.body_draft.clone();
                    // Small sizing pads the editor 8px by 2px; with 3px more it is the web's
                    // `px-[11px] py-[5px]`.
                    move |height| {
                        Textarea::new(&field)
                            .appearance(false)
                            .small()
                            .px(dp(3.))
                            .py(dp(3.))
                            .when_some(height, Textarea::h)
                            .into_any_element()
                    }
                }))
                .into_any_element()
        };
        let cancel = {
            let hover = theme.accent;
            div()
                .id("issue-body-cancel")
                .flex()
                .items_center()
                .h(dp(24.))
                .px(dp(8.))
                .rounded(radius())
                .text_xs()
                .line_height(dp(16.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .cursor_pointer()
                .hover(move |style| style.bg(hover))
                .when(self.saving, |button| button.opacity(0.64))
                .child(t("Cancel"))
        };
        let save = crate::settings::widgets::outline_button(
            "issue-body-save",
            None,
            t("Save"),
            true,
            theme,
        )
        .px(dp(7.))
        .when(self.saving, |button| button.opacity(0.64));
        div()
            .flex()
            .flex_col()
            .gap_2()
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let keys = &event.keystroke;
                if keys.key == "escape" {
                    cx.stop_propagation();
                    this.cancel_edit(window, cx);
                } else if keys.key == "enter"
                    && (keys.modifiers.control || keys.modifiers.platform)
                    && !keys.modifiers.shift
                {
                    cx.stop_propagation();
                    this.save_body(cx);
                }
            }))
            .child(
                div()
                    .flex()
                    .self_start()
                    .gap(dp(2.))
                    .p(dp(2.))
                    .rounded(radius())
                    .bg(crate::diff::header::segmented_track(theme))
                    .child(toggle(false, t("Write"), cx))
                    .child(toggle(true, t("Preview"), cx)),
            )
            .child(field)
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        cancel.on_click(
                            cx.listener(|this, _, window, cx| this.cancel_edit(window, cx)),
                        ),
                    )
                    .child(save.on_click(cx.listener(|this, _, _, cx| this.save_body(cx)))),
            )
            .into_any_element()
    }

    /// `IssueReactionBar`: the pills, and the add pill with its picker.
    fn reaction_bar(
        &self,
        id: String,
        subject: Option<String>,
        list: &Value,
        detail: &Value,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let open = self.reacting.as_deref() == Some(id.as_str());
        crate::reactions::bar(
            &id,
            list,
            self.may(detail, "reactions"),
            open,
            theme,
            cx,
            |this: &mut Self, open, cx| {
                this.reacting = open;
                cx.notify();
            },
            std::rc::Rc::new(move |this: &mut Self, content, reacted, cx| {
                this.react(subject.clone(), content, reacted, cx);
            }),
        )
    }

    /// `PullRequestCandidatePicker`: the trigger, and while open its searchable list.
    fn candidate_picker(
        &self,
        picker: Picker,
        detail: &Value,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (glyph, label, capability) = match picker {
            Picker::Labels => ("tag", t("Change labels"), "labels"),
            Picker::Assignees => ("user-plus", t("Change assignees"), "assignees"),
        };
        let allowed = self.may(detail, capability);
        let open = self.candidates_open == Some(picker);
        let id = match picker {
            Picker::Labels => "issue-labels",
            Picker::Assignees => "issue-assignees",
        };
        let trigger = if allowed {
            icon_button(id, glyph, label, theme)
                .when(open, |button| button.bg(theme.accent))
                .on_hover(cx.listener(|this, hovered: &bool, _, _| {
                    this.over_candidates_trigger = *hovered;
                }))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.toggle_candidates(picker, window, cx);
                }))
        } else {
            let reason: &'static str = if self.write_denied {
                t("Writing to this tracker needs the source-control write scope.")
            } else if detail["writable"] == false {
                t("This issue is outside every project's own scope, so it is read-only here.")
            } else if picker == Picker::Labels {
                t("Changing labels needs triage access on this tracker.")
            } else {
                t("Changing assignees needs triage access on this tracker.")
            };
            icon_button(id, glyph, reason, theme).opacity(0.64)
        };
        div()
            .relative()
            .flex_none()
            .child(trigger)
            .when(open, |slot| {
                slot.child(
                    deferred(
                        div()
                            .absolute()
                            .top(dp(28.))
                            .left_0()
                            .child(self.candidate_list(picker, theme, cx)),
                    )
                    .with_priority(1),
                )
            })
            .into_any_element()
    }

    fn candidate_list(&self, picker: Picker, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let query = self.candidates_query.read(cx).value().trim().to_owned();
        // The field takes focus when the picker opens and keeps it while it is open.
        let focused = true;
        let rows = self.candidate_rows(cx);
        let (empty, no_match, error_label, truncated_label) = match picker {
            Picker::Labels => (
                t("This tracker has no labels."),
                t("No label matches that."),
                t("The labels could not be read."),
                t("More labels exist than are listed here."),
            ),
            Picker::Assignees => (
                t("Nobody can be assigned here."),
                t("Nobody matches that."),
                t("The people could not be read."),
                t("More people exist than are listed here."),
            ),
        };
        let searching = picker == Picker::Assignees
            && !query.is_empty()
            && matches!(&self.issue_candidates, Some(Ok(answer)) if answer["assigneeSearch"] == true)
            && !matches!(&self.issue_people, Some((held, _)) if *held == query);
        let note = |text: String| {
            div()
                .p_2()
                .text_xs()
                .line_height(dp(16.))
                .text_color(theme.muted_foreground)
                .child(text)
                .into_any_element()
        };
        let mut body: Vec<AnyElement> = Vec::new();
        match &self.issue_candidates {
            None => body.push(note(t("Loading…").into())),
            Some(Err(error)) => body.push(note(format!("{error_label} {error}"))),
            Some(Ok(_)) if rows.is_empty() && !searching => {
                body.push(note(if query.is_empty() { empty } else { no_match }.into()));
            }
            Some(Ok(_)) => {}
        }
        for (index, (key, candidate)) in rows.iter().enumerate() {
            let picked = self.picked(picker, key);
            let content = match picker {
                Picker::Labels => {
                    let dot = candidate["color"]
                        .as_str()
                        .and_then(menu::label_color)
                        .unwrap_or(theme.muted_foreground);
                    div()
                        .flex()
                        .flex_1()
                        .min_w_0()
                        .items_center()
                        .gap_2()
                        .child(div().flex_none().size(dp(8.)).rounded_full().bg(dot))
                        .child(
                            div()
                                .flex()
                                .flex_1()
                                .min_w_0()
                                .child(div().flex_none().child(key.clone()))
                                .when_some(
                                    candidate["description"].as_str().filter(|d| !d.is_empty()),
                                    |row, description| {
                                        row.child(
                                            div()
                                                .min_w_0()
                                                .truncate()
                                                .text_color(theme.muted_foreground)
                                                .child(format!("\u{a0}· {description}")),
                                        )
                                    },
                                ),
                        )
                }
                // `PullRequestActorLabel`: the 16px avatar and the login.
                Picker::Assignees => actor(key, theme).flex_1().min_w_0(),
            };
            let pick = key.clone();
            let row = menu::row(("issue-candidate", index), theme)
                .when(index == 0 && !query.is_empty(), |row| row.bg(theme.accent))
                .child(content)
                .when(picked, |row| {
                    row.child(icon("check", dp(14.), theme.foreground))
                })
                .on_click(cx.listener(move |this, _, _, cx| this.toggle_pick(pick.clone(), cx)));
            body.push(menu::reachable(row, key.clone(), theme.accent).into_any_element());
        }
        if matches!(&self.issue_candidates, Some(Ok(answer)) if answer["truncated"] == true) {
            body.push(
                div()
                    .px_2()
                    .py(dp(6.))
                    .text_xs()
                    .line_height(dp(16.))
                    .text_color(theme.muted_foreground)
                    .child(truncated_label)
                    .into_any_element(),
            );
        }
        menu::panel(theme)
            .searched_by(
                self.candidates_query.read(cx).focus_handle(cx),
                !query.is_empty(),
            )
            .on_escape(cx.listener(|this, (): &(), _, cx| this.close_candidates(cx)))
            .id("issue-candidates")
            .w(dp(288.))
            .p_1()
            .text_sm()
            .line_height(dp(20.))
            .text_color(theme.foreground)
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                if !this.over_candidates_trigger {
                    this.close_candidates(cx);
                }
            }))
            .child(menu::search_field_sized(
                &self.candidates_query,
                focused,
                None,
                theme,
            ))
            .child(
                menu::List::new("issue-candidates-list")
                    .max_h(dp(288.))
                    .children(body),
            )
            .into_any_element()
    }

    /// `IssueFiltersMenu`.
    fn filters_menu(
        &self,
        theme: &Theme,
        focused: bool,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let mut rows = vec![
            menu::radio_sub(
                "state",
                &self.submenus,
                crate::i18n::meaning(0x7267_6bb6_ee02_59c2, "State"),
                &STATE_OPTIONS,
                self.state,
                theme,
                cx,
                |this: &mut Self, value, cx| {
                    this.state = value;
                    this.load(cx);
                },
            ),
            menu::radio_sub(
                "involvement",
                &self.submenus,
                t("Involvement"),
                &INVOLVEMENT_OPTIONS,
                self.who,
                theme,
                cx,
                |this: &mut Self, value, cx| {
                    this.who = value;
                    this.load(cx);
                },
            ),
        ];
        if !self.projects(self.session.read(cx)).is_empty() || !self.hidden.is_empty() {
            rows.push(self.projects_submenu(theme, focused, cx));
        }
        rows.push(menu::separator(theme).into_any_element());
        rows.push(self.labels_submenu(theme, focused, cx));
        rows.push(self.assignee_submenu(theme, focused, cx));
        rows
    }

    /// `ProjectChoices`: every project shown unless unchecked.
    fn projects_submenu(&self, theme: &Theme, focused: bool, cx: &mut Context<Self>) -> AnyElement {
        let trailing = if self.hidden.is_empty() {
            t("All projects").to_owned()
        } else {
            tr!("{hidden} hidden", hidden = self.hidden.len())
        };
        menu::sub(
            "projects",
            &self.submenus,
            menu::glyph("folder-git-2", theme.muted_foreground.opacity(0.8)),
            menu::Name(t("Projects").into()),
            Some(menu::value(trailing, theme)),
            theme,
            cx,
            |cx| {
                let session = self.session.read(cx);
                let projects = self.projects(session).into_iter();
                let projects = project_groups::filter_choices(session, projects, false, None);
                let searchable = projects.len() > PROJECT_SEARCH_THRESHOLD;
                let needle = if searchable {
                    self.facet_query.read(cx).value().trim().to_lowercase()
                } else {
                    String::new()
                };
                let every: Vec<_> = (projects.iter())
                    .map(|(project, _)| self.hidden_pair(&project.id, cx))
                    .collect();
                let mut rows = Vec::new();
                if searchable {
                    rows.push(menu::search_field(&self.facet_query, focused, theme));
                }
                let all_shown = self.hidden.is_empty();
                rows.push(
                    menu::checkbox(
                        "issue-projects-all",
                        all_shown,
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .min_w_0()
                            .child(menu::glyph("layers", theme.foreground))
                            .child(div().flex_1().min_w_0().truncate().child(t("Show all"))),
                        theme,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.hidden = if this.hidden.is_empty() {
                            every.clone()
                        } else {
                            Vec::new()
                        };
                        this.load(cx);
                    }))
                    .into_any_element(),
                );
                rows.push(menu::separator(theme).into_any_element());
                let visible: Vec<_> = (projects.into_iter())
                    .filter(|(_, title)| title.to_lowercase().contains(&needle))
                    .collect();
                if visible.is_empty() {
                    rows.push(menu::disabled_row(t("No matching projects."), theme));
                }
                for (project, title) in visible {
                    let id = project.id.clone();
                    let shown = !self.is_hidden(&id);
                    let glyph =
                        crate::project_icon::project_icon(Some(project), &title, dp(14.), theme);
                    rows.push(
                        menu::checkbox(
                            SharedString::from(format!("issue-project-{id}")),
                            shown,
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .min_w_0()
                                .child(glyph)
                                .child(div().flex_1().min_w_0().truncate().child(title)),
                            theme,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_hidden(id.clone(), cx);
                        }))
                        .into_any_element(),
                    );
                }
                rows
            },
        )
    }

    /// `LabelChoices`.
    fn labels_submenu(&self, theme: &Theme, focused: bool, cx: &mut Context<Self>) -> AnyElement {
        let trailing = match self.labels.as_slice() {
            [] => t("Any").to_owned(),
            [one] => one.clone(),
            many => tr!("{count} labels", count = many.len()),
        };
        menu::sub(
            "labels",
            &self.submenus,
            menu::glyph("tag", theme.muted_foreground.opacity(0.8)),
            menu::Name(t("Labels").into()),
            Some(menu::value(trailing, theme)),
            theme,
            cx,
            |cx| {
                let query = self.facet_query.read(cx).value().to_string();
                let visible = label_choices(&self.candidates.labels, &self.labels, &query);
                let mut rows = vec![menu::search_field(&self.facet_query, focused, theme)];
                if visible.is_empty() && !self.candidates.pending {
                    rows.push(menu::disabled_row(
                        if self.candidates.failed {
                            t("The labels could not be read")
                        } else {
                            t("No labels found")
                        },
                        theme,
                    ));
                }
                for label in visible {
                    let name = label["name"].as_str().unwrap_or_default().to_owned();
                    let checked = self.labels.contains(&name);
                    let dot = label["color"]
                        .as_str()
                        .and_then(menu::label_color)
                        .unwrap_or(theme.muted_foreground);
                    rows.push(
                        menu::checkbox(
                            SharedString::from(format!("issue-label-{name}")),
                            checked,
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .min_w_0()
                                .child(div().flex_none().size(dp(10.)).rounded_full().bg(dot))
                                .child(div().flex_1().min_w_0().truncate().child(name.clone())),
                            theme,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_label(name.clone());
                            this.load(cx);
                        }))
                        .into_any_element(),
                    );
                }
                if self.candidates.truncated {
                    rows.push(menu::disabled_row(
                        t("More labels exist than are listed here."),
                        theme,
                    ));
                }
                rows
            },
        )
    }

    /// `AssigneeChoices`.
    fn assignee_submenu(&self, theme: &Theme, focused: bool, cx: &mut Context<Self>) -> AnyElement {
        let trailing = self
            .assignee
            .clone()
            .unwrap_or_else(|| crate::i18n::meaning(0x309a_68dc_21af_399d, "Anyone").into());
        menu::sub(
            "assignee",
            &self.submenus,
            menu::glyph("user", theme.muted_foreground.opacity(0.8)),
            menu::Name(t("Assignee").into()),
            Some(menu::value(trailing, theme)),
            theme,
            cx,
            |cx| {
                let query = self.facet_query.read(cx).value().to_string();
                let trimmed = query.trim();
                let search_query = if trimmed.chars().count() <= CANDIDATES_QUERY_MAX {
                    trimmed
                } else {
                    ""
                };
                let current = !search_query.is_empty()
                    && self
                        .searched
                        .as_ref()
                        .is_some_and(|(held, _)| held == search_query);
                let searched = match &self.searched {
                    Some((_, Ok(people))) if current => people.clone(),
                    _ => Vec::new(),
                };
                let searching =
                    !search_query.is_empty() && !self.candidates.search.is_empty() && !current;
                let failed = self.candidates.failed
                    || (current && matches!(self.searched, Some((_, Err(())))));
                let visible = assignee_choices(
                    &self.candidates.assignees,
                    self.assignee.as_deref(),
                    &query,
                    &searched,
                );
                let mut rows = vec![
                    menu::search_field(&self.facet_query, focused, theme),
                    // The web's radio group holds "" for no filter, which it tints but never
                    // checks.
                    menu::row("issue-assignee-anyone", theme)
                        .when(self.assignee.is_none(), |row| {
                            row.bg(theme.foreground.opacity(0.08))
                        })
                        .child(menu::glyph("layers", theme.foreground))
                        .child(menu::Name(
                            crate::i18n::meaning(0x309a_68dc_21af_399d, "Anyone").into(),
                        ))
                        .on_click(cx.listener(|this, _, _, cx| {
                            if this.assignee.take().is_some() {
                                this.load(cx);
                            }
                            cx.notify();
                        }))
                        .into_any_element(),
                ];
                for actor in &visible {
                    let login = actor["login"].as_str().unwrap_or_default().to_owned();
                    let name = actor["name"].as_str().filter(|name| !name.is_empty());
                    let checked = self.assignee.as_deref() == Some(login.as_str());
                    let pick = login.clone();
                    rows.push(
                        menu::radio_row(
                            SharedString::from(format!("issue-assignee-{login}")),
                            div()
                                .flex()
                                .flex_1()
                                .min_w_0()
                                .child(div().flex_none().child(login.clone()))
                                .when_some(name, |row, name| {
                                    row.child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .text_color(theme.muted_foreground)
                                            .child(format!("\u{a0}· {name}")),
                                    )
                                }),
                            checked,
                            theme,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.assignee.as_deref() != Some(pick.as_str()) {
                                this.assignee = Some(pick.clone());
                                this.load(cx);
                            }
                            cx.notify();
                        }))
                        .into_any_element(),
                    );
                }
                if visible.is_empty() && !self.candidates.pending && !searching && failed {
                    rows.push(menu::disabled_row(t("The people could not be read"), theme));
                }
                if self.candidates.truncated {
                    rows.push(menu::disabled_row(
                        t("More people exist than are listed here."),
                        theme,
                    ));
                }
                rows
            },
        )
    }
}

/// `Empty` with an icon `EmptyMedia` (`ui/empty.tsx`): centred in the space left, the icon
/// card, a `text-xl` title, the description and the action.
/// `continueIssuePage`: adds a page's rows; only the cursors it was asked for move.
fn append_page(answer: &mut Value, mut page: Value, asked: &serde_json::Map<String, Value>) {
    let mut entries = answer["entries"].as_array().cloned().unwrap_or_default();
    let added = page["entries"].as_array_mut().map(std::mem::take);
    for entry in added.unwrap_or_default() {
        if !entries.iter().any(|held| held["url"] == entry["url"]) {
            entries.push(entry);
        }
    }
    answer["entries"] = Value::Array(entries);
    let mut cursors = answer["nextCursors"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    cursors.retain(|scope, _| !asked.contains_key(scope));
    cursors.extend(page["nextCursors"].as_object().cloned().unwrap_or_default());
    answer["nextCursors"] = Value::Object(cursors);
}

fn event_sentence(event: &Value) -> String {
    let detail = event["detail"].as_str().filter(|d| !d.is_empty());
    match (event["kind"].as_str().unwrap_or_default(), detail) {
        ("closed", Some(reason)) => {
            tr!("closed this as {reason}", reason = reason.replace('-', " "))
        }
        ("closed", None) => t("closed this").into(),
        ("reopened", _) => t("reopened this").into(),
        ("labeled", Some(label)) => tr!("added the {label} label", label),
        ("labeled", None) => t("added a label").into(),
        ("unlabeled", Some(label)) => tr!("removed the {label} label", label),
        ("unlabeled", None) => t("removed a label").into(),
        ("assigned", Some(person)) => tr!("assigned {person}", person),
        ("assigned", None) => t("assigned someone").into(),
        ("unassigned", Some(person)) => tr!("unassigned {person}", person),
        ("unassigned", None) => t("unassigned someone").into(),
        ("renamed", Some(title)) => tr!("renamed this to “{title}”", title),
        ("renamed", None) => t("renamed this").into(),
        ("referenced", Some(_)) if event["reference"].is_object() => {
            tr!("referenced this from {source}", source = "")
                .trim_end()
                .to_owned()
        }
        ("referenced", Some(source)) => tr!("referenced this from {source}", source),
        ("referenced", None) => t("referenced this").into(),
        ("state-changed", Some(state)) => tr!("moved this to {state}", state),
        _ => t("changed the state").into(),
    }
}

/// `issueTrackerPresentation(kind).providerName`.
pub fn tracker_name(kind: &str) -> String {
    match kind {
        "github" => "GitHub",
        "gitlab" => "GitLab",
        "linear" => "Linear",
        "jira" => "Jira",
        "forgejo" => "Forgejo",
        "azure" | "azure-devops" => "Azure DevOps",
        "bitbucket" => "Bitbucket",
        other => return other.to_owned(),
    }
    .into()
}

impl Render for IssuesView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.write_denied = self.machine(cx).grants.deny("source-control:write");
        self.follow_dictation(cx);
        let theme = theme(cx).clone();
        let now = crate::time::now();
        let panel = self.panel_open && self.selected.is_some();
        let width = self.panel_width(window);
        let share = self.slide.at(panel, (), window, cx);
        let list_width =
            window.viewport_size().width - crate::theme::sidebar_room(window) - width * share;
        // `@lg/issue-list`: the search takes its own row below 32rem.
        let narrow = list_width < dp(512. + 60.);
        let preferences = self.view_preferences();
        self.saved.sync(&preferences);
        let saved_dialog = saved_views::dialog(self, &theme, window, cx);
        let facet_focused = self
            .facet_query
            .read(cx)
            .focus_handle(cx)
            .is_focused(window);
        let search_focused = self.search.read(cx).focus_handle(cx).is_focused(window);
        self.draft_focused = match self.editing {
            Some(Edit::Title) => self
                .title_draft
                .read(cx)
                .focus_handle(cx)
                .is_focused(window),
            Some(Edit::Body) => self.body_draft.read(cx).focus_handle(cx).is_focused(window),
            None => false,
        };
        let link_picker = self.picker.clone().map(|input| {
            link_picker(
                &self.session,
                self.machine(cx).key,
                &input,
                window,
                cx,
                |thread| self.is_linked(thread),
                IssuesView::link_thread,
                |this, _| this.picker = None,
            )
        });
        if self.alone {
            let detail = self.detail.clone().unwrap_or(Value::Null);
            return div()
                .relative()
                .flex()
                .flex_col()
                .size_full()
                .child(self.panel_body(&detail, &theme, now, cx))
                .children(link_picker);
        }
        let list = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(theme.background)
            .child(self.header(true, &theme, cx))
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .id("issues-list-scroll")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .track_scroll(&self.list_scroll)
                            .child(
                                // `WorkspacePageContainer min-h-full`, so an empty state centres in the rest.
                                div()
                                    .flex()
                                    .flex_col()
                                    .w_full()
                                    .max_w(dp(1164.))
                                    .mx_auto()
                                    .min_h_full()
                                    .gap_4()
                                    .px(dp(30.))
                                    .pt(dp(24.))
                                    .pb_12()
                                    .child(self.toolbar(
                                        narrow,
                                        facet_focused,
                                        search_focused,
                                        &theme,
                                        cx,
                                    ))
                                    .child(self.list_body(&theme, now, cx)),
                            ),
                    )
                    .child(crate::ui::top_fade(theme.background)),
            );
        div()
            .relative()
            .flex()
            .size_full()
            .font_family(crate::prefs::ui_font())
            .child(list)
            .when(share > 0. && self.selected.is_some(), |page| {
                let panel = self.panel(width, &theme, now, cx);
                page.child(crate::motion::sliding(width, share, panel))
            })
            .children(link_picker)
            .children(saved_dialog)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_choices_keep_picks_and_search_finds() {
        let known = vec![json!({ "name": "bug", "color": "d73a4a", "description": "Broken" })];
        let labels = label_choices(&known, &["gone".into()], "");
        assert_eq!(labels[0]["name"], "gone");
        assert_eq!(labels.len(), 2);
        assert_eq!(label_choices(&known, &[], "broke").len(), 1);

        let people = vec![json!({ "login": "octo", "name": "Octo Cat" })];
        let searched = vec![json!({ "login": "lee", "name": null })];
        let choices = assignee_choices(&people, Some("rev"), "lee@example.com", &searched);
        let logins: Vec<_> = choices.iter().map(|actor| actor["login"].clone()).collect();
        assert_eq!(logins, vec![json!("lee")]);
        assert_eq!(assignee_choices(&people, None, "cat", &[]).len(), 1);
    }

    #[test]
    fn event_sentences_follow_the_web() {
        let event = |kind: &str, detail: &str| json!({ "kind": kind, "detail": detail });
        assert_eq!(
            event_sentence(&event("labeled", "bug")),
            "added the bug label"
        );
        assert_eq!(
            event_sentence(&event("renamed", "Widget spins")),
            "renamed this to “Widget spins”"
        );
        assert_eq!(event_sentence(&event("assigned", "me")), "assigned me");
        assert_eq!(tracker_name("github"), "GitHub");
    }
}
