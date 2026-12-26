//! The update button at the end of the sidebar's footer (`SidebarUpdatePill.tsx`,
//! `DesktopUpdateStatusIcon.tsx`).

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Anchor, Animation, AnimationExt as _, AnyElement, App, Bounds, BoxShadow, Context, Div, Entity,
    Hsla, InteractiveElement as _, IntoElement, ParentElement as _, PathBuilder, Pixels, Render,
    ScrollHandle, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Task,
    Window, anchored, canvas, deferred, div, point, px,
};

use super::progress::{AppPart, Phase};
use super::{Everything, OpenUpdates, View, capsule, managed_denial, notes_card, of, providers};
use crate::app_update::{self, Action, State, Status};
use crate::i18n::t;
use crate::prefs::dp;
use crate::session::Session;
use crate::theme::Theme;
use crate::ui::{Tipped as _, icon};

const TURN: Duration = Duration::from_secs(1);
const OPEN_AFTER: Duration = Duration::from_millis(300);
const CLOSE_AFTER: Duration = Duration::from_millis(150);

pub struct UpdatePill {
    session: Entity<Session>,
    is_checking_providers: bool,
    /// The icon ends the turn it is in when the check is over.
    turns_since: Option<Instant>,
    turn_ends: Option<Task<()>>,
    /// The release notes, or the progress of an update.
    pub is_open: bool,
    hover: Option<Task<()>>,
    scroll: ScrollHandle,
    pub room: Rc<Cell<Pixels>>,
    control: Rc<Cell<Bounds<Pixels>>>,
    tick: Option<(Duration, Task<()>)>,
    _watch: Vec<Subscription>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mark {
    Idle,
    Checking,
    Available,
    Downloading,
    Downloaded,
    Everything,
}

/// `DesktopUpdateDownloadingIcon`'s ring.
fn ring(percent: f64, ink: Hsla) -> impl IntoElement {
    let part = (percent / 100.).clamp(0., 1.) as f32;
    let paint = move |bounds: Bounds<Pixels>, _: (), window: &mut Window, _: &mut App| {
        let (center, radius) = (bounds.center(), dp(14.));
        for (part, ink) in [(1., ink.opacity(0.22)), (part, ink)] {
            if part <= 0. {
                continue;
            }
            let mut line = PathBuilder::stroke(dp(1.5));
            let steps = (part * 64.).ceil().max(2.) as usize;
            for step in 0..=steps {
                let angle = part * std::f32::consts::TAU * step as f32 / steps as f32;
                let at = point(
                    center.x + radius * angle.sin(),
                    center.y - radius * angle.cos(),
                );
                if step == 0 {
                    line.move_to(at);
                } else {
                    line.line_to(at);
                }
            }
            if let Ok(line) = line.build() {
                window.paint_path(line, ink);
            }
        }
    };
    canvas(|_, _, _| (), paint).absolute().inset_0().size_full()
}

/// The hover group of the button while it can be pressed.
const BUTTON: &str = "app-update";

/// `DesktopUpdateStatusIcon`; `under` is what the dots stand on.
fn mark_icon(
    mark: Mark,
    percent: f64,
    ink: Hsla,
    under: Hsla,
    theme: &Theme,
    cx: &App,
) -> AnyElement {
    let glyph = |name: &'static str| icon(name, dp(16.), ink);
    let badge = |size: f32| div().absolute().size(dp(size)).rounded_full();
    let frame = || div().relative().flex_none().size(dp(16.));
    match mark {
        Mark::Idle => {
            let lit = theme.sidebar_foreground;
            glyph("refresh-cw")
                .group_hover(BUTTON, move |style| style.text_color(lit))
                .into_any_element()
        }
        Mark::Checking if cx.reduce_motion() => glyph("refresh-cw").into_any_element(),
        Mark::Checking => glyph("refresh-cw")
            .with_animation(
                "update-check-turns",
                Animation::new(TURN).repeat(),
                |glyph, delta| {
                    let turned = gpui_kit::Transformation::rotate(gpui_kit::percentage(delta));
                    glyph.with_transformation(turned)
                },
            )
            .into_any_element(),
        Mark::Available => frame()
            .child(glyph("download"))
            .child(badge(10.).top(dp(-4.)).right(dp(-4.)).bg(under))
            .child(badge(6.).top(dp(-2.)).right(dp(-2.)).bg(ink))
            .into_any_element(),
        Mark::Downloading => frame()
            .size(dp(32.))
            .flex()
            .items_center()
            .justify_center()
            .child(ring(percent, ink))
            .child(glyph("download"))
            .into_any_element(),
        Mark::Downloaded => frame()
            .child(glyph("rotate-cw-badged"))
            .child(
                badge(10.)
                    .right(dp(-4.))
                    .bottom(dp(-4.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(theme.foreground)
                    .child(icon("check-bold", dp(8.), theme.background)),
            )
            .into_any_element(),
        Mark::Everything => glyph("circle-arrow-up").into_any_element(),
    }
}

/// `resolveSidebarUpdatePresentation`.
fn mark_of(
    action: Action,
    is_downloading: bool,
    run: Option<bool>,
    updates_all: bool,
    turns: bool,
) -> Mark {
    if turns {
        return Mark::Checking;
    }
    match (is_downloading, run, action) {
        (true, ..) => Mark::Downloading,
        (_, Some(true), Action::Install) => Mark::Downloaded,
        (_, Some(_), _) => Mark::Everything,
        _ if updates_all => Mark::Everything,
        (_, _, Action::Install) => Mark::Downloaded,
        (_, _, Action::Download) => Mark::Available,
        (_, _, Action::None) => Mark::Idle,
    }
}

impl UpdatePill {
    pub fn new(session: Entity<Session>, cx: &mut Context<Self>) -> Self {
        let mut seen = session.read(cx).config_version;
        let mut watch = vec![cx.observe(&session, move |_, session, cx| {
            // A streaming thread changes the session all the time.
            let version = session.read(cx).config_version;
            let follows = of(cx).is_some_and(|all| all.read(cx).run.is_some());
            if follows || seen != version {
                seen = version;
                cx.notify();
            }
        })];
        if let Some(updates) = app_update::of(cx) {
            watch.push(cx.observe(&updates, |_, _, cx| cx.notify()));
        }
        if let Some(everything) = of(cx) {
            watch.push(
                cx.observe(&everything, |this, everything: Entity<Everything>, cx| {
                    if everything.read(cx).run.is_none() {
                        this.is_open = false;
                    }
                    cx.notify();
                }),
            );
        }
        Self {
            session,
            is_checking_providers: false,
            turns_since: None,
            turn_ends: None,
            is_open: false,
            hover: None,
            scroll: ScrollHandle::new(),
            room: Rc::default(),
            control: Rc::default(),
            tick: None,
            _watch: watch,
        }
    }

    /// Whether the check icon shows: until the turn it is in ends.
    fn turns(&mut self, is_checking: bool, cx: &mut Context<Self>) -> bool {
        if cx.reduce_motion() {
            self.turns_since = None;
            return is_checking;
        }
        if is_checking {
            self.turn_ends = None;
            self.turns_since.get_or_insert_with(Instant::now);
        } else if let (Some(since), None) = (self.turns_since, &self.turn_ends) {
            let spent = since.elapsed().as_millis() as u64;
            let left = Duration::from_millis(1000 - spent % 1000);
            self.turn_ends = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(left).await;
                let _ = this.update(cx, |this, cx| {
                    this.turns_since = None;
                    this.turn_ends = None;
                    cx.notify();
                });
            }));
        }
        self.turns_since.is_some()
    }

