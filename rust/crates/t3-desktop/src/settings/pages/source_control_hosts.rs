//! What a source control provider's row expands to: its saved tokens
//! (`SourceControlTokenSettings`) and CLI logins (`SourceControlAccountSettings`), or the fields
//! its definition declares (`SourceControlHostSettings`).

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px,
};
use serde_json::{Map, Value, json};

use super::Choice;
use super::dialogs::{self, put, text};
use super::source_control::redact;
use crate::i18n::t;
use crate::prefs::dp;
use crate::settings::widgets;
use crate::settings::{SettingsView, pages::wizard};
use crate::theme::Theme;
use crate::ui::icon;

const SAVING: &str = "source-control-saving";
/// Stands for "follow the CLI's active login"; logins never contain spaces.
const ACTIVE_ACCOUNT: &str = "active cli account";

/// `SourceControlHostCredentials` of the hosts that keep tokens and logins per hostname.
struct Credentials {
    kind: &'static str,
    label: &'static str,
    cli: &'static str,
    cli_label: &'static str,
    login: &'static str,
    variable: &'static str,
    access: &'static str,
    host: &'static str,
    new_token: &'static str,
}

const CREDENTIALS: [Credentials; 2] = [
    Credentials {
        kind: "github",
        label: "GitHub",
        cli: "gh",
        cli_label: "GitHub CLI",
        login: "gh auth login",
        variable: "GH_TOKEN",
        access: "read and write access to pull requests and contents",
        host: "github.com",
        new_token: "settings/personal-access-tokens/new",
    },
    Credentials {
        kind: "tanstack-source",
        label: "TanStack Source",
        cli: "src",
        cli_label: "TanStack Source CLI",
        login: "src auth login --web",
        variable: "SRC_TOKEN",
        access: "read and write access to repositories, issues and pull requests",
        host: "source.tanstack.com",
        new_token: "settings/tokens",
    },
];

/// The settings the other hosts declare, as `ProviderSettingsForm` fields.
fn fields(kind: &str) -> Vec<Value> {
    match kind {
        "bitbucket" => vec![
            json!({
                "key": "accessToken",
                "label": "Access token",
                "control": "password",
                "description": "Scoped to one repository, project, or workspace. Create it in that item's Bitbucket settings.",
            }),
            json!({
                "key": "email",
                "label": "Atlassian account email",
                "placeholder": "you@example.com",
                "description": "With an API token instead of an access token.",
            }),
            json!({
                "key": "apiToken",
                "label": "API token",
                "control": "password",
                "description": "Reaches every repository your Atlassian account can. Give it read and write access to repositories and pull requests, plus read:user:bitbucket and read:workspace:bitbucket.",
            }),
        ],
        "gitcafe" => vec![json!({
            "key": "token",
            "label": "Token",
            "control": "password",
            "description": "A git.cafe token, used before CAFE_TOKEN and the cafe login, so GitCafe works without the CLI signed in.",
        })],
        _ => Vec::new(),
    }
}

/// The provider has settings of its own, so its row expands.
pub fn expands(kind: &str) -> bool {
    CREDENTIALS.iter().any(|host| host.kind == kind) || !fields(kind).is_empty()
}

fn saved(view: &SettingsView, kind: &str, cx: &gpui_kit::App) -> Value {
    view.session.read(cx).server_settings["sourceControlHosts"][kind].clone()
}

/// Saves a host's fields, then scans again: the server's answer decides what the row says.
fn save(
    view: &mut SettingsView,
    kind: &str,
    fields: Value,
    done: impl FnOnce(&mut SettingsView) + 'static,
    cx: &mut Context<SettingsView>,
) {
    if view.scratch.contains_key(SAVING) {
        return;
    }
    put(view, SAVING, true);
    let session = view.session.clone();
    crate::session::request(
        &session,
        "server.updateSettings",
        json!({ "patch": { "sourceControlHosts": { kind: fields } } }),
        cx,
        move |view, result, cx| {
            view.scratch.remove(SAVING);
            match result {
                Ok(_) => {
                    done(view);
                    view.reload(
                        "source-control",
                        "server.discoverSourceControl",
                        json!({}),
                        cx,
                    );
                }
                Err(error) => crate::toast::show(
                    crate::toast::Toast::new(crate::toast::Kind::Error, t("Setting not saved"))
                        .description(error),
                    cx,
                ),
            }
            cx.notify();
        },
    );
    cx.notify();
}

