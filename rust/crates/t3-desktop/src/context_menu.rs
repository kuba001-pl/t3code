//! A right-click menu at the pointer (`contextMenuFallback.ts`, the menu the web shows outside
//! Electron): `dropdown-glass rounded-lg p-1`, rows `min-h-7 px-2 py-1 gap-2 text-sm rounded-sm`,
//! disabled rows at 64% in the muted colour, kept 4px inside the window.
//!
//! The owner keeps a [`MenuState`], routes its key presses through [`MenuState::key`] and its
//! hovers through [`MenuState::hover`], and renders [`render`] while it is open. An item with
//! children opens them beside itself on hover, Right or Enter (`openSubmenu`).

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Anchor, AnyElement, App, Bounds, InteractiveElement, IntoElement, ParentElement, Pixels, Point,
    SharedString, StatefulInteractiveElement, Styled, Window, anchored, canvas, deferred, div,
    point, px,
};

use crate::theme::Theme;
use crate::ui::{icon, popup};

#[derive(Clone)]
pub struct Item {
    pub id: SharedString,
    pub label: SharedString,
    pub disabled: bool,
    /// A 16px muted glyph before the label (`item.icon`).
    pub icon: Option<&'static str>,
    /// One of several choices: a tick, or its empty place, before the label (`item.checked`).
    pub checked: Option<bool>,
    /// A submenu (`item.children`); the item itself is then not picked.
    pub children: Vec<Item>,
    /// Muted text at the row's end (`item.detail`): a shortcut or a time.
    pub detail: Option<SharedString>,
    pub separator_before: bool,
    pub destructive: bool,
}

impl Item {
    pub fn new(id: impl Into<SharedString>, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            disabled: false,
            icon: None,
            checked: None,
            children: Vec::new(),
            detail: None,
            separator_before: false,
            destructive: false,
        }
    }

    pub fn detail(mut self, detail: Option<impl Into<SharedString>>) -> Self {
        self.detail = detail.map(Into::into);
        self
    }

    pub fn separated(mut self) -> Self {
        self.separator_before = true;
        self
    }

    pub fn destructive(mut self) -> Self {
        self.destructive = true;
        self
    }

    pub fn submenu(mut self, children: Vec<Item>) -> Self {
        self.children = children;
        self
    }

    pub fn icon(mut self, icon: &'static str) -> Self {
        self.icon = Some(icon);
        self
    }

    pub fn checked(mut self, checked: bool) -> Self {
        self.checked = Some(checked);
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
    /// The menu's corner at `position`.
    pub corner: Anchor,
    /// Drawn as the app's own `Menu` (`ui/menu.tsx`): its glyphs and details differ.
    pub app_menu: bool,
    /// The keyboard (or pointer) highlight.
    pub highlight: Option<usize>,
    /// The item whose submenu is open.
    pub open: Option<usize>,
    /// The highlight inside the open submenu, while the keyboard is there.
    pub child_highlight: Option<usize>,
    /// Each submenu trigger row's bounds from its last paint, which its submenu attaches to.
    triggers: Rc<RefCell<HashMap<usize, Bounds<Pixels>>>>,
    /// Whether the pointer is over the submenu, so a press there is not outside the menu.
    over_child: Rc<Cell<bool>>,
}

/// A row the pointer entered.
#[derive(Clone, Copy)]
pub enum Hover {
    Row(usize),
    Child(usize),
}

/// What a key press did to an open menu.
pub enum KeyOutcome {
    /// Handled; the menu stays.
    Moved,
    Pick(SharedString),
    Dismiss,
    /// Not a menu key.
    Ignored,
}

impl MenuState {
    pub fn new(items: Vec<Item>, position: Point<Pixels>) -> Self {
        Self {
            items,
            position,
            corner: Anchor::TopLeft,
            app_menu: false,
            highlight: None,
            open: None,
            child_highlight: None,
            triggers: Rc::default(),
            over_child: Rc::default(),
        }
    }

    /// The pointer entered a row; `true` when that changed anything.
    pub fn hover(&mut self, target: Hover) -> bool {
        let before = (self.highlight, self.open, self.child_highlight);
        match target {
            Hover::Row(index) => {
                self.highlight = Some(index);
                if self.open != Some(index) {
                    self.close_child();
                    if !self.items[index].children.is_empty() {
                        self.open = Some(index);
                    }
                }
                self.child_highlight = None;
            }
            Hover::Child(index) => self.child_highlight = Some(index),
        }
        before != (self.highlight, self.open, self.child_highlight)
    }

    fn close_child(&mut self) {
        self.open = None;
        self.child_highlight = None;
        self.over_child.set(false);
    }

    /// Opens the highlighted item's submenu with its first enabled child highlighted.
    fn enter_child(&mut self) -> bool {
        let Some(index) = self.highlight else {
            return false;
        };
        let first = enabled(&self.items[index].children).first().copied();
        if first.is_none() {
            return false;
        }
        self.open = Some(index);
        self.child_highlight = first;
        true
    }

