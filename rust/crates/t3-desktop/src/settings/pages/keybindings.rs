//! `KeybindingsSettingsPanel`: the server's resolved keybindings grouped like the web
//! (`groupKeybindingRows`), each with its when clause, an actions menu and the shortcut, which a
//! click records anew (`server.upsertKeybinding`; Unassign / Remove / Reset use the same RPCs).

use std::sync::LazyLock;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, KeyDownEvent, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, deferred, div, px,
};
use serde_json::{Value, json};

use crate::settings::widgets::{self, Row};
use crate::settings::{SettingsView, page_section};
use crate::theme::Theme;
use crate::ui::icon;

#[derive(serde::Deserialize)]
struct Meta {
    order: Vec<String>,
    #[serde(rename = "groupOf")]
    group_of: std::collections::HashMap<String, String>,
    titles: Vec<(String, String)>,
    labels: std::collections::HashMap<String, String>,
    defaults: Vec<DefaultRule>,
}

#[derive(serde::Deserialize)]
struct DefaultRule {
    command: String,
    key: String,
    when: String,
}

/// Command labels, groups, order and `DEFAULT_RESOLVED_KEYBINDINGS`, exported from the web.
static META: LazyLock<Meta> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../../assets/settings/keybindings.json")).unwrap_or(
        Meta {
            order: Vec::new(),
            group_of: Default::default(),
            titles: Vec::new(),
            labels: Default::default(),
            defaults: Vec::new(),
        },
    )
});

/// `shortcutToKeybindingInput`.
fn shortcut_input(shortcut: &Value) -> String {
    let flag = |name: &str| shortcut[name].as_bool() == Some(true);
    let mut parts = Vec::new();
    for (name, part) in [
        ("modKey", "mod"),
        ("metaKey", "meta"),
        ("ctrlKey", "ctrl"),
        ("altKey", "alt"),
        ("shiftKey", "shift"),
    ] {
        if flag(name) {
            parts.push(part.to_owned());
        }
    }
    let key = shortcut["key"].as_str().unwrap_or_default();
    parts.push(match key {
        " " => "space".to_owned(),
        "escape" => "esc".to_owned(),
        key => key.to_owned(),
    });
    parts.join("+")
}

/// `whenAstToExpression`.
fn when_expression(node: &Value) -> String {
    let wrap = |node: &Value| match node["type"].as_str() {
        Some("identifier" | "not") => when_expression(node),
        _ => format!("({})", when_expression(node)),
    };
    match node["type"].as_str() {
        Some("identifier") => node["name"].as_str().unwrap_or_default().to_owned(),
        Some("not") => format!("!{}", wrap(&node["node"])),
        Some("and") => format!("{} && {}", wrap(&node["left"]), wrap(&node["right"])),
        Some("or") => format!("{} || {}", wrap(&node["left"]), wrap(&node["right"])),
        _ => String::new(),
    }
}

/// `commandLabel`: the exported label, or the command itself (`script.*` names its script).
fn command_label(command: &str) -> String {
    META.labels.get(command).cloned().unwrap_or_else(|| {
        command
            .strip_prefix("script.")
            .map_or_else(|| command.to_owned(), |name| format!("Run script: {name}"))
    })
}

/// A key part as the web's `Kbd` shows it.
fn key_caps(input: &str) -> Vec<String> {
    let mac = cfg!(target_os = "macos");
    input
        .split('+')
        .map(|part| {
            match (part, mac) {
                ("mod" | "meta", true) => "⌘",
                ("mod", false) | ("ctrl", _) => "Ctrl",
                ("meta", false) => "Super",
                ("shift", true) => "⇧",
                ("shift", false) => "Shift",
                ("alt", true) => "⌥",
                ("alt", false) => "Alt",
                ("esc", _) => "Esc",
                ("space", _) => "Space",
                ("arrowup", _) => "↑",
                ("arrowdown", _) => "↓",
                ("arrowleft", _) => "←",
                ("arrowright", _) => "→",
                ("enter", _) => "Enter",
                ("tab", _) => "Tab",
                ("backspace", _) => "Backspace",
                _ => return part.to_uppercase(),
            }
            .to_owned()
        })
        .collect()
}

#[derive(Clone)]
struct KbRow {
    command: String,
    key: String,
    when: String,
    source: &'static str,
    unassigned: bool,
    default: Option<(String, String)>,
}