/// A piece of a paragraph that mixes prose with commands and a link.
pub enum Piece {
    Text(String),
    Code(String),
    Link(&'static str, String),
}

/// A message whose marked parts are code.
fn coded(pieces: Vec<crate::i18n::Piece>) -> Vec<Piece> {
    pieces
        .into_iter()
        .map(|piece| match piece.mark {
            Some(_) => Piece::Code(piece.text),
            None => Piece::Text(piece.text),
        })
        .collect()
}

/// Wraps like prose, a word at a time.
pub fn flow(id: &str, pieces: Vec<Piece>, theme: &Theme) -> gpui_kit::Div {
    let mut words: Vec<AnyElement> = Vec::new();
    for (index, piece) in pieces.into_iter().enumerate() {
        match piece {
            Piece::Text(text) => words.extend(
                text.split_inclusive(' ')
                    .map(|word| div().child(word.to_owned()).into_any_element()),
            ),
            Piece::Code(code) => words.push(
                div()
                    .px_1()
                    .py(px(1.))
                    .rounded(dp(4.))
                    .bg(theme.muted)
                    .font_family(crate::prefs::mono_font())
                    .text_size(dp(11.))
                    .line_height(dp(15.))
                    .child(code)
                    .into_any_element(),
            ),
            Piece::Link(label, url) => words.push(
                div()
                    .id(SharedString::from(format!("{id}-link-{index}")))
                    .flex()
                    .items_center()
                    .gap_1()
                    .cursor_pointer()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.foreground)
                    .hover(Styled::underline)
                    .child(label)
                    .child(icon("external-link", dp(12.), theme.foreground))
                    .on_click(move |_, _, cx| cx.open_url(&url))
                    .into_any_element(),
            ),
        }
    }
    div().flex().flex_wrap().items_center().children(words)
}

pub fn render(
    view: &mut SettingsView,
    item: &Value,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let kind = item["kind"].as_str().unwrap_or_default();
    let Some(host) = CREDENTIALS.iter().find(|host| host.kind == kind) else {
        return declared(view, kind, theme, window, cx);
    };
    let tokens = tokens(view, host, theme, window, cx);
    let accounts = (item["status"] == "available")
        .then(|| accounts(view, host, &item["auth"]["accounts"], theme, cx));
    div()
        .flex()
        .flex_col()
        .gap_6()
        .child(tokens)
        .children(accounts)
        .into_any_element()
}

/// `SourceControlHostSettings`: each field saves as it is left.
fn declared(
    view: &mut SettingsView,
    kind: &str,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let current = saved(view, kind, cx);
    let filled = |value: &Value| !value.is_null() && value.as_str() != Some("");
    let rows: Vec<AnyElement> = fields(kind)
        .iter()
        .map(|field| {
            let (kind, before) = (kind.to_owned(), current.clone());
            super::providers::field_row(
                view,
                &format!("source-control-{kind}"),
                &current,
                field,
                false,
                move |view, next, cx| {
                    let keys = |value: &Value| value.as_object().cloned().unwrap_or_default();
                    let (before, next) = (keys(&before), keys(&next));
                    let mut patch: Map<String, Value> = next
                        .iter()
                        .filter(|(key, value)| before.get(*key) != Some(value))
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect();
                    patch.extend(
                        before
                            .keys()
                            .filter(|key| !next.contains_key(*key))
                            .map(|key| (key.clone(), Value::from(""))),
                    );
                    if !patch.is_empty() {
                        save(view, &kind, Value::Object(patch), |_| {}, cx);
                    }
                },
                theme,
                window,
                cx,
            )
        })
        .collect();
    let cleared: Option<Map<String, Value>> = current
        .as_object()
        .filter(|fields| fields.values().any(filled))
        .map(|fields| {
            fields
                .keys()
                .map(|key| (key.clone(), Value::from("")))
                .collect()
        });
    let kind = kind.to_owned();
    div()
        .flex()
        .flex_col()
        .children(rows)
        .children(cleared.map(|cleared| {
            div().flex().justify_end().pt_2().child(
                widgets::outline_button(
                    SharedString::from(format!("source-control-{kind}-remove")),
                    None,
                    t("Remove"),
                    true,
                    theme,
                )
                .on_click(cx.listener(move |view, _, _, cx| {
                    save(view, &kind, Value::Object(cleared.clone()), |_| {}, cx);
                })),
            )
        }))
        .into_any_element()
}

