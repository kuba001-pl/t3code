//! `McpServerDialog`: an MCP server every agent of the environment gets, added by hand, edited, or
//! taken from an agent's own config.

use std::collections::HashSet;
use std::sync::LazyLock;

use gpui_kit::component::Sizable as _;
use gpui_kit::component::input::{Textarea, TextareaState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext as _, Context, FontWeight, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, Window, div,
};
use regex::Regex;
use serde_json::{Map, Value, json};

use super::dialogs::{button, input, put, small_input, text};
use super::{scheduled_editor, tools, wizard};
use crate::i18n::t;
use crate::prefs::dp;
use crate::settings::SettingsView;
use crate::settings::widgets;
use crate::theme::Theme;
use crate::toast::{self, Kind, Toast};
use crate::ui::{Tipped as _, icon};

pub(super) const DIALOG: &str = "mcp-server";

const MODE: &str = "mcp-mode";
const NAME: &str = "mcp-name";
const KIND: &str = "mcp-kind";
const COMMAND: &str = "mcp-command";
const ARGS: &str = "mcp-args";
const URL: &str = "mcp-url";
const VARIABLES: &str = "mcp-variables";
const MANUAL: &str = "mcp-oauth-manual";
const CLIENT_ID: &str = "mcp-oauth-client";
const CLIENT_SECRET: &str = "mcp-oauth-secret";
const ISSUER: &str = "mcp-oauth-issuer";
const TOKEN_ENDPOINT: &str = "mcp-oauth-token";
const ATTEMPTED: &str = "mcp-attempted";
const SAVING: &str = "mcp-saving";
const FAILURE: &str = "mcp-failure";
const REMOVED: &str = "mcp-removed";

const RESERVED: [&str; 2] = ["t3-code", "t3-code-direct"];
const NAME_MAX: usize = 48;

/// What the dialog is for.
pub(super) enum Mode<'a> {
    Add,
    Edit(&'a str, &'a Value),
    Import(&'a str, &'a Value),
}

pub(super) fn open(view: &mut SettingsView, mode: &Mode<'_>, cx: &mut Context<SettingsView>) {
    let ours = |key: &String| key.starts_with("mcp-");
    view.inputs.retain(|key, _| !ours(key));
    view.areas.retain(|key, _| !ours(key));
    view.scratch.retain(|key, _| !ours(key));
    let (kind, name, transport, held) = match mode {
        Mode::Add => ("add", "", Value::Null, Value::Null),
        Mode::Edit(name, config) => {
            let transport = config["transport"].clone();
            ("edit", *name, transport, (*config).clone())
        }
        Mode::Import(name, server) => {
            let transport = server["transport"].clone();
            ("import", *name, transport, (*server).clone())
        }
    };
    let of = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    put(
        view,
        MODE,
        json!({"kind": kind, "name": name, "held": held}),
    );
    put(view, NAME, name);
    let http = transport["type"] == "http";
    put(view, KIND, if http { "http" } else { "stdio" });
    put(view, COMMAND, of(&transport["command"]));
    put(view, ARGS, lines_of(&transport["args"]));
    put(view, URL, of(&transport["url"]));
    let oauth = &transport["oauth"];
    put(view, MANUAL, oauth.is_object());
    put(view, CLIENT_ID, of(&oauth["clientId"]));
    let secret = &oauth["clientSecret"];
    let secret = if secret["valueRedacted"] == true {
        String::new()
    } else {
        of(&secret["value"])
    };
    put(view, CLIENT_SECRET, secret);
    put(view, ISSUER, of(&oauth["issuer"]));
    put(view, TOKEN_ENDPOINT, of(&oauth["tokenEndpoint"]));
    let listed = &transport[if http { "headers" } else { "env" }];
    let variables: Vec<Value> = listed.as_array().into_iter().flatten().cloned().collect();
    let mut rows = Vec::new();
    for (id, variable) in variables.into_iter().enumerate() {
        put(
            view,
            &format!("mcp-variable-{id}-name"),
            of(&variable["name"]),
        );
        put(
            view,
            &format!("mcp-variable-{id}-value"),
            of(&variable["value"]),
        );
        let saved_as = (variable["valueRedacted"] == true).then(|| of(&variable["name"]));
        let sensitive = variable["sensitive"] == true;
        rows.push(json!({"id": id, "sensitive": sensitive, "savedAs": saved_as}));
    }
    put(view, VARIABLES, rows);
    put(view, "dialog", DIALOG);
    cx.notify();
}

