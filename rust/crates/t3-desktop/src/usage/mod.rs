//! The Usage modal (`/usage`, `UsagePage.tsx`): token and cost totals from
//! `server.getUsageSummary` for a day window, by model or by day, and the Limits view.

pub mod access;
mod chart;
pub mod compact;
mod format;
mod header;
mod limits;
mod limits_view;
mod merge;
mod overview;
mod price_table;
mod prices;

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext as _, Bounds, Context, Entity, EventEmitter, FocusHandle, Focusable,
    FontFeatures, FontWeight, Hsla, InteractiveElement, IntoElement, KeyDownEvent, ParentElement,
    Pixels, Render, ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Subscription,
    Window, div, px, rgb,
};
use serde_json::{Value, json};
use t3_client::t3_protocol::shell::ServerKey;

pub use self::format::tokens as format_tokens;
use self::limits_view::Limits;
use self::merge::{CONTRACT_VERSIONS, Reading, Usage, is_compatible, merge};
use self::prices::PriceDialog;
use crate::i18n::t;
use crate::prefs::dp;
use crate::session::{Machine, Session};
use crate::settings::store::{client_value, set_client};
use crate::theme::Theme;
use crate::time;
use crate::ui::theme;

const PREFERENCES: &str = "usagePagePreferences";
const STALE_AFTER: i64 = 2 * 60_000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Metric {
    Cost,
    Tokens,
    Limits,
}

const METRICS: [(Metric, &str, &str, &str); 3] = [
    (Metric::Cost, "cost", "Cost", "c"),
    (Metric::Tokens, "tokens", "Tokens", "t"),
    (Metric::Limits, "limits", "Limits", "l"),
];

/// Days, name, command and default shortcut.
const WINDOWS: [(u32, &str, &str, &str); 4] = [
    (1, "Past 24h", "usage.period.day", "mod+shift+1"),
    (7, "7 days", "usage.period.week", "mod+shift+2"),
    (30, "30 days", "usage.period.month", "mod+shift+3"),
    (90, "90 days", "usage.period.quarter", "mod+shift+4"),
];

/// The key context the page's own shortcuts are bound in, away from its menus and dialogs.
pub const CONTEXT: &str = "UsagePage";

/// `usage.cost`, `usage.period.week` and the like.
#[derive(Clone, PartialEq, gpui_kit::Action)]
#[action(namespace = usage, no_json)]
pub struct Show(pub String);

/// The commands [`Show`] runs, with their default keys.
pub fn commands() -> impl Iterator<Item = (String, &'static str)> {
    (METRICS.iter())
        .map(|(_, name, _, keys)| (format!("usage.{name}"), *keys))
        .chain(
            WINDOWS
                .iter()
                .map(|(_, _, command, keys)| ((*command).to_owned(), *keys)),
        )
}

pub enum UsageEvent {
    Close,
}

/// The days or the 24 hours a summary covers (`makeWindow`).
#[derive(Clone, PartialEq)]
struct Range {
    since: String,
    until: String,
    zone: String,
    /// The first and the last minute of the past 24 hours.
    times: Option<(String, String)>,
}

impl Range {
    fn new(days: u32) -> Self {
        let zone = time::zone();
        if days == 1 {
            let until = time::now_ms().div_euclid(60_000) * 60_000;
            return Self {
                since: format::local_day(-1),
                until: format::local_day(0),
                zone,
                times: Some((
                    time::iso_from_ms(until - 86_400_000),
                    time::iso_from_ms(until),
                )),
            };
        }
        Self {
            since: format::local_day(1 - i64::from(days)),
            until: format::local_day(0),
            zone,
            times: None,
        }
    }

    fn input(&self) -> Value {
        let mut input = json!({
            "sinceDay": self.since, "untilDay": self.until, "timeZone": self.zone,
        });
        if let Some((since, until)) = &self.times {
            input["resolution"] = "hour".into();
            input["sinceTime"] = since.as_str().into();
            input["untilTime"] = until.as_str().into();
        }
        input
    }

    fn hourly(&self) -> bool {
        self.times.is_some()
    }

