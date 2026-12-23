//! The page's top bar: what is counted, the period, the metric and the refresh button.

use std::collections::HashSet;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, ClickEvent, Context, Div, FontWeight, InteractiveElement, IntoElement,
    MouseButton, ParentElement, SharedString, Stateful, StatefulInteractiveElement, Styled, Window,
    deferred, div, px,
};
use t3_client::t3_protocol::shell::ServerKey;

use super::{
    Filter, METRICS, Metric, PROVIDERS, Phase, Report, UsageEvent, UsageView, WINDOWS, provider,
    provider_mark,
};
use crate::i18n::t;
use crate::keybindings;
use crate::menu;
use crate::prefs::dp;
use crate::settings::widgets::{fade, shadow_xs};
use crate::theme::Theme;
use crate::ui::{Tipped as _, icon};

type Click = Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

/// An item of [`segmented`]: its id, label and tooltip, whether it is pressed, and its press.
pub(super) type Segment = (SharedString, &'static str, Option<String>, bool, Click);

/// `ToggleGroup variant="segmented"`: a 28px `bg-input/40` track, the pressed item lifted.
pub(super) fn segmented(items: Vec<Segment>, theme: &Theme) -> Div {
    let dark = theme.is_dark();
    let active = if dark {
        fade(theme.input, 0.72)
    } else {
        theme.background
    };
    let hover = theme.foreground;
    let ring = crate::dialog::focus_ring(theme);
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap(dp(2.))
        .h(dp(28.))
        .p(dp(2.))
        .rounded(dp(8.))
        .bg(fade(theme.input, 0.4))
        .children(
            items
                .into_iter()
                .map(|(id, label, title, pressed, on_click)| {
                    div()
                        .id(id)
                        .flex()
                        .items_center()
                        .h(dp(24.))
                        .px(dp(10.))
                        .rounded(dp(6.))
                        .text_sm()
                        .line_height(dp(20.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if pressed {
                            theme.foreground
                        } else {
                            theme.muted_foreground
                        })
                        .cursor_pointer()
                        .tab_index(0)
                        .focus_visible({
                            let ring = ring.clone();
                            move |style| style.shadow(vec![ring])
                        })
                        .when(pressed, |item| {
                            item.bg(active)
                                .when(!dark, |item| item.shadow(shadow_xs(theme)))
                        })
                        .when(!pressed, |item| {
                            item.hover(move |style| style.text_color(hover))
                        })
                        .child(label)
                        .when_some(title, crate::ui::Tipped::tip)
                        .on_click(on_click)
                }),
        )
}

fn icon_button(
    id: &'static str,
    name: &'static str,
    size: f32,
    label: &'static str,
    theme: &Theme,
) -> Stateful<Div> {
    let hover = theme.accent;
    let ring = crate::dialog::focus_ring(theme);
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(dp(28.))
        .rounded(dp(8.))
        .cursor_pointer()
        .tab_index(0)
        .focus_visible(move |style| style.shadow(vec![ring]))
        .hover(move |style| style.bg(hover))
        .child(icon(name, dp(size), theme.muted_foreground))
        .tip(label)
}

/// `option.label (shortcut)`.
fn titled(label: &str, command: &str, keys: &'static str, cx: &App) -> String {
    match keybindings::shortcut(command, keys, cx) {
        Some(keys) => format!("{label} ({})", keybindings::label(&keys)),
        None => label.to_owned(),
    }
}

/// A closed list's button in the path.
struct Crumb {
    id: &'static str,
    filter: Filter,
    label: String,
    issue: bool,
    min_width: f32,
}

impl UsageView {
    pub(super) fn header(&self, wide: bool, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let muted = theme.muted_foreground;
        let slash = || div().flex_none().text_color(theme.icon_muted).child("/");
        let machines = self.machine_filter(theme, cx);
        let providers = self.provider_filter(theme, cx);
        let limits = self.metric == Metric::Limits;
        let refreshing = if limits {
            self.limits.refreshing()
        } else {
            !self.refreshing.is_empty()
        };
        let idle = !refreshing && (limits || self.can_read(cx));
        let refresh = icon_button(
            "usage-refresh",
            "refresh-cw",
            14.,
            if limits {
                t("Refresh limits")
            } else {
                t("Refresh usage")
            },
            theme,
        )
        .map(|button| {
            if idle {
                button.on_click(cx.listener(|this, _, _, cx| this.refresh(cx)))
            } else {
                button.opacity(0.64).cursor_default()
            }
        });
        let controls = if wide {
            let controls = div().flex().flex_none().items_center().gap_2();
            let periods = (!limits).then(|| self.periods(theme, cx));
            controls.children(periods).child(self.metrics(theme, cx))
        } else {
            let controls = div().flex().flex_none().items_center().gap_1();
            let period = (!limits).then(|| self.choice(Filter::Period, theme, cx));
            let metric = self.choice(Filter::Metric, theme, cx);
            controls.children(period).child(metric)
        };
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap_1()
            .h(dp(48.))
            .pl(dp(20.))
            .pr(dp(8.))
            .border_b_1()
            .border_color(theme.border)
            .text_sm()
            .line_height(dp(20.))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .min_w_0()
                            .items_center()
                            .gap_3()
                            .child(
                                div()
                                    .flex_none()
                                    .text_color(muted)
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(t("Usage")),
                            )
                            .child(slash())
                            .child(machines)
                            .child(slash())
                            .child(providers),
                    )
                    .child(controls.child(refresh)),
            )
            .child(
                icon_button("usage-close", "x", 16., t("Close (Esc)"), theme)
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(UsageEvent::Close))),
            )
    }

    /// Whether any counted machine lets this app read its usage.
    pub(super) fn can_read(&self, cx: &Context<Self>) -> bool {
        (self.reports(cx).iter()).any(|report| self.counts(report.key) && !report.denied)
    }

    fn periods(&self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let items = WINDOWS.map(|(days, label, command, keys)| {
            let label = t(label);
            (
                command.into(),
                label,
                Some(titled(label, command, keys, cx)),
                self.days == days,
                Box::new(cx.listener(move |this, _, _, cx| this.select_window(days, cx))) as Click,
            )
        });
        segmented(items.into(), theme)
    }

    fn metrics(&self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let items = METRICS.map(|(metric, name, label, keys)| {
            let label = t(label);
            let command = format!("usage.{name}");
            let title = titled(label, &command, keys, cx);
            (
                command.into(),
                label,
                Some(title),
                self.metric == metric,
                Box::new(cx.listener(move |this, _, _, cx| this.select_metric(metric, cx)))
                    as Click,
            )
        });
        segmented(items.into(), theme)
    }

    /// The period's or the metric's ghost select in a narrow header.
    fn choice(&self, filter: Filter, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let period = filter == Filter::Period;
        let id = if period {
            "usage-period"
        } else {
            "usage-metric"
        };
        let current = if period {
            (WINDOWS.iter())
                .find(|(days, ..)| *days == self.days)
                .map(|(_, label, ..)| t(label))
        } else {
            (METRICS.iter())
                .find(|(metric, ..)| *metric == self.metric)
                .map(|(_, _, label, _)| t(label))
        };
        let rows = (self.filter == Some(filter)).then(|| {
            let choose = |label: &'static str, checked, theme: &Theme| {
                menu::checkbox((id, label.len()), checked, t(label), theme)
            };
            let mut rows: Vec<AnyElement> = Vec::new();
            if period {
                rows.extend(WINDOWS.map(|(days, label, ..)| {
                    choose(label, days == self.days, theme)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.filter = None;
                            this.select_window(days, cx);
                        }))
                        .into_any_element()
                }));
            } else {
                rows.extend(METRICS.map(|(metric, _, label, _)| {
                    choose(label, metric == self.metric, theme)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.filter = None;
                            this.select_metric(metric, cx);
                        }))
                        .into_any_element()
                }));
            }
            rows
        });
        let (hover, ink) = (theme.accent, theme.foreground);
        let trigger = div()
            .id(id)
            .flex()
            .items_center()
            .h(dp(28.))
            .gap_1()
            .pl(dp(8.))
            .pr(dp(4.))
            .rounded(dp(6.))
            .text_xs()
            .line_height(dp(16.))
            .text_color(theme.secondary_label)
            .when(self.filter == Some(filter), |trigger| {
                trigger.bg(hover).text_color(ink)
            })
            .hover(move |style| style.bg(hover).text_color(ink))
            .child(current.unwrap_or_default())
            .child(icon(
                "chevron-down",
                dp(14.),
                fade(theme.secondary_label, 0.7),
            ));
        let popup = rows.map(|rows| self.list(id, rows, true, theme, cx));
        self.opens(trigger, filter, cx).children(popup)
    }

    /// The button of a list, in the `relative` box its popup hangs from.
    fn opens(&self, trigger: Stateful<Div>, filter: Filter, cx: &mut Context<Self>) -> Div {
        let open = self.filter == Some(filter);
        let toggle = move |this: &mut Self, cx: &mut Context<Self>| {
            this.filter = None;
            if !open {
                let listed = this.session.read(cx).listed_machines();
                this.listed = listed.iter().map(|machine| machine.key).collect();
                this.filter = Some(filter);
            }
            cx.notify();
        };
        div().relative().min_w_0().child(
            trigger
                .cursor_pointer()
                .tab_index(0)
                // On press, as the press also closes the open list from outside it.
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| toggle(this, cx)),
                )
                .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                    if matches!(event, ClickEvent::Keyboard(_)) {
                        toggle(this, cx);
                    }
                })),
        )
    }

    fn list(
        &self,
        id: &'static str,
        rows: Vec<AnyElement>,
        end: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        deferred(
            div()
                .absolute()
                .top(dp(if end { 32. } else { 24. }))
                .map(|place| if end { place.right_0() } else { place.left_0() })
                .child(
                    menu::surface(theme)
                        .id((id, 1_usize))
                        .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                            this.filter = None;
                            cx.notify();
                        }))
                        .children(rows),
                ),
        )
        .with_priority(1)
        .into_any_element()
    }

    fn crumb(
        &self,
        crumb: Crumb,
        rows: Option<Vec<AnyElement>>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let Crumb {
            id,
            filter,
            label,
            issue,
            min_width,
        } = crumb;
        let ink = theme.muted_foreground;
        let ring = crate::ui::outline(theme);
        let open = rows.is_some();
        let trigger = div()
            .id(id)
            .group(id)
            .flex()
            .min_w_0()
            .items_center()
            .gap(dp(2.))
            .text_color(theme.foreground)
            .font_weight(FontWeight::MEDIUM)
            .hover(Styled::underline)
            .focus_visible(move |style| style.rounded(dp(2.)).shadow(vec![ring]))
            .child(div().min_w_0().truncate().child(label))
            .child(if issue {
                icon("circle-alert", dp(14.), theme.warning_foreground)
            } else {
                let rest = fade(ink, if open { 1. } else { 0.6 });
                icon("chevron-down", dp(14.), rest)
                    .group_hover(id, move |style| style.text_color(ink))
            });
        let popup = rows.map(|rows| self.list(id, rows, false, theme, cx));
        self.opens(trigger, filter, cx)
            .min_w(px(min_width))
            .children(popup)
    }

    fn machine_filter(&self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let machines = self.reports(cx);
        let counted: Vec<ServerKey> = (machines.iter().map(|report| report.key))
            .filter(|key| self.counts(*key))
            .collect();
        let issue = self.metric != Metric::Limits
            && (machines.iter().filter(|report| self.counts(report.key)))
                .any(|report| report.error.is_some() || report.newer.is_some());
        let label = match (&self.picked, &counted[..]) {
            (None, _) => t("All environments").to_owned(),
            (_, [only]) => (machines.iter())
                .find(|report| report.key == *only)
                .map(|report| report.label.clone())
                .unwrap_or_default(),
            (_, several) => tr!("{count} environments", count = several.len()),
        };
        let rows = (self.filter == Some(Filter::Machines))
            .then(|| self.machine_rows(&machines, &counted, theme, cx));
        let crumb = Crumb {
            id: "usage-machines",
            filter: Filter::Machines,
            label,
            issue,
            min_width: 40.,
        };
        self.crumb(crumb, rows, theme, cx)
    }

    fn machine_rows(
        &self,
        machines: &[Report],
        counted: &[ServerKey],
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let all = self.picked.is_none();
        let mut rows = vec![
            menu::checkbox("usage-all-machines", all, t("All environments"), theme)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.select_machines(all.then(HashSet::new), cx);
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
                status.child(report.status())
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
                .child(name.child(menu::Name(report.label.clone().into())))
                .children(status)
                .child(pin);
            let mut next: HashSet<ServerKey> = counted.iter().copied().collect();
            if !next.remove(&key) {
                next.insert(key);
            }
            rows.push(
                menu::checkbox(("usage-machine", index), self.counts(key), content, theme)
                    .group(group)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_machines((next.len() < total).then(|| next.clone()), cx);
                    }))
                    .into_any_element(),
            );
        }
        if self.metric != Metric::Limits {
            rows.extend(self.coverage(machines, theme));
        }
        rows.push(menu::separator(theme).into_any_element());
        rows.push(
            menu::row("usage-prices", theme)
                .child(menu::glyph("sliders-horizontal", theme.muted_foreground))
                .child(menu::Name(t("Model prices").into()))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.filter = None;
                    this.open_prices(None, window, cx);
                }))
                .into_any_element(),
        );
        rows
    }

    fn provider_filter(&self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let shown: Vec<&str> = (PROVIDERS.into_iter())
            .filter(|kind| !self.hidden.contains(*kind))
            .collect();
        let label = match shown[..] {
            [] => t("No providers").to_owned(),
            [only] => provider(only).0.to_owned(),
            _ if self.hidden.is_empty() => t("All providers").to_owned(),
            _ => tr!("{count} providers", count = shown.len()),
        };
        let rows = (self.filter == Some(Filter::Providers)).then(|| {
            let all = self.hidden.is_empty();
            let mut rows = vec![
                menu::checkbox("usage-all-providers", all, t("All providers"), theme)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let hidden = if all { &PROVIDERS[..] } else { &[] };
                        let hidden = hidden.iter().map(|kind| (*kind).to_owned()).collect();
                        this.select_hidden(hidden, cx);
                    }))
                    .into_any_element(),
                menu::separator(theme).into_any_element(),
            ];
            rows.extend(PROVIDERS.into_iter().enumerate().map(|(index, kind)| {
                let content = div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(provider_mark(kind, 14., theme))
                    .child(menu::Name(provider(kind).0.into()));
                let id = ("usage-provider", index);
                menu::checkbox(id, !self.hidden.contains(kind), content, theme)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let mut hidden = this.hidden.clone();
                        if !hidden.remove(kind) {
                            hidden.insert(kind.to_owned());
                        }
                        this.select_hidden(hidden, cx);
                    }))
                    .into_any_element()
            }));
            rows
        });
        let crumb = Crumb {
            id: "usage-providers",
            filter: Filter::Providers,
            label,
            issue: false,
            min_width: 40.,
        };
        self.crumb(crumb, rows, theme, cx)
    }

    /// What the totals leave out (`UsageCoverageNotice`).
    fn coverage(&self, machines: &[Report], theme: &Theme) -> Vec<AnyElement> {
        let counted = || machines.iter().filter(|report| self.counts(report.key));
        let mut lines: Vec<String> = counted()
            .filter_map(|report| Some(format!("{}: {}", report.label, report.error?)))
            .collect();
        lines.extend(counted().filter_map(|Report { label, newer, .. }| {
            Some(if (*newer)? {
                tr!("This client is older than the server on {environment}; its usage is excluded from totals.", environment = label)
            } else {
                tr!("{environment} runs an older server version and is excluded from totals.", environment = label)
            })
        }));
        let duplicates = (self.shown.as_ref()).map_or(&[][..], |shown| &shown.usage.duplicates[..]);
        if !duplicates.is_empty() {
            lines.push(tr!(
                "Counted once across environments sharing a transcript directory: {sources}",
                sources = duplicates.join(", ")
            ));
        }
        let note = || {
            div()
                .p_2()
                .max_w(dp(384.))
                .text_xs()
                .line_height(dp(16.))
                .text_color(theme.muted_foreground)
        };
        let answered =
            counted().any(|report| !matches!(report.phase, Phase::Loading | Phase::Inactive));
        let partial = answered && counted().any(|report| matches!(report.phase, Phase::Loading));
        let partial = partial.then(|| {
            note()
                .child(t("Totals are partial while selected environments scan."))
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
}
