//! `ToolsSettingsPanel`: the MCP servers every agent of the environment gets, the sign-ins T3
//! holds for them, and the servers agents load from their own configs, ready to add.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement, Pixels,
    SharedString, StatefulInteractiveElement, Styled, Window, deferred, div, px,
};
use serde_json::{Map, Value, json};
use std::rc::Rc;

use super::mcp_server::{self, Mode};
use super::{Choice, wizard};
use crate::i18n::{meaning, t};
use crate::pictures::{self, Source};
use crate::prefs::dp;
use crate::session::CallFailure;
use crate::settings::widgets::{self, Row};
use crate::settings::{Load, Page, SettingsEvent, SettingsView};
use crate::theme::Theme;
use crate::toast::{self, Kind, Toast};
use crate::ui::{Tipped as _, icon, text_width};

const SERVERS: &str = "mcp-gateway";
const FOUND: &str = "agent-mcp";
/// The server whose sign-in starts as soon as the environment tells it offers one.
const SIGN_IN_NEXT: &str = "tools-sign-in-next";
const CHECKING: &str = "tools-checking";
/// The first column (`13rem` with the row's padding, and half a gap as in a subgrid) and the space
/// between two (`gap-x-4`).
const NAMES: f32 = 184.;
const GAP: f32 = 16.;

/// Asks the machine the page shows.
fn call(
    view: &SettingsView,
    method: &'static str,
    input: Value,
    cx: &gpui_kit::App,
) -> impl Future<Output = Result<Value, CallFailure>> + use<> {
    let machine = view.session.read(cx).key;
    view.host.read(cx).call_on(machine, method, input)
}

pub(crate) fn check(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    view.scratch.insert(CHECKING.into(), Value::Bool(true));
    let answer = call(view, "mcpGateway.servers", json!({}), cx);
    cx.spawn(async move |this, cx| {
        let answer = answer.await;
        let _ = this.update(cx, |this, cx| {
            this.scratch.remove(CHECKING);
            let answer = match answer {
                Ok(value) => Load::Ready(value),
                Err(failure) => Load::Failed(failure.message),
            };
            this.data.insert(SERVERS.to_owned(), answer);
            cx.notify();
        });
    })
    .detach();
    cx.notify();
}

pub(super) fn sign_in_next(view: &mut SettingsView, server: &str) {
    view.scratch.insert(SIGN_IN_NEXT.into(), json!(server));
}

/// Saves `patch`, after signing out of the server where its sign-in would outlive it.
pub(super) fn write_server(
    view: &SettingsView,
    server: &str,
    signs_out: bool,
    patch: Value,
    cx: &mut Context<SettingsView>,
    done: impl FnOnce(&mut SettingsView, Option<String>, &mut Context<SettingsView>) + 'static,
) {
    let leaving =
        signs_out.then(|| call(view, "mcpGateway.signOut", json!({"server": server}), cx));
    let machine = view.session.read(cx).key;
    cx.spawn(async move |this, cx| {
        let left = match leaving {
            Some(leaving) => leaving.await.map(|_| ()),
            None => Ok(()),
        };
        let saved = match left {
            Ok(()) => {
                let save = this.update(cx, |this, cx| {
                    let host = this.host.read(cx);
                    host.call_on(machine, "server.updateSettings", json!({"patch": patch}))
                });
                match save {
                    Ok(save) => save.await.map(|_| ()),
                    Err(_) => return,
                }
            }
            failed => failed,
        };
        let _ = this.update(cx, |this, cx| {
            if saved.is_ok() {
                check(this, cx);
            }
            done(this, saved.err().map(|failure| failure.message), cx);
        });
    })
    .detach();
}

/// What the person may do here, and why not.
struct Rights {
    /// Signs in and out, and sees the agents' own servers.
    manages: bool,
    edits: bool,
    refused: Option<&'static str>,
    managed: Option<(String, Value)>,
}

impl Rights {
    fn of(view: &SettingsView, cx: &gpui_kit::App) -> Self {
        let session = view.session.read(cx);
        let manages = session.may("providers:manage");
        let writes = session.may("settings:write");
        let project = view.in_project();
        let policy = &session.server_config["managedPolicy"];
        let refused = if !manages {
            None
        } else if !writes {
            Some(t(
                "This connection lacks permission to change settings on the selected environment.",
            ))
        } else {
            project.then(|| {
                t("MCP servers apply to the whole environment. Select All projects to change them.")
            })
        };
        Self {
            manages,
            edits: manages && writes && !project && session.server_settings.is_object(),
            refused,
            managed: policy["organization"].as_str().map(|organization| {
                let words = tr!("Managed by {organization}.", organization = organization);
                (words, policy["lockedSettings"].clone())
            }),
        }
    }

    /// Why an administrator's policy keeps a setting as it is.
    fn locked(&self, path: &str) -> Option<String> {
        let (words, locked) = self.managed.as_ref()?;
        let mut locked = locked.as_array()?.iter().filter_map(Value::as_str);
        let covers = |held: &str| {
            path == held
                || path
                    .strip_prefix(held)
                    .is_some_and(|rest| rest.starts_with('.'))
        };
        locked.any(covers).then(|| words.clone())
    }

    /// Whether the setting can be changed, and why not where that is known.
    fn of_setting(&self, path: &str) -> (bool, Option<SharedString>) {
        let refused = || self.refused.map(SharedString::from);
        let locked = self.locked(path).map(SharedString::from);
        (self.edits, locked.or_else(refused))
    }
}