fn rows(resolved: &[Value]) -> Vec<KbRow> {
    let mut rows: Vec<KbRow> = Vec::new();
    for rule in resolved {
        let Some(command) = rule["command"].as_str() else {
            continue;
        };
        let key = shortcut_input(&rule["shortcut"]);
        let when = when_expression(&rule["whenAst"]);
        let is_default = META
            .defaults
            .iter()
            .any(|entry| entry.command == command && entry.key == key && entry.when == when);
        let source = if command.starts_with("script.") {
            "Project"
        } else if is_default {
            "Default"
        } else {
            "Custom"
        };
        let default = META
            .defaults
            .iter()
            .find(|entry| entry.command == command && entry.key == key)
            .or_else(|| META.defaults.iter().find(|entry| entry.command == command))
            .map(|entry| (entry.key.clone(), entry.when.clone()));
        let unassigned = when == "false"
            && default
                .as_ref()
                .is_some_and(|(default_key, _)| *default_key == key);
        if rows
            .iter()
            .any(|row| row.command == command && row.key == key && row.when == when)
        {
            continue;
        }
        rows.push(KbRow {
            command: command.to_owned(),
            key,
            when,
            source,
            unassigned,
            default,
        });
    }
    let rank = |command: &str| {
        META.order
            .iter()
            .position(|known| known == command)
            .unwrap_or(usize::MAX)
    };
    rows.sort_by(|a, b| {
        rank(&a.command)
            .cmp(&rank(&b.command))
            .then_with(|| command_label(&a.command).cmp(&command_label(&b.command)))
            .then_with(|| a.key.cmp(&b.key))
    });
    rows
}

fn group_of(command: &str) -> &str {
    if command.starts_with("script.") {
        return "scripts";
    }
    META.group_of.get(command).map_or("other", String::as_str)
}

/// A shortcut recorded from a key press, as `keybindingFromKeyboardEvent` writes it.
pub fn recorded_key(event: &KeyDownEvent) -> Option<String> {
    let keys = &event.keystroke;
    let key = keys.key.as_str();
    if matches!(
        key,
        "shift" | "control" | "alt" | "platform" | "function" | ""
    ) {
        return None;
    }
    let mut parts = Vec::new();
    let mac = cfg!(target_os = "macos");
    if (mac && keys.modifiers.platform) || (!mac && keys.modifiers.control) {
        parts.push("mod");
    } else if keys.modifiers.control {
        parts.push("ctrl");
    }
    if !mac && keys.modifiers.platform {
        parts.push("meta");
    }
    if keys.modifiers.alt {
        parts.push("alt");
    }
    if keys.modifiers.shift {
        parts.push("shift");
    }
    let key = match key {
        "up" => "arrowup",
        "down" => "arrowdown",
        "left" => "arrowleft",
        "right" => "arrowright",
        "escape" => "esc",
        key => key,
    };
    parts.push(key);
    Some(parts.join("+"))
}

impl SettingsView {
    /// `server.upsertKeybinding` / `server.removeKeybinding`, with the web's failure toasts.
    pub fn keybinding_rpc(&mut self, method: &'static str, payload: Value, cx: &mut Context<Self>) {
        let failure = if method == "server.removeKeybinding" {
            "Unable to remove keybinding"
        } else {
            "Unable to save keybinding"
        };
        self.session.update(cx, |session, cx| {
            session.rpc(
                method,
                payload,
                cx,
                move |session, result, cx| match result {
                    Ok(value) => {
                        if let Some(resolved) = value["keybindings"].as_array() {
                            crate::keybindings::apply(resolved, cx);
                            session.keybindings = Some(resolved.clone());
                        }
                    }
                    Err(error) => crate::toast::show(
                        crate::toast::Toast::new(crate::toast::Kind::Error, failure)
                            .description(error),
                        cx,
                    ),
                },
            );
        });
    }

    /// Ends a shortcut recording with the pressed keys (Escape cancels).
    pub fn record_keybinding(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) -> bool {
        let Some((command, key, when)) = self.recording.clone() else {
            return false;
        };
        if event.keystroke.key == "escape" && !event.keystroke.modifiers.modified() {
            self.recording = None;
            cx.notify();
            return true;
        }
        let Some(next) = recorded_key(event) else {
            return true;
        };
        self.recording = None;
        let mut payload = json!({
            "command": command,
            "key": next,
            "replace": { "command": command, "key": key },
        });
        if !when.is_empty() && when != "false" {
            payload["when"] = Value::from(when.clone());
            payload["replace"]["when"] = Value::from(when);
        } else if when == "false" {
            payload["replace"]["when"] = Value::from("false");
        }
        self.keybinding_rpc("server.upsertKeybinding", payload, cx);
        cx.notify();
        true
    }
}

