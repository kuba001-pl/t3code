//! What a screen reader is told without the focus moving: what an action did (`lib/announce.ts`),
//! how the open thread's turn goes (`ThreadActivityAnnouncer.tsx`) and what happens in the other
//! threads (`BackgroundThreadAnnouncer.tsx`).
//!
//! Each kind has a region of its own that takes no room and is drawn again only when its words
//! change.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use gpui_kit::{
    App, AppContext as _, Bounds, Context, Element, ElementId, Entity, Global, GlobalElementId,
    InspectorElementId, IntoElement, LayoutId, ParentElement as _, Pixels, Render, Role,
    SharedString, Style, Styled as _, Subscription, Task, WeakEntity, Window, div,
};
use serde_json::Value;
use t3_client::status::ThreadIndicator;
use t3_client::store::ThreadDetail;
use t3_client::t3_protocol::common::{RunStatus, ThreadId};
use t3_client::t3_protocol::shell::{ThreadShell, ThreadStatus};
use t3_client::t3_protocol::thread::{ItemStatus, TurnItem, TurnItemBody};
use unicode_segmentation::UnicodeSegmentation as _;

use crate::i18n::t;
use crate::session::{Selection, Session};
use crate::settings::store::client_value;

/// `FOCUS_SETTLE_MS`: moving the focus cuts off what a screen reader says.
const SETTLE: Duration = Duration::from_millis(250);
/// `CLEAR_SPOKEN_AFTER_MS`.
const CLEAR: Duration = Duration::from_secs(7);
/// `ACTIVITY_GAP_MS`: long enough for a short label to be read.
const GAP: Duration = Duration::from_secs(2);
const HOLD_PER_CHARACTER: u64 = 50;
const HOLD_MOST: u64 = 15_000;
const STEP_LENGTH: usize = 120;
const MESSAGE_LENGTH: usize = 2_000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Region {
    Action,
    /// The open thread's messages and steps.
    Detail,
    Status,
    Others,
}

const REGIONS: usize = 4;

#[derive(Default)]
struct Words {
    text: SharedString,
    clear: Option<Task<()>>,
}

pub struct Announcer {
    session: Entity<Session>,
    regions: [Words; REGIONS],
    /// Messages of actions that wait for the focus to settle, with their sources.
    pending: Vec<(String, Option<&'static str>)>,
    flush: Option<Task<()>>,
    open: Option<Open>,
    others: HashMap<ThreadId, Other>,
    /// The shell the other threads were last read from.
    others_for: Option<u64>,
    /// A step's label that waits for what is being read.
    step: Option<(String, Task<()>)>,
    quiet_until: Instant,
    _subscriptions: Vec<Subscription>,
}

struct Handle(WeakEntity<Announcer>);
impl Global for Handle {}

/// Says what an action did. A message replaces one still waiting from the same source.
pub fn announce(message: String, source: Option<&'static str>, cx: &mut App) {
    let announcer = cx.try_global::<Handle>().and_then(|at| at.0.upgrade());
    if let Some(announcer) = announcer {
        announcer.update(cx, |announcer, cx| announcer.queue(message, source, cx));
    }
}

/// What the open thread is doing (`ThreadActivityStatus`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Activity {
    Working,
    Approval,
    Input,
    Idle,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Snapshot {
    activity: Activity,
    request: Option<String>,
    run: Option<String>,
    status: Option<RunStatus>,
}

/// The run a turn under way belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Turn {
    None,
    Unknown,
    Run(String),
}

/// `ThreadAnnouncementMemory`.
#[derive(Clone, Debug)]
struct Memory {
    snapshot: Snapshot,
    /// Its ending is told once.
    turn: Turn,
    /// The run whose ending is already known, so a stale one is never told as this turn's.
    settled: Option<String>,
    /// The run shown while idle belongs to the last turn, even if it is still settling.
    idle: Option<String>,
}

struct Open {
    thread: ThreadId,
    level: String,
    memory: Memory,
    /// Each message of the turn, and whether it was finished when it was last seen.
    messages: HashMap<String, bool>,
    activity: Option<String>,
    tail: Option<String>,
}

struct Other {
    request: Option<ThreadIndicator>,
    request_id: Option<String>,
    settled: Option<String>,
}

/// `runOutcomeText`.
fn outcome(status: Option<RunStatus>) -> Option<&'static str> {
    match status? {
        RunStatus::Completed => Some(t("Done")),
        RunStatus::Failed => Some(t("Failed")),
        RunStatus::Interrupted | RunStatus::Cancelled => Some(t("Stopped")),
        _ => None,
    }
}