/// `EditControl`: a control that cannot be used says why.
fn guarded(
    id: SharedString,
    control: gpui_kit::Stateful<gpui_kit::Div>,
    (usable, why_not): (bool, Option<SharedString>),
    then: impl Fn(&mut SettingsView, &mut Context<SettingsView>) + 'static,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    match why_not {
        Some(why_not) => div()
            .id(id)
            .flex_none()
            .child(control.opacity(0.64).cursor_default())
            .tip(why_not)
            .into_any_element(),
        None if !usable => control.opacity(0.64).cursor_default().into_any_element(),
        None => control
            .on_click(cx.listener(move |this, _, _, cx| then(this, cx)))
            .into_any_element(),
    }
}

/// `McpServerGroup`.
#[derive(Clone, Copy, PartialEq, PartialOrd, Eq, Ord)]
enum Group {
    SignedIn,
    NeedsSignIn,
    Other,
}

/// `classifyMcpServerGroup`: the gateway being off is said once for all of them.
fn group_of(server: &Value) -> Group {
    let usable = matches!(server["unavailable"].as_str(), None | Some("labs-off"));
    match server["signIn"].as_str() {
        Some("signed-in") => Group::SignedIn,
        Some("signed-out") if usable => Group::NeedsSignIn,
        _ => Group::Other,
    }
}

fn rank(server: &Value) -> u8 {
    let unavailable = server["unavailable"].as_str();
    if server["signIn"] == "signed-in" {
        return u8::from(!matches!(unavailable, None | Some("labs-off")));
    }
    match unavailable {
        Some("turned-off") => 3,
        Some("insecure-address") => 2,
        Some("runs-locally") => 1,
        _ => u8::from(server["signIn"] != "unreachable"),
    }
}

/// `mcpServerNote`: the state its group's heading does not tell, in a word and a sentence.
struct Note {
    label: &'static str,
    detail: &'static str,
    tone: Tone,
    unreachable: bool,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Tone {
    Ready,
    Muted,
    Warning,
    Error,
}

impl Tone {
    fn ink(self, theme: &Theme) -> Hsla {
        match self {
            Self::Ready => theme.muted_foreground.opacity(0.45),
            Self::Muted => theme.muted_foreground.opacity(0.3),
            Self::Warning => theme.warning,
            Self::Error => theme.destructive,
        }
    }
}

fn note_of(server: &Value, config: Option<&Value>) -> Option<Note> {
    let off = meaning(0x62f6_75ce_bd95_6a18, "Turned off");
    let local = meaning(0x0462_bb08_03bc_46c8, "Local");
    let insecure = meaning(0x4fb2_3f60_717d_69d3, "Plain HTTP");
    let note = |label, detail, tone| {
        Some(Note {
            label,
            detail,
            tone,
            unreachable: false,
        })
    };
    let unavailable = server["unavailable"].as_str();
    if server["signIn"] == "signed-in" {
        return match unavailable {
            Some("turned-off") => note(
                off,
                t("Turned off in settings. T3 Code still holds its sign-in."),
                Tone::Warning,
            ),
            Some("runs-locally") => note(
                local,
                t("Runs on this machine. T3 Code still holds its sign-in."),
                Tone::Warning,
            ),
            Some("insecure-address") => note(
                insecure,
                t(
                    "Plain HTTP to another machine; T3 Code won't send it a sign-in. T3 Code still holds its sign-in.",
                ),
                Tone::Warning,
            ),
            _ => None,
        };
    }
    if group_of(server) == Group::NeedsSignIn {
        return None;
    }
    let transport = config.map(|config| &config["transport"]);
    let has_headers = transport.is_some_and(|transport| {
        let headers = transport["headers"].as_array();
        transport["type"] == "http" && headers.is_some_and(|headers| !headers.is_empty())
    });
    match (unavailable, server["signIn"].as_str()) {
        (Some("turned-off"), _) => note(off, t("Turned off in settings."), Tone::Muted),
        (Some("runs-locally"), _) => note(
            local,
            t("Runs on this machine; agents start it themselves."),
            Tone::Ready,
        ),
        (Some("insecure-address"), _) => note(
            insecure,
            t("Plain HTTP to another machine; T3 Code won't send it a sign-in."),
            Tone::Warning,
        ),
        (_, Some("unreachable")) => Some(Note {
            label: meaning(0xeb18_941d_08cb_d941, "Unreachable"),
            detail: t("Couldn't reach it to check for a sign-in."),
            tone: Tone::Error,
            unreachable: true,
        }),
        (_, Some("no-sign-in")) if has_headers => note(
            meaning(0x6e26_e63d_c5fe_afca, "Uses headers"),
            t("Uses the headers set here. Every agent gets it."),
            Tone::Ready,
        ),
        (_, Some("no-sign-in")) => note(
            meaning(0x5997_89f7_83e8_fee1, "No sign-in"),
            t("Needs no sign-in. Every agent gets it."),
            Tone::Ready,
        ),
        _ => None,
    }
}

/// `gatewayOffImpact`: which sign-ins do nothing while the gateway is off.
fn off_notice(answer: &Value) -> Option<&'static str> {
    if answer["enabled"] == true {
        return None;
    }
    let servers = answer["servers"].as_array()?.iter();
    let mut waiting = servers.filter(|server| server["unavailable"] == "labs-off");
    let (mut signed_in, mut signed_out) = (false, false);
    for server in &mut waiting {
        signed_in |= server["signIn"] == "signed-in";
        signed_out |= server["signIn"] == "signed-out";
    }
    match (signed_in, signed_out) {
        (true, true) => Some(t(
            "The MCP gateway is off. Turn it on in Labs to use sign-ins here.",
        )),
        (false, true) => Some(t("The MCP gateway is off, so you can't sign in here.")),
        (true, false) => Some(t(
            "The MCP gateway is off, so agents don't use these sign-ins.",
        )),
        (false, false) => None,
    }
}

fn text_of<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

fn configs_of(view: &SettingsView, cx: &gpui_kit::App) -> Map<String, Value> {
    let settings = &view.session.read(cx).server_settings;
    let configs = settings["mcpServers"].as_object();
    configs.cloned().unwrap_or_default()
}

