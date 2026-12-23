//! The card's bars: the context window (`ThreadDetailsUsage.tsx`) and what the machine has left
//! (`ThreadDetailsMachineLoad.tsx`).

use std::time::Duration;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Context, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, Task, Window, div, px, relative,
};
use serde_json::{Value, json};
use t3_client::store::ThreadDetail;
use t3_client::t3_protocol::common::RunStatus;
use t3_client::t3_protocol::shell::ServerKey;

use super::ThreadDetails;
use super::rows::hover_fill;
use crate::i18n::t;
use crate::prefs::dp;
use crate::session::machine::Machine;
use crate::settings::pages::diagnostics::bytes;
use crate::theme::Theme;
use crate::ui::{Tipped, text_width};

/// `staleTimeMs` and `refreshIntervalMs` of `liveHostResources`.
const REFRESH: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Tone {
    Plain,
    Warning,
    Error,
}

impl Tone {
    fn of_pressure(level: &Value) -> Self {
        match level.as_str() {
            Some("severe") => Self::Error,
            Some("elevated") => Self::Warning,
            _ => Self::Plain,
        }
    }

    fn ink(self, plain: Hsla, theme: &Theme) -> Hsla {
        match self {
            Self::Plain => plain,
            Self::Warning => theme.warning_foreground,
            Self::Error => theme.error_foreground,
        }
    }
}

/// `UsageRow`: a label, a bar and what it stands for.
pub(super) struct Gauge {
    pub label: gpui_kit::SharedString,
    /// From 0 to 100; without it the value takes the bar's place.
    pub fill: Option<f32>,
    pub tone: Tone,
    /// A marker on the bar.
    pub tick: Option<f32>,
    pub value: String,
    /// The tooltip: its first line, and the quieter ones under it.
    pub headline: String,
    pub details: Vec<String>,
    /// A limit: its bar is as dark as text, and the row opens the usage page.
    pub opens_usage: bool,
}

pub(super) type OpenUsage = std::rc::Rc<dyn Fn(&(), &mut Window, &mut App)>;

pub(super) fn rows(
    gauges: Vec<Gauge>,
    theme: &Theme,
    window: &Window,
    open_usage: Option<OpenUsage>,
) -> AnyElement {
    let widest = |text: fn(&Gauge) -> &str| {
        (gauges.iter())
            .map(|gauge| text_width(text(gauge), dp(12.), window))
            .fold(px(0.), gpui_kit::Pixels::max)
    };
    let labels = widest(|gauge| &gauge.label).min(dp(112.)) + px(1.);
    // Medium weight runs a little wider than what is measured.
    let values = widest(|gauge| &gauge.value) * 1.04 + px(1.);
    let fill = hover_fill(theme);
    div()
        .text_xs()
        .children(gauges.into_iter().enumerate().map(|(index, mut gauge)| {
            let group = gpui_kit::SharedString::from(format!("gauge-{index}"));
            if gauge.opens_usage {
                gauge.details.push(t("Open usage").into());
            }
            let ink = theme.foreground;
            let track = theme
                .muted_foreground
                .opacity(if theme.is_dark() { 0.2 } else { 0.3 });
            let color = match gauge.tone {
                Tone::Plain if gauge.opens_usage => theme.foreground.opacity(0.8),
                Tone::Plain => theme.muted_foreground,
                Tone::Warning => theme.warning,
                Tone::Error => theme.destructive,
            };
            let bar = gauge.fill.map(|percent| {
                div()
                    .relative()
                    .flex_1()
                    .h(dp(3.))
                    .rounded_full()
                    .bg(track)
                    .when(percent > 0., |bar| {
                        bar.child(
                            div()
                                .absolute()
                                .top_0()
                                .bottom_0()
                                .left_0()
                                .w(relative(percent / 100.))
                                .min_w(dp(6.))
                                .rounded_full()
                                .bg(color),
                        )
                    })
                    .children(gauge.tick.map(|at| {
                        div()
                            .absolute()
                            .top(dp(-3.))
                            .left(relative(at / 100.))
                            .w(px(1.))
                            .h(dp(9.))
                            .bg(theme.foreground.opacity(0.75))
                    }))
            });
            let plain = if gauge.fill.is_some() {
                theme.foreground.opacity(0.8)
            } else {
                theme.muted_foreground
            };
            let value = div()
                .flex_none()
                .when(gauge.fill.is_some(), |value| value.w(values))
                .when(gauge.fill.is_none(), Styled::flex_1)
                .text_right()
                .font_weight(FontWeight::MEDIUM)
                .text_color(gauge.tone.ink(plain, theme))
                .child(gauge.value);
            div()
                .id(index)
                .flex()
                .items_center()
                .gap_3()
                .h(dp(24.))
                .px(dp(10.))
                .rounded(crate::theme::radius())
                .hover(move |style| style.bg(fill))
                .child(
                    div()
                        .flex_none()
                        .w(labels)
                        .truncate()
                        .text_color(theme.muted_foreground)
                        .when(gauge.opens_usage, |label| {
                            label.group_hover(group.clone(), move |style| style.text_color(ink))
                        })
                        .child(gauge.label),
                )
                .children(bar)
                .child(value)
                .group(group)
                .when_some(
                    open_usage.clone().filter(|_| gauge.opens_usage),
                    |row, open| {
                        row.cursor_pointer()
                            .on_click(move |_, window, cx| open(&(), window, cx))
                    },
                )
                // Rows sit 8px inside the card; the tooltip clears its edge.
                .tip_left(16., gauge.headline, gauge.details)
        }))
        .into_any_element()
}

