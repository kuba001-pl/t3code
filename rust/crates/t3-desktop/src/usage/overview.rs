//! The Cost and Tokens views (`UsageOverview`, `UsageShareBar.tsx`, `UsageModelDialog.tsx`).

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Div, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, Window, div, px, relative,
};

use super::chart::Chart;
use super::header::segmented;
use super::merge::{Model, Period, Sum, Tokens, Usage, source_messages};
use super::{
    Loading, Metric, PROVIDERS, Range, UsageView, format, heading, provider, provider_color,
    provider_mark, tabular,
};
use crate::dialog;
use crate::i18n::t;
use crate::prefs::dp;
use crate::theme::Theme;
use crate::theme_palette::mix_oklab;
use crate::ui::{Tipped as _, icon, text_width};

const LG: f32 = 1024.;
const MD: f32 = 768.;

/// `ShareSegment`: its name, value and colour.
type Segment = (&'static str, f64, Hsla);

fn ink(percent: f64, theme: &Theme) -> Hsla {
    mix_oklab(theme.foreground, theme.background, percent / 100.)
}

fn cost_types([input, read, write, output, other]: [f64; 5], theme: &Theme) -> Vec<Segment> {
    vec![
        (t("Input"), input, ink(60., theme)),
        (t("Cache read"), read, ink(30., theme)),
        (t("Cache write"), write, ink(72., theme)),
        (t("Output"), output, ink(100., theme)),
        (
            t("Other"),
            if other >= 0.005 { other } else { 0. },
            ink(44., theme),
        ),
    ]
}

fn token_types(tokens: Tokens, theme: &Theme) -> Vec<Segment> {
    vec![
        (t("Input"), tokens.input, ink(60., theme)),
        (t("Cache read"), tokens.cached, ink(30., theme)),
        (t("Cache write"), tokens.written, ink(72., theme)),
        (t("Output"), tokens.output, ink(100., theme)),
    ]
}

/// `UsageShareBar`.
fn share_bar(
    label: &'static str,
    segments: Vec<Segment>,
    text: fn(f64) -> String,
    aside: Option<Div>,
    theme: &Theme,
) -> Option<Div> {
    let shown: Vec<Segment> = (segments.into_iter())
        .filter(|(_, value, _)| *value > 0.)
        .collect();
    let total: f64 = shown.iter().map(|(_, value, _)| value).sum();
    if total <= 0. {
        return None;
    }
    let last = shown.len() - 1;
    let parts = shown
        .iter()
        .enumerate()
        .map(|(index, (name, value, color))| {
            let share = value / total;
            let mut part = div()
                .id((label, index))
                .h_full()
                .min_w_1()
                .flex_basis(px(0.))
                .rounded(dp(2.))
                .when(index == 0, |part| part.rounded_l(dp(4.)))
                .when(index == last, |part| part.rounded_r(dp(4.)))
                .bg(*color)
                .tip(format!(
                    "{name} · {} · {}",
                    text(*value),
                    format::percent(share)
                ));
            part.style().flex_grow = Some((share * 100.) as f32);
            part
        });
    let legend = shown.iter().map(|(name, value, color)| {
        div()
            .flex()
            .items_center()
            .gap(dp(6.))
            .child(div().size_2().rounded(dp(2.)).bg(*color))
            .child(div().text_color(theme.muted_foreground).child(*name))
            .child(
                tabular(div())
                    .text_color(theme.foreground)
                    .child(text(*value)),
            )
    });
    let head = div()
        .flex()
        .items_baseline()
        .justify_between()
        .gap_3()
        .child(heading(label))
        .children(aside);
    Some(
        div()
            .flex()
            .flex_col()
            .min_w_0()
            .gap(dp(10.))
            .child(head)
            .child(div().flex().h_2().gap(dp(2.)).children(parts))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_x_4()
                    .gap_y_1()
                    .text_xs()
                    .line_height(dp(16.))
                    .children(legend),
            ),
    )
}

