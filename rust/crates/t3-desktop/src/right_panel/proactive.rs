//! `useProactivePanels`: the panel opens on its own for new subagents, a newly linked pull request
//! or a finished turn with many changes. A panel the user opened or closed since then wins.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use gpui_kit::{App, Context, Pixels, Window, px};
use serde_json::Value;
use t3_client::store::ThreadDetail;
use t3_client::t3_protocol::common::RunStatus;
use t3_client::t3_protocol::shell::ThreadShell;

use super::{PanelState, RightPanel, Surface, background_subagents, server_thread};
use crate::pr_detail::{PrRef, links};
use crate::subagents::logic;

/// `RIGHT_PANEL_INLINE_LAYOUT_MEDIA_QUERY`.
const SHEET_MAX_WIDTH: Pixels = px(980.);

/// What the open thread has to offer.
#[derive(Clone, Debug, Default, PartialEq)]
struct Offers {
    thread: String,
    enabled: bool,
    loading: bool,
    running: Option<String>,
    /// The latest turn, once it completed.
    completed: Option<String>,
    /// Its changes; `None` while they or the repository are still unknown.
    changes: Option<Changes>,
    linked: Option<PrRef>,
    /// A key for the linked pull requests, and how many there are.
    pull_requests: Option<String>,
    pull_request_count: usize,
    /// The machine answered with its configuration.
    connected: bool,
    /// Each child's records, joined by `|`, and those at work.
    subagents: BTreeSet<String>,
    active_subagents: BTreeSet<String>,
    subagents_active: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Changes {
    files: u64,
    lines: u64,
}

impl Changes {
    fn worth_a_look(self) -> bool {
        self.files >= 3 || self.lines >= 50
    }
}

/// `ProactivePanelObservation`: what was offered last in the open thread. `None` in a field that
/// has not been looked at yet.
#[derive(Clone, Debug, Default)]
struct Observation {
    thread: String,
    running: Option<Option<String>>,
    pull_requests: Option<Option<String>>,
    subagents: Option<BTreeSet<String>>,
    user_turn: Option<String>,
    revision: u64,
}

#[derive(Default)]
pub(super) struct Proactive {
    seen: Option<Offers>,
    observation: Option<Observation>,
    /// Per thread, the pull request it was linked to when last looked at.
    linked: HashMap<String, Option<PrRef>>,
}

/// What a thread's panel already offered, kept with its tabs.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Offered {
    diff: Option<String>,
    subagents: BTreeSet<String>,
    pull_requests: Option<String>,
}

impl Offered {
    pub(super) fn load(value: &Value) -> Self {
        let text = |name: &str| value[name].as_str().map(str::to_owned);
        Self {
            diff: text("proactiveDiffTurnId"),
            subagents: ids(value["proactiveSubagentsKey"].as_str().unwrap_or_default()),
            pull_requests: text("proactivePullRequestsKey"),
        }
    }

    pub(super) fn save(&self, value: &mut Value) {
        if let Some(turn) = &self.diff {
            value["proactiveDiffTurnId"] = turn.as_str().into();
        }
        if !self.subagents.is_empty() {
            let ids: Vec<&str> = self.subagents.iter().map(String::as_str).collect();
            value["proactiveSubagentsKey"] = ids.join(",").into();
        }
        if let Some(key) = &self.pull_requests {
            value["proactivePullRequestsKey"] = key.as_str().into();
        }
    }
}

fn ids(key: &str) -> BTreeSet<String> {
    let ids = key.split(',').filter(|id| !id.is_empty());
    ids.map(str::to_owned).collect()
}

impl PanelState {
    /// `openProactive` for a finished turn's diff.
    fn offer_diff(&mut self, turn: &str, revision: u64) -> bool {
        if self.offered.diff.as_deref() == Some(turn) {
            return false;
        }
        self.offered.diff = Some(turn.to_owned());
        let showing = self.active.as_ref().filter(|_| self.open);
        let opens = self.revision == revision
            && !matches!(
                showing,
                Some(Surface::Diff | Surface::PullRequest(_) | Surface::LinkedItems)
            );
        if opens {
            self.show(Surface::Diff);
        }
        opens
    }