    /// The keys of its days or hours, oldest first.
    fn periods(&self) -> Vec<String> {
        let Some((since, _)) = &self.times else {
            return format::days(&self.since, &self.until);
        };
        let since = time::parse_iso_ms(since).unwrap_or_default();
        (0..24)
            .map(|hour| time::iso_from_ms(since + hour * 3_600_000))
            .collect()
    }

    fn label(&self, key: &str) -> String {
        if self.hourly() {
            format::hour(key)
        } else {
            format::day(key)
        }
    }

    /// Its name in the chart's tooltip.
    fn tip(&self, key: &str) -> String {
        match &self.times {
            Some((_, until)) => format::relative_hour(key, until),
            None => format::day(key),
        }
    }
}

/// What a machine said of one window.
#[derive(Default)]
struct Reply {
    summary: Option<Rc<Value>>,
    failed: bool,
    pending: bool,
    /// The request whose answer counts.
    turn: u32,
    /// The settings its scan depends on.
    settings: String,
}

/// The steps of a read: what the server has at hand, a scan, and what its slow sources add.
#[derive(Clone, Copy, PartialEq)]
enum Step {
    AtHand,
    Scan { fresh: bool },
    Slow { fresh: bool },
}

struct Answers {
    range: Range,
    asked: i64,
    replies: HashMap<ServerKey, Reply>,
}

/// The figures on the page, kept while another window's are read.
struct Shown {
    range: Range,
    usage: Usage,
    readings: Vec<(String, Rc<Value>)>,
    picked: Option<HashSet<ServerKey>>,
    hidden: HashSet<String>,
}

impl Shown {
    fn readings(&self) -> Vec<Reading<'_>> {
        (self.readings.iter())
            .map(|(label, summary)| Reading { label, summary })
            .collect()
    }
}

/// `usageEnvironmentProgress`.
enum Phase {
    Inactive,
    Loading,
    Stale,
    Ready,
    /// These providers are still read.
    Partway(Vec<String>),
}

/// How a machine's part of the totals stands (`EnvironmentUsageStatus`).
struct Report {
    key: ServerKey,
    label: String,
    pinned: bool,
    connected: bool,
    denied: bool,
    error: Option<&'static str>,
    /// Left out for its version: newer than this app understands, else older.
    newer: Option<bool>,
    phase: Phase,
}

/// The figures still being read.
#[derive(Default)]
struct Loading {
    all: bool,
    kinds: Vec<String>,
}

impl Loading {
    fn partial(&self) -> bool {
        self.all || !self.kinds.is_empty()
    }

    fn holds(&self, kind: &str) -> bool {
        self.all || self.kinds.iter().any(|loading| loading == kind)
    }
}