/// `Cost by speed`, where any use was fast.
fn speed_bar(usage: &Usage, theme: &Theme) -> Option<Div> {
    let [standard, fast, ultrafast] = usage.cost_by_speed;
    if fast + ultrafast <= 0. {
        return None;
    }
    let segments = vec![
        (t("Standard"), standard, ink(34., theme)),
        (t("Fast"), fast, ink(66., theme)),
        (t("Ultrafast"), ultrafast, ink(100., theme)),
    ];
    let premium = div()
        .flex()
        .gap(dp(3.))
        .text_xs()
        .line_height(dp(16.))
        .text_color(theme.muted_foreground)
        .child(
            crate::i18n::around(tr_pieces!("Premium {}", _ = ""))[0]
                .trim_end()
                .to_owned(),
        )
        .child(
            tabular(div())
                .text_color(theme.foreground)
                .child(format::usd(usage.speed_premium)),
        );
    share_bar(
        t("Cost by speed"),
        segments,
        format::usd,
        Some(premium),
        theme,
    )
}

/// `columns` equal columns, `gap` apart, over as many rows as it takes.
fn grid(cells: Vec<AnyElement>, columns: usize, gap: (f32, f32)) -> Div {
    let mut rows: Vec<Vec<AnyElement>> = Vec::new();
    for cell in cells {
        match rows.last_mut().filter(|row| row.len() < columns) {
            Some(row) => row.push(cell),
            None => rows.push(vec![cell]),
        }
    }
    let rows = rows.into_iter().map(|row| {
        let empty = columns - row.len();
        let cell = || div().flex_1().flex_basis(px(0.)).min_w_0();
        div()
            .flex()
            .gap(px(gap.0))
            .children(row.into_iter().map(|child| cell().child(child)))
            .children((0..empty).map(|_| cell()))
    });
    div().flex().flex_col().gap(px(gap.1)).children(rows)
}

fn counted(count: f64, one: &str) -> String {
    crate::i18n::counted_as(
        count.round() as usize,
        &format::count(count),
        &format!("{{n}} {one}"),
        &format!("{{n}} {one}s"),
    )
}

/// `figureClass`.
fn dimmed<E: Styled>(element: E, dim: bool) -> E {
    if dim { element.opacity(0.4) } else { element }
}

/// The widest of `texts` in `text-sm`, as a table column has it.
fn column<'a>(texts: impl Iterator<Item = &'a str>, window: &Window) -> f32 {
    texts
        .map(|text| f32::from(text_width(text, dp(14.), window)).ceil())
        .fold(0., f32::max)
}

impl UsageView {
    pub(super) fn overview(
        &self,
        width: f32,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(shown) = &self.shown else {
            return div().into_any_element();
        };
        let usage = &shown.usage;
        let cost = self.metric == Metric::Cost;
        let mut loading = self.loading(cx);
        // A quick read never dims the figures.
        if !self.dim {
            loading = Loading::default();
        }
        let viewport = f32::from(window.viewport_size().width);
        let active = active_providers(usage, &loading);
        let messages = source_messages(&shown.readings(), &self.hidden);
        let messages = messages.into_iter().map(|message| {
            div()
                .mb_4()
                .text_sm()
                .line_height(dp(20.))
                .text_color(theme.muted_foreground)
                .child(message)
        });
        let chart = Chart {
            id: "usage-chart",
            plot: self.plots[0].clone(),
            usage,
            range: &shown.range,
            kinds: &active,
            loading: &(active.iter())
                .filter(|kind| loading.holds(kind))
                .cloned()
                .collect::<Vec<_>>(),
            cost,
        }
        .render(self.hover.as_ref(), theme, window, cx);
        let title = match (shown.range.hourly(), cost) {
            (true, false) => t("Hourly processed tokens"),
            (true, true) => t("Hourly cost"),
            (false, false) => t("Daily processed tokens"),
            (false, true) => t("Daily cost"),
        };
        let chart = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .gap_3()
            .child(heading(title))
            .child(chart);
        let figures = figures(usage, &active, &loading, cost, theme);
        let head = if viewport >= LG {
            div()
                .flex()
                .gap_6()
                .child(figures.flex_none().w(dp(288.)))
                .child(chart)
        } else {
            div()
                .flex()
                .flex_col()
                .gap_6()
                .child(figures)
                .child(chart.flex_none())
        };
        let partial = loading.partial();
        let shares: Vec<AnyElement> = if cost {
            let types = cost_types(usage.cost_by_type, theme);
            let types = share_bar(t("Cost by type"), types, format::usd, None, theme);
            (types.into_iter().chain(speed_bar(usage, theme)))
                .map(IntoElement::into_any_element)
                .collect()
        } else {
            let types = token_types(usage.tokens, theme);
            (share_bar(t("Tokens by type"), types, format::tokens, None, theme).into_iter())
                .map(IntoElement::into_any_element)
                .collect()
        };
        let shares = (usage.sum.tokens > 0. && !shares.is_empty()).then(|| {
            let columns = if viewport >= LG { 2 } else { 1 };
            dimmed(grid(shares, columns, (48., 32.)), partial)
        });
        div()
            .flex()
            .flex_col()
            .gap_6()
            .children(messages)
            .child(head)
            .child(totals(usage, partial, viewport, theme))
            .children(shares)
            .child(self.breakdown(width, &active, &loading, (theme, window), cx))
            .into_any_element()
    }

