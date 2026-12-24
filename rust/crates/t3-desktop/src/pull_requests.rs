//! The Pull requests page (`PullRequestsPage.tsx`, `PullRequestListRow.tsx`): the hosts' open
//! pull requests in the inbox groups (Authored, Review requested, Others), searched on the server,
//! with "Load more pull requests" carrying on from the hosts' cursors.
//!
//! A picked row opens the detail panel (`crate::pr_detail`) beside the list.
//!
//! Not ported: the stack menu, row actions and the stats batch (`pullRequests.listStats`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext, Context, Div, ElementId, Entity, FontWeight, InteractiveElement,
    IntoElement, ParentElement, Render, ScrollHandle, SharedString, Stateful,
    StatefulInteractiveElement, Styled, Subscription, Task, Window, deferred, div, px,
};
use serde_json::{Value, json};
use t3_client::t3_protocol::common::ProjectId;
use t3_client::t3_protocol::errors::RpcError;
use t3_client::t3_protocol::shell::{ProjectShell, ServerKey};

use gpui_kit::Focusable as _;

use crate::diff::view::{addition_foreground, compact_count};
use crate::i18n::{Word, t};
use crate::issues::{avatar, label_chip, marked_button, page_button};
use crate::list_states;
use crate::menu;
use crate::pr_detail::render::{amber, emerald};
use crate::prefs::dp;
use crate::prefs::mono_font;
use crate::project_groups;
use crate::saved_views::SavedViewsHost as _;
use crate::session::{CallFailure, Machine, OpenAddProject, Page, Session};
use crate::settings::widgets::{field_bg, outline_button};
use crate::theme::{TOPBAR_HEIGHT, Theme, radius};
use crate::ui::{ButtonKind, Tipped, icon, icon_button, theme};

const PAGE_SIZE: u64 = 99;
/// `PULL_REQUEST_LIST_PROJECT_LIMIT`: more projects than this take another request.
const PROJECT_LIMIT: usize = 100;

/// What one request reads: a machine, by its environment id, and which part of its projects.
type SourceKey = (String, usize);

#[derive(Clone, PartialEq)]
struct Source {
    key: SourceKey,
    server: ServerKey,
    /// Only these projects; `None` reads all of the machine's.
    projects: Option<Vec<ProjectId>>,
}

/// `PullRequestGroupKey`, in the inbox's order.
const GROUPS: [(&str, &str, &str); 3] = [
    ("authored", "Authored", "pen-line"),
    ("reviewing", "Review requested", "eye"),
    ("all", "Others", "users"),
];

#[derive(Clone, Copy, PartialEq)]
enum Menu {
    Sort,
    Filters,
    Views,
    Host,
    /// The ones in the header while the page is scrolled.
    State,
    Involvement,
    HeaderHost,
}

pub struct PullRequestsView {
    session: Entity<Session>,
    search: Entity<InputState>,
    query: String,
    debounce: Option<Task<()>>,
    /// `state`: open, closed, merged or all.
    state: &'static str,
    /// all, reviewing or authored.
    involvement: &'static str,
    draft: Option<&'static str>,
    review: Option<&'static str>,
    checks: Option<&'static str>,
    author: Option<String>,
    labels: Vec<String>,
    project: Option<String>,
    host: Option<String>,
    /// The environment id of the only machine to read.
    server: Option<String>,
    submenus: menu::Submenus,
    saved: crate::saved_views::SavedViews,
    /// The Author and Labels pickers' search, and the host's answer for it.
    facet_query: Entity<InputState>,
    hosted: Option<Result<Value, ()>>,
    hosted_pending: bool,
    hosted_task: Option<Task<()>>,
    facet_debounce: Option<Task<()>>,
    order: &'static str,
    /// One listing per inbox group (`involvement`), as the web reads them.
    answers: [BTreeMap<SourceKey, Value>; 3],
    /// What the last listing asked.
    asked: Vec<Source>,
    /// Whether each machine can read a host, and the listing that said so (`PullRequestHostRead`).
    hosts: HashMap<(ServerKey, String), (bool, u64)>,
    /// Hosts of projects whose remote names another one, such as an SSH alias.
    project_hosts: HashMap<ProjectId, String>,
    listing: u64,
    pending: usize,
    /// "<machine>: <why>" of a request that failed.
    error: Option<String>,
    tasks: Vec<Task<()>>,
    menu: Option<Menu>,
    over_trigger: bool,
    selected: Option<String>,
    /// The picked pull request's panel, kept while hidden so reopening keeps its place.
    detail: Option<Entity<crate::pr_detail::PrDetail>>,
    panel_open: bool,
    slide: crate::motion::Slide<()>,
    scroll: ScrollHandle,
    /// The toolbar is scrolled away, and the header has its filters and its search (`condensed`).
    condensed: bool,
    /// The header's search is a field rather than a button (`searchOpen`).
    search_open: bool,
    _subscriptions: Vec<Subscription>,
}

impl PullRequestsView {
    pub fn shown_detail(&self) -> Option<&Entity<crate::pr_detail::PrDetail>> {
        self.detail.as_ref()
    }

    /// The page focuses its search field when it opens (`PullRequestsPage`).
    pub fn focus_search(&self, window: &mut Window, cx: &mut App) {
        let handle = self.search.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
    }