    /// Draws again after `every`, or no more.
    fn ticks(&mut self, every: Option<Duration>, cx: &mut Context<Self>) {
        if self.tick.as_ref().map(|(every, _)| *every) == every {
            return;
        }
        self.tick = every.map(|every| {
            let task = cx.spawn(async move |this, cx| {
                cx.background_executor().timer(every).await;
                let _ = this.update(cx, |this, cx| {
                    this.tick = None;
                    cx.notify();
                });
            });
            (every, task)
        });
    }

    /// Learns how much room the footer leaves, and where a popover hangs.
    pub fn probe(&self) -> impl IntoElement + use<> {
        let (room, control) = (self.room.clone(), self.control.clone());
        let read = move |bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App| {
            control.set(bounds);
            if room.replace(bounds.size.width) != bounds.size.width {
                window.defer(cx, |window, _| window.refresh());
            }
        };
        canvas(read, |_, (), _, _| {}).absolute().inset_0()
    }

    /// Hangs `content` on the control; a press elsewhere closes it.
    pub fn popover(
        &self,
        corner: Anchor,
        own: Anchor,
        content: impl IntoElement,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let control = self.control.clone();
        let surface = crate::ui::popup(theme)
            .child(content)
            .id("update-popover")
            .on_hover(cx.listener(|this, over: &bool, _, cx| {
                let follows = of(cx).is_some_and(|all| all.read(cx).run.is_some());
                if !follows {
                    this.hovered(*over, cx);
                }
            }))
            .on_mouse_down_out(cx.listener(
                move |this, event: &gpui_kit::MouseDownEvent, _, cx| {
                    // A press on the control is the control's to answer.
                    if !control.get().contains(&event.position) {
                        this.is_open = false;
                        cx.notify();
                    }
                },
            ));
        deferred(
            anchored()
                .attach(self.control.get(), corner)
                .anchor(own)
                .offset(point(px(0.), dp(-4.)))
                .child(crate::assets::base_text(div()).child(surface)),
        )
        .with_priority(1)
        .into_any_element()
    }

