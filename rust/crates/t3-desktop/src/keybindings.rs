//! The server's resolved keybindings (`config.keybindings`, then `keybindingsUpdated`): the
//! defaults merged with the user's `keybindings.json`, bound as the web binds them. Each rule
//! for a command this client has becomes a GPUI binding; until the server's list arrives (or
//! while it is empty) the compiled defaults (`crate::default_bindings`) stand.
//!
//! A rule's `when` maps onto GPUI key contexts. `terminalFocus` is the terminal's `Terminal`
//! context and `isMac` is known here; a rule that needs any other condition is left unbound
//! rather than bound too widely.

use gpui_kit::{Action, App, Global, KeyBinding, KeyBindingContextPredicate, Keystroke, Unbind};
use serde_json::Value;

use crate::terminal::drawer::{
    CloseTerminal, NewTerminal, NextTerminal, PreviousTerminal, SplitTerminal,
    SplitTerminalVertical, ToggleTerminal,
};
use crate::workspace::navigation::{COMMANDS as GOES, Go};
use crate::{
    CycleAppearance, NewLocalThread, NewScratchThread, PinThread, SettleThread, TogglePalette,
    ToggleRightPanel, ToggleSidebar, UndoThreadAction,
};

/// One bound rule, kept so the next list can unbind it.
#[derive(Clone, PartialEq)]
struct Bound {
    keys: String,
    context: Option<String>,
    command: String,
    /// The web's label spec, e.g. `mod+shift+n`.
    spec: String,
}

#[derive(Default)]
struct ServerBindings {
    bound: Vec<Bound>,
    /// `(command, spec)` for every resolved rule, bound here or not: shortcut labels.
    labels: Vec<(String, String)>,
    /// The same with the rules whose condition is not known here.
    listed: Vec<(String, String)>,
    /// Every rule: its keys, command and condition, for [`composer_command`].
    rules: Vec<(Keystroke, String, Value)>,
}

impl Global for ServerBindings {}

/// The GPUI action name a command runs here (what an `Unbind` names).
fn action_name(command: &str) -> Option<&'static str> {
    Some(match command {
        "sidebar.toggle" => "t3::ToggleSidebar",
        "rightPanel.toggle" => "t3::ToggleRightPanel",
        "rightPanel.toggleMaximized" => "t3::ToggleRightPanelMaximized",
        "rightPanel.close" => "t3::CloseRightPanelSurface",
        "rightPanel.new" => "t3::NewRightPanelSurface",
        "threadPanel.toggle" => "t3::ToggleThreadDetails",
        "diff.toggle" => "t3::ToggleDiff",
        "commandPalette.toggle" => "t3::TogglePalette",
        "filePicker.toggle" => "t3::ToggleFilePicker",
        "projectSearch.toggle" => "t3::ToggleProjectSearch",
        "chat.new" => "t3::NewThread",
        "chat.newLocal" => "t3::NewLocalThread",
        "chat.find" => "t3::FindInThread",
        "chat.citeSelection" => "t3::CiteSelection",
        "chat.newWithoutProject" => "t3::NewScratchThread",
        "appearance.cycle" => "t3::CycleAppearance",
        "usage.open" => "t3::OpenUsage",
        _ if is_usage(command) => "usage::Show",
        "thread.settle" => "t3::SettleThread",
        "thread.pin" => "t3::PinThread",
        "thread.copyReference" => "t3::CopyReference",
        "thread.undo" => "t3::UndoThreadAction",
        "editor.openFavorite" => "t3::OpenFavoriteEditor",
        "composer.dictation" => "voice::Dictate",
        "terminal.toggle" => "terminal::ToggleTerminal",
        "terminal.split" => "terminal::SplitTerminal",
        "terminal.splitVertical" => "terminal::SplitTerminalVertical",
        "terminal.new" => "terminal::NewTerminal",
        "terminal.close" => "terminal::CloseTerminal",
        "terminal.previous" => "terminal::PreviousTerminal",
        "terminal.next" => "terminal::NextTerminal",
        _ if is_composer(command) => "composer::Run",
        _ if GOES.contains(&command) => "t3::Go",
        _ => script_id(command).map(|_| "t3::RunScript")?,
    })
}