/// `HostResourcesSnapshot` of the machine it was read from.
pub(super) struct Load {
    machine: ServerKey,
    sample: Option<Value>,
    /// The next frame that still shows the block asks again.
    due: bool,
    _refresh: Task<()>,
}

fn percent(part: f64, whole: f64) -> f32 {
    if whole > 0. {
        (part / whole * 100.).clamp(0., 100.).round() as f32
    } else {
        0.
    }
}

impl ThreadDetails {
    /// Reads the machine's load, and again every [`REFRESH`] while the card shows it.
    fn follow_load(&mut self, cx: &mut Context<Self>) {
        let machine = self.session.read(cx).key;
        if let Some(load) = &self.load
            && load.machine == machine
            && !load.due
        {
            return;
        }
        let refresh = cx.spawn(async move |this, cx| {
            let answer = this.update(cx, |this, cx| {
                let session = this.session.read(cx);
                session.call_on(machine, "server.getHostResources", json!({}))
            });
            let Ok(answer) = answer else { return };
            if let Ok(sample) = answer.await {
                let _ = this.update(cx, |this, cx| {
                    if let Some(load) = &mut this.load {
                        load.sample = Some(sample);
                        cx.notify();
                    }
                });
            }
            cx.background_executor().timer(REFRESH).await;
            let _ = this.update(cx, |this, cx| {
                if let Some(load) = &mut this.load {
                    load.due = true;
                    cx.notify();
                }
            });
        });
        self.load = Some(Load {
            machine,
            sample: self
                .load
                .take()
                .and_then(|load| (load.machine == machine).then_some(load.sample).flatten()),
            due: false,
            _refresh: refresh,
        });
    }

    pub(super) fn machine_load(
        &mut self,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.session.read(cx).is_connected() {
            self.load = None;
            return None;
        }
        self.follow_load(cx);
        let sample = self.load.as_ref()?.sample.as_ref()?;
        Some(rows(
            load_gauges(sample, self.session.read(cx)),
            theme,
            window,
            None,
        ))
    }

    pub(super) fn context(
        &self,
        theme: &Theme,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let thread = self.session.read(cx).thread.read(cx);
        let usage = context_usage(thread.detail.as_ref()?)?;
        Some(rows(vec![usage.gauge()], theme, window, None))
    }
}