pub(super) fn render(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let rights = Rights::of(view, cx);
    let configs = configs_of(view, cx);
    let add = rights.manages.then(|| {
        let add = widgets::outline_button(
            "mcp-add-server",
            Some("plus"),
            t("Add server"),
            false,
            theme,
        );
        let why_not = rights.of_setting("mcpServers");
        let open = |this: &mut SettingsView, cx: &mut Context<SettingsView>| {
            mcp_server::open(this, &Mode::Add, cx);
        };
        guarded("mcp-add-server-why".into(), add, why_not, open, cx)
    });
    let mut sections = vec![
        widgets::section(
            "mcp-servers",
            t("MCP servers"),
            add,
            None,
            widgets::group(own_rows(view, &rights, &configs, theme, window, cx), theme),
            theme,
        )
        .into_any_element(),
    ];
    if rights.manages {
        sections.push(found_section(view, &rights, &configs, theme, window, cx));
    }
    sections
}

/// The row while an answer is on its way.
fn waiting(id: &'static str, words: &'static str, theme: &Theme, cx: &gpui_kit::App) -> AnyElement {
    Row::new(words)
        .title_element(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(crate::ui::spinner(id, 16., theme.muted_foreground, cx))
                .child(words),
        )
        .render(theme)
}

fn again(id: &'static str, theme: &Theme) -> gpui_kit::Stateful<gpui_kit::Div> {
    widgets::outline_button(id, None, t("Try again"), false, theme)
}

fn own_rows(
    view: &mut SettingsView,
    rights: &Rights,
    configs: &Map<String, Value>,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let notice = rights.refused.map(|refused| {
        div()
            .px_4()
            .py_2()
            .text_xs()
            .line_height(dp(16.))
            .text_color(theme.muted_foreground)
            .child(refused)
            .into_any_element()
    });
    let mut rows: Vec<AnyElement> = Vec::new();
    let answer = match view.loaded(SERVERS) {
        Some(Load::Ready(answer)) => answer.clone(),
        Some(Load::Failed(failure)) => {
            let failure = failure.clone();
            rows.extend(notice);
            rows.push(
                Row::new(t("Couldn't check your MCP servers"))
                    .description(failure)
                    .control(
                        again("mcp-retry", theme)
                            .on_click(cx.listener(|this, _, _, cx| check(this, cx))),
                    )
                    .render(theme),
            );
            return rows;
        }
        _ => {
            rows.extend(notice);
            rows.push(waiting(
                "mcp-checking",
                t("Checking your MCP servers…"),
                theme,
                cx,
            ));
            return rows;
        }
    };
    let mut servers: Vec<Value> = answer["servers"].as_array().cloned().unwrap_or_default();
    if servers.is_empty() {
        rows.extend(notice);
        rows.push(
            Row::new(t("No MCP servers"))
                .description(if rights.manages {
                    t("Add one here, or from the servers your agents use below.")
                } else {
                    t("No MCP servers configured on this environment.")
                })
                .render(theme),
        );
        return rows;
    }
    start_awaited(view, &servers, rights, cx);
    servers.sort_by_cached_key(|server| {
        let name = text_of(server, "name");
        (
            group_of(server),
            rank(server),
            name.to_lowercase(),
            name.to_owned(),
        )
    });
    if let Some(words) = off_notice(&answer) {
        rows.push(gateway_off(words, theme, cx));
    }
    rows.extend(notice);
    let headed = (servers.first()).is_some_and(|first| group_of(first) != Group::Other);
    let notes: Vec<Option<Note>> = (servers.iter())
        .map(|server| note_of(server, configs.get(text_of(server, "name"))))
        .collect();
    let labels = notes.iter().flatten().map(|note| note.label);
    let notes_width = labels
        .map(|label| text_width(label, dp(12.), window) + dp(14.))
        .fold(px(0.), Pixels::max);
    let table = Table {
        notes: notes_width,
        actions: action_width(&servers, &notes, view, window),
    };
    let mut lines: Vec<AnyElement> = vec![table.head(rights.manages, theme)];
    let mut before = None;
    for (server, note) in servers.iter().zip(notes) {
        let group = group_of(server);
        let begins = before != Some(group);
        if begins && headed {
            lines.push(
                div()
                    .px_4()
                    .pt(dp(10.))
                    .pb_1()
                    .when(before.is_some(), |head| {
                        head.border_t_1().border_color(theme.border.opacity(0.5))
                    })
                    .text_xs()
                    .line_height(dp(16.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.muted_foreground)
                    .child(match group {
                        Group::SignedIn => meaning(0x1513_719f_ec2e_ab1c, "Signed in"),
                        Group::NeedsSignIn => meaning(0x0969_9211_8385_72a5, "Needs sign-in"),
                        Group::Other => meaning(0x4cfc_9c05_b5b5_68d7, "Other servers"),
                    })
                    .into_any_element(),
            );
        }
        let divided = before.is_some() && !(begins && headed);
        before = Some(group);
        let config = configs.get(text_of(server, "name"));
        let line = Line {
            server,
            config,
            note,
            divided,
        };
        lines.push(own_line(view, &table, line, rights, theme, window, cx));
    }
    rows.push(div().flex().flex_col().children(lines).into_any_element());
    rows
}

/// Starts the sign-in of a server that was just added, once it is known to offer one.
fn start_awaited(
    view: &mut SettingsView,
    servers: &[Value],
    rights: &Rights,
    cx: &mut Context<SettingsView>,
) {
    let Some(awaited) = view.scratch.get(SIGN_IN_NEXT).cloned() else {
        return;
    };
    let Some(server) = servers.iter().find(|server| server["name"] == awaited) else {
        return;
    };
    view.scratch.remove(SIGN_IN_NEXT);
    if rights.manages && offers_sign_in(server) {
        let server = text_of(server, "name").to_owned();
        sign_in(view, server, cx);
    }
}

fn offers_sign_in(server: &Value) -> bool {
    server["signIn"] == "signed-out" && server["unavailable"].is_null()
}

fn sign_in(view: &SettingsView, server: String, cx: &mut Context<SettingsView>) {
    cx.emit(SettingsEvent::SignIn {
        machine: view.session.read(cx).key,
        server,
    });
}

fn gateway_off(words: &'static str, theme: &Theme, cx: &mut Context<SettingsView>) -> AnyElement {
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap_x_4()
        .gap_y_2()
        .px_4()
        .py(dp(10.))
        .child(
            div()
                .min_w_0()
                .text_xs()
                .line_height(dp(16.))
                .text_color(theme.muted_foreground)
                .child(words),
        )
        .child(
            widgets::outline_button("mcp-open-labs", None, t("Open Labs"), false, theme).on_click(
                cx.listener(|this, _, _, cx| {
                    this.navigate(Page::Labs, cx);
                    let title = crate::settings::title("mcp-gateway-beta");
                    crate::settings::jump::aim("mcp-gateway-beta", title);
                }),
            ),
        )
        .into_any_element()
}

/// The widths of the columns that are as wide as their widest cell.
struct Table {
    notes: Pixels,
    actions: Pixels,
}

impl Table {
    fn head(&self, manages: bool, theme: &Theme) -> AnyElement {
        head_row(theme)
            .child(
                div()
                    .flex_none()
                    .w(dp(NAMES))
                    .child(meaning(0xd218_6474_e9a3_4805, "Server")),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(meaning(0xe0f1_789c_4964_d62c, "Address or command")),
            )
            .child(div().flex_none().w(self.notes))
            .when(manages, |head| {
                head.child(div().flex_none().w(self.actions))
            })
            .into_any_element()
    }
}

fn head_row(theme: &Theme) -> gpui_kit::Div {
    div()
        .flex()
        .items_center()
        .gap(dp(GAP))
        .px_4()
        .py_2()
        .border_b_1()
        .border_color(theme.border.opacity(0.5))
        .text_xs()
        .line_height(dp(16.))
        .text_color(theme.muted_foreground.opacity(0.75))
}

fn body_row(id: SharedString, divided: bool, theme: &Theme) -> gpui_kit::Stateful<gpui_kit::Div> {
    let hover = theme.muted.opacity(0.25);
    div()
        .id(id)
        .flex()
        .items_center()
        .gap(dp(GAP))
        .min_h(dp(42.))
        .px_4()
        .py(dp(6.))
        .hover(move |style| style.bg(hover))
        .when(divided, |row| {
            row.border_t_1().border_color(theme.border.opacity(0.5))
        })
}

/// What the first button of a server's row says.
fn action_words(view: &SettingsView, server: &Value, note: Option<&Note>) -> Option<&'static str> {
    let name = text_of(server, "name");
    if server["signIn"] == "signed-in" {
        let leaving = view.scratch.contains_key(&leaving_key(name));
        return Some(if leaving {
            t("Signing out…")
        } else {
            t("Sign out")
        });
    }
    if group_of(server) == Group::NeedsSignIn {
        return Some(meaning(0xec21_b232_e0ea_cd4a, "Sign in"));
    }
    note.filter(|note| note.unreachable).map(|_| {
        if view.scratch.contains_key(CHECKING) {
            t("Checking…")
        } else {
            t("Check again")
        }
    })
}

