//! How far an update of everything is, in place of the update button
//! (`SidebarUpdateCapsule.tsx`).

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, BoxShadow, Context, Div, FontWeight, Hsla, InteractiveElement as _,
    IntoElement, ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _,
    div, point, px,
};

use super::of;
use super::pill::UpdatePill;
use super::progress::{AppPart, Offer, Run, StepStatus, StepView, Tone, capsule, elapsed};
use crate::app_update::{self, Action};
use crate::i18n::{meaning, t};
use crate::prefs::dp;
use crate::settings::widgets;
use crate::theme::Theme;

/// The widths from which the words show beside the icon.
const ROOM: f32 = 80.;
const COUNTDOWN_ROOM: f32 = 192.;

/// `localStatusLabel`.
fn app_status(run: &Run, app: Option<AppPart>, now: i64) -> SharedString {
    if let Some(seconds) = run.seconds_left(now) {
        return tr!("restarts in {seconds}s", seconds).into();
    }
    match app {
        _ if run.phase == super::progress::Phase::Installing => t("restarting").into(),
        Some(AppPart::Downloading(None)) => t("downloading").into(),
        Some(AppPart::Downloading(Some(percent))) => {
            tr!("downloading {percent}%", percent = percent.floor()).into()
        }
        _ => t("restarts after the servers").into(),
    }
}

fn act(offer: Offer, cx: &mut App) {
    let Some(everything) = of(cx) else {
        return;
    };
    everything.update(cx, |everything, cx| match offer {
        Offer::Later => everything.postpone(),
        Offer::Retry => everything.retry(cx),
        Offer::Dismiss => everything.dismiss_settled(cx),
    });
}

fn ring(color: Hsla) -> BoxShadow {
    BoxShadow {
        color,
        offset: point(px(0.), px(0.)),
        blur_radius: px(0.),
        spread_radius: dp(1.),
        inset: true,
    }
}

pub fn render(
    pill: &UpdatePill,
    run: &Run,
    steps: &[StepView],
    app: Option<AppPart>,
    icon: AnyElement,
    theme: &Theme,
    cx: &mut Context<UpdatePill>,
) -> Div {
    let now = crate::time::now_ms();
    let shown = capsule(run, steps, app, now);
    let seconds = run.seconds_left(now);
    let least = if seconds.is_some() {
        COUNTDOWN_ROOM
    } else {
        ROOM
    };
    let is_wide = pill.room.get() >= dp(least);
    let edge = match shown.tone {
        Tone::Plain => None,
        Tone::Slow => Some(theme.warning.opacity(0.4)),
        Tone::Failed => Some(theme.destructive.opacity(0.4)),
    };
    let ink = theme.sidebar_foreground;
    let hover = theme.sidebar_row_hover;
    let words = div()
        .flex_1()
        .min_w_0()
        .flex()
        .gap(dp(4.))
        .pl(dp(12.))
        .text_xs()
        .line_height(dp(16.))
        .whitespace_nowrap()
        .child(
            div()
                .min_w_0()
                .truncate()
                .when(shown.tone == Tone::Failed, |label| {
                    label.text_color(theme.destructive)
                })
                .child(shown.label.clone()),
        )
        .children(
            shown
                .elapsed
                .clone()
                .map(|elapsed| div().flex_none().text_color(theme.warning).child(elapsed)),
        );
    let quiet_line = theme.muted_foreground.opacity(0.6);
    let action = shown.offer.map(|offer| {
        div()
            .id("update-capsule-action")
            .flex_none()
            .pl(dp(6.))
            .pr(dp(12.))
            .py(dp(4.))
            .text_xs()
            .line_height(dp(16.))
            .cursor_pointer()
            .occlude()
            .child(
                div()
                    .border_b_1()
                    .border_color(quiet_line)
                    .hover(move |style| style.border_color(ink))
                    .child(offer.label()),
            )
            .on_click(move |_, _, cx| act(offer, cx))
    });
    let mark = div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(dp(32.))
        .map(|mark| match seconds {
            Some(seconds) => mark
                .rounded_full()
                .shadow(vec![ring(ink.opacity(0.22))])
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .child(tr!("{seconds}s", seconds)),
            None => mark.child(icon),
        });
    let shows_mark = !is_wide || shown.offer.is_none();
    let body = div()
        .id("update-capsule")
        .relative()
        .ml_auto()
        .flex()
        .flex_none()
        .items_center()
        .justify_end()
        .h(dp(32.))
        .map(|body| match is_wide {
            true => body.w_full(),
            false => body.w(dp(32.)),
        })
        .rounded_full()
        .bg(theme.sidebar_control_surface)
        .text_color(ink)
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .children(edge.map(|edge| {
            div()
                .absolute()
                .inset_0()
                .rounded_full()
                .shadow(vec![ring(edge)])
        }))
        .when(is_wide, |body| body.child(words).children(action))
        .when(shows_mark, |body| body.child(mark))
        .on_click(cx.listener(|pill, _, _, cx| {
            pill.is_open = !pill.is_open;
            cx.notify();
        }));
    let probe = pill.probe();
    div()
        .relative()
        .flex()
        .flex_1()
        .min_w(dp(32.))
        .ml_auto()
        .child(probe)
        .child(body)
        .when(pill.is_open, |capsule| {
            capsule.child(pill.popover(
                gpui_kit::Anchor::TopRight,
                gpui_kit::Anchor::BottomRight,
                crate::ui::popup(theme).child(details(
                    run,
                    steps,
                    app,
                    shown.offer,
                    now,
                    theme,
                    cx,
                )),
                cx,
            ))
        })
}

