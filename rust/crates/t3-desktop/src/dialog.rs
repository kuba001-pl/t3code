//! The confirmation dialog (`ConfirmDialogHost.tsx` on `ui/alert-dialog.tsx`): a dimmed backdrop,
//! a centered `max-w-lg rounded-2xl` card with a title and description, and a footer with
//! Cancel and Confirm; and the frame of the app's other dialogs (`ui/dialog.tsx`).

use std::rc::Rc;

use gpui_kit::{
    AnyElement, App, BoxShadow, Div, FocusHandle, FontWeight, Hsla, InteractiveElement,
    IntoElement, ParentElement, SharedString, Stateful, StatefulInteractiveElement, Styled, Window,
    div, point, px,
};

use gpui_kit::prelude::FluentBuilder as _;

use crate::i18n::t;
use crate::prefs::dp;
use crate::theme::{Theme, radius, radius_2xl};

#[derive(Default)]
pub struct Confirm {
    pub title: SharedString,
    pub description: Option<SharedString>,
    /// The answer's own button instead of the destructive "Confirm".
    pub action: Option<Action>,
    /// A `destructive-outline` answer between Cancel and that one.
    pub other: Option<Other>,
}

pub struct Other {
    pub label: &'static str,
    pub disabled: bool,
    pub run: Rc<dyn Fn(&mut App)>,
}

#[derive(Clone, Copy)]
pub struct Action {
    pub label: &'static str,
    pub destructive: bool,
    /// `size="sm"`.
    pub small: bool,
}

/// A dialog in [`Frame`] closed itself; the workspace drops it and restores the focus.
pub struct Dismissed;

gpui_kit::actions!(confirm_dialog, [FocusNext, FocusPrevious]);

const CONTEXT: &str = "ConfirmDialog";

/// Tab inside the dialog: the window root binds Tab to its own focus traversal, which would
/// leave the dialog, so a nearer context takes it.
pub fn init(cx: &mut App) {
    cx.bind_keys([
        gpui_kit::KeyBinding::new("tab", FocusNext, Some(CONTEXT)),
        gpui_kit::KeyBinding::new("shift-tab", FocusPrevious, Some(CONTEXT)),
    ]);
}

/// The footer buttons' focus.
pub struct ConfirmFocus {
    pub cancel: FocusHandle,
    pub other: FocusHandle,
    pub confirm: FocusHandle,
}

impl ConfirmFocus {
    pub fn new(cx: &mut App) -> Self {
        Self {
            cancel: cx.focus_handle(),
            other: cx.focus_handle(),
            confirm: cx.focus_handle(),
        }
    }
}

/// Keeps Tab and Shift+Tab on a dialog's controls, in order and around the ends.
pub fn trap_focus<E: InteractiveElement>(root: E, stops: Vec<FocusHandle>) -> E {
    let stops = Rc::new(stops);
    let step = move |back: bool, window: &mut Window, cx: &mut App| {
        let len = stops.len();
        let at = stops.iter().position(|stop| stop.is_focused(window));
        let next = match at {
            Some(at) if back => (at + len - 1) % len,
            Some(at) => (at + 1) % len,
            None if back => len - 1,
            None => 0,
        };
        if let Some(stop) = stops.get(next) {
            window.focus(stop, cx);
        }
    };
    let previous = step.clone();
    root.key_context(CONTEXT)
        .on_action(move |_: &FocusNext, window, cx| step(false, window, cx))
        .on_action(move |_: &FocusPrevious, window, cx| previous(true, window, cx))
}

/// The same for a dialog that does not list its controls: whatever takes the focus inside it.
/// The first control has it when the dialog opens.
pub fn hold_focus(
    root: Stateful<Div>,
    id: SharedString,
    window: &mut Window,
    cx: &mut App,
) -> Stateful<Div> {
    let focus = window.use_keyed_state(id, cx, |window, cx| {
        let focus = cx.focus_handle();
        let first = focus.clone();
        window.defer(cx, move |window, cx| {
            if !first.contains_focused(window, cx) {
                window.focus(&first, cx);
                window.focus_next(cx);
            }
        });
        focus
    });
    let focus = focus.read(cx).clone();
    let (next, previous) = (focus.clone(), focus.clone());
    root.track_focus(&focus)
        .tab_group()
        .key_context(CONTEXT)
        .on_action(move |_: &FocusNext, window, cx| {
            window.focus_next(cx);
            if !next.contains_focused(window, cx) {
                window.focus(&next, cx);
                window.focus_next(cx);
            }
        })
        .on_action(move |_: &FocusPrevious, window, cx| {
            window.focus_prev(cx);
            let left = !previous.contains_focused(window, cx) || previous.is_focused(window);
            if left && let Some(last) = last_inside(&previous, window, cx) {
                window.focus(&last, cx);
            }
        })
}

