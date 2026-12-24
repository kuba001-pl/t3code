//! Menu rows and nested submenus (`ui/menu.tsx`): `MenuItem`, `MenuRadioItem`,
//! `MenuCheckboxItem`, `MenuGroupLabel`, `MenuSeparator`, and `MenuSub` with its
//! `MenuSubTrigger` and `MenuSubPopup`.
//!
//! A view that shows submenus keeps a [`Submenus`] and implements [`HasSubmenus`]. Hovering a
//! trigger opens its popup beside the row (`side="inline-end"`, `alignOffset=-5`), or on its
//! other side when the window has no room; hovering a plain row of the parent closes it, and the
//! parent's outside-click handler asks [`Submenus::pointer_inside`] before closing, since the
//! popup lies outside the parent's bounds.

mod keys;

use gpui_kit::prelude::FluentBuilder as _;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use gpui_kit::component::Sizable as _;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::{
    Anchor, AnyElement, App, Bounds, Context, Div, ElementId, Entity, Hsla, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, Pixels, SharedString, Stateful,
    StatefulInteractiveElement, Styled, Window, anchored, canvas, deferred, div, point, px,
};

pub use keys::{List, Name, Surface, TYPING, reachable, typed_row};

use crate::prefs::dp;
use crate::theme::Theme;
use crate::ui::{Tipped as _, icon, popup};

#[derive(Default)]
pub struct Submenus {
    /// The open submenu's key.
    pub open: Option<SharedString>,
    over_popup: bool,
    /// Opened with a key, so the popup takes the focus.
    by_key: bool,
    /// Each trigger's window bounds from its last paint, which its popup attaches to.
    triggers: Rc<RefCell<HashMap<SharedString, Bounds<Pixels>>>>,
}

impl Submenus {
    /// Whether the pointer is over an open submenu, so an outside click on the parent is not one.
    pub fn pointer_inside(&self) -> bool {
        self.open.is_some() && self.over_popup
    }

    pub fn close(&mut self) {
        self.open = None;
        self.over_popup = false;
        self.by_key = false;
    }

    pub fn is_open(&self, key: &str) -> bool {
        self.open.as_deref() == Some(key)
    }
}

pub trait HasSubmenus: Sized + 'static {
    fn submenus(&mut self) -> &mut Submenus;

    /// A submenu opened (a searchable one focuses its field here).
    fn submenu_opened(&mut self, _key: &str, _window: &mut Window, _cx: &mut Context<Self>) {}
}

/// The menu popup surface with its `p-1` inset.
pub fn surface(theme: &Theme) -> Surface {
    Surface::new(
        popup(theme)
            .p_1()
            .min_w(dp(160.))
            .text_sm()
            .line_height(dp(20.))
            .text_color(theme.foreground),
    )
}

/// A bare popup whose rows a search field finds: give it [`Surface::searched_by`].
pub fn panel(theme: &Theme) -> Surface {
    Surface::new(popup(theme))
}

/// `PopoverPopup`: buttons and fields that Tab walks and Escape closes.
pub fn popover(theme: &Theme) -> Surface {
    Surface::new(popup(theme)).popover()
}

/// A [`row`] with only a label.
pub fn item(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    theme: &Theme,
) -> Stateful<Div> {
    row(id, theme).child(Name(label.into()))
}

/// `MenuItem`: `min-h-7 px-2 py-1 gap-2 rounded-sm text-sm`, accent on hover.
pub fn row(id: impl Into<ElementId>, theme: &Theme) -> Stateful<Div> {
    row_over(id, theme.accent, theme.foreground)
}

/// `MenuItem variant="destructive"`.
pub fn danger_row(id: impl Into<ElementId>, theme: &Theme) -> Stateful<Div> {
    row_over(id, theme.destructive.opacity(0.1), theme.error_foreground)
}

fn row_over(id: impl Into<ElementId>, hover: Hsla, text: Hsla) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .gap_2()
        .min_h(dp(28.))
        .px_2()
        .py_1()
        .rounded(dp(4.))
        .cursor_pointer()
        .text_sm()
        .line_height(dp(20.))
        .text_color(text)
        .hover(move |style| style.bg(hover))
        .tab_index(0)
        .focus(move |style| style.bg(hover))
}

