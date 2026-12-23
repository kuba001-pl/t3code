//! The Usage modal (`/usage`, `UsagePage.tsx`): token and cost totals from
//! `server.getUsageSummary` for a day window, by model or by day, and the Limits view.

use std::collections::{BTreeMap, HashMap, HashSet};

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, EventEmitter, FocusHandle, Focusable, FontWeight, Hsla,
    InteractiveElement, IntoElement, KeyDownEvent, ParentElement, Render, ScrollHandle,
    SharedString, StatefulInteractiveElement, Styled, Window, deferred, div, px, rgb,
};
use serde_json::{Value, json};
use t3_client::t3_protocol::shell::ServerKey;

use crate::menu;
use crate::session::{Machine, Session};
use crate::settings::widgets::{fade, shadow_xs};
use crate::theme::Theme;
use crate::ui::{icon, theme};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Metric {
    Cost,
    Tokens,
    Limits,
}

pub enum UsageEvent {
    Close,
}

pub struct UsageView {
    session: gpui_kit::Entity<Session>,
    focus: FocusHandle,
    scroll: ScrollHandle,
    metric: Metric,
    window_days: u32,
    by_day: bool,
    answers: HashMap<ServerKey, Result<Value, String>>,
    /// The machines still to answer, and the count of requests sent, which dates an answer.
    waiting: HashSet<ServerKey>,
    asked: u32,
    /// The machines counted; all of them without a pick.
    picked: Option<HashSet<ServerKey>>,
    hidden: HashSet<&'static str>,
    filter: Option<Filter>,
    /// The machines' order while their list is open: pinning one keeps the rows in place.
    listed: Vec<ServerKey>,
}

/// How a machine's part of the totals stands (`EnvironmentUsageStatus`).
struct Report {
    key: ServerKey,
    label: String,
    pinned: bool,
    error: Option<String>,
    /// Left out for its version: newer than this app understands, else older.
    newer: Option<bool>,
    status: &'static str,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Filter {
    Machines,
    Providers,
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

/// `USAGE_MERGE_COMPATIBLE_SINCE` to `USAGE_CONTRACT_VERSION`.
const CONTRACT_VERSIONS: std::ops::RangeInclusive<u64> = 4..=6;

/// What the summaries of several machines add up to.
#[derive(Default)]
struct Merged {
    buckets: Vec<Value>,
    sessions: i64,
    /// The readings left out, as "machine: folder".
    duplicates: Vec<String>,
}

fn is_compatible(summary: &Value) -> bool {
    (summary["contractVersion"].as_u64())
        .is_some_and(|version| CONTRACT_VERSIONS.contains(&version))
}

/// A provider's folder that two machines read counts once, from the better and then the newer
/// reading (`mergeUsage`).
fn merged(summaries: &[(&str, &Value)], hidden: &HashSet<&'static str>) -> Merged {
    let mut ordered: Vec<(&str, &Value)> = (summaries.iter().copied())
        .filter(|(_, summary)| is_compatible(summary))
        .collect();
    ordered.sort_by(|(_, a), (_, b)| b["readAt"].as_str().cmp(&a["readAt"].as_str()));
    let list = |value: &Value| value.as_array().cloned().unwrap_or_default();
    let mut seen: HashSet<String> = HashSet::new();
    let mut owned: Vec<HashSet<(String, String)>> = vec![HashSet::new(); ordered.len()];
    let mut sessions = 0;
    let mut duplicates = Vec::new();
    for status in ["ok", "partial", "failed"] {
        for ((label, summary), owned) in ordered.iter().zip(&mut owned) {
            for source in list(&summary["sources"]) {
                let print = &source["fingerprint"];
                let text = |name: &str| print[name].as_str().unwrap_or_default().to_owned();
                if source["status"] != status || hidden.contains(text("provider").as_str()) {
                    continue;
                }
                let path = ["hostId", "provider", "resolvedHomePath", "volumeId"].map(text);
                let mut keys = vec![path.join("\n")];
                keys.extend(
                    (print["physicalSourceId"].as_str())
                        .map(|id| format!("{}\n{id}", text("provider"))),
                );
                if keys.iter().any(|key| seen.contains(key)) {
                    duplicates.push(format!("{label}: {}", text("resolvedHomePath")));
                    continue;
                }
                seen.extend(keys);
                owned.insert((text("provider"), text("resolvedHomePath")));
                sessions += source["distinctSessions"].as_i64().unwrap_or(0);
            }
        }
    }
    let buckets = ordered
        .iter()
        .zip(&owned)
        .flat_map(|((_, summary), owned)| {
            list(&summary["buckets"]).into_iter().filter(|bucket| {
                let provider = bucket["provider"].as_str().unwrap_or_default();
                match bucket["sourcePath"].as_str() {
                    Some(path) => owned.contains(&(provider.to_owned(), path.to_owned())),
                    None => owned.iter().any(|(owner, _)| owner == provider),
                }
            })
        });
    Merged {
        buckets: buckets.collect(),
        sessions,
        duplicates,
    }
}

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
        _ => ("Other", None),
    }
}

