//! Saved list views (`SavedViewsMenu.tsx`, `savedViews.ts`): named sets of a list's search,
//! filters and sort, kept on this device. The web keeps them in `localStorage` under the list's
//! storage key; this client keeps the same keys in `saved-views.json` in its config directory.

use gpui_kit::component::input::{Input, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext as _, BoxShadow, Context, Entity, FontWeight, Hsla, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, SharedString, StatefulInteractiveElement, Styled,
    Window, anchored, deferred, div, point, px,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use gpui_kit::Focusable as _;

use crate::i18n::t;
use crate::menu;
use crate::prefs::dp;
use crate::settings::widgets::{fade, field_bg, shadow_xs};
use crate::theme::{Theme, radius, radius_2xl};
use crate::ui::Tipped as _;
use crate::ui::icon;

/// `SAVED_VIEW_NAME_MAX_LENGTH`.
const NAME_MAX: usize = 80;

/// What one list stores (`SavedViewsKind`).
pub struct Kind {
    pub storage_key: &'static str,
    /// "PR" or "issue", in "Save PR view".
    pub noun: &'static str,
    pub placeholder: &'static str,
    /// The name the editor starts with for the current preferences.
    pub suggested_name: fn(&Value) -> &'static str,
}

pub const PULL_REQUESTS: Kind = Kind {
    storage_key: "t3.pullRequests.savedViews",
    noun: "PR",
    placeholder: "PRs Requesting My Review",
    suggested_name: |preferences| {
        if preferences["involvement"] == "reviewing" {
            "PRs Requesting My Review"
        } else {
            ""
        }
    },
};

pub const ISSUES: Kind = Kind {
    storage_key: "t3.issues.savedViews",
    noun: "issue",
    placeholder: "Issues Assigned to Me",
    suggested_name: |preferences| {
        if preferences["who"] == "assigned" {
            "Issues Assigned to Me"
        } else {
            ""
        }
    },
};

#[derive(Clone, Serialize, Deserialize)]
pub struct View {
    pub id: String,
    pub name: String,
    pub preferences: Value,
}

pub struct SavedViews {
    kind: &'static Kind,
    views: Vec<View>,
    selected: Option<String>,
    /// The name dialog: `Some(None)` saves a new view, `Some(Some(id))` renames one.
    editor: Option<Option<String>>,
    name: Entity<InputState>,
    save_failed: bool,
}

fn file() -> Option<std::path::PathBuf> {
    crate::credentials::config_dir().map(|dir| dir.join("saved-views.json"))
}

fn read_all() -> serde_json::Map<String, Value> {
    file()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// `savedViewNameError`.
fn name_error(name: &str, views: &[View], editing: Option<&str>) -> Option<&'static str> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Some(t("Enter a name for this view."));
    }
    if trimmed.chars().count() > NAME_MAX {
        return Some(crate::i18n::once(tr!(
            "Use {max} characters or fewer.",
            max = NAME_MAX
        )));
    }
    views
        .iter()
        .any(|view| Some(view.id.as_str()) != editing && view.name.eq_ignore_ascii_case(trimmed))
        .then_some(t("A view with this name already exists."))
}