fn load_gauges(sample: &Value, machine: &Machine) -> Vec<Gauge> {
    let number = |name: &str| sample[name].as_f64();
    let pressure = &machine.server_config["hostPressure"];
    let worst = [&pressure["cpu"], &pressure["io"]]
        .map(Tone::of_pressure)
        .into_iter()
        .fold(Tone::Plain, |worst, tone| match (worst, tone) {
            (Tone::Error, _) | (_, Tone::Plain) => worst,
            _ => tone,
        });
    let cpus = number("cpuCount").unwrap_or_default() as i64;
    let load = number("cpuUtilization").map(|part| percent(part, 1.));
    let mut gauges = vec![Gauge {
        label: t("CPU").into(),
        fill: load,
        tone: worst,
        tick: None,
        value: load.map_or(t("Unavailable").into(), |load| format!("{load}%")),
        headline: if worst == Tone::Plain {
            format!("{cpus} CPU{}", if cpus == 1 { "" } else { "s" })
        } else {
            t("Work waits for a free CPU or for the disk, so agents run slowly.").into()
        },
        details: Vec::new(),
        opens_usage: false,
    }];
    let total = number("totalMemoryBytes").unwrap_or_default();
    let available = number("availableMemoryBytes").unwrap_or_default();
    let tone = Tone::of_pressure(&pressure["memory"]);
    gauges.push(Gauge {
        label: t("Memory").into(),
        fill: (total > 0.).then(|| percent(total - available, total)),
        tone,
        tick: None,
        value: format!("{} / {}", bytes(total - available), bytes(total)),
        headline: if tone == Tone::Plain {
            tr!("{available} available", available = bytes(available))
        } else {
            t("Agents keep waiting while the system frees up memory.").into()
        },
        details: Vec::new(),
        opens_usage: false,
    });
    gauges.extend(disk_gauge(sample, pressure));
    gauges
}

#[derive(Clone)]
struct Disk {
    name: String,
    free: f64,
    total: f64,
}

impl Disk {
    fn read(disk: &Value) -> Option<Self> {
        let total = disk["totalBytes"].as_f64().filter(|total| *total > 0.)?;
        let mount = disk["mount"].as_str().unwrap_or_default();
        Some(Self {
            name: disk["label"].as_str().unwrap_or(mount).to_owned(),
            free: disk["freeBytes"]
                .as_f64()
                .unwrap_or_default()
                .clamp(0., total),
            total,
        })
    }

    fn used(&self) -> f64 {
        self.total - self.free
    }
}