/// `projectScriptIdFromCommand`.
fn script_id(command: &str) -> Option<&str> {
    command.strip_prefix("script.")?.strip_suffix(".run")
}

/// A metric or period of the Usage page.
fn is_usage(command: &str) -> bool {
    crate::usage::commands().any(|(known, _)| known == command)
}

fn is_composer(command: &str) -> bool {
    crate::composer::keys::COMMANDS.contains(&command)
}

fn action(command: &str) -> Option<Box<dyn Action>> {
    Some(match command {
        "sidebar.toggle" => Box::new(ToggleSidebar),
        "rightPanel.toggle" => Box::new(ToggleRightPanel),
        "rightPanel.toggleMaximized" => Box::new(crate::ToggleRightPanelMaximized),
        "rightPanel.close" => Box::new(crate::CloseRightPanelSurface),
        "rightPanel.new" => Box::new(crate::NewRightPanelSurface),
        "threadPanel.toggle" => Box::new(crate::ToggleThreadDetails),
        "diff.toggle" => Box::new(crate::ToggleDiff),
        "commandPalette.toggle" => Box::new(TogglePalette),
        "filePicker.toggle" => Box::new(crate::ToggleFilePicker),
        "projectSearch.toggle" => Box::new(crate::ToggleProjectSearch),
        "chat.new" => Box::new(crate::NewThread),
        "chat.newLocal" => Box::new(NewLocalThread),
        "chat.find" => Box::new(crate::FindInThread),
        "chat.citeSelection" => Box::new(crate::CiteSelection),
        "chat.newWithoutProject" => Box::new(NewScratchThread),
        "appearance.cycle" => Box::new(CycleAppearance),
        "usage.open" => Box::new(crate::OpenUsage),
        _ if is_usage(command) => Box::new(crate::usage::Show(command.to_owned())),
        _ if is_composer(command) => Box::new(crate::composer::keys::Run(command.to_owned())),
        _ if GOES.contains(&command) => Box::new(Go(command.to_owned())),
        "thread.settle" => Box::new(SettleThread),
        "thread.pin" => Box::new(PinThread),
        "thread.copyReference" => Box::new(crate::CopyReference),
        "thread.undo" => Box::new(UndoThreadAction),
        "editor.openFavorite" => Box::new(crate::OpenFavoriteEditor),
        "composer.dictation" => Box::new(crate::voice::Dictate),
        "terminal.toggle" => Box::new(ToggleTerminal),
        "terminal.split" => Box::new(SplitTerminal),
        "terminal.splitVertical" => Box::new(SplitTerminalVertical),
        "terminal.new" => Box::new(NewTerminal),
        "terminal.close" => Box::new(CloseTerminal),
        "terminal.previous" => Box::new(PreviousTerminal),
        "terminal.next" => Box::new(NextTerminal),
        _ => Box::new(crate::RunScript(script_id(command)?.to_owned())),
    })
}

/// `action` on `keys` in `context`; `None` for keystrokes or a context GPUI can't parse.
fn load(
    keys: &str,
    action: Box<dyn Action>,
    context: Option<&str>,
    cx: &App,
) -> Option<KeyBinding> {
    let predicate = match context {
        Some(context) => Some(KeyBindingContextPredicate::parse(context).ok()?.into()),
        None => None,
    };
    KeyBinding::load(keys, action, predicate, false, None, cx).ok()
}

/// The binding of `command` to `keys` in `context`, if this client has the command.
pub fn binding(keys: &str, command: &str, context: Option<&str>, cx: &App) -> Option<KeyBinding> {
    load(keys, action(command)?, context, cx)
}

fn unbind(keys: &str, command: &str, context: Option<&str>, cx: &App) -> Option<KeyBinding> {
    load(
        keys,
        Box::new(Unbind(action_name(command)?.into())),
        context,
        cx,
    )
}