/// `nextThreadAnnouncement`. The first snapshot of a thread is silent, so opening one never
/// replays what already happened.
fn next(previous: Option<&Memory>, next: Snapshot) -> (Memory, Option<&'static str>) {
    let idle = next.activity == Activity::Idle;
    let starting = matches!(
        next.status,
        Some(RunStatus::Queued | RunStatus::Preparing | RunStatus::Starting)
    );
    let active = matches!(
        next.status,
        Some(RunStatus::Preparing | RunStatus::Starting | RunStatus::Running | RunStatus::Waiting)
    );
    // A run still starting while the thread looks idle is the next turn's, not a leftover.
    let idle_run = if idle && !starting {
        next.run.clone()
    } else {
        previous.and_then(|previous| previous.idle.clone())
    };
    // A run doing new work; the run left over from the last turn doesn't count.
    let new_run = (!idle && active && next.run != idle_run)
        .then(|| next.run.clone())
        .flatten();
    let turn_of = |run: Option<String>| run.map_or(Turn::Unknown, Turn::Run);
    let ended = outcome(next.status);
    let Some(previous) = previous else {
        let memory = Memory {
            turn: if idle { Turn::None } else { turn_of(new_run) },
            settled: ended.and(next.run.clone()),
            idle: idle_run,
            snapshot: next,
        };
        return (memory, None);
    };
    let mut memory = Memory {
        snapshot: next.clone(),
        idle: idle_run,
        ..previous.clone()
    };
    if !idle {
        // Sending can look idle for a moment before the server reports the run, so a turn is
        // tied to its run as soon as one appears, and only another run is a new turn.
        let started = match &previous.turn {
            Turn::None => true,
            Turn::Unknown => false,
            Turn::Run(run) => new_run.as_ref().is_some_and(|new| new != run),
        };
        if started || previous.turn == Turn::Unknown {
            memory.turn = turn_of(new_run);
        }
        let same = previous.snapshot.activity == next.activity
            && previous.snapshot.request == next.request;
        let words = match next.activity {
            Activity::Approval => (!same).then(|| t("Needs approval")),
            Activity::Input => (!same).then(|| t("Needs your input")),
            _ => started.then(|| t("Working")),
        };
        return (memory, words);
    }
    if previous.turn == Turn::None {
        // A run that settled unseen is history too, or the next failed send would claim it.
        if ended.is_some() {
            memory.settled = next.run;
        }
        return (memory, None);
    }
    if next.status == Some(RunStatus::RolledBack) {
        memory.turn = Turn::None;
        memory.settled = next.run;
        return (memory, None);
    }
    if ended.is_none() {
        return (memory, None);
    }
    // Work stopped without a new run, like a send that failed; the retry is a new turn.
    if next.run == previous.settled {
        memory.turn = Turn::None;
        return (memory, None);
    }
    memory.settled = next.run.clone();
    // The last turn's run settling while this one waits for its own is not this one's ending.
    if previous.turn == Turn::Unknown && next.run == previous.idle {
        return (memory, None);
    }
    memory.turn = Turn::None;
    (memory, ended)
}

/// Up to this many characters without splitting one, or `None` when the text fits.
fn cut(text: &str, most: usize) -> Option<&str> {
    let mut length = 0;
    for (at, grapheme) in text.grapheme_indices(true) {
        length += grapheme.chars().count();
        if length > most {
            return Some(&text[..at]);
        }
    }
    None
}

/// The step the agent is on, in words that stand without its icon.
fn step(item: &TurnItem, root: &str) -> Option<String> {
    if matches!(item.body, TurnItemBody::Reasoning { .. }) {
        // Reasoning is never read out.
        return Some(t("Thinking").to_owned());
    }
    if matches!(
        item.base.status,
        ItemStatus::Failed | ItemStatus::Cancelled | ItemStatus::Interrupted
    ) {
        return None;
    }
    let label = crate::work_log::live_label(item, root, true);
    let label = label.split_whitespace().collect::<Vec<_>>().join(" ");
    if label.is_empty() {
        return None;
    }
    let spoken = match item.body.type_name() {
        "file_change" => tr!("Editing {label}", label),
        "web_search" | "file_search" if label.to_lowercase().starts_with("search") => label,
        "web_search" => tr!("Searching the web for {label}", label),
        "file_search" => tr!("Searching for {label}", label),
        _ => label,
    };
    Some(match cut(&spoken, STEP_LENGTH) {
        Some(start) => format!("{}…", start.trim_end()),
        None => spoken,
    })
}