    /// Mod+F: the search that is in view.
    pub fn find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let away = self.panel_open
            && (self.detail.as_ref()).is_some_and(|detail| detail.read(cx).maximized);
        if away || self.menu.is_some() {
            return;
        }
        self.search_open = self.condensed;
        self.focus_search(window, cx);
        self.search
            .update(cx, |search, cx| search.select_all(window, cx));
        cx.notify();
    }

    pub fn new(session: Entity<Session>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t("Search pull requests, or label:bug"))
        });
        let facet_query = cx.new(|cx| InputState::new(window, cx).placeholder(t("Search")));
        let mut subscriptions = vec![cx.subscribe(&search, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.debounce = Some(cx.spawn(async move |this, cx| {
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
            }
        })];
        subscriptions.push(
            cx.subscribe(&facet_query, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                    this.facet_debounce = Some(cx.spawn(async move |this, cx| {
                        cx.background_executor()
                            .timer(Duration::from_millis(250))
                            .await;
                        let _ = this.update(cx, PullRequestsView::search_hosted);
                    }));
                }
            }),
        );
        subscriptions.push(cx.observe(&session, |this, session, cx| {
            if session.read(cx).page == Page::PullRequests {
                this.follow_machines(cx);
            }
        }));
        let mut this = Self {
            session,
            search,
            query: String::new(),
            debounce: None,
            state: "open",
            involvement: "all",
            draft: None,
            review: None,
            checks: None,
            author: None,
            labels: Vec::new(),
            project: None,
            host: None,
            server: None,
            submenus: menu::Submenus::default(),
            saved: crate::saved_views::SavedViews::new(
                &crate::saved_views::PULL_REQUESTS,
                window,
                cx,
            ),
            facet_query,
            hosted: None,
            hosted_pending: false,
            hosted_task: None,
            facet_debounce: None,
            order: "ready",
            answers: Default::default(),
            asked: Vec::new(),
            hosts: HashMap::new(),
            project_hosts: HashMap::new(),
            listing: 0,
            pending: 0,
            error: None,
            tasks: Vec::new(),
            menu: None,
            over_trigger: false,
            selected: None,
            detail: None,
            panel_open: false,
            slide: crate::motion::Slide::default(),
            scroll: ScrollHandle::new(),
            condensed: false,
            search_open: false,
            _subscriptions: subscriptions,
        };
        // The page opens with its search focused (`PullRequestSearchInput autoFocus`).
        let handle = this.search.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
        this.load(cx);
        this
    }

    fn input(&self, involvement: &str, source: &Source) -> Value {
        let mut input =
            json!({ "state": self.state, "involvement": involvement, "limit": PAGE_SIZE });
        if !self.query.is_empty() {
            input["query"] = json!(self.query);
        }
        if let Some(filters) = self.list_filters() {
            input["filters"] = filters;
        }
        self.narrow(&mut input, source);
        input
    }

    /// Which projects and host a request covers.
    fn narrow(&self, input: &mut Value, source: &Source) {
        if let Some(project) = &self.project {
            input["projectId"] = json!(project);
        }
        if let Some(projects) = &source.projects {
            input["projectIds"] = json!(projects);
        }
        if let Some(host) = &self.host {
            input["host"] = json!(host);
        }
    }

    fn machines<'a>(&self, session: &'a Session) -> Vec<&'a Machine> {
        let mut machines = session.connected_machines();
        machines.retain(|machine| {
            let id = machine.environment_id();
            id.is_some() && (self.server.is_none() || id == self.server.as_deref())
        });
        machines.sort_by_key(|machine| machine.environment_id());
        machines
    }

    /// `pullRequestProjectQueries`: every machine reads its own projects, and a repository that
    /// several have is read by one that can reach its host.
    fn sources(&self, cx: &App) -> Vec<Source> {
        let session = self.session.read(cx);
        let machines = self.machines(session);
        let whole = |machine: &Machine| Source {
            key: (machine.environment_id().unwrap_or_default().to_owned(), 0),
            server: machine.key,
            projects: None,
        };
        if let Some(project) = &self.project {
            let server = session.machine_of_project(project).key;
            let machine = machines.iter().find(|machine| machine.key == server);
            return machine.map(|machine| whole(machine)).into_iter().collect();
        }
        let projects_of = |machine: &Machine| -> Vec<&ProjectShell> {
            let projects = session.shell.projects.iter();
            projects
                .filter(|project| project.server == machine.key && !session.is_scratch(project))
                .collect()
        };
        let mut owners: HashMap<String, &ProjectShell> = HashMap::new();
        for project in machines.iter().flat_map(|machine| projects_of(machine)) {
            let Some(repository) = project_groups::canonical_key(project) else {
                continue;
            };
            let owner = owners.entry(repository).or_insert(project);
            if self.unreadable(owner) && !self.unreadable(project) {
                *owner = project;
            }
        }
        let mut sources = Vec::new();
        for machine in machines {
            let all = projects_of(machine);
            let count = all.len();
            let own: Vec<ProjectId> = (all.into_iter())
                .filter(|project| {
                    let repository = project_groups::canonical_key(project);
                    repository.is_none_or(|key| owners[&key].server == machine.key)
                })
                .map(|project| project.id.clone())
                .collect();
            if own.len() == count && count > 0 {
                sources.push(whole(machine));
                continue;
            }
            for (part, projects) in own.chunks(PROJECT_LIMIT).enumerate() {
                let mut source = whole(machine);
                source.key.1 = part;
                source.projects = Some(projects.to_vec());
                sources.push(source);
            }
        }
        sources
    }

    /// Reads again when a machine came or went, or another one now reads a repository.
    fn follow_machines(&mut self, cx: &mut Context<Self>) {
        if self.sources(cx) != self.asked {
            self.load(cx);
        }
    }

    fn request(
        &self,
        source: &Source,
        input: Value,
        cx: &App,
    ) -> impl Future<Output = Result<Value, CallFailure>> + use<> {
        let session = self.session.read(cx);
        session.call_on(source.server, "pullRequests.list", input)
    }

    /// The listings to read: the inbox partitions, or only the picked involvement. A search reads
    /// one listing, sorted into the groups here.
    fn wanted(&self, involvement: &str) -> bool {
        self.involvement == involvement || (self.involvement == "all" && self.query.is_empty())
    }

    /// Reads the hosts again, those a machine could not reach before too.
    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.hosts.clear();
        self.project_hosts.clear();
        self.load(cx);
    }

    /// `pullRequests.list` once per group and machine.
    pub fn load(&mut self, cx: &mut Context<Self>) {
        let sources = self.sources(cx);
        self.tasks.clear();
        self.error = None;
        self.listing += 1;
        for (index, (involvement, _, _)) in GROUPS.iter().enumerate() {
            if !self.wanted(involvement) {
                self.answers[index].clear();
                continue;
            }
            self.answers[index].retain(|key, _| sources.iter().any(|source| source.key == *key));
            for source in &sources {
                let request = self.request(source, self.input(involvement, source), cx);
                let source = source.clone();
                self.tasks.push(cx.spawn(async move |this, cx| {
                    let result = request.await;
                    let _ = this.update(cx, |this, cx| {
                        this.pending -= 1;
                        match result {
                            Ok(answer) => {
                                this.observe(&answer, cx);
                                this.note_hosts(source.server, &answer);
                                this.answers[index].insert(source.key, answer);
                            }
                            Err(error) => {
                                if let Some(RpcError::Other(failed)) = error.error.as_deref() {
                                    this.note_hosts(source.server, &failed["listResult"]);
                                }
                                let session = this.session.read(cx);
                                let label = &session.machine(source.server).saved.label;
                                this.error = Some(format!("{label}: {}", error.message));
                            }
                        }
                        if this.pending == 0 {
                            this.follow_machines(cx);
                        }
                        cx.notify();
                    });
                }));
            }
        }
        self.pending = self.tasks.len();
        self.asked = sources;
        cx.notify();
    }

    /// `rememberPullRequestHosts`: which hosts this machine can read. One readable answer in a
    /// listing is enough.
    fn note_hosts(&mut self, server: ServerKey, answer: &Value) {
        for provider in answer["providers"].as_array().into_iter().flatten() {
            let host = provider["host"].as_str().unwrap_or_default().to_lowercase();
            for project in provider["projectIds"].as_array().into_iter().flatten() {
                if let Some(project) = project.as_str() {
                    self.project_hosts.insert(project.to_owned(), host.clone());
                }
            }
            let configured = provider["configured"] == true;
            let held = self.hosts.entry((server, host)).or_default();
            let readable = configured || (held.1 == self.listing && held.0);
            *held = (readable, self.listing);
        }
    }

    fn unreadable(&self, project: &ProjectShell) -> bool {
        let named = self.project_hosts.get(&project.id).cloned();
        let host = named.or_else(|| project_groups::change_request_host(project));
        host.and_then(|host| self.hosts.get(&(project.server, host)))
            .is_some_and(|(readable, _)| !readable)
    }

    fn observe(&self, answer: &Value, cx: &mut Context<Self>) {
        let entries = answer["entries"].as_array().into_iter().flatten();
        self.session.update(cx, |session, cx| {
            for entry in entries {
                session.observe_pr(entry, cx);
            }
        });
    }

    /// "Load more pull requests": every group carries on from its hosts' cursors.
    fn load_more(&mut self, cx: &mut Context<Self>) {
        for (index, (involvement, _, _)) in GROUPS.iter().enumerate() {
            for source in self.asked.clone() {
                let answer = self.answers[index].get(&source.key);
                let Some(cursors) = answer
                    .map(|answer| answer["nextCursors"].clone())
                    .filter(|cursors| cursors.as_object().is_some_and(|c| !c.is_empty()))
                else {
                    continue;
                };
                let mut input = self.input(involvement, &source);
                input["cursors"] = cursors;
                let request = self.request(&source, input, cx);
                self.tasks.push(cx.spawn(async move |this, cx| {
                    let result = request.await;
                    let _ = this.update(cx, |this, cx| {
                        let answer = this.answers[index].get_mut(&source.key);
                        if let (Ok(page), Some(answer)) = (result, answer) {
                            append_page(answer, &page);
                        }
                        cx.notify();
                    });
                }));
            }
        }
    }

    /// `groupPullRequestsByInvolvement` over the partitions: each entry in its first group.
    fn groups(&self) -> Vec<(usize, Vec<Value>)> {
        let mut seen = HashSet::new();
        let mut groups = [const { Vec::new() }; 3];
        for (index, answers) in self.answers.iter().enumerate() {
            for answer in answers.values() {
                for entry in answer["entries"].as_array().into_iter().flatten() {
                    let shown = self.state == "all" || entry["state"].as_str() == Some(self.state);
                    if !shown || !seen.insert(entry_key(entry)) {
                        continue;
                    }
                    let mut index = index;
                    if index == 2 && !self.query.is_empty() {
                        let host = entry["host"].as_str().unwrap_or_default();
                        let viewer = answer["viewers"][host].as_str().unwrap_or_default();
                        let author = entry["author"]["login"].as_str().unwrap_or_default();
                        if !viewer.is_empty() && viewer.eq_ignore_ascii_case(author) {
                            index = 0;
                        } else if entry["viewerReviewRequested"] == true {
                            index = 1;
                        }
                    }
                    groups[index].push(entry.clone());
                }
            }
        }
        let groups = groups.into_iter().enumerate();
        groups
            .filter(|(_, rows)| !rows.is_empty())
            .map(|(index, rows)| (index, self.rank(index, rows)))
            .collect()
    }

    /// The search's words, without its `label:bug` filters.
    fn needle(&self) -> String {
        let words = self.query.split_whitespace();
        let words: Vec<&str> = words.filter(|word| !word.contains(':')).collect();
        words.join(" ").to_lowercase()
    }

    /// `sortPullRequestGroups`.
    fn rank(&self, group: usize, mut rows: Vec<Value>) -> Vec<Value> {
        let recency = |a: &Value, b: &Value| {
            b["updatedAt"]
                .as_str()
                .unwrap_or("")
                .cmp(a["updatedAt"].as_str().unwrap_or(""))
        };
        let open = |e: &Value| e["state"].as_str() == Some("open");
        let draft = |e: &Value| e["isDraft"].as_bool() == Some(true);
        fn field<'a>(e: &'a Value, key: &str) -> &'a str {
            e[key].as_str().unwrap_or("")
        }
        let checks = |e: &Value| field(e, "checksState").to_owned();
        let review = |e: &Value| field(e, "reviewDecision").to_owned();
        let conflicting = |e: &Value| e["mergeability"].as_str() == Some("conflicting");
        let size =
            |e: &Value| e["additions"].as_u64().unwrap_or(0) + e["deletions"].as_u64().unwrap_or(0);
        match self.order {
            "ready" if self.query.is_empty() => {
                let tier = |e: &Value| {
                    if conflicting(e) {
                        4
                    } else if !open(e) {
                        3
                    } else if draft(e) {
                        2
                    } else if checks(e) == "passing" && review(e) == "approved" {
                        0
                    } else if checks(e) == "passing" {
                        1
                    } else {
                        2
                    }
                };
                rows.sort_by(|a, b| {
                    tier(a)
                        .cmp(&tier(b))
                        .then_with(|| (size(b) > 0).cmp(&(size(a) > 0)))
                        .then_with(|| size(a).cmp(&size(b)))
                        .then_with(|| recency(a, b))
                });
            }
            "blocked" if self.query.is_empty() && group < 2 => {
                let tier = |e: &Value| {
                    if group == 1 {
                        return u8::from(!open(e));
                    }
                    if !open(e) {
                        6
                    } else if conflicting(e) {
                        0
                    } else if review(e) == "changes-requested" {
                        1
                    } else if checks(e) == "failing" {
                        2
                    } else if draft(e) {
                        3
                    } else if checks(e) == "passing" && review(e) == "approved" {
                        5
                    } else {
                        4
                    }
                };
                rows.sort_by(|a, b| tier(a).cmp(&tier(b)).then_with(|| recency(a, b)));
            }
            "newest" | "oldest" => {
                let created = |e: &Value| field(e, "createdAt").to_owned();
                rows.sort_by(|a, b| {
                    let dated = created(a).cmp(&created(b));
                    let newest = self.order == "newest";
                    (if newest { dated.reverse() } else { dated }).then_with(|| recency(a, b))
                });
            }
            "largest" | "smallest" => rows.sort_by(|a, b| {
                let sized = size(a).cmp(&size(b));
                let largest = self.order == "largest";
                ((size(b) > 0).cmp(&(size(a) > 0)))
                    .then(if largest { sized.reverse() } else { sized })
                    .then_with(|| recency(a, b))
            }),
            _ if self.query.is_empty() || self.order == "updated" => rows.sort_by(recency),
            _ => {
                let needle = self.needle();
                rows.sort_by(|a, b| {
                    let scores = match_score(b, &needle).cmp(&match_score(a, &needle));
                    scores.then_with(|| recency(a, b))
                });
            }
        }
        rows
    }

    fn more(&self) -> bool {
        self.answers
            .iter()
            .flat_map(BTreeMap::values)
            .any(|answer| {
                answer["truncated"].as_bool() == Some(true)
                    && answer["nextCursors"]
                        .as_object()
                        .is_some_and(|cursors| !cursors.is_empty())
            })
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
            "select" => {
                if let Some(entry) = self
                    .groups()
                    .into_iter()
                    .flat_map(|(_, rows)| rows)
                    .nth(rest.parse().unwrap_or(0))
                {
                    self.open(entry, window, cx);
                }
            }
            // `detail <verb> <arg>`: drives the open panel (`PrDetail::automation`).
            "detail" => {
                if let Some(detail) = self.detail.clone() {
                    let (verb, arg) = rest.split_once(' ').unwrap_or((rest, ""));
                    detail.update(cx, |detail, cx| detail.automation(verb, arg, window, cx));
                }
            }
            "menu" => {
                let menu = match rest {
                    "sort" => Menu::Sort,
                    "views" => Menu::Views,
                    "host" => Menu::Host,
                    _ => Menu::Filters,
                };
                self.toggle_menu(menu, cx);
            }
            "search" => self.search.update(cx, |search, cx| {
                search.set_value(rest.to_owned(), window, cx);
            }),
            "more" => self.load_more(cx),
            // `submenu <key>`: opens a Filters submenu as a hover would.
            "submenu" => {
                let key: &'static str = match rest {
                    "state" => "state",
                    "involvement" => "involvement",
                    "author" => "author",
                    "labels" => "labels",
                    "draft" => "draft",
                    "review" => "review",
                    "checks" => "checks",
                    _ => "project",
                };
                self.submenus.open = Some(key.into());
                menu::HasSubmenus::submenu_opened(self, key, window, cx);
                cx.notify();
            }
            // `view-save <name>`: "Save current view…", then the name; `view-save` alone opens
            // the dialog with the suggested name.
            "view-save" => {
                crate::saved_views::open_editor(self, None, rest.to_owned(), window, cx);
            }
            "view-confirm" => crate::saved_views::save(self, cx),
            "facet" => self.facet_query.update(cx, |input, cx| {
                input.set_value(rest.to_owned(), window, cx);
            }),
            _ => {}
        }
    }

    /// Opens the row's pull request in the panel (`PullRequestDetailPanel`).
    fn open(&mut self, entry: Value, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(reference) = crate::pr_detail::PrRef::of(&entry) {
            self.show(reference, Some(entry), window, cx);
        }
    }

    /// `entry` is the list row, which stands in until the panel has read the pull request.
    pub fn show(
        &mut self,
        reference: crate::pr_detail::PrRef,
        entry: Option<Value>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = reference.key();
        self.selected = Some(key.clone());
        self.panel_open = true;
        let current = self
            .detail
            .as_ref()
            .is_some_and(|detail| detail.read(cx).reference.key() == key);
        if !current {
            let session = self.session.clone();
            let detail = cx.new(|cx| {
                crate::pr_detail::PrDetail::new(session, reference, entry, None, window, cx)
            });
            cx.subscribe(&detail, |this, detail, event, cx| match event {
                crate::pr_detail::PrDetailEvent::Close => {
                    this.panel_open = false;
                    cx.notify();
                }
                crate::pr_detail::PrDetailEvent::ToggleMaximized => {
                    detail.update(cx, |detail, cx| {
                        detail.maximized = !detail.maximized;
                        cx.notify();
                    });
                    cx.notify();
                }
            })
            .detach();
            self.detail = Some(detail);
        }
        cx.notify();
    }

    /// The groups, or why there are none.
    fn list_body(
        &self,
        sections: Vec<AnyElement>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let busy = self.pending > 0;
        let refresh = |button: Stateful<Div>, cx: &mut Context<Self>| {
            if busy {
                return button;
            }
            button.on_click(cx.listener(|this, _, _, cx| this.refresh(cx)))
        };
        let more = self.more().then(|| {
            outline_button("pr-more", None, t("Load more pull requests"), false, theme)
                .on_click(cx.listener(|this, _, _, cx| this.load_more(cx)))
        });
        if !sections.is_empty() {
            let notice = self.error.as_ref().map(|error| {
                let text = tr!("{error} Showing the last pull requests loaded.", error);
                list_states::notice(text, |button| refresh(button, cx), theme)
            });
            let more = more.map(|more| div().py_3().flex().justify_center().child(more));
            let groups = div().flex().flex_col().gap_3().children(sections);
            let body = div().flex().flex_col().gap_4().child(groups);
            return body.children(notice).children(more).into_any_element();
        }
        let answered = self.answers.iter().any(|answers| !answers.is_empty());
        let session = self.session.read(cx);
        let reads_nothing = self.asked.is_empty();
        let connected = !self.machines(session).is_empty();
        if (busy && !answered) || (reads_nothing && !connected) {
            return list_states::ghost(7, Some(t("Loading pull requests…").into()), theme);
        }
        if let Some(error) = &self.error {
            let retry = list_states::action("pr-retry", "refresh-cw", t("Retry"), busy, theme);
            let retry = Some(refresh(retry, cx));
            let title = t("Could not load pull requests");
            return list_states::unavailable(title, error.clone(), retry, theme);
        }
        let mark = list_states::branch_mark(theme);
        if reads_nothing {
            let add = icon_button(
                "pr-add-project",
                Some("plus"),
                t("Add project"),
                ButtonKind::Primary,
                theme,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.session.update(cx, |_, cx| cx.emit(OpenAddProject));
            }));
            let text = t("Add a project, and the pull requests from its repository appear here.");
            let title = t("No projects in this workspace");
            return list_states::empty(mark, title, Some(text.into()), vec![add], theme);
        }
        let label = if busy {
            t("Checking...")
        } else {
            t("Check again")
        };
        let again = list_states::action("pr-again", "refresh-cw", label, busy, theme);
        let again = refresh(again, cx);
        if !self.query.is_empty() {
            let mut query: String = self.query.chars().take(48).collect();
            if query.len() < self.query.len() {
                query = format!("{}…", query.trim_end());
            }
            if busy {
                let caption = tr!("Searching every host for “{query}”", query);
                return list_states::ghost(5, Some(caption.into()), theme);
            }
            let clear = list_states::action("pr-clear", "search", t("Clear search"), false, theme)
                .on_click(cx.listener(|this, _, window, cx| {
                    let search = this.search.clone();
                    search.update(cx, |search, cx| search.set_value("", window, cx));
                    this.query.clear();
                    this.load(cx);
                }));
            let text = t(
                "The hosts were searched for it. Try fewer words, or search by number, \
                        author or branch.",
            );
            let title = tr!("Nothing matches “{}”", _ = query);
            return list_states::empty(mark, title, Some(text.into()), vec![clear, again], theme);
        }
        let (title, text) = if self.filter_count() > 0 {
            (
                t("Nothing under these filters"),
                t("Widen the state, involvement or project filter to see more."),
            )
        } else {
            (
                t("No pull requests"),
                t("Pull requests from every project in this workspace appear here."),
            )
        };
        let actions = more.into_iter().chain([again]).collect();
        list_states::empty(mark, title, Some(text.into()), actions, theme)
    }

    fn panel_width(&self, window: &Window) -> gpui_kit::Pixels {
        let total = window.viewport_size().width;
        let available = total - crate::theme::sidebar_room(window);
        (total / 2.).min(available - dp(360.)).max(dp(280.))
    }

    fn toggle_menu(&mut self, menu: Menu, cx: &mut Context<Self>) {
        self.menu = (self.menu != Some(menu)).then_some(menu);
        self.submenus.close();
        cx.notify();
    }

    /// The search shows in the header: opened there, or holding a query.
    fn search_in_header(&self, cx: &App) -> bool {
        self.condensed && (self.search_open || !self.search.read(cx).value().is_empty())
    }

    fn menu_popup(
        &self,
        menu: Menu,
        theme: &Theme,
        facet_focused: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let rows = match menu {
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
            Menu::Views => crate::saved_views::menu_rows(self, theme, cx),
            Menu::State => {
                let options = STATE_OPTIONS.iter().map(menu::PickRow::choice).collect();
                let pick = |this: &mut Self, state: Option<String>, cx: &mut Context<Self>| {
                    let held = (STATE_OPTIONS.iter()).find(|held| Some(held.0) == state.as_deref());
                    this.state = held.unwrap_or(&STATE_OPTIONS[0]).0;
                    this.load(cx);
                };
                menu::pick_rows(
                    "header-state",
                    options,
                    Some(self.state),
                    false,
                    theme,
                    cx,
                    pick,
                )
            }
            Menu::Involvement => {
                let options = (INVOLVEMENT_OPTIONS.iter())
                    .map(menu::PickRow::choice)
                    .collect();
                let pick = |this: &mut Self, who: Option<String>, cx: &mut Context<Self>| {
                    let held =
                        (INVOLVEMENT_OPTIONS.iter()).find(|held| Some(held.0) == who.as_deref());
                    this.involvement = held.unwrap_or(&INVOLVEMENT_OPTIONS[0]).0;
                    this.load(cx);
                };
                let held = Some(self.involvement);
                menu::pick_rows("header-involvement", options, held, false, theme, cx, pick)
            }
            Menu::Host | Menu::HeaderHost => {
                let (options, host) = (self.host_choices(), self.host.as_deref());
                let pick = |this: &mut Self, host, cx: &mut Context<Self>| {
                    this.host = host;
                    this.load(cx);
                };
                menu::pick_rows("hosts", options, host, false, theme, cx, pick)
            }
        };
        menu::surface(theme)
            .id("pr-menu")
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
            .children(rows)
            .into_any_element()
    }

    /// The search field; `typed` false draws it without its text, which is in the header then.
    fn search_field(&self, height: f32, focused: bool, typed: bool, theme: &Theme) -> Div {
        div()
            .flex()
            .items_center()
            .h(dp(height))
            .pl(dp(9.))
            .rounded(radius())
            .border_1()
            .border_color(if focused { theme.ring } else { theme.input })
            .bg(field_bg(theme))
            .shadow(crate::issues::field_shadow(focused, theme))
            .text_sm()
            .child(icon("search", dp(16.), theme.muted_foreground))
            .when(typed, |field| {
                field.child(
                    div().flex_1().min_w_0().child(
                        Input::new(&self.search)
                            .appearance(false)
                            .h(dp(height - 2.))
                            .pl(dp(5.))
                            .pr(dp(11.)),
                    ),
                )
            })
    }

    /// `PullRequestCompactFilterMenu` in the header.
    fn header_filter(
        &self,
        menu: Menu,
        id: &'static str,
        label: SharedString,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let open = self.menu == Some(menu);
        let (hover, bright) = (theme.accent, theme.foreground);
        let button = div()
            .id(id)
            .flex()
            .items_center()
            .gap(dp(6.))
            .h(dp(28.))
            .px(dp(10.))
            .rounded(radius())
            .text_sm()
            .line_height(dp(20.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(if open { bright } else { theme.muted_foreground })
            .when(open, |button| button.bg(hover))
            .cursor_pointer()
            .hover(move |style| style.bg(hover).text_color(bright))
            .child(div().min_w_0().truncate().child(label))
            .child(icon("chevron-down", dp(12.), theme.muted_foreground.opacity(0.7)).mx(dp(-2.)))
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                this.over_trigger = *hovered;
                cx.notify();
            }))
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_menu(menu, cx)));
        div()
            .relative()
            .min_w_0()
            .child(button)
            .children(open.then(|| {
                deferred(
                    div()
                        .absolute()
                        .top(dp(32.))
                        .left_0()
                        .child(self.menu_popup(menu, theme, false, cx)),
                )
                .with_priority(1)
            }))
    }

    /// What the header shows of the toolbar once that is scrolled away.
    fn header_filters(&self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let label = |options: &[FilterOption], value: &str| {
            let held = options.iter().find(|option| option.0 == value);
            SharedString::from(held.unwrap_or(&options[0]).1.shown())
        };
        let hosts = self.host_choices();
        let host = (hosts.len() > 2).then(|| {
            let held = hosts.iter().find(|choice| choice.value == self.host);
            let label = held.unwrap_or(&hosts[0]).label.clone();
            self.header_filter(Menu::HeaderHost, "pr-header-host", label, theme, cx)
        });
        div()
            .flex()
            .min_w_0()
            .items_center()
            .gap(dp(6.))
            .child(
                self.header_filter(
                    Menu::State,
                    "pr-header-state",
                    label(&STATE_OPTIONS, self.state),
                    theme,
                    cx,
                )
                .flex_none(),
            )
            .child(self.header_filter(
                Menu::Involvement,
                "pr-header-involvement",
                label(&INVOLVEMENT_OPTIONS, self.involvement),
                theme,
                cx,
            ))
            .children(host)
    }

    fn toolbar(
        &self,
        theme: &Theme,
        narrow: bool,
        facet_focused: bool,
        search_focused: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let in_header = self.search_in_header(cx);
        let filter_count = self.filter_count();
        let (views_name, modified) = self.saved.trigger(&self.view_preferences());
        let views_label: SharedString = if modified {
            format!("{views_name} *").into()
        } else {
            views_name
        };
        // Only the glyph of a picked host, as `iconOnly`.
        let picked_host = (self.host.is_some())
            .then(|| self.host_choices().into_iter())
            .and_then(|mut choices| choices.find(|choice| choice.value == self.host));
        let menu_button = |menu: Menu,
                           id: &'static str,
                           icon_name: &'static str,
                           label: SharedString,
                           chevron: bool,
                           cx: &mut Context<Self>| {
            let open = self.menu == Some(menu);
            div()
                .relative()
                .flex_none()
                .child(
                    match &picked_host {
                        Some(host) if menu == Menu::Host => {
                            let mark = (host.mark)(theme.muted_foreground);
                            let tip = format!("{}: {}", t("Filter by provider"), host.label);
                            marked_button(id, mark, None, theme).tip(tip)
                        }
                        _ => page_button(id, icon_name, Some(&label), theme),
                    }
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
                            icon("chevron-down", dp(12.), theme.muted_foreground.opacity(0.7))
                                .mx(dp(-2.)),
                        )
                    })
                    .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                        this.over_trigger = *hovered;
                        cx.notify();
                    }))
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
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(
                self.search_field(34., search_focused && !in_header, !in_header, theme)
                    .when(narrow, Styled::w_full)
                    .when(!narrow, |search| {
                        search.flex_1().flex_basis(px(0.)).min_w_0()
                    }),
            )
            .child(menu_button(
                Menu::Sort,
                "pr-sort",
                "arrow-down-up",
                crate::i18n::meaning(0x096c_369a_6b22_480b, "Sort").into(),
                false,
                cx,
            ))
            .child(menu_button(
                Menu::Filters,
                "pr-filters",
                "list-filter",
                t("Filters").into(),
                false,
                cx,
            ))
            .child(menu_button(
                Menu::Views,
                "pr-views",
                "bookmark",
                views_label,
                true,
                cx,
            ))
            .child(menu_button(
                Menu::Host,
                "pr-host",
                "plug-2",
                crate::i18n::meaning(0xab01_f9bb_26df_7457, "All").into(),
                false,
                cx,
            ))
            .child(
                page_button("pr-refresh", "refresh-cw", None, theme)
                    .tip(t("Refresh pull requests"))
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            )
    }

    /// `PullRequestRow`: state glyph, number and title with check and review signals, the
    /// diff size, then author, repository and age.
    fn row(&self, entry: &Value, theme: &Theme, now: i64, cx: &mut Context<Self>) -> AnyElement {
        let key = entry_key(entry);
        let selected = self.selected.as_deref() == Some(key.as_str());
        let draft = entry["isDraft"].as_bool() == Some(true);
        let state = entry["state"].as_str().unwrap_or("open");
        let (glyph, ink) = crate::branch_toolbar::pr_state_glyph(
            if draft && state == "open" {
                "draft"
            } else {
                state
            },
            theme,
        );
        let author = entry["author"]["login"]
            .as_str()
            .unwrap_or("ghost")
            .to_owned();
        let updated = entry["updatedAt"]
            .as_str()
            .map(|at| crate::time::relative_ago(at, now))
            .unwrap_or_default();
        let labels = entry["labels"].as_array().cloned().unwrap_or_default();
        let hover = theme.accent.opacity(0.6);
        let index = usize::try_from(entry["number"].as_u64().unwrap_or(0)).unwrap_or_default();
        let checks = checks_icon(("pr-checks", index), &entry["checksState"], theme);
        let review = review_icon(("pr-review", index), &entry["reviewDecision"], theme);
        let status = entry["additions"]
            .as_u64()
            .zip(entry["deletions"].as_u64())
            .and_then(|(additions, deletions)| diff_stat(additions, deletions, theme));
        let elsewhere = match_score(entry, &self.needle()) == 10;
        let mut meta = Vec::new();
        if elsewhere {
            let mark = div()
                .id(("pr-elsewhere", index))
                .flex()
                .min_w(dp(24.))
                .items_center()
                .gap_1()
                .overflow_hidden()
                .rounded_full()
                .border_1()
                .border_color(theme.border.opacity(0.6))
                .px_1()
                .text_size(dp(10.))
                .line_height(dp(14.))
                .tip(t("Matched in the description"))
                .child(icon("search", dp(12.), theme.muted_foreground))
                .child(div().truncate().child(t("matched in the description")));
            meta.push(mark.into_any_element());
        }
        meta.extend([
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap_1()
                .child(avatar(&author, 14., theme))
                .child(author)
                .into_any_element(),
            div()
                .truncate()
                .child(entry["repository"].as_str().unwrap_or_default().to_owned())
                .into_any_element(),
        ]);
        meta.extend(machine_name(entry, self.session.read(cx)));
        meta.extend(
            labels
                .iter()
                .take(3)
                .filter_map(|label| label_chip(label, false, theme))
                .map(IntoElement::into_any_element),
        );
        div()
            .id(ElementId::Name(format!("pr-{key}").into()))
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .py(dp(10.))
            .rounded(dp(6.))
            .cursor_pointer()
            .when(selected, |row| row.bg(theme.accent))
            .when(!selected, |row| row.hover(move |style| style.bg(hover)))
            .on_click({
                let entry = entry.clone();
                cx.listener(move |this, _, window, cx| this.open(entry.clone(), window, cx))
            })
            .child(
                div()
                    .flex()
                    .flex_none()
                    .w(dp(16.))
                    .self_start()
                    .mt(dp(3.))
                    .child(icon(glyph, dp(16.), ink)),
            )
            .child(row_lines(
                RowLines {
                    number: div()
                        .child(format!("#{}", entry["number"].as_u64().unwrap_or(0)))
                        .into_any_element(),
                    title: entry["title"].as_str().unwrap_or_default().to_owned(),
                    signals: checks.into_iter().chain(review).collect(),
                    status,
                    meta,
                    updated,
                },
                theme,
            ))
            .into_any_element()
    }
}