/// `summarizeHostStorage` and `DiskTooltip`: the volume T3 writes to, else all of them.
fn disk_gauge(sample: &Value, pressure: &Value) -> Option<Gauge> {
    let disks: Vec<Disk> = (sample["disks"].as_array().into_iter().flatten())
        .filter_map(Disk::read)
        .collect();
    let all = Disk {
        name: String::new(),
        free: disks.iter().map(|disk| disk.free).sum(),
        total: disks.iter().map(|disk| disk.total).sum(),
    };
    let own = Disk::read(&json!({
        "totalBytes": sample["diskTotalBytes"],
        "freeBytes": sample["diskFreeBytes"],
    }));
    let reported = pressure["diskFreeBytes"].as_f64();
    let warned = match &own {
        Some(own) => Some(reported.map_or(own.free, |free| free.min(own.free))),
        None => reported,
    };
    let from_disks = own.is_none();
    let shown = own.or_else(|| (all.total > 0.).then(|| all.clone()))?;
    let same = |disk: &Disk| from_disks || (disk.total == shown.total && disk.free == shown.free);
    let mut lines = Vec::new();
    let tone = Tone::of_pressure(&pressure["disk"]);

    match tone {
        Tone::Error => {
            lines.push(match warned {
                Some(free) => tr!("Almost out of disk space · {free} free", free = bytes(free)),
                None => t("Almost out of disk space").to_owned(),
            });
            lines.push(
                t("Agents fail once the disk is full. Free space or remove unused worktrees.")
                    .into(),
            );
        }
        Tone::Warning => lines.push(match warned {
            Some(free) => tr!(
                "Running low on disk space · {free} free",
                free = bytes(free)
            ),
            None => t("Running low on disk space").to_owned(),
        }),
        Tone::Plain => {}
    }
    let used = percent(all.used(), all.total);
    match disks.as_slice() {
        [disk] if same(disk) => {
            lines.push(tr!(
                "{free} free of {total}",
                free = bytes(disk.free),
                total = bytes(disk.total)
            ));
            lines.push(tr!(
                "{percent}% used · 1 disk · {name}",
                percent = used,
                name = disk.name
            ));
        }
        [_, _, ..] => {
            lines.push(tr!(
                "{free} free across {count} disks",
                free = bytes(all.free),
                count = disks.len()
            ));
            lines.push(tr!(
                "{used} / {total} used ({percent}%)",
                used = bytes(all.used()),
                total = bytes(all.total),
                percent = used
            ));
        }
        _ => {
            lines.push(tr!(
                "{free} free of {total}",
                free = bytes(shown.free),
                total = bytes(shown.total)
            ));
            lines.push(tr!(
                "{used}% used",
                used = percent(shown.used(), shown.total)
            ));
        }
    }
    if !matches!(disks.as_slice(), [] | [_]) || matches!(disks.as_slice(), [disk] if !same(disk)) {
        lines.extend(disks.iter().map(|disk| {
            format!(
                "{}  {} / {}  {}%",
                disk.name,
                bytes(disk.used()),
                bytes(disk.total),
                percent(disk.used(), disk.total)
            )
        }));
    }
    let headline = lines.remove(0);
    Some(Gauge {
        label: t("Disk").into(),
        fill: Some(percent(shown.used(), shown.total)),
        tone,
        tick: None,
        value: format!("{} / {}", bytes(shown.used()), bytes(shown.total)),
        headline,
        details: lines,
        opens_usage: false,
    })
}

/// `ContextWindowSnapshot`, as far as the card shows it.
pub struct ContextUsage {
    pub used: f64,
    pub updated_at: Option<String>,
    /// How long the provider keeps the conversation cached, in milliseconds.
    pub cache_ttl: Option<f64>,
    max: Option<f64>,
    input: Option<f64>,
    cached: Option<f64>,
    output: Option<f64>,
    compacts_at: Option<f64>,
}

/// `deriveLatestContextWindowSnapshot`: the newest report of the thread's own provider
/// conversation, unless it compacted its context since.
pub fn context_usage(detail: &ThreadDetail) -> Option<ContextUsage> {
    let active = detail.thread.active_provider_thread_id.as_deref();
    let ours = |id: &Value| active.is_none() || id.as_str() == active;
    let rewound: Vec<&str> = (detail.runs.iter())
        .filter(|run| run.status == RunStatus::RolledBack)
        .map(|run| run.id.as_str())
        .collect();
    let dropped = |attempt: &Value| {
        !rewound.is_empty()
            && detail.attempts.iter().any(|held| {
                held["id"] == *attempt
                    && (held["runId"].as_str()).is_some_and(|run| rewound.contains(&run))
            })
    };
    let live = (detail.provider_turns.iter())
        .filter(|turn| turn["tokenUsage"].is_object() && ours(&turn["providerThreadId"]))
        .filter(|turn| !dropped(&turn["runAttemptId"]))
        .map(|turn| &turn["tokenUsage"])
        .max_by_key(|usage| usage["updatedAt"].as_str().unwrap_or_default());
    let provider = (detail.provider_threads.iter())
        .find(|thread| active.is_some() && thread["id"].as_str() == active)
        .filter(|thread| thread["contextUsage"].is_object());
    let usage = live.or_else(|| provider.map(|thread| &thread["contextUsage"]));
    let reported = live
        .map(|usage| &usage["updatedAt"])
        .or_else(|| provider.map(|thread| &thread["updatedAt"]))
        .and_then(Value::as_str);
    let max = usage
        .and_then(|usage| usage["maxTokens"].as_f64())
        .filter(|max| *max > 0.);
    let compacted = (detail.rows.iter().rev())
        .filter(|row| row.item.body.type_name() == "compaction")
        .filter_map(|row| serde_json::to_value(&row.item).ok())
        .find(|item| {
            let thread = &item["providerThreadId"];
            item["status"] == "completed" && (thread.is_null() || ours(thread))
        });
    if let Some(item) = compacted {
        let at = item["completedAt"].as_str().or(item["updatedAt"].as_str());
        if reported.is_none_or(|reported| at.is_some_and(|at| at > reported)) {
            return Some(ContextUsage {
                used: item["afterTokenCount"].as_f64()?,
                updated_at: at.map(str::to_owned),
                cache_ttl: None,
                max,
                input: None,
                cached: None,
                output: None,
                compacts_at: None,
            });
        }
    }
    let usage = usage?;
    let number = |name: &str| usage[name].as_f64();
    Some(ContextUsage {
        used: number("usedTokens")?.max(0.),
        updated_at: reported.map(str::to_owned),
        cache_ttl: number("promptCacheTtlMs").filter(|_| live.is_some()),
        max,
        input: number("inputTokens"),
        cached: number("cachedInputTokens").filter(|cached| *cached > 0.),
        output: number("outputTokens"),
        compacts_at: number("autoCompactThreshold").filter(|at| *at > 0.),
    })
}