/// A model opened from the breakdown, and its own totals.
struct OpenModel {
    kind: String,
    name: String,
    usage: Usage,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Filter {
    Machines,
    Providers,
    /// The period and the metric where the header has no room for their tabs.
    Period,
    Metric,
}

pub struct UsageView {
    session: Entity<Session>,
    focus: FocusHandle,
    scroll: ScrollHandle,
    metric: Metric,
    days: u32,
    /// The providers left out.
    hidden: HashSet<String>,
    by_time: bool,
    answers: HashMap<u32, Answers>,
    turn: u32,
    /// The machines a refresh still waits for.
    refreshing: HashSet<ServerKey>,
    /// The machines counted; all of them without a pick.
    picked: Option<HashSet<ServerKey>>,
    shown: Option<Shown>,
    /// Figures dim once they have been read for a moment.
    dim: bool,
    dimming: Option<gpui_kit::Task<()>>,
    /// What the page follows of the machines, from the last change.
    seen: Vec<(ServerKey, bool, bool, bool, String)>,
    filter: Option<Filter>,
    /// The machines' order while their list is open: pinning one keeps the rows in place.
    listed: Vec<ServerKey>,
    hover: Option<chart::Hover>,
    plots: [Rc<Cell<Bounds<Pixels>>>; 2],
    model: Option<OpenModel>,
    model_focus: FocusHandle,
    prices: Option<(Entity<PriceDialog>, Subscription)>,
    limits: Limits,
    access: Entity<access::Question>,
}

/// `PROVIDER_ORDER`.
const PROVIDERS: [&str; 8] = [
    "codex",
    "claude",
    "grok",
    "cursor",
    "opencode",
    "antigravity",
    "pi",
    "muse",
];

impl EventEmitter<UsageEvent> for UsageView {}

impl Focusable for UsageView {
    fn focus_handle(&self, _: &gpui_kit::App) -> FocusHandle {
        self.focus.clone()
    }
}

/// `PROVIDER_PRESENTATION`'s label and colour (`None`: the foreground ink).
fn provider(kind: &str) -> (&'static str, Option<u32>) {
    match kind {
        "codex" => ("Codex", None),
        "claude" => ("Claude Code", Some(0xd97757)),
        "grok" => ("Grok Build (legacy ACP)", None),
        "cursor" => ("Grok Build", Some(0x8b8b8b)),
        "opencode" => ("OpenCode", Some(0x5b9bbd)),
        "antigravity" => ("Antigravity", Some(0x8c7bd1)),
        "pi" => ("Pi", Some(0x4d9f8a)),
        "muse" => ("Muse Code", Some(0x0866ff)),
        _ => (t("Other"), None),
    }
}

fn driver_of(kind: &str) -> &str {
    if kind == "claude" {
        "claudeAgent"
    } else {
        kind
    }
}

fn provider_color(kind: &str, theme: &Theme) -> Hsla {
    match provider(kind).1 {
        Some(color) => rgb(color).into(),
        None if kind == "grok" => {
            crate::theme_palette::mix_oklab(theme.foreground, theme.background, 0.72)
        }
        None => theme.foreground,
    }
}

/// `ProviderMark`: Grok has no logo, only its initials.
fn provider_mark(kind: &str, size: f32, theme: &Theme) -> AnyElement {
    if kind == "grok" {
        return div()
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(px(size))
            .text_size(dp(10.))
            .font_weight(FontWeight::SEMIBOLD)
            .child(crate::settings::pages::providers::initials(
                provider(kind).0,
            ))
            .into_any_element();
    }
    crate::ui::driver_icon(driver_of(kind), px(size), theme)
}

/// `tabular-nums`.
fn tabular<E: Styled>(element: E) -> E {
    element.font_features(FontFeatures(Arc::new(vec![("tnum".into(), 1)])))
}

/// `font-medium` at the base size.
fn heading(text: impl Into<SharedString>) -> gpui_kit::Div {
    div()
        .text_sm()
        .line_height(dp(20.))
        .font_weight(FontWeight::MEDIUM)
        .child(text.into())
}

/// The settings a scan of `machine` depends on (`usageScanSettingsAtom`).
fn scan_settings(machine: &Machine) -> String {
    let settings = &machine.server_settings;
    let instances: Vec<Value> = (settings["providerInstances"].as_object().into_iter())
        .flatten()
        .map(|(id, instance)| {
            let enabled = crate::settings::pages::providers::instance_enabled(instance);
            json!([id, enabled, instance["usageAccess"]])
        })
        .collect();
    json!([
        settings["usagePriceOverrides"],
        settings["usageModelAliases"],
        settings["usageModelFilter"],
        instances
    ])
    .to_string()
}

fn unsettled(summary: &Value) -> bool {
    (summary["sources"].as_array())
        .is_some_and(|sources| sources.iter().any(|source| source["refreshing"] == true))
}

impl UsageView {
    pub fn new(session: Entity<Session>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let saved = client_value(PREFERENCES, cx);
        let metric = (METRICS.iter())
            .find(|(_, name, ..)| saved["metric"] == *name)
            .map_or(Metric::Limits, |(metric, ..)| *metric);
        let days = (WINDOWS.iter())
            .map(|(days, ..)| *days)
            .find(|days| saved["windowDays"] == *days)
            .unwrap_or(30);
        let hidden = (saved["hiddenProviders"].as_array().into_iter())
            .flatten()
            .filter_map(Value::as_str)
            .filter(|kind| PROVIDERS.contains(kind))
            .map(str::to_owned)
            .collect();
        cx.observe(&session, |view, _, cx| view.follow(cx)).detach();
        let access = cx.new(|cx| access::Question::new(session.clone(), cx));
        let mut view = Self {
            session,
            focus,
            scroll: ScrollHandle::new(),
            metric,
            days,
            hidden,
            by_time: false,
            answers: HashMap::new(),
            turn: 0,
            refreshing: HashSet::new(),
            picked: None,
            shown: None,
            dim: false,
            dimming: None,
            seen: Vec::new(),
            filter: None,
            listed: Vec::new(),
            hover: None,
            plots: Default::default(),
            model: None,
            model_focus: cx.focus_handle(),
            prices: None,
            limits: Limits::new(cx),
            access,
        };
        view.open_window(false, cx);
        view.follow(cx);
        view
    }