fn line(name: impl IntoElement, state: impl IntoElement) -> Div {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(dp(12.))
        .child(name)
        .child(state)
}

/// What the capsule opens: every machine, and why one failed.
fn details(
    run: &Run,
    steps: &[StepView],
    app: Option<AppPart>,
    offer: Option<Offer>,
    now: i64,
    theme: &Theme,
    cx: &App,
) -> Div {
    let muted = theme.muted_foreground;
    let restarts = app_update::of(cx)
        .is_some_and(|updates| updates.read(cx).state.action() == Action::Install);
    let own = if run.app_version.is_some() {
        let status = div().text_color(muted).child(app_status(run, app, now));
        Some(line(t("This app"), status))
    } else {
        restarts.then(|| {
            let label = t("Restart to update");
            let button = widgets::outline_button("update-restart", None, label, true, theme);
            line(
                t("This app"),
                button.on_click(|_, _, cx| {
                    if let Some(everything) = of(cx) {
                        everything.update(cx, super::Everything::restart_now);
                    }
                }),
            )
        })
    };
    let machines = steps.iter().map(|view| {
        let ink = match view.status {
            StepStatus::Failed => theme.destructive,
            _ => muted,
        };
        let status = match view.status.is_at_work() {
            true => format!(
                "{} {}",
                view.status.label(),
                elapsed(now - view.step.started_at)
            ),
            false => view.status.label().to_owned(),
        };
        let name = div().min_w_0().truncate().child(view.step.label.clone());
        div()
            .flex()
            .flex_col()
            .min_w_0()
            .child(line(name, div().flex_none().text_color(ink).child(status)))
            .children(
                (view.step.failure.clone()).map(|failure| div().text_color(muted).child(failure)),
            )
    });
    let failed = steps.iter().any(|view| view.status == StepStatus::Failed);
    let is_settled =
        run.app_version.is_none() && !steps.iter().any(|view| view.status.is_at_work());
    let answers = offer.map(|offer| {
        let dismisses = is_settled && failed && offer != Offer::Dismiss;
        div()
            .mt_1()
            .flex()
            .justify_end()
            .gap_1()
            .child(
                widgets::outline_button("update-answer", None, offer.label(), true, theme)
                    .on_click(move |_, _, cx| act(offer, cx)),
            )
            .when(dismisses, |row| {
                let label = meaning(0x5a8b_7ed8_9826_53e0, "Dismiss");
                row.child(
                    widgets::ghost_button("update-dismiss", None, Some(label.into()), 24., theme)
                        .on_click(|_, _, cx| act(Offer::Dismiss, cx)),
                )
            })
    });
    div()
        .flex()
        .flex_col()
        .gap_1()
        .w(dp(256.))
        .px(dp(12.))
        .py_2()
        .text_xs()
        .line_height(dp(16.))
        .text_color(theme.foreground)
        .children(own)
        .children(machines)
        .children(answers)
}
