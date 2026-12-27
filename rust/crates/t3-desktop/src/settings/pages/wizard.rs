//! Dialogs a settings page opens over the settings modal (`ui/dialog.tsx`, `ui/wizard.tsx`):
//! the dimmed backdrop, the `rounded-2xl` glass card, the header with its step strip, the
//! panel and the footer buttons.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px,
};
use serde_json::Value;

use crate::prefs::dp;
use crate::settings::SettingsView;
use crate::settings::widgets;
use crate::theme::{Theme, radius, radius_2xl};
use crate::ui::icon;

/// Opens a dialog by kind, kept in `view.scratch["dialog"]`.
pub fn open(view: &mut SettingsView, kind: &str, cx: &mut Context<SettingsView>) {
    view.scratch.insert("dialog".into(), Value::from(kind));
    cx.notify();
}

/// Closes the dialog and drops its draft state (`dialog*` keys and `dialog-` inputs).
pub fn close(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    if view.links.is_busy() || view.voice.is_busy() {
        return;
    }
    view.links.close();
    view.voice.close_dialog();
    view.rows = super::row_layout::Editor::default();
    view.scratch.retain(|key, _| !key.starts_with("dialog"));
    view.inputs.retain(|key, _| !key.starts_with("dialog-"));
    if view.alone {
        cx.emit(crate::settings::SettingsEvent::Close);
    }
    cx.notify();
}

pub fn kind(view: &SettingsView) -> Option<String> {
    view.scratch
        .get("dialog")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// The dialog over the settings modal, if a page opened one.
pub fn overlay(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Option<AnyElement> {
    let kind = kind(view)?;
    let card = match kind.as_str() {
        "add-provider" => super::add_provider::render(view, theme, window, cx),
        super::row_layout::DIALOG => super::row_layout::dialog(view, theme, window, cx),
        "theme-remove" => super::theme_collection::remove_dialog(view, theme, cx),
        other => super::dialogs::render(other, view, theme, window, cx)?,
    };
    let root = div().id("settings-dialog");
    let id = SharedString::from(format!("settings-dialog:{kind}"));
    Some(
        crate::dialog::hold_focus(root, id, window, cx)
            .absolute()
            .inset_0()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .p_4()
            .bg(crate::ui::backdrop(theme))
            .child(crate::ui::frost())
            .occlude()
            // The dialog sits beside the settings popup, so its fields' keys never reach the
            // popup's handler: Esc closes an open menu, else the dialog alone.
            .capture_key_down(
                cx.listener(|this, event: &gpui_kit::KeyDownEvent, window, cx| {
                    if this.select_key(&event.keystroke, cx) || event.keystroke.key != "escape" {
                        return;
                    }
                    cx.stop_propagation();
                    if this.rows.cancel(cx) || this.open_menu.take().is_some() {
                        cx.notify();
                    } else {
                        close(this, cx);
                        window.focus(&this.focus_handle_of(), cx);
                    }
                }),
            )
            .on_mouse_down(
                gpui_kit::MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    close(this, cx);
                }),
            )
            .child(card)
            .into_any_element(),
    )
}

/// `DialogPopup` (`max-w-lg`, or `max-w-xl` / `max-w-3xl` for wizards), with its close button.
pub fn card(
    id: &str,
    max_width: f32,
    children: Vec<AnyElement>,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    alert_card(id, max_width, children, theme)
        .child(
            div().absolute().top_2().right_2().child(
                widgets::ghost_button(
                    SharedString::from(format!("{id}-close")),
                    Some("x"),
                    None,
                    32.,
                    theme,
                )
                .on_click(cx.listener(|this, _, _, cx| close(this, cx))),
            ),
        )
        .into_any_element()
}

/// `AlertDialogPopup`: the card without a close button.
pub fn alert_card(
    id: &str,
    max_width: f32,
    children: Vec<AnyElement>,
    theme: &Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let border = if theme.is_dark() {
        gpui_kit::white().opacity(0.08)
    } else {
        theme.foreground.opacity(0.1)
    };
    div()
        .id(SharedString::from(id.to_owned()))
        .relative()
        .flex()
        .flex_col()
        .w_full()
        .max_w(dp(max_width))
        .max_h_full()
        .rounded(radius_2xl())
        .border_1()
        .border_color(border)
        // `dialog-glass` over the dimmed page reads as the background.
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
        .children(children)
}

