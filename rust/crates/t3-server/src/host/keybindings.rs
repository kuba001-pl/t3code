//! Keybindings config, ported from T3's `apps/server/src/keybindings.ts` and
//! `packages/shared/src/keybindings.ts`: lenient `keybindings.json` loading, default merge and
//! startup sync, upsert/remove, and the overrides-only wire form.
//!
//! The default rules, their compiled form and the defaults digest are generated from the TS
//! source into `keybindings_defaults.json` (the tests re-derive the compiled form from the rules).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde_json::{Map, Value, json};

const MAX_KEYBINDINGS_COUNT: usize = 256;
const MAX_KEYBINDING_VALUE_LENGTH: usize = 64;
const MAX_KEYBINDING_WHEN_LENGTH: usize = 256;
const MAX_WHEN_EXPRESSION_DEPTH: usize = 64;
const MAX_SCRIPT_ID_LENGTH: usize = 24;

const CONFIG_ERROR_TAG: &str = "KeybindingsConfigParseError";

/// Serializes every config write (T3's `upsertSemaphore`).
static WRITE_LOCK: Mutex<()> = Mutex::new(());

pub struct KeybindingsState {
    /// `ResolvedKeybindingsConfig` array.
    pub keybindings: Value,
    /// `ServerConfigIssue` array.
    pub issues: Value,
}

#[derive(Clone, Debug, PartialEq)]
struct Shortcut {
    key: String,
    meta: bool,
    ctrl: bool,
    shift: bool,
    alt: bool,
    mod_key: bool,
}

#[derive(Clone, Debug, PartialEq)]
enum When {
    Ident(String),
    Not(Box<When>),
    And(Box<When>, Box<When>),
    Or(Box<When>, Box<When>),
}

#[derive(Clone, Debug, PartialEq)]
struct Resolved {
    command: String,
    shortcut: Shortcut,
    when_ast: Option<When>,
}

#[derive(Clone, Debug, PartialEq)]
struct Rule {
    key: String,
    command: String,
    when: Option<String>,
}

/// One raw `keybindings.json` entry; `rule` is set when this build can decode and compile it.
struct Entry {
    value: Value,
    rule: Option<Rule>,
}

// ---------------------------------------------------------------------------------------------
// Defaults

struct Defaults {
    digest: String,
    rules: Vec<Rule>,
    resolved: Vec<Resolved>,
}

fn defaults() -> &'static Defaults {
    static DEFAULTS: OnceLock<Defaults> = OnceLock::new();
    DEFAULTS.get_or_init(|| {
        let raw: Value = serde_json::from_str(include_str!("keybindings_defaults.json"))
            .expect("keybindings_defaults.json is valid JSON");
        let digest = raw["digest"].as_str().unwrap_or_default().to_string();
        let rules = raw["rules"]
            .as_array()
            .map(|rules| rules.iter().filter_map(rule_from_value_lenient).collect())
            .unwrap_or_default();
        let resolved = resolved_from_value(&raw["resolved"]).unwrap_or_default();
        Defaults {
            digest,
            rules,
            resolved,
        }
    })
}

pub fn defaults_digest() -> &'static str {
    &defaults().digest
}