fn has_token(token: &Value) -> bool {
    token
        .as_str()
        .map_or(token.is_object(), |text| !text.is_empty())
}

fn tokens(
    view: &mut SettingsView,
    host: &'static Credentials,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let kind = host.kind;
    let host_key = format!("dialog-sc-{kind}-host");
    let token_key = format!("dialog-sc-{kind}-token");
    if !view.scratch.contains_key(&host_key) {
        put(view, &host_key, host.host);
    }
    let typed = text(view, &host_key).trim().to_lowercase();
    let draft = text(view, &token_key).trim().to_owned();
    let tokens = saved(view, kind, cx)["tokens"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    let configured = tokens.get(&typed).is_some_and(has_token);
    let hosts: Vec<&str> = tokens
        .iter()
        .filter(|(_, token)| has_token(token))
        .map(|(host, _)| host.as_str())
        .collect();
    let summary = if hosts.is_empty() {
        tr!(
            "No token saved; the server uses {envVar} or the {cliName} login.",
            envVar = host.variable,
            cliName = host.cli
        )
    } else {
        tr!("Saved for {hosts}.", hosts = hosts.join(", "))
    };
    let busy = view.scratch.contains_key(SAVING);
    let link_host = if typed.is_empty() { host.host } else { &typed };
    let sentence = tr_pieces!(
        "A token saved here is used before {} and the {} login, so {} works without the {}. Give it {}.",
        _ = host.variable,
        _ = host.cli,
        _ = host.label,
        _ = host.cli_label,
        _ = t(host.access)
    );
    let mut pieces = coded(sentence);
    pieces.push(Piece::Text(" ".into()));
    pieces.push(Piece::Link(
        t("Create a token"),
        format!("https://{link_host}/{}", host.new_token),
    ));
    let intro = flow(&format!("{kind}-token"), pieces, theme);
    let set = {
        // Other tokens' redaction markers keep their values, so the whole map goes back.
        let (tokens, token_key) = (tokens.clone(), token_key.clone());
        move |view: &mut SettingsView, token: String, cx: &mut Context<SettingsView>| {
            let target = typed.clone();
            if target.is_empty() {
                return;
            }
            let mut tokens = tokens.clone();
            tokens.insert(target, Value::from(token));
            let token_key = token_key.clone();
            save(
                view,
                kind,
                json!({ "tokens": tokens }),
                move |view| {
                    view.scratch.remove(&token_key);
                    view.inputs.remove(&token_key);
                },
                cx,
            );
        }
    };
    let host_field =
        dialogs::small_input(view, &host_key, host.host, false, busy, theme, window, cx);
    let placeholder = if configured {
        t("Stored secret, enter a new value to replace")
    } else {
        t("Not set")
    };
    // The placeholder follows the host typed beside it.
    if let Some(input) = view.inputs.get(&token_key).cloned() {
        input.update(cx, |input, cx| {
            input.set_placeholder(placeholder, window, cx);
        });
    }
    let token_field =
        dialogs::small_input(view, &token_key, placeholder, true, busy, theme, window, cx);
    let ready = !draft.is_empty() && !busy && !text(view, &host_key).trim().is_empty();
    let remove = set.clone();
    div()
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .max_w(dp(672.))
                .text_xs()
                .line_height(dp(19.5))
                .text_color(theme.muted_foreground)
                .child(intro),
        )
        .child(
            div()
                .flex()
                .gap_3()
                .child(div().w(dp(192.)).flex_none().child(dialogs::labeled(
                    t("Host"),
                    host_field,
                    theme,
                )))
                .child(div().flex_1().min_w_0().child(dialogs::labeled(
                    t("Token"),
                    token_field,
                    theme,
                ))),
        )
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .text_xs()
                        .line_height(dp(16.))
                        .text_color(theme.muted_foreground)
                        .child(summary),
                )
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .gap_2()
                        .when(configured, |row| {
                            row.child(
                                widgets::outline_button(
                                    SharedString::from(format!("{kind}-token-remove")),
                                    None,
                                    t("Remove"),
                                    true,
                                    theme,
                                )
                                .when(busy, |button| button.opacity(0.64))
                                .on_click(cx.listener(
                                    move |view, _, _, cx| {
                                        remove(view, String::new(), cx);
                                    },
                                )),
                            )
                        })
                        .child(
                            wizard::primary_button(
                                format!("{kind}-token-save"),
                                t("Save"),
                                !ready,
                                theme,
                            )
                            .h(dp(24.))
                            .px(dp(8.))
                            .text_xs()
                            .line_height(dp(16.))
                            .when(ready, |button| {
                                button.on_click(cx.listener(move |view, _, _, cx| {
                                    set(view, draft.clone(), cx);
                                }))
                            }),
                        ),
                ),
        )
        .into_any_element()
}