    fn remember(&self, cx: &mut Context<Self>) {
        let metric = (METRICS.iter()).find(|(metric, ..)| *metric == self.metric);
        let hidden: Vec<&str> = (PROVIDERS.into_iter())
            .filter(|kind| self.hidden.contains(*kind))
            .collect();
        let saved = json!({
            "metric": metric.map(|(_, name, ..)| name),
            "windowDays": self.days,
            "hiddenProviders": hidden,
        });
        set_client(vec![(PREFERENCES.into(), saved)], cx);
    }

    fn select_metric(&mut self, metric: Metric, cx: &mut Context<Self>) {
        self.metric = metric;
        if metric == Metric::Limits {
            self.limits.now = time::now_ms();
            self.refresh_limits(true, cx);
        }
        self.remember(cx);
        cx.notify();
    }

    fn select_window(&mut self, days: u32, cx: &mut Context<Self>) {
        self.days = days;
        self.remember(cx);
        self.open_window(false, cx);
    }

    fn select_hidden(&mut self, hidden: HashSet<String>, cx: &mut Context<Self>) {
        self.hidden = hidden;
        self.remember(cx);
        self.recount(cx);
    }

    fn select_machines(&mut self, picked: Option<HashSet<ServerKey>>, cx: &mut Context<Self>) {
        self.picked = picked;
        self.recount(cx);
        if self.metric == Metric::Limits {
            self.refresh_limits(true, cx);
        }
    }

    /// Reads the window anew where its days have moved on or its figures are old.
    fn open_window(&mut self, anew: bool, cx: &mut Context<Self>) {
        let range = Range::new(self.days);
        let now = time::now_ms();
        let current = (self.answers.get(&self.days)).is_some_and(|answers| {
            answers.range == range || (!anew && range.hourly() && now - answers.asked < STALE_AFTER)
        });
        if !current {
            let answers = Answers {
                range,
                asked: now,
                replies: HashMap::new(),
            };
            self.answers.insert(self.days, answers);
        }
        let old = (self.answers.get_mut(&self.days))
            .is_some_and(|answers| now - std::mem::replace(&mut answers.asked, now) > STALE_AFTER);
        for key in self.readable(cx) {
            let asked = self.answers[&self.days].replies.contains_key(&key);
            if !anew && (!asked || old) {
                self.ask(key, None, cx);
            }
        }
        self.recount(cx);
    }

    /// The connected machines whose usage this app may read.
    fn readable(&self, cx: &Context<Self>) -> Vec<ServerKey> {
        (self.session.read(cx).machines.iter())
            .filter(|machine| machine.is_connected() && machine.may("diagnostics:read"))
            .map(|machine| machine.key)
            .collect()
    }

    /// Follows the machines: one that connects, or whose prices change, is read.
    fn follow(&mut self, cx: &mut Context<Self>) {
        let seen: Vec<_> = (self.session.read(cx).machines.iter())
            .map(|machine| {
                (
                    machine.key,
                    machine.is_connected(),
                    machine.is_connecting(),
                    machine.may("diagnostics:read"),
                    scan_settings(machine),
                )
            })
            .collect();
        if seen == self.seen {
            // Limits come with the machines' providers.
            if self.metric == Metric::Limits {
                cx.notify();
            }
            return;
        }
        for (key, connected, _, may, settings) in &seen {
            let read = (self.answers.get(&self.days))
                .and_then(|answers| answers.replies.get(key))
                .is_some_and(|reply| reply.settings == *settings);
            if *connected && *may && !read {
                self.ask(*key, None, cx);
            }
        }
        self.seen = seen;
        if self.metric == Metric::Limits {
            self.refresh_limits(true, cx);
        }
        self.recount(cx);
    }