    fn breakdown(
        &self,
        width: f32,
        active: &[String],
        loading: &Loading,
        (theme, window): (&Theme, &Window),
        cx: &mut Context<Self>,
    ) -> Div {
        let Some(shown) = &self.shown else {
            return div();
        };
        let period = if shown.range.hourly() {
            t("Hour")
        } else {
            t("Day")
        };
        let toggle = segmented(
            [
                ("usage-by-model", t("Model"), false),
                ("usage-by-time", period, true),
            ]
            .into_iter()
            .map(|(id, label, by_time)| {
                (
                    id.into(),
                    label,
                    None,
                    self.by_time == by_time,
                    Box::new(cx.listener(move |this, _, _, cx| {
                        this.by_time = by_time;
                        cx.notify();
                    })) as _,
                )
            })
            .collect(),
            theme,
        );
        let table = if self.by_time {
            time_table(
                &shown.usage,
                &shown.range,
                active,
                loading,
                width,
                (theme, window),
            )
        } else {
            self.model_table(&shown.usage, loading, (theme, window), cx)
        };
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(heading(t("Breakdown")))
                    .child(toggle),
            )
            .child(table)
    }

    fn model_table(
        &self,
        usage: &Usage,
        loading: &Loading,
        (theme, window): (&Theme, &Window),
        cx: &mut Context<Self>,
    ) -> Div {
        let cost = self.metric == Metric::Cost;
        let muted = theme.muted_foreground;
        let mut models: Vec<&Model> = usage.models.iter().collect();
        if !cost {
            models.sort_by(|a, b| {
                (b.sum.tokens.total_cmp(&a.sum.tokens)).then(b.sum.cost.total_cmp(&a.sum.cost))
            });
        }
        let peak = (models.iter())
            .map(|model| model.sum.of(cost))
            .fold(0., f64::max);
        let cells: Vec<[String; 3]> = (models.iter())
            .map(|model| {
                let unknown = model.cost_unknown();
                [
                    if unknown {
                        t("Unpriced").to_owned()
                    } else {
                        format::usd(model.sum.cost)
                    },
                    if cost && unknown {
                        String::new()
                    } else {
                        format::percent(usage.share(model.sum, cost))
                    },
                    format::tokens(model.sum.tokens),
                ]
            })
            .collect();
        let wide = f32::from(window.viewport_size().width) >= 640.;
        let heads = [
            t("Cost"),
            crate::i18n::meaning(0xfc41_173b_cd74_95a4, "Share"),
            t("Tokens"),
        ];
        let widths: [f32; 3] = std::array::from_fn(|at| {
            let head = f32::from(text_width(heads[at], dp(12.), window)).ceil();
            let end = if at == 2 { 8. } else { 0. };
            let cells = column(cells.iter().map(|cells| &*cells[at]), window);
            24. + head.max(cells) + end
        });
        let count = models.len().to_string();
        let number = 20.
            + f32::from(text_width(&count, dp(12.), window))
                .ceil()
                .max(8.);
        let end = |at: usize| {
            div()
                .flex_none()
                .flex()
                .justify_end()
                .w(px(widths[at]))
                .when(at == 2, Styled::pr_2)
        };
        let shows = |at: usize| wide || at != 1;
        let head = div()
            .flex()
            .py_2()
            .border_b_1()
            .border_color(theme.border)
            .text_xs()
            .line_height(dp(16.))
            .text_color(muted)
            .child(div().flex_none().w(px(number)).pl_2().child("#"))
            .child(div().flex_1().child(t("Model")))
            .children(
                (0..3)
                    .filter(|at| shows(*at))
                    .map(|at| end(at).child(heads[at])),
            );
        if models.is_empty() {
            return div().child(head).child(empty_row(theme));
        }
        let hover = theme.muted.opacity(0.5);
        let rows = models.into_iter().zip(cells).enumerate();
        let rows = rows.map(|(index, (model, cells))| {
            let value = model.sum.of(cost);
            let bar = (value > 0. && peak > 0.).then(|| {
                div().mt(dp(6.)).h(dp(2.)).max_w(dp(192.)).child(
                    div()
                        .h_full()
                        .rounded_full()
                        .min_w_2()
                        .w(relative((value / peak) as f32))
                        .bg(provider_color(&model.kind, theme)),
                )
            });
            let dim = loading.holds(&model.kind);
            let (kind, name) = (model.kind.clone(), model.name.clone());
            let unknown = model.cost_unknown();
            tabular(div())
                .id(("usage-model", index))
                .flex()
                .items_center()
                .border_b_1()
                .border_color(theme.border.opacity(0.5))
                .text_sm()
                .line_height(dp(20.))
                .text_color(muted)
                .cursor_pointer()
                .tab_index(0)
                .hover(move |style| style.bg(hover))
                .focus_visible(move |style| style.bg(hover))
                .child(
                    div()
                        .flex_none()
                        .w(px(number))
                        .pl_2()
                        .text_xs()
                        .child((index + 1).to_string()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .py(dp(10.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .when(bar.is_none(), Styled::py_1)
                                .text_color(theme.foreground)
                                .child(provider_mark(&model.kind, 14., theme))
                                .child(div().min_w_0().child(model.name.clone())),
                        )
                        .children(bar.map(|bar| dimmed(bar, dim))),
                )
                .children(
                    (cells.into_iter().enumerate())
                        .filter(|(at, _)| shows(*at))
                        .map(|(at, text)| {
                            dimmed(end(at), dim)
                                .when(at == 0 && !unknown, |cell| {
                                    cell.text_color(theme.foreground)
                                })
                                .child(text)
                        }),
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.open_model(kind.clone(), name.clone(), cx);
                    window.focus(&this.model_focus, cx);
                }))
        });
        div().child(head).children(rows)
    }

    /// The dialog over the page: a model's details, its price or a reset credit's confirmation.
    pub(super) fn dialog(
        &self,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if let Some((prices, _)) = &self.prices {
            return Some(prices.clone().into_any_element());
        }
        if self.metric == Metric::Limits {
            return self.credit_dialog(theme, cx);
        }
        self.model_dialog(theme, window, cx)
    }

    /// `UsageModelDialog`.
    fn model_dialog(
        &self,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let (open, shown) = (self.model.as_ref()?, self.shown.as_ref()?);
        let model = (shown.usage.models.iter())
            .find(|model| model.kind == open.kind && model.name == open.name)?;
        let muted = theme.muted_foreground;
        let unknown = model.cost_unknown();
        let mut stats = vec![
            (
                t("Cost"),
                if unknown {
                    t("Unpriced").to_owned()
                } else {
                    format::usd(model.sum.cost)
                },
            ),
            (t("Tokens"), format::tokens(model.sum.tokens)),
        ];
        stats.extend((model.per_million()).map(|price| (t("Per 1M tokens"), format::usd(price))));
        stats.extend((model.cache_hits()).map(|share| (t("Cache hit"), format::percent(share))));
        let stats = stats.into_iter().map(|(label, value)| {
            div()
                .flex()
                .flex_col()
                .gap(dp(2.))
                .child(
                    div()
                        .text_xs()
                        .line_height(dp(16.))
                        .text_color(muted)
                        .child(label),
                )
                .child(
                    div()
                        .text_size(dp(24.))
                        .line_height(dp(32.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(value),
                )
                .into_any_element()
        });
        let chart = Chart {
            id: "usage-model-chart",
            plot: self.plots[1].clone(),
            usage: &open.usage,
            range: &shown.range,
            kinds: std::slice::from_ref(&open.kind),
            loading: &[],
            // An unknown cost is not zero, so its trend shows tokens.
            cost: !unknown && self.metric == Metric::Cost,
        }
        .render(self.hover.as_ref(), theme, window, cx);
        let types = cost_types(open.usage.cost_by_type, theme);
        let bars = [
            (!unknown)
                .then(|| share_bar(t("Cost by type"), types, format::usd, None, theme))
                .flatten(),
            share_bar(
                t("Tokens by type"),
                token_types(model.tokens, theme),
                format::tokens,
                None,
                theme,
            ),
            speed_bar(&open.usage, theme),
        ];
        let bars = (bars.into_iter().flatten())
            .map(IntoElement::into_any_element)
            .collect();
        let columns = if f32::from(window.viewport_size().width) >= 640. {
            (4, 2)
        } else {
            (2, 1)
        };
        let body = div()
            .track_focus(&self.model_focus)
            .flex()
            .flex_col()
            .gap_8()
            .child(grid(stats.collect(), columns.0, (24., 16.)))
            .child(chart)
            .child(grid(bars, columns.1, (40., 32.)));
        let label = provider(&open.kind).0;
        let description = if unknown {
            label.to_owned()
        } else {
            let share = format::percent(shown.usage.share(model.sum, true));
            format!("{label} · {}", tr!("{share} of cost", share))
        };
        let footer = (model.unpriced_tokens > 0.).then(|| {
            let note = tr!(
                "{tokens} tokens have no known price",
                n = model.unpriced_tokens.round(),
                tokens = format::tokens(model.unpriced_tokens)
            );
            let name = open.name.clone();
            dialog::bare_footer()
                .child(
                    div()
                        .flex_1()
                        .text_xs()
                        .line_height(dp(16.))
                        .text_color(muted)
                        .child(note),
                )
                .child(
                    dialog::submit_button(
                        false,
                        t("Set price"),
                        false,
                        &self.limits.stops[0],
                        theme,
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_prices(Some(name.clone()), window, cx);
                    })),
                )
        });
        let view = cx.weak_entity();
        let frame = dialog::Frame {
            id: "usage-model-dialog",
            width: MD,
            mark: Some(provider_mark(&open.kind, 20., theme)),
            title: open.name.clone().into(),
            description: Some(description.into()),
            stops: footer
                .iter()
                .map(|_| self.limits.stops[0].clone())
                .collect(),
            bare_footer: footer.is_some(),
            ..Default::default()
        };
        let frame = frame.render(body, div().children(footer), theme, move |window, cx| {
            let _ = view.update(cx, |this, cx| {
                this.model = None;
                this.hover = None;
                window.focus(&this.focus, cx);
                cx.notify();
            });
        });
        Some(frame.into_any_element())
    }
}