    /// `openProactive` for subagents. A child counts as offered when any of its records was.
    fn offer_subagents(&mut self, entries: &BTreeSet<String>, revision: u64) -> bool {
        let known = |entry: &String| {
            let mut records = entry.split('|');
            records.any(|id| self.offered.subagents.contains(id))
        };
        let news = !entries.iter().all(known);
        let records = entries.iter().flat_map(|entry| entry.split('|'));
        self.offered.subagents.extend(records.map(str::to_owned));
        let beside = self.open && self.surfaces.contains(&Surface::Subagents);
        let opens = news && self.revision == revision && !beside;
        if opens {
            self.show(Surface::Subagents);
        }
        opens
    }

    /// `openProactive` for a pull request; `follow` moves the tab that is already showing one.
    fn offer_link(&mut self, surface: Surface, key: &str, revision: u64, follow: bool) -> bool {
        if !follow && self.offered.pull_requests.as_deref() == Some(key) {
            return false;
        }
        self.offered.pull_requests = Some(key.to_owned());
        let opens = self.revision == revision && (follow || !self.surfaces.contains(&surface));
        if opens {
            self.show(surface);
        }
        opens
    }
}

/// `observeProactivePanelUserChoice`: a new thread or turn forgets what the user chose before it.
fn observe(previous: Option<Observation>, offers: &Offers, revision: u64) -> Observation {
    let Some(previous) = previous.filter(|previous| previous.thread == offers.thread) else {
        return Observation {
            thread: offers.thread.clone(),
            user_turn: offers.running.clone(),
            revision,
            ..Observation::default()
        };
    };
    let new_turn = offers.running.is_some() && offers.running != previous.user_turn;
    Observation {
        user_turn: offers.running.clone().or(previous.user_turn),
        revision: if new_turn {
            revision
        } else {
            previous.revision
        },
        ..previous
    }
}

/// Offers what is new to the thread's panel. True when the diff opened.
fn offer(
    offers: &Offers,
    state: &mut PanelState,
    observation: &mut Observation,
    previous_link: Option<PrRef>,
) -> bool {
    let revision = observation.revision;
    let showing = state.active.clone().filter(|_| state.open);
    // Following the pull request the user looks at opens nothing unrelated, so it does not depend
    // on the setting.
    let follow = offers.linked.as_ref().filter(|linked| {
        let shown = showing.as_ref().and_then(Surface::pull_request_ref);
        previous_link.is_some_and(|previous| {
            !same(&previous, linked) && shown.is_some_and(|shown| same(&shown, &previous))
        })
    });
    if let Some(surface) = follow.map(Surface::pull_request) {
        let key = surface.id().to_owned();
        state.offer_link(surface, &key, revision, true);
    }
    let has_link = offers.pull_requests.is_some();
    let new_link = offers.enabled
        && has_link
        && observation.pull_requests.as_ref() != Some(&offers.pull_requests);
    let defer_link = new_link && (!offers.connected || offers.subagents_active);
    let previous_subagents = observation.subagents.clone();
    let new_subagents = offers.enabled
        && !offers.subagents.is_empty()
        && previous_subagents.as_ref() != Some(&offers.subagents);
    let defer_subagents = offers.enabled
        && (offers.loading
            || (new_subagents && !offers.subagents_active && has_link && !offers.connected));
    if !defer_link {
        observation
            .pull_requests
            .clone_from(&Some(offers.pull_requests.clone()));
    }
    if !defer_subagents {
        observation.subagents = Some(offers.subagents.clone());
    }
    let mut opened = false;
    if new_subagents && !defer_subagents && (offers.subagents_active || !has_link) {
        // A subagent that has just started brings back a panel the user closed during the turn.
        let started = previous_subagents
            .filter(|previous| !previous.is_empty() && showing.is_none())
            .is_some_and(|previous| {
                let mut active = offers.active_subagents.iter();
                active.any(|entry| !previous.contains(entry))
            });
        let revision = if started { state.revision } else { revision };
        opened = state.offer_subagents(&offers.subagents, revision);
    }
    if !opened
        && new_link
        && !defer_link
        && follow.is_none()
        && let Some(key) = &offers.pull_requests
    {
        if offers.pull_request_count > 1 || offers.linked.is_none() {
            state.offer_link(Surface::LinkedItems, key, revision, false);
        } else if let Some(surface) = offers.linked.as_ref().map(Surface::pull_request) {
            let key = surface.id().to_owned();
            state.offer_link(surface, &key, revision, false);
        }
    }
    if offers.loading {
        return false;
    }
    let first_look = observation.running.is_none();
    let finished = offers.completed.as_ref().filter(|turn| {
        offers.running.is_none()
            && (first_look || observation.running.as_ref() == Some(&Some((*turn).clone())))
    });
    let eligible = finished.filter(|_| offers.enabled && !has_link);
    let waits = eligible.is_some() && (offers.subagents_active || offers.changes.is_none());
    if !waits && !defer_link {
        observation.running = Some(offers.running.clone());
    }
    let Some(turn) = eligible.filter(|_| !waits) else {
        return false;
    };
    offers.changes.is_some_and(Changes::worth_a_look) && state.offer_diff(turn, revision)
}