/// What Shift makes of a digit or symbol: on Linux and Windows GPUI reports Ctrl+Shift+1 as
/// `ctrl-!`. The browser names the unshifted key, whose layout is taken to be the US one.
fn shifted(key: &str) -> Option<&'static str> {
    const PAIRS: &str = "1!2@3#4$5%6^7&8*9(0)-_=+[{]}\\|;:'\",<.>/?`~";
    if key.len() != 1 {
        return None;
    }
    let at = PAIRS.find(key).filter(|at| at % 2 == 0)?;
    PAIRS.get(at + 1..at + 2)
}

/// Keys written the GPUI way, in this platform's modifiers already.
fn parsed(keys: &str) -> Option<Keystroke> {
    let system = if cfg!(target_os = "macos") {
        gpui_kit::OperatingSystem::Mac
    } else {
        gpui_kit::OperatingSystem::Linux
    };
    Keystroke::parse_with_os(keys, system).ok()
}

/// A compiled shortcut (`{key, metaKey, ctrlKey, shiftKey, altKey, modKey}`) as GPUI keystrokes
/// and as the web's label spec.
fn keystroke(shortcut: &Value) -> Option<(String, String)> {
    let key = shortcut["key"].as_str()?.to_lowercase();
    let flag = |name: &str| shortcut[name].as_bool() == Some(true);
    let mac = cfg!(target_os = "macos");
    let gpui_key = match key.as_str() {
        "arrowup" => "up",
        "arrowdown" => "down",
        "arrowleft" => "left",
        "arrowright" => "right",
        "esc" => "escape",
        " " => "space",
        other => other,
    };
    let mut gpui = Vec::new();
    let mut spec = Vec::new();
    if flag("modKey") {
        gpui.push(if mac { "cmd" } else { "ctrl" });
        spec.push("mod");
    }
    if flag("ctrlKey") && (mac || !flag("modKey")) {
        gpui.push("ctrl");
        spec.push("ctrl");
    }
    if flag("metaKey") && !(mac && flag("modKey")) {
        gpui.push(if mac { "cmd" } else { "super" });
        spec.push("meta");
    }
    if flag("altKey") {
        gpui.push("alt");
        spec.push("alt");
    }
    let shifted = (!mac && flag("shiftKey"))
        .then(|| shifted(gpui_key))
        .flatten();
    if flag("shiftKey") {
        if shifted.is_none() {
            gpui.push("shift");
        }
        spec.push("shift");
    }
    gpui.push(shifted.unwrap_or(gpui_key));
    spec.push(&key);
    Some((gpui.join("-"), spec.join("+")))
}

/// A `whenAst` reduced against what this client knows.
#[derive(Debug, PartialEq)]
enum When {
    Always,
    Never,
    /// A GPUI key-context predicate.
    Context(String),
}

fn when(node: &Value) -> Result<When, ()> {
    if node.is_null() {
        return Ok(When::Always);
    }
    Ok(match node["type"].as_str() {
        Some("identifier") => match node["name"].as_str() {
            Some("terminalFocus") => When::Context("Terminal".to_owned()),
            // Text fields (gpui-kit's inputs and the composer) carry the `Input` context.
            Some("editableFocus") => When::Context("Input".to_owned()),
            Some("modelPickerOpen") => {
                When::Context(crate::composer::model_picker::CONTEXT.to_owned())
            }
            Some("isDesktop") => When::Always,
            Some("usagePageOpen") => When::Context(crate::usage::CONTEXT.to_owned()),
            // There is no browser panel to focus here.
            Some("previewFocus") => When::Never,
            Some("isMac") if cfg!(target_os = "macos") => When::Always,
            Some("isMac") => When::Never,
            _ => return Err(()),
        },
        Some("not") => match when(&node["node"])? {
            When::Always => When::Never,
            When::Never => When::Always,
            When::Context(inner) => When::Context(format!("!{inner}")),
        },
        Some(op @ ("and" | "or")) => {
            let (left, right) = (when(&node["left"])?, when(&node["right"])?);
            let and = op == "and";
            match (left, right) {
                (When::Never, other) | (other, When::Never) if !and => other,
                (When::Always, other) | (other, When::Always) if and => other,
                (When::Never, _) | (_, When::Never) => When::Never,
                (When::Always, _) | (_, When::Always) => When::Always,
                (When::Context(left), When::Context(right)) => When::Context(format!(
                    "({left} {} {right})",
                    if and { "&&" } else { "||" }
                )),
            }
        }
        _ => return Err(()),
    })
}