/// `providersWithUsage`, and those still being read.
fn active_providers(usage: &Usage, loading: &Loading) -> Vec<String> {
    (PROVIDERS.into_iter())
        .filter(|kind| {
            loading.kinds.iter().any(|loading| loading == kind)
                || (usage.providers.iter()).any(|provider| {
                    provider.kind == *kind && (provider.sum.tokens > 0. || provider.sum.cost > 0.)
                })
        })
        .map(str::to_owned)
        .collect()
}

/// The headline and what each provider is of it.
fn figures(usage: &Usage, active: &[String], loading: &Loading, cost: bool, theme: &Theme) -> Div {
    let muted = theme.muted_foreground;
    let partial = loading.partial();
    let value = |sum: Sum| {
        if cost {
            format::usd(sum.cost)
        } else {
            format::tokens(sum.tokens)
        }
    };
    let unpriced = (cost && usage.unpriced_share > 0.).then(|| {
        let share = format::percent(usage.unpriced_share);
        div()
            .id("usage-unpriced")
            .child(icon("info", dp(12.), muted))
            .tip(tr!("API estimate excludes {} unpriced records.", _ = share))
    });
    let mut ranked: Vec<(&String, Sum, f64)> = (active.iter())
        .map(|kind| {
            let known = usage.providers.iter().find(|known| known.kind == *kind);
            let (sum, sessions) =
                known.map_or((Sum::default(), 0.), |known| (known.sum, known.sessions));
            (kind, sum, sessions)
        })
        .collect();
    ranked.sort_by(|a, b| b.1.of(cost).total_cmp(&a.1.of(cost)));
    let rows = ranked.into_iter().map(|(kind, sum, sessions)| {
        let dim = loading.holds(kind);
        let awaits = dim && sum.tokens <= 0. && sum.cost <= 0.;
        let share = format::percent(usage.share(sum, cost));
        let line = if cost {
            tr!(
                "{share} of cost · {tokens} tokens",
                share,
                n = sum.tokens.round(),
                tokens = format::tokens(sum.tokens)
            )
        } else {
            tr!(
                "{share} of tokens · {cost}",
                share,
                cost = format::usd(sum.cost)
            )
        };
        let quiet = |text: Div| dimmed(text, dim).when(awaits, Styled::invisible);
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    // The smaller session count hangs below the name's line.
                    .h(dp(21.))
                    .text_sm()
                    .line_height(dp(20.))
                    .child(
                        div()
                            .flex()
                            .min_w_0()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_none()
                                    .size_2()
                                    .rounded_full()
                                    .bg(provider_color(kind, theme)),
                            )
                            .child(provider_mark(kind, 16., theme))
                            .child(
                                div()
                                    .flex()
                                    .min_w_0()
                                    .items_baseline()
                                    .gap(dp(6.))
                                    .child(div().min_w_0().truncate().child(provider(kind).0))
                                    .child(quiet(
                                        tabular(div())
                                            .flex_none()
                                            .text_size(dp(11.))
                                            .line_height(dp(16.))
                                            .text_color(muted)
                                            .child(counted(sessions, "session")),
                                    )),
                            ),
                    )
                    .child(
                        dimmed(tabular(div()), dim)
                            .flex_none()
                            .font_weight(FontWeight::MEDIUM)
                            .child(if awaits { "-".to_owned() } else { value(sum) }),
                    ),
            )
            .child(quiet(
                div()
                    .text_xs()
                    .line_height(dp(16.))
                    .text_color(muted)
                    .child(line),
            ))
    });
    div()
        .flex()
        .flex_col()
        .min_w_0()
        .gap_5()
        .child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    dimmed(tabular(div()), partial)
                        .text_size(dp(36.))
                        .line_height(dp(40.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(value(usage.sum)),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .text_xs()
                        .line_height(dp(16.))
                        .text_color(muted)
                        .child(dimmed(div(), partial).child(counted(usage.sessions, "session")))
                        .when(cost, |line| line.child("\u{a0}· API estimate"))
                        .children(unpriced.map(Styled::ml_1)),
                ),
        )
        .children(rows)
}