fn rule_from_value_lenient(value: &Value) -> Option<Rule> {
    Some(Rule {
        key: value.get("key")?.as_str()?.to_string(),
        command: value.get("command")?.as_str()?.to_string(),
        when: value
            .get("when")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

fn default_rule(command: &str, key: &str) -> Rule {
    defaults()
        .rules
        .iter()
        .find(|rule| rule.command == command && rule.key == key)
        .cloned()
        .unwrap_or_else(|| panic!("Missing default keybinding {command} ({key})"))
}

struct LateDefault {
    id: &'static str,
    alongside: Rule,
    rule: Rule,
}

fn late_defaults() -> Vec<LateDefault> {
    vec![
        LateDefault {
            id: "composer.sendBackground:mod+enter",
            alongside: default_rule("composer.sendBackground", "mod+alt+enter"),
            rule: default_rule("composer.sendBackground", "mod+enter"),
        },
        LateDefault {
            id: "thread.steerQueuedMessage:ctrl+enter",
            alongside: default_rule("thread.steerQueuedMessage", "mod+shift+enter"),
            rule: default_rule("thread.steerQueuedMessage", "ctrl+enter"),
        },
    ]
}

// ---------------------------------------------------------------------------------------------
// Shortcut and `when` parsing (packages/shared/src/keybindings.ts)

/// JS `\s` / `String.prototype.trim` whitespace: Rust's set minus NEL, plus the BOM.
fn is_js_ws(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{FEFF}'
}

fn js_trim(value: &str) -> &str {
    value.trim_matches(is_js_ws)
}

fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

fn normalize_key_token(token: &str) -> String {
    match token {
        "space" => " ".into(),
        "esc" => "escape".into(),
        other => other.into(),
    }
}

fn parse_shortcut(value: &str) -> Option<Shortcut> {
    let lowered = value.to_lowercase();
    let mut tokens: Vec<String> = lowered
        .split('+')
        .map(|token| js_trim(token).to_string())
        .collect();
    let mut trailing_empty = 0;
    while tokens.last().is_some_and(String::is_empty) {
        trailing_empty += 1;
        tokens.pop();
    }
    if trailing_empty == 2 {
        tokens.push("+".into());
    } else if trailing_empty != 0 {
        return None;
    }
    if tokens.iter().any(String::is_empty) || tokens.is_empty() {
        return None;
    }

    let mut key: Option<String> = None;
    let mut shortcut = Shortcut {
        key: String::new(),
        meta: false,
        ctrl: false,
        shift: false,
        alt: false,
        mod_key: false,
    };
    for token in &tokens {
        match token.as_str() {
            "cmd" | "meta" => shortcut.meta = true,
            "ctrl" | "control" => shortcut.ctrl = true,
            "shift" => shortcut.shift = true,
            "alt" | "option" => shortcut.alt = true,
            "mod" => shortcut.mod_key = true,
            other => {
                if key.is_some() || other.chars().any(is_js_ws) {
                    return None;
                }
                key = Some(normalize_key_token(other));
            }
        }
    }
    shortcut.key = key?;
    Some(shortcut)
}

fn encode_shortcut(shortcut: &Shortcut) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    if shortcut.mod_key {
        parts.push("mod");
    }
    if shortcut.meta {
        parts.push("meta");
    }
    if shortcut.ctrl {
        parts.push("ctrl");
    }
    if shortcut.alt {
        parts.push("alt");
    }
    if shortcut.shift {
        parts.push("shift");
    }
    if shortcut.key.is_empty() || (shortcut.key != "+" && shortcut.key.contains('+')) {
        return None;
    }
    parts.push(if shortcut.key == " " {
        "space"
    } else {
        &shortcut.key
    });
    Some(parts.join("+"))
}

#[derive(Clone, Debug, PartialEq)]
enum WhenToken {
    Ident(String),
    Not,
    And,
    Or,
    LParen,
    RParen,
}

fn tokenize_when(expression: &str) -> Option<Vec<WhenToken>> {
    let chars: Vec<char> = expression.chars().collect();
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        let current = chars[index];
        if is_js_ws(current) {
            index += 1;
            continue;
        }
        match (current, chars.get(index + 1)) {
            ('&', Some('&')) => {
                tokens.push(WhenToken::And);
                index += 2;
                continue;
            }
            ('|', Some('|')) => {
                tokens.push(WhenToken::Or);
                index += 2;
                continue;
            }
            _ => {}
        }
        match current {
            '!' => tokens.push(WhenToken::Not),
            '(' => tokens.push(WhenToken::LParen),
            ')' => tokens.push(WhenToken::RParen),
            c if c.is_ascii_alphabetic() || c == '_' => {
                let mut end = index + 1;
                while end < chars.len()
                    && (chars[end].is_ascii_alphanumeric() || matches!(chars[end], '_' | '.' | '-'))
                {
                    end += 1;
                }
                tokens.push(WhenToken::Ident(chars[index..end].iter().collect()));
                index = end;
                continue;
            }
            _ => return None,
        }
        index += 1;
    }
    Some(tokens)
}

struct WhenParser {
    tokens: Vec<WhenToken>,
    index: usize,
}

impl WhenParser {
    fn primary(&mut self, depth: usize) -> Option<When> {
        if depth > MAX_WHEN_EXPRESSION_DEPTH {
            return None;
        }
        match self.tokens.get(self.index)?.clone() {
            WhenToken::Ident(name) => {
                self.index += 1;
                Some(When::Ident(name))
            }
            WhenToken::LParen => {
                self.index += 1;
                let inner = self.or(depth + 1)?;
                if self.tokens.get(self.index) != Some(&WhenToken::RParen) {
                    return None;
                }
                self.index += 1;
                Some(inner)
            }
            _ => None,
        }
    }

    fn unary(&mut self, depth: usize) -> Option<When> {
        let mut not_count = 0;
        while self.tokens.get(self.index) == Some(&WhenToken::Not) {
            self.index += 1;
            not_count += 1;
            if not_count > MAX_WHEN_EXPRESSION_DEPTH {
                return None;
            }
        }
        let mut node = self.primary(depth)?;
        for _ in 0..not_count {
            node = When::Not(Box::new(node));
        }
        Some(node)
    }

    fn and(&mut self, depth: usize) -> Option<When> {
        let mut left = self.unary(depth)?;
        while self.tokens.get(self.index) == Some(&WhenToken::And) {
            self.index += 1;
            let right = self.unary(depth)?;
            left = When::And(Box::new(left), Box::new(right));
        }
        Some(left)
    }

    fn or(&mut self, depth: usize) -> Option<When> {
        let mut left = self.and(depth)?;
        while self.tokens.get(self.index) == Some(&WhenToken::Or) {
            self.index += 1;
            let right = self.and(depth)?;
            left = When::Or(Box::new(left), Box::new(right));
        }
        Some(left)
    }
}

fn parse_when(expression: &str) -> Option<When> {
    let tokens = tokenize_when(expression)?;
    if tokens.is_empty() {
        return None;
    }
    let mut parser = WhenParser { tokens, index: 0 };
    let ast = parser.or(0)?;
    (parser.index == parser.tokens.len()).then_some(ast)
}

fn encode_when(node: &When) -> String {
    match node {
        When::Ident(name) => name.clone(),
        When::Not(inner) => format!("!({})", encode_when(inner)),
        When::And(left, right) => format!("({} && {})", encode_when(left), encode_when(right)),
        When::Or(left, right) => format!("({} || {})", encode_when(left), encode_when(right)),
    }
}

fn compile_rule(rule: &Rule) -> Option<Resolved> {
    let shortcut = parse_shortcut(&rule.key)?;
    let when_ast = match &rule.when {
        Some(when) => Some(parse_when(when)?),
        None => None,
    };
    Some(Resolved {
        command: rule.command.clone(),
        shortcut,
        when_ast,
    })
}

fn compile_config(rules: &[Rule]) -> Vec<Resolved> {
    let compiled: Vec<Resolved> = rules.iter().filter_map(compile_rule).collect();
    tail(compiled, MAX_KEYBINDINGS_COUNT)
}

fn tail<T>(mut items: Vec<T>, count: usize) -> Vec<T> {
    if items.len() > count {
        items.drain(..items.len() - count);
    }
    items
}

fn merge_with_defaults(custom: &[Resolved]) -> Vec<Resolved> {
    let defaults = &defaults().resolved;
    if custom.is_empty() {
        return defaults.clone();
    }
    let overridden: HashSet<&str> = custom.iter().map(|b| b.command.as_str()).collect();
    let mut merged: Vec<Resolved> = defaults
        .iter()
        .filter(|binding| !overridden.contains(binding.command.as_str()))
        .cloned()
        .collect();
    merged.extend(custom.iter().cloned());
    tail(merged, MAX_KEYBINDINGS_COUNT)
}

// ---------------------------------------------------------------------------------------------
// Wire encoding (field order follows the contract schemas)

fn shortcut_to_value(shortcut: &Shortcut) -> Value {
    json!({
        "key": shortcut.key,
        "metaKey": shortcut.meta,
        "ctrlKey": shortcut.ctrl,
        "shiftKey": shortcut.shift,
        "altKey": shortcut.alt,
        "modKey": shortcut.mod_key,
    })
}

fn when_to_value(node: &When) -> Value {
    match node {
        When::Ident(name) => json!({"type": "identifier", "name": name}),
        When::Not(inner) => json!({"type": "not", "node": when_to_value(inner)}),
        When::And(left, right) => {
            json!({"type": "and", "left": when_to_value(left), "right": when_to_value(right)})
        }
        When::Or(left, right) => {
            json!({"type": "or", "left": when_to_value(left), "right": when_to_value(right)})
        }
    }
}

fn resolved_to_value(binding: &Resolved) -> Value {
    let mut object = Map::new();
    object.insert("command".into(), json!(binding.command));
    object.insert("shortcut".into(), shortcut_to_value(&binding.shortcut));
    if let Some(ast) = &binding.when_ast {
        object.insert("whenAst".into(), when_to_value(ast));
    }
    Value::Object(object)
}

fn resolved_list_to_value(bindings: &[Resolved]) -> Value {
    Value::Array(bindings.iter().map(resolved_to_value).collect())
}

fn when_from_value(value: &Value) -> Option<When> {
    let node = || when_from_value(value.get("node")?).map(Box::new);
    let left = || when_from_value(value.get("left")?).map(Box::new);
    let right = || when_from_value(value.get("right")?).map(Box::new);
    match value.get("type")?.as_str()? {
        "identifier" => Some(When::Ident(value.get("name")?.as_str()?.to_string())),
        "not" => Some(When::Not(node()?)),
        "and" => Some(When::And(left()?, right()?)),
        "or" => Some(When::Or(left()?, right()?)),
        _ => None,
    }
}

fn shortcut_from_value(value: &Value) -> Option<Shortcut> {
    let flag = |name: &str| value.get(name)?.as_bool();
    Some(Shortcut {
        key: value.get("key")?.as_str()?.to_string(),
        meta: flag("metaKey")?,
        ctrl: flag("ctrlKey")?,
        shift: flag("shiftKey")?,
        alt: flag("altKey")?,
        mod_key: flag("modKey")?,
    })
}

fn resolved_from_value(value: &Value) -> Option<Vec<Resolved>> {
    value
        .as_array()?
        .iter()
        .map(|entry| {
            Some(Resolved {
                command: entry.get("command")?.as_str()?.to_string(),
                shortcut: shortcut_from_value(entry.get("shortcut")?)?,
                when_ast: match entry.get("whenAst") {
                    Some(ast) => Some(when_from_value(ast)?),
                    None => None,
                },
            })
        })
        .collect()
}

fn rule_to_value(rule: &Rule) -> Value {
    let mut object = Map::new();
    object.insert("key".into(), json!(rule.key));
    object.insert("command".into(), json!(rule.command));
    if let Some(when) = &rule.when {
        object.insert("when".into(), json!(when));
    }
    Value::Object(object)
}

fn config_error(path: &Path, detail: &str, cause: Option<String>) -> Value {
    let mut error = Map::new();
    error.insert("_tag".into(), json!(CONFIG_ERROR_TAG));
    error.insert("configPath".into(), json!(path.to_string_lossy()));
    error.insert("detail".into(), json!(detail));
    if let Some(message) = cause {
        error.insert("cause".into(), json!({"name": "Error", "message": message}));
    }
    Value::Object(error)
}

// ---------------------------------------------------------------------------------------------
// Rule decoding (`KeybindingRule` schema) with T3's error text

fn static_commands() -> &'static [String] {
    static COMMANDS: OnceLock<Vec<String>> = OnceLock::new();
    COMMANDS.get_or_init(|| {
        let plain = [
            "workspace.focusNext",
            "workspace.focusPrevious",
            "sidebar.toggle",
            "navigation.back",
            "navigation.forward",
            "terminal.toggle",
            "terminal.split",
            "terminal.splitVertical",
            "terminal.new",
            "terminal.close",
            "terminal.previous",
            "terminal.next",
            "rightPanel.toggle",
            "rightPanel.new",
            "threadPanel.toggle",
            "rightPanel.toggleMaximized",
            "rightPanel.close",
            "view.reopenClosed",
            "pullRequest.copyNumber",
            "diff.toggle",
            "preview.toggle",
            "preview.refresh",
            "preview.focusUrl",
            "preview.zoomIn",
            "preview.zoomOut",
            "preview.resetZoom",
            "preview.find",
            "commandPalette.toggle",
            "filePicker.toggle",
            "projectSearch.toggle",
            "usage.open",
            "theme.select",
            "appearance.cycle",
            "themeEditor.toggle",
            "composer.stash",
            "composer.sendAlternate",
            "composer.sendBackground",
            "composer.sendAndNewThread",
            "composer.sendAndNextThread",
            "composer.dictation",
            "composer.host",
            "composer.cycleHost",
            "composer.effort",
            "composer.increaseEffort",
            "composer.decreaseEffort",
            "composer.mode",
            "composer.workspace",
            "composer.previousWorktree",
            "composer.branch",
            "chat.new",
            "chat.newLocal",
            "chat.newWithoutProject",
            "chat.find",
            "chat.citeSelection",
            "editor.openFavorite",
            "usage.cost",
            "usage.tokens",
            "usage.limits",
            "usage.period.day",
            "usage.period.week",
            "usage.period.month",
            "usage.period.quarter",
            "modelPicker.toggle",
            "modelPicker.previousProvider",
            "modelPicker.nextProvider",
        ];
        let thread = [
            "thread.stop",
            "thread.steerQueuedMessage",
            "thread.editQueuedMessage",
            "thread.previous",
            "thread.next",
            "thread.copyReference",
            "thread.settle",
            "thread.pin",
            "thread.popout",
            "thread.regenerateTitle",
            "thread.undo",
        ];
        let mut commands: Vec<String> = plain.iter().map(|c| (*c).to_string()).collect();
        commands.extend((1..=9).map(|n| format!("modelPicker.jump.{n}")));
        commands.extend(thread.iter().map(|c| (*c).to_string()));
        commands.extend((1..=9).map(|n| format!("thread.jump.{n}")));
        commands
    })
}

