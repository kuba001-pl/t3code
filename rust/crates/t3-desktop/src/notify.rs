//! Tells the user about threads that need them or are done while they look elsewhere
//! (`ThreadNotificationCoordinator.tsx`): a sound, a toast in the app, or a notification of the
//! system when the app is not in front.
//!
//! `T3_NOTIFICATION_LOG=<file>` writes the system's notifications to a file instead of posting
//! them; test runs always set it.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use gpui_kit::{
    AnyWindowHandle, App, Context, Entity, Subscription, SystemNotification,
    SystemNotificationResponse, Task, Window,
};
use serde_json::Value;
use t3_client::status::{Moment, ThreadIndicator};
use t3_client::t3_protocol::common::ThreadId;
use t3_client::t3_protocol::shell::{ServerKey, ThreadShell};

use crate::i18n::t;
use crate::session::{Selection, Session};
use crate::settings::store::client_value;
use crate::sound::Alert;
use crate::toast::{self, Kind, Toast};
use crate::{snooze, time};

/// `RELEASED_COMPLETION_GRACE_MS`: a final wake can start right after a progress wake.
const GRACE: Duration = Duration::from_secs(5);

type Looked = (u64, Vec<(ServerKey, bool)>, bool);

/// A thread as it was last seen.
struct Seen {
    attention: Option<String>,
}

/// What one machine's threads were last told apart by (`createThreadNotificationGate`).
#[derive(Default)]
struct Gate {
    seen: HashMap<ThreadId, Seen>,
    /// The newest completion already told, or left out on purpose.
    handled: HashMap<ThreadId, i64>,
    /// Completions of progress wakes waiting out the grace; without a timer while the machine
    /// is away.
    releases: HashMap<ThreadId, (i64, Option<Task<()>>)>,
    /// The requests seen since a thread last stopped needing attention.
    attended: HashMap<ThreadId, HashSet<String>>,
}

/// What the gate goes by besides the thread's own moment.
struct Observed {
    completed_at: Option<i64>,
    archived: bool,
    /// Its run was stopped, or it is snoozed.
    quiet: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Nothing,
    Tell(Alert),
    /// Tell of this completion when nothing follows it.
    Wait(i64),
}

impl Gate {
    fn observe(&mut self, id: &ThreadId, moment: &Moment, observed: &Observed) -> Verdict {
        let attention = moment.attention.then(|| match &moment.request {
            Some(request) => format!("{:?}:{request}", moment.status),
            None => format!(
                "{}:{:?}",
                moment.run.as_deref().unwrap_or_default(),
                moment.status
            ),
        });
        let next = Seen {
            attention: attention.clone(),
        };
        let prior = self.seen.insert(id.clone(), next);
        let completed_at = observed.completed_at.filter(|_| moment.settled);
        let silenced = observed.archived || observed.quiet;
        if let Some((at, timer)) = self.releases.get(id)
            && Some(*at) == completed_at
            && !silenced
        {
            // The grace survives updates that keep the wake's completion.
            return if timer.is_some() {
                Verdict::Nothing
            } else {
                Verdict::Wait(*at)
            };
        }
        self.releases.remove(id);
        if prior.is_none() || silenced {
            self.skip(id, completed_at);
        }
        let fresh = match attention {
            None => {
                self.attended.remove(id);
                false
            }
            Some(attention) if moment.request.is_none() => {
                (prior.as_ref()).and_then(|prior| prior.attention.as_ref()) != Some(&attention)
            }
            Some(attention) => self
                .attended
                .entry(id.clone())
                .or_default()
                .insert(attention),
        };
        if prior.is_none() || observed.archived {
            return Verdict::Nothing;
        }
        if fresh {
            return Verdict::Tell(Alert::Input);
        }
        match completed_at {
            Some(at) if self.handled.get(id).is_none_or(|handled| at > *handled) => {
                if moment.background_wake {
                    Verdict::Wait(at)
                } else {
                    self.handled.insert(id.clone(), at);
                    Verdict::Tell(Alert::Completion)
                }
            }
            _ => Verdict::Nothing,
        }
    }

    fn skip(&mut self, id: &ThreadId, at: Option<i64>) {
        if let Some(at) = at {
            let handled = self.handled.entry(id.clone()).or_insert(at);
            *handled = at.max(*handled);
        }
    }

    /// Stops the grace while the rows are stale; the next observation starts or drops it.
    fn pause(&mut self) {
        for (_, timer) in self.releases.values_mut() {
            *timer = None;
        }
    }

    fn retain(&mut self, keeps: impl Fn(&ThreadId) -> bool) {
        self.seen.retain(|id, _| keeps(id));
        self.handled.retain(|id, _| keeps(id));
        self.releases.retain(|id, _| keeps(id));
        self.attended.retain(|id, _| keeps(id));
    }
}