/// One host's logins (`groupHostAccounts`).
#[derive(Debug, PartialEq)]
struct Logins {
    host: String,
    active: Option<String>,
    selectable: Vec<String>,
    broken: Vec<(String, Option<String>)>,
    variable: Option<String>,
}

fn logins(accounts: &Value) -> Vec<Logins> {
    let accounts = accounts.as_array().map_or(&[][..], Vec::as_slice);
    let mut hosts: Vec<&str> = Vec::new();
    for host in accounts.iter().filter_map(|entry| entry["host"].as_str()) {
        if !hosts.contains(&host) {
            hosts.push(host);
        }
    }
    let name = |entry: &Value| entry["account"].as_str().unwrap_or_default().to_owned();
    hosts
        .into_iter()
        .map(|host| {
            let entries = || accounts.iter().filter(move |entry| entry["host"] == host);
            let stored = || entries().filter(|entry| entry["environmentVariable"].is_null());
            let usable = || stored().filter(|entry| entry["authenticated"] == true);
            Logins {
                host: host.to_owned(),
                active: usable()
                    .find(|entry| entry["active"] == true)
                    .or_else(|| usable().next())
                    .map(name),
                selectable: usable().map(name).collect(),
                broken: stored()
                    .filter(|entry| entry["authenticated"] != true)
                    .map(|entry| (name(entry), entry["error"].as_str().map(str::to_owned)))
                    .collect(),
                variable: entries()
                    .find_map(|entry| entry["environmentVariable"].as_str())
                    .map(str::to_owned),
            }
        })
        .collect()
}

/// What changes about a host's saved choice.
#[derive(Clone)]
enum Change {
    Enabled(bool),
    /// `None` follows the active login.
    Account(Option<String>),
}

/// `nextHostAccountChoices`: a host left on with no pinned login keeps no entry.
fn next_choices(current: &Map<String, Value>, host: &str, change: Change) -> Map<String, Value> {
    let previous = &current.get(host).cloned().unwrap_or_default();
    let (mut enabled, mut account) = (
        previous["enabled"].as_bool().unwrap_or(true),
        previous["account"].as_str().map(str::to_owned),
    );
    match change {
        Change::Enabled(next) => enabled = next,
        Change::Account(next) => account = next,
    }
    let mut choices = current.clone();
    match account {
        None if enabled => {
            choices.remove(host);
        }
        account => {
            let mut choice = json!({ "enabled": enabled });
            if let Some(account) = account {
                choice["account"] = account.into();
            }
            choices.insert(host.to_owned(), choice);
        }
    }
    choices
}