fn lines_of(args: &Value) -> String {
    let args = args.as_array().into_iter().flatten();
    args.filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("\n")
}

/// An environment variable or header being edited.
struct Variable {
    id: u64,
    name: String,
    value: String,
    sensitive: bool,
    /// The name its secret was saved under; the value is not sent to clients.
    saved_as: Option<String>,
}

impl Variable {
    /// A saved secret nobody replaced: the server keeps it when it comes back empty.
    fn keeps_saved(&self) -> bool {
        self.saved_as.is_some() && self.value.is_empty()
    }

    fn config(&self, server: &str) -> Value {
        let name = self.name.trim();
        let Some(saved_as) = self.saved_as.as_ref().filter(|_| self.keeps_saved()) else {
            return json!({"name": name, "value": self.value, "sensitive": self.sensitive});
        };
        let mut config =
            json!({"name": name, "value": "", "sensitive": true, "valueRedacted": true});
        if saved_as != name {
            // A renamed variable tells where its secret was, so the save moves it.
            config["storedAs"] = json!({"server": server, "variable": saved_as});
        }
        config
    }
}

/// The server as the dialog has it now.
struct Draft {
    name: String,
    http: bool,
    command: String,
    args: String,
    url: String,
    variables: Vec<Variable>,
    manual: bool,
    client_id: String,
    client_secret: String,
    secret_saved: bool,
    issuer: String,
    token_endpoint: String,
}

/// The first thing that stops a save.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Problem {
    NameInvalid,
    NameTaken,
    CommandMissing,
    UrlMissing,
    UrlInvalid,
    ClientIdMissing,
    IssuerInvalid,
    TokenEndpointInvalid,
    VariableName(u64),
    VariableTwice(u64),
    VariableValue(u64),
}

impl Problem {
    fn text(self) -> &'static str {
        match self {
            Self::NameInvalid => {
                t("Use lowercase letters, digits, - and _, starting with a letter.")
            }
            Self::NameTaken => t("T3 Code already has a server with this name."),
            Self::CommandMissing => t("Enter the command that starts the server."),
            Self::UrlMissing => t("Enter the server's URL."),
            Self::UrlInvalid | Self::IssuerInvalid | Self::TokenEndpointInvalid => {
                t("Enter an http:// or https:// URL.")
            }
            Self::ClientIdMissing => t("Enter the client ID you registered."),
            Self::VariableName(_) => t("Give it a name without spaces."),
            Self::VariableTwice(_) => t("This name is already used above."),
            Self::VariableValue(_) => t("Enter a value, or remove it."),
        }
    }

    fn of_variable(self, id: u64) -> bool {
        matches!(self, Self::VariableName(at) | Self::VariableTwice(at) | Self::VariableValue(at) if at == id)
    }
}

fn is_name(name: &str) -> bool {
    let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_');
    name.len() <= NAME_MAX
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name.chars().all(plain)
        && !RESERVED.contains(&name)
}

fn is_web(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|url| matches!(url.scheme(), "http" | "https"))
}

/// Whether it is an http(s) address once the server has put the environment's values in. One in
/// front can bring the scheme.
fn is_web_when_filled(url: &str) -> bool {
    static REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\$\{(?:env:)?[A-Za-z_][A-Za-z0-9_]*(?::-[^}]*)?\}").expect("a pattern")
    });
    if REFERENCE.find(url).is_some_and(|found| found.start() == 0) {
        return true;
    }
    let filled = REFERENCE.replace_all(url, |found: &regex::Captures<'_>| {
        // A port needs digits; a number at the end of a host reads as a broken address.
        let before = &url[..found.get(0).map_or(0, |whole| whole.start())];
        let port = before.trim_end_matches(|c: char| c.is_ascii_digit());
        if port.ends_with(':') { "0" } else { "x" }
    });
    is_web(&filled)
}