    fn ask(&mut self, key: ServerKey, step: Option<Step>, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        let machine = session.machine(key);
        let (settings, filter) = (
            scan_settings(machine),
            machine.server_settings["usageModelFilter"].clone(),
        );
        let days = self.days;
        let Some(answers) = self.answers.get_mut(&days) else {
            return;
        };
        self.turn += 1;
        let turn = self.turn;
        let reply = answers.replies.entry(key).or_default();
        reply.turn = turn;
        reply.pending = true;
        reply.settings = settings;
        let step = step.unwrap_or(match reply.summary {
            None => Step::AtHand,
            Some(_) => Step::Scan { fresh: false },
        });
        let mut input = answers.range.input();
        if !filter.is_null() {
            input["modelFilter"] = filter;
        }
        match step {
            Step::AtHand => input["provisional"] = true.into(),
            Step::Scan { fresh } | Step::Slow { fresh } => {
                if !fresh {
                    input["maxStaleMs"] = 60_000.into();
                }
                if matches!(step, Step::Slow { .. }) {
                    input["awaitRefresh"] = true.into();
                }
                let known = reply.summary.as_ref().map(|summary| &summary["revision"]);
                if let Some(revision) = known.filter(|revision| !revision.is_null()) {
                    input["ifRevision"] = revision.clone();
                }
            }
        }
        let view = cx.entity().downgrade();
        self.session.update(cx, |session, cx| {
            session.rpc_on(
                key,
                "server.getUsageSummary",
                input,
                cx,
                move |_, result, cx| {
                    cx.defer(move |cx| {
                        let _ = view.update(cx, |view, cx| {
                            view.answered(days, (key, turn), step, result, cx);
                        });
                    });
                },
            );
        });
    }

    fn answered(
        &mut self,
        days: u32,
        (key, turn): (ServerKey, u32),
        step: Step,
        result: Result<Value, String>,
        cx: &mut Context<Self>,
    ) {
        let Some(reply) = (self.answers.get_mut(&days))
            .and_then(|answers| answers.replies.get_mut(&key))
            .filter(|reply| reply.turn == turn)
        else {
            return;
        };
        let next = match (result, step) {
            (Ok(mut summary), _) => {
                // `hydrateUsageSummary`: the buckets stand as they were.
                if summary["notModified"] == true
                    && let Some(known) = &reply.summary
                    && known["revision"] == summary["revision"]
                {
                    summary["buckets"] = known["buckets"].clone();
                }
                let slow = unsettled(&summary);
                reply.summary = Some(Rc::new(summary));
                reply.failed = false;
                match step {
                    Step::AtHand if slow => Some(Step::Scan { fresh: false }),
                    Step::Scan { fresh } if slow => Some(Step::Slow { fresh }),
                    _ => None,
                }
            }
            (Err(_), Step::AtHand) => Some(Step::Scan { fresh: false }),
            (Err(_), Step::Scan { .. }) => {
                reply.failed = true;
                None
            }
            // The scan before it stands.
            (Err(_), Step::Slow { .. }) => None,
        };
        reply.pending = next.is_some();
        match next {
            Some(step) if days == self.days => self.ask(key, Some(step), cx),
            _ => {
                reply.pending = false;
                self.refreshing.remove(&key);
            }
        }
        if days == self.days {
            self.recount(cx);
        }
    }

    /// The refresh button: new prices, then a scan of everything.
    fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.metric == Metric::Limits {
            self.refresh_limits(false, cx);
            return;
        }
        if !self.refreshing.is_empty() {
            return;
        }
        self.open_window(true, cx);
        let view = cx.entity().downgrade();
        for key in self.readable(cx) {
            if !self.counts(key) {
                continue;
            }
            self.refreshing.insert(key);
            let view = view.clone();
            self.session.update(cx, |session, cx| {
                session.rpc_on(
                    key,
                    "server.refreshUsageRates",
                    json!({}),
                    cx,
                    move |_, _, cx| {
                        cx.defer(move |cx| {
                            let _ = view.update(cx, |view, cx| {
                                view.ask(key, Some(Step::Scan { fresh: true }), cx);
                            });
                        });
                    },
                );
            });
        }
        self.recount(cx);
    }

