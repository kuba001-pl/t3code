//! Usage over time by provider (`UsageProviderChart.tsx`).

use std::cell::Cell;
use std::rc::Rc;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Bounds, Context, Hsla, InteractiveElement, IntoElement, MouseMoveEvent,
    ParentElement, PathBuilder, Pixels, Point, StatefulInteractiveElement, Styled, Window, canvas,
    div, fill, point, px, size,
};

use super::format;
use super::merge::{Period, Usage};
use super::{Range, UsageView, provider, provider_color, provider_mark, tabular};
use crate::i18n::t;
use crate::prefs::dp;
use crate::theme::Theme;
use crate::ui::{css_blur, text_width};

const HEIGHT: f32 = 224.;
/// The web draws 260 units onto those 224px, the plot starting 8 of them down.
const TOP: f32 = 8. * HEIGHT / 260.;
const TICKS: f64 = 4.;

/// Where the pointer is over a chart, from its plot's corner.
pub struct Hover {
    chart: &'static str,
    at: Point<Pixels>,
}

pub struct Chart<'a> {
    pub id: &'static str,
    /// Its plot's place in the window from the last paint.
    pub plot: Rc<Cell<Bounds<Pixels>>>,
    pub usage: &'a Usage,
    pub range: &'a Range,
    pub kinds: &'a [String],
    pub loading: &'a [String],
    pub cost: bool,
}

/// `niceScale`: round steps from zero to at least `peak`.
fn scale(peak: f64, least: f64) -> Vec<f64> {
    if peak <= 0. {
        return vec![0.];
    }
    let raw = peak / TICKS;
    let magnitude = 10_f64.powf(raw.log10().floor());
    let step = match raw / magnitude {
        n if n > 5. => 10.,
        n if n > 2. => 5.,
        n if n > 1. => 2.,
        _ => 1.,
    };
    let step = (step * magnitude).max(least);
    let count = (peak / step).ceil() as usize;
    (0..=count).map(|index| index as f64 * step).collect()
}

/// `monotoneTangents`: a smooth line that never overshoots its points.
fn tangents(points: &[(f32, f32)]) -> Vec<f32> {
    let slopes: Vec<f32> = (points.windows(2))
        .map(|pair| (pair[1].1 - pair[0].1) / (pair[1].0 - pair[0].0))
        .collect();
    let mut out = vec![0.; points.len()];
    let (Some(first), Some(last)) = (slopes.first(), slopes.last()) else {
        return out;
    };
    out[0] = *first;
    out[points.len() - 1] = *last;
    for index in 1..points.len() - 1 {
        let (before, after) = (slopes[index - 1], slopes[index]);
        if before * after > 0. {
            out[index] = (before + after) / 2.;
        }
    }
    for (index, slope) in slopes.into_iter().enumerate() {
        if slope == 0. {
            out[index] = 0.;
            out[index + 1] = 0.;
            continue;
        }
        let (a, b) = (out[index] / slope, out[index + 1] / slope);
        let magnitude = a * a + b * b;
        if magnitude > 9. {
            let shrink = 3. / magnitude.sqrt();
            out[index] = shrink * a * slope;
            out[index + 1] = shrink * b * slope;
        }
    }
    out
}

struct Series {
    color: Hsla,
    /// Each value's height as a share of the scale.
    shares: Vec<f32>,
}

impl Series {
    fn paint(&self, bounds: Bounds<Pixels>, line: bool, window: &mut Window) {
        if self.shares.len() < 2 {
            return;
        }
        let step = f32::from(bounds.size.width) / (self.shares.len() - 1) as f32;
        let points: Vec<(f32, f32)> = (self.shares.iter().enumerate())
            .map(|(index, share)| (index as f32 * step, HEIGHT - share * (HEIGHT - TOP)))
            .collect();
        let tangents = tangents(&points);
        let at = |x: f32, y: f32| bounds.origin + point(px(x), px(y));
        let mut path = if line {
            PathBuilder::stroke(dp(2.))
        } else {
            PathBuilder::fill()
        };
        path.move_to(at(points[0].0, points[0].1));
        for index in 0..points.len() - 1 {
            let ((x, y), (to_x, to_y)) = (points[index], points[index + 1]);
            let third = (to_x - x) / 3.;
            path.cubic_bezier_to(
                at(to_x, to_y),
                at(x + third, y + tangents[index] * third),
                at(to_x - third, to_y - tangents[index + 1] * third),
            );
        }
        if !line {
            path.line_to(at(f32::from(bounds.size.width), HEIGHT));
            path.line_to(at(0., HEIGHT));
            path.close();
        }
        if let Ok(path) = path.build() {
            window.paint_path(path, self.color.opacity(if line { 1. } else { 0.12 }));
        }
    }
}