struct Message {
    id: String,
    text: String,
    finished: bool,
}

/// `turnDetail`: the newest step and the agent's messages of the latest turn.
fn turn_detail(detail: &ThreadDetail, root: &str) -> (Option<String>, Vec<Message>) {
    let mut messages = Vec::new();
    let mut activity: Option<Option<String>> = None;
    let mut continued: HashSet<Option<&str>> = HashSet::new();
    for row in detail.rows.iter().rev() {
        let item = &row.item;
        let run = item.base.run_id.as_deref();
        match &item.body {
            TurnItemBody::UserMessage { .. } => break,
            TurnItemBody::AssistantMessage {
                message_id,
                text,
                streaming,
                ..
            } => {
                activity.get_or_insert(None);
                messages.push(Message {
                    id: message_id.clone(),
                    text: text.clone(),
                    finished: !streaming && continued.contains(&run),
                });
                continued.insert(run);
            }
            body => {
                let kind = body.type_name();
                // Notices, todo lists and checkpoints sit beside the turn's steps.
                if matches!(
                    kind,
                    "checkpoint" | "todo_list" | "notification" | "system_notice"
                ) {
                    continue;
                }
                continued.insert(run);
                if !matches!(kind, "approval_request" | "user_input_request") {
                    activity.get_or_insert_with(|| step(item, root));
                }
            }
        }
    }
    messages.reverse();
    (activity.flatten(), messages)
}