fn leaving_key(server: &str) -> String {
    format!("tools-leaving-{server}")
}

fn action_width(
    servers: &[Value],
    notes: &[Option<Note>],
    view: &SettingsView,
    window: &Window,
) -> Pixels {
    let words = servers.iter().zip(notes);
    words
        .filter_map(|(server, note)| action_words(view, server, note.as_ref()))
        .map(|words| text_width(words, dp(14.), window) + dp(28.))
        .fold(px(0.), Pixels::max)
        + dp(28.)
}

struct Line<'a> {
    server: &'a Value,
    config: Option<&'a Value>,
    note: Option<Note>,
    divided: bool,
}

fn own_line(
    view: &mut SettingsView,
    table: &Table,
    line: Line<'_>,
    rights: &Rights,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let Line {
        server,
        config,
        note,
        divided,
    } = line;
    let name = text_of(server, "name").to_owned();
    let command = config.is_some_and(|config| config["transport"]["type"] == "stdio");
    let dimmed = server["unavailable"] == "turned-off";
    let icon_url = server["icon"].as_str();
    let title = title_of(&name, icon_url, command, dimmed, theme, window, cx);
    let locked = rights.locked(&format!("mcpServers.{name}"));
    let lock = locked.map(|locked| {
        div()
            .id(SharedString::from(format!("mcp-locked-{name}")))
            .flex_none()
            .child(icon("building", dp(14.), theme.muted_foreground))
            .tip(locked)
    });
    let actions = rights
        .manages
        .then(|| actions_of(view, server, config, note.as_ref(), rights, theme, cx));
    let badge = note.map(|note| {
        div()
            .id(SharedString::from(format!("mcp-note-{name}")))
            // The badge stands on the line of a taller text.
            .relative()
            .top(dp(2.))
            .flex()
            .flex_none()
            .w(table.notes)
            .items_center()
            .gap(dp(6.))
            .text_xs()
            .line_height(dp(20.))
            .text_color(theme.muted_foreground)
            .child(dot(note.tone.ink(theme)))
            .child(note.label)
            .tip(note.detail)
    });
    body_row(
        SharedString::from(format!("mcp-server-{name}")),
        divided,
        theme,
    )
    .child(
        div()
            .flex()
            .flex_none()
            .w(dp(NAMES))
            .items_center()
            .gap_2()
            .child(title)
            .children(lock),
    )
    .child(address(&name, text_of(server, "summary"), theme))
    .children(badge)
    .children(actions.map(|actions| {
        div()
            .flex()
            .flex_none()
            .w(table.actions)
            .items_center()
            .justify_end()
            .child(actions)
    }))
    .into_any_element()
}