fn last_inside(root: &FocusHandle, window: &mut Window, cx: &mut App) -> Option<FocusHandle> {
    let mut last: Option<FocusHandle> = None;
    window.focus(root, cx);
    for _ in 0..1000 {
        window.focus_next(cx);
        let Some(focused) = window.focused(cx).filter(|to| root.contains(to, window)) else {
            break;
        };
        if focused == *root || last.as_ref() == Some(&focused) {
            break;
        }
        last = Some(focused);
    }
    last
}

/// `DIALOG_POPUP_CLASS`: the rounded, bordered, shadowed surface. A press on it is not one on the
/// backdrop.
pub fn card(theme: &Theme) -> Div {
    div()
        .w_full()
        .rounded(radius_2xl())
        .border_1()
        .border_color(if theme.is_dark() {
            gpui_kit::white().opacity(0.08)
        } else {
            theme.foreground.opacity(0.1)
        })
        // `dialog-glass` is background/80 over a 12px blur of the dimmed page, which is the
        // background again; GPUI has no backdrop blur and paints shadows under translucent
        // fills, so the surface is drawn opaque.
        .bg(theme.background)
        .shadow(vec![crate::ui::css_shadow(
            gpui_kit::black().opacity(0.65),
            24.,
            64.,
            -24.,
        )])
        .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
}

/// A `DialogPopup` with a header, a `DialogPanel` and a `DialogFooter`.
#[derive(Default)]
pub struct Frame {
    pub id: &'static str,
    pub width: f32,
    /// A 16px glyph before the title.
    pub icon: Option<&'static str>,
    /// A mark of its own there.
    pub mark: Option<AnyElement>,
    pub title: SharedString,
    pub description: Option<SharedString>,
    /// Under the description, above the scrolling body.
    pub header: Option<AnyElement>,
    pub max_height: Option<f32>,
    /// Tab's order.
    pub stops: Vec<FocusHandle>,
    /// A press outside leaves the dialog open (`disablePointerDismissal`).
    pub keep_open: bool,
    /// The footer is a [`bare_footer`].
    pub bare_footer: bool,
    /// Only a header and a footer.
    pub no_panel: bool,
    /// A `WizardPanel` in place of the body's own.
    pub panel: Option<AnyElement>,
}

impl Frame {
    /// `on_close` runs for the backdrop, Escape and the close button.
    pub fn render(
        self,
        body: impl IntoElement,
        footer: impl IntoElement,
        theme: &Theme,
        on_close: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Stateful<Div> {
        let on_close = Rc::new(on_close);
        let (backdrop, escape) = (on_close.clone(), on_close.clone());
        let accent = theme.accent;
        let padded = !self.no_panel && self.panel.is_none();
        let root = div()
            .id(self.id)
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .p_4()
            .bg(crate::ui::backdrop(theme))
            .child(crate::ui::frost())
            .occlude()
            .when(!self.keep_open, |root| {
                root.on_mouse_down(gpui_kit::MouseButton::Left, move |_, window, cx| {
                    backdrop(window, cx);
                })
            })
            .on_key_down(move |event, window, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    escape(window, cx);
                }
            });
        trap_focus(root, self.stops).child(
            card(theme)
                .relative()
                .flex()
                .flex_col()
                .max_w(px(self.width))
                .map(|card| match self.max_height {
                    Some(height) => card.max_h(dp(height)),
                    None => card.max_h_full(),
                })
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .flex_col()
                        .gap_2()
                        .p_6()
                        .when(!self.no_panel, Styled::pb_3)
                        .child(
                            // `leading-snug` is 27.5px; the browser's fractional layout paints
                            // the card one row taller than 27.5 does here.
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .text_xl()
                                .line_height(dp(28.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .children(
                                    self.icon.map(|name| {
                                        crate::ui::icon(name, dp(16.), theme.foreground)
                                    }),
                                )
                                .children(self.mark)
                                .child(self.title),
                        )
                        .children(self.description.map(|description| {
                            div()
                                .text_sm()
                                .line_height(dp(20.))
                                .text_color(theme.muted_foreground)
                                .child(description)
                        }))
                        .children(self.header),
                )
                .children(self.panel)
                .when(padded, |card| {
                    card.child(
                        div()
                            .id("dialog-panel")
                            .flex()
                            .flex_col()
                            .min_h_0()
                            .overflow_y_scroll()
                            .px_6()
                            .pt_1()
                            .pb(dp(if self.bare_footer { 4. } else { 24. }))
                            .child(body),
                    )
                })
                .child(footer)
                .child(
                    div()
                        .id("dialog-close")
                        .absolute()
                        .top_2()
                        .right_2()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(dp(32.))
                        .rounded(radius())
                        .cursor_pointer()
                        .hover(move |style| style.bg(accent))
                        .child(crate::ui::icon("x", dp(16.), theme.muted_foreground))
                        .on_click(move |_, window, cx| on_close(window, cx)),
                ),
        )
    }
}