    /// The release notes open under a resting pointer, and wait a moment for it to reach them.
    fn hovered(&mut self, over: bool, cx: &mut Context<Self>) {
        if over == self.is_open {
            self.hover = None;
            return;
        }
        let wait = if over { OPEN_AFTER } else { CLOSE_AFTER };
        self.hover = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let _ = this.update(cx, |this, cx| {
                this.is_open = over;
                this.hover = None;
                cx.notify();
            });
        }));
    }

    fn pressed(&mut self, confirms: bool, cx: &mut Context<Self>) {
        if confirms {
            self.is_open = false;
            self.session.update(cx, |_, cx| cx.emit(OpenUpdates(None)));
            return;
        }
        let Some(updates) = app_update::of(cx) else {
            return;
        };
        let managed = managed_denial(self.session.read(cx));
        let checks = updates.read(cx).state.action() == Action::None;
        updates.update(cx, |updates, cx| updates.press(true, managed, cx));
        if checks {
            self.is_checking_providers = true;
            let checked = providers::check(&self.session, false, cx);
            cx.spawn(async move |this, cx| {
                checked.await;
                let _ = this.update(cx, |this, cx| {
                    this.is_checking_providers = false;
                    cx.notify();
                });
            })
            .detach();
            cx.notify();
        }
    }

    fn progress(
        &mut self,
        state: Option<&State>,
        mark: Mark,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let everything = of(cx)?;
        let everything = everything.read(cx);
        let run = everything.run.clone()?;
        let steps = run.views(self.session.read(cx));
        let is_downloading = state.is_some_and(|state| state.status == Status::Downloading);
        let percent = state.and_then(|state| state.download_percent);
        let app = run.app_version.is_some().then_some(match is_downloading {
            true => AppPart::Downloading(percent),
            false => AppPart::Waiting,
        });
        let every = match run.phase {
            Phase::Countdown(_) => Some(Duration::from_secs(1)),
            _ if steps.iter().any(|view| view.status.is_at_work()) => Some(Duration::from_secs(30)),
            _ => None,
        };
        self.ticks(every, cx);
        let (ink, under) = (theme.sidebar_foreground, theme.sidebar_control_surface);
        let icon = mark_icon(mark, percent.unwrap_or_default(), ink, under, theme, cx);
        Some(capsule::render(self, &run, &steps, app, icon, theme, cx))
    }
}