impl Chart<'_> {
    fn period(&self, key: &str) -> Option<&Period> {
        if self.range.hourly() {
            self.usage.hourly.get(key)
        } else {
            self.usage.daily.get(key)
        }
    }

    fn value(&self, key: &str, kind: &str) -> f64 {
        (self.period(key))
            .and_then(|period| period.kinds.get(kind))
            .map_or(0., |sum| sum.of(self.cost))
    }

    fn text(&self, value: f64) -> String {
        if self.cost {
            format::usd(value)
        } else {
            format::tokens(value)
        }
    }

    pub fn render(
        self,
        hover: Option<&Hover>,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<UsageView>,
    ) -> AnyElement {
        let periods = self.range.periods();
        let peak = (periods.iter())
            .flat_map(|key| self.kinds.iter().map(|kind| self.value(key, kind)))
            .fold(0., f64::max);
        // Labels show whole tokens or whole cents, so finer steps would repeat one.
        let labeled = peak > 0. || self.loading.is_empty();
        let ticks = if labeled {
            scale(peak, if self.cost { 0.01 } else { 1. })
        } else {
            (0..=TICKS as u32).map(f64::from).collect()
        };
        let max = ticks.last().copied().unwrap_or_default();
        let share = move |value: f64| if max == 0. { 0. } else { (value / max) as f32 };
        let mut series: Vec<(f64, Series)> = (self.kinds.iter())
            .map(|kind| {
                let values: Vec<f64> = periods.iter().map(|key| self.value(key, kind)).collect();
                let fade = if self.loading.contains(kind) { 0.4 } else { 1. };
                let series = Series {
                    color: provider_color(kind, theme).opacity(fade),
                    shares: values.iter().map(|value| share(*value)).collect(),
                };
                (values.iter().sum(), series)
            })
            .collect();
        series.sort_by(|a, b| b.0.total_cmp(&a.0));
        let labels = ticks.iter().filter(|_| labeled).map(|tick| {
            let label = if *tick == 0. {
                "0".to_owned()
            } else {
                self.text(*tick)
            };
            tick_label(theme)
                .absolute()
                .right_0()
                .top(px(HEIGHT - share(*tick) * (HEIGHT - TOP) - 7.))
                .child(tabular(div()).child(label))
        });
        let axis = [0, periods.len() / 2, periods.len().saturating_sub(1)].map(|index| {
            let label = periods.get(index).map(|key| self.range.label(key));
            tick_label(theme).child(label.unwrap_or_default().to_uppercase())
        });
        let hovered = (hover.filter(|hover| hover.chart == self.id)).map(|hover| hover.at);
        let plot = self.draw(
            ticks.iter().map(|tick| share(*tick)).collect(),
            series.into_iter().map(|(_, series)| series).collect(),
            hovered,
            (theme, window),
            cx,
        );
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        div()
                            .relative()
                            .flex_none()
                            .w(dp(56.))
                            .h(px(HEIGHT))
                            .children(labels),
                    )
                    .child(plot),
            )
            .child(div().flex().justify_between().pl(dp(64.)).children(axis))
            .into_any_element()
    }

    fn draw(
        &self,
        ticks: Vec<f32>,
        series: Vec<Series>,
        hovered: Option<Point<Pixels>>,
        (theme, window): (&Theme, &Window),
        cx: &mut Context<UsageView>,
    ) -> AnyElement {
        let periods = self.range.periods();
        let measured = self.plot.clone();
        let last = periods.len().saturating_sub(1);
        let index = hovered.filter(|_| !periods.is_empty()).map(|at| {
            let width = f32::from(measured.get().size.width).max(1.);
            ((f32::from(at.x) / width * last as f32).round() as usize).min(last)
        });
        let (rule, mark) = (theme.border, theme.muted_foreground);
        let bounds_of = measured.clone();
        let drawing = canvas(
            move |bounds, _, _| bounds_of.set(bounds),
            move |bounds, (), window, _| {
                window.with_content_mask(Some(gpui_kit::ContentMask { bounds }), |window| {
                    for tick in &ticks {
                        let y = px(HEIGHT - tick * (HEIGHT - TOP));
                        let mut line = PathBuilder::stroke(px(1.));
                        line.move_to(bounds.origin + point(px(0.), y));
                        line.line_to(bounds.origin + point(bounds.size.width, y));
                        if let Ok(line) = line.build() {
                            window.paint_path(line, rule);
                        }
                    }
                    for line in [false, true] {
                        for series in &series {
                            series.paint(bounds, line, window);
                        }
                    }
                    if let Some(index) = index {
                        let x = bounds.size.width * (index as f32 / last.max(1) as f32);
                        let at = bounds.origin + point(x - px(0.5), px(TOP));
                        window.paint_quad(fill(
                            Bounds::new(at, size(px(1.), px(HEIGHT - TOP))),
                            mark,
                        ));
                    }
                });
            },
        )
        .absolute()
        .size_full();
        let tooltip = (index.zip(hovered)).map(|(index, at)| {
            let width = f32::from(measured.get().size.width);
            self.tooltip(&periods[index], at, width, (theme, window))
        });
        let id = self.id;
        div()
            .id(id)
            .relative()
            .flex_1()
            .min_w_0()
            .h(px(HEIGHT))
            .child(drawing)
            .children(tooltip)
            .on_mouse_move(cx.listener(move |this, event: &MouseMoveEvent, _, cx| {
                let bounds = measured.get();
                if bounds.contains(&event.position) {
                    let at = event.position - bounds.origin;
                    this.hover = Some(Hover { chart: id, at });
                    cx.notify();
                }
            }))
            .on_hover(cx.listener(|this, over: &bool, _, cx| {
                if !over && this.hover.take().is_some() {
                    cx.notify();
                }
            }))
            .into_any_element()
    }

    /// `UsageChartTooltip`, beside the pointer and inside the plot.
    fn tooltip(
        &self,
        key: &str,
        pointer: Point<Pixels>,
        plot: f32,
        (theme, window): (&Theme, &Window),
    ) -> AnyElement {
        const GAP: f32 = 12.;
        let muted = theme.muted_foreground;
        let measure = |text: &str| f32::from(text_width(text, dp(12.), window)).ceil();
        let total: f64 = self.kinds.iter().map(|kind| self.value(key, kind)).sum();
        let partial = !self.loading.is_empty();
        let title = self.range.tip(key);
        let sum = self.text(total);
        let mut width = measure(&title).max(measure(t("Total")) + GAP + measure(&sum));
        let mut rows = Vec::new();
        for kind in self.kinds {
            let name = provider(kind).0;
            let value = self.text(self.value(key, kind));
            width = width.max(18. + measure(name) + GAP + measure(&value));
            let ink = if self.loading.contains(kind) {
                muted
            } else {
                theme.foreground
            };
            rows.push(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(dp(6.))
                            .text_color(muted)
                            .child(provider_mark(kind, 12., theme))
                            .child(name),
                    )
                    .child(tabular(div()).text_color(ink).child(value)),
            );
        }
        let width = (width + 22.).max(144.).min(plot);
        let height = 18. + 20. + 16. * rows.len() as f32 + 25.;
        let beside = |at: f32, length: f32, room: f32| {
            let at = if at + GAP + length <= room {
                at + GAP
            } else {
                at - GAP - length
            };
            at.min(room - length).max(0.)
        };
        div()
            .absolute()
            .left(px(beside(pointer.x.into(), width, plot)))
            .top(px(beside(pointer.y.into(), height, HEIGHT)))
            .w(px(width))
            .px(dp(10.))
            .py_2()
            .rounded(crate::theme::radius_xl())
            .border_1()
            .border_color(theme.border.opacity(0.5))
            .bg(theme.popover)
            .shadow_lg()
            .text_xs()
            .line_height(dp(16.))
            .child(div().mb_1().text_color(muted).child(title))
            .children(rows)
            .child(
                div()
                    .mt_1()
                    .pt_1()
                    .flex()
                    .items_center()
                    .justify_between()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(div().text_color(muted).child(t("Total")))
                    .child(
                        tabular(div())
                            .text_color(if partial { muted } else { theme.foreground })
                            .child(sum),
                    ),
            )
            .map(css_blur)
            .into_any_element()
    }
}

/// `text-3xs text-muted-foreground`.
fn tick_label(theme: &Theme) -> gpui_kit::Div {
    div()
        .text_size(dp(10.))
        .line_height(dp(14.))
        .text_color(theme.muted_foreground)
}