/// Markdown as it is heard.
fn plain(text: &str) -> String {
    let text = crate::reply::rendered_text(text);
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `asOneAnnouncement`: a second write to a region would replace the first before it is heard.
fn as_one(texts: &[String]) -> String {
    let last = texts.len().saturating_sub(1);
    let mut words = String::new();
    for (index, text) in texts.iter().enumerate() {
        words.push_str(text);
        if index < last {
            if !text.ends_with(['.', '!', '?', ':', '…']) {
                words.push('.');
            }
            words.push(' ');
        }
    }
    words
}

fn run_status(status: ThreadStatus) -> Option<RunStatus> {
    Some(match status {
        ThreadStatus::Idle | ThreadStatus::Completed => RunStatus::Completed,
        ThreadStatus::Preparing => RunStatus::Preparing,
        ThreadStatus::Queued => RunStatus::Queued,
        ThreadStatus::Starting => RunStatus::Starting,
        ThreadStatus::Running => RunStatus::Running,
        ThreadStatus::Waiting => RunStatus::Waiting,
        ThreadStatus::Interrupted => RunStatus::Interrupted,
        ThreadStatus::Failed => RunStatus::Failed,
        ThreadStatus::Cancelled => RunStatus::Cancelled,
        ThreadStatus::RolledBack => RunStatus::RolledBack,
    })
}

impl Announcer {
    pub fn new(session: Entity<Session>, cx: &mut App) -> Entity<Self> {
        let announcer = cx.new(|cx: &mut Context<Self>| {
            let thread = session.read(cx).thread.clone();
            let subscriptions = vec![
                cx.observe(&session, |this, _, cx| {
                    this.listen_to_others(cx);
                    this.listen_to_open(cx);
                }),
                cx.observe(&thread, |this, _, cx| this.listen_to_open(cx)),
            ];
            Self {
                session,
                regions: Default::default(),
                pending: Vec::new(),
                flush: None,
                open: None,
                others: HashMap::new(),
                others_for: None,
                step: None,
                quiet_until: Instant::now(),
                _subscriptions: subscriptions,
            }
        });
        cx.set_global(Handle(announcer.downgrade()));
        announcer
    }

    fn queue(&mut self, message: String, source: Option<&'static str>, cx: &Context<Self>) {
        if source.is_some() {
            self.pending.retain(|(_, from)| *from != source);
        }
        if self.pending.last().is_none_or(|(last, _)| *last != message) {
            self.pending.push((message, source));
        }
        self.flush = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SETTLE).await;
            let _ = this.update(cx, |this, cx| {
                let texts: Vec<_> = this.pending.drain(..).map(|(text, _)| text).collect();
                this.say(Region::Action, texts.join(". "), cx);
            });
        }));
    }

    fn say(&mut self, region: Region, text: String, cx: &mut Context<Self>) {
        let words = &mut self.regions[region as usize];
        // The same words again would not be heard; a space makes them count as new.
        words.text = if words.text.as_ref() == text {
            format!("{text}\u{a0}").into()
        } else {
            text.into()
        };
        words.clear = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(CLEAR).await;
            let _ = this.update(cx, |this, cx| this.hush(region, cx));
        }));
        cx.notify();
    }

    fn hush(&mut self, region: Region, cx: &mut Context<Self>) {
        let words = &mut self.regions[region as usize];
        words.clear = None;
        if !words.text.is_empty() {
            words.text = SharedString::default();
            cx.notify();
        }
    }

    fn listen_to_open(&mut self, cx: &mut Context<Self>) {
        let level = client_value("screenReaderAnnouncements", cx);
        let level = level.as_str().unwrap_or("status").to_owned();
        let session = self.session.read(cx);
        let open = match &session.selection {
            Selection::Thread(id) => session.shell.threads.get(id),
            _ => None,
        };
        let Some(thread) = open else {
            self.forget(cx);
            return;
        };
        let model = session.thread.read(cx);
        let detail = model
            .detail
            .as_ref()
            .filter(|_| model.thread_id.as_ref() == Some(&thread.id));
        // A subagent of the provider's own has no turns of its own to tell of.
        let own =
            thread.creation_source != t3_client::t3_protocol::common::CreationSource::Provider;
        let Some(detail) = detail.filter(|_| own) else {
            self.forget(cx);
            return;
        };
        let waiting = self.step.take().map(|(label, _)| label);
        let run = detail.activity_run().or_else(|| {
            // A queued message cancelled before it started never ran.
            (detail.runs.iter())
                .filter(|run| run.status != RunStatus::Cancelled || run.started_at.is_some())
                .max_by_key(|run| run.ordinal)
        });
        let caught_up = thread.latest_run_id.as_ref().is_none_or(|latest| {
            detail
                .runs
                .iter()
                .any(|run| run.id == *latest && Some(run.status) == run_status(thread.status))
        });
        if !caught_up {
            // The dropped step counts as unsaid.
            if waiting.is_some()
                && let Some(open) = &mut self.open
            {
                open.activity = None;
            }
            return;
        }
        let request = thread.pending_runtime_request.as_ref();
        let activity = match session.shell.family.status(thread) {
            ThreadIndicator::Approval => Activity::Approval,
            ThreadIndicator::Input => Activity::Input,
            _ => match session.shell.family.work(thread) {
                ThreadIndicator::Working | ThreadIndicator::Preparing => Activity::Working,
                _ => Activity::Idle,
            },
        };
        let snapshot = Snapshot {
            activity,
            request: request.map(|request| request.id.clone()),
            run: run.map(|run| run.id.clone()),
            status: run.map(|run| run.status),
        };
        let (step, messages) = if level == "status" {
            (None, Vec::new())
        } else {
            turn_detail(detail, &model.workspace_root)
        };
        let tail = detail.rows.last().map(|row| row.item.base.id.clone());
        let thread = thread.id.clone();
        let previous = self.open.take().filter(|open| open.thread == thread);
        let (memory, words) = next(previous.as_ref().map(|open| &open.memory), snapshot);
        let step = step.filter(|_| activity == Activity::Working);
        let held: HashMap<_, _> = (messages.iter())
            .map(|message| (message.id.clone(), message.finished))
            .collect();
        // A new level starts from what the turn already holds.
        let before = previous.as_ref().filter(|open| open.level == level);
        let mut spoken = Vec::new();
        let mut new_step = None;
        if let Some(before) = before
            && activity != Activity::Idle
        {
            let known = before.tail.is_some();
            for message in &messages {
                let was = before.messages.get(&message.id);
                if message.finished && was != Some(&true) && (was.is_some() || known) {
                    let text = match cut(&message.text, MESSAGE_LENGTH) {
                        Some(start) => {
                            tr!("{text} More in the thread.", text = plain(start))
                        }
                        None => plain(&message.text),
                    };
                    if !text.is_empty() {
                        spoken.push(format!("T3 Code: {text}"));
                    }
                }
            }
            if step != before.activity {
                new_step.clone_from(&step);
            }
        }
        let first = previous.is_none();
        self.open = Some(Open {
            thread,
            level: level.clone(),
            memory,
            messages: held,
            activity: step.clone(),
            tail,
        });
        if first {
            self.quiet_until = Instant::now();
            self.hush(Region::Status, cx);
            self.hush(Region::Detail, cx);
            return;
        }
        if !spoken.is_empty() {
            spoken.extend(words.map(ToOwned::to_owned));
            let text = as_one(&spoken);
            let hold = HOLD_PER_CHARACTER * text.chars().count() as u64;
            let hold = Duration::from_millis(hold.min(HOLD_MOST)).max(GAP);
            self.say(Region::Detail, text, cx);
            self.quiet_until = Instant::now() + hold;
        } else if let Some(words) = words {
            self.say(Region::Status, words.to_owned(), cx);
            self.quiet_until = self.quiet_until.max(Instant::now() + GAP);
        }
        if level == "everything"
            && step.is_some()
            && let Some(label) = new_step.or(waiting)
        {
            self.say_step(label, cx);
        }
    }

    /// A step waits until what is being read is through; a newer one takes its place.
    fn say_step(&mut self, label: String, cx: &mut Context<Self>) {
        let wait = self.quiet_until.saturating_duration_since(Instant::now());
        if wait.is_zero() {
            self.say(Region::Detail, label, cx);
            self.quiet_until = Instant::now() + GAP;
            return;
        }
        let later = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let _ = this.update(cx, |this, cx| {
                if let Some((label, _)) = this.step.take() {
                    this.say(Region::Detail, label, cx);
                    this.quiet_until = Instant::now() + GAP;
                }
            });
        });
        self.step = Some((label, later));
    }

    fn forget(&mut self, cx: &mut Context<Self>) {
        self.step = None;
        if self.open.take().is_some() {
            self.hush(Region::Status, cx);
            self.hush(Region::Detail, cx);
        }
    }

    /// `nextBackgroundThreadAnnouncement`. Only machines that are there tell of their threads,
    /// and a thread's first sight is silent.
    fn listen_to_others(&mut self, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        if self.others_for == Some(session.shell_version) {
            return;
        }
        self.others_for = Some(session.shell_version);
        let open = match &session.selection {
            Selection::Thread(id) => Some(id),
            _ => None,
        };
        let family = &session.shell.family;
        let now = crate::time::now_ms();
        let live: HashSet<_> = (session.machines.iter())
            .filter(|machine| machine.is_connected() && session.shell.is_synchronized(machine.key))
            .map(|machine| machine.key)
            .collect();
        let mut next = HashMap::new();
        let mut news = Vec::new();
        let listed = |thread: &&ThreadShell| {
            thread.archived_at.is_none() && thread.is_listed() && live.contains(&thread.server)
        };
        for thread in session.shell.threads.values().filter(listed) {
            let before = self.others.get(&thread.id);
            let moment = family.moment(thread);
            let request = Some(moment.status).filter(|status| {
                matches!(status, ThreadIndicator::Approval | ThreadIndicator::Input)
            });
            let status = thread.latest_run_id.as_ref();
            let status = status.and_then(|_| run_status(thread.status));
            let status = status
                .filter(|status| *status != RunStatus::Completed || family.done_is_news(thread));
            let ended = outcome(status);
            let settled = ended.is_some() || status == Some(RunStatus::RolledBack);
            let seen = Other {
                request,
                request_id: moment.request,
                settled: if settled {
                    moment.run.clone()
                } else {
                    before.and_then(|before| before.settled.clone())
                },
            };
            if let Some(before) = before
                && open != Some(&thread.id)
                && !crate::snooze::effective(thread, now)
            {
                let title = &thread.title;
                if let Some(request) = request
                    && (before.request != seen.request || before.request_id != seen.request_id)
                {
                    let status = if request == ThreadIndicator::Approval {
                        t("Needs approval")
                    } else {
                        t("Needs your input")
                    };
                    news.push(tr!("{status}: {title}", status, title));
                }
                // While another run still works, the latest one's ending isn't the thread's.
                let another = thread.active_run_id.is_some() && thread.active_run_id != moment.run;
                if let Some(status) = ended
                    && moment.run != before.settled
                    && !another
                {
                    news.push(tr!("{status}: {title}", status, title));
                }
            }
            next.insert(thread.id.clone(), seen);
        }
        self.others = next;
        if !news.is_empty() {
            self.say(Region::Others, news.join(". "), cx);
        }
    }

    /// The regions' words, for the automation driver.
    #[cfg(automation)]
    pub fn describe(&self) -> String {
        let names = ["action", "detail", "status", "others"];
        let lines = names.iter().zip(&self.regions);
        lines
            .map(|(name, words)| format!("{name}: {}", words.text))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl Render for Announcer {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let regions = self.regions.iter().enumerate();
        div()
            .absolute()
            .children(regions.map(|(index, words)| LiveRegion {
                index,
                text: words.text.clone(),
            }))
    }
}

