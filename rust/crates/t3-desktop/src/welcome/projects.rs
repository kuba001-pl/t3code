//! The Welcome page's projects (`ProjectsSection`, `useProjectImport`, `projectImport.logic.ts`):
//! folders found in the agents' own history, imported with their threads.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::Duration;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Div, FontWeight, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Task, div,
};
use serde::Deserialize;
use serde_json::json;
use t3_client::t3_protocol::common::new_id;
use t3_client::t3_protocol::config::ServerProvider;
use t3_client::t3_protocol::shell::{ProjectShell, ServerKey};

use super::{WelcomeEvent, WelcomeView, band, row_icon};
use crate::i18n::t;
use crate::prefs::dp;
use crate::settings::pages::pairing_link::{checkbox, mixed_checkbox};
use crate::settings::store;
use crate::settings::widgets::{self, fade, ghost_button, ghost_muted_button, outline_button};
use crate::theme::Theme;
use crate::toast::{self, Kind, Toast};
use crate::ui::{Tipped as _, driver_icon, icon};

/// The client setting that keeps each environment's choices until setup is finished.
const STORED: &str = "welcomeImportSelection";
/// `AgentSessionSource` and `IMPORT_SOURCE_NAMES`.
const SOURCES: [(&str, &str); 3] = [
    ("claudeAgent", "Claude Code"),
    ("codex", "Codex"),
    ("pi", "Pi"),
];
const RECENT_DAYS: i64 = 30;
const RECENT_MIN_THREADS: u64 = 3;
/// `waitForProject`.
const LANDING_WAIT: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Candidate {
    path: String,
    title: String,
    project_id: Option<String>,
    sources: Vec<String>,
    thread_count: u64,
    last_active_at: Option<String>,
    /// Absent from servers that predate git scans, null for a folder without a repository.
    #[serde(deserialize_with = "present")]
    git: Option<Option<Git>>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Git {
    remote_key: Option<String>,
    repository: Option<String>,
}

fn present<'de, D: serde::Deserializer<'de>>(from: D) -> Result<Option<Option<Git>>, D::Error> {
    Option::deserialize(from).map(Some)
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Scan {
    candidates: Vec<Candidate>,
    truncated: bool,
}

/// `WelcomeImportSelection`.
#[derive(Clone, Default, Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase", default)]
pub(super) struct Selection {
    known_keys: BTreeSet<String>,
    keys: BTreeSet<String>,
    opted_out: bool,
}

struct Attempt {
    project: String,
    command: String,
}

/// What the page knows of the projects of one machine.
pub struct Projects {
    pub server: ServerKey,
    /// Opened by Settings to import, so it shows before an agent is ready.
    pub review: bool,
    requested: bool,
    scan: Option<Scan>,
    failure: Option<String>,
    scanning: Option<Task<()>>,
    selection: Option<Selection>,
    reviewing: bool,
    usage: bool,
    closed: HashSet<String>,
    other_open: bool,
    importing: bool,
    /// The projects of the last import, in the order they were listed.
    chosen: Vec<String>,
    attempts: HashMap<String, Attempt>,
    threads: HashMap<String, u64>,
    finished: HashMap<String, String>,
    with_history: HashMap<String, String>,
    warning: Option<String>,
    keep_choices: bool,
    landing: Option<String>,
    work: Option<Task<()>>,
}

impl Projects {
    pub(super) fn new(server: ServerKey, review: bool, stored: Option<Selection>) -> Self {
        Self {
            server,
            review,
            requested: review || stored.is_some(),
            scan: None,
            failure: None,
            scanning: None,
            selection: stored,
            reviewing: review,
            usage: true,
            closed: HashSet::new(),
            other_open: false,
            importing: false,
            chosen: Vec::new(),
            attempts: HashMap::new(),
            threads: HashMap::new(),
            finished: HashMap::new(),
            with_history: HashMap::new(),
            warning: None,
            keep_choices: false,
            landing: None,
            work: None,
        }
    }

    fn candidates(&self) -> &[Candidate] {
        self.scan.as_ref().map_or(&[], |scan| &scan.candidates)
    }

    fn selected(&self, roots: &Roots, now: i64) -> Vec<&Candidate> {
        let none = Selection::default();
        let selection = self.selection.as_ref().unwrap_or(&none);
        if selection.opted_out {
            return Vec::new();
        }
        let chosen = |candidate: &&Candidate| {
            if selection.known_keys.contains(&candidate.path) {
                selection.keys.contains(&candidate.path)
            } else {
                is_recent(candidate, now) && roots.is_new(candidate)
            }
        };
        self.candidates().iter().filter(chosen).collect()
    }

    fn imported_threads(&self) -> u64 {
        let of = |path| self.threads.get(path).copied().unwrap_or(0);
        self.chosen.iter().map(of).sum()
    }

    /// `resolveOnboardingLandingProject`.
    fn landing(&self) -> Option<String> {
        let first = |known: &HashMap<String, String>| {
            let mut chosen = self.chosen.iter();
            chosen.find_map(|path| known.get(path).cloned())
        };
        first(&self.with_history).or_else(|| first(&self.finished))
    }
}

/// `normalizeProjectPathForComparison`.
fn comparable(path: &str) -> String {
    let path = path.trim();
    let windows = path.starts_with(r"\\")
        || path.starts_with("//") && path.contains('\\')
        || matches!(path.as_bytes(), [drive, b':', ..] if drive.is_ascii_alphabetic());
    if !windows {
        let trimmed = path.trim_end_matches('/');
        return if trimmed.is_empty() { path } else { trimmed }.to_owned();
    }
    let trimmed = path.trim_end_matches(['/', '\\']);
    let root = if trimmed.len() == 2 { r"\" } else { "" };
    format!("{trimmed}{root}").replace('/', r"\").to_lowercase()
}

/// The folders of a machine's projects.
struct Roots(HashMap<String, String>);

impl Roots {
    fn of(projects: &[ProjectShell], server: ServerKey) -> Self {
        let own = projects.iter().filter(|project| project.server == server);
        Self(
            own.map(|project| (comparable(&project.workspace_root), project.id.clone()))
                .collect(),
        )
    }

    /// `resolveOnboardingProjectId`: the server's match first, the client's list can lag behind.
    fn project(&self, candidate: &Candidate) -> Option<String> {
        let known = || self.0.get(&comparable(&candidate.path)).cloned();
        candidate.project_id.clone().or_else(known)
    }

    fn is_new(&self, candidate: &Candidate) -> bool {
        self.project(candidate).is_none()
    }
}

/// `partitionOnboardingProjects`: what is picked by itself.
fn is_recent(candidate: &Candidate, now: i64) -> bool {
    let at = candidate.last_active_at.as_deref();
    !matches!(candidate.git, Some(None))
        && candidate.thread_count >= RECENT_MIN_THREADS
        && at
            .and_then(crate::time::parse_iso)
            .is_some_and(|at| at <= now && at >= now - RECENT_DAYS * 86_400)
}

struct Group<'a> {
    key: String,
    label: &'a str,
    candidates: Vec<&'a Candidate>,
}

impl Group<'_> {
    fn last_active(&self) -> Option<&str> {
        let all = self.candidates.iter();
        all.filter_map(|one| one.last_active_at.as_deref()).max()
    }
}

/// `groupOnboardingProjects`: repositories, the latest first, then folders without one.
fn grouped(candidates: &[Candidate]) -> (Vec<Group<'_>>, Vec<&Candidate>) {
    let mut groups: Vec<Group> = Vec::new();
    let mut other = Vec::new();
    for candidate in candidates {
        let git = match &candidate.git {
            Some(None) => {
                other.push(candidate);
                continue;
            }
            Some(Some(git)) => Some(git),
            None => None,
        };
        let key = git.and_then(|git| git.remote_key.as_ref()).map_or_else(
            || format!("path:{}", candidate.path),
            |key| format!("remote:{key}"),
        );
        if let Some(group) = groups.iter_mut().find(|group| group.key == key) {
            group.candidates.push(candidate);
            continue;
        }
        let repository = git.and_then(|git| git.repository.as_deref());
        groups.push(Group {
            key,
            label: repository.unwrap_or(&candidate.title),
            candidates: vec![candidate],
        });
    }
    groups.sort_by(|left, right| {
        let label = || left.label.to_lowercase().cmp(&right.label.to_lowercase());
        // The later time first, and one without a time last: `None` is the smallest.
        right
            .last_active()
            .cmp(&left.last_active())
            .then_with(label)
    });
    (groups, other)
}

/// `splitOnboardingProjectPath`: the folders above, and the name.
fn split_path(path: &str) -> (&str, &str) {
    let trimmed = path.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() || trimmed.ends_with(':') {
        return ("", path);
    }
    let cut = trimmed.rfind(['/', '\\']).map_or(0, |at| at + 1);
    trimmed.split_at(cut)
}

/// `useImportSourcesLabel`: only agents that are on are read.
fn sources(providers: &[ServerProvider]) -> Vec<&'static str> {
    let on = |driver: &str| {
        let mut providers = providers.iter();
        providers.any(|provider| provider.enabled && provider.driver == driver)
    };
    let on = SOURCES.iter().filter(|(driver, _)| on(driver));
    on.map(|(_, name)| *name).collect()
}

/// What the footer of the page needs to know.
pub struct Start {
    pub label: String,
    pub importing: bool,
}

impl WelcomeView {
    /// Opens the page to import a machine's projects (`/welcome#projects:<environment>`).
    pub fn import_projects(&mut self, server: ServerKey, cx: &mut Context<Self>) {
        if !self.projects.importing {
            self.reset_projects(server, true, cx);
            self.scan_projects(cx);
        }
    }

    /// The page as it opens by itself, for the machine in use.
    pub fn open(&mut self, cx: &mut Context<Self>) {
        let server = self.session.read(cx).key;
        if self.projects.importing {
            return;
        }
        if self.projects.server != server || self.projects.review {
            self.reset_projects(server, false, cx);
        }
        self.scan_projects(cx);
    }

    fn reset_projects(&mut self, server: ServerKey, review: bool, cx: &mut Context<Self>) {
        let environment = self.environment(server, cx);
        let stored = store::client_value(STORED, cx)[&environment].clone();
        let stored = serde_json::from_value(stored).ok();
        self.projects = Projects::new(server, review, stored);
        cx.notify();
    }

    fn environment(&self, server: ServerKey, cx: &Context<Self>) -> String {
        let session = self.session.read(cx);
        let id = session.machine(server).environment_id();
        id.unwrap_or_default().to_owned()
    }

    fn select(&mut self, selection: Option<Selection>, cx: &mut Context<Self>) {
        let environment = self.environment(self.projects.server, cx);
        let mut stored = store::client_value(STORED, cx);
        if !stored.is_object() {
            stored = json!({});
        }
        stored[&environment] = json!(selection);
        store::set_client(vec![(STORED.to_owned(), stored)], cx);
        self.projects.selection = selection;
        cx.notify();
    }

    fn select_keys(&mut self, keys: BTreeSet<String>, opted_out: bool, cx: &mut Context<Self>) {
        let known = self.projects.candidates().iter();
        let selection = Selection {
            known_keys: known.map(|candidate| candidate.path.clone()).collect(),
            keys,
            opted_out,
        };
        self.select(Some(selection), cx);
    }

    fn toggle(&mut self, paths: &[String], on: bool, cx: &mut Context<Self>) {
        let mut keys = self.selected_paths(cx);
        for path in paths {
            if on {
                keys.insert(path.clone());
            } else {
                keys.remove(path);
            }
        }
        self.select_keys(keys, false, cx);
    }

    fn roots(&self, cx: &Context<Self>) -> Roots {
        let session = self.session.read(cx);
        let server = self.projects.server;
        Roots::of(&session.shell.projects, server)
    }

    fn selected_paths(&self, cx: &Context<Self>) -> BTreeSet<String> {
        let selected = self.projects.selected(&self.roots(cx), crate::time::now());
        selected.iter().map(|one| one.path.clone()).collect()
    }

    fn may_import(&self, cx: &Context<Self>) -> bool {
        let session = self.session.read(cx);
        session.machine(self.projects.server).may_operate()
    }

    /// Reads the agents' history, once somebody asked for it.
    fn scan_projects(&mut self, cx: &mut Context<Self>) {
        let projects = &mut self.projects;
        if !projects.requested || projects.scanning.is_some() {
            return;
        }
        let server = projects.server;
        let answer = (self.session.read(cx)).call_on(server, "agentSessions.scan", json!({}));
        self.projects.scanning = Some(cx.spawn(async move |this, cx| {
            let answer = answer.await;
            let _ = this.update(cx, |this, cx| {
                let projects = &mut this.projects;
                projects.scanning = None;
                let read = answer.map_err(|failure| failure.message);
                match read.and_then(|value| {
                    serde_json::from_value(value).map_err(|error| error.to_string())
                }) {
                    Ok(scan) => {
                        projects.scan = Some(scan);
                        projects.failure = None;
                    }
                    Err(error) => projects.failure = Some(error),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn find_projects(&mut self, cx: &mut Context<Self>) {
        self.projects.requested = true;
        self.scan_projects(cx);
        if !self.projects.usage {
            return;
        }
        let server = self.projects.server;
        let session = self.session.read(cx);
        let machine = session.machine(server);
        let instances = &machine.server_settings["providerInstances"];
        let unanswered = machine.providers.iter().filter(|provider| {
            let own = SOURCES.iter().any(|(driver, _)| *driver == provider.driver);
            own && provider.enabled
                && instances[provider.instance_id.as_str()]["usageAccess"].is_null()
        });
        let answers: Vec<_> = unanswered
            .map(|provider| {
                let mut instance = instances[provider.instance_id.as_str()].clone();
                if !instance.is_object() {
                    instance = json!({ "driver": provider.driver });
                }
                instance["usageAccess"] = "allowed".into();
                let input = json!({ "patch": {}, "providerInstanceMutation": {
                    "operation": "upsert", "instanceId": provider.instance_id, "instance": instance,
                } });
                session.call_on(server, "server.updateSettings", input)
            })
            .collect();
        // Discovery goes ahead either way; Usage asks again for any agent that did not save.
        cx.spawn(async move |_, cx| {
            let mut failed = false;
            for answer in answers {
                failed |= answer.await.is_err();
            }
            if failed {
                let says = Toast::new(Kind::Error, t("Could not save usage access"));
                cx.update(|cx| toast::show(says, cx));
            }
        })
        .detach();
    }

    /// Whether the page may be left; while it finishes, it says why not.
    pub(super) fn may_leave(&self, cx: &mut Context<Self>) -> bool {
        if self.projects.importing {
            let says = Toast::new(Kind::Info, t("Finishing setup")).description(t("One moment."));
            toast::show(says.id("welcome-finishing"), cx);
        }
        !self.projects.importing
    }

    /// `start`: imports what is picked, then opens the app.
    pub(super) fn start(&mut self, shown: bool, cx: &mut Context<Self>) {
        if self.projects.importing {
            return;
        }
        let picked = self.projects.selected(&self.roots(cx), crate::time::now());
        let picked: Vec<Candidate> = picked.into_iter().cloned().collect();
        let projects = &mut self.projects;
        projects.keep_choices =
            projects.requested && projects.scan.is_none() || !shown && !picked.is_empty();
        if picked.is_empty() || !shown || !self.may_import(cx) {
            self.land(cx);
            return;
        }
        // Stored now, so after a restart mid-import these stay picked even once they exist.
        let keys = picked.iter().map(|candidate| candidate.path.clone());
        self.select_keys(keys.collect(), false, cx);
        self.import(picked, cx);
    }

    fn import(&mut self, picked: Vec<Candidate>, cx: &mut Context<Self>) {
        let server = self.projects.server;
        self.projects.importing = true;
        self.projects.warning = None;
        self.projects.chosen = picked.iter().map(|one| one.path.clone()).collect();
        cx.notify();
        self.projects.work = Some(cx.spawn(async move |this, cx| {
            let (mut skipped, mut scan_again) = (0, false);
            for candidate in &picked {
                let path = &candidate.path;
                // None: another step ends the import. Some(None): this one is done already.
                let step = this.update(cx, |this, cx| {
                    if !this.may_import(cx) {
                        this.projects.importing = false;
                        cx.notify();
                        return None;
                    }
                    if this.projects.finished.contains_key(path) {
                        return Some(None);
                    }
                    if let Some(known) = this.roots(cx).project(candidate) {
                        return Some(Some((known, None)));
                    }
                    let attempts = &mut this.projects.attempts;
                    let attempt = attempts.entry(path.clone()).or_insert_with(|| {
                        let project = new_id();
                        let command = format!("onboarding:project:create:{project}");
                        Attempt { project, command }
                    });
                    let input = json!({
                        "type": "project.create",
                        "commandId": attempt.command,
                        "projectId": attempt.project,
                        "title": candidate.title,
                        "workspaceRoot": path,
                        "createWorkspaceRootIfMissing": false,
                        "defaultModelSelection": null,
                    });
                    let project = attempt.project.clone();
                    let session = this.session.read(cx);
                    let made = session.call_on(server, "projects.mutate", input);
                    Some(Some((project, Some(made))))
                });
                let Ok(Some(step)) = step else { return };
                let Some((project, made)) = step else {
                    continue;
                };
                if let Some(made) = made
                    && made.await.is_err()
                {
                    scan_again = true;
                    let forget = |this: &mut Self, _: &mut Context<Self>| {
                        this.projects.attempts.remove(path);
                    };
                    if this.update(cx, forget).is_err() {
                        return;
                    }
                    continue;
                }
                let input = json!({ "projectId": project, "expectedWorkspaceRoot": path });
                let call = this.update(cx, |this, cx| {
                    let session = this.session.read(cx);
                    session.call_on(server, "agentSessions.import", input)
                });
                let Ok(call) = call else { return };
                let answer = call.await;
                let kept = this.update(cx, |this, _| {
                    let projects = &mut this.projects;
                    let Ok(answer) = answer else {
                        projects.attempts.remove(path);
                        return false;
                    };
                    let count = |key: &str| answer[key].as_u64().unwrap_or(0);
                    let (imported, missed) = (count("importedCount"), count("skippedCount"));
                    *projects.threads.entry(path.clone()).or_default() += imported;
                    skipped += missed;
                    if imported > 0 {
                        (projects.with_history).insert(path.clone(), project.clone());
                    }
                    if missed == 0 {
                        projects.finished.insert(path.clone(), project.clone());
                    }
                    true
                });
                match kept {
                    Ok(kept) => scan_again |= !kept,
                    Err(_) => return,
                }
            }
            let _ = this.update(cx, |this, cx| {
                let projects = &mut this.projects;
                projects.importing = false;
                let done = |path| projects.finished.contains_key(path);
                if !projects.chosen.iter().all(done) {
                    projects.warning = Some(shortfall(projects.imported_threads(), skipped));
                }
                if scan_again {
                    this.scan_projects(cx);
                }
                this.land(cx);
            });
        }));
    }

    /// `finishAfterImport`: opens the first imported project once the app knows of it.
    fn land(&mut self, cx: &mut Context<Self>) {
        // Busy until the page is left, so Start cannot run the import again meanwhile.
        self.projects.importing = true;
        self.projects.landing = self.projects.landing();
        cx.notify();
        if self.projects.landing.is_none() || self.landed(cx) {
            self.finish(cx);
            return;
        }
        self.projects.work = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(LANDING_WAIT).await;
            let _ = this.update(cx, |this, cx| {
                this.projects.landing = None;
                this.finish(cx);
            });
        }));
    }

    /// Called whenever the session changes: the project the page waits for may be there now.
    pub(super) fn follow_landing(&mut self, cx: &mut Context<Self>) {
        if self.projects.landing.is_some() && self.landed(cx) {
            self.finish(cx);
        }
    }

    fn landed(&self, cx: &Context<Self>) -> bool {
        let session = self.session.read(cx);
        let mut projects = session.shell.projects.iter();
        let landing = self.projects.landing.as_deref();
        projects.any(|project| {
            project.server == self.projects.server && Some(project.id.as_str()) == landing
        })
    }

    fn finish(&mut self, cx: &mut Context<Self>) {
        let projects = &mut self.projects;
        let landing = projects.landing.take();
        let (server, review) = (projects.server, projects.review);
        let (warning, threads) = (projects.warning.take(), projects.imported_threads());
        if !projects.keep_choices && projects.selection.is_some() {
            self.select(None, cx);
        }
        self.reset_projects(server, review, cx);
        cx.emit(WelcomeEvent::Done(landing.map(|project| (server, project))));
        if let Some(warning) = warning {
            let title = t("Some history was not imported");
            let says = Toast::new(Kind::Warning, title).description(warning);
            toast::show(says.stays(), cx);
        } else if threads > 0 {
            let title = tr!("Imported {count} threads", count = threads);
            toast::show(Toast::new(Kind::Success, title), cx);
        }
    }

    /// `newCount` and the label of Start.
    pub(super) fn start_state(&self, shown: bool, cx: &Context<Self>) -> Start {
        let roots = self.roots(cx);
        let mut picked = self.projects.selected(&roots, crate::time::now());
        if !shown || !self.may_import(cx) {
            picked.clear();
        }
        let new = picked.iter().filter(|one| roots.is_new(one)).count();
        let importing = self.projects.importing;
        let label = match (importing, picked.is_empty(), new) {
            (true, false, _) => t("Importing…").to_owned(),
            (true, true, _) => t("Starting…").to_owned(),
            (false, _, 1..) => tr!("Import {count} projects and start", count = new),
            (false, false, 0) => t("Import threads and start").to_owned(),
            (false, true, 0) => crate::i18n::meaning(0xac91_67d5_a510_730a, "Start").to_owned(),
        };
        Start { label, importing }
    }

    pub(super) fn projects_section(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let session = self.session.read(cx);
        let names = sources(&session.machine(self.projects.server).providers);
        let listed = crate::i18n::listed(&names);
        let content = if self.projects.requested {
            self.found_projects(&listed, theme, cx)?
        } else if names.is_empty() {
            return None;
        } else {
            self.offer_projects(&listed, theme, cx)
        };
        Some(band(t("Projects"), content, theme).into_any_element())
    }

    /// `FindProjectsSection`.
    fn offer_projects(&self, listed: &str, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let (usage, busy) = (self.projects.usage, self.projects.importing);
        let about = tr!(
            "T3 Code can read your {} session history to find the folders you worked in, and their git remotes.",
            _ = listed
        );
        let find = outline_button("welcome-find", None, t("Find my projects"), false, theme)
            .when(busy, |button| button.opacity(0.64))
            .when(!busy, |button| {
                button.on_click(cx.listener(|this, _, _, cx| this.find_projects(cx)))
            });
        let mark = icon("folder-search", dp(16.), theme.muted_foreground);
        div()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .min_h(dp(40.))
                    .py_1()
                    .child(row_icon(mark, theme))
                    .child(titled(t("Bring in your projects").to_owned(), about, theme))
                    .child(find),
            )
            .child(
                div()
                    .id("welcome-usage")
                    .flex()
                    .items_center()
                    .gap_3()
                    .py_1()
                    .pl_8()
                    .text_xs()
                    .line_height(dp(16.))
                    .text_color(theme.muted_foreground)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.projects.usage = !this.projects.usage;
                        cx.notify();
                    }))
                    .child(row_icon(checkbox(usage, busy, theme), theme))
                    .child(div().flex_1().min_w_0().child(t("Also show my usage stats from these agents, which can read their sign-in to check limits"))),
            )
    }

    /// `ProjectsSection`; none where the history holds nothing.
    fn found_projects(
        &mut self,
        listed: &str,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let retry = ghost_button("welcome-scan", None, Some(t("Retry").into()), 28., theme)
            .on_click(cx.listener(|this, _, _, cx| this.scan_projects(cx)));
        let line = |text: String, height: f32| {
            div()
                .text_sm()
                .line_height(dp(height))
                .text_color(theme.muted_foreground)
                .child(text)
        };
        let cut = self
            .projects
            .scan
            .as_ref()
            .is_some_and(|scan| scan.truncated);
        let cut =
            cut.then(|| t("Scan limit reached. Some projects or conversations may be missing."));
        let failure = self.projects.failure.clone();
        if self.projects.candidates().is_empty() {
            if self.projects.scanning.is_some() {
                let says = tr!("Looking for projects in your {} history…", _ = listed);
                return Some(line(says, 40.));
            }
            if let Some(error) = failure {
                let says = tr!("Could not check projects. {error}", error);
                let row = div().flex().items_center().justify_between().gap_3();
                let says = line(says, 20.).min_w_0();
                return Some(row.min_h(dp(40.)).child(says).child(retry));
            }
            return cut.map(|cut| line(cut.to_owned(), 40.).text_xs());
        }
        let now = crate::time::now();
        let (roots, may) = (self.roots(cx), self.may_import(cx));
        let projects = &self.projects;
        let (busy, reviewing) = (projects.importing, projects.reviewing);
        let candidates = projects.candidates();
        let picked: BTreeSet<String> = (projects.selected(&roots, now).iter())
            .map(|one| one.path.clone())
            .collect();
        // Checking the box picks recent new projects, else any new ones, else everything listed.
        let paths = |keep: &dyn Fn(&Candidate) -> bool| -> BTreeSet<String> {
            let kept = candidates.iter().filter(|one| keep(one));
            kept.map(|one| one.path.clone()).collect()
        };
        let all = paths(&|_| true);
        let recent = paths(&|one| is_recent(one, now) && roots.is_new(one));
        let fresh = paths(&|one| roots.is_new(one));
        let usual = [recent, fresh].into_iter().find(|some| !some.is_empty());
        let usual = usual.unwrap_or_else(|| all.clone());
        let (count, total) = (picked.len(), candidates.len());
        let partial = count > 0 && count < total && picked != usual;
        let any = may && count > 0;
        let headline = if any {
            tr!("Import {count} projects and their threads", count)
        } else {
            t("Import projects and their threads").to_owned()
        };
        let mark = if any && partial {
            mixed_checkbox(busy, theme)
        } else {
            checkbox(any, busy || !may, theme)
        };
        let review = may.then(|| {
            let label = if reviewing {
                t("Hide").to_owned()
            } else {
                tr!("Review all {count}", count = total)
            };
            let arrow = if reviewing {
                "chevron-up"
            } else {
                "chevron-down"
            };
            ghost_muted_button("welcome-review", None, Some(label.into()), 24., theme)
                .child(icon(arrow, dp(14.), theme.muted_foreground).mr(dp(widgets::ICON_INSET)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.projects.reviewing = !reviewing;
                    cx.notify();
                }))
        });
        let head = div()
            .flex()
            .items_center()
            .gap_3()
            .min_h(dp(40.))
            .py_1()
            .child(
                div()
                    .id("welcome-import")
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_3()
                    .when(!busy && may, |label| {
                        let usual = if count > 0 && !partial {
                            BTreeSet::new()
                        } else {
                            usual
                        };
                        label.on_click(cx.listener(move |this, _, _, cx| {
                            this.select_keys(usual.clone(), usual.is_empty(), cx);
                        }))
                    })
                    .child(row_icon(mark, theme))
                    .child(titled(
                        headline,
                        tr!("From your {} history", _ = listed),
                        theme,
                    )),
            )
            .children(review);
        let list = (reviewing && may).then(|| self.review_list(&all, &picked, theme, cx));
        let missing = cut.map(|cut| line(cut.to_owned(), 16.).text_xs().pl_8());
        let failed = failure.map(|error| {
            let says = tr!("Could not check projects again. {error}", error);
            let row = div().flex().items_center().justify_between().gap_3().pl_8();
            row.child(line(says, 20.).min_w_0()).child(retry)
        });
        let denied = (!may).then(|| {
            line(
                t("This connection cannot import projects or thread history.").to_owned(),
                20.,
            )
            .text_color(theme.destructive)
            .pt_1()
            .pl_8()
        });
        Some(
            div()
                .child(head)
                .children(list)
                .children(missing)
                .children(failed)
                .children(denied),
        )
    }

    fn review_list(
        &self,
        all: &BTreeSet<String>,
        picked: &BTreeSet<String>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let projects = &self.projects;
        let busy = projects.importing;
        let small = |id: &'static str, label: &'static str, off: bool| {
            ghost_button(id, None, Some(label.into()), 24., theme)
                .when(off || busy, |button| button.opacity(0.64).cursor_default())
        };
        let (none_left, none) = (picked.len() == all.len(), picked.is_empty());
        let every = all.clone();
        let buttons = div()
            .flex()
            .items_center()
            .gap_1()
            .child(small("welcome-all", t("Select all"), none_left).when(
                !none_left && !busy,
                |button| {
                    button.on_click(cx.listener(move |this, _, _, cx| {
                        this.select_keys(every.clone(), false, cx);
                    }))
                },
            ))
            .child(
                small("welcome-none", t("Select none"), none).when(!none && !busy, |button| {
                    button.on_click(cx.listener(|this, _, _, cx| {
                        this.select_keys(BTreeSet::new(), true, cx);
                    }))
                }),
            );
        let says = tr!(
            "{selected} of {total} selected",
            selected = picked.len(),
            total = all.len()
        );
        let (groups, other) = grouped(projects.candidates());
        let now = crate::time::now();
        let mut rows: Vec<AnyElement> = Vec::new();
        for group in &groups {
            if let [only] = group.candidates[..] {
                rows.push(self.candidate_row(only, Some(group.label), picked, now, theme, cx));
                continue;
            }
            let open = !projects.closed.contains(&group.key);
            let key = group.key.clone();
            let used = SOURCES.map(|(driver, _)| {
                let mut all = group.candidates.iter();
                all.any(|one| one.sources.iter().any(|source| source == driver))
            });
            let threads = group.candidates.iter().map(|one| one.thread_count).sum();
            let meta = meta(used, threads, group.last_active(), now, theme);
            let name = div()
                .min_w_0()
                .truncate()
                .text_sm()
                .line_height(dp(20.))
                .font_weight(FontWeight::MEDIUM)
                .child(group.label.to_owned());
            let fold = move |this: &mut Self| {
                if !this.projects.closed.remove(&key) {
                    this.projects.closed.insert(key.clone());
                }
            };
            let id = format!("welcome-group-{}", group.key);
            let paths = &group.candidates;
            let head = self.group_row(id, open, paths, picked, name, meta, fold, theme, cx);
            let nested = group.candidates.iter().filter(|_| open);
            let nested: Vec<_> = nested
                .map(|one| self.candidate_row(one, None, picked, now, theme, cx))
                .collect();
            rows.push(div().child(head).children(nested).into_any_element());
        }
        if !other.is_empty() {
            let name = div()
                .min_w_0()
                .truncate()
                .text_sm()
                .line_height(dp(20.))
                .text_color(theme.muted_foreground)
                .child(t("Other folders"));
            let count = crate::prefs::tabular(div())
                .ml_auto()
                .flex_none()
                .text_xs()
                .line_height(dp(16.))
                .text_color(theme.muted_foreground)
                .child(tr!("{count} folders", count = other.len()));
            let open = projects.other_open;
            let fold = |this: &mut Self| this.projects.other_open = !this.projects.other_open;
            let id = "welcome-group-other".to_owned();
            let head = self.group_row(id, open, &other, picked, name, count, fold, theme, cx);
            let nested = other.iter().filter(|_| open);
            let nested: Vec<_> = nested
                .map(|one| self.candidate_row(one, None, picked, now, theme, cx))
                .collect();
            rows.push(div().child(head).children(nested).into_any_element());
        }
        let list = div()
            .id("welcome-projects")
            .max_h(dp(320.))
            .pr_3()
            .flex()
            .flex_col()
            .gap(dp(2.))
            .children(rows);
        div()
            .mx(dp(-6.))
            .mt_1()
            .min_w_0()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .px_2()
                    .text_xs()
                    .line_height(dp(16.))
                    .text_color(theme.muted_foreground)
                    .child(says)
                    .child(buttons),
            )
            .child(
                div()
                    .relative()
                    .mt_1()
                    .child(widgets::nested_scroll(list, &self.list_scroll))
                    .child(crate::ui::scroll_fades(
                        &self.list_scroll,
                        24.,
                        theme.background,
                    ))
                    .child(crate::ui::scrollbar(
                        &self.list_scroll,
                        "welcome-projects",
                        theme,
                    )),
            )
    }

    /// The head of a repository with several checkouts, or of the folders without one.
    #[allow(clippy::too_many_arguments)]
    fn group_row(
        &self,
        id: String,
        open: bool,
        members: &[&Candidate],
        picked: &BTreeSet<String>,
        name: Div,
        end: Div,
        fold: impl Fn(&mut Self) + 'static,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let busy = self.projects.importing;
        let paths: Vec<String> = members.iter().map(|one| one.path.clone()).collect();
        let on = paths.iter().filter(|path| picked.contains(*path)).count();
        let whole = on == paths.len();
        let mark = if on > 0 && !whole {
            mixed_checkbox(busy, theme)
        } else {
            checkbox(whole, busy, theme)
        };
        let arrow = if open {
            "chevron-down"
        } else {
            "chevron-right"
        };
        let over = fade(theme.muted, 0.4);
        div()
            .flex()
            .items_center()
            .gap(dp(10.))
            .rounded(dp(6.))
            .px_2()
            .py(dp(6.))
            .hover(move |row| row.bg(over))
            .child(
                div()
                    .id(SharedString::from(format!("{id}-pick")))
                    .when(!busy, |pick| {
                        pick.cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle(&paths, !whole, cx);
                            }))
                    })
                    .child(mark),
            )
            .child(
                div()
                    .id(SharedString::from(id))
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap(dp(6.))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        fold(this);
                        cx.notify();
                    }))
                    .child(icon(arrow, dp(14.), theme.muted_foreground).flex_none())
                    .child(name)
                    .child(end),
            )
            .into_any_element()
    }

    /// `ImportCandidateRow`; without a label it stands under the head of its group.
    fn candidate_row(
        &self,
        candidate: &Candidate,
        label: Option<&str>,
        picked: &BTreeSet<String>,
        now: i64,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let on = picked.contains(&candidate.path);
        let busy = self.projects.importing;
        let used = SOURCES.map(|(driver, _)| {
            label.is_some() && candidate.sources.iter().any(|source| source == driver)
        });
        let active = candidate.last_active_at.as_deref();
        let meta = meta(used, candidate.thread_count, active, now, theme);
        let (parent, name) = split_path(&candidate.path);
        let path = div()
            .flex()
            .min_w_0()
            .font_family(crate::prefs::mono_font())
            .map(|path| match label {
                None => path.text_xs().line_height(dp(16.)),
                Some(_) => path
                    .text_size(dp(11.))
                    .line_height(dp(16.))
                    .text_color(theme.muted_foreground),
            })
            .when(!parent.is_empty(), |path| {
                path.child(div().min_w_0().truncate().child(parent.to_owned()))
            })
            .child(
                div()
                    .flex_none()
                    .max_w_full()
                    .truncate()
                    .child(name.to_owned()),
            );
        let over = fade(theme.muted, 0.4);
        let paths = [candidate.path.clone()];
        div()
            .id(SharedString::from(format!(
                "welcome-path-{}",
                candidate.path
            )))
            .flex()
            .items_center()
            .gap(dp(10.))
            .rounded(dp(6.))
            .px_2()
            .py(dp(6.))
            .when(label.is_none(), Styled::pl_8)
            .hover(move |row| row.bg(over))
            .when(!busy, |row| {
                row.cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle(&paths, !on, cx)))
            })
            .child(checkbox(on, busy, theme))
            .child(
                div()
                    .id(SharedString::from(format!(
                        "welcome-tip-{}",
                        candidate.path
                    )))
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_baseline()
                    .gap_2()
                    .overflow_hidden()
                    .children(label.map(|label| {
                        div()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .line_height(dp(20.))
                            .font_weight(FontWeight::MEDIUM)
                            .child(label.to_owned())
                    }))
                    .child(path)
                    .tip_code(candidate.path.clone()),
            )
            .child(meta)
            .into_any_element()
    }
}

