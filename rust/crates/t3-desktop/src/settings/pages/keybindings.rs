//! `KeybindingsSettingsPanel`: the server's resolved keybindings grouped like the web
//! (`groupKeybindingRows`), each with its when clause, an actions menu and the shortcut. A row's
//! edits (a recorded key, a new clause) stay in its draft (`kb-draft:{row}`) until Save
//! (`server.upsertKeybinding`; Unassign / Remove / Reset use the same RPCs). "Add keybinding"
//! opens a new row (`kb-new`) with a command picker.

use std::sync::LazyLock;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, KeyDownEvent, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, deferred, div,
};
use serde_json::{Value, json};

use crate::i18n::{shown, t};
use crate::menu;
use crate::prefs::dp;
use crate::settings::lock::area;
use crate::settings::widgets::{self, Row};
use crate::settings::{SettingsView, page_section};
use crate::theme::Theme;
use crate::ui::Tipped as _;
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

/// The defaults' when clauses, for the known condition variables.
pub fn default_whens() -> impl Iterator<Item = &'static str> {
    META.defaults.iter().map(|rule| rule.when.as_str())
}

/// `commandLabel`: the exported label, or the command itself (`script.*` names its script).
pub fn command_label(command: &str) -> String {
    if let Some(n) = command.strip_prefix("thread.jump.") {
        return tr!("Thread: Jump: {n}", n);
    }
    if let Some(n) = command.strip_prefix("modelPicker.jump.") {
        return tr!("Model Picker: Jump: {n}", n);
    }
    if let Some(label) = META.labels.get(command) {
        return shown(label);
    }
    command.strip_prefix("script.").map_or_else(
        || command.to_owned(),
        |name| tr!("Run Script: {name}", name),
    )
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
    id: String,
    when_ast: Value,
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
        let when = super::keybinding_when::expression(&rule["whenAst"]);
        let is_default = META
            .defaults
            .iter()
            .any(|entry| entry.command == command && entry.key == key && entry.when == when);
        let source = if command.starts_with("script.") {
            t("Project")
        } else if is_default {
            "Default"
        } else {
            crate::i18n::meaning(0xe0d1_04c2_adfd_66b8, "Custom")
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
            id: format!("{command}|{key}|{when}"),
            when_ast: rule["whenAst"].clone(),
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

/// The scratch key of a row's draft (`useKeybindingRowEditor`); `new` is the Add row's.
fn draft_key(eid: &str) -> String {
    format!("kb-draft:{eid}")
}

/// `createKeybindingRowDraft`, plus what Escape and an unassigned row's first key restore.
fn seed_draft(view: &mut SettingsView, row: &KbRow) {
    view.scratch.entry(draft_key(&row.id)).or_insert_with(|| {
        json!({
            "key": row.key,
            "when": row.when_ast,
            "valid": true,
            "baseKey": row.key,
            "baseWhen": row.when,
            "unassigned": row.unassigned,
            "defaultWhen": row.default.as_ref().map(|(_, when)| when.clone()).unwrap_or_default(),
        })
    });
}

fn new_draft() -> Value {
    json!({
        "command": "",
        "key": "",
        "when": null,
        "valid": true,
        "baseKey": "",
        "baseWhen": "",
        "unassigned": false,
        "defaultWhen": "",
    })
}

fn draft_when(draft: &Value) -> String {
    super::keybinding_when::expression(&draft["when"])
}

/// `shortcutConflictKey`: modifiers resolved for this platform, so mod+k meets ctrl+k.
fn conflict_key(key: &str) -> Option<String> {
    let lowered = key.trim().to_lowercase();
    if lowered.is_empty() {
        return None;
    }
    let (body, plus) = match lowered.strip_suffix("++") {
        Some(body) => (body.to_owned(), true),
        None => (lowered.clone(), false),
    };
    let mut parts: Vec<&str> = body.split('+').collect();
    let main = if plus {
        "+".to_owned()
    } else {
        parts.pop()?.to_owned()
    };
    let mac = cfg!(target_os = "macos");
    let mut modifiers: Vec<&str> = parts
        .into_iter()
        .map(|part| match part {
            "mod" if mac => "meta",
            "mod" | "control" => "ctrl",
            "cmd" => "meta",
            other => other,
        })
        .collect();
    modifiers.sort_unstable();
    modifiers.dedup();
    let main = match main.as_str() {
        "space" => " ".to_owned(),
        "esc" => "escape".to_owned(),
        _ => main,
    };
    Some(format!("{}+{main}", modifiers.join("+")))
}

/// `keybindingConflictLabels`.
fn conflict_labels(rows: &[KbRow], own_id: &str, key: &str, when: &str) -> Vec<String> {
    let Some(target) = conflict_key(key) else {
        return Vec::new();
    };
    let always = |when: &str| when.is_empty() || when == "true";
    let mut labels: Vec<String> = rows
        .iter()
        .filter(|row| row.id != own_id)
        .filter(|row| conflict_key(&row.key).as_deref() == Some(target.as_str()))
        .filter(|row| {
            row.when != "false"
                && when != "false"
                && (always(&row.when) || always(when) || row.when == when)
        })
        .map(|row| command_label(&row.command))
        .collect();
    labels.sort();
    labels.dedup();
    labels
}

fn conflict_warning(id: &str, labels: &[String], theme: &Theme) -> Option<AnyElement> {
    if labels.is_empty() {
        return None;
    }
    let description = match labels.len() {
        1 => tr!("Conflicts with {command}.", command = labels[0]),
        2 | 3 => tr!("Conflicts with {command}.", command = labels.join(", ")),
        _ => tr!(
            "Conflicts with {commands}, and more.",
            commands = labels[..3].join(", ")
        ),
    };
    Some(
        div()
            .id(SharedString::from(format!("{id}-conflict")))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(dp(20.))
            .rounded(dp(4.))
            .hover(|style| style.bg(theme.warning.opacity(0.1)))
            .child(icon("triangle-alert", dp(14.), theme.warning))
            .tip(format!(
                "{description} {}",
                t("The most recent matching binding wins when both conditions can apply.")
            ))
            .into_any_element(),
    )
}

impl SettingsView {
    /// `server.upsertKeybinding` / `server.removeKeybinding`, with the web's failure toasts.
    /// A success drops `clear` (the saved row's draft, or the Add row).
    pub fn keybinding_rpc(
        &mut self,
        method: &'static str,
        payload: Value,
        clear: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let failure = if method == "server.removeKeybinding" {
            t("Unable to remove keybinding")
        } else {
            t("Unable to save keybinding")
        };
        self.scratch.insert("kb-saving".into(), Value::Bool(true));
        let view = cx.entity().downgrade();
        self.session.update(cx, |session, cx| {
            session.rpc(method, payload, cx, move |session, result, cx| {
                let saved = result.is_ok();
                match result {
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
                }
                let _ = view.update(cx, |view, cx| {
                    view.scratch.remove("kb-saving");
                    if saved && let Some(clear) = &clear {
                        view.scratch.remove(clear);
                    }
                    cx.notify();
                });
            });
        });
        cx.notify();
    }

    /// `captureKeybinding`: the pressed keys become the draft's key; bare Escape restores it.
    pub fn record_keybinding(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) -> bool {
        let Some((eid, _, _)) = self.recording.clone() else {
            return false;
        };
        let Some(draft) = self.scratch.get_mut(&draft_key(&eid)) else {
            self.recording = None;
            return false;
        };
        let when = draft_when(draft);
        let unassigned = draft["unassigned"] == true;
        if event.keystroke.key == "escape" && !event.keystroke.modifiers.modified() {
            draft["key"] = draft["baseKey"].clone();
            if unassigned && when == draft["defaultWhen"].as_str().unwrap_or_default() {
                draft["when"] =
                    super::keybinding_when::parse(draft["baseWhen"].as_str().unwrap_or_default())
                        .unwrap_or(Value::Null);
            }
            self.recording = None;
            cx.notify();
            return true;
        }
        let Some(next) = recorded_key(event) else {
            return true;
        };
        draft["key"] = Value::from(next);
        // Giving an unassigned row a shortcut brings back its default condition.
        if unassigned && when == "false" {
            draft["when"] =
                super::keybinding_when::parse(draft["defaultWhen"].as_str().unwrap_or_default())
                    .unwrap_or(Value::Null);
        }
        self.recording = None;
        cx.notify();
        true
    }
}

/// `Button size="sm"` primary: Save / Saving.
fn save_button(
    id: String,
    saving: bool,
    enabled: bool,
    theme: &Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    super::wizard::primary_button(
        id,
        if saving { t("Saving") } else { t("Save") },
        !enabled || saving,
        theme,
    )
}

/// `Input size="sm" font="mono"` that records a shortcut when clicked (`w-44`).
fn key_field(
    view: &SettingsView,
    eid: &str,
    key: &str,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let recording = view
        .recording
        .as_ref()
        .is_some_and(|(target, _, _)| target == eid);
    let eid = eid.to_owned();
    div()
        .id(SharedString::from(format!("kb-key-{eid}")))
        .child(
            widgets::field(theme, Some(176.))
                .font_family(crate::prefs::mono_font())
                .when(recording, |field| {
                    field.border_color(theme.primary).child(
                        div()
                            .text_color(theme.muted_foreground)
                            .child(t("Press shortcut")),
                    )
                })
                .when(!recording && key.is_empty(), |field| {
                    field.child(
                        div()
                            .text_color(theme.muted_foreground)
                            .child(t("Unassigned")),
                    )
                })
                .when(!recording && !key.is_empty(), |field| {
                    field.child(key.to_owned())
                }),
        )
        .cursor_text()
        .on_click(cx.listener(move |this, _, window, cx| {
            this.recording = Some((eid.clone(), String::new(), String::new()));
            window.focus(&this.focus_handle_of(), cx);
            cx.notify();
        }))
        .into_any_element()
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
        t("Search keybindings"),
        window,
        cx,
        |_, _, cx| cx.notify(),
    );
    let config_path = view.session.read(cx).server_config["keybindingsConfigPath"]
        .as_str()
        .map(str::to_owned);
    let adding = view.scratch.contains_key(&draft_key("new"));
    let grants = &view.session.read(cx).grants;
    let locked = grants.deny("settings:write");
    let opens = config_path.is_some() && !grants.deny("orchestration:operate");
    let toolbar = div()
        .flex()
        .items_center()
        .gap_2()
        .px_4()
        .py_3()
        .child(
            widgets::field(theme, None)
                .flex_1()
                .h(dp(34.))
                .pl(dp(9.))
                .gap(dp(4.))
                .child(icon(
                    "search",
                    dp(14.),
                    widgets::fade(theme.muted_foreground, 0.8),
                ))
                .child(div().flex_1().min_w_0().child(search)),
        )
        .child(
            widgets::full_size(widgets::outline_button(
                "keybindings-add",
                Some("plus"),
                t("Add keybinding"),
                false,
                theme,
            ))
            .when(adding || locked, |button| button.opacity(0.64))
            .when(!adding && !locked, |button| {
                button.on_click(cx.listener(|this, _, _, cx| {
                    this.scratch.insert(draft_key("new"), new_draft());
                    // `Combobox defaultOpen`.
                    this.open_menu = Some("kb-new-command".into());
                    this.inputs.remove("kb-new-command-search");
                    cx.notify();
                }))
            }),
        )
        .child(
            widgets::outline_button(
                "keybindings-open-file",
                Some("file-braces"),
                "",
                false,
                theme,
            )
            .w(dp(32.))
            .h(dp(32.))
            .px_0()
            .tip(t("Open keybindings.json"))
            .when(!opens, |button| button.opacity(0.64))
            .when(opens, |button| {
                button.on_click(move |_, _, cx| {
                    if let Some(path) = &config_path {
                        cx.open_with_system(std::path::Path::new(path));
                    }
                })
            }),
        );
    let warning = div()
        .id("keybindings-browser-warning")
        .flex()
        .items_center()
        .justify_center()
        .size(dp(20.))
        .child(icon("triangle-alert", dp(14.), theme.warning))
        .tip(t(
            "The browser may claim some shortcuts first. The desktop app receives them all.",
        ))
        .into_any_element();
    let mut sections = vec![
        widgets::section(
            "keybindings",
            t("Keybindings"),
            Some(warning),
            None,
            widgets::group(vec![toolbar.into_any_element()], theme),
            theme,
        )
        .into_any_element(),
    ];
    if locked {
        sections.push(
            div()
                .text_xs()
                .line_height(dp(16.))
                .text_color(theme.muted_foreground)
                .child(t(
                    "This connection can view keybindings but cannot change them.",
                ))
                .into_any_element(),
        );
    }
    let head = sections.len();
    let all = rows(&resolved);
    if adding {
        sections.push(
            widgets::group(vec![new_row(view, &all, theme, window, cx)], theme).into_any_element(),
        );
    }
    let mut titles = META.titles.clone();
    titles.retain(|(id, _)| id != "other");
    for (_, title) in &mut titles {
        *title = shown(title);
    }
    titles.push(("scripts".into(), t("Project scripts").into()));
    titles.push((
        "other".into(),
        crate::i18n::meaning(0x4b28_6598_d9c5_58e5, "Other").into(),
    ));
    let mut any = false;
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
        any = true;
        let elements = group_rows
            .iter()
            .map(|row| keybinding_row(view, row, &all, theme, window, cx))
            .collect();
        sections.push(page_section(
            &format!("keybindings-{group}"),
            &heading,
            elements,
            theme,
        ));
    }
    if !any {
        sections.push(
            widgets::group(
                vec![
                    div()
                        .px_4()
                        .py_12()
                        .flex()
                        .justify_center()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(t("No keybindings match your search."))
                        .into_any_element(),
                ],
                theme,
            )
            .into_any_element(),
        );
    }
    if locked {
        let rows = sections
            .drain(head..)
            .enumerate()
            .map(|(at, rows)| area(("kb-rows", at), rows, true, false));
        let rows: Vec<_> = rows.map(IntoElement::into_any_element).collect();
        sections.extend(rows);
    }
    sections
}