/// A `whenAst` under conditions that are all known.
fn applies(node: &Value, holds: &impl Fn(&str) -> bool) -> bool {
    match node["type"].as_str() {
        Some("identifier") => node["name"].as_str().is_some_and(holds),
        Some("not") => !applies(&node["node"], holds),
        Some("and") => applies(&node["left"], holds) && applies(&node["right"], holds),
        Some("or") => applies(&node["left"], holds) || applies(&node["right"], holds),
        _ => true,
    }
}

/// What a key pressed in the composer runs (`composerSubmissionIntentForKey`): the last rule
/// that applies. `holds` says which of the web's conditions are met.
pub fn composer_command(
    pressed: &Keystroke,
    holds: impl Fn(&str) -> bool,
    cx: &App,
) -> Option<String> {
    let shifts = |command: &str, keys: &Keystroke| {
        let own = [
            "composer.sendAlternate",
            "composer.sendBackground",
            "composer.sendAndNextThread",
        ];
        let modifiers = keys.modifiers;
        holds("composerRequiresModifier")
            && own.contains(&command)
            && keys.key == "enter"
            && modifiers.number_of_modifiers() == 1
            && modifiers.secondary(cx)
    };
    let matches = |keys: &Keystroke, command: &str| {
        let mut wanted = keys.modifiers;
        // Enter alone may only start a line, so what Ctrl+Enter did moves up by Shift.
        wanted.shift |= shifts(command, keys);
        pressed.key == keys.key && pressed.modifiers == wanted
    };
    let state = cx.try_global::<ServerBindings>();
    if let Some(rules) = state.map(|state| &state.rules).filter(|r| !r.is_empty()) {
        let mut rules = rules.iter().rev();
        let found =
            rules.find(|(keys, command, when)| matches(keys, command) && applies(when, &holds))?;
        return Some(found.1.clone());
    }
    let modifier = if cfg!(target_os = "macos") {
        "cmd"
    } else {
        "ctrl"
    };
    let draft = holds("draftThreadRoute");
    let running = holds("turnRunning");
    let defaults = [
        (
            "ctrl-enter",
            "thread.steerQueuedMessage",
            holds("isMac") || holds("composerEmpty"),
        ),
        (
            "mod-enter",
            "composer.sendAndNextThread",
            !draft && !running,
        ),
        ("mod-alt-enter", "composer.sendAndNewThread", !draft),
        ("mod-alt-enter", "composer.sendBackground", draft),
        ("mod-enter", "composer.sendBackground", draft),
        ("mod-enter", "composer.sendAlternate", running),
        ("alt-up", "thread.editQueuedMessage", true),
        ("mod-shift-enter", "thread.steerQueuedMessage", true),
    ];
    let mut defaults = defaults.into_iter().filter(|(_, _, met)| *met);
    let found = defaults.find(|(keys, command, _)| {
        let keys = parsed(&keys.replace("mod", modifier));
        keys.is_some_and(|keys| matches(&keys, command))
    })?;
    Some(found.1.to_owned())
}