fn dot(ink: Hsla) -> gpui_kit::Div {
    div().flex_none().size(dp(8.)).rounded_full().bg(ink)
}

/// `McpServerTitle`: the icon it advertises or its site's, else what kind it is.
fn title_of(
    name: &str,
    picture: Option<&str>,
    command: bool,
    dimmed: bool,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let picture = picture
        .and_then(Source::address)
        .and_then(|source| pictures::small(&source, dp(16.), theme, window, cx));
    let mark = picture.unwrap_or_else(|| {
        let glyph = if command { "terminal" } else { "globe" };
        icon(glyph, dp(16.), theme.muted_foreground).into_any_element()
    });
    let ink = if dimmed {
        theme.muted_foreground
    } else {
        theme.foreground
    };
    div()
        .flex()
        .min_w_0()
        .items_center()
        .gap_2()
        .child(
            div()
                .flex_none()
                .when(dimmed, |mark| mark.opacity(0.55))
                .child(mark),
        )
        .child(
            div()
                .id(SharedString::from(format!("mcp-title-{name}")))
                .min_w_0()
                .truncate()
                .text_sm()
                .line_height(dp(20.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(ink)
                .child(name.to_owned())
                .tip(name.to_owned()),
        )
        .into_any_element()
}

fn address(id: &str, summary: &str, theme: &Theme) -> AnyElement {
    div()
        .id(SharedString::from(format!("mcp-address-{id}")))
        .flex_1()
        .min_w_0()
        .truncate()
        .font_family(crate::prefs::mono_font())
        .text_xs()
        .line_height(dp(20.))
        .text_color(theme.muted_foreground)
        .child(summary.to_owned())
        .when(!summary.is_empty(), |line| {
            line.tip_code(summary.to_owned())
        })
        .into_any_element()
}

fn actions_of(
    view: &SettingsView,
    server: &Value,
    config: Option<&Value>,
    note: Option<&Note>,
    rights: &Rights,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let name = text_of(server, "name").to_owned();
    let words = action_words(view, server, note);
    let first = words.map(|words| {
        let id = SharedString::from(format!("mcp-action-{name}"));
        let signed_in = server["signIn"] == "signed-in";
        let needs = group_of(server) == Group::NeedsSignIn;
        if needs && offers_sign_in(server) {
            let server = name.clone();
            return wizard::primary_button(id, words, false, theme)
                .on_click(cx.listener(move |this, _, _, cx| sign_in(this, server.clone(), cx)))
                .into_any_element();
        }
        let busy = view.scratch.contains_key(&leaving_key(&name))
            || (!signed_in && view.scratch.contains_key(CHECKING));
        let off = busy || needs;
        let button = widgets::outline_button(id, None, words, false, theme);
        if off {
            return button.opacity(0.64).cursor_default().into_any_element();
        }
        let server = name.clone();
        button
            .on_click(cx.listener(move |this, _, _, cx| {
                if signed_in {
                    leave(this, server.clone(), cx);
                } else {
                    check(this, cx);
                }
            }))
            .into_any_element()
    });
    let more = config.map(|config| {
        let why_not = rights.of_setting(&format!("mcpServers.{name}"));
        more_menu(view, &name, server, config, why_not, theme, cx)
    });
    div()
        .flex()
        .items_center()
        .justify_end()
        .gap(dp(6.))
        .children(first)
        .child(more.unwrap_or_else(|| div().size(dp(28.)).into_any_element()))
        .into_any_element()
}

fn more_menu(
    view: &SettingsView,
    name: &str,
    server: &Value,
    config: &Value,
    why_not: (bool, Option<SharedString>),
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let menu = SharedString::from(format!("mcp-more-{name}"));
    let open = why_not.0 && why_not.1.is_none() && view.open_menu.as_ref() == Some(&menu);
    let hover = theme.accent;
    let trigger = div()
        .id(menu.clone())
        .map(|trigger| widgets::tabbed(trigger, theme))
        .flex()
        .flex_none()
        .size(dp(28.))
        .items_center()
        .justify_center()
        .rounded(crate::theme::radius())
        .cursor_pointer()
        .when(open, |trigger| trigger.bg(hover))
        .hover(move |style| style.bg(hover))
        .child(icon("ellipsis", dp(16.), theme.muted_foreground));
    let popup = open.then(|| {
        let (held, named) = (config.clone(), name.to_owned());
        let edit = crate::menu::item("mcp-edit", t("Edit"), theme).on_click(cx.listener(
            move |this, _, _, cx| {
                this.open_menu = None;
                mcp_server::open(this, &Mode::Edit(&named, &held), cx);
            },
        ));
        let named = name.to_owned();
        let http = config["transport"]["type"] == "http";
        let signed_in = server["signIn"] == "signed-in";
        let remove = crate::menu::danger_row("mcp-remove", theme)
            .child(t("Remove"))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.open_menu = None;
                remove(this, named.clone(), http, signed_in, cx);
                cx.notify();
            }));
        deferred(
            div().absolute().top(dp(32.)).right_0().child(
                crate::menu::surface(theme)
                    .id(SharedString::from(format!("{menu}-popup")))
                    .min_w(dp(128.))
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| this.pressed_outside(cx)))
                    .child(edit)
                    .child(remove),
            ),
        )
        .with_priority(1)
    });
    let why = SharedString::from(format!("{menu}-why"));
    let toggle = move |this: &mut SettingsView, cx: &mut Context<SettingsView>| {
        this.toggle_menu(menu.clone(), cx);
    };
    div()
        .relative()
        .flex_none()
        .child(guarded(why, trigger, why_not, toggle, cx))
        .children(popup)
        .into_any_element()
}