    fn counts(&self, key: ServerKey) -> bool {
        self.picked
            .as_ref()
            .is_none_or(|picked| picked.contains(&key))
    }

    fn replies(&self) -> Option<&HashMap<ServerKey, Reply>> {
        Some(&self.answers.get(&self.days)?.replies)
    }

    /// Adds up what the counted machines said (`useUsage`).
    fn recount(&mut self, cx: &mut Context<Self>) {
        cx.notify();
        let reports = self.reports(cx);
        let counted = || reports.iter().filter(|report| self.counts(report.key));
        let readings: Vec<(String, Rc<Value>)> = counted()
            .filter_map(|report| {
                let summary = self.replies()?.get(&report.key)?.summary.clone()?;
                Some((report.label.clone(), summary))
            })
            .collect();
        let waits = counted().any(|report| matches!(report.phase, Phase::Loading));
        if readings.is_empty() && waits {
            let kept = (self.shown.as_ref())
                .is_some_and(|shown| shown.picked == self.picked && shown.hidden == self.hidden);
            if !kept {
                self.shown = None;
            }
        } else if let Some(answers) = self.answers.get(&self.days) {
            let mut shown = Shown {
                range: answers.range.clone(),
                usage: Usage::default(),
                readings,
                picked: self.picked.clone(),
                hidden: self.hidden.clone(),
            };
            shown.usage = merge(&shown.readings(), &self.hidden, &|_| true);
            self.shown = Some(shown);
        }
        if let Some(model) = self.model.take() {
            self.open_model(model.kind, model.name, cx);
        }
        let partial = self.loading(cx).partial();
        if !partial {
            self.dim = false;
            self.dimming = None;
        } else if !self.dim && self.dimming.is_none() {
            self.dimming = Some(cx.spawn(async move |view, cx| {
                let wait = std::time::Duration::from_millis(150);
                cx.background_executor().timer(wait).await;
                let _ = view.update(cx, |view, cx| {
                    view.dim = true;
                    view.dimming = None;
                    cx.notify();
                });
            }));
        }
    }

    fn open_model(&mut self, kind: String, name: String, cx: &mut Context<Self>) {
        self.model = self.shown.as_ref().and_then(|shown| {
            let known = |model: &merge::Model| model.kind == kind && model.name == name;
            shown.usage.models.iter().find(|model| known(model))?;
            let usage = merge(&shown.readings(), &HashSet::new(), &|bucket| {
                bucket["provider"] == *kind && bucket["model"] == *name
            });
            Some(OpenModel { kind, name, usage })
        });
        cx.notify();
    }

    /// Whether the figures are another window's.
    fn shows_kept(&self) -> bool {
        (self.shown.as_ref().zip(self.answers.get(&self.days)))
            .is_some_and(|(shown, answers)| shown.range != answers.range)
    }

    /// `usageLoading`.
    fn loading(&self, cx: &Context<Self>) -> Loading {
        if self.shows_kept() {
            return Loading {
                all: true,
                kinds: Vec::new(),
            };
        }
        let mut loading = Loading::default();
        for report in self.reports(cx) {
            if !self.counts(report.key) {
                continue;
            }
            match report.phase {
                Phase::Loading | Phase::Stale => loading.all = true,
                Phase::Partway(kinds) => loading.kinds.extend(kinds),
                Phase::Inactive | Phase::Ready => {}
            }
        }
        loading.kinds.retain(|kind| !self.hidden.contains(kind));
        loading
    }

    /// Every machine, pinned ones first, or in the order the open list had.
    fn reports(&self, cx: &Context<Self>) -> Vec<Report> {
        let session = self.session.read(cx);
        let mut machines = session.listed_machines();
        if self.filter == Some(Filter::Machines) {
            machines.sort_by_key(|machine| self.listed.iter().position(|key| *key == machine.key));
        }
        machines
            .into_iter()
            .map(|machine| self.report(machine))
            .collect()
    }