/// `PullRequestRowLines`: the number, title, signals and status over the row's details.
pub struct RowLines {
    pub number: AnyElement,
    pub title: String,
    pub signals: Vec<AnyElement>,
    pub status: Option<AnyElement>,
    pub meta: Vec<AnyElement>,
    pub updated: String,
}

pub fn row_lines(lines: RowLines, theme: &Theme) -> Div {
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
                        .child(lines.number),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_sm()
                        .text_color(theme.foreground)
                        .child(lines.title),
                )
                .when(!lines.signals.is_empty(), |line| {
                    line.child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap_1()
                            .children(lines.signals),
                    )
                })
                .children(lines.status.map(|status| {
                    div()
                        .ml_auto()
                        .flex()
                        .flex_none()
                        .items_center()
                        .text_size(dp(11.))
                        .line_height(dp(16.))
                        .child(status)
                })),
        )
        .child(
            div()
                .flex()
                .min_w_0()
                .items_center()
                .gap(dp(6.))
                .overflow_hidden()
                .text_size(dp(11.))
                .line_height(dp(16.))
                .text_color(theme.muted_foreground)
                .children(lines.meta)
                .when(!lines.updated.is_empty(), |line| {
                    line.child(
                        crate::prefs::tabular(div())
                            .ml_auto()
                            .flex_none()
                            .whitespace_nowrap()
                            .child(lines.updated),
                    )
                }),
        )
}