/// `DialogFooter variant="bare"`.
pub fn bare_footer() -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_end()
        .gap_2()
        .px_6()
        .py_4()
}

/// `DialogFooter`.
pub fn footer(theme: &Theme) -> Div {
    bare_footer()
        .border_t_1()
        .border_color(theme.border)
        .bg(theme.muted.opacity(0.72))
        .rounded_b(radius_2xl() - px(1.))
}

/// A `Button` with its focus ring.
pub fn focusable(button: Stateful<Div>, focus: &FocusHandle, theme: &Theme) -> Stateful<Div> {
    let ring = focus_ring(theme);
    button
        .track_focus(focus)
        .focus_visible(move |style| style.shadow(vec![ring]))
}

/// The footer's `Button variant="outline"` that cancels.
pub fn cancel_button(small: bool, focus: &FocusHandle, theme: &Theme) -> Stateful<Div> {
    outline_button(small, "dialog-cancel", t("Cancel"), focus, theme)
}

/// Another `Button variant="outline"` in a footer.
pub fn outline_button(
    small: bool,
    id: &'static str,
    label: impl Into<SharedString>,
    focus: &FocusHandle,
    theme: &Theme,
) -> Stateful<Div> {
    let hover = if theme.is_dark() {
        theme.input.opacity(0.64)
    } else {
        theme.accent.opacity(0.5)
    };
    focusable(
        footer_button(
            small,
            id,
            label,
            crate::settings::widgets::outline_bg(theme),
            theme.input,
            theme.foreground,
            hover,
        ),
        focus,
        theme,
    )
}

/// The footer's primary `Button`; faded and inert while `disabled`.
pub fn submit_button(
    small: bool,
    label: impl Into<SharedString>,
    disabled: bool,
    focus: &FocusHandle,
    theme: &Theme,
) -> Stateful<Div> {
    // CSS `opacity-64` fades the button as one picture; GPUI fades fill and label apart.
    let mix = |color: Hsla| {
        if disabled {
            theme.background.blend(color.opacity(0.64))
        } else {
            color
        }
    };
    let fill = mix(theme.primary);
    let button = footer_button(
        small,
        "dialog-submit",
        label,
        fill,
        fill,
        mix(theme.primary_foreground),
        if disabled { fill } else { theme.primary_hover },
    );
    if disabled {
        button.cursor_default()
    } else {
        focusable(button, focus, theme)
    }
}

/// `focus-visible:ring-2 ring-inset ring-ring`; GPUI insets from the border box, so 2px clears
/// the 1px border at spread 3.
pub fn focus_ring(theme: &Theme) -> BoxShadow {
    BoxShadow {
        color: theme.primary,
        offset: point(px(0.), px(0.)),
        blur_radius: px(0.),
        spread_radius: dp(3.),
        inset: true,
    }
}

/// `Button` at `size="default"` (`sm:h-8`, text-sm, medium), or `sm` (28px).
fn footer_button(
    small: bool,
    id: &'static str,
    label: impl Into<SharedString>,
    background: Hsla,
    border: Hsla,
    foreground: Hsla,
    hover: Hsla,
) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .h(dp(if small { 28. } else { 32. }))
        .px(dp(if small { 9. } else { 11. }))
        .rounded(radius())
        .border_1()
        .border_color(border)
        .bg(background)
        .text_sm()
        .font_weight(FontWeight::MEDIUM)
        .text_color(foreground)
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .child(label.into())
}