pub fn render(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let resolved = view
        .session
        .read(cx)
        .keybindings
        .clone()
        .unwrap_or_default();
    let query = view
        .inputs
        .get("keybindings-search")
        .map(|input| input.read(cx).value().to_string())
        .unwrap_or_default()
        .to_lowercase();
    let search = view.bare_text_field(
        "keybindings-search",
        "",
        "Search keybindings",
        window,
        cx,
        |_, _, cx| cx.notify(),
    );
    let config_path = view.session.read(cx).server_config["keybindingsConfigPath"]
        .as_str()
        .map(str::to_owned);
    let toolbar = div()
        .flex()
        .items_center()
        .gap_2()
        .px_4()
        .py_3()
        .child(
            widgets::field(theme, None)
                .flex_1()
                .h(px(34.))
                .pl(px(10.))
                .gap(px(8.))
                .child(icon(
                    "search",
                    px(14.),
                    widgets::fade(theme.muted_foreground, 0.8),
                ))
                .child(div().flex_1().min_w_0().child(search)),
        )
        .child(
            widgets::outline_button(
                "keybindings-add",
                Some("plus"),
                "Add keybinding",
                false,
                theme,
            )
            .h(px(32.))
            .opacity(0.64),
        )
        .child(
            widgets::outline_button(
                "keybindings-open-file",
                Some("file-braces"),
                "",
                false,
                theme,
            )
            .w(px(32.))
            .h(px(32.))
            .px_0()
            .tooltip(crate::ui::tip("Open keybindings.json"))
            .on_click(move |_, _, cx| {
                if let Some(path) = &config_path {
                    cx.open_with_system(std::path::Path::new(path));
                }
            }),
        );
    let warning = div()
        .id("keybindings-browser-warning")
        .flex()
        .items_center()
        .justify_center()
        .size(px(20.))
        .child(icon("triangle-alert", px(14.), theme.warning))
        .tooltip(crate::ui::tip(
            "The browser may claim some shortcuts first. The desktop app receives them all.",
        ))
        .into_any_element();
    let mut sections = vec![
        widgets::section(
            "keybindings",
            "Keybindings",
            Some(warning),
            None,
            widgets::group(vec![toolbar.into_any_element()], theme),
            theme,
        )
        .into_any_element(),
    ];
    let all = rows(&resolved);
    let mut titles = META.titles.clone();
    titles.retain(|(id, _)| id != "other");
    titles.push(("scripts".into(), "Project scripts".into()));
    titles.push(("other".into(), "Other".into()));
    for (group, heading) in titles {
        let group_rows: Vec<KbRow> = all
            .iter()
            .filter(|row| group_of(&row.command) == group)
            .filter(|row| {
                query.is_empty()
                    || command_label(&row.command).to_lowercase().contains(&query)
                    || row.command.to_lowercase().contains(&query)
                    || row.key.contains(&query)
            })
            .cloned()
            .collect();
        if group_rows.is_empty() {
            continue;
        }
        let elements = group_rows
            .iter()
            .enumerate()
            .map(|(index, row)| keybinding_row(view, row, index, theme, cx))
            .collect();
        sections.push(page_section(
            &format!("keybindings-{group}"),
            &heading,
            elements,
            theme,
        ));
    }
    sections
}