impl Draft {
    fn of(view: &SettingsView, cx: &gpui_kit::App) -> Self {
        let variables = view.scratch.get(VARIABLES).and_then(Value::as_array);
        let variables = variables.into_iter().flatten().map(|variable| {
            let id = variable["id"].as_u64().unwrap_or_default();
            Variable {
                id,
                name: text(view, &format!("mcp-variable-{id}-name")),
                value: text(view, &format!("mcp-variable-{id}-value")),
                sensitive: variable["sensitive"] == true,
                saved_as: variable["savedAs"].as_str().map(str::to_owned),
            }
        });
        let args = view.areas.get(ARGS);
        Self {
            name: text(view, NAME),
            http: text(view, KIND) == "http",
            command: text(view, COMMAND),
            args: args.map_or_else(
                || text(view, ARGS),
                |area| area.read(cx).value().to_string(),
            ),
            url: text(view, URL),
            variables: variables.collect(),
            manual: flag(view, MANUAL),
            client_id: text(view, CLIENT_ID),
            client_secret: text(view, CLIENT_SECRET),
            secret_saved: held(view)["transport"]["oauth"]["clientSecret"]["valueRedacted"] == true,
            issuer: text(view, ISSUER),
            token_endpoint: text(view, TOKEN_ENDPOINT),
        }
    }

    fn problem(&self, taken: &HashSet<String>) -> Option<Problem> {
        let name = self.name.trim();
        if !is_name(name) {
            return Some(Problem::NameInvalid);
        }
        if taken.contains(name) {
            return Some(Problem::NameTaken);
        }
        if self.http {
            let url = self.url.trim();
            if url.is_empty() {
                return Some(Problem::UrlMissing);
            }
            if !is_web_when_filled(url) {
                return Some(Problem::UrlInvalid);
            }
            if self.manual {
                if self.client_id.trim().is_empty() {
                    return Some(Problem::ClientIdMissing);
                }
                for (address, problem) in [
                    (&self.issuer, Problem::IssuerInvalid),
                    (&self.token_endpoint, Problem::TokenEndpointInvalid),
                ] {
                    let address = address.trim();
                    if !address.is_empty() && !is_web(address) {
                        return Some(problem);
                    }
                }
            }
        } else if self.command.trim().is_empty() {
            return Some(Problem::CommandMissing);
        }
        let mut seen = HashSet::new();
        for variable in &self.variables {
            let name = variable.name.trim();
            let odd = |c: char| c.is_whitespace() || matches!(c, '=' | ':');
            if name.is_empty() || name.contains(odd) {
                return Some(Problem::VariableName(variable.id));
            }
            let key = if self.http {
                name.to_lowercase()
            } else {
                name.to_owned()
            };
            if !seen.insert(key) {
                return Some(Problem::VariableTwice(variable.id));
            }
            if variable.value.is_empty() && variable.sensitive && !variable.keeps_saved() {
                return Some(Problem::VariableValue(variable.id));
            }
        }
        None
    }

    fn oauth(&self) -> Option<Value> {
        let client = self.client_id.trim();
        if !self.manual || client.is_empty() {
            return None;
        }
        let mut oauth = json!({"clientId": client});
        for (key, value) in [
            ("issuer", &self.issuer),
            ("tokenEndpoint", &self.token_endpoint),
        ] {
            if !value.trim().is_empty() {
                oauth[key] = json!(value.trim());
            }
        }
        if !self.client_secret.is_empty() {
            oauth["clientSecret"] = json!({"value": self.client_secret, "sensitive": true});
        } else if self.secret_saved {
            oauth["clientSecret"] = json!({"value": "", "sensitive": true, "valueRedacted": true});
        }
        Some(oauth)
    }

    /// The config to save over `previous`, whose switch stays as it is.
    fn config(&self, previous: &Value) -> Value {
        let name = self.name.trim();
        let variables: Vec<Value> = self.variables.iter().map(|one| one.config(name)).collect();
        let transport = if self.http {
            let mut transport =
                json!({"type": "http", "url": self.url.trim(), "headers": variables});
            if let Some(oauth) = self.oauth() {
                transport["oauth"] = oauth;
            }
            transport
        } else {
            // Lines cannot hold an empty argument or a line break: untouched ones stay as saved.
            let saved = &previous["transport"]["args"];
            let args = if saved.is_array() && lines_of(saved) == self.args {
                saved.clone()
            } else {
                let lines = self.args.split('\n').filter(|line| !line.trim().is_empty());
                json!(lines.collect::<Vec<_>>())
            };
            json!({"type": "stdio", "command": self.command.trim(), "args": args, "env": variables})
        };
        let enabled = previous["enabled"].as_bool().unwrap_or(true);
        json!({"enabled": enabled, "transport": transport})
    }
}