fn is_script_command(command: &str) -> bool {
    let Some(id) = command
        .strip_prefix("script.")
        .and_then(|rest| rest.strip_suffix(".run"))
    else {
        return false;
    };
    let mut chars = id.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    utf16_len(id) <= MAX_SCRIPT_ID_LENGTH
        && (first.is_ascii_lowercase() || first.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn command_union_text() -> String {
    static_commands()
        .iter()
        .map(|command| format!("\"{command}\""))
        .collect::<Vec<_>>()
        .join(" | ")
}

fn trimmed_field(
    object: &Map<String, Value>,
    name: &str,
    max: usize,
) -> Result<Option<String>, String> {
    let Some(value) = object.get(name) else {
        return Ok(None);
    };
    let Some(text) = value.as_str() else {
        let expected = if name == "when" {
            "string | undefined"
        } else {
            "string"
        };
        return Err(format!("Expected {expected}\n  at [\"{name}\"]"));
    };
    let trimmed = js_trim(text);
    let length = utf16_len(trimmed);
    if length < 1 {
        return Err(format!(
            "Expected a value with a length of at least 1\n  at [\"{name}\"]"
        ));
    }
    if length > max {
        return Err(format!(
            "Expected a value with a length of at most {max}\n  at [\"{name}\"]"
        ));
    }
    Ok(Some(trimmed.to_string()))
}

/// Decodes a raw entry like `Schema.decodeUnknownExit(KeybindingRule)`; the error is the schema
/// message T3 puts into an issue (without the `SchemaError: ` prefix).
fn decode_rule(entry: &Value) -> Result<Rule, String> {
    let Some(object) = entry.as_object() else {
        return Err("Expected object".into());
    };
    let key = trimmed_field(object, "key", MAX_KEYBINDING_VALUE_LENGTH)?
        .ok_or_else(|| "Missing key\n  at [\"key\"]".to_string())?;
    let command = match object.get("command") {
        None => return Err("Missing key\n  at [\"command\"]".into()),
        Some(Value::String(command))
            if static_commands().contains(command) || is_script_command(command) =>
        {
            command.clone()
        }
        Some(Value::String(_)) => {
            return Err(format!(
                "Expected {}\n  at [\"command\"]\nExpected a string matching template literal parts\n  at [\"command\"]",
                command_union_text()
            ));
        }
        Some(_) => {
            return Err(format!(
                "Expected {} | string\n  at [\"command\"]",
                command_union_text()
            ));
        }
    };
    let when = trimmed_field(object, "when", MAX_KEYBINDING_WHEN_LENGTH)?;
    Ok(Rule { key, command, when })
}

// ---------------------------------------------------------------------------------------------
// Identity helpers

fn rule_identity(rule: &Rule) -> (String, String, Option<String>) {
    let key = parse_shortcut(&rule.key)
        .and_then(|shortcut| encode_shortcut(&shortcut))
        .unwrap_or_else(|| rule.key.clone());
    let when = rule.when.as_ref().map(|when| {
        parse_when(when)
            .map(|ast| encode_when(&ast))
            .unwrap_or_else(|| when.clone())
    });
    (rule.command.clone(), key, when)
}

fn is_same_rule(left: &Rule, right: &Rule) -> bool {
    rule_identity(left) == rule_identity(right)
}

fn shortcut_context(rule: &Rule) -> Option<(String, Option<String>)> {
    let encoded = encode_shortcut(&parse_shortcut(&rule.key)?)?;
    let when = rule.when.as_ref().map(|when| {
        parse_when(when)
            .map(|ast| encode_when(&ast))
            .unwrap_or_else(|| when.clone())
    });
    Some((encoded, when))
}

fn has_same_shortcut_context(left: &Rule, right: &Rule) -> bool {
    match (shortcut_context(left), shortcut_context(right)) {
        (Some(left), Some(right)) => left == right,
        _ => false,
    }
}

// ---------------------------------------------------------------------------------------------
// Lenient JSON (`fromLenientJson`)

fn is_line_terminator(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

/// End (exclusive) of the JSON string literal starting at `start`, as the regex
/// `"(?:[^"\\]|\\.)*"` would match it.
fn string_literal_end(chars: &[char], start: usize) -> Option<usize> {
    let mut index = start + 1;
    while index < chars.len() {
        match chars[index] {
            '"' => return Some(index + 1),
            '\\' => match chars.get(index + 1) {
                Some(next) if !is_line_terminator(*next) => index += 2,
                _ => return None,
            },
            _ => index += 1,
        }
    }
    None
}

fn strip_comments(chars: &[char]) -> Vec<char> {
    let mut out = Vec::with_capacity(chars.len());
    let mut index = 0;
    while index < chars.len() {
        let current = chars[index];
        if current == '"' {
            if let Some(end) = string_literal_end(chars, index) {
                out.extend_from_slice(&chars[index..end]);
                index = end;
                continue;
            }
        } else if current == '/' && chars.get(index + 1) == Some(&'/') {
            let mut end = index + 2;
            while end < chars.len() && !matches!(chars[end], '\r' | '\n') {
                end += 1;
            }
            out.push(' ');
            index = end;
            continue;
        } else if current == '/' && chars.get(index + 1) == Some(&'*') {
            let close = (index + 2..chars.len().saturating_sub(1))
                .find(|&at| chars[at] == '*' && chars[at + 1] == '/');
            if let Some(close) = close {
                out.push(' ');
                index = close + 2;
                continue;
            }
        }
        out.push(current);
        index += 1;
    }
    out
}

fn strip_trailing_commas(chars: &[char]) -> String {
    let mut out = String::with_capacity(chars.len());
    let skip_ws = |from: usize| {
        let mut at = from;
        while at < chars.len() && is_js_ws(chars[at]) {
            at += 1;
        }
        at
    };
    let mut index = 0;
    while index < chars.len() {
        let current = chars[index];
        match current {
            '"' => {
                if let Some(end) = string_literal_end(chars, index) {
                    out.extend(&chars[index..end]);
                    index = end;
                    continue;
                }
            }
            '[' | '{' => {
                let at = skip_ws(index + 1);
                if chars.get(at) == Some(&',') {
                    out.extend(&chars[index..=at]);
                    index = at + 1;
                    continue;
                }
            }
            ',' => {
                let at = skip_ws(index + 1);
                if matches!(chars.get(at), Some('}' | ']')) {
                    out.extend(&chars[index + 1..=at]);
                    index = at + 1;
                    continue;
                }
            }
            _ => {}
        }
        out.push(current);
        index += 1;
    }
    out
}

pub(crate) fn parse_lenient_json(text: &str) -> Option<Value> {
    let without_bom = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let chars: Vec<char> = without_bom.chars().collect();
    let stripped = strip_trailing_commas(&strip_comments(&chars));
    serde_json::from_str(&stripped).ok()
}

// ---------------------------------------------------------------------------------------------
// Disk access

fn invalid_entry_issue(index: usize, detail: &str) -> Value {
    json!({"kind": "keybindings.invalid-entry", "message": issue_message(detail), "index": index})
}

fn malformed_issue(detail: &str) -> Value {
    json!({"kind": "keybindings.malformed-config", "message": issue_message(detail)})
}

fn issue_message(detail: &str) -> String {
    let trimmed = js_trim(detail);
    if trimmed.is_empty() {
        "Invalid keybindings configuration.".into()
    } else {
        trimmed.to_string()
    }
}

/// `None` when the file does not exist.
fn read_raw(path: &Path) -> Result<Option<String>, Value> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(config_error(
            path,
            "failed to read keybindings config",
            Some(error.to_string()),
        )),
    }
}

fn parse_raw_entries(text: &str) -> Result<Vec<Value>, &'static str> {
    match parse_lenient_json(text) {
        Some(Value::Array(entries)) => Ok(entries),
        Some(_) => Err("Expected array"),
        None => Err("Expected a valid JSON string"),
    }
}

