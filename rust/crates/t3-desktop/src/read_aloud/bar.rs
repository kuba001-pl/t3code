//! What the chat shows of a reply that is read (`ReadAloudBar.tsx`, `ReadAloudButton.tsx`).

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Context, Div, Entity, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, Stateful, StatefulInteractiveElement as _,
    Styled as _, Subscription, Window, deferred, div,
};
use serde_json::json;

use super::{Action, Away, ReadAloud, SPEEDS, Settings, Status, handle};
use crate::i18n::t;
use crate::prefs::dp;
use crate::settings::widgets::{menu_item, select_row_fill};
use crate::theme::{Theme, radius};
use crate::ui::{Tipped as _, icon, theme};
use crate::voice::Levels;

const BARS: usize = 24;
const REST: f32 = 0.2;

/// The speed as the language writes it.
pub fn speed_label(speed: f64) -> String {
    format!("{}×", crate::locale::hundredths(speed))
}

/// `VoiceWaveform`: the last levels as thin bars.
fn waveform(levels: &Entity<Levels>, silent: bool) -> Div {
    let levels = levels.clone();
    let bars = gpui_kit::canvas(
        |_, _, _| {},
        move |bounds, (), window, cx| {
            let still = cx.reduce_motion();
            let ink = theme(cx).foreground;
            let history = &levels.read(cx).history;
            let (width, pitch) = (dp(2.), dp(4.));
            for index in 0..BARS {
                let left = bounds.right() - pitch * (BARS - index) as f32 + (pitch - width);
                if left < bounds.left() {
                    continue;
                }
                let at = (history.len() + index).checked_sub(BARS);
                let level = at.and_then(|at| history.get(at)).copied();
                let level = level.filter(|_| !silent).unwrap_or(0.);
                let share = if still { 0.4 } else { level.max(REST) };
                let height = bounds.size.height * share;
                let top = bounds.top() + (bounds.size.height - height) / 2.;
                let place = gpui_kit::Bounds::new(
                    gpui_kit::point(left, top),
                    gpui_kit::size(width, height),
                );
                let quad = gpui_kit::fill(place, ink.opacity(0.3 + level * 0.55));
                window.paint_quad(quad.corner_radii(width / 2.));
            }
        },
    );
    div()
        .flex_none()
        .w(dp(48.))
        .h(dp(16.))
        .child(bars.size_full())
}

/// `Button size="icon-xs" variant="ghost"`.
fn icon_button(
    id: &'static str,
    glyph: &'static str,
    label: &'static str,
    theme: &Theme,
) -> Stateful<Div> {
    let hover = theme.accent;
    div()
        .id(id)
        .flex()
        .flex_none()
        .size(dp(24.))
        .items_center()
        .justify_center()
        .rounded(radius())
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .tip(label)
        .child(icon(glyph, dp(14.), theme.muted_foreground))
}

/// The row above the composer while a reply is read: what it does, how loud, how fast.
pub struct Bar {
    reader: Entity<ReadAloud>,
    levels: Entity<Levels>,
    picks_speed: bool,
    _follow: Vec<Subscription>,
}

impl Bar {
    pub fn new(reader: Entity<ReadAloud>, cx: &mut Context<Self>) -> Self {
        let levels = reader.read(cx).levels.clone();
        Self {
            _follow: vec![
                cx.observe(&reader, |this, reader, cx| {
                    this.picks_speed &= reader.read(cx).is_shown();
                    cx.notify();
                }),
                cx.observe(&levels, |_, _, cx| cx.notify()),
            ],
            reader,
            levels,
            picks_speed: false,
        }
    }

    pub fn is_shown(&self, cx: &App) -> bool {
        self.reader.read(cx).is_shown()
    }

    fn speeds(&self, now: f64, theme: &Theme, cx: &Context<Self>) -> AnyElement {
        let ghost = theme.accent;
        let ink = theme.foreground;
        let trigger = div()
            .id("read-aloud-speed")
            .flex()
            .flex_none()
            .items_center()
            .gap_1()
            .h(dp(28.))
            .px(dp(8.))
            .rounded(dp(6.))
            .text_color(theme.secondary_label)
            .cursor_pointer()
            .hover(move |style| style.bg(ghost).text_color(ink))
            .when(self.picks_speed, |trigger| {
                trigger.bg(ghost).text_color(ink)
            })
            .on_click(cx.listener(|this, _, _, cx| {
                this.picks_speed = !this.picks_speed;
                cx.notify();
            }))
            .child(speed_label(now))
            .child(icon("chevron-down", dp(14.), theme.secondary_label.opacity(0.7)).mr(dp(-4.)));
        let popup = self.picks_speed.then(|| {
            #[allow(clippy::float_cmp)]
            let picked = SPEEDS.iter().position(|speed| *speed == now);
            let rows = SPEEDS.iter().enumerate().map(|(index, speed)| {
                let label = speed_label(*speed);
                let row = menu_item(
                    ("read-aloud-speed", index),
                    None,
                    label,
                    false,
                    false,
                    theme,
                );
                select_row_fill(row, false, picked == Some(index), theme).on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.picks_speed = false;
                        super::save(&json!({ "speed": speed }), cx);
                        this.reader.update(cx, |reader, _| reader.set_speed(*speed));
                        cx.notify();
                    },
                ))
            });
            // The picked row lies over the trigger.
            let above = 5. + 28. * picked.unwrap_or(0) as f32;
            let list = crate::menu::popover(theme)
                .starts_at(picked)
                .min_w(dp(72.))
                .children(rows.collect::<Vec<_>>())
                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    this.picks_speed = false;
                    cx.notify();
                }));
            deferred(div().absolute().top(-dp(above)).right_0().child(list)).with_priority(2)
        });
        div()
            .relative()
            .flex()
            .flex_none()
            .w(dp(72.))
            .justify_end()
            .child(trigger)
            .children(popup)
            .into_any_element()
    }
}