/// `suggestMcpServerName`: a name T3 takes for a server an agent named `name`.
pub(super) fn suggested(name: &str, taken: &Map<String, Value>) -> String {
    let base = base_of(name);
    let free = |name: &String| !taken.contains_key(name) && !RESERVED.contains(&name.as_str());
    std::iter::once(base.clone())
        .chain((2..).map(|suffix| numbered(&base, suffix)))
        .find(free)
        .unwrap_or(base)
}

/// `isSuggestedMcpServerName`.
pub(super) fn is_suggested(name: &str, candidate: &str) -> bool {
    let base = base_of(name);
    let suffix = candidate.rsplit_once('-').map(|(_, suffix)| suffix);
    let suffix = suffix.and_then(|suffix| suffix.parse::<u32>().ok());
    !RESERVED.contains(&candidate)
        && (candidate == base
            || suffix.is_some_and(|suffix| suffix >= 2 && candidate == numbered(&base, suffix)))
}

fn base_of(name: &str) -> String {
    let mut base = String::new();
    for c in name.to_lowercase().chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-') {
            base.push(c);
        } else if !base.ends_with('\u{0}') {
            base.push('\u{0}');
        }
    }
    let base = base.replace('\u{0}', "-");
    let base = base.trim_start_matches(|c: char| !c.is_ascii_lowercase());
    let base = base.trim_end_matches('-');
    let base: String = base.chars().take(NAME_MAX).collect();
    if base.is_empty() {
        "server".to_owned()
    } else {
        base
    }
}

fn numbered(base: &str, suffix: u32) -> String {
    let room = NAME_MAX - suffix.to_string().len() - 1;
    format!("{}-{suffix}", &base[..base.len().min(room)])
}

fn flag(view: &SettingsView, key: &str) -> bool {
    view.scratch.get(key).and_then(Value::as_bool) == Some(true)
}

fn held(view: &SettingsView) -> &Value {
    view.scratch
        .get(MODE)
        .map_or(&Value::Null, |mode| &mode["held"])
}

fn servers(view: &SettingsView, cx: &gpui_kit::App) -> Map<String, Value> {
    let settings = &view.session.read(cx).server_settings;
    settings["mcpServers"]
        .as_object()
        .cloned()
        .unwrap_or_default()
}

fn submit(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    put(view, ATTEMPTED, true);
    cx.notify();
    let draft = Draft::of(view, cx);
    let mode = view.scratch.get(MODE).cloned().unwrap_or_default();
    let editing = mode["kind"] == "edit";
    if flag(view, SAVING) || flag(view, REMOVED) || draft.problem(&taken(view, cx)).is_some() {
        return;
    }
    let name = draft.name.trim().to_owned();
    let previous = if editing {
        mode["held"].clone()
    } else {
        Value::Null
    };
    let config = draft.config(&previous);
    put(view, SAVING, true);
    view.scratch.remove(FAILURE);
    // The sign-in belongs to the server's address: moved, the old grant would be out of reach.
    let (from, to) = (&previous["transport"], &config["transport"]);
    let moved = from["type"] == "http" && (to["type"] != "http" || to["url"] != from["url"]);
    let http = to["type"] == "http";
    let patch = json!({"mcpServers": {name.clone(): config}});
    // Which opening of the dialog this save belongs to.
    let opened = mode.clone();
    tools::write_server(
        view,
        &name.clone(),
        moved,
        patch,
        cx,
        move |this, failure, cx| {
            let same = this.scratch.get(MODE) == Some(&opened);
            match failure {
                Some(failure) if same => {
                    put(this, SAVING, false);
                    put(this, FAILURE, failure);
                }
                Some(_) => {}
                None => {
                    if same && wizard::kind(this).as_deref() == Some(DIALOG) {
                        wizard::close(this, cx);
                    }
                    let title = if editing {
                        tr!("Saved {server}", server = name)
                    } else {
                        tr!("Added {server}", server = name)
                    };
                    toast::show(Toast::new(Kind::Success, title), cx);
                    if !editing && http {
                        tools::sign_in_next(this, &name);
                    }
                }
            }
            cx.notify();
        },
    );
}