/// A notification of the system's that is still up.
struct Posted {
    thread: ThreadId,
    visited: Option<i64>,
}

pub struct Notifier {
    session: Entity<Session>,
    window: AnyWindowHandle,
    focused: bool,
    gates: HashMap<ServerKey, Gate>,
    posted: HashMap<String, Posted>,
    toasts: Vec<(ThreadId, String)>,
    next_toast: u64,
    /// The rows and the settings last looked at.
    seen: Option<Looked>,
    _subscriptions: Vec<Subscription>,
}

fn field<'a>(thread: &'a ThreadShell, name: &str) -> Option<&'a str> {
    thread.extra.get(name).and_then(Value::as_str)
}

fn visited(thread: &ThreadShell) -> Option<i64> {
    field(thread, "lastVisitedAt").and_then(time::parse_iso_ms)
}

/// `isSnoozedForNotification`: a completion that landed during the snooze stays quiet even when
/// its update is handled after the wake.
fn snoozed(thread: &ThreadShell, completed_at: Option<i64>, now: i64) -> bool {
    if snooze::effective(thread, now) {
        return true;
    }
    let Some(completed) = completed_at else {
        return false;
    };
    let since = field(thread, "snoozedAt").and_then(time::parse_iso_ms);
    since.is_none_or(|since| completed >= since) && snooze::effective(thread, completed)
}

/// `threadNotificationTag`: Windows drops notifications whose tag is as long as the two ids.
fn tag(environment: &str, thread: &str) -> String {
    let hash = format!("{environment}:{thread}")
        .encode_utf16()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, unit| {
            (hash ^ u64::from(unit)).wrapping_mul(0x100_0000_01b3)
        });
    format!("{hash:016x}")
}

fn modes(cx: &mut App) -> (bool, bool, bool) {
    let mode = client_value("notificationMode", cx);
    let mode = mode.as_str().unwrap_or("off");
    let sound = matches!(mode, "sound" | "notifications-and-sound");
    let system = matches!(mode, "notifications" | "notifications-and-sound");
    let in_app = client_value("inAppNotificationsEnabled", cx) != Value::Bool(false);
    (sound, system, in_app)
}

fn title(alert: Alert, status: ThreadIndicator) -> &'static str {
    match (alert, status) {
        (Alert::Completion, _) => t("Thread completed"),
        (_, ThreadIndicator::Approval) => t("Approval needed"),
        (_, ThreadIndicator::Limited) => t("Usage limit reached"),
        (_, ThreadIndicator::Failed) => t("Thread failed"),
        (_, ThreadIndicator::Request) => t("Guest request"),
        _ => t("Input needed"),
    }
}

fn log() -> Option<std::ffi::OsString> {
    std::env::var_os("T3_NOTIFICATION_LOG")
}

impl Notifier {
    pub fn new(session: Entity<Session>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let this = cx.entity().downgrade();
        cx.on_system_notification_response(move |response, cx| {
            let _ = this.update(cx, |this, cx| this.answered(&response, cx));
        });
        let subscriptions = vec![
            cx.observe(&session, |this, _, cx| this.look(cx)),
            cx.observe_global::<crate::settings::store::ClientSettings>(Self::look),
            cx.observe_window_activation(window, |this, window, cx| {
                this.focused = window.is_window_active();
                if this.focused {
                    this.clear_posted(cx);
                }
            }),
        ];
        Self {
            session,
            window: window.window_handle(),
            focused: window.is_window_active(),
            gates: HashMap::new(),
            posted: HashMap::new(),
            toasts: Vec::new(),
            next_toast: 0,
            seen: None,
            _subscriptions: subscriptions,
        }
    }

