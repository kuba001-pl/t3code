//! The confirmation dialog (`ConfirmDialogHost.tsx` on `ui/alert-dialog.tsx`): a dimmed backdrop,
//! a centered `max-w-lg rounded-2xl` card with a title and description, and a footer with
//! Cancel and Confirm.

use std::rc::Rc;

use gpui_kit::{
    AnyElement, App, BoxShadow, FocusHandle, FontWeight, Hsla, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, Window, div, point, px,
};

use crate::theme::{RADIUS, RADIUS_2XL, Theme};

pub struct Confirm {
    pub title: SharedString,
    pub description: Option<SharedString>,
}

gpui_kit::actions!(confirm_dialog, [FocusOther]);

const CONTEXT: &str = "ConfirmDialog";

/// Tab inside the dialog: the window root binds Tab to its own focus traversal, which would
/// leave the dialog, so a nearer context takes it.
pub fn init(cx: &mut App) {
    cx.bind_keys([
        gpui_kit::KeyBinding::new("tab", FocusOther, Some(CONTEXT)),
        gpui_kit::KeyBinding::new("shift-tab", FocusOther, Some(CONTEXT)),
    ]);
}

/// The footer buttons' focus.
pub struct ConfirmFocus {
    pub cancel: FocusHandle,
    pub confirm: FocusHandle,
}

impl ConfirmFocus {
    pub fn new(cx: &mut App) -> Self {
        Self {
            cancel: cx.focus_handle(),
            confirm: cx.focus_handle(),
        }
    }
}

/// `focus-visible:ring-2 ring-inset ring-ring`; GPUI insets from the border box, so 2px clears
/// the 1px border at spread 3.
pub fn focus_ring(theme: &Theme) -> BoxShadow {
    BoxShadow {
        color: theme.primary,
        offset: point(px(0.), px(0.)),
        blur_radius: px(0.),
        spread_radius: px(3.),
        inset: true,
    }
}

/// `Button` at `size="default"` (`sm:h-8`, text-sm, medium).
fn footer_button(
    id: &'static str,
    label: &'static str,
    background: Hsla,
    border: Hsla,
    foreground: Hsla,
    hover: Hsla,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .h(px(32.))
        .px(px(11.))
        .rounded(RADIUS)
        .border_1()
        .border_color(border)
        .bg(background)
        .text_sm()
        .font_weight(FontWeight::MEDIUM)
        .text_color(foreground)
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .child(label)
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
    let border = if theme.is_dark() {
        gpui_kit::white().opacity(0.08)
    } else {
        theme.foreground.opacity(0.1)
    };
    // Every confirm the drawer raises is destructive (`variant="destructive"`).
    let (confirm_bg, confirm_fg, confirm_hover) = (
        theme.destructive,
        gpui_kit::white(),
        theme.destructive.opacity(0.9),
    );
    let outline_bg = if theme.is_dark() {
        theme.input.opacity(0.32)
    } else {
        theme.popover
    };
    let outline_hover = if theme.is_dark() {
        theme.input.opacity(0.64)
    } else {
        theme.accent.opacity(0.5)
    };
    let on_confirm = Rc::new(on_confirm);
    let cancel_backdrop = on_cancel.clone();
    let cancel_key = on_cancel.clone();
    let confirm_key = on_confirm.clone();
    let (cancel_focus, confirm_focus) = (focus.cancel.clone(), focus.confirm.clone());
    let pressed_confirm = focus.confirm.clone();
    let ring = |button: gpui_kit::Stateful<gpui_kit::Div>, handle: &FocusHandle| {
        button
            .track_focus(handle)
            .focus_visible(|style| style.shadow(vec![focus_ring(theme)]))
    };
    div()
        .id("confirm-dialog")
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .p_4()
        .bg(backdrop)
        .occlude()
        .on_mouse_down(gpui_kit::MouseButton::Left, move |_, window, cx| {
            cancel_backdrop(window, cx);
        })
        // The dialog keeps focus on its two buttons: Tab moves between them, Enter and Space
        // press the focused one, Escape cancels.
        .key_context(CONTEXT)
        .on_action(move |_: &FocusOther, window, cx| {
            let next = if cancel_focus.is_focused(window) {
                &confirm_focus
            } else {
                &cancel_focus
            };
            window.focus(next, cx);
        })
        .on_key_down(
            move |event, window, cx| match event.keystroke.key.as_str() {
                "escape" => cancel_key(window, cx),
                "enter" | "space" => {
                    cx.stop_propagation();
                    if pressed_confirm.is_focused(window) {
                        confirm_key(window, cx);
                    } else {
                        cancel_key(window, cx);
                    }
                }
                _ => {}
            },
        )
        .child(
            div()
                .id("confirm-dialog-card")
                .flex()
                .flex_col()
                .w_full()
                .max_w(px(512.))
                .rounded(RADIUS_2XL)
                .border_1()
                .border_color(border)
                // `dialog-glass` is background/80 over a 12px blur of the dimmed page, which is
                // the background again; GPUI has no backdrop blur and paints shadows under
                // translucent fills, so the surface is drawn opaque.
                .bg(theme.background)
                .shadow(vec![BoxShadow {
                    color: gpui_kit::black().opacity(0.65),
                    offset: point(px(0.), px(24.)),
                    blur_radius: px(64.),
                    spread_radius: px(-24.),
                    inset: false,
                }])
                .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .p_6()
                        .child(
                            div()
                                .text_xl()
                                .line_height(px(27.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .child(confirm.title.clone()),
                        )
                        .children(confirm.description.clone().map(|description| {
                            div()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child(description)
                        })),
                )
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap_2()
                        .px_6()
                        .py_4()
                        .border_t_1()
                        .border_color(theme.border)
                        .bg(theme.muted.opacity(0.72))
                        .rounded_b(RADIUS_2XL - px(1.))
                        .child(
                            ring(
                                footer_button(
                                    "confirm-cancel",
                                    "Cancel",
                                    outline_bg,
                                    theme.input,
                                    theme.foreground,
                                    outline_hover,
                                ),
                                &focus.cancel,
                            )
                            .on_click(move |_, window, cx| on_cancel(window, cx)),
                        )
                        .child(
                            ring(
                                footer_button(
                                    "confirm-ok",
                                    "Confirm",
                                    confirm_bg,
                                    confirm_bg,
                                    confirm_fg,
                                    confirm_hover,
                                ),
                                &focus.confirm,
                            )
                            .on_click(move |_, window, cx| on_confirm(window, cx)),
                        ),
                ),
        )
        .into_any_element()
}