impl Render for Bar {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = theme(cx).clone();
        let theme = &palette;
        let reader = self.reader.read(cx);
        let (status, away) = (reader.status(), reader.away);
        let paused = status == Status::Paused;
        let (glyph, label) = if paused {
            ("play-filled", t("Resume reading"))
        } else {
            ("pause-filled", t("Pause reading"))
        };
        let toggle = icon_button("read-aloud-toggle", glyph, label, theme).on_click(cx.listener(
            move |this, _, _, cx| {
                this.reader.update(cx, |reader, cx| {
                    if paused {
                        reader.resume(cx);
                    } else {
                        reader.pause(cx);
                    }
                });
            },
        ));
        let says = match status {
            Status::Loading => t("Preparing to read"),
            Status::Paused => t("Paused"),
            _ => t("Reading aloud"),
        };
        let back = away.map(|away| {
            let glyph = match away {
                Away::Above => "arrow-up",
                Away::Below => "arrow-down",
            };
            let info = gpui_kit::Hsla::from(gpui_kit::rgb(crate::theme::INFO));
            let ink = theme.info_foreground;
            div()
                .id("read-aloud-back")
                .flex()
                .flex_none()
                .items_center()
                .gap_1()
                .h(dp(24.))
                .px(dp(8.))
                .rounded(radius())
                .bg(info.opacity(if theme.is_dark() { 0.16 } else { 0.08 }))
                .text_color(ink)
                .font_weight(FontWeight::MEDIUM)
                .cursor_pointer()
                .on_click(|_, _, cx| super::follow::ask_back(cx))
                .child(icon(glyph, dp(12.), ink.opacity(0.8)))
                .child(t("Jump to current"))
        });
        let stop = icon_button("read-aloud-stop", "square-filled", t("Stop reading"), theme)
            .rounded_tr(dp(12.))
            .on_click(cx.listener(|this, _, _, cx| {
                this.reader.update(cx, ReadAloud::stop);
            }));
        div()
            .flex()
            .w_full()
            .items_center()
            .gap_1()
            .min_h(dp(24.))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap(dp(6.))
                    .pl(dp(6.))
                    .child(toggle)
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight::MEDIUM)
                            .child(says),
                    ),
            )
            .children(back)
            .child(waveform(&self.levels, paused))
            .child(self.speeds(Settings::read(cx).speed, theme, cx))
            .child(stop)
    }
}

/// A reply's markdown as the chat draws it, which the highlight counts in.
pub fn shown(text: &str) -> SharedString {
    crate::codex_directives::prepare(&crate::callouts::insights(text))
        .into_owned()
        .into()
}

/// The button beside a finished reply's Copy; none while reading aloud is off.
pub fn button(id: SharedString, text: &str, theme: &Theme, cx: &App) -> Option<AnyElement> {
    let reader = handle(cx).filter(|_| !Settings::read(cx).is_off())?;
    let state = reader.read(cx);
    let action = state.action(&id);
    let label = match (action, state.error_of(&id)) {
        (Action::Cancel, _) => t("Cancel speech generation").into(),
        (_, Some(error)) => error.clone(),
        (Action::Stop, _) => t("Stop reading").into(),
        (Action::Resume, _) => t("Resume reading").into(),
        (Action::Read, _) => t("Read aloud").into(),
    };
    let text = text.to_owned();
    let hover = theme.accent;
    let ink = if action == Action::Read {
        theme.muted_foreground
    } else {
        theme.foreground
    };
    let button = div()
        .id(SharedString::from(format!("read-aloud:{id}")))
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .h(dp(24.))
        .w(dp(24.))
        .rounded(radius())
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .tip(label)
        .child(icon("volume-2", dp(12.), ink))
        .on_click(move |_, _, cx| {
            reader.update(cx, |reader, cx| {
                reader.toggle(id.clone(), shown(&text), cx);
            });
        });
    Some(button.into_any_element())
}