fn leave(view: &mut SettingsView, server: String, cx: &mut Context<SettingsView>) {
    let key = leaving_key(&server);
    view.scratch.insert(key.clone(), Value::Bool(true));
    let answer = call(view, "mcpGateway.signOut", json!({"server": server}), cx);
    cx.spawn(async move |this, cx| {
        let answer = answer.await;
        let _ = this.update(cx, |this, cx| {
            this.scratch.remove(&key);
            let toast = match answer {
                Ok(_) => {
                    check(this, cx);
                    Toast::new(Kind::Success, tr!("Signed out of {server}", server))
                }
                Err(failure) => {
                    Toast::new(Kind::Error, tr!("Couldn't sign out of {server}", server))
                        .description(failure.message)
                }
            };
            toast::show(toast, cx);
            cx.notify();
        });
    })
    .detach();
    cx.notify();
}

fn remove(
    view: &mut SettingsView,
    server: String,
    http: bool,
    signed_in: bool,
    cx: &mut Context<SettingsView>,
) {
    let title = tr!("Remove {server}?", server = server.clone());
    let about = if signed_in {
        t("Agents stop getting it from T3 Code, and T3 Code signs out of it.")
    } else {
        t("Agents stop getting it from T3 Code.")
    };
    let then = move |this: &mut SettingsView, cx: &mut Context<SettingsView>| {
        let removed = server.clone();
        let patch = json!({"mcpServers": {server.clone(): null}});
        // Any HTTP server is signed out of: another client may have signed it in meanwhile.
        write_server(this, &server, http, patch, cx, move |_, failure, cx| {
            let toast = match failure {
                None => Toast::new(Kind::Success, tr!("Removed {server}", server = removed)),
                Some(failure) => {
                    let title = tr!("Couldn't remove {server}", server = removed);
                    Toast::new(Kind::Error, title).description(failure)
                }
            };
            toast::show(toast, cx);
        });
    };
    view.confirm(title, about, then, cx);
}

/// `isAgentMcpServerInT3`: at the same address with the same variables, under the agent's name or
/// the one an import picks when that is taken.
fn is_added(server: &Value, configs: &Map<String, Value>) -> bool {
    let found = &server["transport"];
    let same_address = |saved: &Value| {
        found["type"] == saved["type"]
            && found["url"] == saved["url"]
            && found["command"] == saved["command"]
            && found["args"] == saved["args"]
    };
    let variables = |transport: &Value| -> Vec<Value> {
        let key = if transport["type"] == "stdio" {
            "env"
        } else {
            "headers"
        };
        transport[key].as_array().cloned().unwrap_or_default()
    };
    let same_variables = |saved: &Value| {
        let (theirs, ours) = (variables(found), variables(saved));
        theirs.len() == ours.len()
            && theirs.iter().all(|one| {
                ours.iter().any(|own| {
                    own["name"] == one["name"]
                        && (one["sensitive"] == true || own["value"] == one["value"])
                })
            })
    };
    let name = text_of(server, "name");
    found.is_object()
        && configs.iter().any(|(own, config)| {
            let saved = &config["transport"];
            mcp_server::is_suggested(name, own) && same_address(saved) && same_variables(saved)
        })
}

fn summary_of(transport: &Value) -> String {
    if transport["type"] == "http" {
        return text_of(transport, "url").to_owned();
    }
    let args = transport["args"].as_array().into_iter().flatten();
    std::iter::once(text_of(transport, "command"))
        .chain(args.filter_map(Value::as_str))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Where agents name a server: in short for the column, whole for its tip.
fn sources_of(server: &Value, whole: bool) -> String {
    let mut lines: Vec<String> = Vec::new();
    for source in server["sources"].as_array().into_iter().flatten() {
        let (agent, file) = (text_of(source, "agent"), text_of(source, "file"));
        let line = match (source["project"].as_str(), whole) {
            (None, false) => agent.to_owned(),
            (None, true) => format!("{agent} ({file})"),
            (Some(project), true) => format!("{agent} · {project} ({file})"),
            (Some(project), false) => {
                let folder = project.trim_end_matches(['/', '\\']);
                let folder = folder.rsplit(['/', '\\']).next().unwrap_or(folder);
                format!("{agent} · {folder}")
            }
        };
        if !lines.contains(&line) {
            lines.push(line);
        }
    }
    lines.join(if whole { "\n" } else { ", " })
}

/// The agents that name one of `servers`, once each, by driver.
fn agents_of<'a>(servers: impl Iterator<Item = &'a Value>) -> Vec<(String, String)> {
    let mut agents: Vec<(String, String)> = Vec::new();
    for source in servers.flat_map(|server| server["sources"].as_array().into_iter().flatten()) {
        let driver = text_of(source, "driver");
        if !agents.iter().any(|(known, _)| known == driver) {
            agents.push((driver.to_owned(), text_of(source, "agent").to_owned()));
        }
    }
    agents
}