fn totals(usage: &Usage, partial: bool, viewport: f32, theme: &Theme) -> Div {
    let tokens = usage.tokens;
    let cells = [
        (t("Processed tokens"), format::tokens(usage.sum.tokens)),
        (t("Cached input"), format::tokens(tokens.cached)),
        (t("Uncached input"), format::tokens(tokens.input)),
        (t("Output"), format::tokens(tokens.output)),
        (t("Cache savings"), format::usd(usage.cache_savings)),
    ];
    let cells = cells.into_iter().map(|(label, value)| {
        let value = dimmed(tabular(div()), partial)
            .text_base()
            .line_height(dp(24.))
            .font_weight(FontWeight::MEDIUM)
            .child(value);
        figure(label, value, theme)
    });
    total_section(cells.collect(), viewport)
}

fn figure(label: &'static str, value: impl IntoElement, theme: &Theme) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(dp(2.))
        .child(
            div()
                .text_xs()
                .line_height(dp(16.))
                .text_color(theme.muted_foreground)
                .child(label),
        )
        .child(value)
        .into_any_element()
}

fn total_section(cells: Vec<AnyElement>, viewport: f32) -> Div {
    let columns = if viewport >= MD { 5 } else { 2 };
    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(heading(t("Totals")))
        .child(grid(cells, columns, (24., 16.)).py_1())
}