/// A 14px row glyph (`size-3.5`), nudged out like the web's `[&_svg]:-mx-0.5`.
pub fn glyph(name: &'static str, color: Hsla) -> AnyElement {
    icon(name, dp(14.), color).mx(dp(-2.)).into_any_element()
}

/// `MenuRadioItem`: the checked row is tinted (`bg-foreground/8`). Some menus add a [`tick`].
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
        .child(div().flex_1().min_w_0().child(Name(label.into())))
}

/// `MenuRadioItemIndicator`.
pub fn tick(checked: bool, theme: &Theme) -> Option<AnyElement> {
    checked.then(|| icon("check", dp(14.), theme.foreground).into_any_element())
}

/// `MenuRadioItem` around richer content than a glyph and a label.
pub fn radio_row(
    id: impl Into<ElementId>,
    content: impl IntoElement,
    checked: bool,
    theme: &Theme,
) -> Stateful<Div> {
    row(id, theme)
        .when(checked, |row| row.bg(theme.foreground.opacity(0.08)))
        .child(
            div()
                .flex()
                .flex_1()
                .min_w_0()
                .items_center()
                .gap_2()
                .child(content),
        )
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
        .child(div().flex().flex_none().w(dp(16.)).when(checked, |slot| {
            slot.child(icon("check", dp(16.), theme.foreground))
        }))
        .child(div().flex_1().min_w_0().child(content))
}

/// `MenuGroupLabel`.
pub fn group_label(label: impl Into<SharedString>, theme: &Theme) -> Div {
    div()
        .px_2()
        .py(dp(6.))
        .text_xs()
        .line_height(dp(16.))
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
        .max_w(dp(128.))
        .truncate()
        .text_xs()
        .line_height(dp(16.))
        .text_color(theme.muted_foreground)
        .child(text.into())
        .into_any_element()
}

/// `MenuSub`: a trigger row (`lead`, `label`, the trailing `value`, the chevron) whose popup
/// holds `body`, built only while open.
#[allow(clippy::too_many_arguments)]
pub fn sub<T: HasSubmenus>(
    key: &'static str,
    menus: &Submenus,
    lead: impl Into<Option<AnyElement>>,
    label: impl IntoElement,
    trailing: Option<AnyElement>,
    theme: &Theme,
    cx: &mut Context<T>,
    body: impl FnOnce(&mut Context<T>) -> Vec<AnyElement>,
) -> AnyElement {
    let open = menus.is_open(key);
    let triggers = menus.triggers.clone();
    let anchor = triggers.borrow().get(key).copied();
    let trigger = row(SharedString::from(format!("submenu-{key}")), theme)
        .when(open, |row| row.bg(theme.accent))
        .children(lead.into())
        .child(div().flex_1().whitespace_nowrap().child(label))
        .children(trailing)
        .child(
            icon(
                "chevron-right",
                dp(16.),
                theme.muted_foreground.opacity(0.8),
            )
            .mr(dp(-2.))
            .ml_auto(),
        )
        .on_hover(cx.listener(move |this, hovered: &bool, window, cx| {
            let menus = this.submenus();
            if *hovered && menus.open.as_deref() != Some(key) {
                menus.open = Some(key.into());
                menus.over_popup = false;
                menus.by_key = false;
                this.submenu_opened(key, window, cx);
                cx.notify();
            }
        }))
        .on_click(cx.listener(move |this, _, window, cx| {
            open_sub(this, key, window, cx);
        }))
        .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
            match event.keystroke.key.as_str() {
                "right" => {
                    open_sub(this, key, window, cx);
                    cx.stop_propagation();
                }
                // The parent moves on to another row.
                "up" | "down" | "home" | "end" if this.submenus().is_open(key) => {
                    this.submenus().close();
                    cx.notify();
                }
                _ => {}
            }
        }));
    let by_key = menus.by_key;
    let popup = anchor.filter(|_| open).map(|bounds| {
        let rows = body(cx);
        let this = cx.weak_entity();
        let close = move |(): &(), _: &mut Window, cx: &mut App| {
            let _ = this.update(cx, |this, cx| {
                this.submenus().close();
                cx.notify();
            });
        };
        let leave = cx.listener(|this, event: &KeyDownEvent, _, cx| {
            if event.keystroke.key == "left" {
                this.submenus().close();
                cx.stop_propagation();
                cx.notify();
            }
        });
        deferred(
            anchored()
                .attach(bounds, Anchor::TopRight)
                .anchor(Anchor::TopLeft)
                .offset(point(px(0.), dp(-5.)))
                .child(
                    surface(theme)
                        .id(SharedString::from(format!("submenu-popup-{key}-{by_key}")))
                        .follows()
                        .on_escape(close)
                        .on_key_down(leave)
                        .on_hover(cx.listener(|this, hovered: &bool, _, _| {
                            this.submenus().over_popup = *hovered;
                        }))
                        .children(rows),
                ),
        )
        .with_priority(2)
    });
    let probe = canvas(
        move |bounds, _, _| {
            triggers.borrow_mut().insert(key.into(), bounds);
        },
        |_, _, _, _| {},
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full();
    div()
        .relative()
        .child(trigger)
        .child(probe)
        .children(popup)
        .into_any_element()
}