fn taken(view: &SettingsView, cx: &gpui_kit::App) -> HashSet<String> {
    let mode = view.scratch.get(MODE);
    let own = mode.filter(|mode| mode["kind"] == "edit");
    let own = own.and_then(|mode| mode["name"].as_str());
    let names = servers(view, cx).into_iter().map(|(name, _)| name);
    names.filter(|name| Some(name.as_str()) != own).collect()
}

fn failure(text: &str, theme: &Theme) -> AnyElement {
    div()
        .text_xs()
        .line_height(dp(16.))
        .text_color(theme.error_foreground)
        .child(text.to_owned())
        .into_any_element()
}

fn field(label: &str, control: AnyElement, wrong: Option<Problem>, theme: &Theme) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(dp(6.))
        .child(heading(label, theme).line_height(dp(20.)))
        .child(control)
        .children(wrong.map(|problem| failure(problem.text(), theme)))
        .into_any_element()
}

fn quiet(text: impl IntoElement, theme: &Theme) -> AnyElement {
    div()
        .text_xs()
        .line_height(dp(16.))
        .text_color(theme.muted_foreground)
        .child(text)
        .into_any_element()
}

fn heading(label: &str, theme: &Theme) -> gpui_kit::Div {
    div()
        .text_sm()
        .line_height(dp(16.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.foreground)
        .child(label.to_owned())
}

pub(super) fn render(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let mode = view.scratch.get(MODE).cloned().unwrap_or_default();
    let named = mode["name"].as_str().unwrap_or_default().to_owned();
    let kind = mode["kind"].as_str().unwrap_or("add").to_owned();
    // Another client can remove the server meanwhile; once gone it stays gone, so one made anew
    // under its name is never written over.
    if kind == "edit" && !flag(view, SAVING) && !servers(view, cx).contains_key(&named) {
        put(view, REMOVED, true);
    }
    let draft = Draft::of(view, cx);
    let problem = flag(view, ATTEMPTED)
        .then(|| draft.problem(&taken(view, cx)))
        .flatten();
    let wrong = |these: &[Problem]| problem.filter(|problem| these.contains(problem));
    let http = draft.http;
    let mut plain = |view: &mut SettingsView, key: &str, hint: &str, disabled: bool| {
        input(view, key, hint, false, disabled, theme, window, cx)
    };
    let name = plain(view, NAME, "", kind == "edit");
    let mut rows = vec![field(
        t("Name"),
        name,
        wrong(&[Problem::NameInvalid, Problem::NameTaken]),
        theme,
    )];
    let address = if http {
        let url = plain(view, URL, "https://", false);
        vec![field(
            t("URL"),
            url,
            wrong(&[Problem::UrlMissing, Problem::UrlInvalid]),
            theme,
        )]
    } else {
        let command = plain(view, COMMAND, "npx", false);
        let args = arguments(view, theme, window, cx);
        vec![
            field(
                t("Command"),
                command,
                wrong(&[Problem::CommandMissing]),
                theme,
            ),
            field(t("Arguments, one per line"), args, None, theme),
        ]
    };
    if kind == "add" {
        let options = vec![("stdio", t("Command"), false), ("http", t("URL"), false)];
        let picked = if http { "http" } else { "stdio" };
        let toggle = scheduled_editor::segmented(options, picked, theme, cx, |this, kind, _, _| {
            put(this, KIND, kind);
        });
        rows.push(div().flex().child(toggle).into_any_element());
    }
    rows.extend(address);
    rows.push(variables(view, &draft, problem, theme, window, cx));
    if http {
        rows.push(registration(view, &draft, problem, theme, window, cx));
    }
    let dropped: Vec<&str> = (mode["held"]["dropped"].as_array().into_iter().flatten())
        .filter_map(Value::as_str)
        .collect();
    if kind == "import" && !dropped.is_empty() {
        let settings = dropped.join(", ");
        rows.push(quiet(
            tr!("T3 Code doesn't keep these settings: {settings}.", settings),
            theme,
        ));
    }
    let removed = flag(view, REMOVED);
    let gone = removed.then(|| t("This MCP server no longer exists.").to_owned());
    let refused = Some(text(view, FAILURE)).filter(|failure| !failure.is_empty());
    for text in gone.into_iter().chain(refused) {
        rows.push(
            div()
                .text_sm()
                .line_height(dp(20.))
                .text_color(theme.error_foreground)
                .child(text)
                .into_any_element(),
        );
    }
    let title = match kind.as_str() {
        "add" => t("Add an MCP server").to_owned(),
        "edit" => tr!("Edit {server}", server = named),
        _ => tr!("Add {server} to T3 Code", server = named),
    };
    let about = if kind == "import" {
        t("Every agent gets it from T3 Code. The agent's own config stays as it is.")
    } else {
        t("Every agent in this environment gets it.")
    };
    let scroll = view.nested_scrolls.entry("mcp-server").or_default().clone();
    let content = div().flex().flex_col().gap_4().children(rows);
    let busy = flag(view, SAVING);
    let content = vec![
        wizard::header(&title, Some(about.into_any_element()), None, theme),
        wizard::scroll_panel("mcp-server", &scroll, content, theme),
        wizard::footer(vec![
            button("mcp-server-cancel", t("Cancel"), false, false, theme)
                .on_click(cx.listener(|this, _, _, cx| wizard::close(this, cx)))
                .into_any_element(),
            button(
                "mcp-server-save",
                if kind == "edit" {
                    t("Save")
                } else {
                    t("Add server")
                },
                true,
                busy || removed,
                theme,
            )
            .when(!busy && !removed, |button| {
                button.on_click(cx.listener(|this, _, _, cx| submit(this, cx)))
            })
            .into_any_element(),
        ]),
    ];
    let card = wizard::card("mcp-server-dialog", 576., content, theme, cx);
    // A form: Enter in one of its single-line fields sends it.
    div()
        .size_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .on_key_down(
            cx.listener(|this, event: &gpui_kit::KeyDownEvent, window, cx| {
                let single = |this: &SettingsView| {
                    this.inputs.iter().any(|(key, field)| {
                        let handle = gpui_kit::Focusable::focus_handle(field.read(cx), cx);
                        key.starts_with("mcp-") && handle.is_focused(window)
                    })
                };
                if event.keystroke.key == "enter" && single(this) {
                    cx.stop_propagation();
                    submit(this, cx);
                }
            }),
        )
        .child(card)
        .into_any_element()
}

/// `Textarea rows={3}`.
fn arguments(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let area = if let Some(area) = view.areas.get(ARGS) {
        area.clone()
    } else {
        let lines = text(view, ARGS);
        let area = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(3, 10)
                .default_value(lines)
        });
        view.areas.insert(ARGS.to_owned(), area.clone());
        area
    };
    let focused = gpui_kit::Focusable::focus_handle(area.read(cx), cx).is_focused(window);
    div()
        .rounded(crate::theme::radius())
        .border_1()
        .border_color(theme.input)
        .bg(widgets::field_bg(theme))
        .shadow(widgets::shadow_xs(theme))
        .text_sm()
        .line_height(dp(20.))
        .when(focused, |frame| widgets::focus_ring(frame, theme))
        .child(crate::ui::resizable(
            "mcp-args-resize",
            (70., 254.),
            move |height| {
                Textarea::new(&area)
                    .appearance(false)
                    .small()
                    .px(dp(3.))
                    .py(dp(3.))
                    .when_some(height, Textarea::h)
                    .into_any_element()
            },
        ))
        .into_any_element()
}

