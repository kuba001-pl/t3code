//! Menu rows and nested submenus (`ui/menu.tsx`): `MenuItem`, `MenuRadioItem`,
//! `MenuCheckboxItem`, `MenuGroupLabel`, `MenuSeparator`, and `MenuSub` with its
//! `MenuSubTrigger` and `MenuSubPopup`.
//!
//! A view that shows submenus keeps a [`Submenus`] and implements [`HasSubmenus`]. Hovering a
//! trigger opens its popup beside the row (`side="inline-end"`, `alignOffset=-5`); hovering a
//! plain row of the parent closes it, and the parent's outside-click handler asks
//! [`Submenus::pointer_inside`] before closing, since the popup lies outside the parent's bounds.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Div, ElementId, Hsla, InteractiveElement, IntoElement, ParentElement,
    SharedString, Stateful, StatefulInteractiveElement, Styled, Window, deferred, div, px,
    relative,
};

use crate::theme::Theme;
use crate::ui::{icon, popup};

#[derive(Default)]
pub struct Submenus {
    /// The open submenu's key.
    pub open: Option<SharedString>,
    over_popup: bool,
}

impl Submenus {
    /// Whether the pointer is over an open submenu, so an outside click on the parent is not one.
    pub fn pointer_inside(&self) -> bool {
        self.open.is_some() && self.over_popup
    }

    pub fn close(&mut self) {
        self.open = None;
        self.over_popup = false;
    }
}

pub trait HasSubmenus: Sized + 'static {
    fn submenus(&mut self) -> &mut Submenus;

    /// A submenu opened (a searchable one focuses its field here).
    fn submenu_opened(&mut self, _key: &str, _window: &mut Window, _cx: &mut Context<Self>) {}
}

/// The menu popup surface with its `p-1` inset.
pub fn surface(theme: &Theme) -> Div {
    popup(theme)
        .p_1()
        .min_w(px(160.))
        .text_sm()
        .line_height(px(20.))
        .text_color(theme.foreground)
}

/// `MenuItem`: `min-h-7 px-2 py-1 gap-2 rounded-sm text-sm`, accent on hover.
pub fn row(id: impl Into<ElementId>, theme: &Theme) -> Stateful<Div> {
    let hover = theme.accent;
    div()
        .id(id)
        .flex()
        .items_center()
        .gap_2()
        .min_h(px(28.))
        .px_2()
        .py_1()
        .rounded(px(4.))
        .cursor_pointer()
        .text_color(theme.foreground)
        .hover(move |style| style.bg(hover))
}

/// A row in a menu that has submenus: hovering it closes the open one.
pub fn item<T: HasSubmenus>(
    id: impl Into<ElementId>,
    theme: &Theme,
    cx: &mut Context<T>,
) -> Stateful<Div> {
    row(id, theme).on_hover(cx.listener(|this, hovered: &bool, _, cx| {
        let menus = this.submenus();
        if *hovered && menus.open.is_some() {
            menus.close();
            cx.notify();
        }
    }))
}

/// A 14px row glyph (`size-3.5`), nudged out like the web's `[&_svg]:-mx-0.5`.
pub fn glyph(name: &'static str, color: Hsla) -> AnyElement {
    icon(name, px(14.), color).mx(px(-2.)).into_any_element()
}

/// `MenuRadioItem` with its trailing `MenuRadioItemIndicator`: the checked row is tinted
/// (`bg-foreground/8`).
pub fn radio(
    id: impl Into<ElementId>,
    lead: Option<AnyElement>,
    label: impl Into<SharedString>,
    checked: bool,
    theme: &Theme,
) -> Stateful<Div> {
    row(id, theme)
        .when(checked, |row| row.bg(theme.foreground.opacity(0.08)))
        .children(lead)
        .child(div().flex_1().min_w_0().truncate().child(label.into()))
        .when(checked, |row| {
            row.child(icon("check", px(14.), theme.foreground))
        })
}

/// `MenuCheckboxItem` with the indicator leading (`grid-cols-[1rem_1fr] pe-4`).
pub fn checkbox(
    id: impl Into<ElementId>,
    checked: bool,
    content: impl IntoElement,
    theme: &Theme,
) -> Stateful<Div> {
    row(id, theme)
        .pr_4()
        .child(div().flex().flex_none().w(px(16.)).when(checked, |slot| {
            slot.child(icon("check", px(16.), theme.foreground))
        }))
        .child(div().flex_1().min_w_0().child(content))
}

/// `MenuGroupLabel`.
pub fn group_label(label: impl Into<SharedString>, theme: &Theme) -> Div {
    div()
        .px_2()
        .py(px(6.))
        .text_xs()
        .line_height(px(16.))
        .font_weight(gpui_kit::FontWeight::MEDIUM)
        .text_color(theme.muted_foreground)
        .child(label.into())
}

/// `MenuSeparator`.
pub fn separator(theme: &Theme) -> Div {
    div().mx_2().my_1().h(px(1.)).bg(theme.border)
}

/// The trailing current value of a trigger (`max-w-32 truncate text-xs text-muted-foreground`).
pub fn value(text: impl Into<SharedString>, theme: &Theme) -> AnyElement {
    div()
        .min_w_0()
        .max_w(px(128.))
        .truncate()
        .text_xs()
        .line_height(px(16.))
        .text_color(theme.muted_foreground)
        .child(text.into())
        .into_any_element()
}

/// `MenuSub`: a trigger row (`lead`, `label`, the trailing `value`, the chevron) whose popup
/// holds `body`, built only while open.
#[allow(clippy::too_many_arguments)]
pub fn sub<T: HasSubmenus>(
    key: &'static str,
    lead: AnyElement,
    label: impl Into<SharedString>,
    trailing: Option<AnyElement>,
    theme: &Theme,
    cx: &mut Context<T>,
    open: bool,
    body: impl FnOnce(&mut Context<T>) -> Vec<AnyElement>,
) -> AnyElement {
    let trigger = row(SharedString::from(format!("submenu-{key}")), theme)
        .when(open, |row| row.bg(theme.accent))
        .child(lead)
        .child(div().flex_1().whitespace_nowrap().child(label.into()))
        .children(trailing)
        .child(
            icon(
                "chevron-right",
                px(16.),
                theme.muted_foreground.opacity(0.8),
            )
            .mr(px(-2.))
            .ml_auto(),
        )
        .on_hover(cx.listener(move |this, hovered: &bool, window, cx| {
            let menus = this.submenus();
            if *hovered && menus.open.as_deref() != Some(key) {
                menus.open = Some(key.into());
                menus.over_popup = false;
                this.submenu_opened(key, window, cx);
                cx.notify();
            }
        }))
        .on_click(cx.listener(move |this, _, window, cx| {
            let menus = this.submenus();
            if menus.open.as_deref() != Some(key) {
                menus.open = Some(key.into());
                this.submenu_opened(key, window, cx);
                cx.notify();
            }
        }));
    let popup = open.then(|| {
        let rows = body(cx);
        deferred(
            div().absolute().top(px(-5.)).left(relative(1.)).child(
                surface(theme)
                    .id(SharedString::from(format!("submenu-popup-{key}")))
                    .on_hover(cx.listener(|this, hovered: &bool, _, _| {
                        this.submenus().over_popup = *hovered;
                    }))
                    .children(rows),
            ),
        )
        .with_priority(2)
    });
    div()
        .relative()
        .child(trigger)
        .children(popup)
        .into_any_element()
}