fn accounts(
    view: &mut SettingsView,
    host: &'static Credentials,
    accounts: &Value,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let kind = host.kind;
    let muted = theme.muted_foreground;
    let groups = logins(accounts);
    let prose = || div().text_xs().line_height(dp(16.)).text_color(muted);
    if groups.is_empty() {
        return prose()
            .child(flow(
                "login",
                coded(tr_pieces!(
                    "Sign in with {} on the server host, then rescan to choose accounts here.",
                    _ = host.login
                )),
                theme,
            ))
            .into_any_element();
    }
    let choices = saved(view, kind, cx)["hosts"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    let busy = view.scratch.contains_key(SAVING);
    let reveal = format!("logins-{kind}");
    let revealed = view.unfolded.contains(&reveal);
    let shown = move |account: &str| {
        if revealed {
            account.to_owned()
        } else {
            redact(account)
        }
    };
    let set = {
        let choices = choices.clone();
        move |view: &mut SettingsView,
              host: &str,
              change: Change,
              cx: &mut Context<SettingsView>| {
            let hosts = next_choices(&choices, host, change);
            save(view, kind, json!({ "hosts": hosts }), |_| {}, cx);
        }
    };
    let toggle = {
        let reveal = reveal.clone();
        cx.listener(move |view, _: &gpui_kit::ClickEvent, _, cx| view.toggle_fold(&reveal, cx))
    };
    let intro = div()
        .flex()
        .items_center()
        .justify_between()
        .gap_3()
        .child(
            div()
                .max_w(dp(672.))
                .text_xs()
                .line_height(dp(19.5))
                .text_color(muted)
                .child(flow(
                    "logins",
                    coded(tr_pieces!(
                        "Choose which {} login each {} host uses, or turn a host off.",
                        _ = host.cli,
                        _ = host.label
                    )),
                    theme,
                )),
        )
        .child(
            widgets::ghost_button(
                SharedString::from(reveal.clone()),
                Some(if revealed { "eye-off" } else { "eye" }),
                None,
                24.,
                theme,
            )
            .on_click(toggle),
        );
    let mut body = div().flex().flex_col().gap_4().child(intro);
    for group in groups {
        let choice = choices.get(&group.host).cloned().unwrap_or_default();
        let enabled = choice["enabled"].as_bool().unwrap_or(true);
        let pinned = choice["account"].as_str();
        let stale = pinned.is_some_and(|account| !group.selectable.iter().any(|a| a == account));
        let line = || div().flex().items_center().justify_between().gap_3();
        let host_name = group.host.clone();
        let mut block = div().flex().flex_col().gap_2().child(
            line()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .gap(dp(2.))
                        .child(
                            div()
                                .text_xs()
                                .line_height(dp(16.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.foreground)
                                .child(group.host.clone()),
                        )
                        .when(group.selectable.len() == 1, |names| {
                            let reveal = reveal.clone();
                            names.child(
                                prose()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child(t("Signed in as"))
                                    .child(
                                        div()
                                            .id(SharedString::from(format!(
                                                "login-{kind}-{}",
                                                group.host
                                            )))
                                            .cursor_pointer()
                                            .font_family(crate::prefs::mono_font())
                                            .text_size(dp(11.))
                                            .child(shown(&group.selectable[0]))
                                            .on_click(cx.listener(move |view, _, _, cx| {
                                                view.toggle_fold(&reveal, cx);
                                            })),
                                    ),
                            )
                        }),
                )
                .child({
                    let (set, host) = (set.clone(), group.host.clone());
                    widgets::switch(
                        SharedString::from(format!("use-{kind}-{}", group.host)),
                        enabled,
                        busy,
                        theme,
                    )
                    .when(!busy, |switch| {
                        switch.on_click(cx.listener(move |view, _, _, cx| {
                            set(view, &host, Change::Enabled(!enabled), cx);
                        }))
                    })
                }),
        );
        if group.selectable.len() > 1 {
            let active = match &group.active {
                Some(account) => tr!("Active {} account ({})", _ = host.cli, _ = shown(account)),
                None => tr!("Active {} account", _ = host.cli),
            };
            let mut options = vec![Choice::new(ACTIVE_ACCOUNT, active)];
            options.extend(
                group
                    .selectable
                    .iter()
                    .map(|account| Choice::new(account.clone(), shown(account))),
            );
            let current = pinned.filter(|_| !stale).unwrap_or(ACTIVE_ACCOUNT);
            let (set, host) = (set.clone(), group.host.clone());
            block = block.child(
                line().child(prose().child(t("Account"))).child(
                    div()
                        .when(busy || !enabled, |field| field.opacity(0.64))
                        .child(view.select(
                            &format!("account-{kind}-{}", group.host),
                            &Value::from(current),
                            options,
                            256.,
                            theme,
                            cx,
                            move |view, value, cx| {
                                if !enabled {
                                    return;
                                }
                                let account = value
                                    .as_str()
                                    .filter(|account| *account != ACTIVE_ACCOUNT)
                                    .map(str::to_owned);
                                set(view, &host, Change::Account(account), cx);
                            },
                        )),
                ),
            );
        }
        if stale {
            let set = set.clone();
            block = block.child(
                line()
                    .child(prose().text_color(theme.warning).child(tr!(
                        "The chosen login is no longer signed in, so the active {} login is used.",
                        _ = host.cli
                    )))
                    .child(
                        widgets::outline_button(
                            SharedString::from(format!("active-{kind}-{host_name}")),
                            None,
                            t("Use active login"),
                            true,
                            theme,
                        )
                        .on_click(cx.listener(move |view, _, _, cx| {
                            set(view, &host_name, Change::Account(None), cx);
                        })),
                    ),
            );
        }
        block = block.children(group.broken.iter().map(|(account, error)| {
            prose()
                .text_color(widgets::fade(muted, 0.7))
                .child(match error {
                    Some(reason) => tr!("{} can't be used: {}", _ = shown(account), _ = reason),
                    None => tr!(
                        "{} can't be used: {} reports this login as invalid.",
                        _ = shown(account),
                        _ = host.cli
                    ),
                })
        }));
        block = block.children(group.variable.as_ref().map(|variable| {
            prose().text_color(theme.warning).child(tr!("{} is set on the server, so it overrides the account chosen here until it is unset.", _ = variable))
        }));
        body = body.child(block);
    }
    body.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_without_a_choice_keeps_no_entry() {
        let empty = Map::new();
        let off = next_choices(&empty, "github.com", Change::Enabled(false));
        assert_eq!(off["github.com"], json!({ "enabled": false }));
        let pinned = next_choices(&off, "github.com", Change::Account(Some("me".into())));
        assert_eq!(
            pinned["github.com"],
            json!({ "enabled": false, "account": "me" })
        );
        let on = next_choices(&pinned, "github.com", Change::Enabled(true));
        assert!(next_choices(&on, "github.com", Change::Account(None)).is_empty());
    }

    #[test]
    fn logins_group_by_host() {
        let groups = logins(&json!([
            { "host": "github.com", "account": "a", "active": false, "authenticated": true },
            { "host": "github.com", "account": "b", "active": true, "authenticated": true },
            { "host": "ghe.test", "account": "c", "active": true, "authenticated": false, "error": "expired" },
            { "host": "ghe.test", "account": "d", "authenticated": true, "environmentVariable": "GH_TOKEN" },
        ]));
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].active.as_deref(), Some("b"));
        assert_eq!(groups[0].selectable, ["a", "b"]);
        assert_eq!(groups[1].active, None);
        assert_eq!(
            groups[1].broken,
            [("c".to_owned(), Some("expired".to_owned()))]
        );
        assert_eq!(groups[1].variable.as_deref(), Some("GH_TOKEN"));
    }
}