fn variables(
    view: &mut SettingsView,
    draft: &Draft,
    problem: Option<Problem>,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let http = draft.http;
    let add = widgets::outline_button(
        "mcp-variable-add",
        Some("plus"),
        if http {
            t("Add header")
        } else {
            t("Add variable")
        },
        false,
        theme,
    )
    .on_click(cx.listener(|this, _, _, cx| {
        let mut rows = rows_of(this);
        let next = rows.iter().filter_map(|row| row["id"].as_u64()).max();
        // Never an id the dialog had before, whose fields would show their old text.
        let next = next.map_or(0, |id| id + 1).max(next_id(this));
        put(this, "mcp-variable-next", next + 1);
        rows.push(json!({"id": next, "sensitive": true, "savedAs": null}));
        put(this, VARIABLES, rows);
        cx.notify();
    }));
    let label = if http {
        t("Headers")
    } else {
        t("Environment variables")
    };
    let head = div()
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .child(heading(label, theme))
        .child(add);
    let mut lines = Vec::new();
    for variable in &draft.variables {
        let id = variable.id;
        let (name, value) = (
            format!("mcp-variable-{id}-name"),
            format!("mcp-variable-{id}-value"),
        );
        let hint = if http { "Authorization" } else { "API_KEY" };
        let name = small_input(view, &name, hint, false, false, theme, window, cx);
        let saved = variable.keeps_saved();
        let hint = if saved {
            t("Saved. Type to replace it.")
        } else {
            t("Value")
        };
        let masked = variable.sensitive;
        let field = small_input(view, &value, hint, masked, false, theme, window, cx);
        let secret = div()
            .id(SharedString::from(format!("mcp-variable-{id}-secret")))
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .text_sm()
            .line_height(dp(20.))
            .text_color(theme.foreground)
            .child(super::pairing_link::checkbox(masked, saved, theme))
            .child(t("Secret"))
            // A saved secret becomes plain only once its value is typed again.
            .when(!saved, |secret| {
                let input = view.inputs.get(&value).cloned();
                secret
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if let Some(input) = &input {
                            input.update(cx, |input, cx| input.set_masked(!masked, window, cx));
                        }
                        let mut rows = rows_of(this);
                        for row in rows.iter_mut().filter(|row| row["id"] == id) {
                            row["sensitive"] = Value::Bool(!masked);
                        }
                        put(this, VARIABLES, rows);
                        cx.notify();
                    }))
            });
        let hover = theme.destructive.opacity(0.1);
        let remove = div()
            .id(SharedString::from(format!("mcp-variable-{id}-remove")))
            .map(|remove| widgets::tabbed(remove, theme))
            .flex()
            .flex_none()
            .size(dp(28.))
            .items_center()
            .justify_center()
            .rounded(crate::theme::radius())
            .cursor_pointer()
            .hover(move |style| style.bg(hover))
            .tip(if http {
                t("Remove header")
            } else {
                t("Remove variable")
            })
            .child(icon("x", dp(16.), theme.error_foreground))
            .on_click(cx.listener(move |this, _, _, cx| {
                let mut rows = rows_of(this);
                rows.retain(|row| row["id"] != id);
                put(this, VARIABLES, rows);
                cx.notify();
            }));
        let wrong = problem.filter(|problem| problem.of_variable(id));
        lines.push(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .min_w_0()
                        .items_center()
                        .gap_2()
                        .child(div().flex_none().w(dp(176.)).child(name))
                        .child(div().flex_1().min_w_0().child(field))
                        .child(secret)
                        .child(remove),
                )
                .children(wrong.map(|problem| failure(problem.text(), theme))),
        );
    }
    let hint = crate::i18n::around(tr_pieces!(
        "Write ${NAME} to read a value from the environment's variables instead of saving it here.",
        NAME = "{NAME}"
    ));
    let [before, name, after] = hint;
    let name = div().font_family(crate::prefs::mono_font()).child(name);
    let hint = div()
        .flex()
        .flex_wrap()
        .child(before)
        .child(name)
        .child(after);
    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(head)
        .children(lines)
        .child(quiet(hint, theme))
        .into_any_element()
}