fn found_section(
    view: &mut SettingsView,
    rights: &Rights,
    configs: &Map<String, Value>,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    const FILTER: &str = "tools-agent";
    let mut filter = None;
    let rows = match view.loaded(FOUND) {
        Some(Load::Ready(answer)) => {
            let all: Vec<Value> = answer["servers"].as_array().cloned().unwrap_or_default();
            let agents = agents_of(all.iter());
            let picked = view.scratch.get(FILTER).and_then(Value::as_str);
            let picked = picked.filter(|picked| agents.iter().any(|(driver, _)| driver == picked));
            let picked = picked.map(str::to_owned);
            if agents.len() > 1 {
                let mut choices = vec![Choice::new("all", t("All agents"))];
                choices.extend(agents.iter().map(|(driver, agent)| {
                    let own = driver.clone();
                    Choice {
                        mark: Some(Rc::new(move |_, theme| {
                            crate::ui::driver_icon(&own, dp(16.), theme)
                        })),
                        ..Choice::new(driver.clone(), agent.clone())
                    }
                }));
                filter = Some(view.select(
                    "agent-mcp-source",
                    &Value::from(picked.clone().unwrap_or_else(|| "all".into())),
                    choices,
                    160.,
                    theme,
                    cx,
                    |this, picked, cx| {
                        this.scratch.insert(FILTER.to_owned(), picked);
                        cx.notify();
                    },
                ));
            }
            found_rows(
                view,
                all,
                picked.as_deref(),
                rights,
                configs,
                theme,
                window,
                cx,
            )
        }
        Some(Load::Failed(failure)) => vec![
            Row::new(t("Couldn't read your agents' configs"))
                .description(failure.clone())
                .control(
                    again("agent-mcp-retry", theme).on_click(cx.listener(|this, _, _, cx| {
                        this.data.remove(FOUND);
                        this.load(FOUND, "tools.agentMcpServers", json!({}), cx);
                        cx.notify();
                    })),
                )
                .render(theme),
        ],
        _ => vec![waiting(
            "agent-mcp-reading",
            t("Reading your agents' configs…"),
            theme,
            cx,
        )],
    };
    widgets::section(
        "agent-mcp-servers",
        t("Found in your agents"),
        filter,
        Some(t("Servers from your agents' own configs. Adding one copies it to T3 Code without changing their files.").into()),
        widgets::group(rows, theme),
        theme,
    )
    .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn found_rows(
    view: &mut SettingsView,
    all: Vec<Value>,
    agent: Option<&str>,
    rights: &Rights,
    configs: &Map<String, Value>,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let settings = view.session.read(cx).server_settings.clone();
    let listed: Vec<String> = (settings["disabledAgentMcpServers"].as_array().into_iter())
        .flatten()
        .filter_map(|name| name.as_str().map(str::to_owned))
        .collect();
    // One T3 runs under that name itself is not the agent's.
    let of_t3 = |name: &str| {
        let overrides = settings["projectSettingsOverrides"].as_object();
        let mut overrides = overrides.into_iter().flat_map(Map::values);
        configs.contains_key(name)
            || overrides.any(|own| own["mcpServers"][name]["transport"].is_object())
    };
    let is_off = |name: &str| listed.iter().any(|off| off == name) && !of_t3(name);
    let mut servers: Vec<&Value> = (all.iter())
        .filter(|server| {
            let mut sources = server["sources"].as_array().into_iter().flatten();
            agent.is_none_or(|agent| sources.any(|source| source["driver"] == agent))
        })
        .collect();
    servers.sort_by_cached_key(|server| {
        let rank = match server["transport"].is_object() {
            false => 2,
            true => u8::from(is_added(server, configs)),
        };
        (rank, text_of(server, "name").to_lowercase())
    });
    // One turned off from a notice may come from a file T3 does not read, such as a plugin's.
    let unlisted: Vec<&String> = (listed.iter())
        .filter(|name| agent.is_none() && is_off(name))
        .filter(|name| !all.iter().any(|server| server["name"] == name.as_str()))
        .collect();
    if servers.is_empty() && unlisted.is_empty() {
        return vec![
            Row::new(t("No MCP servers found"))
                .description(t(
                    "None of Claude, Codex, Grok Build, Kiro, Antigravity or fx names one in its config.",
                ))
                .render(theme),
        ];
    }
    let states: Vec<State> = (servers.iter())
        .map(|server| {
            if is_off(text_of(server, "name")) {
                State::Off
            } else if is_added(server, configs) {
                State::Added
            } else if server["transport"].is_object() {
                State::New
            } else {
                State::Unsupported
            }
        })
        .collect();
    let widths = states.iter().chain(unlisted.iter().map(|_| &State::Off));
    let actions = widths
        .map(|state| state.width(window))
        .fold(px(0.), Pixels::max);
    // `minmax(9rem, 11.5rem)`.
    let from = dp(184.);
    let mut lines = vec![
        head_row(theme)
            .child(
                div()
                    .flex_none()
                    .w(dp(NAMES))
                    .child(meaning(0xd218_6474_e9a3_4805, "Server")),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(meaning(0xe0f1_789c_4964_d62c, "Address or command")),
            )
            .child(
                div()
                    .flex_none()
                    .w(from)
                    .child(meaning(0xe9f4_c03a_60bb_16e0, "From")),
            )
            .child(div().flex_none().w(actions))
            .into_any_element(),
    ];
    let quiet = |state: State| state != State::New;
    for (index, (server, state)) in servers.iter().zip(&states).enumerate() {
        let name = text_of(server, "name");
        let id = format!("found-{index}");
        let transport = &server["transport"];
        let command = transport["type"] == "stdio";
        let icon_url = server["icon"].as_str();
        let title = title_of(name, icon_url, command, quiet(*state), theme, window, cx);
        let where_ = if transport.is_object() {
            address(&id, &summary_of(transport), theme)
        } else {
            let sse = server["unsupported"] == "sse";
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_xs()
                .line_height(dp(20.))
                .text_color(theme.muted_foreground)
                .children(sse.then(|| t("SSE transport")))
                .into_any_element()
        };
        let marks = agents_of(std::iter::once(*server)).into_iter();
        let marks = marks.map(|(driver, _)| crate::ui::driver_icon(&driver, dp(14.), theme));
        let source = div()
            .id(SharedString::from(format!("{id}-from")))
            .flex()
            .flex_none()
            .w(from)
            .items_center()
            .gap(dp(6.))
            .text_xs()
            .line_height(dp(20.))
            .text_color(theme.muted_foreground)
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_1()
                    .when(quiet(*state), |marks| marks.opacity(0.6))
                    .children(marks),
            )
            .child(div().min_w_0().truncate().child(sources_of(server, false)))
            .tip(sources_of(server, true));
        let action = found_action(&id, server, *state, rights, configs, &listed, theme, cx);
        lines.push(
            body_row(SharedString::from(id), index > 0, theme)
                .child(div().flex_none().w(dp(NAMES)).child(title))
                .child(where_)
                .child(source)
                .child(end_cell(actions, action))
                .into_any_element(),
        );
    }
    for (index, name) in unlisted.iter().enumerate() {
        let id = format!("found-off-{index}");
        let server = json!({"name": name});
        let title = title_of(name, None, false, true, theme, window, cx);
        let action = found_action(
            &id,
            &server,
            State::Off,
            rights,
            configs,
            &listed,
            theme,
            cx,
        );
        lines.push(
            body_row(SharedString::from(id), servers.len() + index > 0, theme)
                .justify_between()
                .child(title)
                .child(end_cell(actions, action))
                .into_any_element(),
        );
    }
    vec![div().flex().flex_col().children(lines).into_any_element()]
}