impl SavedViews {
    pub fn new<T: 'static>(kind: &'static Kind, window: &mut Window, cx: &mut Context<T>) -> Self {
        let views = read_all()
            .get(kind.storage_key)
            .and_then(|views| serde_json::from_value(views.clone()).ok())
            .unwrap_or_default();
        let name = cx.new(|cx| InputState::new(window, cx).placeholder(t(kind.placeholder)));
        Self {
            kind,
            views,
            selected: None,
            editor: None,
            name,
            save_failed: false,
        }
    }

    /// Writes the views; `false` when the file could not be written.
    fn persist(&mut self) -> bool {
        let Some(path) = file() else {
            return false;
        };
        let mut all = read_all();
        all.insert(
            self.kind.storage_key.into(),
            serde_json::to_value(&self.views).unwrap_or_default(),
        );
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let temp = path.with_extension("json.tmp");
        let written = serde_json::to_string_pretty(&all)
            .ok()
            .is_some_and(|text| std::fs::write(&temp, text).is_ok())
            && std::fs::rename(&temp, &path).is_ok();
        self.save_failed = !written;
        written
    }

    /// The selected view: the one picked, else the first that matches `preferences`. The match
    /// is remembered, so changing a control afterwards marks it modified.
    pub fn sync(&mut self, preferences: &Value) {
        let known = self
            .selected
            .as_ref()
            .is_some_and(|id| self.views.iter().any(|view| &view.id == id));
        if !known {
            self.selected = self
                .views
                .iter()
                .find(|view| &view.preferences == preferences)
                .map(|view| view.id.clone());
        }
    }

    fn current(&self) -> Option<&View> {
        let id = self.selected.as_ref()?;
        self.views.iter().find(|view| &view.id == id)
    }

    /// The trigger's text: the selected view's name (or "Views"), and whether it was modified.
    pub fn trigger(&self, preferences: &Value) -> (SharedString, bool) {
        match self.current() {
            Some(view) => (view.name.clone().into(), &view.preferences != preferences),
            None => (t("Views").into(), false),
        }
    }
}

pub trait SavedViewsHost: Sized + 'static {
    fn saved_views(&mut self) -> &mut SavedViews;
    fn saved_views_ref(&self) -> &SavedViews;
    fn view_preferences(&self) -> Value;
    fn apply_view(&mut self, preferences: Value, window: &mut Window, cx: &mut Context<Self>);
    fn close_views_menu(&mut self);
}

pub fn open_editor<T: SavedViewsHost>(
    this: &mut T,
    id: Option<String>,
    name: String,
    window: &mut Window,
    cx: &mut Context<T>,
) {
    this.close_views_menu();
    let views = this.saved_views();
    views.editor = Some(id);
    let input = views.name.clone();
    input.update(cx, |input, cx| input.set_value(name, window, cx));
    let handle = input.read(cx).focus_handle(cx);
    window.focus(&handle, cx);
    cx.notify();
}

/// The menu's rows: the views, "Save current view…", and for the selected view "Update saved
/// view" (when modified), "Rename view…" and "Delete view".
pub fn menu_rows<T: SavedViewsHost>(
    host: &T,
    theme: &Theme,
    cx: &mut Context<T>,
) -> Vec<AnyElement> {
    let saved = host.saved_views_ref();
    let preferences = host.view_preferences();
    let (_, modified) = saved.trigger(&preferences);
    let selected = saved.selected.clone();
    let muted = theme.muted_foreground.opacity(0.8);
    let mut rows: Vec<AnyElement> = Vec::new();
    for view in &saved.views {
        let checked = selected.as_deref() == Some(view.id.as_str()) && !modified;
        let (id, preferences) = (view.id.clone(), view.preferences.clone());
        rows.push(
            menu::row(SharedString::from(format!("saved-view-{}", view.id)), theme)
                .child(menu::glyph(
                    if checked { "check" } else { "bookmark" },
                    muted,
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(menu::Name(view.name.clone().into())),
                )
                .tip(view.name.clone())
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.close_views_menu();
                    this.saved_views().selected = Some(id.clone());
                    this.apply_view(preferences.clone(), window, cx);
                    cx.notify();
                }))
                .into_any_element(),
        );
    }
    if !saved.views.is_empty() {
        rows.push(menu::separator(theme).into_any_element());
    }
    let suggested = t((saved.kind.suggested_name)(&preferences));
    rows.push(
        menu::row("saved-view-save", theme)
            .child(menu::glyph("plus", muted))
            .child(menu::Name(t("Save current view…").into()))
            .on_click(cx.listener(move |this, _, window, cx| {
                open_editor(this, None, suggested.into(), window, cx);
            }))
            .into_any_element(),
    );
    if let Some(view) = saved.current() {
        let id = view.id.clone();
        if modified {
            let id = id.clone();
            rows.push(
                menu::row("saved-view-update", theme)
                    .child(menu::Name(t("Update saved view").into()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.close_views_menu();
                        let preferences = this.view_preferences();
                        let views = this.saved_views();
                        if let Some(view) = views.views.iter_mut().find(|view| view.id == id) {
                            view.preferences = preferences;
                        }
                        views.persist();
                        cx.notify();
                    }))
                    .into_any_element(),
            );
        }
        let (rename_id, name) = (id.clone(), view.name.clone());
        rows.push(
            menu::row("saved-view-rename", theme)
                .child(menu::Name(t("Rename view…").into()))
                .on_click(cx.listener(move |this, _, window, cx| {
                    open_editor(this, Some(rename_id.clone()), name.clone(), window, cx);
                }))
                .into_any_element(),
        );
        let destructive = theme.error_foreground;
        rows.push(
            menu::row("saved-view-delete", theme)
                .text_color(destructive)
                .child(menu::Name(t("Delete view").into()))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.close_views_menu();
                    let views = this.saved_views();
                    views.views.retain(|view| view.id != id);
                    if views.persist() {
                        views.selected = None;
                    }
                    cx.notify();
                }))
                .into_any_element(),
        );
    }
    rows
}