/// `ChecksGlyph`.
pub fn checks_icon(id: (&'static str, usize), state: &Value, theme: &Theme) -> Option<AnyElement> {
    let (glyph, tone, label) = match state.as_str()? {
        "passing" => ("circle-check", emerald(theme), t("All checks have passed")),
        "failing" => (
            "circle-x",
            theme.destructive,
            t("Some checks were not successful"),
        ),
        "pending" => (
            "circle-dot",
            amber(theme, true),
            t("Some checks haven't completed yet"),
        ),
        _ => return None,
    };
    Some(signal(id, glyph, tone, label))
}

/// `PullRequestReviewDecisionGlyph`.
pub fn review_icon(
    id: (&'static str, usize),
    decision: &Value,
    theme: &Theme,
) -> Option<AnyElement> {
    let (glyph, tone, label) = match decision.as_str()? {
        "approved" => (
            "user-check",
            emerald(theme),
            crate::i18n::meaning(0x7618_2af1_ca82_e194, "Approved"),
        ),
        "changes-requested" => ("user-round-x", amber(theme, true), t("Changes requested")),
        "review-required" => (
            "user-round",
            theme.muted_foreground.opacity(0.6),
            t("Awaiting review"),
        ),
        _ => return None,
    };
    Some(signal(id, glyph, tone, label))
}

fn signal(
    id: (&'static str, usize),
    glyph: &'static str,
    tone: gpui_kit::Hsla,
    label: &'static str,
) -> AnyElement {
    div()
        .id(id)
        .flex_none()
        .child(icon(glyph, dp(14.), tone))
        .tip(label)
        .into_any_element()
}

/// `PullRequestDiffStat`.
pub fn diff_stat(additions: u64, deletions: u64, theme: &Theme) -> Option<AnyElement> {
    let count = |value: u64| compact_count(usize::try_from(value).unwrap_or(usize::MAX));
    (additions + deletions > 0).then(|| {
        div()
            .flex()
            .flex_none()
            .gap_1()
            .font_family(mono_font())
            .child(
                div()
                    .text_color(addition_foreground(theme))
                    .child(format!("+{}", count(additions))),
            )
            .child(
                div()
                    .text_color(theme.destructive)
                    .child(format!("-{}", count(deletions))),
            )
            .into_any_element()
    })
}

/// `scorePullRequestMatch`: 10 when only what the row does not show matched.
fn match_score(entry: &Value, needle: &str) -> u8 {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_lowercase();
    let title = text(&entry["title"]);
    let mut words = needle.split_whitespace();
    let number = needle.strip_prefix('#').unwrap_or(needle);
    if needle.is_empty() {
        0
    } else if number
        .parse()
        .is_ok_and(|number: u64| entry["number"] == number)
    {
        100
    } else if title == needle {
        90
    } else if title.contains(needle) {
        80
    } else if words.clone().count() > 1 && words.clone().all(|word| title.contains(word)) {
        70
    } else if text(&entry["headBranch"]).contains(needle) {
        60
    } else if text(&entry["author"]["login"]).contains(needle) {
        50
    } else if text(&entry["repository"]).contains(needle) {
        40
    } else if words.any(|word| title.contains(word)) {
        30
    } else {
        10
    }
}

/// The machine a row was read from, while there are several.
pub fn machine_name(entry: &Value, session: &Session) -> Option<AnyElement> {
    if !session.has_several_machines() {
        return None;
    }
    let machine = session.machine_of_project(entry["projectId"].as_str()?);
    let name = machine.saved.label.clone();
    let name = div().min_w_0().max_w(dp(128.)).truncate().child(name);
    Some(name.into_any_element())
}

/// Adds the next page's rows and takes over its cursors.
fn append_page(answer: &mut Value, page: &Value) {
    let mut entries = answer["entries"].as_array().cloned().unwrap_or_default();
    let known: HashSet<String> = entries.iter().map(entry_key).collect();
    let added = page["entries"].as_array().into_iter().flatten();
    entries.extend(
        added
            .filter(|entry| !known.contains(&entry_key(entry)))
            .cloned(),
    );
    answer["entries"] = json!(entries);
    answer["nextCursors"] = page["nextCursors"].clone();
    answer["truncated"] = page["truncated"].clone();
}

fn entry_key(entry: &Value) -> String {
    format!(
        "{}:{}#{}",
        entry["host"].as_str().unwrap_or_default(),
        entry["repository"].as_str().unwrap_or_default(),
        entry["number"].as_u64().unwrap_or(0)
    )
}

impl Render for PullRequestsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let open = self.detail.is_some() && self.panel_open;
        let share = self.slide.at(open, (), window, cx);
        let panel = self.detail.clone().filter(|_| share > 0.);
        let maximized = panel
            .as_ref()
            .is_some_and(|detail| detail.read(cx).maximized);
        let panel_width = self.panel_width(window);
        // `@lg/pr-list`: the search takes its own row while the column is under 32rem.
        let narrow =
            window.viewport_size().width - crate::theme::sidebar_room(window) - panel_width * share
                < px(512.);
        let now = crate::time::now();
        let preferences = self.view_preferences();
        self.saved.sync(&preferences);
        let saved_dialog = crate::saved_views::dialog(self, &theme, window, cx);
        let facet_focused = self
            .facet_query
            .read(cx)
            .focus_handle(cx)
            .is_focused(window);
        let search_focused = self.search.read(cx).focus_handle(cx).is_focused(window);
        // Until the search has scrolled out of view: `pt-6` and the field's row.
        self.condensed = -self.scroll.offset().y > dp(24. + 34.);
        let typed = !self.search.read(cx).value().is_empty();
        self.search_open = self.condensed && search_focused && (self.search_open || typed);
        let in_header = self.search_in_header(cx);
        let groups = self.groups();
        let sections: Vec<AnyElement> = groups
            .iter()
            .map(|(index, rows)| {
                let (_, label, icon_name) = GROUPS[*index];
                let label = t(label);
                let tone = theme.muted_foreground.opacity(0.7);
                let rows: Vec<AnyElement> = rows
                    .iter()
                    .map(|row| self.row(row, &theme, now, cx))
                    .collect();
                div()
                    .flex()
                    .flex_col()
                    .gap(dp(2.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_3()
                            .pb_1()
                            .h(dp(20.))
                            .text_xs()
                            .line_height(dp(16.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(tone)
                            .child(icon(icon_name, dp(14.), tone))
                            .child(label)
                            .child(
                                div()
                                    .text_color(theme.muted_foreground.opacity(0.5))
                                    .child(rows.len().to_string()),
                            )
                            .child(div().flex_1().h(px(1.)).bg(theme.border)),
                    )
                    .children(rows)
                    .into_any_element()
            })
            .collect();
        let list = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(theme.background)
            .font_family(crate::prefs::ui_font())
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .h(TOPBAR_HEIGHT)
                    .pl(crate::theme::gutter_start())
                    .pr(dp(13.))
                    .child(
                        div()
                            .flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap(dp(12.))
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.foreground)
                            .when(!in_header, |row| {
                                row.child(div().min_w_0().truncate().child(t("Pull requests")))
                            })
                            .when(self.condensed, |row| {
                                row.when(!in_header, |row| {
                                    row.child(div().text_color(theme.icon_muted).child("/"))
                                })
                                .child(self.header_filters(&theme, cx))
                            }),
                    )
                    .when(self.condensed, |header| {
                        let search = if in_header {
                            self.search_field(30., search_focused, true, &theme)
                                .w(dp(224.))
                                .min_w(dp(96.))
                                .into_any_element()
                        } else {
                            header_button("pr-header-search", "search", &theme)
                                .tip(t("Search pull requests"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.search_open = true;
                                    this.focus_search(window, cx);
                                    cx.notify();
                                }))
                                .into_any_element()
                        };
                        let busy = self.pending > 0;
                        header
                            .child(search)
                            .child(
                                header_button("pr-header-refresh", "refresh-cw", &theme)
                                    .ml(dp(6.))
                                    .tip(t("Refresh pull requests"))
                                    .when(busy, |button| button.opacity(0.64).cursor_default())
                                    .when(!busy, |button| {
                                        button.on_click(
                                            cx.listener(|this, _, _, cx| this.refresh(cx)),
                                        )
                                    }),
                            )
                            .child(div().w(dp(11.)))
                    })
                    .when(panel.is_none(), |header| {
                        let available = self.detail.is_some();
                        let hover = theme.accent;
                        header.child(
                            div()
                                .id("prs-panel-toggle")
                                .flex()
                                .items_center()
                                .justify_center()
                                .size(dp(28.))
                                .rounded(radius())
                                .when(available, |button| {
                                    button
                                        .cursor_pointer()
                                        .hover(move |style| style.bg(hover))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.panel_open = true;
                                            cx.notify();
                                        }))
                                })
                                .tip(if available {
                                    t("Toggle right panel")
                                } else {
                                    t("Select a pull request first")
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
                    }),
            )
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .id("pr-list-scroll")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .track_scroll(&self.scroll)
                            .child(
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
                                        &theme,
                                        narrow,
                                        facet_focused,
                                        search_focused,
                                        cx,
                                    ))
                                    .child(self.list_body(sections, &theme, cx)),
                            ),
                    )
                    .child(crate::ui::top_fade(theme.background)),
            );
        div()
            .flex()
            .size_full()
            .bg(theme.background)
            .children(saved_dialog)
            .when(!maximized, |page| page.child(list))
            .when_some(panel, |page, panel| {
                let panel = div()
                    .flex_none()
                    .h_full()
                    .when(maximized, Styled::flex_1)
                    .when(!maximized, |slot| slot.w(panel_width))
                    .border_l_1()
                    .border_color(theme.border)
                    .child(panel)
                    .into_any_element();
                page.child(if maximized {
                    panel
                } else {
                    crate::motion::sliding(panel_width, share, panel)
                })
            })
    }
}

