//! A right-click menu at the pointer (`contextMenuFallback.ts`, the menu the web shows outside
//! Electron): `dropdown-glass rounded-lg p-1`, rows `min-h-7 px-2 py-1 gap-2 text-sm rounded-sm`,
//! disabled rows at 64% in the muted colour, kept 4px inside the window.
//!
//! The owner keeps a [`MenuState`], routes its key presses through [`MenuState::key`] and renders
//! [`render`] while it is open.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, InteractiveElement, IntoElement, ParentElement, Pixels, Point, SharedString,
    StatefulInteractiveElement, Styled, Window, anchored, deferred, div, px,
};

use crate::theme::Theme;
use crate::ui::{icon, popup};

#[derive(Clone)]
pub struct Item {
    pub id: &'static str,
    pub label: SharedString,
    pub disabled: bool,
    /// A 16px muted glyph before the label (`item.icon`).
    pub icon: Option<&'static str>,
}

impl Item {
    pub fn new(id: &'static str, label: impl Into<SharedString>) -> Self {
        Self {
            id,
            label: label.into(),
            disabled: false,
            icon: None,
        }
    }

    pub fn icon(mut self, icon: &'static str) -> Self {
        self.icon = Some(icon);
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }
}

pub struct MenuState {
    pub items: Vec<Item>,
    pub position: Point<Pixels>,
    /// The keyboard (or pointer) highlight.
    pub highlight: Option<usize>,
}

/// What a key press did to an open menu.
pub enum KeyOutcome {
    /// Handled; the menu stays.
    Moved,
    Pick(&'static str),
    Dismiss,
    /// Not a menu key.
    Ignored,
}

impl MenuState {
    pub fn new(items: Vec<Item>, position: Point<Pixels>) -> Self {
        Self {
            items,
            position,
            highlight: None,
        }
    }

    fn enabled(&self) -> Vec<usize> {
        (0..self.items.len())
            .filter(|index| !self.items[*index].disabled)
            .collect()
    }

    /// Arrows, Home/End, Enter/Space and Escape/Tab, as the fallback menu's `onKeyDown`.
    pub fn key(&mut self, key: &str) -> KeyOutcome {
        let enabled = self.enabled();
        let at = self
            .highlight
            .and_then(|current| enabled.iter().position(|index| *index == current));
        let target = match key {
            "down" if !enabled.is_empty() => {
                Some(enabled[at.map_or(0, |at| (at + 1) % enabled.len())])
            }
            "up" if !enabled.is_empty() => Some(
                enabled[at.map_or(enabled.len() - 1, |at| {
                    (at + enabled.len() - 1) % enabled.len()
                })],
            ),
            "home" => enabled.first().copied(),
            "end" => enabled.last().copied(),
            "enter" | "space" => {
                return match self.highlight {
                    Some(index) if !self.items[index].disabled => {
                        KeyOutcome::Pick(self.items[index].id)
                    }
                    _ => KeyOutcome::Moved,
                };
            }
            "escape" | "tab" => return KeyOutcome::Dismiss,
            "down" | "up" => None,
            _ => return KeyOutcome::Ignored,
        };
        if target.is_some() {
            self.highlight = target;
        }
        KeyOutcome::Moved
    }
}

/// The open menu, painted above everything. `on_pick` gets the item's id; `on_hover` the row
/// the pointer entered (or left, as `None`); `on_dismiss` a press outside the menu.
pub fn render(
    state: &MenuState,
    theme: &Theme,
    on_pick: impl Fn(&'static str, &mut Window, &mut App) + 'static,
    on_hover: impl Fn(Option<usize>, &mut Window, &mut App) + 'static,
    on_dismiss: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let on_pick = std::rc::Rc::new(on_pick);
    let on_hover = std::rc::Rc::new(on_hover);
    let rows = state.items.iter().enumerate().map(|(index, item)| {
        let highlighted = state.highlight == Some(index) && !item.disabled;
        let pick = on_pick.clone();
        let hover = on_hover.clone();
        let id = item.id;
        div()
            .id(("context-menu-item", index))
            .flex()
            .w_full()
            .min_h(px(28.))
            .items_center()
            .gap_2()
            .px_2()
            .py_1()
            .rounded(px(4.))
            .text_sm()
            .line_height(px(20.))
            .text_color(theme.foreground)
            .when(item.disabled, |row| {
                row.text_color(theme.muted_foreground).opacity(0.64)
            })
            .when(highlighted, |row| row.bg(theme.accent))
            .when(!item.disabled, |row| {
                row.on_hover(move |hovered, window, cx| {
                    hover(hovered.then_some(index), window, cx);
                })
                .on_click(move |_, window, cx| pick(id, window, cx))
            })
            .children(
                item.icon
                    .map(|glyph| icon(glyph, px(16.), theme.muted_foreground)),
            )
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .truncate()
                    .child(item.label.clone()),
            )
    });
    deferred(
        anchored()
            .position(state.position)
            .snap_to_window_with_margin(px(4.))
            .child(
                popup(theme)
                    .id("context-menu")
                    .occlude()
                    .min_w(px(128.))
                    .max_w(px(384.))
                    .p_1()
                    .on_mouse_down_out(move |_, window, cx| on_dismiss(window, cx))
                    .children(rows),
            ),
    )
    .with_priority(2)
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_skip_disabled_rows_and_wrap() {
        let mut menu = MenuState::new(
            vec![
                Item::new("a", "A").disabled(true),
                Item::new("b", "B"),
                Item::new("c", "C"),
            ],
            Point::default(),
        );
        assert!(matches!(menu.key("down"), KeyOutcome::Moved));
        assert_eq!(menu.highlight, Some(1));
        menu.key("down");
        menu.key("down");
        assert_eq!(menu.highlight, Some(1));
        menu.key("up");
        assert_eq!(menu.highlight, Some(2));
        assert!(matches!(menu.key("enter"), KeyOutcome::Pick("c")));
        assert!(matches!(menu.key("escape"), KeyOutcome::Dismiss));
        assert!(matches!(menu.key("x"), KeyOutcome::Ignored));
    }
}