/// Replaces this client's bindings with the server's resolved rules for its commands.
pub fn apply(resolved: &[Value], cx: &mut App) {
    cx.default_global::<ServerBindings>().listed = resolved
        .iter()
        .filter_map(|rule| {
            let (_, spec) = keystroke(&rule["shortcut"])?;
            Some((rule["command"].as_str()?.to_owned(), spec))
        })
        .collect();
    cx.default_global::<ServerBindings>().rules = resolved
        .iter()
        .filter_map(|rule| {
            let (keys, _) = keystroke(&rule["shortcut"])?;
            let keys = parsed(&keys)?;
            let command = rule["command"].as_str()?.to_owned();
            Some((keys, command, rule["whenAst"].clone()))
        })
        .collect();
    cx.default_global::<ServerBindings>().labels = resolved
        .iter()
        .filter_map(|rule| {
            let command = rule["command"].as_str()?;
            when(&rule["whenAst"])
                .ok()
                .filter(|when| *when != When::Never)?;
            let (_, spec) = keystroke(&rule["shortcut"])?;
            Some((command.to_owned(), spec))
        })
        .collect();
    let bound: Vec<Bound> = resolved
        .iter()
        .filter_map(|rule| {
            let command = rule["command"].as_str()?;
            action_name(command)?;
            let (keys, spec) = keystroke(&rule["shortcut"])?;
            let context = match when(&rule["whenAst"]).ok()? {
                When::Never => return None,
                When::Always => None,
                When::Context(context) => Some(context),
            };
            Some(Bound {
                keys,
                context,
                command: command.to_owned(),
                spec,
            })
        })
        .collect();
    let previous = &mut cx.default_global::<ServerBindings>().bound;
    if *previous == bound {
        return;
    }
    let stale = std::mem::take(previous);
    let mut bindings: Vec<KeyBinding> = if stale.is_empty() {
        crate::default_bindings()
            .into_iter()
            .filter_map(|(keys, command, context)| unbind(keys, command, context, cx))
            .collect()
    } else {
        stale
            .iter()
            .filter_map(|old| unbind(&old.keys, &old.command, old.context.as_deref(), cx))
            .collect()
    };
    if bound.is_empty() {
        // Back to the compiled defaults.
        bindings.extend(
            crate::default_bindings()
                .into_iter()
                .filter_map(|(keys, command, context)| binding(keys, command, context, cx)),
        );
    }
    bindings.extend(
        bound
            .iter()
            .filter_map(|rule| binding(&rule.keys, &rule.command, rule.context.as_deref(), cx)),
    );
    cx.bind_keys(bindings);
    cx.global_mut::<ServerBindings>().bound = bound;
}

/// A spec as one label (`shortcutLabelForCommand`): "Ctrl+Shift+S", or "⌘⇧S" on macOS.
pub fn label(spec: &str) -> String {
    key_parts(spec).join(if cfg!(target_os = "macos") { "" } else { "+" })
}

/// The key caps of a spec (`formatShortcutKeyParts`, `formatShortcutKeyLabel`).
pub fn key_parts(spec: &str) -> Vec<String> {
    let mac = cfg!(target_os = "macos");
    spec.split('+')
        .map(|part| {
            match (part, mac) {
                ("mod" | "meta", true) => "⌘",
                ("mod" | "ctrl", false) => "Ctrl",
                ("ctrl", true) => "⌃",
                ("shift", true) => "⇧",
                ("shift", false) => "Shift",
                ("alt", true) => "⌥",
                ("alt", false) => "Alt",
                ("escape", _) => "Esc",
                ("pageup", _) => "PageUp",
                ("pagedown", _) => "PageDown",
                _ => {
                    let name = part.strip_prefix("arrow").unwrap_or(part);
                    let mut letters = name.chars();
                    let first = letters.next().map(|first| first.to_uppercase().to_string());
                    return first.unwrap_or_default() + letters.as_str();
                }
            }
            .to_owned()
        })
        .collect()
}

/// The shortcut shown on the first queued message: plain Ctrl+Enter, which only an empty
/// composer takes, goes before its longer default.
pub fn steer_queued_shortcut(cx: &App) -> Option<String> {
    let listed = cx.try_global::<ServerBindings>().map(|state| &state.listed);
    let Some(listed) = listed.filter(|listed| !listed.is_empty()) else {
        return Some("ctrl+enter".to_owned());
    };
    let specs = listed.iter().rev();
    let mut specs = specs.filter(|(name, _)| name == "thread.steerQueuedMessage");
    let (_, first) = specs.next()?;
    let plain = (first == "mod+shift+enter")
        .then(|| specs.find(|(_, spec)| spec == "ctrl+enter"))
        .flatten();
    Some(plain.map_or(first, |(_, spec)| spec).clone())
}