/// `size="icon-sm" variant="ghost"`.
fn header_button(id: &'static str, icon_name: &'static str, theme: &Theme) -> Stateful<Div> {
    let hover = theme.accent;
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(dp(28.))
        .rounded(radius())
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .child(icon(icon_name, dp(16.), theme.muted_foreground))
}

/// `PullRequestFilterOption`: value, label, glyph.
type FilterOption = menu::Choice;
type AuthorFacet = (Value, usize, usize);

/// `STATE_TABS`.
const STATE_OPTIONS: [FilterOption; 4] = [
    ("all", Word::meaning(0x904b_a7dd_648e_09c0, "All"), "layers"),
    (
        "open",
        Word::meaning(0xc25a_f012_d8b6_0677, "Open"),
        "git-pull-request-arrow",
    ),
    (
        "closed",
        Word::meaning(0xbcdb_d67c_1aa3_3eca, "Closed"),
        "git-pull-request-closed",
    ),
    ("merged", Word::plain("Merged"), "git-merge"),
];
/// `INVOLVEMENT_TABS`.
const INVOLVEMENT_OPTIONS: [FilterOption; 3] = [
    ("all", Word::meaning(0x904b_a7dd_648e_09c0, "All"), "layers"),
    ("reviewing", Word::plain("Reviewing"), "eye"),
    (
        "authored",
        Word::meaning(0x5fda_b46e_b9ca_236f, "Authored"),
        "pen-line",
    ),
];
const SORT_OPTIONS: [FilterOption; 7] = [
    ("ready", Word::plain("Merge readiness"), "list-checks"),
    ("blocked", Word::plain("Blocked on me"), "user-lock"),
    ("updated", Word::plain("Recently updated"), "clock"),
    ("newest", Word::plain("Newest shown"), "calendar-arrow-down"),
    ("oldest", Word::plain("Oldest shown"), "calendar-arrow-up"),
    ("largest", Word::plain("Largest shown"), "maximize-2"),
    ("smallest", Word::plain("Smallest shown"), "minimize-2"),
];
const DRAFT_OPTIONS: [FilterOption; 3] = [
    ("all", Word::meaning(0x904b_a7dd_648e_09c0, "All"), "layers"),
    ("only", Word::plain("Drafts only"), "git-pull-request-draft"),
    ("hide", Word::plain("Hide drafts"), "eye-off"),
];
const REVIEW_OPTIONS: [FilterOption; 5] = [
    ("all", Word::meaning(0x904b_a7dd_648e_09c0, "All"), "layers"),
    (
        "approved",
        Word::meaning(0x7618_2af1_ca82_e194, "Approved"),
        "circle-check",
    ),
    (
        "changes-requested",
        Word::plain("Changes requested"),
        "circle-x",
    ),
    (
        "review-required",
        Word::plain("Review required"),
        "circle-dashed",
    ),
    ("none", Word::plain("No reviews"), "circle-slash"),
];
const CHECKS_OPTIONS: [FilterOption; 3] = [
    ("all", Word::meaning(0x904b_a7dd_648e_09c0, "All"), "layers"),
    ("passing", Word::plain("Passing"), "circle-check"),
    (
        "failing",
        Word::meaning(0xb234_3e2c_b202_2cae, "Failing"),
        "circle-x",
    ),
];