fn keybinding_row(
    view: &mut SettingsView,
    row: &KbRow,
    index: usize,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let id = format!("kb-{}-{index}", row.command);
    let recording = view.recording.as_ref().is_some_and(|(command, key, when)| {
        *command == row.command && *key == row.key && *when == row.when
    });
    let title = div()
        .flex()
        .items_center()
        .gap_2()
        .child(command_label(&row.command))
        .when(row.source != "Default", |title| {
            title.child(
                div()
                    .h(px(18.))
                    .px(px(5.))
                    .rounded(px(4.))
                    .border_1()
                    .border_color(theme.border)
                    .text_xs()
                    .line_height(px(16.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.foreground)
                    .child(if row.source == "Project" {
                        "Project"
                    } else {
                        "Custom"
                    }),
            )
        });
    let when_label = if row.when.is_empty() {
        "Always".to_owned()
    } else {
        row.when.clone()
    };
    let when = div()
        .flex()
        .items_center()
        .gap(px(6.))
        .h(px(24.))
        .child(
            div()
                .text_xs()
                .line_height(px(12.))
                .text_color(widgets::fade(theme.muted_foreground, 0.7))
                .child("When"),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .h(px(20.))
                .px(px(6.))
                .rounded(px(4.))
                .text_size(px(11.))
                .font_family(crate::assets::MONO_FONT)
                .font_weight(FontWeight::MEDIUM)
                .text_color(if row.when.is_empty() {
                    theme.muted_foreground
                } else {
                    theme.foreground
                })
                .child(when_label)
                .child(icon(
                    "chevron-down",
                    px(14.),
                    widgets::fade(theme.foreground, 0.6),
                )),
        );
    let menu_id = SharedString::from(format!("{id}-actions"));
    let open = view.open_menu.as_ref() == Some(&menu_id);
    let can_reset = row.source == "Custom" && row.default.is_some();
    let can_unassign = row.source == "Default";
    let can_remove = row.source != "Default" && !row.unassigned;
    let target = json!({
        "command": row.command,
        "key": row.key,
        "when": if row.when.is_empty() { Value::Null } else { Value::from(row.when.clone()) },
    });
    let mut actions: Vec<AnyElement> = Vec::new();
    if open {
        if can_reset {
            let (default_key, default_when) = row.default.clone().unwrap_or_default();
            let mut payload = json!({
                "command": row.command, "key": default_key, "replace": target.clone(),
            });
            if !default_when.is_empty() {
                payload["when"] = Value::from(default_when);
            }
            actions.push(menu_action(
                &id,
                "reset",
                "Reset to default",
                false,
                theme,
                cx,
                move |this, cx| {
                    this.keybinding_rpc("server.upsertKeybinding", payload.clone(), cx);
                },
            ));
        }
        if can_unassign {
            // `onUnassign`: the default rule with `when: false`.
            let payload = json!({
                "command": row.command, "key": row.key, "when": "false", "replace": target.clone(),
            });
            actions.push(menu_action(
                &id,
                "unassign",
                "Unassign",
                true,
                theme,
                cx,
                move |this, cx| {
                    this.keybinding_rpc("server.upsertKeybinding", payload.clone(), cx);
                },
            ));
        }
        if can_remove {
            let payload = target.clone();
            actions.push(menu_action(
                &id,
                "remove",
                "Remove",
                true,
                theme,
                cx,
                move |this, cx| {
                    this.keybinding_rpc("server.removeKeybinding", payload.clone(), cx);
                },
            ));
        }
    }
    let row_group = SharedString::from(format!("{id}-row"));
    let actions_trigger = div()
        .relative()
        // The actions button shows while the row is hovered or its menu is open.
        .when(!open, |trigger| {
            trigger
                .opacity(0.)
                .group_hover(row_group.clone(), |style| style.opacity(1.))
        })
        .child(
            widgets::ghost_button(menu_id.clone(), None, None, 28., theme)
                .child(icon("ellipsis", px(14.), theme.muted_foreground))
                .on_click(cx.listener({
                    let menu_id = menu_id.clone();
                    move |this, _, _, cx| this.toggle_menu(menu_id.clone(), cx)
                })),
        )
        .children((open && !actions.is_empty()).then(|| {
            deferred(
                div().absolute().top(px(32.)).right_0().child(
                    crate::ui::popup(theme)
                        .id(SharedString::from(format!("{id}-actions-popup")))
                        .min_w(px(160.))
                        .p_1()
                        .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                            this.open_menu = None;
                            cx.notify();
                        }))
                        .children(actions),
                ),
            )
            .with_priority(1)
        }));
    let hover_border = widgets::fade(theme.border, 0.7);
    let hover_bg = theme.accent;
    let pill = if recording {
        widgets::field(theme, Some(120.))
            .border_color(theme.primary)
            .text_color(theme.muted_foreground)
            .child("Press shortcut")
            .into_any_element()
    } else {
        let command = row.command.clone();
        let key = row.key.clone();
        let when = row.when.clone();
        div()
            .id(SharedString::from(format!("{id}-shortcut")))
            .flex()
            .items_center()
            .gap_1()
            .h(px(28.))
            .px(px(6.))
            .rounded(px(6.))
            .border_1()
            .border_color(gpui_kit::transparent_black())
            .cursor_pointer()
            .hover(move |style| style.border_color(hover_border).bg(hover_bg))
            .when(row.unassigned, |pill| {
                pill.text_sm()
                    .text_color(theme.muted_foreground)
                    .child("Unassigned")
            })
            .when(!row.unassigned, |pill| {
                pill.children(
                    key_caps(&row.key)
                        .into_iter()
                        .map(|cap| widgets::kbd(cap, theme)),
                )
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                this.recording = Some((command.clone(), key.clone(), when.clone()));
                window.focus(&this.focus_handle_of(), cx);
                cx.notify();
            }))
            .into_any_element()
    };
    div()
        .group(row_group)
        .child(
            Row::new("")
                .title_element(title)
                .description_element(when)
                .control(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(actions_trigger)
                        .child(pill),
                )
                .render(theme),
        )
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn menu_action(
    id: &str,
    action: &str,
    label: &'static str,
    destructive: bool,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
    run: impl Fn(&mut SettingsView, &mut Context<SettingsView>) + 'static,
) -> AnyElement {
    widgets::menu_item(
        SharedString::from(format!("{id}-{action}")),
        None,
        label,
        false,
        false,
        theme,
    )
    .when(destructive, |row| row.text_color(theme.error_foreground))
    .on_click(cx.listener(move |this, _, _, cx| {
        this.open_menu = None;
        run(this, cx);
        cx.notify();
    }))
    .into_any_element()
}