    fn look(&mut self, cx: &mut Context<Self>) {
        let (sound, system, in_app) = modes(cx);
        let session = self.session.read(cx);
        if let Selection::Thread(open) = &session.selection
            && self.toasts.iter().any(|(id, _)| id == open)
        {
            let open = open.clone();
            self.close_toasts(|id| *id == open, cx);
        }
        let enabled = sound || system || in_app;
        let session = self.session.read(cx);
        let machines: Vec<_> = (session.machines.iter())
            .map(|machine| {
                let live = machine.is_connected() && session.shell.is_synchronized(machine.key);
                (machine.key, live)
            })
            .collect();
        let seen = Some((session.shell_version, machines.clone(), enabled));
        if self.seen == seen {
            return;
        }
        self.seen = seen;
        if !system && !self.posted.is_empty() {
            self.clear_posted(cx);
        }
        if !enabled {
            self.gates.clear();
            self.close_toasts(|_| true, cx);
            return;
        }
        self.gates
            .retain(|key, _| machines.iter().any(|(machine, _)| machine == key));
        let now = time::now_ms();
        let mut news = Vec::new();
        let session = self.session.read(cx);
        let family = &session.shell.family;
        for (key, live) in machines {
            let gate = self.gates.entry(key).or_default();
            if !live {
                gate.pause();
                continue;
            }
            let rows = &session.shell.threads;
            gate.retain(|id| rows.get(id).is_some_and(|thread| family.is_listed(thread)));
            for thread in rows.values() {
                if thread.server != key || !family.is_listed(thread) {
                    continue;
                }
                let moment = family.moment(thread);
                let completed_at = field(thread, "latestRunCompletedAt")
                    .and_then(time::parse_iso_ms)
                    .filter(|_| moment.settled);
                let stopped = thread.extra.get("latestRunStopRequested");
                let observed = Observed {
                    completed_at,
                    archived: thread.archived_at.is_some(),
                    quiet: stopped == Some(&Value::Bool(true))
                        || snoozed(thread, completed_at, now),
                };
                match gate.observe(&thread.id, &moment, &observed) {
                    Verdict::Nothing => {}
                    verdict => news.push((key, thread.id.clone(), moment.status, verdict)),
                }
            }
        }
        self.close_visited(cx);
        for (key, id, status, verdict) in news {
            match verdict {
                Verdict::Tell(alert) => self.present(&id, status, alert, cx),
                Verdict::Wait(at) => self.wait(key, id, at, cx),
                Verdict::Nothing => {}
            }
        }
    }