/// `buildKeybindingCommandOptions`: every known command, by label (usage commands keep their
/// order where the first one sorts).
fn command_options(rows: &[KbRow]) -> Vec<String> {
    let mut commands: Vec<String> = META.order.clone();
    for row in rows {
        if !commands.contains(&row.command) {
            commands.push(row.command.clone());
        }
    }
    let usage: Vec<String> = META
        .order
        .iter()
        .filter(|command| command.starts_with("usage."))
        .cloned()
        .collect();
    let first_usage = usage.first().cloned().unwrap_or_default();
    let sort_key = |command: &String| match usage.iter().position(|known| known == command) {
        Some(rank) => (command_label(&first_usage).to_lowercase(), rank),
        None => (command_label(command).to_lowercase(), 0),
    };
    commands.sort_by_key(sort_key);
    commands
}

/// `NewKeybindingSettingsRow`.
fn new_row(
    view: &mut SettingsView,
    all: &[KbRow],
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let draft = view
        .scratch
        .get(&draft_key("new"))
        .cloned()
        .unwrap_or_else(new_draft);
    let command = draft["command"].as_str().unwrap_or_default().to_owned();
    let key = draft["key"].as_str().unwrap_or_default().to_owned();
    let when = draft_when(&draft);
    let saving = view.scratch.contains_key("kb-saving");
    let can_save = !command.is_empty() && !key.trim().is_empty() && draft["valid"] != false;
    let conflicts = conflict_labels(all, "new", &key, &when);
    let when_control =
        super::keybinding_when::control(view, "new", &when, |_| {}, theme, window, cx);

    let menu_id = SharedString::from("kb-new-command");
    let open = view.open_menu.as_ref() == Some(&menu_id);
    let trigger = widgets::select_trigger(
        "kb-new-command-trigger",
        None,
        if command.is_empty() {
            t("Command").to_owned()
        } else {
            command_label(&command)
        },
        224.,
        theme,
    )
    .on_click(cx.listener(|this, _, _, cx| {
        this.inputs.remove("kb-new-command-search");
        this.toggle_menu("kb-new-command", cx);
    }));
    let popup = open.then(|| {
        let search = view.bare_text_field(
            "kb-new-command-search",
            "",
            t("Search"),
            window,
            cx,
            |_, _, cx| cx.notify(),
        );
        let query = view
            .inputs
            .get("kb-new-command-search")
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        let mut shortcuts: std::collections::HashMap<&str, Vec<(String, String)>> =
            Default::default();
        for row in all.iter().filter(|row| !row.unassigned) {
            shortcuts
                .entry(row.command.as_str())
                .or_default()
                .push((key_caps(&row.key).join("+"), row.when.clone()));
        }
        let field = view.inputs.get("kb-new-command-search");
        let field = field.map(|input| gpui_kit::Focusable::focus_handle(input.read(cx), cx));
        let picks = !query.is_empty();
        let options: Vec<AnyElement> = command_options(all)
            .into_iter()
            .filter(|option| {
                query.is_empty()
                    || command_label(option).to_lowercase().contains(&query)
                    || option.to_lowercase().contains(&query)
            })
            .enumerate()
            .map(|(index, option)| {
                let hover = widgets::fade(theme.foreground, 0.09);
                let first = picks && index == 0;
                let labels = shortcuts.get(option.as_str()).cloned().unwrap_or_default();
                let pick = option.clone();
                let row = div()
                    .id(SharedString::from(format!("kb-new-command-{option}")))
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .min_h(dp(28.))
                    .px_2()
                    .py_1()
                    .line_height(dp(20.))
                    .rounded(dp(4.))
                    .text_sm()
                    .text_color(theme.foreground)
                    .cursor_pointer()
                    .hover(move |style| style.bg(hover))
                    .when(option == command, |row| {
                        row.bg(widgets::fade(theme.foreground, 0.06))
                    })
                    .when(first, |row| row.bg(hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(draft) = this.scratch.get_mut(&draft_key("new")) {
                            draft["command"] = Value::from(pick.clone());
                        }
                        this.open_menu = None;
                        cx.notify();
                    }))
                    .child(command_label(&option))
                    .when(!labels.is_empty(), |row| {
                        row.child(
                            div()
                                .flex()
                                .flex_col()
                                .flex_none()
                                .items_end()
                                .gap_1()
                                .children(
                                    labels
                                        .into_iter()
                                        .map(|(label, _)| widgets::kbd(label, theme)),
                                ),
                        )
                    });
                menu::reachable(row, command_label(&option), hover).into_any_element()
            })
            .collect();
        let empty = options.is_empty();
        deferred(
            div().absolute().top(dp(32.)).left_0().child(
                menu::panel(theme)
                    .when_some(field, |popup, field| popup.searched_by(field, picks))
                    .id("kb-new-command-popup")
                    .flex()
                    .flex_col()
                    .w(dp(384.))
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| this.pressed_outside(cx)))
                    .child(
                        div().px_3().pt(dp(9.)).pb(dp(1.)).child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .h(dp(33.))
                                .pb(dp(6.))
                                .border_b_1()
                                .border_color(theme.ring)
                                .child(icon(
                                    "search",
                                    dp(16.),
                                    widgets::fade(theme.muted_foreground, 0.55),
                                ))
                                .child(div().flex_1().min_w_0().child(search)),
                        ),
                    )
                    .child(
                        menu::List::new("kb-new-command-list")
                            .flex()
                            .flex_col()
                            .max_h(dp(320.))
                            .p_1()
                            .when(empty, |list| {
                                list.child(
                                    div()
                                        .p_1()
                                        .text_center()
                                        .text_sm()
                                        .text_color(theme.muted_foreground)
                                        .child(t("No results found.")),
                                )
                            })
                            .children(options),
                    ),
            ),
        )
        .with_priority(1)
    });
    let command_select = div().relative().flex_none().child(trigger).children(popup);
    let key_input = key_field(view, "new", &key, theme, cx);
    let save = save_button("kb-new-save".into(), saving, can_save, theme).when(
        can_save && !saving,
        |button| {
            button.on_click(cx.listener(|this, _, _, cx| {
                let Some(draft) = this.scratch.get(&draft_key("new")).cloned() else {
                    return;
                };
                let when = draft_when(&draft);
                let mut payload = json!({
                    "command": draft["command"],
                    "key": draft["key"].as_str().unwrap_or_default().trim(),
                });
                if !when.trim().is_empty() {
                    payload["when"] = Value::from(when.trim());
                }
                this.keybinding_rpc(
                    "server.upsertKeybinding",
                    payload,
                    Some(draft_key("new")),
                    cx,
                );
            }))
        },
    );
    let cancel = widgets::ghost_button("kb-new-cancel", None, None, 28., theme)
        .child(icon("x", dp(14.), theme.muted_foreground))
        .tip(t("Cancel"))
        .on_click(cx.listener(|this, _, _, cx| {
            this.scratch.remove(&draft_key("new"));
            if this
                .recording
                .as_ref()
                .is_some_and(|(target, _, _)| target == "new")
            {
                this.recording = None;
            }
            this.open_menu = None;
            cx.notify();
        }));
    div()
        .bg(widgets::fade(theme.muted, 0.15))
        .child(
            Row::new(t("New keybinding"))
                .description_element(
                    div()
                        .flex()
                        .items_center()
                        .gap(dp(6.))
                        .h(dp(24.))
                        .child(
                            div()
                                .text_xs()
                                .line_height(dp(12.))
                                .text_color(widgets::fade(theme.muted_foreground, 0.7))
                                .child(crate::i18n::meaning(0xa871_9ef2_8bc7_0f35, "When")),
                        )
                        .child(when_control),
                )
                .control(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(command_select)
                        .children(conflict_warning("kb-new", &conflicts, theme))
                        .child(key_input)
                        .child(save)
                        .child(cancel),
                )
                .render(theme),
        )
        .into_any_element()
}