/// The shortcut spec the palette labels a command with; the last rule wins, as in the web's
/// `shortcutLabelForCommand`. `default` stands until the server's list arrives.
pub fn shortcut(command: &str, default: &'static str, cx: &App) -> Option<String> {
    match cx.try_global::<ServerBindings>() {
        Some(state) if !state.labels.is_empty() => shortcut_of(command, cx),
        _ => Some(default.to_owned()),
    }
}

/// Whether exactly the modifiers of `spec` are held.
pub fn holds_modifiers(spec: &str, held: gpui_kit::Modifiers) -> bool {
    let wanted = modifiers_of(spec);
    wanted.modified() && wanted == held
}

/// Whether `event` lets go of a key of `spec` that is down.
pub fn lets_go(spec: &str, key: Option<&str>, held: gpui_kit::Modifiers) -> bool {
    let wanted = modifiers_of(spec);
    let last = spec.rsplit('+').next();
    key.is_some_and(|key| last == Some(key)) || !wanted.is_subset_of(&held)
}

fn modifiers_of(spec: &str) -> gpui_kit::Modifiers {
    let mac = cfg!(target_os = "macos");
    let mut wanted = gpui_kit::Modifiers::default();
    let mut parts: Vec<&str> = spec.split('+').collect();
    parts.pop();
    for part in &parts {
        match *part {
            "mod" if mac => wanted.platform = true,
            "mod" | "ctrl" => wanted.control = true,
            "meta" => wanted.platform = true,
            "alt" => wanted.alt = true,
            "shift" => wanted.shift = true,
            _ => {}
        }
    }
    wanted
}

/// Whether `spec` runs `command`, as it does until the server's list says otherwise.
pub fn is_bound(command: &str, spec: &str, cx: &App) -> bool {
    match cx.try_global::<ServerBindings>() {
        Some(state) if !state.listed.is_empty() => {
            let mut listed = state.listed.iter();
            listed.any(|(name, keys)| name == command && keys == spec)
        }
        _ => true,
    }
}

/// The shortcut the server binds a command without a default to, such as a script's.
pub fn shortcut_of(command: &str, cx: &App) -> Option<String> {
    let labels = &cx.try_global::<ServerBindings>()?.labels;
    let (_, spec) = labels.iter().rev().find(|(name, _)| name == command)?;
    Some(spec.clone())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{When, key_parts, keystroke, when};

    #[test]
    fn labels_shortcuts_per_key() {
        if !cfg!(target_os = "macos") {
            assert_eq!(key_parts("mod+shift+n"), ["Ctrl", "Shift", "N"]);
            assert_eq!(key_parts("alt+arrowup"), ["Alt", "Up"]);
            assert_eq!(key_parts("ctrl+enter"), ["Ctrl", "Enter"]);
        }
    }

    #[test]
    fn maps_compiled_shortcuts_and_when() {
        let shortcut = json!({"key": "n", "metaKey": false, "ctrlKey": false, "shiftKey": true,
            "altKey": false, "modKey": true});
        let (keys, spec) = keystroke(&shortcut).unwrap();
        assert_eq!(spec, "mod+shift+n");
        if !cfg!(target_os = "macos") {
            assert_eq!(keys, "ctrl-shift-n");
        }
        let not_terminal =
            json!({"type": "not", "node": {"type": "identifier", "name": "terminalFocus"}});
        assert_eq!(
            when(&not_terminal),
            Ok(When::Context("!Terminal".to_owned()))
        );
        let mac_only = json!({"type": "and",
            "left": {"type": "identifier", "name": "terminalFocus"},
            "right": {"type": "identifier", "name": "isMac"}});
        let expected = if cfg!(target_os = "macos") {
            When::Context("Terminal".to_owned())
        } else {
            When::Never
        };
        assert_eq!(when(&mac_only), Ok(expected));
        assert_eq!(
            when(&json!({"type": "identifier", "name": "rightPanelOpen"})),
            Err(())
        );
    }
}