pub fn save<T: SavedViewsHost>(this: &mut T, cx: &mut Context<T>) {
    let preferences = this.view_preferences();
    let views = this.saved_views();
    let Some(editing) = views.editor.clone() else {
        return;
    };
    let name = views.name.read(cx).value().trim().to_owned();
    if name_error(&name, &views.views, editing.as_deref()).is_some() {
        return;
    }
    let id = match &editing {
        Some(id) => {
            let Some(view) = views.views.iter_mut().find(|view| &view.id == id) else {
                // `This saved view was removed`: keep the name, save it as a new view.
                views.editor = Some(None);
                cx.notify();
                return;
            };
            view.name = name;
            id.clone()
        }
        None => {
            let id = uuid::Uuid::new_v4().to_string();
            views.views.push(View {
                id: id.clone(),
                name,
                preferences,
            });
            id
        }
    };
    if views.persist() {
        views.selected = Some(id);
        views.editor = None;
    }
    cx.notify();
}

fn close<T: SavedViewsHost>(this: &mut T, cx: &mut Context<T>) {
    let views = this.saved_views();
    views.editor = None;
    views.save_failed = false;
    cx.notify();
}

/// The name dialog ("Save PR view" / "Rename PR view") over the whole window.
pub fn dialog<T: SavedViewsHost>(
    host: &T,
    theme: &Theme,
    window: &Window,
    cx: &mut Context<T>,
) -> Option<AnyElement> {
    let saved = host.saved_views_ref();
    let editing = saved.editor.clone()?;
    let name = saved.name.read(cx).value().to_string();
    let error = name_error(&name, &saved.views, editing.as_deref());
    let focused = saved.name.read(cx).focus_handle(cx).is_focused(window);
    let title = format!(
        "{} {} view",
        if editing.is_some() {
            t("Rename")
        } else {
            t("Save")
        },
        saved.kind.noun
    );
    let border: Hsla = if theme.is_dark() {
        gpui_kit::white().opacity(0.08)
    } else {
        theme.foreground.opacity(0.1)
    };
    let accent = theme.accent;
    let outline_hover = if theme.is_dark() {
        fade(theme.input, 0.64)
    } else {
        theme.accent.opacity(0.5)
    };
    let primary_hover = theme.primary_hover;
    let button = |id: &'static str| {
        div()
            .id(id)
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .h(dp(32.))
            .px(dp(11.))
            .rounded(radius())
            .border_1()
            .text_sm()
            .line_height(dp(20.))
            .font_weight(FontWeight::MEDIUM)
            .cursor_pointer()
    };
    let field = div()
        .flex()
        .items_center()
        .w_full()
        .h(dp(32.))
        .rounded(radius())
        .border_1()
        .border_color(if error.is_some() && !name.is_empty() {
            theme.destructive.opacity(0.36)
        } else if focused {
            theme.ring
        } else {
            theme.input
        })
        .bg(field_bg(theme))
        .shadow(if focused {
            vec![BoxShadow {
                color: theme.ring.opacity(0.24),
                offset: point(px(0.), px(0.)),
                blur_radius: px(0.),
                spread_radius: dp(4.),
                inset: true,
            }]
        } else {
            shadow_xs(theme)
        })
        .text_sm()
        .text_color(theme.foreground)
        .child(
            Input::new(&saved.name)
                .appearance(false)
                .h(dp(30.))
                .px(dp(11.)),
        );
    let card = div()
        .id("saved-view-dialog-card")
        .relative()
        .flex()
        .flex_col()
        .w_full()
        .max_w(dp(512.))
        .rounded(radius_2xl())
        .border_1()
        .border_color(border)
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
        .child(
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
                        .child(title),
                )
                .child(
                    div()
                        .text_sm()
                        .line_height(dp(20.))
                        .text_color(theme.muted_foreground)
                        .child(t(
                            "Save your search, filters, and sort order on this device.",
                        )),
                ),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .px_6()
                .pt_1()
                .pb_6()
                .child(
                    div()
                        .text_sm()
                        .line_height(dp(16.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(t("View name")),
                )
                .child(field)
                .children(error.filter(|_| !name.is_empty()).map(|error| {
                    div()
                        .text_sm()
                        .text_color(theme.error_foreground)
                        .child(error)
                }))
                .when(saved.save_failed, |panel| {
                    panel.child(
                        div()
                            .text_sm()
                            .text_color(theme.error_foreground)
                            .child("Could not save views on this device."),
                    )
                }),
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
                .rounded_b(radius_2xl() - px(1.))
                .child(
                    button("saved-view-cancel")
                        .border_color(theme.input)
                        .bg(field_bg(theme))
                        .shadow(shadow_xs(theme))
                        .text_color(theme.foreground)
                        .hover(move |style| style.bg(outline_hover))
                        .child(t("Cancel"))
                        .on_click(cx.listener(|this, _, _, cx| close(this, cx))),
                )
                .child(
                    button("saved-view-submit")
                        .border_color(theme.primary)
                        .bg(theme.primary)
                        .text_color(theme.primary_foreground)
                        .when(error.is_some(), |button| {
                            button.opacity(0.64).cursor_default()
                        })
                        .when(error.is_none(), |button| {
                            button
                                .hover(move |style| style.bg(primary_hover))
                                .on_click(cx.listener(|this, _, _, cx| save(this, cx)))
                        })
                        .child(t("Save")),
                ),
        )
        .child(
            div()
                .id("saved-view-close")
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
                .child(icon("x", dp(16.), theme.muted_foreground))
                .on_click(cx.listener(|this, _, _, cx| close(this, cx))),
        );
    let viewport = window.viewport_size();
    Some(
        deferred(
            anchored().position(point(px(0.), px(0.))).child(
                div()
                    .id("saved-view-dialog")
                    .w(viewport.width)
                    .h(viewport.height)
                    .flex()
                    .items_center()
                    .justify_center()
                    .p_4()
                    .bg(crate::ui::backdrop(theme))
                    .child(crate::ui::frost())
                    .occlude()
                    .on_mouse_down(
                        gpui_kit::MouseButton::Left,
                        cx.listener(|this, _, _, cx| close(this, cx)),
                    )
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                        match event.keystroke.key.as_str() {
                            "escape" => close(this, cx),
                            "enter" => save(this, cx),
                            _ => return,
                        }
                        cx.stop_propagation();
                    }))
                    .child(card),
            ),
        )
        .with_priority(3)
        .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_required_short_and_unique() {
        let views = vec![View {
            id: "a".into(),
            name: "Mine".into(),
            preferences: Value::Null,
        }];
        assert_eq!(
            name_error("  ", &views, None),
            Some("Enter a name for this view.")
        );
        assert_eq!(
            name_error("mine", &views, None),
            Some("A view with this name already exists.")
        );
        assert_eq!(name_error("mine", &views, Some("a")), None);
        assert!(name_error(&"x".repeat(81), &views, None).is_some());
    }
}