/// `formatContextWindowTokens`.
pub fn tokens(value: f64) -> String {
    let tenths = |value: f64| {
        let text = format!("{value:.1}");
        text.strip_suffix(".0").map_or(text.clone(), str::to_owned)
    };
    if value < 1_000. {
        format!("{}", value.round())
    } else if value < 10_000. {
        format!("{}k", tenths((value / 100.).round() / 10.))
    } else if value < 999_500. {
        format!("{}k", (value / 1_000.).round())
    } else {
        format!("{}m", tenths((value / 100_000.).round() / 10.))
    }
}

/// `toLocaleString`.
fn grouped(value: f64) -> String {
    let digits = format!("{}", value.round() as i64);
    let mut text = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

impl ContextUsage {
    fn gauge(&self) -> Gauge {
        let used = self.max.map(|max| percent(self.used, max));
        let mut details = Vec::new();
        if let Some(max) = self.max {
            details.push(tr!(
                "{used} of {max} tokens",
                used = grouped(self.used),
                max = grouped(max)
            ));
        }
        if let Some(input) = self.input {
            details.push(match self.cached {
                Some(cached) => tr!(
                    "Input: {tokens}, {cached} cached",
                    tokens = grouped(input),
                    cached = grouped(cached)
                ),
                None => tr!("Input: {tokens}", tokens = grouped(input)),
            });
        }
        details.extend(
            self.output
                .map(|output| tr!("Output: {tokens}", tokens = grouped(output))),
        );
        details.extend(self.compacts_at.map(|at| {
            tr!(
                "Compacts automatically at about {tokens} tokens.",
                tokens = grouped(at)
            )
        }));
        Gauge {
            label: t("Context").into(),
            fill: used,
            tone: match used {
                Some(used) if used >= 90. => Tone::Error,
                Some(used) if used >= 80. => Tone::Warning,
                _ => Tone::Plain,
            },
            tick: (self.max.zip(self.compacts_at))
                .filter(|(max, at)| at < max)
                .map(|(max, at)| (at / max * 100.) as f32),
            value: match self.max {
                Some(max) => format!("{} / {}", tokens(self.used), tokens(max)),
                None => tokens(self.used),
            },
            headline: match used {
                Some(used) => tr!("Context: {used}% used", used),
                None => tr!(
                    "Context: {usedTokens} tokens used",
                    usedTokens = tokens(self.used)
                ),
            },
            details,
            opens_usage: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_counts_shorten_like_the_web() {
        let shown = [950., 1_000., 9_940., 9_990., 199_600., 999_600., 1_250_000.].map(tokens);
        assert_eq!(shown, ["950", "1k", "9.9k", "10k", "200k", "1m", "1.3m"]);
        assert_eq!(grouped(1_234_567.), "1,234,567");
        assert_eq!(grouped(200.), "200");
    }
}