fn provider_color(kind: &str, theme: &Theme) -> Hsla {
    match provider(kind).1 {
        Some(color) => rgb(color).into(),
        None if kind == "grok" => crate::theme::mix(theme.foreground, theme.background, 0.72),
        None => theme.foreground,
    }
}

/// `ProviderMark`: Grok has no logo, only its initials.
fn provider_mark(kind: &str, size: f32, theme: &Theme) -> AnyElement {
    let driver = match kind {
        "claude" => "claudeAgent",
        "grok" => {
            return div()
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .size(px(size))
                .text_size(px(10.))
                .font_weight(FontWeight::SEMIBOLD)
                .child(crate::settings::pages::providers::initials(
                    provider(kind).0,
                ))
                .into_any_element();
        }
        other => other,
    };
    crate::ui::driver_icon(driver, px(size), theme)
}

/// `bucketTokens`: reasoning tokens are part of output and are not added again.
fn bucket_tokens(bucket: &Value) -> f64 {
    let totals = &bucket["totals"];
    [
        "uncachedInputTokens",
        "cachedInputTokens",
        "cacheCreationTokens",
        "outputTokens",
    ]
    .iter()
    .map(|key| totals[key].as_f64().unwrap_or(0.))
    .sum()
}

/// `formatTokens`: 999, 1.2K, 3.4M.
fn format_tokens(value: f64) -> String {
    if value.round().abs() < 1e3 {
        return group_thousands(value.round() as i64);
    }
    let mut scaled = value / 1e3;
    let mut unit = 0;
    const SUFFIXES: [&str; 4] = ["K", "M", "B", "T"];
    while (scaled * 10.).round().abs() / 10. >= 1e3 && unit < SUFFIXES.len() - 1 {
        scaled /= 1e3;
        unit += 1;
    }
    let text = format!("{scaled:.1}");
    let text = text.strip_suffix(".0").unwrap_or(&text);
    format!("{text}{}", SUFFIXES[unit])
}

fn group_thousands(value: i64) -> String {
    let digits = value.abs().to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    if value < 0 { format!("-{out}") } else { out }
}

/// `formatUsd`: en-US currency with two decimals.
fn format_usd(value: f64) -> String {
    let cents = (value * 100.).round() as i64;
    format!(
        "${}.{:02}",
        group_thousands(cents / 100),
        (cents % 100).abs()
    )
}

/// The IANA zone this machine runs in, for the server's day buckets.
fn time_zone() -> String {
    std::fs::read_link("/etc/localtime")
        .ok()
        .and_then(|path| {
            let path = path.to_string_lossy().into_owned();
            path.split_once("zoneinfo/")
                .map(|(_, zone)| zone.to_owned())
        })
        .unwrap_or_else(|| "UTC".into())
}

/// Local calendar day `offset` days from today, as `YYYY-MM-DD`.
fn local_day(offset: i64) -> (i64, i64, i64) {
    let local = crate::time::now() + crate::time::local_offset();
    crate::time::civil_from_days(local.div_euclid(86_400) + offset)
}

fn day_key((year, month, day): (i64, i64, i64)) -> String {
    format!("{year:04}-{month:02}-{day:02}")
}

/// `formatDayShort`: "Dec 4".
fn day_label(key: &str) -> String {
    let mut parts = key.split('-').filter_map(|part| part.parse::<usize>().ok());
    let (_, month, day) = (parts.next(), parts.next(), parts.next());
    match (month, day) {
        (Some(month @ 1..=12), Some(day)) => format!("{} {day}", crate::time::MONTHS[month - 1]),
        _ => key.to_owned(),
    }
}

#[derive(Default, Clone)]
struct Totals {
    cost: f64,
    tokens: f64,
    cached: f64,
    uncached: f64,
    output: f64,
    savings: f64,
}

impl Totals {
    fn add(&mut self, bucket: &Value) {
        let totals = &bucket["totals"];
        let read = |key: &str| totals[key].as_f64().unwrap_or(0.);
        self.cost += bucket["costUsd"].as_f64().unwrap_or(0.);
        self.tokens += bucket_tokens(bucket);
        self.cached += read("cachedInputTokens");
        self.uncached += read("uncachedInputTokens") + read("cacheCreationTokens");
        self.output += read("outputTokens");
        self.savings += bucket["cacheSavingsUsd"].as_f64().unwrap_or(0.);
    }
}

impl UsageView {
    pub fn new(
        session: gpui_kit::Entity<Session>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let mut view = Self {
            session,
            focus,
            scroll: ScrollHandle::new(),
            metric: Metric::Limits,
            window_days: 30,
            by_day: false,
            answers: HashMap::new(),
            waiting: HashSet::new(),
            asked: 0,
            picked: None,
            hidden: HashSet::new(),
            filter: None,
            listed: Vec::new(),
        };
        let session = view.session.clone();
        cx.observe(&session, |view, _, cx| view.fetch_missing(cx))
            .detach();
        view.fetch(cx);
        view
    }