/// The breakdown by day or hour, a column to each provider.
fn time_table(
    usage: &Usage,
    range: &Range,
    active: &[String],
    loading: &Loading,
    width: f32,
    (theme, window): (&Theme, &Window),
) -> Div {
    let muted = theme.muted_foreground;
    let hourly = range.hourly();
    let known = if hourly { &usage.hourly } else { &usage.daily };
    let hours = if hourly { range.periods() } else { Vec::new() };
    let rows: Vec<(String, Vec<String>)> = (known.iter().rev())
        .map(|(key, period): (&String, &Period)| {
            let name = if hourly {
                format::breakdown_hour(key, &hours)
            } else {
                format::day(key)
            };
            let mut cells: Vec<String> = (active.iter())
                .map(|kind| format::usd(period.kinds.get(kind).map_or(0., |sum| sum.cost)))
                .collect();
            cells.push(format::usd(period.sum.cost));
            cells.push(format::tokens(period.sum.tokens));
            (name, cells)
        })
        .collect();
    let mut heads: Vec<&str> = active.iter().map(|kind| provider(kind).0).collect();
    heads.extend([t("Total"), t("Tokens")]);
    let last = heads.len() - 1;
    let natural: Vec<f32> = (heads.iter().enumerate())
        .map(|(at, head)| {
            let head = f32::from(text_width(head, dp(12.), window)).ceil();
            let cells = column(rows.iter().map(|(_, cells)| &*cells[at]), window);
            16. + head.max(cells) + if at == last { 8. } else { 0. }
        })
        .collect();
    // The first column takes two fifths and the others what is left, by what they hold.
    let whole: f32 = natural.iter().sum();
    let first = width * 0.4;
    let stretch = ((width - first) / whole).max(1.);
    let cell = |at: usize| {
        div()
            .flex_none()
            .flex()
            .justify_end()
            .w(px(natural[at] * stretch))
            .when(at == last, Styled::pr_2)
    };
    let line = || div().flex().py_2().border_b_1();
    let head = line()
        .border_color(theme.border)
        .text_xs()
        .line_height(dp(16.))
        .text_color(muted)
        .child(div().flex_none().w(px(first)).pl_2().child(if hourly {
            t("Hour")
        } else {
            t("Day")
        }))
        .children(
            heads
                .iter()
                .enumerate()
                .map(|(at, head)| cell(at).child(*head)),
        );
    let hover = theme.muted.opacity(0.5);
    let empty = rows.is_empty().then(|| empty_row(theme));
    let rows = rows.into_iter().map(|(name, cells)| {
        let cells = cells.into_iter().enumerate().map(|(at, text)| {
            let dim = match active.get(at) {
                Some(kind) => loading.holds(kind),
                None => loading.partial(),
            };
            let ink = if at + 1 == last {
                theme.foreground
            } else {
                muted
            };
            dimmed(cell(at), dim).text_color(ink).child(text)
        });
        tabular(line())
            .border_color(theme.border.opacity(0.5))
            .text_sm()
            .line_height(dp(20.))
            .hover(move |style| style.bg(hover))
            .child(div().flex_none().w(px(first)).pl_2().child(name))
            .children(cells)
    });
    let content = div()
        .min_w(px(first + whole * stretch))
        .child(head)
        .children(rows)
        .children(empty);
    div().child(
        div()
            .id("usage-by-time-rows")
            .overflow_x_scroll()
            .child(content),
    )
}