/// How many loaded matches come before the host's answers (`HOSTED_CHOICE_ROOM`).
const HOSTED_CHOICE_ROOM: usize = 15;

impl crate::saved_views::SavedViewsHost for PullRequestsView {
    fn saved_views(&mut self) -> &mut crate::saved_views::SavedViews {
        &mut self.saved
    }

    fn saved_views_ref(&self) -> &crate::saved_views::SavedViews {
        &self.saved
    }

    /// `PullRequestListPreferences`: what a view keeps.
    fn view_preferences(&self) -> Value {
        json!({
            "state": self.state,
            "involvement": self.involvement,
            "sort": self.order,
            "query": self.query,
            "draft": self.draft,
            "review": self.review,
            "checks": self.checks,
            "author": self.author,
            "labels": self.labels,
            "projectId": self.project,
            "host": self.host,
            "environmentId": self.server,
        })
    }

    fn apply_view(&mut self, preferences: Value, window: &mut Window, cx: &mut Context<Self>) {
        let pick = |options: &[FilterOption], key: &str| {
            options
                .iter()
                .map(|option| option.0)
                .find(|value| preferences[key].as_str() == Some(*value))
        };
        self.state = pick(&STATE_OPTIONS, "state").unwrap_or("open");
        self.involvement = pick(&INVOLVEMENT_OPTIONS, "involvement").unwrap_or("all");
        self.order = pick(&SORT_OPTIONS, "sort").unwrap_or("ready");
        self.draft = pick(&DRAFT_OPTIONS, "draft");
        self.review = pick(&REVIEW_OPTIONS, "review");
        self.checks = pick(&CHECKS_OPTIONS, "checks");
        self.author = preferences["author"].as_str().map(str::to_owned);
        self.labels = preferences["labels"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|label| label.as_str().map(str::to_owned))
            .collect();
        let text = |key: &str| preferences[key].as_str().map(str::to_owned);
        self.project = text("projectId");
        self.host = text("host");
        self.server = text("environmentId");
        let query = preferences["query"].as_str().unwrap_or_default().to_owned();
        self.query = query.clone();
        self.search
            .update(cx, |search, cx| search.set_value(query, window, cx));
        self.load(cx);
    }

    fn close_views_menu(&mut self) {
        self.close_menu();
    }
}

impl menu::HasSubmenus for PullRequestsView {
    fn submenus(&mut self) -> &mut menu::Submenus {
        &mut self.submenus
    }

    fn submenu_opened(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(key, "author" | "labels") {
            self.facet_query.update(cx, |input, cx| {
                input.set_value(String::new(), window, cx);
                input.set_placeholder(
                    if key == "author" {
                        t("Search authors")
                    } else {
                        t("Search labels")
                    },
                    window,
                    cx,
                );
            });
            let handle = self.facet_query.read(cx).focus_handle(cx);
            window.focus(&handle, cx);
            self.search_hosted(cx);
        }
    }
}

impl PullRequestsView {
    /// `PullRequestListFilters` as `pullRequests.list` takes them, `None` when nothing is set.
    fn list_filters(&self) -> Option<Value> {
        let mut filters = serde_json::Map::new();
        for (key, value) in [
            ("draft", self.draft),
            ("review", self.review),
            ("checks", self.checks),
        ] {
            if let Some(value) = value {
                filters.insert(key.into(), json!(value));
            }
        }
        if let Some(author) = &self.author {
            filters.insert("author".into(), json!(author));
        }
        if !self.labels.is_empty() {
            let groups: Vec<Value> = self.labels.iter().take(10).map(|l| json!([l])).collect();
            filters.insert("labels".into(), json!(groups));
        }
        (!filters.is_empty()).then(|| Value::Object(filters))
    }