fn rows_of(view: &SettingsView) -> Vec<Value> {
    let rows = view.scratch.get(VARIABLES).and_then(Value::as_array);
    rows.cloned().unwrap_or_default()
}

fn next_id(view: &SettingsView) -> u64 {
    let next = view.scratch.get("mcp-variable-next");
    next.and_then(Value::as_u64).unwrap_or_default()
}

fn registration(
    view: &mut SettingsView,
    draft: &Draft,
    problem: Option<Problem>,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let options = vec![
        ("automatic", t("Automatic"), false),
        ("manual", t("Manual"), false),
    ];
    let picked = if draft.manual { "manual" } else { "automatic" };
    let toggle = scheduled_editor::segmented(options, picked, theme, cx, |this, choice, _, _| {
        put(this, MANUAL, choice == "manual");
    });
    let about = if draft.manual {
        t(
            "Use a client you registered with the server, for servers such as Google's that don't let T3 Code register one.",
        )
    } else {
        t("T3 Code registers a client itself when the server signs in with OAuth and allows it.")
    };
    let mut fields = Vec::new();
    if draft.manual {
        let secret = if draft.secret_saved {
            t("Saved. Type to replace it.")
        } else {
            t("Only if the client has one")
        };
        let (issuer, token) = (
            t("Issuer, if not the server's own"),
            t("Token endpoint, if not on the issuer's address"),
        );
        for (key, label, hint, wrong) in [
            (
                CLIENT_ID,
                t("Client ID"),
                "",
                Some(Problem::ClientIdMissing),
            ),
            (CLIENT_SECRET, t("Client secret"), secret, None),
            (ISSUER, issuer, "https://", Some(Problem::IssuerInvalid)),
            (
                TOKEN_ENDPOINT,
                token,
                "https://",
                Some(Problem::TokenEndpointInvalid),
            ),
        ] {
            let masked = key == CLIENT_SECRET;
            let control = input(view, key, hint, masked, false, theme, window, cx);
            let wrong = problem.filter(|problem| Some(*problem) == wrong);
            fields.push(field(label, control, wrong, theme));
        }
    }
    div()
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_2()
                .child(heading(t("Client registration"), theme))
                .child(toggle),
        )
        .child(quiet(about, theme))
        .children(fields)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft() -> Draft {
        Draft {
            name: "docs".into(),
            http: true,
            command: String::new(),
            args: String::new(),
            url: "https://docs.example/mcp".into(),
            variables: Vec::new(),
            manual: false,
            client_id: String::new(),
            client_secret: String::new(),
            secret_saved: false,
            issuer: String::new(),
            token_endpoint: String::new(),
        }
    }

    #[test]
    fn an_address_may_name_variables() {
        for url in [
            "https://${HOST}/mcp",
            "http://localhost:${PORT}/mcp",
            "http://localhost:80${PORT:-80}/mcp",
            "${BASE_URL}/mcp",
        ] {
            assert!(is_web_when_filled(url), "{url}");
        }
        for url in ["docs.example/mcp", "ftp://docs.example", "https://"] {
            assert!(!is_web_when_filled(url), "{url}");
        }
    }

    #[test]
    fn a_saved_secret_comes_back_unsent() {
        let mut draft = draft();
        draft.variables.push(Variable {
            id: 0,
            name: "X-Key".into(),
            value: String::new(),
            sensitive: true,
            saved_as: Some("Authorization".into()),
        });
        assert_eq!(draft.problem(&HashSet::new()), None);
        assert_eq!(
            draft.config(&json!({"enabled": false})),
            json!({"enabled": false, "transport": {
                "type": "http",
                "url": "https://docs.example/mcp",
                "headers": [{
                    "name": "X-Key", "value": "", "sensitive": true, "valueRedacted": true,
                    "storedAs": {"server": "docs", "variable": "Authorization"},
                }],
            }})
        );
        draft.variables[0].saved_as = None;
        assert_eq!(
            draft.problem(&HashSet::new()),
            Some(Problem::VariableValue(0))
        );
    }

    #[test]
    fn an_agents_name_becomes_one_t3_takes() {
        let taken = json!({"my-docs": {}, "my-docs-2": {}});
        let taken = taken.as_object().expect("an object");
        assert_eq!(suggested("My  Docs!", taken), "my-docs-3");
        assert_eq!(suggested("t3-code", &Map::new()), "t3-code-2");
        assert_eq!(suggested("42", &Map::new()), "server");
        assert!(is_suggested("My Docs", "my-docs-2"));
        assert!(!is_suggested("My Docs", "my-docs-1"));
    }
}