impl Render for UpdatePill {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = crate::ui::theme(cx).clone();
        let theme = &theme;
        let nothing = || div().flex_none();
        let updates = app_update::of(cx);
        let state = updates
            .as_ref()
            .map(|updates| updates.read(cx).state.clone());
        let is_pending = updates.is_some_and(|updates| updates.read(cx).is_busy());
        let action = state.as_ref().map_or(Action::None, State::action);
        let status = state
            .as_ref()
            .map_or(Status::Disabled, |state| state.status);
        let is_downloading = status == Status::Downloading;
        let is_checking = status == Status::Checking || self.is_checking_providers;
        let turns = self.turns(is_checking, cx);
        let session = self.session.read(cx);
        let view = View::update(None, session, cx);
        let managed = managed_denial(session);
        let runs = of(cx).and_then(|everything| {
            let run = &everything.read(cx).run;
            run.as_ref().map(|run| run.app_version.is_some())
        });
        let updates_all = view.has_updates() && !is_downloading;
        // An update of this app alone still asks first when it leaves machines behind.
        let confirms = updates_all
            || !is_downloading
                && action != Action::None
                && view.rows.iter().any(|row| row.skipped.is_some());
        let mark = mark_of(action, is_downloading, runs, updates_all, turns);
        if runs.is_some() {
            return self
                .progress(state.as_ref(), mark, theme, cx)
                .unwrap_or_else(nothing);
        }
        self.ticks(None, cx);
        let reason = state
            .as_ref()
            .map(|state| state.disabled_reason(managed.clone()));
        let shows = action != Action::None || updates_all || is_downloading;
        if !(shows || turns || matches!(reason, Some(None))) {
            return nothing();
        }
        let is_lit = shows && !turns;
        let can_check = state.as_ref().is_some_and(State::can_check);
        let is_off = turns || !updates_all && if shows { is_downloading } else { !can_check };
        let is_locked = is_off || is_pending;
        let tip: SharedString = match &state {
            _ if updates_all => view.summary.clone().into(),
            Some(state) if shows => state.tooltip(),
            None if shows => t("Update available").into(),
            _ if turns => t("Checking for updates…").into(),
            _ => t("Check for updates").into(),
        };
        // A failed check leaves nothing on offer, so the button says why.
        let detail = state
            .as_ref()
            .filter(|state| !shows && !turns && state.status == Status::Error);
        let detail = detail.map(|state| state.tooltip().to_string());
        let notes = state
            .as_ref()
            .filter(|state| shows && !state.release_notes.is_empty());
        if notes.is_none() {
            self.is_open = false;
        }
        let (rest, lit) = (theme.sidebar_icon, theme.sidebar_foreground);
        let ink = if is_lit { lit } else { rest };
        let hover = theme.sidebar_row_hover;
        let percent = state.as_ref().and_then(|state| state.download_percent);
        let focus = BoxShadow {
            color: theme.ring,
            offset: point(px(0.), px(0.)),
            blur_radius: px(0.),
            spread_radius: dp(2.),
            inset: true,
        };
        let button = div()
            .id("app-update")
            .relative()
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(dp(32.))
            .rounded_full()
            .tab_index(0)
            .focus_visible(move |style| style.shadow(vec![focus]))
            .when(is_lit, |button| button.bg(theme.sidebar_control_surface))
            .when(is_off && !is_lit, |button| button.opacity(0.6))
            .map(|button| match is_locked {
                true => button.cursor(gpui_kit::CursorStyle::OperationNotAllowed),
                false => button
                    .group(BUTTON)
                    .cursor_pointer()
                    .hover(move |style| style.bg(hover))
                    .on_click(cx.listener(move |this, _, _, cx| this.pressed(confirms, cx))),
            })
            .child(self.probe())
            .child(mark_icon(
                mark,
                percent.unwrap_or_default(),
                ink,
                theme.sidebar_control_surface,
                theme,
                cx,
            ));
        let button = match (notes.is_some(), detail) {
            (true, _) => button.on_hover(cx.listener(|this, over: &bool, _, cx| {
                this.hovered(*over, cx);
            })),
            (_, Some(detail)) => button.tip_lines(tip, vec![detail]),
            _ => button.tip(tip),
        };
        let popover = notes.filter(|_| self.is_open).map(|state| {
            let card = notes_card::card(state, &self.scroll, theme, window);
            let card = div().px_2().py_1().child(card);
            self.popover(Anchor::TopCenter, Anchor::BottomCenter, card, theme, cx)
        });
        div().flex_none().ml_auto().child(button).children(popover)
    }
}