struct RuntimeConfig {
    rules: Vec<Rule>,
    issues: Vec<Value>,
}

fn load_runtime(path: &Path) -> Result<RuntimeConfig, Value> {
    let Some(text) = read_raw(path)? else {
        return Ok(RuntimeConfig {
            rules: Vec::new(),
            issues: Vec::new(),
        });
    };
    let entries = match parse_raw_entries(&text) {
        Ok(entries) => entries,
        Err(reason) => {
            return Ok(RuntimeConfig {
                rules: Vec::new(),
                issues: vec![malformed_issue(&format!(
                    "expected JSON array (SchemaError: {reason})"
                ))],
            });
        }
    };
    let mut rules = Vec::new();
    let mut issues = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        match decode_rule(entry) {
            Err(detail) => issues.push(invalid_entry_issue(
                index,
                &format!("SchemaError: {detail}"),
            )),
            Ok(rule) => {
                if compile_rule(&rule).is_some() {
                    rules.push(rule);
                } else {
                    issues.push(invalid_entry_issue(
                        index,
                        "SchemaError: Invalid keybinding rule",
                    ));
                }
            }
        }
    }
    Ok(RuntimeConfig { rules, issues })
}

/// Entries this build cannot decode are kept verbatim so editing one shortcut preserves them.
fn load_writable(path: &Path) -> Result<Vec<Entry>, Value> {
    let Some(text) = read_raw(path)? else {
        return Ok(Vec::new());
    };
    let entries = parse_raw_entries(&text).map_err(|reason| {
        config_error(
            path,
            "expected JSON array",
            Some(format!("SchemaError: {reason}")),
        )
    })?;
    Ok(entries
        .into_iter()
        .map(|entry| match decode_rule(&entry) {
            Ok(rule) if compile_rule(&rule).is_some() => Entry {
                value: rule_to_value(&rule),
                rule: Some(rule),
            },
            _ => Entry {
                value: entry,
                rule: None,
            },
        })
        .collect())
}

