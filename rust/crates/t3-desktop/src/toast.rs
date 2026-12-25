//! Toasts (`components/ui/toast.tsx` on Base UI's toast manager): transient notices stacked in
//! the top-right corner, under the top bar. The newest is in front; older ones peek out 12px
//! below it, each 10% smaller, and the stack fans out while the pointer is over it. A toast
//! slides in from the right, leaves the same way, and closes itself after its timeout unless
//! the pointer rests on the stack.
//!
//! Anything can raise one with [`show`]; the workspace renders the stack. A toast animates
//! only while it enters or leaves, so an idle stack draws no frames.

use std::time::Duration;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Animation, AnimationExt as _, App, AppContext as _, Context, Entity, Global, Hsla,
    InteractiveElement, IntoElement, ParentElement, Render, SharedString,
    StatefulInteractiveElement, Styled, Task, Window, div, px,
};

use crate::i18n::t;
use crate::prefs::dp;
use crate::theme::{TOPBAR_HEIGHT, Theme, radius};
use crate::ui::Tipped as _;
use crate::ui::{icon, theme};

/// Base UI's default.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_millis(5000);
/// `[transition:transform_.5s_cubic-bezier(.22,1,.36,1)]`.
const MOTION: Duration = Duration::from_millis(500);
/// `--toast-inset` at `sm` and up.
const INSET: f32 = 32.;
/// `max-w-90`.
const WIDTH: f32 = 360.;
/// `--toast-gap` and `--toast-peek`.
const GAP: f32 = 12.;
/// Base UI's `limit`: older toasts beyond it leave.
const LIMIT: usize = 3;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A plain title, no icon ("Appearance: Dark").
    Plain,
    #[cfg_attr(not(automation), allow(dead_code))]
    Success,
    #[cfg_attr(not(automation), allow(dead_code))]
    Info,
    Loading,
    Warning,
    Error,
}

/// A button under the text (`actionProps`); running it closes the toast.
#[derive(Clone)]
pub struct Action {
    label: SharedString,
    run: std::rc::Rc<dyn Fn(&mut App)>,
}

/// A colour of the theme.
pub type Ink = fn(&Theme) -> Hsla;

#[derive(Clone)]
pub struct Toast {
    /// A toast with the id of one on screen replaces it (`toastManager.add({ id })`).
    pub id: Option<SharedString>,
    pub kind: Kind,
    pub title: SharedString,
    pub description: Option<SharedString>,
    /// Zero keeps the toast until it is dismissed.
    pub timeout: Duration,
    pub action: Option<Action>,
    /// An outline button before `action` (`secondaryActionProps`).
    pub second_action: Option<Action>,
    /// The buttons leave the toast up: what follows is shown in it.
    pub stays: bool,
    /// Drawn instead of the kind's own icon (`leadingIcon`).
    pub icon: Option<(&'static str, Ink)>,
}

impl Toast {
    pub fn new(kind: Kind, title: impl Into<SharedString>) -> Self {
        Self {
            id: None,
            kind,
            title: title.into(),
            description: None,
            timeout: DEFAULT_TIMEOUT,
            action: None,
            second_action: None,
            stays: false,
            icon: None,
        }
    }

    pub fn icon(mut self, name: &'static str, color: fn(&Theme) -> Hsla) -> Self {
        self.icon = Some((name, color));
        self
    }

    pub fn second_action(
        mut self,
        label: impl Into<SharedString>,
        run: impl Fn(&mut App) + 'static,
    ) -> Self {
        self.second_action = Some(Action {
            label: label.into(),
            run: std::rc::Rc::new(run),
        });
        self
    }

    pub fn stays(mut self) -> Self {
        self.stays = true;
        self
    }

    pub fn action(
        mut self,
        label: impl Into<SharedString>,
        run: impl Fn(&mut App) + 'static,
    ) -> Self {
        self.action = Some(Action {
            label: label.into(),
            run: std::rc::Rc::new(run),
        });
        self
    }