    /// Arrows, Home/End, Enter/Space and Escape/Tab, as the fallback menu's `onKeyDown`; Right
    /// enters a submenu and Left (or Escape) leaves it.
    pub fn key(&mut self, key: &str) -> KeyOutcome {
        if let (Some(open), Some(current)) = (self.open, self.child_highlight) {
            let children = &self.items[open].children;
            match key {
                "enter" | "space" => {
                    return match children.get(current) {
                        Some(child) if !child.disabled => KeyOutcome::Pick(child.id.clone()),
                        _ => KeyOutcome::Moved,
                    };
                }
                "left" | "escape" => {
                    self.close_child();
                    return KeyOutcome::Moved;
                }
                "tab" => return KeyOutcome::Dismiss,
                _ => {}
            }
            return match step(&enabled(children), Some(current), key) {
                Step::To(target) => {
                    self.child_highlight = Some(target);
                    KeyOutcome::Moved
                }
                Step::Stay => KeyOutcome::Moved,
                Step::NotAMove => KeyOutcome::Ignored,
            };
        }
        match key {
            "enter" | "space" | "right"
                if self
                    .highlight
                    .is_some_and(|index| !self.items[index].children.is_empty()) =>
            {
                self.enter_child();
                return KeyOutcome::Moved;
            }
            "enter" | "space" => {
                return match self.highlight {
                    Some(index) if !self.items[index].disabled => {
                        KeyOutcome::Pick(self.items[index].id.clone())
                    }
                    _ => KeyOutcome::Moved,
                };
            }
            "escape" | "tab" => return KeyOutcome::Dismiss,
            _ => {}
        }
        match step(&enabled(&self.items), self.highlight, key) {
            Step::To(target) => {
                if self.highlight != Some(target) {
                    self.close_child();
                }
                self.highlight = Some(target);
                KeyOutcome::Moved
            }
            Step::Stay => KeyOutcome::Moved,
            Step::NotAMove => KeyOutcome::Ignored,
        }
    }
}

fn enabled(items: &[Item]) -> Vec<usize> {
    (0..items.len())
        .filter(|index| !items[*index].disabled)
        .collect()
}

enum Step {
    To(usize),
    Stay,
    NotAMove,
}

/// Arrows wrap over the enabled rows; Home and End jump to the ends.
fn step(enabled: &[usize], current: Option<usize>, key: &str) -> Step {
    let at = current.and_then(|current| enabled.iter().position(|index| *index == current));
    let target = match key {
        "down" if !enabled.is_empty() => Some(enabled[at.map_or(0, |at| (at + 1) % enabled.len())]),
        "up" if !enabled.is_empty() => Some(
            enabled[at.map_or(enabled.len() - 1, |at| {
                (at + enabled.len() - 1) % enabled.len()
            })],
        ),
        "home" => enabled.first().copied(),
        "end" => enabled.last().copied(),
        "down" | "up" => None,
        _ => return Step::NotAMove,
    };
    target.map_or(Step::Stay, Step::To)
}