fn open_sub<T: HasSubmenus>(
    this: &mut T,
    key: &'static str,
    window: &mut Window,
    cx: &mut Context<T>,
) {
    let by_key = window.last_input_was_keyboard();
    let menus = this.submenus();
    if menus.is_open(key) && (menus.by_key || !by_key) {
        return;
    }
    menus.open = Some(key.into());
    menus.by_key = by_key;
    this.submenu_opened(key, window, cx);
    cx.notify();
}

/// A filter option: value, label and glyph.
pub type Choice = (&'static str, crate::i18n::Word, &'static str);

/// `PullRequestFilterRadioSubmenu`: radio choices under a group label; the trigger leads with
/// the current choice's glyph and trails its label.
#[allow(clippy::too_many_arguments)]
pub fn radio_sub<T: HasSubmenus>(
    key: &'static str,
    menus: &Submenus,
    label: &'static str,
    options: &'static [Choice],
    value: &str,
    theme: &Theme,
    cx: &mut Context<T>,
    pick: impl Fn(&mut T, &'static str, &mut Context<T>) + Clone + 'static,
) -> AnyElement {
    let rows = options.iter().map(PickRow::choice).collect();
    let value = options.iter().find(|option| option.0 == value);
    let value = value.unwrap_or(&options[0]).0;
    let pick = move |this: &mut T, picked: Option<String>, cx: &mut Context<T>| {
        let picked = options
            .iter()
            .find(|option| Some(option.0) == picked.as_deref());
        if let Some(option) = picked {
            pick(this, option.0, cx);
        }
    };
    pick_sub(key, menus, label, rows, Some(value), theme, cx, pick)
}

/// One choice of [`pick_sub`]; the one without a value is "All".
pub struct PickRow {
    pub value: Option<String>,
    pub label: SharedString,
    pub mark: Box<dyn Fn(Hsla) -> AnyElement>,
    /// Why it cannot be picked.
    pub unavailable: Option<SharedString>,
}

impl PickRow {
    pub fn choice(&(value, label, icon_name): &Choice) -> Self {
        Self {
            value: Some(value.to_owned()),
            ..Self::all(label.shown(), icon_name)
        }
    }

    pub fn all(label: &'static str, icon_name: &'static str) -> Self {
        Self {
            value: None,
            label: label.into(),
            mark: Box::new(move |ink| glyph(icon_name, ink)),
            unavailable: None,
        }
    }
}

/// The rows of a menu of [`PickRow`]s; `ticks` marks the current one like the Filters submenus.
pub fn pick_rows<T: 'static>(
    key: &'static str,
    options: Vec<PickRow>,
    value: Option<&str>,
    ticks: bool,
    theme: &Theme,
    cx: &mut Context<T>,
    pick: impl Fn(&mut T, Option<String>, &mut Context<T>) + Clone + 'static,
) -> Vec<AnyElement> {
    let rows = options.into_iter().enumerate().map(|(index, option)| {
        let checked = option.value.as_deref() == value;
        let id = SharedString::from(format!("filter-{key}-{index}"));
        let mark = Some((option.mark)(theme.foreground));
        if let Some(reason) = option.unavailable {
            return row_over(id, gpui_kit::transparent_black(), theme.foreground)
                .children(mark)
                .child(div().min_w_0().truncate().child(option.label))
                .when(ticks, |row| {
                    let word = crate::i18n::meaning(0x6160_bfe9_a5c8_03d3, "Unavailable");
                    row.child(div().flex_none().child(format!("· {word}")))
                })
                .opacity(0.64)
                .cursor_default()
                .tip(reason)
                .into_any_element();
        }
        let pick = pick.clone();
        radio(id, mark, option.label, checked, theme)
            .children(tick(checked && ticks, theme))
            .on_click(cx.listener(move |this, _, _, cx| {
                if !checked {
                    pick(this, option.value.clone(), cx);
                }
                cx.notify();
            }))
            .into_any_element()
    });
    rows.collect()
}