fn end_cell(width: Pixels, content: AnyElement) -> gpui_kit::Div {
    div()
        .flex()
        .flex_none()
        .w(width)
        .items_center()
        .justify_end()
        .child(content)
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    Off,
    Added,
    Unsupported,
    New,
}

impl State {
    fn words(self) -> &'static str {
        match self {
            Self::Off => meaning(0x6e03_3e67_54f4_0bdd, "Turn on"),
            Self::Added => meaning(0x21e9_4917_129d_1ec8, "Added"),
            Self::Unsupported => meaning(0x3b7f_3569_2d96_0ae2, "Unsupported"),
            Self::New => meaning(0x954a_6cf2_ca4a_8afd, "Add"),
        }
    }

    fn width(self, window: &Window) -> Pixels {
        match self {
            Self::Off | Self::New => text_width(self.words(), dp(14.), window) + dp(28.),
            Self::Added => text_width(self.words(), dp(12.), window) + dp(20.),
            Self::Unsupported => text_width(self.words(), dp(12.), window) + dp(16.),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn found_action(
    id: &str,
    server: &Value,
    state: State,
    rights: &Rights,
    configs: &Map<String, Value>,
    listed: &[String],
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let name = text_of(server, "name").to_owned();
    let said = |id: String| {
        div()
            .id(SharedString::from(id))
            .flex()
            .items_center()
            .text_xs()
            .line_height(dp(20.))
            .text_color(theme.muted_foreground)
    };
    let key = SharedString::from(format!("{id}-action"));
    let why = SharedString::from(format!("{id}-why"));
    match state {
        State::Added => said(format!("{id}-said"))
            .gap_1()
            .child(icon("check", dp(14.), theme.muted_foreground))
            .child(state.words())
            .tip(t("Already in T3 Code."))
            .into_any_element(),
        State::Unsupported => said(format!("{id}-said"))
            .gap(dp(6.))
            .child(dot(theme.warning))
            .child(state.words())
            .tip(t("Uses SSE, which T3 Code doesn't support."))
            .into_any_element(),
        State::Off => {
            let button = widgets::outline_button(key, None, state.words(), false, theme);
            let left: Vec<String> = listed.iter().filter(|off| **off != name).cloned().collect();
            let why_not = (rights.edits, rights.refused.map(SharedString::from));
            let turn_on = move |this: &mut SettingsView, cx: &mut Context<SettingsView>| {
                this.update_machines(json!({"disabledAgentMcpServers": left}), cx);
            };
            guarded(why, button, why_not, turn_on, cx)
        }
        State::New => {
            let button = widgets::outline_button(key, None, state.words(), false, theme);
            let (server, taken) = (server.clone(), configs.clone());
            let import = move |this: &mut SettingsView, cx: &mut Context<SettingsView>| {
                let name = mcp_server::suggested(text_of(&server, "name"), &taken);
                mcp_server::open(this, &Mode::Import(&name, &server), cx);
            };
            guarded(why, button, rights.of_setting("mcpServers"), import, cx)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_agents_server_is_known_by_address_and_variables() {
        let server = json!({"name": "Docs", "transport": {
            "type": "http", "url": "https://docs.example",
            "headers": [{"name": "Authorization", "value": "", "sensitive": true}],
        }});
        let saved = |name: &str, url: &str, header: &str| {
            let config = json!({"transport": {
                "type": "http", "url": url,
                "headers": [{"name": header, "value": "x", "sensitive": true}],
            }});
            Map::from_iter([(name.to_owned(), config)])
        };
        assert!(is_added(
            &server,
            &saved("docs", "https://docs.example", "Authorization")
        ));
        assert!(is_added(
            &server,
            &saved("docs-2", "https://docs.example", "Authorization")
        ));
        assert!(!is_added(
            &server,
            &saved("other", "https://docs.example", "Authorization")
        ));
        assert!(!is_added(
            &server,
            &saved("docs", "https://other.example", "Authorization")
        ));
        assert!(!is_added(
            &server,
            &saved("docs", "https://docs.example", "X-Key")
        ));
    }

    #[test]
    fn the_gateway_being_off_is_said_for_the_sign_ins_it_stops() {
        let answer = |enabled: bool, states: &[&str]| {
            let servers: Vec<Value> = states
                .iter()
                .map(|state| json!({"signIn": state, "unavailable": "labs-off"}))
                .collect();
            json!({"enabled": enabled, "servers": servers})
        };
        assert!(off_notice(&answer(true, &["signed-in"])).is_none());
        assert!(off_notice(&answer(false, &["no-sign-in"])).is_none());
        let both = off_notice(&answer(false, &["signed-in", "signed-out"]));
        assert_ne!(both, off_notice(&answer(false, &["signed-in"])));
        assert_ne!(both, off_notice(&answer(false, &["signed-out"])));
    }
}