    fn wait(&mut self, key: ServerKey, id: ThreadId, at: i64, cx: &Context<Self>) {
        let waiting = id.clone();
        let timer = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(GRACE).await;
            let _ = this.update(cx, |this, cx| {
                if let Some(gate) = this.gates.get_mut(&key) {
                    gate.releases.remove(&waiting);
                    gate.handled.insert(waiting.clone(), at);
                    this.present(&waiting, ThreadIndicator::Idle, Alert::Completion, cx);
                }
            });
        });
        let gate = self.gates.entry(key).or_default();
        gate.releases.insert(id, (at, Some(timer)));
    }

    fn present(
        &mut self,
        id: &ThreadId,
        status: ThreadIndicator,
        alert: Alert,
        cx: &mut Context<Self>,
    ) {
        let (sound, system, in_app) = modes(cx);
        if sound {
            crate::sound::alert(alert);
        }
        let session = self.session.read(cx);
        let Some(thread) = session.shell.threads.get(id) else {
            return;
        };
        let open = matches!(&session.selection, Selection::Thread(open) if open == id)
            && session.page == crate::session::Page::Chat;
        let environment = session
            .machine(thread.server)
            .environment_id()
            .unwrap_or_default();
        let tag = tag(environment, id);
        let (name, visited) = (thread.title.clone(), visited(thread));
        let title = title(alert, status);
        if self.focused {
            if in_app && !open {
                self.show_toast(id, title, name, status, alert, cx);
            }
            return;
        }
        if !system {
            return;
        }
        if let Some(path) = log() {
            use std::io::Write as _;
            let mut file = std::fs::OpenOptions::new();
            if let Ok(mut file) = file.append(true).create(true).open(path) {
                let _ = writeln!(file, "{tag}\t{title}\t{name}");
            }
        } else if cfg!(not(test)) {
            cx.show_system_notification(SystemNotification {
                tag: tag.clone().into(),
                title: title.into(),
                body: name.into(),
                actions: Vec::new(),
            });
        }
        let thread = id.clone();
        self.posted.insert(tag, Posted { thread, visited });
    }

    fn show_toast(
        &mut self,
        id: &ThreadId,
        title: &'static str,
        name: String,
        status: ThreadIndicator,
        alert: Alert,
        cx: &mut Context<Self>,
    ) {
        self.next_toast += 1;
        let key = format!("thread-{}", self.next_toast);
        let kind = match (alert, status) {
            (Alert::Completion, _) => Kind::Success,
            (_, ThreadIndicator::Failed) => Kind::Error,
            _ => Kind::Warning,
        };
        let mut toast = Toast::new(kind, title).description(name).id(key.clone());
        toast = match (alert, status) {
            (Alert::Completion, _) => toast.icon("circle-check", |theme| theme.success_foreground),
            (_, ThreadIndicator::Approval) => {
                toast.icon("shield-question-mark", |theme| theme.warning_foreground)
            }
            (_, ThreadIndicator::Limited) => {
                toast.icon("circle-alert", |theme| theme.warning_foreground)
            }
            (_, ThreadIndicator::Failed) => {
                toast.icon("circle-alert", |theme| theme.error_foreground)
            }
            _ => toast.icon("message-circle-question", |theme| theme.info_foreground),
        };
        let (session, thread) = (self.session.downgrade(), id.clone());
        toast = toast.action(t("Open thread"), move |cx| {
            let thread = thread.clone();
            let _ = session.update(cx, |session, cx| session.select_thread(thread, cx));
        });
        toast::show(toast, cx);
        self.toasts.retain(|(_, key)| toast::is_up(key, cx));
        self.toasts.push((id.clone(), key));
    }

    fn close_toasts(&mut self, closes: impl Fn(&ThreadId) -> bool, cx: &mut App) {
        let (closed, kept) = std::mem::take(&mut self.toasts)
            .into_iter()
            .partition(|(id, _)| closes(id));
        self.toasts = kept;
        for (_, key) in closed {
            toast::dismiss(&key, cx);
        }
    }

    fn dismiss(tag: &str, cx: &App) {
        if log().is_none() && cfg!(not(test)) {
            cx.dismiss_system_notification(tag).detach();
        }
    }

    fn clear_posted(&mut self, cx: &App) {
        for tag in std::mem::take(&mut self.posted).into_keys() {
            Self::dismiss(&tag, cx);
        }
    }

    /// Visits are recorded only by a window in front, so a later one means another client read
    /// the thread. One whose thread is gone has nothing left to open.
    fn close_visited(&mut self, cx: &App) {
        let rows = &self.session.read(cx).shell.threads;
        self.posted.retain(|tag, posted| {
            let keeps = rows.get(&posted.thread).is_some_and(|thread| {
                thread.archived_at.is_none() && visited(thread) <= posted.visited
            });
            if !keeps {
                Self::dismiss(tag, cx);
            }
            keeps
        });
    }

    fn answered(&mut self, response: &SystemNotificationResponse, cx: &mut Context<Self>) {
        let Some(posted) = self.posted.remove(response.tag.as_ref()) else {
            return;
        };
        self.session.update(cx, |session, cx| {
            session.select_thread(posted.thread, cx);
        });
        cx.activate(true);
        let window = self.window;
        cx.defer(move |cx| {
            let _ = window.update(cx, |_, window, _| window.activate_window());
        });
    }

    /// What waits outside the app, for the automation driver.
    #[cfg(automation)]
    pub fn describe(&self) -> String {
        format!(
            "focused={} posted={} toasts={} waiting={}",
            self.focused,
            self.posted.len(),
            self.toasts.len(),
            (self.gates.values())
                .map(|gate| gate.releases.len())
                .sum::<usize>()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn moment(status: ThreadIndicator, request: Option<&str>) -> Moment {
        Moment {
            status,
            attention: status != ThreadIndicator::Idle && status != ThreadIndicator::Working,
            request: request.map(Into::into),
            run: Some("run".into()),
            settled: status == ThreadIndicator::Idle,
            background_wake: false,
        }
    }

    fn at(completed_at: Option<i64>) -> Observed {
        Observed {
            completed_at,
            archived: false,
            quiet: false,
        }
    }

    #[test]
    fn a_thread_is_told_of_once_and_never_on_sight() {
        let mut gate = Gate::default();
        let id: ThreadId = "a".into();
        let idle = moment(ThreadIndicator::Idle, None);
        let working = moment(ThreadIndicator::Working, None);
        assert_eq!(gate.observe(&id, &idle, &at(Some(1))), Verdict::Nothing);
        assert_eq!(gate.observe(&id, &working, &at(None)), Verdict::Nothing);
        let done = Verdict::Tell(Alert::Completion);
        assert_eq!(gate.observe(&id, &idle, &at(Some(2))), done);
        assert_eq!(gate.observe(&id, &idle, &at(Some(2))), Verdict::Nothing);

        // A request is told of once, also when a queued message changes the run meanwhile.
        let asks = moment(ThreadIndicator::Approval, Some("request"));
        assert_eq!(
            gate.observe(&id, &asks, &at(None)),
            Verdict::Tell(Alert::Input)
        );
        let queued = Moment {
            run: Some("next".into()),
            ..asks
        };
        assert_eq!(gate.observe(&id, &queued, &at(None)), Verdict::Nothing);

        // A progress wake waits, and a run that follows it takes the wait away.
        let wake = Moment {
            background_wake: true,
            ..idle
        };
        assert_eq!(gate.observe(&id, &wake, &at(Some(3))), Verdict::Wait(3));
        gate.releases.insert(id.clone(), (3, None));
        assert_eq!(gate.observe(&id, &working, &at(None)), Verdict::Nothing);
        assert!(gate.releases.is_empty());

        // A stopped run counts as told.
        let quiet = Observed {
            quiet: true,
            ..at(Some(4))
        };
        let idle = moment(ThreadIndicator::Idle, None);
        assert_eq!(gate.observe(&id, &idle, &quiet), Verdict::Nothing);
        assert_eq!(gate.observe(&id, &idle, &at(Some(4))), Verdict::Nothing);
    }

    #[test]
    fn tags_match_the_web_clients() {
        assert_eq!(tag("env", "thread"), "7dd2758dcc03860e");
    }
}