pub fn render(
    confirm: &Confirm,
    focus: &ConfirmFocus,
    theme: &Theme,
    on_cancel: impl Fn(&mut Window, &mut App) + 'static,
    on_confirm: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let on_cancel = Rc::new(on_cancel);
    let backdrop = crate::ui::backdrop(theme);
    let action = confirm.action.as_ref();
    let small = action.is_some_and(|action| action.small);
    let label = action.map_or(t("Confirm"), |action| action.label);
    let (fill, hover, ink) = if action.is_none_or(|action| action.destructive) {
        let red = theme.destructive;
        (red, red.opacity(0.9), gpui_kit::white())
    } else {
        (theme.primary, theme.primary_hover, theme.primary_foreground)
    };
    let on_confirm = Rc::new(on_confirm);
    let cancel_backdrop = on_cancel.clone();
    let cancel_key = on_cancel.clone();
    let confirm_key = on_confirm.clone();
    let pressed_confirm = focus.confirm.clone();
    let other = confirm.other.as_ref().map(|other| {
        let (close, run) = (on_cancel.clone(), other.run.clone());
        let answer = Rc::new(move |window: &mut Window, cx: &mut App| {
            close(window, cx);
            run(cx);
        });
        (other, answer)
    });
    let pressed_other = other
        .as_ref()
        .filter(|(other, _)| !other.disabled)
        .map(|(_, answer)| (focus.other.clone(), answer.clone()));
    let mut stops = vec![focus.cancel.clone()];
    stops.extend(pressed_other.as_ref().map(|(handle, _)| handle.clone()));
    stops.push(focus.confirm.clone());
    let root = div()
        .id("confirm-dialog")
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .p_4()
        .bg(backdrop)
        .child(crate::ui::frost())
        .occlude()
        .on_mouse_down(gpui_kit::MouseButton::Left, move |_, window, cx| {
            cancel_backdrop(window, cx);
        })
        // Enter and Space press the focused button, Escape cancels.
        .on_key_down(
            move |event, window, cx| match event.keystroke.key.as_str() {
                "escape" => cancel_key(window, cx),
                "enter" | "space" => {
                    cx.stop_propagation();
                    if pressed_confirm.is_focused(window) {
                        confirm_key(window, cx);
                    } else if let Some((_, answer)) = pressed_other
                        .as_ref()
                        .filter(|(handle, _)| handle.is_focused(window))
                    {
                        answer(window, cx);
                    } else {
                        cancel_key(window, cx);
                    }
                }
                _ => {}
            },
        );
    trap_focus(root, stops)
        .child(
            card(theme)
                .flex()
                .flex_col()
                .max_w(dp(512.))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .p_6()
                        .child(
                            div()
                                .text_xl()
                                .line_height(dp(27.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .child(confirm.title.clone()),
                        )
                        .children(confirm.description.clone().map(|description| {
                            div()
                                .text_sm()
                                .line_height(dp(20.))
                                .text_color(theme.muted_foreground)
                                .child(description)
                        })),
                )
                .child(
                    footer(theme)
                        .child(
                            cancel_button(small, &focus.cancel, theme)
                                .on_click(move |_, window, cx| on_cancel(window, cx)),
                        )
                        .children(other.map(|(other, answer)| {
                            let button = footer_button(
                                small,
                                "confirm-other",
                                other.label,
                                crate::settings::widgets::outline_bg(theme),
                                theme.input,
                                theme.error_foreground,
                                theme.destructive.opacity(0.04),
                            );
                            if other.disabled {
                                button.opacity(0.64).cursor_default()
                            } else {
                                focusable(button, &focus.other, theme)
                                    .on_click(move |_, window, cx| answer(window, cx))
                            }
                        }))
                        .child(
                            focusable(
                                footer_button(small, "confirm-ok", label, fill, fill, ink, hover),
                                &focus.confirm,
                                theme,
                            )
                            .on_click(move |_, window, cx| on_confirm(window, cx)),
                        ),
                ),
        )
        .into_any_element()
}