fn empty_row(theme: &Theme) -> Div {
    div()
        .flex()
        .justify_center()
        .py_6()
        .text_sm()
        .line_height(dp(20.))
        .text_color(theme.muted_foreground)
        .child(t("No activity in this window."))
}

/// `UsageSkeleton`.
pub(super) fn skeleton(theme: &Theme) -> AnyElement {
    let fill = theme.muted_foreground.opacity(0.15);
    let bone = |width: f32, height: f32| {
        div()
            .flex_none()
            .w(px(width))
            .h(px(height))
            .rounded(dp(4.))
            .bg(fill)
    };
    let rows = PROVIDERS.iter().map(|_| {
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .flex()
                    .h(dp(20.))
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(bone(8., 8.).rounded_full())
                            .child(bone(16., 16.).rounded_full())
                            .child(bone(80., 14.)),
                    )
                    .child(bone(56., 14.)),
            )
            .child(bone(144., 16.))
    });
    let labels = [
        t("Processed tokens"),
        t("Cached input"),
        t("Uncached input"),
        t("Output"),
        t("Cache savings"),
    ];
    let cells = labels.map(|label| figure(label, bone(64., 24.), theme));
    div()
        .flex()
        .flex_col()
        .gap_6()
        .child(
            div()
                .flex()
                .gap_6()
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .flex_col()
                        .w(dp(288.))
                        .gap_5()
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(bone(144., 40.))
                                .child(bone(128., 16.)),
                        )
                        .children(rows),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .gap_3()
                        .child(bone(96., 20.))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .pl(dp(64.))
                                .child(div().h(dp(224.)).rounded(dp(4.)).bg(fill))
                                .child(div().h_4().rounded(dp(4.)).bg(fill)),
                        ),
                ),
        )
        .child(total_section(cells.into(), LG))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(dp(10.))
                .child(bone(112., 20.))
                .child(div().w(relative(0.475)).h_2().rounded(dp(4.)).bg(fill))
                .child(bone(288., 16.)),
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
                        .child(heading(t("Breakdown")))
                        .child(bone(112., 28.).rounded(dp(8.))),
                )
                .child(div().h(dp(176.)).rounded(dp(4.)).bg(fill)),
        )
        .into_any_element()
}