/// An element nobody sees, whose words assistive technology reads when they change.
struct LiveRegion {
    index: usize,
    text: SharedString,
}

impl Element for LiveRegion {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        Some(("live-region", self.index).into())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn a11y_role(&self) -> Option<Role> {
        Some(Role::Label)
    }

    fn write_a11y_info(&self, node: &mut accesskit::Node) {
        node.set_live(accesskit::Live::Polite);
        node.set_live_atomic();
        node.set_value(self.text.to_string());
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        (window.request_layout(Style::default(), [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        (): &mut (),
        _: &mut Window,
        _: &mut App,
    ) {
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        (): &mut (),
        (): &mut (),
        _: &mut Window,
        _: &mut App,
    ) {
    }
}

/// `resolveWindowTitle`: the open thread and its project, or the app. A screen reader reads it
/// from the start, so for one the thread's status and title come first.
pub fn window_title(session: &Session, for_reader: bool) -> String {
    let thread = match &session.selection {
        Selection::Thread(id) => session.shell.threads.get(id),
        _ => None,
    };
    let Some(thread) = thread.filter(|thread| !thread.title.trim().is_empty()) else {
        return crate::stage::app_name(session);
    };
    let title = thread.title.trim();
    let project = session.shell.projects.iter();
    let project = project
        .filter(|project| project.id == thread.project_id && project.server == thread.server)
        .map(|project| {
            if session.machine(project.server).is_scratch_project(project) {
                t("No project")
            } else {
                project.title.trim()
            }
        })
        .next()
        .filter(|project| !project.is_empty());
    if !for_reader {
        return project.map_or_else(
            || title.to_owned(),
            |project| format!("{project} / {title}"),
        );
    }
    let context = project.map_or_else(
        || title.to_owned(),
        |project| format!("{title} - {project}"),
    );
    // A guest waiting doesn't hide that the agent is still working.
    let family = &session.shell.family;
    let status = match family.status(thread) {
        ThreadIndicator::Approval => Some(t("Needs approval")),
        ThreadIndicator::Input => Some(t("Needs your input")),
        _ => match family.work(thread) {
            ThreadIndicator::Working | ThreadIndicator::Preparing => Some(t("Working")),
            // Waiting on another thread is still this turn.
            ThreadIndicator::Waiting
                if thread.extra.get("blockedOnThreadWait") == Some(&Value::Bool(true)) =>
            {
                Some(t("Working"))
            }
            _ => None,
        },
    };
    status.map_or_else(|| context.clone(), |status| format!("{status}: {context}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(activity: Activity, run: &str, status: RunStatus) -> Snapshot {
        Snapshot {
            activity,
            request: None,
            run: Some(run.into()),
            status: Some(status),
        }
    }

    #[test]
    fn a_turn_is_told_from_start_to_end_once() {
        use Activity::{Approval, Idle, Working};
        let mut memory = None;
        let mut hear = |snapshot| {
            let (after, words) = next(memory.as_ref(), snapshot);
            memory = Some(after);
            words
        };
        assert_eq!(hear(snapshot(Idle, "1", RunStatus::Completed)), None);
        // Sent, but the run is not there yet: the old run is not this turn's.
        assert_eq!(
            hear(snapshot(Working, "1", RunStatus::Completed)),
            Some("Working")
        );
        assert_eq!(hear(snapshot(Working, "2", RunStatus::Running)), None);
        let asks = Snapshot {
            request: Some("r".into()),
            ..snapshot(Approval, "2", RunStatus::Waiting)
        };
        assert_eq!(hear(asks.clone()), Some("Needs approval"));
        assert_eq!(hear(asks), None);
        assert_eq!(hear(snapshot(Idle, "2", RunStatus::Running)), None);
        assert_eq!(hear(snapshot(Idle, "2", RunStatus::Failed)), Some("Failed"));
        assert_eq!(hear(snapshot(Idle, "2", RunStatus::Failed)), None);
    }

    #[test]
    fn long_words_are_cut_between_characters() {
        assert_eq!(cut("ab👩‍👩‍👧cd", 3), Some("ab"));
        assert_eq!(cut("abc", 3), None);
        assert_eq!(
            as_one(&["One".into(), "Two!".into(), "x".into()]),
            "One. Two! x"
        );
    }
}