    fn fetch(&mut self, cx: &mut Context<Self>) {
        self.asked += 1;
        self.waiting.clear();
        let connected = self.connected(cx);
        self.answers.retain(|key, _| connected.contains(key));
        self.ask(connected, cx);
        cx.notify();
    }

    fn connected(&self, cx: &Context<Self>) -> Vec<ServerKey> {
        (self.session.read(cx).machines.iter())
            .filter(|machine| machine.is_connected())
            .map(|machine| machine.key)
            .collect()
    }

    /// Asks the machines that connected since.
    fn fetch_missing(&mut self, cx: &mut Context<Self>) {
        let mut missing = self.connected(cx);
        missing.retain(|key| !self.answers.contains_key(key) && !self.waiting.contains(key));
        if !missing.is_empty() {
            self.ask(missing, cx);
        }
    }

    /// `server.getUsageSummary` for the last `window_days` local days (hourly for one day).
    fn ask(&mut self, machines: Vec<ServerKey>, cx: &mut Context<Self>) {
        let zone = time_zone();
        let days = i64::from(self.window_days);
        let mut input = json!({
            "sinceDay": day_key(local_day(1 - days)),
            "untilDay": day_key(local_day(0)),
            "timeZone": zone,
        });
        if days == 1 {
            let now = crate::time::now_ms();
            input["sinceDay"] = Value::from(day_key(local_day(-1)));
            input["resolution"] = Value::from("hour");
            input["sinceTime"] = Value::from(crate::time::iso_from_ms(now - 86_400_000));
            input["untilTime"] = Value::from(crate::time::iso_from_ms(now));
        }
        let asked = self.asked;
        let view = cx.entity().downgrade();
        self.session.update(cx, |session, cx| {
            for key in &machines {
                let (key, view) = (*key, view.clone());
                let done = move |_: &mut Session, result, cx: &mut Context<Session>| {
                    let _ = view.update(cx, |view, cx| {
                        if view.asked == asked {
                            view.waiting.remove(&key);
                            view.answers.insert(key, result);
                            cx.notify();
                        }
                    });
                };
                session.rpc_on(key, "server.getUsageSummary", input.clone(), cx, done);
            }
        });
        self.waiting.extend(machines);
        cx.notify();
    }

    fn counts(&self, key: ServerKey) -> bool {
        self.picked
            .as_ref()
            .is_none_or(|picked| picked.contains(&key))
    }

    /// Every machine, pinned ones first, or in the order the open list had.
    fn reports(&self, cx: &Context<Self>) -> Vec<Report> {
        let session = self.session.read(cx);
        let mut machines = session.listed_machines();
        if self.filter == Some(Filter::Machines) {
            machines.sort_by_key(|machine| self.listed.iter().position(|key| *key == machine.key));
        }
        let report = |machine: &Machine| {
            let answer = self.answers.get(&machine.key);
            let error = match answer {
                Some(Err(error)) => Some(error.clone()),
                _ if machine.is_connected() || machine.is_connecting() => None,
                _ => Some("This environment is not connected.".to_owned()),
            };
            let outdated = matches!(answer, Some(Ok(summary)) if !is_compatible(summary));
            let status = match self.waiting.contains(&machine.key) {
                _ if error.is_some() => "Unavailable",
                _ if outdated => "Update required",
                _ if !machine.is_connected() => "Connecting…",
                true if answer.is_some() => "Refreshing…",
                true => "Scanning…",
                false => "Ready",
            };
            let excluded = answer
                .and_then(|answer| answer.as_ref().ok())
                .filter(|_| outdated);
            Report {
                key: machine.key,
                label: machine.saved.label.clone(),
                pinned: machine.saved.pinned,
                newer: excluded.map(|summary| {
                    summary["contractVersion"].as_u64() > Some(*CONTRACT_VERSIONS.end())
                }),
                error,
                status,
            }
        };
        machines.into_iter().map(report).collect()
    }