    fn report(&self, machine: &Machine) -> Report {
        let reply = self.replies().and_then(|replies| replies.get(&machine.key));
        let summary = reply.and_then(|reply| reply.summary.as_deref());
        let denied = machine.grants.deny("diagnostics:read");
        let error = if denied {
            Some(t(
                "This connection does not have access to diagnostics and usage.",
            ))
        } else if reply.is_some_and(|reply| reply.failed) {
            Some(t("This environment could not report usage."))
        } else if machine.is_connected() || machine.is_connecting() {
            None
        } else {
            Some(t("This environment is not connected."))
        };
        let phase = match summary {
            _ if !machine.is_connected() || error.is_some() => Phase::Inactive,
            None => Phase::Loading,
            Some(_) if self.refreshing.contains(&machine.key) => Phase::Stale,
            Some(_) if !reply.is_some_and(|reply| reply.pending) => Phase::Ready,
            Some(summary) => {
                let mut kinds: Vec<String> = Vec::new();
                for source in summary["sources"].as_array().into_iter().flatten() {
                    let kind = source["fingerprint"]["provider"].as_str();
                    if source["refreshing"] == true
                        && let Some(kind) = kind
                        && !kinds.iter().any(|known| known == kind)
                    {
                        kinds.push(kind.to_owned());
                    }
                }
                if kinds.is_empty() {
                    Phase::Stale
                } else {
                    Phase::Partway(kinds)
                }
            }
        };
        let excluded = summary.filter(|summary| !is_compatible(summary));
        Report {
            key: machine.key,
            label: machine.saved.label.clone(),
            pinned: machine.saved.pinned,
            connected: machine.is_connected(),
            denied,
            error,
            newer: excluded.map(|summary| {
                summary["contractVersion"].as_u64() > Some(*CONTRACT_VERSIONS.end())
            }),
            phase,
        }
    }
}

impl Report {
    fn status(&self) -> String {
        match &self.phase {
            _ if self.error.is_some() => t("Unavailable").into(),
            _ if self.newer.is_some() => t("Update required").into(),
            _ if !self.connected => t("Connecting…").into(),
            Phase::Loading => t("Scanning…").into(),
            Phase::Stale => t("Refreshing…").into(),
            Phase::Partway(kinds) => match &kinds[..] {
                [only] => tr!("Updating {provider}…", provider = provider(only).0),
                several => tr!("Updating {count} providers…", count = several.len()),
            },
            Phase::Inactive | Phase::Ready => {
                crate::i18n::meaning(0x9e0c_de6b_a449_c59f, "Ready").into()
            }
        }
    }
}

impl UsageView {
    fn on_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        if event.keystroke.key == "escape" {
            cx.stop_propagation();
            if self.filter.take().is_some() || self.limits.close_popover() {
                cx.notify();
                return;
            }
            cx.emit(UsageEvent::Close);
        }
    }

    fn show(&mut self, command: &str, cx: &mut Context<Self>) {
        let metric = (METRICS.iter())
            .find(|(_, name, ..)| command.strip_prefix("usage.") == Some(*name))
            .map(|(metric, ..)| *metric);
        let days = (WINDOWS.iter())
            .find(|(_, _, name, _)| *name == command)
            .map(|(days, ..)| *days);
        if let Some(metric) = metric {
            self.select_metric(metric, cx);
        }
        if let Some(days) = days.filter(|_| self.metric != Metric::Limits) {
            self.select_window(days, cx);
        }
    }

    fn open_prices(&mut self, model: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let session = self.session.clone();
        let picked = self.picked.clone();
        let known = self.models(cx);
        let dialog = cx.new(|cx| PriceDialog::new(session, picked, known, model, window, cx));
        let closed = cx.subscribe_in(
            &dialog,
            window,
            |this, _, _: &crate::dialog::Dismissed, window, cx| {
                this.prices = None;
                window.focus(&this.focus, cx);
                cx.notify();
            },
        );
        self.model = None;
        self.prices = Some((dialog, closed));
        cx.notify();
    }

    /// The models each machine has used, for the price table's suggestions.
    fn models(&self, cx: &Context<Self>) -> Vec<(ServerKey, String)> {
        let replies = self.replies();
        let mut known = Vec::new();
        for machine in &self.session.read(cx).machines {
            let summary = replies
                .and_then(|replies| replies.get(&machine.key))
                .and_then(|reply| reply.summary.as_ref());
            let buckets = summary.and_then(|summary| summary["buckets"].as_array());
            let names: HashSet<&str> = (buckets.into_iter().flatten())
                .filter_map(|bucket| bucket["model"].as_str())
                .collect();
            known.extend(names.into_iter().map(|name| (machine.key, name.to_owned())));
        }
        known
    }

    fn body(
        &mut self,
        width: f32,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let reports = self.reports(cx);
        let counted = || reports.iter().filter(|report| self.counts(report.key));
        let limits = self.metric == Metric::Limits;
        let note = |text: String| {
            div()
                .text_sm()
                .line_height(dp(20.))
                .text_color(theme.muted_foreground)
                .child(text)
        };
        let asked = self.access_prompts(cx);
        if !asked.is_empty() {
            self.access
                .update(cx, |question, _| question.prompts = asked);
            return self.access.clone().into_any_element();
        }
        if counted().next().is_none() {
            let selecting = !reports.is_empty();

            return note(
                match (selecting, limits) {
                    (false, true) => t("Connect an environment to see limits."),
                    (false, false) => t("Connect an environment to see usage."),
                    (true, true) => t("Select an environment to see limits."),
                    (true, false) => t("Select an environment to see usage."),
                }
                .to_owned(),
            )
            .into_any_element();
        }
        if limits {
            return self.limits_section(width, theme, window, cx);
        }
        if self.shown.is_none() {
            return overview::skeleton(theme);
        }
        if !self.can_read(cx) {
            let several = counted().count() > 1;
            let lines = counted().filter_map(|report| {
                let error = report.error?;
                Some(if several {
                    format!("{}: {error}", report.label)
                } else {
                    error.to_owned()
                })
            });
            return div()
                .flex()
                .flex_col()
                .items_center()
                .gap_2()
                .py(dp(48.))
                .children(lines.map(note))
                .into_any_element();
        }
        self.overview(width, theme, window, cx)
    }
}

