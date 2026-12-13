//! The confirmation dialog (`ConfirmDialogHost.tsx` on `ui/alert-dialog.tsx`): a dimmed backdrop,
//! a centered `max-w-lg rounded-2xl` card with a title and description, and a footer with
//! Cancel and Confirm.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, BoxShadow, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, div, point, px,
};

use crate::theme::{RADIUS, RADIUS_2XL, Theme};

pub struct Confirm {
    pub title: SharedString,
    pub description: Option<SharedString>,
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
    theme: &Theme,
    on_cancel: impl Fn(&mut Window, &mut App) + 'static,
    on_confirm: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let on_cancel = std::rc::Rc::new(on_cancel);
    let backdrop = theme
        .background
        .opacity(if theme.is_dark() { 0.64 } else { 0.6 });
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
    let cancel_backdrop = on_cancel.clone();
    let cancel_key = on_cancel.clone();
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
        .on_key_down(move |event, window, cx| {
            if event.keystroke.key == "escape" {
                cancel_key(window, cx);
            }
        })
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
                            footer_button(
                                "confirm-cancel",
                                "Cancel",
                                outline_bg,
                                theme.input,
                                theme.foreground,
                                outline_hover,
                            )
                            .on_click(move |_, window, cx| on_cancel(window, cx)),
                        )
                        .child(
                            footer_button(
                                "confirm-ok",
                                "Confirm",
                                confirm_bg,
                                confirm_bg,
                                confirm_fg,
                                confirm_hover,
                            )
                            .when(true, |button| {
                                button.on_click(move |_, window, cx| on_confirm(window, cx))
                            }),
                        ),
                ),
        )
        .into_any_element()
}