    /// The path's "All environments" and "All providers", each opening its checklist.
    fn filters(&self, theme: &Theme, cx: &mut Context<Self>) -> [gpui_kit::Div; 2] {
        let machines = self.reports(cx);
        let counted: Vec<ServerKey> = (machines.iter().map(|report| report.key))
            .filter(|key| self.counts(*key))
            .collect();
        let issue = self.metric != Metric::Limits
            && (machines.iter().filter(|report| self.counts(report.key)))
                .any(|report| report.error.is_some() || report.newer.is_some());
        let machine_label = match (&self.picked, &counted[..]) {
            (None, _) => "All environments".to_owned(),
            (_, [only]) => (machines.iter())
                .find(|report| report.key == *only)
                .map(|report| report.label.clone())
                .unwrap_or_default(),
            (_, several) => format!("{} environments", several.len()),
        };
        let shown: Vec<&str> = (PROVIDERS.into_iter())
            .filter(|kind| !self.hidden.contains(kind))
            .collect();
        let provider_label = match shown[..] {
            [] => "No providers".to_owned(),
            [only] => provider(only).0.to_owned(),
            _ if self.hidden.is_empty() => "All providers".to_owned(),
            _ => format!("{} providers", shown.len()),
        };
        let machine_rows = (self.filter == Some(Filter::Machines)).then(|| {
            let mut rows = vec![
                menu::checkbox(
                    "usage-all-machines",
                    self.picked.is_none(),
                    "All environments",
                    theme,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.picked = match this.picked {
                        None => Some(HashSet::new()),
                        Some(_) => None,
                    };
                    cx.notify();
                }))
                .into_any_element(),
                menu::separator(theme).into_any_element(),
            ];
            let total = machines.len();
            let mut pinned_above = false;
            for (index, report) in machines.iter().enumerate() {
                if pinned_above && !report.pinned {
                    rows.push(menu::separator(theme).into_any_element());
                }
                pinned_above = report.pinned;
                let key = report.key;
                let status = (self.metric != Metric::Limits).then(|| {
                    let ink = match report.error {
                        Some(_) => theme.destructive,
                        None => theme.muted_foreground,
                    };
                    let status = div().flex_none().text_xs().text_color(ink);
                    status.child(report.status)
                });
                let group = SharedString::from(format!("usage-machine-{key}"));
                let pin = crate::ui::pin_button(
                    SharedString::from(format!("usage-pin-{key}")),
                    group.clone(),
                    &report.label,
                    report.pinned,
                    false,
                    theme,
                    cx,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.session.update(cx, |session, cx| {
                        session.edit_machine(key, cx, |saved| saved.pinned = !saved.pinned);
                    });
                }));
                let name = div().flex_1().min_w_0().truncate();
                let content = div()
                    .flex()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .child(name.child(report.label.clone()))
                    .children(status)
                    .child(pin);
                let mut next: HashSet<ServerKey> = counted.iter().copied().collect();
                if !next.remove(&key) {
                    next.insert(key);
                }
                let id = ("usage-machine", index);
                rows.push(
                    menu::checkbox(id, self.counts(key), content, theme)
                        .group(group)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.picked = (next.len() < total).then(|| next.clone());
                            cx.notify();
                        }))
                        .into_any_element(),
                );
            }
            if self.metric != Metric::Limits {
                rows.extend(self.coverage(&machines, theme));
            }
            rows
        });
        let provider_rows = (self.filter == Some(Filter::Providers)).then(|| {
            let all = menu::checkbox(
                "usage-all-providers",
                self.hidden.is_empty(),
                "All providers",
                theme,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.hidden = if this.hidden.is_empty() {
                    PROVIDERS.into()
                } else {
                    HashSet::new()
                };
                cx.notify();
            }));
            let kinds = PROVIDERS.into_iter().enumerate().map(|(index, kind)| {
                let content = div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(provider_mark(kind, 14., theme))
                    .child(provider(kind).0);
                let id = ("usage-provider", index);
                menu::checkbox(id, !self.hidden.contains(kind), content, theme)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.hidden.remove(kind) {
                            this.hidden.insert(kind);
                        }
                        cx.notify();
                    }))
                    .into_any_element()
            });
            [
                all.into_any_element(),
                menu::separator(theme).into_any_element(),
            ]
            .into_iter()
            .chain(kinds)
            .collect()
        });
        [
            self.crumb(
                "usage-machines",
                machine_label,
                issue,
                Filter::Machines,
                machine_rows,
                theme,
                cx,
            ),
            self.crumb(
                "usage-providers",
                provider_label,
                false,
                Filter::Providers,
                provider_rows,
                theme,
                cx,
            ),
        ]
    }

    /// What the totals leave out (`UsageCoverageNotice`).
    fn coverage(&self, machines: &[Report], theme: &Theme) -> Vec<AnyElement> {
        let counted = || machines.iter().filter(|report| self.counts(report.key));
        let mut lines: Vec<String> = counted()
            .filter_map(|report| Some(format!("{}: {}", report.label, report.error.as_ref()?)))
            .collect();
        lines.extend(counted().filter_map(|Report { label, newer, .. }| {
            Some(if (*newer)? {
                format!("This client is older than the server on {label}; its usage is excluded from totals.")
            } else {
                format!("{label} runs an older server version and is excluded from totals.")
            })
        }));
        let duplicates = merged(&self.summaries(machines), &self.hidden).duplicates;
        if !duplicates.is_empty() {
            lines.push(format!(
                "Counted once across environments sharing a transcript directory: {}",
                duplicates.join(", ")
            ));
        }
        let note = || {
            div()
                .p_2()
                .text_xs()
                .line_height(px(16.))
                .text_color(theme.muted_foreground)
        };
        let partial = counted().any(|report| self.waiting.contains(&report.key));
        let partial = partial.then(|| {
            note()
                .child("Totals are partial while selected environments scan.")
                .into_any_element()
        });
        let missing = (!lines.is_empty()).then(|| {
            note()
                .flex()
                .flex_col()
                .gap_1()
                .border_t_1()
                .border_color(theme.border)
                .children(lines.into_iter().map(|line| div().child(line)))
                .into_any_element()
        });
        partial.into_iter().chain(missing).collect()
    }

    fn summaries<'a>(&'a self, machines: &'a [Report]) -> Vec<(&'a str, &'a Value)> {
        (machines.iter().filter(|report| self.counts(report.key)))
            .filter_map(|report| {
                let summary = self.answers.get(&report.key)?.as_ref().ok()?;
                Some((report.label.as_str(), summary))
            })
            .collect()
    }

    #[allow(clippy::too_many_arguments)]
    fn crumb(
        &self,
        id: &'static str,
        label: String,
        issue: bool,
        filter: Filter,
        rows: Option<Vec<AnyElement>>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Div {
        let open = rows.is_some();
        let popup = rows.map(|rows| {
            deferred(
                div().absolute().top(px(24.)).left_0().child(
                    menu::surface(theme)
                        .id((id, 1usize))
                        .occlude()
                        .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                            this.filter = None;
                            cx.notify();
                        }))
                        .children(rows),
                ),
            )
            .with_priority(1)
        });
        div()
            .relative()
            .child(
                div()
                    .id(id)
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .text_color(theme.foreground)
                    .font_weight(FontWeight::MEDIUM)
                    .cursor_pointer()
                    .hover(|crumb| crumb.underline())
                    .child(label)
                    .group(id)
                    .child(if issue {
                        icon("circle-alert", px(14.), theme.warning_foreground)
                    } else {
                        let ink = theme.muted_foreground;
                        icon(
                            "chevron-down",
                            px(14.),
                            fade(ink, if open { 1. } else { 0.6 }),
                        )
                        .group_hover(id, move |style| style.text_color(ink))
                    })
                    // On press, as the press also closes the open list from outside it.
                    .on_mouse_down(
                        gpui_kit::MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.filter = None;
                            if !open {
                                let listed = this.session.read(cx).listed_machines();
                                this.listed = listed.iter().map(|machine| machine.key).collect();
                                this.filter = Some(filter);
                            }
                            cx.notify();
                        }),
                    ),
            )
            .children(popup)
    }

    fn on_key(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.key == "escape" {
            cx.stop_propagation();
            if self.filter.take().is_some() {
                cx.notify();
                return;
            }
            cx.emit(UsageEvent::Close);
        }
    }

    fn header(&self, theme: &Theme, cx: &mut Context<Self>) -> gpui_kit::Div {
        let muted = theme.muted_foreground;
        let [machines, providers] = self.filters(theme, cx);
        let windows = [
            (1, "Past 24h"),
            (7, "7 days"),
            (30, "30 days"),
            (90, "90 days"),
        ];
        let metrics = [
            (Metric::Cost, "Cost"),
            (Metric::Tokens, "Tokens"),
            (Metric::Limits, "Limits"),
        ];
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .h(px(48.))
            .px(px(20.))
            .border_b_1()
            .border_color(theme.border)
            .text_sm()
            .line_height(px(20.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .child(
                        div()
                            .text_color(muted)
                            .font_weight(FontWeight::MEDIUM)
                            .child("Usage"),
                    )
                    .child(div().text_color(muted).child("/"))
                    .child(machines)
                    .child(div().text_color(muted).child("/"))
                    .child(providers),
            )
            .child(div().flex_1())
            .when(self.metric != Metric::Limits, |row| {
                row.child(segmented(
                    windows
                        .iter()
                        .map(|(days, label)| {
                            let days = *days;
                            (
                                SharedString::from(format!("usage-window-{days}")),
                                *label,
                                self.window_days == days,
                                Box::new(cx.listener(move |this, _, _, cx| {
                                    if this.window_days != days {
                                        this.window_days = days;
                                        this.fetch(cx);
                                    }
                                })) as Click,
                            )
                        })
                        .collect(),
                    theme,
                ))
            })
            .child(segmented(
                metrics
                    .iter()
                    .map(|(metric, label)| {
                        let metric = *metric;
                        (
                            SharedString::from(format!("usage-metric-{label}")),
                            *label,
                            self.metric == metric,
                            Box::new(cx.listener(move |this, _, _, cx| {
                                this.metric = metric;
                                cx.notify();
                            })) as Click,
                        )
                    })
                    .collect(),
                theme,
            ))
            .child(
                icon_button("usage-refresh", "refresh-cw", 14., theme)
                    .when(!self.waiting.is_empty(), |button| button.opacity(0.64))
                    .on_click(cx.listener(|this, _, _, cx| this.fetch(cx))),
            )
            .child(
                icon_button("usage-close", "x", 16., theme)
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(UsageEvent::Close))),
            )
    }

    fn body(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let muted = theme.muted_foreground;
        if self.metric == Metric::Limits {
            return div()
                .text_sm()
                .line_height(px(20.))
                .text_color(muted)
                .child("No provider on the selected environments reports subscription limits.")
                .into_any_element();
        }
        let machines = self.reports(cx);
        let summaries = self.summaries(&machines);
        let mut answers = machines.iter().filter(|report| self.counts(report.key));
        if let (Some(Some(Err(error))), true) = (
            answers.next().map(|report| self.answers.get(&report.key)),
            summaries.is_empty(),
        ) {
            return div()
                .text_sm()
                .text_color(theme.error_foreground)
                .child(error.clone())
                .into_any_element();
        }
        let Merged {
            buckets, sessions, ..
        } = merged(&summaries, &self.hidden);
        let mut totals = Totals::default();
        let mut models: BTreeMap<(String, String), Totals> = BTreeMap::new();
        let mut daily: BTreeMap<String, BTreeMap<String, Totals>> = BTreeMap::new();
        for bucket in &buckets {
            totals.add(bucket);
            let kind = bucket["provider"].as_str().unwrap_or_default().to_owned();
            let model = bucket["model"].as_str().unwrap_or_default().to_owned();
            models.entry((kind.clone(), model)).or_default().add(bucket);
            let day = bucket["day"].as_str().unwrap_or_default().to_owned();
            daily
                .entry(day)
                .or_default()
                .entry(kind)
                .or_default()
                .add(bucket);
        }
        let cost = self.metric == Metric::Cost;
        let value_of = |t: &Totals| if cost { t.cost } else { t.tokens };
        let headline = if cost {
            format_usd(totals.cost)
        } else {
            format_tokens(totals.tokens)
        };
        let mut subline = if sessions == 1 {
            "1 session".to_owned()
        } else {
            format!("{} sessions", group_thousands(sessions))
        };
        if cost {
            subline.push_str(" · API estimate");
        }

        // The chart's days: the window's local calendar days, oldest first.
        let span = i64::from(self.window_days.max(2));
        let days: Vec<String> = (0..span)
            .rev()
            .map(|back| day_key(local_day(-back)))
            .collect();
        let peak = days
            .iter()
            .map(|day| {
                daily
                    .get(day)
                    .map_or(0., |kinds| kinds.values().map(value_of).sum())
            })
            .fold(0., f64::max);
        let bars = div()
            .absolute()
            .inset_0()
            .flex()
            .items_end()
            .gap(px(2.))
            .children(days.iter().map(|day| {
                let kinds = daily.get(day).cloned().unwrap_or_default();
                div().flex().flex_col_reverse().flex_1().h_full().children(
                    kinds
                        .iter()
                        .filter(|(_, t)| value_of(t) > 0.)
                        .map(|(kind, t)| {
                            div()
                                .w_full()
                                .h(gpui_kit::relative(if peak > 0. {
                                    (value_of(t) / peak) as f32
                                } else {
                                    0.
                                }))
                                .bg(provider_color(kind, theme))
                        }),
                )
            }));
        let first = days.first().map(|day| day_label(day)).unwrap_or_default();
        let middle = days
            .get(days.len() / 2)
            .map(|day| day_label(day))
            .unwrap_or_default();
        let last = days.last().map(|day| day_label(day)).unwrap_or_default();
        let tick = |text: String| {
            div()
                .text_size(px(10.))
                .line_height(px(14.))
                .text_color(muted)
                .child(text.to_uppercase())
        };
        let chart = div()
            .flex()
            .flex_col()
            .gap_3()
            .flex_1()
            .min_w_0()
            .child(
                div()
                    .text_sm()
                    .line_height(px(20.))
                    .font_weight(FontWeight::MEDIUM)
                    .child(if cost {
                        "Daily cost"
                    } else {
                        "Daily processed tokens"
                    }),
            )
            .child(
                div()
                    .flex()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .justify_end()
                            .w(px(56.))
                            .h(px(224.))
                            .items_end()
                            .child(
                                tick(if peak > 0. {
                                    if cost {
                                        format_usd(peak)
                                    } else {
                                        format_tokens(peak)
                                    }
                                } else {
                                    "0".into()
                                })
                                .mb(px(-7.)),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .child(
                                div()
                                    .relative()
                                    .h(px(224.))
                                    .border_b_1()
                                    .border_color(fade(theme.border, 0.8))
                                    .child(bars),
                            )
                            .child(
                                div()
                                    .flex()
                                    .justify_between()
                                    .pt(px(4.))
                                    .child(tick(first))
                                    .child(tick(middle))
                                    .child(tick(last)),
                            ),
                    ),
            );
        let metric = |label: &'static str, value: String| {
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .flex_1()
                .child(
                    div()
                        .text_xs()
                        .line_height(px(16.))
                        .text_color(muted)
                        .child(label),
                )
                .child(
                    div()
                        .text_base()
                        .line_height(px(24.))
                        .font_weight(FontWeight::MEDIUM)
                        .child(value),
                )
        };
        let heading = |text: &'static str| {
            div()
                .text_sm()
                .line_height(px(20.))
                .font_weight(FontWeight::MEDIUM)
                .child(text)
        };
        let th = |text: &'static str| {
            div()
                .py_2()
                .text_xs()
                .line_height(px(16.))
                .text_color(muted)
                .child(text)
        };
        let rule = fade(theme.border, 0.5);
        let mut table = div().flex().flex_col();
        if self.by_day {
            table = table.child(
                div()
                    .flex()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(th("Day").pl_2().flex_1())
                    .child(th("Total").pl_4().w(px(120.)).flex().justify_end())
                    .child(th("Tokens").pl_4().pr_2().w(px(120.)).flex().justify_end()),
            );
            let rows: Vec<_> = daily.iter().rev().collect();
            if rows.is_empty() {
                table = table.child(empty_row(muted));
            }
            for (day, kinds) in rows {
                let mut sum = Totals::default();
                for t in kinds.values() {
                    sum.cost += t.cost;
                    sum.tokens += t.tokens;
                }
                table = table.child(
                    div()
                        .flex()
                        .py_2()
                        .border_b_1()
                        .border_color(rule)
                        .text_sm()
                        .line_height(px(20.))
                        .child(div().pl_2().flex_1().child(day_label(day)))
                        .child(
                            div()
                                .pl_4()
                                .w(px(120.))
                                .flex()
                                .justify_end()
                                .child(format_usd(sum.cost)),
                        )
                        .child(
                            div()
                                .pl_4()
                                .pr_2()
                                .w(px(120.))
                                .flex()
                                .justify_end()
                                .text_color(muted)
                                .child(format_tokens(sum.tokens)),
                        ),
                );
            }
        } else {
            table = table.child(
                div()
                    .flex()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(th("#").pl_2().pr_3().w(px(28.)))
                    .child(th("Model").flex_1())
                    .child(th("Cost").pl_6().flex().justify_end())
                    .child(th("Share").pl_6().flex().justify_end())
                    .child(th("Tokens").pl_6().pr_2().flex().justify_end()),
            );
            let mut ranked: Vec<_> = models.iter().collect();
            ranked.sort_by(|a, b| value_of(b.1).total_cmp(&value_of(a.1)));
            let model_peak = ranked.first().map_or(0., |(_, t)| value_of(t));
            let whole = value_of(&totals);
            if ranked.is_empty() {
                table = table.child(empty_row(muted));
            }
            for (index, ((kind, model), t)) in ranked.into_iter().enumerate() {
                let value = value_of(t);
                let share = if whole > 0. {
                    format!("{:.0}%", value / whole * 100.)
                } else {
                    String::new()
                };
                table = table.child(
                    div()
                        .flex()
                        .items_center()
                        .py(px(10.))
                        .border_b_1()
                        .border_color(rule)
                        .text_sm()
                        .line_height(px(20.))
                        .text_color(muted)
                        .child(
                            div()
                                .pl_2()
                                .pr_3()
                                .w(px(28.))
                                .text_xs()
                                .child((index + 1).to_string()),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .flex_1()
                                .min_w_0()
                                .child(div().text_color(theme.foreground).child(model.clone()))
                                .when(value > 0. && model_peak > 0., |cell| {
                                    cell.child(
                                        div().mt(px(6.)).h(px(2.)).max_w(px(192.)).child(
                                            div()
                                                .h_full()
                                                .rounded_full()
                                                .min_w(px(8.))
                                                .w(gpui_kit::relative((value / model_peak) as f32))
                                                .bg(provider_color(kind, theme)),
                                        ),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .pl_6()
                                .text_color(theme.foreground)
                                .child(format_usd(t.cost)),
                        )
                        .child(div().pl_6().child(share))
                        .child(div().pl_6().pr_2().child(format_tokens(t.tokens))),
                );
            }
        }
        let toggle = segmented(
            vec![
                (
                    "usage-by-model".into(),
                    "Model",
                    !self.by_day,
                    Box::new(cx.listener(|this, _, _, cx| {
                        this.by_day = false;
                        cx.notify();
                    })) as Click,
                ),
                (
                    "usage-by-day".into(),
                    "Day",
                    self.by_day,
                    Box::new(cx.listener(|this, _, _, cx| {
                        this.by_day = true;
                        cx.notify();
                    })) as Click,
                ),
            ],
            theme,
        );
        div()
            .flex()
            .flex_col()
            .gap_6()
            .when(summaries.is_empty() && !self.waiting.is_empty(), |body| {
                body.opacity(0.5)
            })
            .child(
                div()
                    .flex()
                    .gap_6()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .w(px(288.))
                            .flex_none()
                            .child(
                                div()
                                    .text_size(px(36.))
                                    .line_height(px(40.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(headline),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .line_height(px(16.))
                                    .text_color(muted)
                                    .child(subline),
                            ),
                    )
                    .child(chart),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(heading("Totals"))
                    .child(
                        div()
                            .flex()
                            .gap_6()
                            .py_1()
                            .child(metric("Processed tokens", format_tokens(totals.tokens)))
                            .child(metric("Cached input", format_tokens(totals.cached)))
                            .child(metric("Uncached input", format_tokens(totals.uncached)))
                            .child(metric("Output", format_tokens(totals.output)))
                            .child(metric("Cache savings", format_usd(totals.savings))),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(heading("Breakdown"))
                            .child(toggle),
                    )
                    .child(table),
            )
            .into_any_element()
    }
}

fn empty_row(muted: Hsla) -> gpui_kit::Div {
    div()
        .flex()
        .justify_center()
        .py_6()
        .text_sm()
        .line_height(px(20.))
        .text_color(muted)
        .child("No activity in this window.")
}

fn icon_button(
    id: &'static str,
    name: &'static str,
    size: f32,
    theme: &Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let hover = theme.accent;
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(28.))
        .rounded(px(8.))
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .child(icon(name, px(size), theme.muted_foreground))
}

/// `ToggleGroup variant="segmented"`: a 28px `bg-input/40` track, the pressed item lifted.
type Click = Box<dyn Fn(&gpui_kit::ClickEvent, &mut Window, &mut gpui_kit::App)>;

fn segmented(
    items: Vec<(SharedString, &'static str, bool, Click)>,
    theme: &Theme,
) -> gpui_kit::Div {
    let dark = theme.is_dark();
    let active = if dark {
        fade(theme.input, 0.72)
    } else {
        theme.background
    };
    let hover = theme.foreground;
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap(px(2.))
        .h(px(28.))
        .p(px(2.))
        .rounded(px(8.))
        .bg(fade(theme.input, 0.4))
        .children(items.into_iter().map(|(id, label, pressed, on_click)| {
            div()
                .id(id)
                .flex()
                .items_center()
                .h(px(24.))
                .px(px(10.))
                .rounded(px(6.))
                .text_sm()
                .line_height(px(20.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(if pressed {
                    theme.foreground
                } else {
                    theme.muted_foreground
                })
                .cursor_pointer()
                .when(pressed, |item| {
                    item.bg(active)
                        .when(!dark, |item| item.shadow(shadow_xs(theme)))
                })
                .when(!pressed, |item| {
                    item.hover(move |style| style.text_color(hover))
                })
                .child(label)
                .on_click(on_click)
        }))
}

impl Render for UsageView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let viewport = window.viewport_size();
        let inset = if viewport.width >= px(1024.) {
            px(40.)
        } else if viewport.width >= px(640.) {
            px(24.)
        } else {
            px(0.)
        };
        let shadow = crate::ui::css_shadow(gpui_kit::black().opacity(0.4), 25., 50., -12.);
        let header = self.header(&theme, cx);
        let body = self.body(&theme, cx);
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
                    .flex()
                    .flex_col()
                    .size_full()
                    .max_w(px(1280.))
                    .max_h(px(960.))
                    .overflow_hidden()
                    .rounded(if inset > px(0.) { px(16.) } else { px(0.) })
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
                    .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                        this.on_key(event, window, cx);
                    }))
                    .child(header)
                    .child(
                        div()
                            .id("usage-scroll")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .track_scroll(&self.scroll)
                            .child(div().px(px(71.)).pt(px(24.)).pb(px(40.)).child(body)),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_two_machines_read_counts_once() {
        let summary = |read_at: &str, host: &str, status: &str, tokens: i64| {
            json!({
                "contractVersion": 6, "readAt": read_at,
                "sources": [{
                    "status": status, "distinctSessions": 2,
                    "fingerprint": {
                        "hostId": host, "provider": "codex",
                        "resolvedHomePath": "/home/a/.codex", "volumeId": "1",
                    },
                }],
                "buckets": [{
                    "provider": "codex", "sourcePath": "/home/a/.codex",
                    "totals": {"outputTokens": tokens},
                }],
            })
        };
        let older = summary("2026-01-01T00:00:00Z", "a", "ok", 5);
        let newer = summary("2026-01-02T00:00:00Z", "a", "partial", 7);
        let other = summary("2026-01-02T00:00:00Z", "b", "ok", 11);
        let all = [("New", &newer), ("Old", &older), ("Other", &other)];
        let sum = merged(&all, &HashSet::new());
        let mut tokens: Vec<f64> = sum.buckets.iter().map(bucket_tokens).collect();
        tokens.sort_by(f64::total_cmp);
        assert_eq!((tokens, sum.sessions), (vec![5., 11.], 4));
        assert_eq!(sum.duplicates, ["New: /home/a/.codex"]);
        let none = merged(&[("Other", &other)], &["codex"].into());
        assert!(none.buckets.is_empty() && none.sessions == 0);
    }
}