    pub fn id(mut self, id: impl Into<SharedString>) -> Self {
        self.id = Some(id.into());
        self
    }

    pub fn description(mut self, description: impl Into<SharedString>) -> Self {
        self.description = Some(description.into());
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

struct Live {
    key: u64,
    toast: Toast,
    /// Leaving: drawn sliding out until it is removed.
    leaving: bool,
    timer: Option<Task<()>>,
}

pub struct Toasts {
    live: Vec<Live>,
    next_key: u64,
    hovered: bool,
    /// The toast whose error text was just copied (its button shows a check).
    copied: Option<u64>,
}

/// How long the copy button shows its check (`useCopyToClipboard`).
const COPIED_FOR: Duration = Duration::from_millis(2000);

struct ToastsGlobal(gpui_kit::WeakEntity<Toasts>);
impl Global for ToastsGlobal {}

/// Raises a toast in the window's stack.
pub fn show(toast: Toast, cx: &mut App) {
    let Some(toasts) = cx
        .try_global::<ToastsGlobal>()
        .and_then(|global| global.0.upgrade())
    else {
        return;
    };
    toasts.update(cx, |toasts, cx| toasts.add(toast, cx));
}

/// Closes the toast with this id, if it is up.
pub fn dismiss(id: &str, cx: &mut App) {
    if let Some(toasts) = cx
        .try_global::<ToastsGlobal>()
        .and_then(|global| global.0.upgrade())
    {
        toasts.update(cx, |toasts, cx| {
            let key = toasts
                .live
                .iter()
                .find(|live| !live.leaving && live.toast.id.as_deref() == Some(id))
                .map(|live| live.key);
            if let Some(key) = key {
                toasts.close(key, cx);
            }
        });
    }
}

/// Whether the toast with this id is up.
pub fn is_up(id: &str, cx: &App) -> bool {
    cx.try_global::<ToastsGlobal>()
        .and_then(|global| global.0.upgrade())
        .is_some_and(|toasts| {
            let mut live = toasts.read(cx).live.iter();
            live.any(|live| !live.leaving && live.toast.id.as_deref() == Some(id))
        })
}

impl Toasts {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let this = cx.entity().downgrade();
        cx.set_global(ToastsGlobal(this));
        Self {
            live: Vec::new(),
            next_key: 0,
            hovered: false,
            copied: None,
        }
    }

    fn add(&mut self, toast: Toast, cx: &mut Context<Self>) {
        if let Some(id) = &toast.id
            && let Some(live) = self
                .live
                .iter_mut()
                .find(|live| !live.leaving && live.toast.id.as_ref() == Some(id))
        {
            // Same id: the content updates in place and the timeout starts over.
            live.toast = toast;
            let key = live.key;
            self.arm(key, cx);
            cx.notify();
            return;
        }
        self.next_key += 1;
        let key = self.next_key;
        self.live.push(Live {
            key,
            toast,
            leaving: false,
            timer: None,
        });
        self.arm(key, cx);
        let staying: Vec<u64> = self
            .live
            .iter()
            .filter(|live| !live.leaving)
            .map(|live| live.key)
            .collect();
        for key in staying.iter().take(staying.len().saturating_sub(LIMIT)) {
            self.close(*key, cx);
        }
        cx.notify();
    }

    /// Starts (or restarts) the toast's timeout, unless the pointer is on the stack.
    fn arm(&mut self, key: u64, cx: &mut Context<Self>) {
        let hovered = self.hovered;
        let Some(live) = self.live.iter_mut().find(|live| live.key == key) else {
            return;
        };
        if hovered || live.leaving || live.toast.timeout.is_zero() {
            live.timer = None;
            return;
        }
        let timeout = live.toast.timeout;
        live.timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(timeout).await;
            let _ = this.update(cx, |this, cx| this.close(key, cx));
        }));
    }

    pub fn close(&mut self, key: u64, cx: &mut Context<Self>) {
        let Some(live) = self.live.iter_mut().find(|live| live.key == key) else {
            return;
        };
        if live.leaving {
            return;
        }
        live.leaving = true;
        live.timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(MOTION).await;
            let _ = this.update(cx, |this, cx| {
                this.live.retain(|live| live.key != key);
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn copy(&mut self, key: u64, text: SharedString, cx: &mut Context<Self>) {
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text.to_string()));
        self.copied = Some(key);
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(COPIED_FOR).await;
            let _ = this.update(cx, |this, cx| {
                if this.copied == Some(key) {
                    this.copied = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub fn set_hovered(&mut self, hovered: bool, cx: &mut Context<Self>) {
        if self.hovered == hovered {
            return;
        }
        self.hovered = hovered;
        let keys: Vec<u64> = self.live.iter().map(|live| live.key).collect();
        for key in keys {
            self.arm(key, cx);
        }
        cx.notify();
    }
}

/// CSS `cubic-bezier(x1, y1, x2, y2)`: solves x(t) = progress by Newton's method, then y(t).
pub fn cubic_bezier(x1: f32, y1: f32, x2: f32, y2: f32) -> impl Fn(f32) -> f32 + Copy {
    move |progress: f32| {
        let curve = |a: f32, b: f32, t: f32| {
            let u = 1. - t;
            3. * u * u * t * a + 3. * u * t * t * b + t * t * t
        };
        let slope = |a: f32, b: f32, t: f32| {
            let u = 1. - t;
            3. * u * u * a + 6. * u * t * (b - a) + 3. * t * t * (1. - b)
        };
        let progress = progress.clamp(0., 1.);
        let mut t = progress;
        for _ in 0..8 {
            let error = curve(x1, x2, t) - progress;
            let d = slope(x1, x2, t);
            if error.abs() < 1e-4 || d.abs() < 1e-6 {
                break;
            }
            t = (t - error / d).clamp(0., 1.);
        }
        curve(y1, y2, t)
    }
}

fn kind_icon(kind: Kind, theme: &Theme) -> Option<(&'static str, Hsla)> {
    Some(match kind {
        Kind::Plain => return None,
        Kind::Success => ("circle-check", theme.success_foreground),
        Kind::Info => ("info", theme.info_foreground),
        Kind::Loading => ("loader-circle", theme.foreground.opacity(0.8)),
        Kind::Warning => ("triangle-alert", theme.warning),
        Kind::Error => ("circle-alert", theme.destructive),
    })
}

fn leading_icon(toast: &Toast, theme: &Theme) -> Option<(&'static str, Hsla)> {
    let own = toast.icon.map(|(name, color)| (name, color(theme)));
    own.or_else(|| kind_icon(toast.kind, theme))
}

impl Render for Toasts {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let stack = div()
            .id("toasts")
            .absolute()
            .top(TOPBAR_HEIGHT + dp(INSET))
            .right(dp(INSET))
            .w(dp(WIDTH))
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| this.set_hovered(*hovered, cx)));
        if self.live.is_empty() {
            return stack;
        }
        let ease = cubic_bezier(0.22, 1., 0.36, 1.);
        let front_height = self
            .live
            .iter()
            .rev()
            .find(|live| !live.leaving)
            .map_or(0., |live| toast_height(&live.toast));
        // Newest first: index 0 is in front, so it is painted last.
        let mut index = 0usize;
        let mut offset = 0f32;
        let mut cards = Vec::new();
        for live in self.live.iter().rev() {
            let front = index == 0;
            let fanned = self.hovered;
            // Collapsed, a back toast takes the front one's height and is scaled about its
            // centre, then pushed down so `--toast-peek` of it shows under the one before.
            let (top, scale, height) = if live.leaving || fanned {
                (offset, 1., None)
            } else {
                let scale = (1. - index as f32 * 0.1).max(0.);
                let shrink = 1. - scale;
                let top = index as f32 * GAP + 1.5 * shrink * front_height;
                (top, scale, (!front).then_some(front_height * scale))
            };
            let width = WIDTH * scale;
            let copied = self.copied == Some(live.key);
            let card = card(live, front || fanned, copied, &theme, cx)
                .absolute()
                .top(px(top))
                .left(dp((WIDTH - width) / 2.))
                .w(px(width))
                .when_some(height, |card, height| card.h(px(height)).overflow_hidden());
            // Enter and leave: slide in from the right edge, out the same way.
            let travel = WIDTH + INSET;
            let animated = if live.leaving {
                card.with_animation(
                    ("toast-out", live.key),
                    Animation::new(MOTION).with_easing(ease),
                    move |card, t| card.left(px(t * travel)).opacity(1. - t),
                )
                .into_any_element()
            } else {
                card.with_animation(
                    ("toast-in", live.key),
                    Animation::new(MOTION).with_easing(ease),
                    move |card, t| card.left(px((1. - t) * travel + (WIDTH - width) / 2.)),
                )
                .into_any_element()
            };
            cards.push(animated);
            if !live.leaving {
                index += 1;
                // A fanned stack lays the toasts out at their own heights; roughly one line each.
                offset += toast_height(&live.toast) + GAP;
            }
        }
        cards.reverse();
        // The stack's own box covers the cards, so the pointer resting on any of them holds it.
        let height = if self.hovered {
            offset
        } else {
            front_height + index.saturating_sub(1) as f32 * GAP
        };
        stack.children(cards).h(px(height))
    }
}

/// The card's height for the stack layout, assuming the title and description don't wrap.
fn toast_height(toast: &Toast) -> f32 {
    let lines = 1 + usize::from(toast.description.is_some());
    // `py-3`, the lines with `gap-0.5` between them, and the 1px border.
    let text = 20. * lines as f32 + 2. * (lines - 1) as f32 + 2.;
    // With an action: `py-2.5`, and a `gap-2` row of 24px buttons.
    text + if toast.action.is_some() { 52. } else { 24. }
}

fn card(
    live: &Live,
    content: bool,
    copied: bool,
    theme: &Theme,
    cx: &mut Context<Toasts>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let key = live.key;
    let toast = &live.toast;
    let close_hover = theme.popover;
    let close_hover_fg = theme.foreground;
    // `copyErrorText`: an error with a description gets a copy button at the end.
    let action = toast.action.clone();
    let stays = toast.stays;
    let second = toast.second_action.clone().map(|action| {
        (
            "toast-second-action",
            crate::ui::ButtonKind::Outline,
            action,
        )
    });
    let first =
        (action.clone()).map(|action| ("toast-action", crate::ui::ButtonKind::Primary, action));
    let buttons: Vec<_> = second.into_iter().chain(first).collect();
    // The web leaves the copy button out of the toasts that offer one action here.
    let copies = toast.kind == Kind::Error && buttons.len() != 1;
    let copy = (toast.description.clone().filter(|_| copies)).map(|text| {
        div()
            .id(("toast-copy", key))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(dp(20.))
            .rounded(dp(4.))
            .cursor_pointer()
            .tip(if copied {
                t("Copied error")
            } else {
                t("Copy error")
            })
            .on_click(cx.listener(move |this, _, _, cx| this.copy(key, text.clone(), cx)))
            .child(if copied {
                icon("check", dp(12.), theme.success_foreground)
            } else {
                icon("copy", dp(12.), theme.muted_foreground.opacity(0.8))
            })
    });
    let (copy, inline_copy) = if buttons.is_empty() {
        (copy, None)
    } else {
        (None, copy)
    };
    let trailing = copy.is_some();
    div()
        .id(("toast", key))
        .rounded(radius())
        .border_1()
        .border_color(theme.foreground.opacity(0.1))
        .bg(theme.glass)
        .shadow_xl()
        .map(crate::ui::css_blur)
        .text_sm()
        .text_color(theme.foreground)
        .child(
            div()
                .flex()
                .items_center()
                .gap(dp(6.))
                .pl(dp(14.))
                .pr(dp(if trailing { 24. } else { 14. }))
                .map(|body| {
                    if action.is_some() {
                        body.flex_col().items_stretch().gap_2().py(dp(10.))
                    } else {
                        body.py_3()
                    }
                })
                .when(!content, |body| body.opacity(0.))
                .child(
                    div()
                        .flex()
                        .flex_1()
                        .min_w_0()
                        .flex_col()
                        .gap(dp(2.))
                        .child(
                            div()
                                .flex()
                                .gap_2()
                                .when(!trailing, Styled::pr_6)
                                .children(leading_icon(toast, theme).map(|(name, color)| {
                                    div().flex().items_center().h(dp(20.)).child(icon(
                                        name,
                                        dp(16.),
                                        color,
                                    ))
                                }))
                                .child(
                                    div()
                                        .min_w_0()
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .line_height(dp(20.))
                                        .child(toast.title.clone()),
                                ),
                        )
                        .children(toast.description.clone().map(|description| {
                            div()
                                .min_w_0()
                                .line_height(dp(20.))
                                .text_color(theme.muted_foreground)
                                .child(description)
                        })),
                )
                .when(!buttons.is_empty(), |body| {
                    body.child(
                        div()
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap_2()
                            .children(inline_copy)
                            .children(buttons.into_iter().map(|(id, kind, action)| {
                                crate::ui::button((id, key), action.label, kind, theme)
                                    .h(dp(24.))
                                    // The outline's border is outside its padding.
                                    .px(dp(if kind == crate::ui::ButtonKind::Outline {
                                        7.
                                    } else {
                                        8.
                                    }))
                                    .text_xs()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if stays {
                                            // It may raise a toast, which this stack then takes.
                                            let run = action.run.clone();
                                            cx.defer(move |cx| run(cx));
                                        } else {
                                            (action.run)(cx);
                                            this.close(key, cx);
                                        }
                                    }))
                            })),
                    )
                })
                .children(copy),
        )
        // The corner dismiss orb (`toastCornerOrbClass`).
        .child(
            div()
                .id(("toast-close", key))
                .absolute()
                .top(dp(-6.))
                .right(dp(-6.))
                .flex()
                .items_center()
                .justify_center()
                .size(dp(24.))
                .rounded_full()
                .border_1()
                .border_color(theme.border.opacity(0.6))
                .bg(theme.popover.opacity(0.92))
                .shadow_sm()
                .map(crate::ui::css_blur)
                .text_color(theme.muted_foreground)
                .cursor_pointer()
                .hover(move |style| style.bg(close_hover).text_color(close_hover_fg))
                .when(!content, Styled::invisible)
                .child(
                    gpui_kit::svg()
                        .path("icons/x.svg")
                        .size(dp(12.))
                        .text_color(theme.muted_foreground),
                )
                .on_click(cx.listener(move |this, _, _, cx| this.close(key, cx))),
        )
}

/// A toast stack entity for the workspace to render.
pub fn stack(cx: &mut App) -> Entity<Toasts> {
    cx.new(Toasts::new)
}

#[cfg(test)]
mod tests {
    use super::cubic_bezier;

    #[test]
    fn the_toast_curve_matches_css() {
        let ease = cubic_bezier(0.22, 1., 0.36, 1.);
        assert!(ease(0.).abs() < 1e-3);
        assert!((ease(1.) - 1.).abs() < 1e-3);
        // A strong ease-out: most of the travel happens early.
        assert!(ease(0.25) > 0.6);
    }
}