/// One menu row (`contextMenuFallback`'s button): `min-h-7 px-2 py-1 gap-2 text-sm rounded-sm`.
fn row(
    id: (&'static str, usize),
    item: &Item,
    highlighted: bool,
    app_menu: bool,
    theme: &Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id(id)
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
        .text_color(if item.destructive {
            theme.error_foreground
        } else {
            theme.foreground
        })
        .when(item.disabled, |row| {
            row.text_color(theme.muted_foreground).opacity(0.64)
        })
        .when(highlighted, |row| {
            row.bg(if item.destructive {
                theme.destructive.opacity(0.1)
            } else {
                theme.accent
            })
        })
        .children(item.checked.map(|checked| {
            div().flex_none().size(px(16.)).when(checked, |place| {
                place.child(icon("check", px(16.), theme.muted_foreground))
            })
        }))
        .children(item.icon.map(|glyph| {
            if item.destructive {
                icon(glyph, px(16.), theme.error_foreground).when(app_menu, |icon| icon.mx(px(-2.)))
            } else if app_menu {
                icon(glyph, px(16.), theme.muted_foreground.opacity(0.8)).mx(px(-2.))
            } else {
                icon(glyph, px(16.), theme.muted_foreground)
            }
        }))
        .child(
            div()
                .min_w_0()
                .flex_1()
                .truncate()
                .child(item.label.clone()),
        )
        .children(item.detail.clone().map(|detail| {
            div()
                .ml_auto()
                .flex_none()
                .pl_4()
                .when_else(
                    app_menu,
                    |detail| detail.text_color(theme.secondary_label),
                    |detail| detail.text_xs().text_color(theme.muted_foreground),
                )
                .child(detail)
        }))
}

/// `mx-2 my-1 h-px bg-border` before an item that starts a group.
fn separator(item: &Item, index: usize, theme: &Theme) -> Option<gpui_kit::Div> {
    (item.separator_before && index > 0).then(|| div().h(px(1.)).mx_2().my_1().bg(theme.border))
}

/// The open menu, painted above everything. `on_pick` gets the item's id; `on_hover` the row
/// the pointer entered (for [`MenuState::hover`]); `on_dismiss` a press outside the menu.
pub fn render(
    state: &MenuState,
    theme: &Theme,
    on_pick: impl Fn(&str, &mut Window, &mut App) + 'static,
    on_hover: impl Fn(Hover, &mut Window, &mut App) + 'static,
    on_dismiss: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let on_pick = Rc::new(on_pick);
    let on_hover = Rc::new(on_hover);
    let rows = state.items.iter().enumerate().map(|(index, item)| {
        let highlighted = state.highlight == Some(index) && !item.disabled;
        let pick = on_pick.clone();
        let hover = on_hover.clone();
        let open = hover.clone();
        let id = item.id.clone();
        let parent = !item.children.is_empty();
        let triggers = state.triggers.clone();
        let line = row(
            ("context-menu-item", index),
            item,
            highlighted,
            state.app_menu,
            theme,
        )
        .when(!item.disabled, |row| {
            row.on_hover(move |hovered, window, cx| {
                if *hovered {
                    hover(Hover::Row(index), window, cx);
                }
            })
            .on_click(move |_, window, cx| {
                if parent {
                    open(Hover::Row(index), window, cx);
                } else {
                    pick(&id, window, cx);
                }
            })
        })
        .when(parent, |row| {
            row.relative()
                .child(
                    icon(
                        "chevron-right",
                        px(16.),
                        theme.muted_foreground.opacity(0.8),
                    )
                    .mr(px(-2.))
                    .ml_auto(),
                )
                .child(
                    canvas(
                        move |bounds, _, _| {
                            triggers.borrow_mut().insert(index, bounds);
                        },
                        |_, _, _, _| {},
                    )
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full(),
                )
        });
        div().children(separator(item, index, theme)).child(line)
    });
    let opened = state
        .open
        .and_then(|open| Some((open, *state.triggers.borrow().get(&open)?)));
    let submenu = opened.map(|(open, bounds)| {
        let over = state.over_child.clone();
        let children = state.items[open]
            .children
            .iter()
            .enumerate()
            .map(|(index, child)| {
                let highlighted = state.child_highlight == Some(index) && !child.disabled;
                let pick = on_pick.clone();
                let hover = on_hover.clone();
                let id = child.id.clone();
                let line = row(
                    ("context-menu-child", index),
                    child,
                    highlighted,
                    state.app_menu,
                    theme,
                )
                .when(!child.disabled, |row| {
                    row.on_hover(move |hovered, window, cx| {
                        if *hovered {
                            hover(Hover::Child(index), window, cx);
                        }
                    })
                    .on_click(move |_, window, cx| pick(&id, window, cx))
                });
                div().children(separator(child, index, theme)).child(line)
            });
        // `openMenu(children, rect.right + 4, rect.top)`, beside the trigger.
        deferred(
            anchored()
                .attach(bounds, Anchor::TopRight)
                .anchor(Anchor::TopLeft)
                .offset(point(px(4.), px(0.)))
                .child(
                    popup(theme)
                        .id("context-submenu")
                        .occlude()
                        .min_w(px(128.))
                        .max_w(px(384.))
                        .p_1()
                        .on_hover(move |hovered, _, _| over.set(*hovered))
                        .children(children),
                ),
        )
        .with_priority(3)
    });
    let over_child = state.over_child.clone();
    deferred(
        anchored()
            .position(state.position)
            .anchor(state.corner)
            .snap_to_window_with_margin(px(4.))
            .child(
                popup(theme)
                    .id("context-menu")
                    .occlude()
                    .min_w(px(128.))
                    .max_w(px(384.))
                    .p_1()
                    .on_mouse_down_out(move |_, window, cx| {
                        if !over_child.get() {
                            on_dismiss(window, cx);
                        }
                    })
                    .children(rows)
                    .children(submenu),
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
        assert!(matches!(menu.key("enter"), KeyOutcome::Pick(id) if id == "c"));
        assert!(matches!(menu.key("escape"), KeyOutcome::Dismiss));
        assert!(matches!(menu.key("x"), KeyOutcome::Ignored));
    }

    #[test]
    fn submenus_open_on_right_and_close_on_left() {
        let mut menu = MenuState::new(
            vec![
                Item::new("copy", "Copy"),
                Item::new("open-with", "Open with").submenu(vec![
                    Item::new("editor:zed", "Zed"),
                    Item::new("editor:vscode", "VS Code"),
                ]),
            ],
            Point::default(),
        );
        menu.key("down");
        menu.key("down");
        assert!(matches!(menu.key("right"), KeyOutcome::Moved));
        assert_eq!((menu.open, menu.child_highlight), (Some(1), Some(0)));
        menu.key("down");
        assert!(matches!(
            menu.key("enter"),
            KeyOutcome::Pick(id) if id == "editor:vscode"
        ));
        menu.key("left");
        assert_eq!((menu.open, menu.child_highlight), (None, None));
        assert!(menu.hover(Hover::Row(1)));
        assert_eq!(menu.open, Some(1));
        assert!(menu.hover(Hover::Row(0)));
        assert_eq!(menu.open, None);
    }
}