fn keybinding_row(
    view: &mut SettingsView,
    row: &KbRow,
    all: &[KbRow],
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let id = format!("kb-{}", row.id);
    let draft = view.scratch.get(&draft_key(&row.id)).cloned();
    let key_draft = draft
        .as_ref()
        .and_then(|draft| draft["key"].as_str().map(str::to_owned))
        .unwrap_or_else(|| row.key.clone());
    let when_draft = draft.as_ref().map_or_else(|| row.when.clone(), draft_when);
    let valid = draft.as_ref().is_none_or(|draft| draft["valid"] != false);
    let dirty = key_draft != row.key || when_draft != row.when;
    let recording = view
        .recording
        .as_ref()
        .is_some_and(|(target, _, _)| *target == row.id);
    let saving = view.scratch.contains_key("kb-saving");
    let conflicts = conflict_labels(all, &row.id, &key_draft, &when_draft);
    let title = div()
        .id(SharedString::from(format!("{id}-title")))
        .flex()
        .items_center()
        .gap_2()
        .tip(row.command.clone())
        .child(command_label(&row.command))
        .when(row.source != "Default", |title| {
            title.child(
                div()
                    .h(dp(18.))
                    .px(dp(5.))
                    .rounded(dp(4.))
                    .border_1()
                    .border_color(theme.border)
                    .text_xs()
                    .line_height(dp(16.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.foreground)
                    .child(if row.source == "Project" {
                        t("Project")
                    } else {
                        crate::i18n::meaning(0xe0d1_04c2_adfd_66b8, "Custom")
                    }),
            )
        });
    let description: AnyElement = if row.unassigned && !dirty {
        div()
            .child(t(
                "No keyboard shortcut assigned. Click Unassigned to set one.",
            ))
            .into_any_element()
    } else {
        let seed = row.clone();
        let control = super::keybinding_when::control(
            view,
            &row.id,
            &when_draft,
            move |this| seed_draft(this, &seed),
            theme,
            window,
            cx,
        );
        div()
            .flex()
            .items_center()
            .gap(dp(6.))
            .h(dp(24.))
            .child(
                div()
                    .text_xs()
                    .line_height(dp(12.))
                    .text_color(widgets::fade(theme.muted_foreground, 0.7))
                    .child(crate::i18n::meaning(0xa871_9ef2_8bc7_0f35, "When")),
            )
            .child(control)
            .into_any_element()
    };
    let menu_id = SharedString::from(format!("{id}-actions"));
    let open = view.open_menu.as_ref() == Some(&menu_id);
    let can_reset = row.source == "Custom" && row.default.is_some();
    let can_unassign = row.source == "Default";
    let can_remove = row.source != "Default" && !row.unassigned;
    let target = {
        let mut target = json!({ "command": row.command, "key": row.key });
        if !row.when.trim().is_empty() {
            target["when"] = Value::from(row.when.clone());
        }
        target
    };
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
            let clear = draft_key(&row.id);
            actions.push(menu_action(
                &id,
                "reset",
                crate::i18n::meaning(0xe373_8ef0_423d_dfe7, "Reset to default"),
                false,
                theme,
                cx,
                move |this, cx| {
                    this.keybinding_rpc(
                        "server.upsertKeybinding",
                        payload.clone(),
                        Some(clear.clone()),
                        cx,
                    );
                },
            ));
        }
        if can_unassign {
            // `onUnassign`: the default rule with `when: false`.
            let payload = json!({
                "command": row.command, "key": row.key, "when": "false", "replace": target.clone(),
            });
            let clear = draft_key(&row.id);
            actions.push(menu_action(
                &id,
                "unassign",
                t("Unassign"),
                true,
                theme,
                cx,
                move |this, cx| {
                    this.keybinding_rpc(
                        "server.upsertKeybinding",
                        payload.clone(),
                        Some(clear.clone()),
                        cx,
                    );
                },
            ));
        }
        if can_remove {
            let payload = target.clone();
            let clear = draft_key(&row.id);
            actions.push(menu_action(
                &id,
                "remove",
                t("Remove"),
                true,
                theme,
                cx,
                move |this, cx| {
                    this.keybinding_rpc(
                        "server.removeKeybinding",
                        payload.clone(),
                        Some(clear.clone()),
                        cx,
                    );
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
                .child(icon("ellipsis", dp(14.), theme.muted_foreground))
                .on_click(cx.listener({
                    let menu_id = menu_id.clone();
                    move |this, _, _, cx| this.toggle_menu(menu_id.clone(), cx)
                })),
        )
        .children((open && !actions.is_empty()).then(|| {
            deferred(
                div().absolute().top(dp(32.)).right_0().child(
                    menu::surface(theme)
                        .id(SharedString::from(format!("{id}-actions-popup")))
                        .min_w(dp(160.))
                        .on_mouse_down_out(cx.listener(|this, _, _, cx| this.pressed_outside(cx)))
                        .children(actions),
                ),
            )
            .with_priority(1)
        }));
    let show_pill = !recording && !dirty && !row.key.is_empty();
    let save = dirty.then(|| {
        let enabled = !key_draft.trim().is_empty() && valid;
        let row_id = row.id.clone();
        let command = row.command.clone();
        let target = target.clone();
        save_button(format!("{id}-save"), saving, enabled, theme)
            .when(enabled && !saving, |button| {
                button.on_click(cx.listener(move |this, _, _, cx| {
                    let Some(draft) = this.scratch.get(&draft_key(&row_id)).cloned() else {
                        return;
                    };
                    let when = draft_when(&draft);
                    let mut payload = json!({
                        "command": command,
                        "key": draft["key"].as_str().unwrap_or_default().trim(),
                        "replace": target,
                    });
                    if !when.trim().is_empty() {
                        payload["when"] = Value::from(when.trim());
                    }
                    this.keybinding_rpc(
                        "server.upsertKeybinding",
                        payload,
                        Some(draft_key(&row_id)),
                        cx,
                    );
                }))
            })
            .into_any_element()
    });
    let key_control = if show_pill {
        let hover_border = widgets::fade(theme.border, 0.7);
        let hover_bg = theme.accent;
        let seed = row.clone();
        div()
            .id(SharedString::from(format!("{id}-shortcut")))
            .flex()
            .items_center()
            .gap_1()
            .h(dp(28.))
            .px(dp(6.))
            .mr(dp(-6.))
            .rounded(dp(6.))
            .border_1()
            .border_color(gpui_kit::transparent_black())
            .cursor_pointer()
            .hover(move |style| style.border_color(hover_border).bg(hover_bg))
            .when(row.unassigned, |pill| {
                pill.text_sm()
                    .text_color(theme.muted_foreground)
                    .child(t("Unassigned"))
            })
            .when(!row.unassigned, |pill| {
                pill.children(
                    key_caps(&row.key)
                        .into_iter()
                        .map(|cap| widgets::kbd(cap, theme)),
                )
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                seed_draft(this, &seed);
                this.recording = Some((seed.id.clone(), String::new(), String::new()));
                window.focus(&this.focus_handle_of(), cx);
                cx.notify();
            }))
            .into_any_element()
    } else {
        let seed = row.clone();
        seed_draft(view, &seed);
        key_field(view, &row.id, &key_draft, theme, cx)
    };
    div()
        .group(row_group)
        .child(
            Row::new("")
                .title_element(title)
                .description_element(description)
                .control(
                    div()
                        .flex()
                        .flex_wrap()
                        .justify_end()
                        .items_center()
                        .gap(dp(6.))
                        .children(conflict_warning(&id, &conflicts, theme))
                        .child(actions_trigger)
                        .children(save)
                        .child(key_control),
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