fn same(left: &PrRef, right: &PrRef) -> bool {
    left.project_id == right.project_id
        && left.repository.eq_ignore_ascii_case(&right.repository)
        && left.number == right.number
}

/// `turnChanges` of the thread folder's checkpoint and those of the repositories in it. `None`
/// while the turn has none, or it is not known whether the folder is a repository.
fn changes(detail: &ThreadDetail, turn: &str, is_repo: Option<bool>) -> Option<Changes> {
    let repositories: Vec<&Value> = (detail.checkpoint_scopes.iter())
        .filter(|scope| scope["repositoryPath"].is_string())
        .map(|scope| &scope["id"])
        .collect();
    let mut total = Changes::default();
    let mut root = None;
    let mut in_repositories = false;
    let captured = detail
        .checkpoints
        .iter()
        .filter(|checkpoint| checkpoint["runId"] == turn && checkpoint["status"] != "stale");
    for checkpoint in captured {
        let files = checkpoint["files"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        let inside = repositories.contains(&&checkpoint["scopeId"]);
        let ready = checkpoint["status"] == "ready";
        if inside && (!ready || files.is_empty()) {
            continue;
        }
        if inside {
            in_repositories = true;
        } else {
            root = Some((checkpoint["status"].as_str(), files.is_empty()));
        }
        let count = |value: &Value| value.as_u64().unwrap_or_default();
        let all = &checkpoint["filesTotal"];
        if all.is_object() {
            total.files += count(&all["count"]);
            total.lines += count(&all["additions"]) + count(&all["deletions"]);
        } else {
            total.files += files.len() as u64;
            let lines = |file: &Value| count(&file["additions"]) + count(&file["deletions"]);
            total.lines += files.iter().map(lines).sum::<u64>();
        }
    }
    if in_repositories {
        return Some(total);
    }
    let (status, empty) = root.filter(|(status, _)| *status != Some("missing"))?;
    let shows = is_repo? && status == Some("ready") && !empty;
    Some(if shows { total } else { Changes::default() })
}

/// `deriveProactiveSubagentsKey`: every child's records as one entry, and the entries at work.
fn subagents(agents: &[&Value], shells: &[&ThreadShell]) -> (BTreeSet<String>, BTreeSet<String>) {
    let is = |thread: &Value, shell: &ThreadShell| {
        let id: &str = shell.id.as_ref();
        thread.as_str() == Some(id)
    };
    let working = |thread: &Value| {
        let mut shells = shells.iter();
        shells.any(|shell| is(thread, shell) && logic::shell_active(shell))
    };
    let mut children: BTreeMap<String, (BTreeSet<String>, bool)> = BTreeMap::new();
    let mut projected: Vec<&Value> = Vec::new();
    for agent in agents {
        let members = agent["workflow"]["agents"].as_array();
        let threads = || {
            let members = members.into_iter().flatten();
            std::iter::once(*agent)
                .chain(members)
                .map(|agent| &agent["childThreadId"])
                .filter(|thread| thread.is_string())
        };
        projected.extend(threads());
        let id = logic::text(agent, "id");
        let remote = &agent["remoteChild"];
        let child = if let Some(thread) = agent["childThreadId"].as_str() {
            Some(format!("thread:{thread}"))
        } else {
            remote.is_object().then(|| {
                let [machine, thread] =
                    ["environmentId", "threadId"].map(|name| logic::text(remote, name));
                format!("remote:{machine}:{thread}")
            })
        };
        let active = logic::is_active(logic::text(agent, "status")) || threads().any(working);
        let (records, any) = children
            .entry(child.clone().unwrap_or_else(|| id.to_owned()))
            .or_default();
        records.extend(child);
        records.insert(id.to_owned());
        *any |= active;
    }
    let mut all = BTreeSet::new();
    let mut at_work = BTreeSet::new();
    for (records, active) in children.into_values() {
        let entry = records.into_iter().collect::<Vec<_>>().join("|");
        if active {
            at_work.insert(entry.clone());
        }
        all.insert(entry);
    }
    for shell in shells.iter().filter(|shell| logic::shell_active(shell)) {
        if !projected.iter().any(|thread| is(thread, shell)) {
            let entry = format!("thread:{}", shell.id);
            at_work.insert(entry.clone());
            all.insert(entry);
        }
    }
    (all, at_work)
}

impl RightPanel {
    /// Whether the panel covers the chat instead of sitting beside it (`useRightPanelSheetLayout`).
    pub fn is_sheet(window: &Window) -> bool {
        window.viewport_size().width <= SHEET_MAX_WIDTH
    }

    fn offers(&self, beside: bool, cx: &mut App) -> Option<Offers> {
        let setting = crate::settings::store::client_value("proactivePanelsEnabled", cx);
        let session = self.session.read(cx);
        let thread = server_thread(session)?;
        let detail = session.thread.read(cx).detail.as_ref();
        let detail = detail.filter(|detail| detail.thread.id == thread.id);
        let mut requests: Vec<String> = links(thread)
            .map(|link| format!("{}|{}|{}", link["host"], link["repository"], link["number"]))
            .collect();
        requests.sort();
        let linked = thread.extra.get("linkedPullRequest").and_then(|link| {
            let url = link["url"].as_str();
            url.and_then(|url| PrRef::from_url(&thread.project_id, url))
                .or_else(|| PrRef::of(link))
        });
        let count = requests.len();
        let key = if requests.is_empty() {
            linked.as_ref().map(PrRef::key)
        } else {
            Some(requests.join(","))
        };
        let completed = detail.and_then(|detail| {
            let latest = thread.latest_run_id.as_ref()?;
            let run = detail.runs.iter().find(|run| run.id == *latest)?;
            (run.status == RunStatus::Completed && thread.active_run_id.as_ref() != Some(latest))
                .then(|| latest.to_string())
        });
        let (kept, dropped) = detail.map_or_else(Default::default, |detail| {
            logic::standing(&detail.runs, &detail.subagents)
        });
        let mut shells = logic::descendants(&thread.id, session.shell.threads.values());
        shells.retain(|shell| !dropped.contains(&shell.id));
        let (subagents, active_subagents) = subagents(&kept, &shells);
        Some(Offers {
            thread: self.thread_key(cx)?,
            enabled: beside && setting != false,
            loading: detail.is_none(),
            running: thread.active_run_id.as_ref().map(ToString::to_string),
            changes: detail
                .zip(completed.as_ref())
                .and_then(|(detail, turn)| changes(detail, turn, self.is_repo)),
            completed,
            linked,
            pull_requests: key,
            pull_request_count: count,
            connected: session.client().is_some(),
            subagents_active: background_subagents(thread) || !active_subagents.is_empty(),
            subagents,
            active_subagents,
        })
    }

    /// Looks at the open thread again and offers what is new.
    pub(super) fn offer_news(&mut self, window: &Window, cx: &mut Context<Self>) {
        let maximized = self.is_maximized(cx);
        let Some(offers) = self.offers(maximized || !Self::is_sheet(window), cx) else {
            self.proactive.seen = None;
            self.proactive.observation = None;
            return;
        };
        if self.proactive.seen.as_ref() == Some(&offers) {
            return;
        }
        let state = self.threads.entry(offers.thread.clone()).or_default();
        let before = (state.open, state.active.clone(), state.offered.clone());
        let mut observation = observe(self.proactive.observation.take(), &offers, state.revision);
        let previous = self.proactive.linked.get(&offers.thread).cloned().flatten();
        let diff = offer(&offers, state, &mut observation, previous);
        let changed = before != (state.open, state.active.clone(), state.offered.clone());
        if offers.linked.is_some() || !offers.loading {
            self.proactive
                .linked
                .insert(offers.thread.clone(), offers.linked.clone());
        }
        self.proactive.observation = Some(observation);
        self.proactive.seen = Some(offers);
        if diff {
            self.diff
                .update(cx, crate::diff::DiffPanel::select_default_scope);
        }
        if changed {
            self.persist(cx);
            self.sync(cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Thread {
        offers: Offers,
        state: PanelState,
        observation: Option<Observation>,
    }

    impl Thread {
        fn new() -> Self {
            let offers = Offers {
                thread: "t".into(),
                enabled: true,
                connected: true,
                ..Offers::default()
            };
            Self {
                offers,
                state: PanelState::default(),
                observation: None,
            }
        }

        fn look(&mut self) {
            let mut observation =
                observe(self.observation.take(), &self.offers, self.state.revision);
            offer(&self.offers, &mut self.state, &mut observation, None);
            self.observation = Some(observation);
        }

        fn close(&mut self) {
            self.state.open = false;
            self.state.revision += 1;
        }
    }

    #[test]
    fn a_big_turn_opens_the_diff_unless_the_user_closed_the_panel() {
        let mut thread = Thread::new();
        for (turn, closes) in [("r1", false), ("r2", true), ("r3", false)] {
            thread.state.open = false;
            thread.offers.running = Some(turn.into());
            thread.offers.completed = None;
            thread.look();
            if closes {
                thread.close();
            }
            thread.offers.running = None;
            thread.offers.completed = Some(turn.into());
            thread.offers.changes = None;
            thread.look();
            assert!(!thread.state.open, "{turn}: the changes are not known yet");
            thread.offers.changes = Some(Changes {
                files: 1,
                lines: 50,
            });
            thread.look();
            assert_eq!(thread.state.open, !closes, "{turn}");
        }
        thread.close();
        thread.observation = None;
        thread.look();
        assert!(!thread.state.open, "a turn is offered once");
    }

    #[test]
    fn a_new_subagent_brings_a_closed_panel_back() {
        let mut thread = Thread::new();
        thread.offers.running = Some("r1".into());
        thread.look();
        let mut add = |thread: &mut Thread, id: &str| {
            thread.offers.subagents.insert(id.into());
            thread.offers.active_subagents.insert(id.into());
            thread.offers.subagents_active = true;
            thread.look();
        };
        add(&mut thread, "a|thread:a");
        assert_eq!(thread.state.active, Some(Surface::Subagents));
        thread.close();
        thread.look();
        assert!(!thread.state.open);
        add(&mut thread, "b|thread:b");
        assert!(thread.state.open);
    }
}