fn state_from_disk(path: &Path) -> Result<(Vec<Resolved>, Vec<Value>), Value> {
    let runtime = load_runtime(path)?;
    Ok((
        merge_with_defaults(&compile_config(&runtime.rules)),
        runtime.issues,
    ))
}

fn state_value(path: &Path) -> Result<Value, Value> {
    let (keybindings, issues) = state_from_disk(path)?;
    Ok(json!({"keybindings": resolved_list_to_value(&keybindings), "issues": issues}))
}

fn resolve_symlink_target(path: &Path) -> PathBuf {
    let mut current = path.to_path_buf();
    for _ in 0..40 {
        match std::fs::read_link(&current) {
            Ok(target) => {
                current = match current.parent() {
                    Some(parent) => parent.join(target),
                    None => target,
                };
            }
            Err(_) => break,
        }
    }
    current
}

/// Temp file in the target directory, fsync, then rename; keeps the replaced file's mode
/// (new files are owner-only) and writes through symlinks.
pub(crate) fn write_atomically(path: &Path, contents: &str) -> std::io::Result<()> {
    use std::io::Write;
    let target = resolve_symlink_target(path);
    let directory = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(directory)?;
    let mut temp = tempfile::Builder::new()
        .prefix("t3-write-")
        .tempfile_in(directory)?;
    temp.write_all(contents.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&target)
            .map(|meta| meta.permissions().mode() & 0o777)
            .unwrap_or(0o600);
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(mode))?;
    }
    temp.as_file().sync_all()?;
    temp.persist(&target).map_err(|error| error.error)?;
    // Persists the rename; the file is already replaced, so a failure here is not a failed write.
    if let Ok(dir) = std::fs::File::open(directory) {
        let _ = dir.sync_all();
    }
    Ok(())
}

fn write_config(path: &Path, entries: &[Value]) -> Result<(), Value> {
    let mut encoded = serde_json::to_string_pretty(&Value::Array(entries.to_vec()))
        .unwrap_or_else(|_| "[]".into());
    encoded.push('\n');
    write_atomically(path, &encoded).map_err(|error| {
        config_error(
            path,
            "failed to write keybindings config",
            Some(error.to_string()),
        )
    })
}

fn migrations_path(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("keybindings-migrations")
}