/// [`radio_sub`] over choices that are only known while running.
#[allow(clippy::too_many_arguments)]
pub fn pick_sub<T: HasSubmenus>(
    key: &'static str,
    menus: &Submenus,
    label: &'static str,
    options: Vec<PickRow>,
    value: Option<&str>,
    theme: &Theme,
    cx: &mut Context<T>,
    pick: impl Fn(&mut T, Option<String>, &mut Context<T>) + Clone + 'static,
) -> AnyElement {
    let current = (options.iter())
        .find(|option| option.value.as_deref() == value)
        .unwrap_or(&options[0]);
    let lead = (current.mark)(theme.muted_foreground.opacity(0.8));
    let trailing = self::value(current.label.clone(), theme);
    sub(key, menus, lead, label, Some(trailing), theme, cx, |cx| {
        let mut rows = vec![group_label(label, theme).into_any_element()];
        rows.extend(pick_rows(key, options, value, true, theme, cx, pick));
        rows
    })
}

/// `MenuSearchInput`: the field atop a searchable submenu; its rule takes the ring color while
/// it has focus.
pub fn search_field(input: &Entity<InputState>, focused: bool, theme: &Theme) -> AnyElement {
    // The native field's intrinsic width (`size=20`) is what widens these submenus on the web.
    search_field_sized(input, focused, Some(dp(256.)), theme)
}

/// [`search_field`] at a given width, or filling its popup (`ComboboxSearchInput`).
pub fn search_field_sized(
    input: &Entity<InputState>,
    focused: bool,
    width: Option<Pixels>,
    theme: &Theme,
) -> AnyElement {
    div()
        .when_some(width, Styled::w)
        .px_2()
        .pt(dp(6.))
        .pb_1()
        .child(
            div()
                .relative()
                .top(px(-1.))
                .pb(dp(6.))
                .border_b_1()
                .border_color(if focused {
                    theme.ring
                } else {
                    theme.border.opacity(0.7)
                })
                .child(div().absolute().top(dp(5.)).left_0().child(icon(
                    "search",
                    dp(16.),
                    theme.muted_foreground.opacity(0.55),
                )))
                .child(
                    // Single-line inputs only come in 24 or 32px; the web's is `h-6.5`.
                    div().h(dp(26.)).flex().items_center().child(
                        Input::new(input)
                            .appearance(false)
                            .small()
                            .pl(dp(20.))
                            .pr_0()
                            .text_sm(),
                    ),
                ),
        )
        .into_any_element()
}

/// A disabled `MenuItem` (`opacity-64`).
pub fn disabled_row(text: impl Into<SharedString>, theme: &Theme) -> AnyElement {
    div()
        .flex()
        .items_center()
        .min_h(dp(28.))
        .px_2()
        .py_1()
        .opacity(0.64)
        .text_color(theme.foreground)
        .child(text.into())
        .into_any_element()
}

/// `pullRequestLabelColor`: a host's `rrggbb`.
pub fn label_color(color: &str) -> Option<Hsla> {
    let hex = color.trim().trim_start_matches('#');
    (hex.len() == 6)
        .then(|| u32::from_str_radix(hex, 16).ok())
        .flatten()
        .map(|rgb| gpui_kit::rgb(rgb).into())
}