/// `DialogHeader` / `WizardHeader`: title, description, then the step strip.
pub fn header(
    title: &str,
    description: Option<AnyElement>,
    steps: Option<AnyElement>,
    theme: &Theme,
) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .p_6()
        .pb_3()
        .child(
            div()
                .text_xl()
                .line_height(dp(28.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child(title.to_owned()),
        )
        .children(description.map(|description| {
            div()
                .text_sm()
                .line_height(dp(20.))
                .text_color(theme.muted_foreground)
                .child(description)
        }))
        .children(steps)
        .into_any_element()
}

pub type OnStep<T = SettingsView> = std::rc::Rc<dyn Fn(&mut T, usize, &mut Context<T>)>;

/// `WizardSteps`: numbered steps, the current one raised; earlier ones checked.
pub fn steps<T: 'static>(
    id: &str,
    labels: &[&str],
    current: usize,
    on_step: Option<OnStep<T>>,
    theme: &Theme,
    cx: &mut Context<T>,
) -> AnyElement {
    let dark = theme.is_dark();
    let ring = if dark {
        gpui_kit::white().opacity(0.05)
    } else {
        gpui_kit::black().opacity(0.05)
    };
    div()
        .flex()
        .gap_1()
        // `ring-1` lies outside the box.
        .m(px(-1.))
        .p_1()
        .rounded(dp(12.))
        .border_1()
        .border_color(ring)
        .bg(if dark {
            gpui_kit::white().opacity(0.04)
        } else {
            theme.background
        })
        .children(labels.iter().enumerate().map(|(index, label)| {
            let done = index < current;
            let active = index == current;
            let badge = div()
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .size(dp(20.) + px(2.))
                .m(px(-1.))
                .rounded_full()
                .border_1()
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .map(|badge| {
                    if done {
                        badge
                            .bg(theme.primary)
                            .border_color(theme.primary)
                            .child(icon("check", dp(16.), theme.primary_foreground))
                    } else if active {
                        badge
                            .bg(widgets::fade(theme.primary, 0.1))
                            .border_color(widgets::fade(theme.primary, 0.3))
                            .text_color(theme.primary)
                            .child((index + 1).to_string())
                    } else {
                        badge
                            .bg(if dark {
                                gpui_kit::white().opacity(0.05)
                            } else {
                                theme.card
                            })
                            .border_color(if dark {
                                gpui_kit::white().opacity(0.1)
                            } else {
                                gpui_kit::black().opacity(0.1)
                            })
                            .text_color(theme.muted_foreground)
                            .child((index + 1).to_string())
                    }
                });
            let on_step = on_step.clone();
            let card = theme.card;
            div()
                .id(SharedString::from(format!("{id}-step-{index}")))
                .flex()
                .flex_1()
                .min_w_0()
                .items_center()
                .gap_2()
                .px(dp(9.))
                .py(dp(7.))
                .rounded(dp(8.))
                .border_1()
                .when(active, |step| step.bg(theme.card).border_color(ring))
                .when(!active, |step| {
                    step.border_color(gpui_kit::transparent_black())
                })
                .when_some(on_step, |step, on_step| {
                    step.cursor_pointer()
                        .hover(move |style| style.bg(card))
                        .on_click(cx.listener(move |this, _, _, cx| on_step(this, index, cx)))
                })
                .child(badge)
                .child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_sm()
                        .line_height(dp(20.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if active {
                            theme.foreground
                        } else {
                            theme.muted_foreground
                        })
                        .child((*label).to_owned()),
                )
        }))
        .into_any_element()
}

/// `WizardPanel`: the inset content well (`px-6 py-5`).
pub fn panel(id: &str, content: impl IntoElement, theme: &Theme) -> AnyElement {
    let dark = theme.is_dark();
    div()
        .id(SharedString::from(format!("{id}-panel")))
        .flex()
        .flex_col()
        .min_h_0()
        .flex_shrink(1.)
        .overflow_y_scroll()
        .my(px(-1.))
        .border_t_1()
        .border_b_1()
        .border_color(if dark {
            gpui_kit::white().opacity(0.05)
        } else {
            gpui_kit::black().opacity(0.05)
        })
        .bg(if dark {
            gpui_kit::white().opacity(0.02)
        } else {
            widgets::fade(theme.background, 0.8)
        })
        .child(div().px_6().py_5().child(content))
        .into_any_element()
}

/// `DialogPanel` between a header and a bare footer: it scrolls on the card itself, and its rows
/// fade at the edges.
pub fn scroll_panel(
    id: &str,
    scroll: &gpui_kit::ScrollHandle,
    content: impl IntoElement,
    theme: &Theme,
) -> AnyElement {
    let group = SharedString::from(format!("{id}-panel"));
    div()
        .group(group.clone())
        .relative()
        .flex()
        .flex_col()
        .min_h_0()
        .flex_shrink(1.)
        .child(
            div()
                .id(group.clone())
                .min_h_0()
                .overflow_y_scroll()
                .track_scroll(scroll)
                .child(div().px_6().py_1().child(content)),
        )
        .child(crate::ui::scroll_fades(scroll, 24., theme.background))
        .child(crate::ui::scrollbar(scroll, group, theme))
        .into_any_element()
}

/// `DialogFooter variant="bare"`: buttons on the right.
pub fn footer(buttons: Vec<AnyElement>) -> AnyElement {
    div()
        .flex()
        .justify_end()
        .gap_2()
        .px_6()
        .py_4()
        .children(buttons)
        .into_any_element()
}

/// `DialogFooter` (default variant): `border-t bg-muted/72`, rounded with the card.
pub fn bordered_footer(buttons: Vec<AnyElement>, theme: &Theme) -> AnyElement {
    div()
        .flex()
        .justify_end()
        .gap_2()
        .px_6()
        .py_4()
        .border_t_1()
        .border_color(theme.border)
        .bg(theme.muted.opacity(0.72))
        .rounded_b(radius_2xl() - px(1.))
        .children(buttons)
        .into_any_element()
}

/// `Button size="sm"` (default variant): the primary fill.
pub fn primary_button(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    disabled: bool,
    theme: &Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let hover = theme.primary_hover;
    div()
        .id(id.into())
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .gap(dp(6.))
        .h(dp(28.))
        .px(dp(10.))
        .rounded(radius())
        .bg(theme.primary)
        .text_sm()
        .line_height(dp(20.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.primary_foreground)
        .when(disabled, |button| button.opacity(0.64))
        .when(!disabled, |button| {
            button.cursor_pointer().hover(move |style| style.bg(hover))
        })
        .child(label.into())
}

/// `Button size="sm" variant="ghost-muted"`.
pub fn muted_button(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    theme: &Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let hover = theme.accent;
    let foreground = theme.foreground;
    div()
        .id(id.into())
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .h(dp(28.))
        .px(dp(10.))
        .rounded(radius())
        .text_sm()
        .line_height(dp(20.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.muted_foreground)
        .cursor_pointer()
        .hover(move |style| style.bg(hover).text_color(foreground))
        .child(label.into())
}