impl Render for UsageView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let viewport = window.viewport_size();
        let inset = if viewport.width >= px(1024.) {
            dp(40.)
        } else if viewport.width >= px(640.) {
            dp(24.)
        } else {
            px(0.)
        };
        let popup = f32::from(viewport.width - inset * 2.).min(1280.) - 2.;
        let width = popup.min(1024.) - 48.;
        let shadow = crate::ui::css_shadow(gpui_kit::black().opacity(0.4), 25., 50., -12.);
        let header = self.header(popup - 28. >= 896., &theme, cx);
        let body = self.body(width, &theme, window, cx);
        let dialog = self.dialog(&theme, window, cx);
        let plain = dialog.is_none() && self.filter.is_none() && !self.limits.has_popover();
        div()
            .id("usage-modal")
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .p(inset)
            .bg(crate::ui::backdrop(&theme))
            .occlude()
            .on_mouse_down(
                gpui_kit::MouseButton::Left,
                cx.listener(|_, _, _, cx| cx.emit(UsageEvent::Close)),
            )
            .child(
                div()
                    .id("usage-popup")
                    .track_focus(&self.focus)
                    .when(plain, |popup| popup.key_context(CONTEXT))
                    .on_action(cx.listener(|this, show: &Show, _, cx| this.show(&show.0, cx)))
                    .on_action(
                        cx.listener(|_, _: &crate::OpenUsage, _, cx| cx.emit(UsageEvent::Close)),
                    )
                    .flex()
                    .flex_col()
                    .size_full()
                    .max_w(px(1280.))
                    .max_h(px(960.))
                    .overflow_hidden()
                    .rounded(if inset > px(0.) { dp(16.) } else { px(0.) })
                    .when(inset > px(0.), |popup| {
                        popup
                            .border_1()
                            .border_color(theme.border)
                            .shadow(vec![shadow])
                    })
                    .bg(theme.background)
                    .text_color(theme.foreground)
                    .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                        this.on_key(event, cx);
                    }))
                    .child(header)
                    .child(
                        div()
                            .id("usage-scroll")
                            .flex()
                            .flex_col()
                            .items_center()
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .track_scroll(&self.scroll)
                            .child(
                                div()
                                    .flex_none()
                                    .w(px(width))
                                    .pt_6()
                                    .pb(dp(48.))
                                    .child(body),
                            ),
                    ),
            )
            .children(dialog)
    }
}