/// `ImportRowMeta`: the agents, the number of threads and the age, in columns.
fn meta(used: [bool; 3], threads: u64, active: Option<&str>, now: i64, theme: &Theme) -> Div {
    let marks = SOURCES.iter().zip(used).map(|((driver, _), used)| {
        div()
            .flex()
            .items_center()
            .justify_center()
            .size(dp(16.))
            .children(used.then(|| driver_icon(driver, dp(12.), theme)))
    });
    let age = active.map(|at| crate::time::relative(at, now));
    let column = |width: f32, text: String| {
        let text = div().whitespace_nowrap().child(text);
        div().flex().justify_end().w(dp(width)).child(text)
    };
    crate::prefs::tabular(div())
        .ml_auto()
        .flex()
        .flex_none()
        .items_center()
        .gap_1()
        .text_xs()
        .line_height(dp(16.))
        .text_color(theme.muted_foreground)
        .children(marks)
        .child(column(40., threads.to_string()))
        .child(column(36., age.unwrap_or_default()))
}

/// A row's 14px title over its muted line.
fn titled(title: String, about: String, theme: &Theme) -> Div {
    div()
        .flex_1()
        .min_w_0()
        .child(
            div()
                .text_sm()
                .line_height(dp(20.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child(title),
        )
        .child(
            div()
                .text_xs()
                .line_height(dp(16.))
                .text_color(theme.muted_foreground)
                .child(about),
        )
}

/// What the toast says when not everything came over.
fn shortfall(imported: u64, skipped: u64) -> String {
    let missed = || tr!("{count} threads could not be imported.", count = skipped);
    match (imported, skipped) {
        (0, 0) => t("Could not import thread history.").to_owned(),
        (0, _) => missed(),
        (_, 0) => tr!(
            "Imported {count} threads. Some thread history could not be imported.",
            count = imported
        ),
        _ => format!(
            "{} {}",
            tr!("Imported {count} threads.", count = imported),
            missed()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(path: &str, git: &str, threads: u64, active: &str) -> Candidate {
        let git: serde_json::Value = serde_json::from_str(git).expect("git");
        serde_json::from_value(json!({
            "path": path, "title": "title", "sources": ["codex"], "threadCount": threads,
            "lastActiveAt": active, "alreadyImported": false, "git": git,
        }))
        .expect("candidate")
    }

    #[test]
    fn repositories_come_together_and_recent_new_ones_are_picked() {
        let app = r#"{"remoteKey":"github.com/acme/app","repository":"acme/app"}"#;
        let candidates = vec![
            candidate("/w/one", app, 4, "2026-12-01T00:00:00Z"),
            candidate("/w/notes", "null", 9, "2026-12-20T00:00:00Z"),
            candidate("/w/two/", app, 5, "2026-12-20T00:00:00Z"),
            candidate(
                "/w/old",
                r#"{"remoteKey":null,"repository":null}"#,
                9,
                "2025-01-01T00:00:00Z",
            ),
        ];
        let (groups, other) = grouped(&candidates);
        let labels: Vec<_> = groups
            .iter()
            .map(|one| (one.label, one.candidates.len()))
            .collect();
        assert_eq!(labels, [("acme/app", 2), ("title", 1)]);
        assert_eq!(other.len(), 1);

        let now = crate::time::parse_iso("2026-12-26T00:00:00Z").expect("now");
        let mut projects = Projects::new(1, false, None);
        projects.scan = Some(Scan {
            candidates,
            truncated: false,
        });
        let picked = |projects: &Projects| -> Vec<String> {
            // One of the two is a project already.
            let roots = Roots(HashMap::from([(comparable("/w/two"), "p".to_owned())]));
            let picked = projects.selected(&roots, now);
            picked.iter().map(|one| one.path.clone()).collect()
        };
        assert_eq!(picked(&projects), ["/w/one"]);
        // A choice made by hand holds; what is found later follows the defaults.
        projects.selection = Some(Selection {
            known_keys: BTreeSet::from(["/w/two/".to_owned(), "/w/old".to_owned()]),
            keys: BTreeSet::from(["/w/old".to_owned()]),
            opted_out: false,
        });
        assert_eq!(picked(&projects), ["/w/one", "/w/old"]);
        projects.selection.as_mut().expect("selection").opted_out = true;
        assert!(picked(&projects).is_empty());
    }
}
