//! `CatalogCombobox`: a field that finds an entry of a provider's catalog by its name or its id.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Focusable as _, InteractiveElement as _, IntoElement as _, KeyDownEvent,
    MouseButton, ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _,
    Window, deferred, div,
};
use serde_json::Value;

use crate::palette::search::normalize;
use crate::prefs::dp;
use crate::settings::SettingsView;
use crate::settings::widgets::{self, fade};
use crate::theme::Theme;

pub struct Combobox<'a> {
    pub id: &'static str,
    /// `{id, name}` each.
    pub entries: &'a [Value],
    pub value: &'a str,
    pub hint: &'static str,
    /// What stands in the list when nothing matches.
    pub empty: &'static str,
    /// Shows each entry's id under its name, for ids people search by.
    pub shows_ids: bool,
}

fn text<'a>(entry: &'a Value, key: &str) -> &'a str {
    entry[key].as_str().unwrap_or_default()
}

impl Combobox<'_> {
    pub fn render(
        self,
        view: &mut SettingsView,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<SettingsView>,
        on_pick: impl Fn(&mut SettingsView, String, &mut Context<SettingsView>) + Clone + 'static,
    ) -> AnyElement {
        let id = self.id;
        let field_id = format!("{id}-search");
        let menu_id = SharedString::from(format!("{id}-combobox"));
        let picked = self.entries.iter().find(|e| text(e, "id") == self.value);
        let name = picked.map_or("", |entry| text(entry, "name")).to_owned();
        let field = view.unframed_field(&field_id, &name, self.hint, window, cx, |_, _, _| {});
        let input = view.inputs[&field_id].clone();
        let focus = input.read(cx).focus_handle(cx);
        let focused = focus.is_focused(window);
        let mut open = view.open_menu.as_ref() == Some(&menu_id);
        if open && !focused {
            view.open_menu = None;
            open = false;
        }
        let typed = input.read(cx).value().to_string();
        if !open && !focused && typed != name {
            let name = name.clone();
            input.update(cx, |input, cx| input.set_value(name, window, cx));
        }
        // Typing opens the list; until then it holds every entry.
        let query = if typed == name { "" } else { typed.as_str() };
        let query_key = format!("{id}-query");
        let before = view.scratch.insert(query_key, Value::from(query));
        if before.is_none_or(|before| before != query) {
            view.menu_at.set(None);
            if focused && !open && !query.is_empty() {
                view.open_menu = Some(menu_id.clone());
                open = true;
            }
        }
        let wanted = normalize(query);
        let found: Vec<&Value> = self
            .entries
            .iter()
            .filter(|entry| {
                let holds = |key| normalize(text(entry, key)).contains(&wanted);
                holds("name") || holds("id")
            })
            .collect();
        let at = view.menu_at.get().or_else(|| {
            let chosen = found.iter().position(|e| text(e, "id") == self.value);
            chosen.or((!found.is_empty()).then_some(0))
        });
        let ids: Vec<String> = found.iter().map(|e| text(e, "id").to_owned()).collect();
        let close = {
            let (field_id, name) = (field_id.clone(), name.clone());
            move |this: &mut SettingsView, window: &mut Window, cx: &mut Context<SettingsView>| {
                this.open_menu = None;
                if let Some(input) = this.inputs.get(&field_id).cloned() {
                    let name = name.clone();
                    input.update(cx, |input, cx| input.set_value(name, window, cx));
                }
                cx.notify();
            }
        };
        let choose = {
            let field_id = field_id.clone();
            let names: Vec<String> = found.iter().map(|e| text(e, "name").to_owned()).collect();
            let ids = ids.clone();
            move |this: &mut SettingsView,
                  index: usize,
                  window: &mut Window,
                  cx: &mut Context<SettingsView>| {
                let (Some(id), Some(name)) = (ids.get(index), names.get(index)) else {
                    return;
                };
                this.open_menu = None;
                if let Some(input) = this.inputs.get(&field_id).cloned() {
                    let name = name.clone();
                    input.update(cx, |input, cx| input.set_value(name, window, cx));
                }
                on_pick(this, id.clone(), cx);
                cx.notify();
            }
        };
        let count = found.len();
        let scroll = view.nested_scrolls.entry(id).or_default().clone();
        let on_key = {
            let (menu_id, choose, scroll) = (menu_id.clone(), choose.clone(), scroll.clone());
            let close = close.clone();
            cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                let keys = &event.keystroke;
                if keys.modifiers.modified() {
                    return;
                }
                let open = this.open_menu.as_ref() == Some(&menu_id);
                match keys.key.as_str() {
                    "down" | "up" if !open => this.open_menu = Some(menu_id.clone()),
                    "down" | "up" if count > 0 => {
                        let from = at.unwrap_or(0);
                        let to = match keys.key.as_str() {
                            "down" => (from + 1) % count,
                            _ => (from + count - 1) % count,
                        };
                        this.menu_at.set(Some(to));
                        scroll.scroll_to_item(to);
                    }
                    "enter" if open => {
                        if let Some(at) = at {
                            choose(this, at, window, cx);
                        }
                    }
                    "escape" if open => close(this, window, cx),
                    "tab" if open => {
                        close(this, window, cx);
                        return;
                    }
                    _ => return,
                }
                cx.stop_propagation();
                cx.notify();
            })
        };
        let opens = {
            let menu_id = menu_id.clone();
            cx.listener(move |this, _: &gpui_kit::MouseDownEvent, _, cx| {
                if this.open_menu.as_ref() != Some(&menu_id) {
                    this.menu_at.set(None);
                    this.open_menu = Some(menu_id.clone());
                    cx.notify();
                }
            })
        };
        let popup = open.then(|| {
            let hover = fade(theme.foreground, 0.09);
            let rows = found.iter().enumerate().map(|(index, entry)| {
                let (entry_id, entry_name) = (text(entry, "id"), text(entry, "name"));
                let chosen = entry_id == self.value;
                let under = self.shows_ids && !entry_id.is_empty() && entry_id != entry_name;
                let choose = choose.clone();
                div()
                    .id(SharedString::from(format!("{id}-entry-{index}")))
                    .flex()
                    .flex_col()
                    .justify_center()
                    .min_h(dp(28.))
                    .px_2()
                    .py_1()
                    .rounded(dp(4.))
                    .cursor_pointer()
                    .text_sm()
                    .line_height(dp(20.))
                    .text_color(theme.foreground)
                    .when(chosen, |row| row.bg(fade(theme.foreground, 0.06)))
                    .when(at == Some(index), |row| row.bg(hover))
                    .on_hover(cx.listener(move |this, over: &bool, _, cx| {
                        if *over && this.menu_at.replace(Some(index)) != Some(index) {
                            cx.notify();
                        }
                    }))
                    .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        choose(this, index, window, cx);
                    }))
                    .child(div().truncate().child(entry_name.to_owned()))
                    .when(under, |row| {
                        row.child(
                            div()
                                .truncate()
                                .text_xs()
                                .line_height(dp(16.))
                                .text_color(theme.muted_foreground)
                                .child(entry_id.to_owned()),
                        )
                    })
            });
            let rows: Vec<AnyElement> = rows.map(gpui_kit::IntoElement::into_any_element).collect();
            let list = if rows.is_empty() {
                div()
                    .p_2()
                    .text_center()
                    .text_sm()
                    .line_height(dp(20.))
                    .text_color(theme.muted_foreground)
                    .child(self.empty)
                    .into_any_element()
            } else {
                let area = div()
                    .id(SharedString::from(format!("{id}-list")))
                    .max_h(dp(256.))
                    .p_1()
                    .children(rows);
                div()
                    .relative()
                    .child(widgets::nested_scroll(area, &scroll))
                    .child(crate::ui::scroll_fades(&scroll, 24., theme.glass))
                    .into_any_element()
            };
            let anchor =
                gpui_kit::Bounds::new(gpui_kit::Point::default(), gpui_kit::size(dp(1.), dp(28.)));
            let width = field_width();
            deferred(
                div().absolute().top_0().left_0().child(
                    gpui_kit::anchored()
                        .position_mode(gpui_kit::AnchoredPositionMode::Local)
                        .anchor(gpui_kit::Anchor::TopLeft)
                        .attach(anchor, gpui_kit::Anchor::BottomLeft)
                        .offset(gpui_kit::point(gpui_kit::px(0.), dp(4.)))
                        .snap_to_window_with_margin(dp(4.))
                        .child(
                            crate::ui::popup(theme)
                                .id(SharedString::from(format!("{id}-popup")))
                                .w(dp(width))
                                .on_mouse_down(MouseButton::Left, |_, window, _| {
                                    window.prevent_default();
                                })
                                .child(list),
                        ),
                ),
            )
            .with_priority(1)
        });
        let frame = widgets::field(theme, None)
            .w_full()
            .when(focused, |frame| widgets::focus_ring(frame, theme))
            .on_mouse_down(MouseButton::Left, opens)
            .capture_key_down(on_key)
            .child(div().flex_1().min_w_0().child(field));
        div()
            .relative()
            .w_full()
            .child(frame)
            .children(popup)
            .into_any_element()
    }
}

/// The field fills `w-64 max-w-full`, or its row where that is narrow.
pub fn field_width() -> f32 {
    256_f32.min(widgets::place() - 32.)
}