    /// The Filters button's count.
    fn filter_count(&self) -> usize {
        [
            self.state != "open",
            self.involvement != "all",
            self.project.is_some(),
            self.host.is_some(),
            self.server.is_some(),
            self.draft.is_some(),
            self.review.is_some(),
            self.checks.is_some(),
            self.author.is_some(),
        ]
        .into_iter()
        .filter(|set| *set)
        .count()
            + self.labels.len()
    }

    /// `collectPullRequestListFacets` over every loaded row: authors (with how many are
    /// open and in all), then labels with their counts.
    fn facets(&self) -> (Vec<AuthorFacet>, Vec<(Value, usize)>) {
        let mut authors: Vec<(Value, usize, usize)> = Vec::new();
        let mut labels: Vec<(Value, usize)> = Vec::new();
        let mut seen = HashSet::new();
        let entries = (self.answers.iter())
            .flat_map(BTreeMap::values)
            .filter_map(|answer| answer["entries"].as_array())
            .flatten()
            .filter(|entry| seen.insert(entry_key(entry)));
        for entry in entries {
            let state = entry["state"].as_str().unwrap_or("open");
            let in_state = self.state == "all" || state == self.state;
            if let Some(login) = entry["author"]["login"].as_str() {
                let key = login.to_lowercase();
                match authors.iter_mut().find(|(actor, _, _)| {
                    actor["login"].as_str().map(str::to_lowercase) == Some(key.clone())
                }) {
                    Some(held) => {
                        held.1 += usize::from(in_state);
                        held.2 += usize::from(state == "merged");
                    }
                    None => authors.push((
                        entry["author"].clone(),
                        usize::from(in_state),
                        usize::from(state == "merged"),
                    )),
                }
            }
            if !in_state {
                continue;
            }
            for label in entry["labels"].as_array().into_iter().flatten() {
                let Some(name) = label["name"].as_str() else {
                    continue;
                };
                let key = name.to_lowercase();
                match labels.iter_mut().find(|(held, _)| {
                    held["name"].as_str().map(str::to_lowercase) == Some(key.clone())
                }) {
                    Some(held) => held.1 += 1,
                    None => labels.push((label.clone(), 1)),
                }
            }
        }
        let login = |actor: &Value| actor["login"].as_str().unwrap_or_default().to_owned();
        authors.retain(|(_, count, _)| *count > 0);
        authors.sort_by(|a, b| {
            b.2.cmp(&a.2)
                .then(b.1.cmp(&a.1))
                .then_with(|| login(&a.0).cmp(&login(&b.0)))
        });
        let name = |label: &Value| label["name"].as_str().unwrap_or_default().to_owned();
        labels.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| name(&a.0).cmp(&name(&b.0))));
        (authors, labels)
    }

    /// `pullRequests.filterOptions` for the open picker and its typed text.
    fn search_hosted(&mut self, cx: &mut Context<Self>) {
        let kind = match self.submenus.open.as_deref() {
            Some("author") => "authors",
            Some("labels") => "labels",
            _ => return,
        };
        let query: String = self
            .facet_query
            .read(cx)
            .value()
            .trim()
            .chars()
            .take(100)
            .collect();
        let mut input = json!({ "kind": kind });
        if !query.is_empty() {
            input["query"] = json!(query);
        }
        self.hosted = None;
        self.hosted_pending = true;
        let session = self.session.read(cx);
        let requests: Vec<_> = (self.asked.iter())
            .map(|source| {
                let mut input = input.clone();
                self.narrow(&mut input, source);
                session.call_on(source.server, "pullRequests.filterOptions", input)
            })
            .collect();
        self.hosted_task = Some(cx.spawn(async move |this, cx| {
            let mut found: Option<Vec<Value>> = None;
            for request in requests {
                let Ok(answer) = request.await else { continue };
                let found = found.get_or_insert_default();
                let name = if kind == "authors" { "login" } else { "name" };
                for option in answer[kind].as_array().into_iter().flatten() {
                    if !found.iter().any(|held| held[name] == option[name]) {
                        found.push(option.clone());
                    }
                }
            }
            let _ = this.update(cx, |this, cx| {
                this.hosted_pending = false;
                this.hosted = Some(found.map(|found| json!({ kind: found })).ok_or(()));
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn close_menu(&mut self) {
        self.menu = None;
        self.submenus.close();
    }

    /// `PullRequestFilterRadioSubmenu`.
    #[allow(clippy::too_many_arguments)]
    fn radio_submenu(
        &self,
        key: &'static str,
        label: &'static str,
        options: &'static [FilterOption],
        value: &str,
        theme: &Theme,
        cx: &mut Context<Self>,
        pick: fn(&mut Self, &'static str),
    ) -> AnyElement {
        menu::radio_sub(
            key,
            &self.submenus,
            label,
            options,
            value,
            theme,
            cx,
            move |this: &mut Self, option, cx| {
                pick(this, option);
                this.load(cx);
            },
        )
    }

    fn facet_search(&self, theme: &Theme, focused: bool) -> AnyElement {
        menu::search_field(&self.facet_query, focused, theme)
    }

    fn hosted_list(&self, key: &str) -> Vec<Value> {
        match &self.hosted {
            Some(Ok(answer)) => answer[key].as_array().cloned().unwrap_or_default(),
            _ => Vec::new(),
        }
    }

    fn hosted_failed(&self) -> bool {
        matches!(self.hosted, Some(Err(())))
    }

    /// `PullRequestAuthorFilter`.
    fn author_submenu(&self, theme: &Theme, focused: bool, cx: &mut Context<Self>) -> AnyElement {
        let trailing = menu::value(
            self.author.clone().unwrap_or_else(|| t("Anyone").into()),
            theme,
        );
        menu::sub(
            "author",
            &self.submenus,
            menu::glyph("user-round", theme.muted_foreground.opacity(0.8)),
            menu::Name(t("Author").into()),
            Some(trailing),
            theme,
            cx,
            |cx| {
                let query = self.facet_query.read(cx).value().trim().to_lowercase();
                let (facets, _) = self.facets();
                let matches = |actor: &Value| {
                    [actor["login"].as_str(), actor["name"].as_str()]
                        .into_iter()
                        .flatten()
                        .any(|text| text.to_lowercase().contains(&query))
                };
                let loaded: Vec<(Value, usize)> = facets
                    .iter()
                    .filter(|(actor, _, _)| matches(actor))
                    .map(|(actor, _, merged)| (actor.clone(), *merged))
                    .collect();
                let key =
                    |actor: &Value| actor["login"].as_str().unwrap_or_default().to_lowercase();
                let mut seen: HashSet<String> =
                    loaded.iter().map(|(actor, _)| key(actor)).collect();
                let added: Vec<(Value, usize)> = self
                    .hosted_list("authors")
                    .into_iter()
                    .filter(|actor| seen.insert(key(actor)))
                    .map(|actor| (actor, 0))
                    .collect();
                let selected = self.author.as_deref().map(str::to_lowercase);
                let mut visible: Vec<(Value, usize)> = Vec::new();
                if let Some(login) = &self.author {
                    visible.push((json!({ "login": login }), 0));
                }
                visible.extend(
                    loaded
                        .iter()
                        .take(HOSTED_CHOICE_ROOM)
                        .cloned()
                        .chain(added)
                        .chain(loaded.iter().skip(HOSTED_CHOICE_ROOM).cloned())
                        .filter(|(actor, _)| Some(key(actor)) != selected),
                );
                visible.truncate(30);
                let mut rows = vec![self.facet_search(theme, focused)];
                // The author choices carry no check indicator, only the checked tint.
                rows.push(
                    menu::row("pr-author-anyone", theme)
                        .when(self.author.is_none(), |row| {
                            row.bg(theme.foreground.opacity(0.08))
                        })
                        .child(menu::glyph("layers", theme.foreground))
                        .child(menu::Name(t("Anyone").into()))
                        .on_click(cx.listener(|this, _, _, cx| {
                            if this.author.take().is_some() {
                                this.load(cx);
                            }
                            cx.notify();
                        }))
                        .into_any_element(),
                );
                for (actor, merged) in &visible {
                    let login = actor["login"].as_str().unwrap_or_default().to_owned();
                    let checked = Some(login.to_lowercase()) == selected;
                    let pick = login.clone();
                    rows.push(
                        menu::row(SharedString::from(format!("pr-author-{login}")), theme)
                            .when(checked, |row| row.bg(theme.foreground.opacity(0.08)))
                            .child(avatar(&login, 16., theme))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(menu::Name(login.clone().into())),
                            )
                            .when(*merged > 0, |row| {
                                row.child(
                                    div()
                                        .flex_none()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(tr!("{count} merges loaded", count = merged)),
                                )
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if this.author.as_deref().map(str::to_lowercase)
                                    != Some(pick.to_lowercase())
                                {
                                    this.author = Some(pick.clone());
                                    this.load(cx);
                                }
                                cx.notify();
                            }))
                            .into_any_element(),
                    );
                }
                if visible.is_empty() && !self.hosted_pending {
                    rows.push(menu::disabled_row(
                        if self.hosted_failed() {
                            t("Couldn't search authors on the host")
                        } else {
                            t("No authors found")
                        },
                        theme,
                    ));
                }
                rows
            },
        )
    }

    /// `PullRequestLabelFilter`.
    fn labels_submenu(&self, theme: &Theme, focused: bool, cx: &mut Context<Self>) -> AnyElement {
        let trailing = if self.labels.is_empty() {
            t("Any").to_owned()
        } else {
            tr!("{count} selected", count = self.labels.len())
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
                let query = self.facet_query.read(cx).value().trim().to_lowercase();
                let (_, facets) = self.facets();
                let name = |label: &Value| label["name"].as_str().unwrap_or_default().to_owned();
                let loaded: Vec<(Value, usize)> = facets
                    .into_iter()
                    .filter(|(label, _)| name(label).to_lowercase().contains(&query))
                    .collect();
                let mut seen: HashSet<String> = loaded
                    .iter()
                    .map(|(label, _)| name(label).to_lowercase())
                    .collect();
                let mut choices = loaded;
                choices.extend(
                    self.hosted_list("labels")
                        .into_iter()
                        .filter(|label| seen.insert(name(label).to_lowercase()))
                        .map(|label| (label, 0)),
                );
                // Picked labels no loaded row or answer carries stay listed first.
                let mut visible: Vec<(Value, usize)> = self
                    .labels
                    .iter()
                    .filter(|picked| {
                        !choices
                            .iter()
                            .any(|(label, _)| name(label).eq_ignore_ascii_case(picked))
                    })
                    .map(|picked| (json!({ "name": picked }), 0))
                    .collect();
                visible.extend(choices);
                let mut rows = vec![self.facet_search(theme, focused)];
                if visible.is_empty() && !self.hosted_pending {
                    rows.push(menu::disabled_row(
                        if self.hosted_failed() {
                            t("Couldn't search labels on the host")
                        } else {
                            crate::i18n::meaning(0xd14b_fd1e_3c33_026c, "No labels found")
                        },
                        theme,
                    ));
                }
                for (label, count) in visible {
                    let text = name(&label);
                    let checked = self.labels.iter().any(|l| l.eq_ignore_ascii_case(&text));
                    let dot = label["color"]
                        .as_str()
                        .and_then(menu::label_color)
                        .unwrap_or(theme.muted_foreground);
                    let content = div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .min_w_0()
                        .child(div().flex_none().size(dp(10.)).rounded_full().bg(dot))
                        .child(div().flex_1().min_w_0().truncate().child(text.clone()))
                        .when(count > 0, |row| {
                            row.child(
                                div()
                                    .flex_none()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(count.to_string()),
                            )
                        });
                    rows.push(
                        menu::checkbox(
                            SharedString::from(format!("pr-label-{text}")),
                            checked,
                            content,
                            theme,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if checked {
                                this.labels.retain(|l| !l.eq_ignore_ascii_case(&text));
                            } else {
                                this.labels.push(text.clone());
                            }
                            this.load(cx);
                            cx.notify();
                        }))
                        .into_any_element(),
                    );
                }
                rows
            },
        )
    }

    /// The Project submenu, those that could not be read last.
    fn project_submenu(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let session = self.session.read(cx);
        let machines: Vec<ServerKey> = (self.machines(session).iter())
            .map(|machine| machine.key)
            .collect();
        let projects = (session.shell.projects.iter())
            .filter(|project| machines.contains(&project.server) && !session.is_scratch(project));
        let choices =
            project_groups::filter_choices(session, projects, true, self.project.as_deref());
        let errors: HashMap<&str, &str> = (self.answers.iter())
            .flat_map(BTreeMap::values)
            .filter_map(|answer| answer["errors"].as_array())
            .flatten()
            .filter_map(|error| Some((error["projectId"].as_str()?, error["message"].as_str()?)))
            .collect();
        let mut rows = vec![menu::PickRow::all(t("All projects"), "layers")];
        rows.extend(choices.into_iter().map(|(project, title)| {
            let unavailable = errors.get(project.id.as_str());
            let unavailable = unavailable.map(|reason| SharedString::from((*reason).to_owned()));
            let id = project.id.clone();
            let theme = theme.clone();
            let project = project.clone();
            menu::PickRow {
                value: Some(id),
                label: title.clone().into(),
                mark: Box::new(move |_| {
                    crate::project_icon::project_icon(Some(&project), &title, dp(14.), &theme)
                }),
                unavailable,
            }
        }));
        rows.sort_by_key(|row| row.unavailable.is_some());
        let picked = self.project.as_deref();
        let pick = |this: &mut Self, project, cx: &mut Context<Self>| {
            this.project = project;
            this.load(cx);
        };
        menu::pick_sub(
            "project",
            &self.submenus,
            t("Project"),
            rows,
            picked,
            theme,
            cx,
            pick,
        )
    }

    /// Every host the listings name, "All" first.
    fn host_choices(&self) -> Vec<menu::PickRow> {
        let mut hosts: Vec<(String, String, Option<SharedString>)> = Vec::new();
        let providers = (self.answers.iter())
            .flat_map(BTreeMap::values)
            .filter_map(|answer| answer["providers"].as_array())
            .flatten();
        for provider in providers {
            let text = |key: &str| provider[key].as_str().unwrap_or_default().to_owned();
            let unavailable = (provider["configured"] == false).then(|| {
                let detail = provider["detail"].as_str();
                let detail = detail.unwrap_or(t("This host could not be read."));
                SharedString::from(detail.to_owned())
            });
            match hosts.iter_mut().find(|(host, ..)| *host == text("host")) {
                Some(held) if unavailable.is_none() => held.2 = None,
                Some(_) => {}
                None => hosts.push((text("host"), text("kind"), unavailable)),
            }
        }
        let shared = |kind: &str| hosts.iter().filter(|(_, other, _)| other == kind).count() > 1;
        let choices = hosts.iter().map(|(host, kind, unavailable)| {
            let label = if shared(kind) {
                host.clone()
            } else {
                crate::issues::tracker_name(kind)
            };
            let kind = kind.clone();
            menu::PickRow {
                value: Some(host.clone()),
                label: label.into(),
                mark: Box::new(move |ink| crate::ui::host_mark(&kind, dp(14.), ink)),
                unavailable: unavailable.clone(),
            }
        });
        std::iter::once(menu::PickRow::all(
            crate::i18n::meaning(0x904b_a7dd_648e_09c0, "All"),
            "plug-2",
        ))
        .chain(choices)
        .collect()
    }

    fn server_submenu(&self, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let session = self.session.read(cx);
        let mut machines = session.connected_machines();
        machines.retain(|machine| machine.environment_id().is_some());
        if machines.len() < 2 && self.server.is_none() {
            return None;
        }
        machines.sort_by_key(|machine| machine.environment_id());
        let mut rows = vec![menu::PickRow::all(t("All servers"), "layers")];
        rows.extend(machines.into_iter().map(|machine| {
            let glyph = machine.icon();
            menu::PickRow {
                value: machine.environment_id().map(str::to_owned),
                label: machine.saved.label.clone().into(),
                mark: Box::new(move |ink| menu::glyph(glyph, ink)),
                unavailable: None,
            }
        }));
        let picked = self.server.as_deref();
        let pick = |this: &mut Self, server, cx: &mut Context<Self>| {
            this.server = server;
            this.project = None;
            this.load(cx);
        };
        let server = menu::pick_sub(
            "server",
            &self.submenus,
            t("Server"),
            rows,
            picked,
            theme,
            cx,
            pick,
        );
        Some(server)
    }

    /// `PullRequestFiltersMenu`.
    fn filters_menu(
        &self,
        theme: &Theme,
        focused: bool,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let state = self.state;
        let involvement = self.involvement;
        let separator = || menu::separator(theme).into_any_element();
        let mut rows = vec![
            self.radio_submenu(
                "state",
                crate::i18n::meaning(0xfe4d_9614_37e6_6da1, "State"),
                &STATE_OPTIONS,
                state,
                theme,
                cx,
                |this, v| {
                    this.state = v;
                },
            ),
            self.radio_submenu(
                "involvement",
                t("Involvement"),
                &INVOLVEMENT_OPTIONS,
                involvement,
                theme,
                cx,
                |this, v| this.involvement = v,
            ),
            separator(),
            self.author_submenu(theme, focused, cx),
            self.labels_submenu(theme, focused, cx),
            self.radio_submenu(
                "draft",
                crate::i18n::meaning(0x3364_5417_6dc6_4618, "Draft"),
                &DRAFT_OPTIONS,
                self.draft.unwrap_or("all"),
                theme,
                cx,
                |this, v| this.draft = (v != "all").then_some(v),
            ),
            self.radio_submenu(
                "review",
                crate::i18n::meaning(0x724d_8589_15fa_c684, "Review"),
                &REVIEW_OPTIONS,
                self.review.unwrap_or("all"),
                theme,
                cx,
                |this, v| this.review = (v != "all").then_some(v),
            ),
            self.radio_submenu(
                "checks",
                crate::i18n::meaning(0x0437_621f_c311_ddec, "Checks"),
                &CHECKS_OPTIONS,
                self.checks.unwrap_or("all"),
                theme,
                cx,
                |this, v| this.checks = (v != "all").then_some(v),
            ),
        ];
        let hosts = self.host_choices();
        if hosts.len() > 2 {
            rows.push(separator());
            let picked = self.host.as_deref();
            let pick = |this: &mut Self, host, cx: &mut Context<Self>| {
                this.host = host;
                this.load(cx);
            };
            rows.push(menu::pick_sub(
                "host",
                &self.submenus,
                t("Host"),
                hosts,
                picked,
                theme,
                cx,
                pick,
            ));
        }
        if let Some(server) = self.server_submenu(theme, cx) {
            rows.extend([separator(), server]);
        }
        rows.extend([separator(), self.project_submenu(theme, cx)]);
        rows
    }
}