fn read_applied_migrations(config_path: &Path) -> Vec<String> {
    std::fs::read_to_string(migrations_path(config_path))
        .map(|text| {
            text.split('\n')
                .filter(|line| !line.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn record_applied_migrations(config_path: &Path, ids: Vec<String>) -> Result<(), Value> {
    let mut seen = HashSet::new();
    let unique: Vec<String> = ids
        .into_iter()
        .filter(|id| seen.insert(id.clone()))
        .collect();
    let contents = format!("{}\n", unique.join("\n"));
    write_atomically(&migrations_path(config_path), &contents).map_err(|error| {
        config_error(
            config_path,
            "failed to record keybinding migrations",
            Some(error.to_string()),
        )
    })
}

fn lock() -> std::sync::MutexGuard<'static, ()> {
    WRITE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

// ---------------------------------------------------------------------------------------------
// Public API

/// The resolved keybindings and issues a config snapshot carries. Never fails: an unreadable
/// file yields the defaults plus a malformed-config issue.
pub fn load(path: &Path) -> KeybindingsState {
    let (keybindings, issues) = state_from_disk(path).unwrap_or_else(|error| {
        let detail = error["detail"]
            .as_str()
            .unwrap_or("failed to read keybindings config");
        (merge_with_defaults(&[]), vec![malformed_issue(detail)])
    });
    KeybindingsState {
        keybindings: resolved_list_to_value(&keybindings),
        issues: Value::Array(issues),
    }
}

/// `syncDefaultKeybindingsOnStartup`: seeds a missing file with the defaults and backfills
/// defaults that newer builds added. Failures are swallowed, like T3's startup tolerates them.
pub fn sync_defaults_on_startup(path: &Path) {
    let _guard = lock();
    let _ = sync_defaults(path);
}

fn sync_defaults(path: &Path) -> Result<(), Value> {
    let applied = read_applied_migrations(path);
    let late = late_defaults();
    let pending: Vec<&LateDefault> = late
        .iter()
        .filter(|late| !applied.iter().any(|id| id == late.id))
        .collect();
    let defaults = defaults();

    if read_raw(path)?.is_none() {
        let entries: Vec<Value> = defaults.rules.iter().map(rule_to_value).collect();
        write_config(path, &entries)?;
        if !pending.is_empty() {
            let mut ids = applied;
            ids.extend(late.iter().map(|late| late.id.to_string()));
            record_applied_migrations(path, ids)?;
        }
        return Ok(());
    }

    let runtime = load_runtime(path)?;
    if !runtime.issues.is_empty() {
        return Ok(());
    }
    let custom = runtime.rules;
    let existing_commands: HashSet<&str> =
        custom.iter().map(|rule| rule.command.as_str()).collect();
    let mut missing: Vec<Rule> = Vec::new();
    for default_rule in &defaults.rules {
        if existing_commands.contains(default_rule.command.as_str()) {
            continue;
        }
        if custom
            .iter()
            .any(|entry| has_same_shortcut_context(entry, default_rule))
        {
            continue;
        }
        missing.push(default_rule.clone());
    }
    for late in &pending {
        let with_false_when = Rule {
            when: Some("false".into()),
            ..late.rule.clone()
        };
        if custom
            .iter()
            .any(|entry| is_same_rule(entry, &late.alongside))
            && !custom.iter().any(|entry| {
                has_same_shortcut_context(entry, &late.rule)
                    || is_same_rule(entry, &with_false_when)
            })
        {
            missing.push(late.rule.clone());
        }
    }

    // Defaults go before persisted rules so custom shortcuts win overlapping conditions.
    let available = MAX_KEYBINDINGS_COUNT.saturating_sub(custom.len());
    let to_append: Vec<Rule> = missing.iter().take(available).cloned().collect();
    let skipped: Vec<Rule> = missing.iter().skip(available).cloned().collect();
    if !to_append.is_empty() {
        let entries: Vec<Value> = to_append
            .iter()
            .chain(custom.iter())
            .map(rule_to_value)
            .collect();
        write_config(path, &entries)?;
    }
    let settled: Vec<&&LateDefault> = pending
        .iter()
        .filter(|late| !skipped.contains(&late.rule))
        .collect();
    if !settled.is_empty() {
        let mut ids = applied;
        ids.extend(settled.iter().map(|late| late.id.to_string()));
        record_applied_migrations(path, ids)?;
    }
    Ok(())
}

fn input_rule(input: &Value) -> Result<Rule, String> {
    let object = input.as_object().ok_or("Expected object")?;
    let text = |name: &str| {
        object
            .get(name)
            .and_then(Value::as_str)
            .map(|s| js_trim(s).to_string())
    };
    Ok(Rule {
        key: text("key").ok_or("Missing key\n  at [\"key\"]")?,
        command: text("command").ok_or("Missing key\n  at [\"command\"]")?,
        when: text("when"),
    })
}

fn invalid_input(path: &Path, detail: &str) -> Value {
    config_error(path, "invalid keybinding input", Some(detail.to_string()))
}

/// `server.upsertKeybinding` without the compact step: writes the config and returns
/// `{keybindings, issues}`.
pub fn upsert(path: &Path, input: &Value) -> Result<Value, Value> {
    let rule = input_rule(input).map_err(|detail| invalid_input(path, &detail))?;
    let replace_target = match input.get("replace") {
        Some(replace @ Value::Object(_)) => {
            Some(input_rule(replace).map_err(|detail| invalid_input(path, &detail))?)
        }
        _ => None,
    };
    let _guard = lock();
    let custom = load_writable(path)?;

    // A saved rule overrides every inherited default for its command.
    let mut sibling_defaults: Vec<Rule> = Vec::new();
    if !custom.iter().any(|entry| {
        entry
            .rule
            .as_ref()
            .is_some_and(|r| r.command == rule.command)
    }) && compile_rule(&rule).is_some()
    {
        let custom_rules: Vec<Rule> = custom.iter().filter_map(|e| e.rule.clone()).collect();
        let visible: Vec<Resolved> = merge_with_defaults(&compile_config(&custom_rules))
            .into_iter()
            .filter(|binding| binding.command == rule.command)
            .collect();
        sibling_defaults = defaults()
            .rules
            .iter()
            .filter(|entry| {
                if entry.command != rule.command
                    || replace_target
                        .as_ref()
                        .is_some_and(|target| is_same_rule(entry, target))
                    || is_same_rule(entry, &rule)
                {
                    return false;
                }
                compile_rule(entry).is_some_and(|resolved| visible.contains(&resolved))
            })
            .cloned()
            .collect();
    }

    let retained: Vec<&Entry> = custom
        .iter()
        .filter(|entry| match &entry.rule {
            None => true,
            Some(existing) => {
                !replace_target
                    .as_ref()
                    .is_some_and(|target| is_same_rule(existing, target))
                    && !is_same_rule(existing, &rule)
            }
        })
        .collect();
    let available = MAX_KEYBINDINGS_COUNT - 1;
    if !sibling_defaults.is_empty() && retained.len() + sibling_defaults.len() > available {
        return Err(config_error(
            path,
            "Not enough room to save this shortcut and its inherited shortcuts.",
            None,
        ));
    }
    let skip = retained.len().saturating_sub(available);
    let mut next: Vec<Value> = sibling_defaults.iter().map(rule_to_value).collect();
    next.extend(retained.iter().skip(skip).map(|entry| entry.value.clone()));
    next.push(rule_to_value(&rule));
    write_config(path, &next)?;
    state_value(path)
}

/// `server.removeKeybinding` without the compact step.
pub fn remove(path: &Path, input: &Value) -> Result<Value, Value> {
    let target = input_rule(input).map_err(|detail| invalid_input(path, &detail))?;
    let _guard = lock();
    let custom = load_writable(path)?;
    let next: Vec<Value> = custom
        .into_iter()
        .filter(|entry| {
            entry
                .rule
                .as_ref()
                .is_none_or(|existing| !is_same_rule(existing, &target))
        })
        .map(|entry| entry.value)
        .collect();
    write_config(path, &next)?;
    state_value(path)
}

/// `compactKeybindingsResult`: swaps in the overrides-only list when the client asked for it
/// and its defaults digest matches ours.
pub fn compact_result(result: Value, input: &Value) -> Value {
    if input.get("overridesOnly").and_then(Value::as_bool) != Some(true)
        || input
            .get("keybindingsDefaultsDigest")
            .and_then(Value::as_str)
            != Some(defaults_digest())
    {
        return result;
    }
    let Some(extracted) = result.get("keybindings").and_then(extract_overrides) else {
        return result;
    };
    let mut result = result;
    if let Some(object) = result.as_object_mut() {
        object.insert("keybindings".into(), extracted);
        object.insert("overridesOnly".into(), Value::Bool(true));
    }
    result
}

fn group_by_command(bindings: &[Resolved]) -> HashMap<&str, Vec<&Resolved>> {
    let mut grouped: HashMap<&str, Vec<&Resolved>> = HashMap::new();
    for binding in bindings {
        grouped.entry(&binding.command).or_default().push(binding);
    }
    grouped
}

fn same_list(left: &[&Resolved], right: &[&Resolved]) -> bool {
    left.len() == right.len() && left.iter().zip(right).all(|(l, r)| l == r)
}

fn same_grouped(
    left: &HashMap<String, Vec<&Resolved>>,
    right: &HashMap<String, Vec<&Resolved>>,
) -> bool {
    left.len() == right.len()
        && left.iter().all(|(key, entries)| {
            right
                .get(key)
                .is_some_and(|other| same_list(entries, other))
        })
}

fn owned_keys<'a>(grouped: HashMap<&str, Vec<&'a Resolved>>) -> HashMap<String, Vec<&'a Resolved>> {
    grouped
        .into_iter()
        .map(|(key, value)| (key.to_string(), value))
        .collect()
}

/// Resolves persisted Mod+Enter against the send preference without rewriting saved shortcuts.
fn shortcut_for_composer_modifier(
    binding: &Resolved,
    composer_requires_modifier: bool,
) -> Shortcut {
    let shortcut = &binding.shortcut;
    if composer_requires_modifier
        && matches!(
            binding.command.as_str(),
            "composer.sendAlternate" | "composer.sendBackground" | "composer.sendAndNextThread"
        )
        && shortcut.key == "enter"
        && shortcut.mod_key
        && !shortcut.meta
        && !shortcut.ctrl
        && !shortcut.alt
        && !shortcut.shift
    {
        return Shortcut {
            shift: true,
            ..shortcut.clone()
        };
    }
    shortcut.clone()
}

fn group_by_modifiers(
    bindings: &[Resolved],
    is_mac: bool,
    composer_requires_modifier: bool,
) -> HashMap<String, Vec<&Resolved>> {
    let mut grouped: HashMap<String, Vec<&Resolved>> = HashMap::new();
    for binding in bindings {
        let shortcut = shortcut_for_composer_modifier(binding, composer_requires_modifier);
        let meta = shortcut.meta || (is_mac && shortcut.mod_key);
        let ctrl = shortcut.ctrl || (!is_mac && shortcut.mod_key);
        let key = format!(
            "{}|{}|{}|{}",
            u8::from(meta),
            u8::from(ctrl),
            u8::from(shortcut.shift),
            u8::from(shortcut.alt)
        );
        grouped.entry(key).or_default().push(binding);
    }
    grouped
}

/// `extractKeybindingOverrides`: the rules that differ from the defaults, or `None` when the
/// list cannot be shortened without changing shortcut precedence (T3 returns the input then).
pub fn extract_overrides(keybindings: &Value) -> Option<Value> {
    let resolved = resolved_from_value(keybindings)?;
    let default_resolved = &defaults().resolved;
    let by_command = group_by_command(&resolved);
    let default_by_command = group_by_command(default_resolved);

    let mut overridden: HashSet<&str> = HashSet::new();
    for (command, bindings) in &by_command {
        match default_by_command.get(command) {
            Some(defaults) if same_list(bindings, defaults) => {}
            _ => {
                overridden.insert(command);
            }
        }
    }
    if overridden.is_empty() && resolved.len() == default_resolved.len() {
        let left: Vec<&Resolved> = resolved.iter().collect();
        let right: Vec<&Resolved> = default_resolved.iter().collect();
        if same_list(&left, &right) {
            return Some(Value::Array(Vec::new()));
        }
    }
    let overrides: Vec<Resolved> = resolved
        .iter()
        .filter(|binding| overridden.contains(binding.command.as_str()))
        .cloned()
        .collect();
    if overrides.len() >= resolved.len() {
        return None;
    }
    let merged = merge_with_defaults(&overrides);
    let same = merged.len() == resolved.len()
        && same_grouped(
            &owned_keys(group_by_command(&merged)),
            &owned_keys(group_by_command(&resolved)),
        )
        && [(true, false), (true, true), (false, false), (false, true)]
            .iter()
            .all(|&(is_mac, composer)| {
                same_grouped(
                    &group_by_modifiers(&merged, is_mac, composer),
                    &group_by_modifiers(&resolved, is_mac, composer),
                )
            });
    same.then(|| resolved_list_to_value(&overrides))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("keybindings.json");
        (dir, path)
    }

    fn shortcut(value: &str) -> Shortcut {
        parse_shortcut(value).expect("shortcut")
    }

    fn commands_of(state: &Value, command: &str) -> Vec<Value> {
        state["keybindings"]
            .as_array()
            .expect("array")
            .iter()
            .filter(|binding| binding["command"] == command)
            .cloned()
            .collect()
    }

    #[test]
    fn parses_shortcuts_like_t3() {
        let cmd_k = shortcut("cmd+k");
        assert!(cmd_k.meta && !cmd_k.mod_key && cmd_k.key == "k");
        assert_eq!(encode_shortcut(&cmd_k).as_deref(), Some("meta+k"));
        assert_eq!(
            encode_shortcut(&shortcut("Mod+Shift+K")).as_deref(),
            Some("mod+shift+k")
        );
        assert_eq!(
            encode_shortcut(&shortcut("mod++")).as_deref(),
            Some("mod++")
        );
        assert_eq!(shortcut("+").key, "+");
        assert_eq!(shortcut("space").key, " ");
        assert_eq!(
            encode_shortcut(&shortcut("ctrl+space")).as_deref(),
            Some("ctrl+space")
        );
        assert_eq!(shortcut("esc").key, "escape");
        assert_eq!(
            encode_shortcut(&shortcut("alt+shift+ctrl+mod+meta+x")).as_deref(),
            Some("mod+meta+ctrl+alt+shift+x")
        );
        for bad in ["", "mod+", "a+b", "a b", "mod+shift", "a+", "+a"] {
            assert!(parse_shortcut(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn parses_and_encodes_when_expressions() {
        let encode = |expression: &str| parse_when(expression).map(|ast| encode_when(&ast));
        assert_eq!(encode("a&&b").as_deref(), Some("(a && b)"));
        assert_eq!(encode("a && b").as_deref(), Some("(a && b)"));
        assert_eq!(encode("!a").as_deref(), Some("!(a)"));
        assert_eq!(
            encode("a || b && !c").as_deref(),
            Some("(a || (b && !(c)))")
        );
        assert_eq!(encode("(a || b) && c").as_deref(), Some("((a || b) && c)"));
        assert_eq!(
            encode("terminalFocus && !isMac").as_deref(),
            Some("(terminalFocus && !(isMac))")
        );
        for bad in ["", "&&", "a &&", "(a", "a)", "a b", "a & b", "1a", "!"] {
            assert!(parse_when(bad).is_none(), "{bad}");
        }
        assert!(parse_when(&format!("{}a{}", "(".repeat(65), ")".repeat(65))).is_none());
        assert!(parse_when(&format!("{}a{}", "(".repeat(60), ")".repeat(60))).is_some());
    }

    #[test]
    fn default_rules_compile_to_the_generated_resolved_defaults() {
        let defaults = defaults();
        assert_eq!(compile_config(&defaults.rules), defaults.resolved);
        assert_eq!(defaults.rules.len(), defaults.resolved.len());
        assert_eq!(defaults_digest().len(), 16);
        for rule in &defaults.rules {
            assert!(
                static_commands().contains(&rule.command) || is_script_command(&rule.command),
                "{}",
                rule.command
            );
        }
    }

    #[test]
    fn missing_file_loads_the_defaults() {
        let (_dir, path) = tmp();
        let state = load(&path);
        assert_eq!(
            state.keybindings,
            resolved_list_to_value(&defaults().resolved)
        );
        assert_eq!(state.issues, json!([]));
        assert_eq!(state.keybindings[0]["command"], "sidebar.toggle");
        assert_eq!(
            serde_json::to_string(&state.keybindings[0]).expect("json"),
            r#"{"command":"sidebar.toggle","shortcut":{"key":"b","metaKey":false,"ctrlKey":false,"shiftKey":false,"altKey":false,"modKey":true}}"#
        );
    }

    #[test]
    fn merge_replaces_defaults_per_command() {
        let custom = compile_config(&[Rule {
            key: "mod+k".into(),
            command: "sidebar.toggle".into(),
            when: None,
        }]);
        let merged = merge_with_defaults(&custom);
        assert_eq!(merged.len(), defaults().resolved.len());
        assert_eq!(merged.last(), custom.last());
        assert_eq!(
            merged
                .iter()
                .filter(|b| b.command == "sidebar.toggle")
                .count(),
            1
        );
    }

    #[test]
    fn invalid_entries_become_issues() {
        let (_dir, path) = tmp();
        std::fs::write(
            &path,
            r#"[
  // comment
  {"key": "mod+k", "command": "sidebar.toggle",},
  {"key": "", "command": "sidebar.toggle"},
  {"key": "a+b", "command": "sidebar.toggle"},
  {"key": "a", "command": "nope"},
  5,
]"#,
        )
        .expect("write");
        let state = load(&path);
        let issues = state.issues.as_array().expect("issues");
        assert_eq!(issues.len(), 4);
        assert_eq!(issues[0]["kind"], "keybindings.invalid-entry");
        assert_eq!(issues[0]["index"], 1);
        assert_eq!(
            issues[0]["message"],
            "SchemaError: Expected a value with a length of at least 1\n  at [\"key\"]"
        );
        assert_eq!(issues[1]["message"], "SchemaError: Invalid keybinding rule");
        assert!(
            issues[2]["message"]
                .as_str()
                .expect("msg")
                .ends_with("Expected a string matching template literal parts\n  at [\"command\"]")
        );
        assert_eq!(issues[3]["message"], "SchemaError: Expected object");
        assert_eq!(
            commands_of(&json!({"keybindings": state.keybindings}), "sidebar.toggle").len(),
            1
        );

        std::fs::write(&path, "{}").expect("write");
        assert_eq!(
            load(&path).issues,
            json!([{"kind": "keybindings.malformed-config", "message": "expected JSON array (SchemaError: Expected array)"}])
        );
        std::fs::write(&path, "[1,").expect("write");
        assert_eq!(
            load(&path).issues[0]["message"],
            "expected JSON array (SchemaError: Expected a valid JSON string)"
        );
    }

    #[test]
    fn lenient_json_keeps_comment_markers_inside_strings() {
        let parsed =
            parse_lenient_json("\u{FEFF}[{\"key\": \"//x\" /* c */, \"w\": \"/* y */\",},]");
        assert_eq!(parsed, Some(json!([{"key": "//x", "w": "/* y */"}])));
        assert_eq!(parse_lenient_json("[,]"), None);
    }

    #[test]
    fn upsert_adds_inherited_defaults_and_replaces_by_identity() {
        let (_dir, path) = tmp();
        std::fs::write(
            &path,
            "[{\"key\":\"cmd+k\",\"command\":\"commandPalette.toggle\",\"when\":\"a&&b\"}]",
        )
        .expect("write");

        // The replace target spells the same rule differently from the file.
        let result = upsert(
            &path,
            &json!({
                "key": "mod+p", "command": "commandPalette.toggle", "when": "a && b",
                "replace": {"key": "meta+k", "command": "commandPalette.toggle", "when": "a && b"},
            }),
        )
        .expect("upsert");
        let written: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read")).expect("json");
        assert_eq!(
            written,
            json!([{"key": "mod+p", "command": "commandPalette.toggle", "when": "a && b"}])
        );
        assert_eq!(commands_of(&result, "commandPalette.toggle").len(), 1);
        assert!(
            std::fs::read_to_string(&path)
                .expect("read")
                .ends_with("]\n")
        );

        // A new command with inherited defaults writes the siblings first.
        upsert(
            &path,
            &json!({"key": "mod+shift+g", "command": "preview.zoomIn", "when": "previewFocus"}),
        )
        .expect("upsert");
        let written: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read")).expect("json");
        assert_eq!(
            written,
            json!([
                {"key": "mod+=", "command": "preview.zoomIn", "when": "previewFocus"},
                {"key": "mod++", "command": "preview.zoomIn", "when": "previewFocus"},
                {"key": "mod+p", "command": "commandPalette.toggle", "when": "a && b"},
                {"key": "mod+shift+g", "command": "preview.zoomIn", "when": "previewFocus"},
            ])
        );
    }

    #[test]
    fn remove_matches_by_identity_and_keeps_undecodable_entries() {
        let (_dir, path) = tmp();
        std::fs::write(
            &path,
            r#"[{"key":"cmd+k","command":"chat.new","when":"a&&b"},{"key":"x","command":"future.thing"},{"key":"y","command":"chat.new"}]"#,
        )
        .expect("write");
        remove(
            &path,
            &json!({"key": "meta+k", "command": "chat.new", "when": "a && b"}),
        )
        .expect("remove");
        let written: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read")).expect("json");
        assert_eq!(
            written,
            json!([{"key":"x","command":"future.thing"},{"key":"y","command":"chat.new"}])
        );
    }

    #[test]
    fn malformed_file_fails_writes_with_the_wire_error() {
        let (_dir, path) = tmp();
        std::fs::write(&path, "nope").expect("write");
        let error = upsert(&path, &json!({"key": "a", "command": "chat.new"})).expect_err("error");
        assert_eq!(error["_tag"], "KeybindingsConfigParseError");
        assert_eq!(error["detail"], "expected JSON array");
        assert_eq!(error["configPath"], path.to_string_lossy().as_ref());
    }

    #[test]
    fn compact_result_returns_overrides_only_when_digest_matches() {
        let (_dir, path) = tmp();
        let input = json!({"key": "mod+shift+g", "command": "chat.new", "overridesOnly": true, "keybindingsDefaultsDigest": defaults_digest()});
        let result = upsert(&path, &input).expect("upsert");
        let compact = compact_result(result.clone(), &input);
        assert_eq!(compact["overridesOnly"], true);
        let overrides = compact["keybindings"].as_array().expect("array");
        assert!(overrides.iter().all(|b| b["command"] == "chat.new"));
        assert_eq!(overrides.len(), 3);
        assert_eq!(
            compact.as_object().expect("obj").keys().collect::<Vec<_>>(),
            ["keybindings", "issues", "overridesOnly"]
        );

        let stale = json!({"overridesOnly": true, "keybindingsDefaultsDigest": "0000000000000000"});
        assert_eq!(compact_result(result.clone(), &stale), result);
        assert_eq!(compact_result(result.clone(), &json!({})), result);
    }

    #[test]
    fn extract_overrides_of_defaults_is_empty() {
        let (_dir, path) = tmp();
        let state = load(&path);
        assert_eq!(extract_overrides(&state.keybindings), Some(json!([])));
        assert_eq!(extract_overrides(&json!([])), None);
    }

    #[test]
    fn startup_sync_seeds_missing_file_and_backfills_defaults() {
        let (dir, path) = tmp();
        sync_defaults_on_startup(&path);
        let seeded: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read")).expect("json");
        assert_eq!(
            seeded.as_array().expect("array").len(),
            defaults().rules.len()
        );
        let migrations =
            std::fs::read_to_string(dir.path().join("keybindings-migrations")).expect("migrations");
        assert_eq!(
            migrations,
            "composer.sendBackground:mod+enter\nthread.steerQueuedMessage:ctrl+enter\n"
        );

        std::fs::write(&path, r#"[{"key":"mod+q","command":"sidebar.toggle"}]"#).expect("write");
        sync_defaults_on_startup(&path);
        let backfilled: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read")).expect("json");
        let entries = backfilled.as_array().expect("array");
        assert!(entries.len() > 50);
        assert_eq!(
            entries.last().expect("last"),
            &json!({"key":"mod+q","command":"sidebar.toggle"})
        );
    }

    /// Compares against a captured Node config snapshot.
    #[test]
    #[ignore = "needs .t3/tc/out/settings-node.norm from a Node server capture"]
    fn matches_captured_node_snapshot() {
        let norm =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.t3/tc/out/settings-node.norm");
        let text = std::fs::read_to_string(norm).expect("capture");
        let (_dir, path) = tmp();
        let state = load(&path);
        for prefix in ["[1] cfg ", "[2] cfgsparse "] {
            let line = text
                .lines()
                .find(|line| line.starts_with(prefix))
                .expect("line");
            let captured: Value = serde_json::from_str(&line[prefix.len()..]).expect("json");
            let config = &captured["values"][0]["config"];
            assert_eq!(config["keybindings"], state.keybindings, "{prefix}");
            assert_eq!(config["issues"], state.issues, "{prefix}");
        }
    }
}
