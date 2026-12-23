//! `IssueTrackerSettings`: connecting Linear and Jira with a credential, and choosing which of
//! their teams or projects each project's issues come from.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, deferred, div,
};
use serde_json::{Map, Value, json};

use super::dialogs::{self, put, text};
use super::source_control::status_mark;
use super::source_control_hosts::{Piece, flow};
use crate::i18n::t;
use crate::prefs::dp;
use crate::settings::widgets::{self, Row};
use crate::settings::{Load, SettingsView};
use crate::theme::Theme;
use crate::ui::Tipped as _;
use crate::ui::icon;

const LIST: &str = "issue-trackers";
const BUSY: &str = "issue-tracker-busy";
/// `MAX_ISSUE_TRACKER_ADDITIONAL_SCOPES`.
const MAX_ADDITIONAL_SCOPES: usize = 250;

fn str_of<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

/// Every project's binding, whichever account it was made with (`issueTrackerBindings`).
fn bindings(list: &Value) -> Map<String, Value> {
    let mut all = Map::new();
    for key in ["bindings", "accountBindings"] {
        all.extend(list[key].as_object().cloned().unwrap_or_default());
    }
    all
}

/// The binding reads through this account of the tracker.
fn is_for(binding: &Value, tracker: &Value) -> bool {
    binding["tracker"] == tracker["tracker"] && binding["accountId"] == tracker["accountId"]
}

fn bound(binding: Option<&Value>, tracker: &Value) -> Vec<String> {
    let Some(binding) = binding.filter(|binding| is_for(binding, tracker)) else {
        return Vec::new();
    };
    binding["scope"]
        .as_str()
        .into_iter()
        .chain(
            binding["additionalScopes"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str),
        )
        .map(str::to_owned)
        .collect()
}

/// `issueTrackerSummary`.
fn summary(tracker: &Value, bindings: &Map<String, Value>) -> String {
    if tracker["connected"] != true {
        let credential: Vec<String> = str_of(&tracker["credential"], "label")
            .split(' ')
            .map(|word| {
                if word == word.to_uppercase() {
                    word.to_owned()
                } else {
                    word.to_lowercase()
                }
            })
            .collect();
        return match credential.join(" ").as_str() {
            "personal API key" => {
                t("Not connected. Add your personal API key to list its issues.").to_owned()
            }
            "API token" => t("Not connected. Add your API token to list its issues.").to_owned(),
            other => format!("Not connected. Add your {other} to list its issues."),
        };
    }
    let Some(account) = tracker["account"].as_str() else {
        return tracker["detail"]
            .as_str()
            .unwrap_or(t("The saved credential was rejected."))
            .to_owned();
    };
    match bindings.values().filter(|b| is_for(b, tracker)).count() {
        0 => match (str_of(tracker, "displayName"), str_of(tracker, "scopeNoun")) {
            ("Linear", "team") => tr!(
                "Connected as {account} · no projects linked yet. Link one to a Linear team to list its issues.",
                account
            ),
            ("Jira", "project") => tr!(
                "Connected as {account} · no projects linked yet. Link one to a Jira project to list its issues.",
                account
            ),
            (name, noun) => format!(
                "Connected as {account} · no projects linked yet. Link one to a {name} {noun} to list its issues."
            ),
        },
        count => tr!(
            "Connected as {account} · {count} projects linked",
            account,
            count
        ),
    }
}

/// The section's rows; none when the server knows no tracker.
pub fn rows(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let list = match view.loaded(LIST) {
        Some(Load::Ready(list)) => list.clone(),
        Some(Load::Failed(error)) => {
            return vec![
                Row::new(t("Could not load issue trackers"))
                    .description(error.clone())
                    .control(
                        widgets::outline_button(
                            "issue-trackers-retry",
                            None,
                            t("Retry"),
                            true,
                            theme,
                        )
                        .on_click(cx.listener(|view, _, _, cx| reload(view, cx))),
                    )
                    .render(theme),
            ];
        }
        _ => {
            return vec![
                div()
                    .px_4()
                    .py_3()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("Loading issue trackers…")
                    .into_any_element(),
            ];
        }
    };
    let bindings = bindings(&list);
    let accounts = list["accounts"].as_array().cloned().unwrap_or_default();
    let can_add = view.capability("issueTrackerAccounts", cx);
    let mut rows = Vec::new();
    for tracker in list["trackers"].as_array().into_iter().flatten() {
        let added: Vec<&Value> = accounts
            .iter()
            .filter(|account| account["tracker"] == tracker["tracker"])
            .collect();
        // Another account is added from the first one's row.
        let can_add = can_add && (tracker["connected"] == true || !added.is_empty());
        for account in std::iter::once(tracker).chain(added) {
            let first = account["accountId"].is_null();
            rows.push(row(
                view,
                account,
                &bindings,
                can_add && first,
                theme,
                window,
                cx,
            ));
        }
    }
    rows
}

fn reload(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    view.reload(LIST, "issueTrackers.list", json!({}), cx);
}

fn row(
    view: &mut SettingsView,
    tracker: &Value,
    bindings: &Map<String, Value>,
    can_add: bool,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let id = format!(
        "tracker-{}-{}",
        str_of(tracker, "tracker"),
        str_of(tracker, "accountId")
    );
    let connected = tracker["connected"] == true;
    let usable = connected && tracker["account"].is_string();
    let open = view.unfolded.contains(&id);
    let hover = theme.muted.opacity(0.2);
    let fold = id.clone();
    let head = div()
        .flex()
        .items_center()
        .justify_between()
        .gap_3()
        .px_4()
        .py_3()
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(status_mark(
                            crate::ui::host_mark(
                                str_of(tracker, "tracker"),
                                dp(18.),
                                widgets::fade(theme.foreground, 0.8),
                            ),
                            usable.then_some(crate::device_setup::success()),
                            theme,
                        ))
                        .child(
                            div()
                                .text_sm()
                                .line_height(dp(20.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.foreground)
                                .child(str_of(tracker, "displayName").to_owned()),
                        )
                        .children(tracker["workspace"].as_str().map(|workspace| {
                            div()
                                .min_w_0()
                                .truncate()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(workspace.to_owned())
                        }))
                        .when(connected && !usable, |title| {
                            title.child(
                                widgets::badge(
                                    t("Credential rejected"),
                                    theme.error_foreground,
                                    theme.destructive.opacity(if theme.is_dark() {
                                        0.16
                                    } else {
                                        0.08
                                    }),
                                )
                                .h(dp(16.))
                                .px_1()
                                .text_size(dp(10.)),
                            )
                        }),
                )
                .child(
                    div()
                        .text_xs()
                        .line_height(dp(18.))
                        .text_color(widgets::fade(theme.muted_foreground, 0.8))
                        .child(summary(tracker, bindings)),
                ),
        )
        .child(
            widgets::ghost_button(
                SharedString::from(format!("{id}-toggle")),
                Some(if open { "chevron-up" } else { "chevron-down" }),
                None,
                24.,
                theme,
            )
            .on_click(cx.listener(move |view, _, _, cx| view.toggle_fold(&fold, cx))),
        );
    let body = open.then(|| {
        div()
            .flex()
            .flex_col()
            .px_4()
            .pt_1()
            .pb_4()
            .when(view.scratch.contains_key(BUSY), |body| body.opacity(0.64))
            .children(details(
                view, &id, tracker, bindings, can_add, theme, window, cx,
            ))
    });
    div()
        .flex()
        .flex_col()
        .hover(move |row| row.bg(hover))
        .child(head)
        .children(body)
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn details(
    view: &mut SettingsView,
    id: &str,
    tracker: &Value,
    bindings: &Map<String, Value>,
    can_add: bool,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let connected = tracker["connected"] == true;
    let mut rows = credential_rows(view, id, tracker, &tracker["fields"], theme, window, cx);
    let credential = &tracker["credential"];
    let mut help = vec![Piece::Text(format!("{} ", t("Stored on the server.")))];
    if let Some(url) = credential["helpUrl"].as_str() {
        help.push(Piece::Link(t("Create one"), url.to_owned()));
    }
    let disconnect = connected.then(|| {
        let destructive = theme.destructive;
        let (id, tracker) = (id.to_owned(), tracker.clone());
        div()
            .id(SharedString::from(format!("{id}-disconnect")))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(dp(28.))
            .rounded(crate::theme::radius())
            .cursor_pointer()
            .hover(move |style| style.bg(widgets::fade(destructive, 0.1)))
            .tip(tr!(
                "Disconnect {tracker}",
                tracker = str_of(&tracker, "displayName")
            ))
            .child(icon("x", dp(14.), destructive))
            .on_click(
                cx.listener(move |view, _, _, cx| submit(view, &id, &tracker, None, false, cx)),
            )
    });
    let secret = secret_field(view, id, tracker, connected, false, window, cx);
    rows.push(
        Row::new(str_of(credential, "label").to_owned())
            .description_element(failed_line(
                flow(id, help, theme),
                &text(view, &format!("{id}-error")),
                theme,
            ))
            .control(
                div()
                    .flex()
                    .w(dp(224.))
                    .items_center()
                    .gap_2()
                    .child(secret)
                    .children(disconnect),
            )
            .render(theme),
    );
    if connected && tracker["account"].is_string() {
        rows.extend(projects(view, id, tracker, bindings, theme, cx));
    }
    if can_add {
        rows.extend(add_account(view, id, tracker, theme, window, cx));
    }
    rows
}

fn failed_line(line: gpui_kit::Div, error: &str, theme: &Theme) -> gpui_kit::Div {
    div()
        .flex()
        .flex_col()
        .child(line)
        .when(!error.is_empty(), |lines| {
            lines.child(div().text_color(theme.destructive).child(error.to_owned()))
        })
}

/// The secret's field: it connects as it is left, and never shows what is stored.
fn secret_field(
    view: &mut SettingsView,
    id: &str,
    tracker: &Value,
    configured: bool,
    adding: bool,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let (form, tracker) = (id.to_owned(), tracker.clone());
    view.wide_text_field(
        &format!("{id}-secret"),
        "",
        if configured {
            t("Stored secret, enter a new value to replace")
        } else {
            t("Not set")
        },
        true,
        false,
        window,
        cx,
        move |view, typed, cx| {
            let typed = typed.trim();
            if !typed.is_empty() {
                submit(view, &form, &tracker, Some(typed.to_owned()), adding, cx);
            }
        },
    )
}

fn field_key(id: &str, field: &Value) -> String {
    format!("dialog-{id}-{}", str_of(field, "key"))
}

/// What a tracker needs beside its secret, such as a Jira site and email.
fn credential_rows(
    view: &mut SettingsView,
    id: &str,
    tracker: &Value,
    saved: &Value,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let fields = tracker["credential"]["fields"].as_array();
    fields
        .into_iter()
        .flatten()
        .map(|field| {
            let key = field_key(id, field);
            if !view.scratch.contains_key(&key) {
                let saved = str_of(saved, str_of(field, "key")).to_owned();
                put(view, &key, saved);
            }
            let input = dialogs::small_input(
                view,
                &key,
                str_of(field, "placeholder"),
                false,
                false,
                theme,
                window,
                cx,
            );
            Row::new(str_of(field, "label").to_owned())
                .control(div().w(dp(224.)).child(input))
                .render(theme)
        })
        .collect()
}

/// Connects with `token`, or disconnects without one.
fn submit(
    view: &mut SettingsView,
    id: &str,
    tracker: &Value,
    token: Option<String>,
    adding: bool,
    cx: &mut Context<SettingsView>,
) {
    if view.scratch.contains_key(BUSY) {
        return;
    }
    let error_key = format!("{id}-error");
    let mut fields = Map::new();
    if token.is_some() {
        for field in tracker["credential"]["fields"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let value = text(view, &field_key(id, field)).trim().to_owned();
            if value.is_empty() {
                let label = str_of(field, "label").to_lowercase();
                put(
                    view,
                    &error_key,
                    tr!("Enter the {field} first.", field = label),
                );
                cx.notify();
                return;
            }
            fields.insert(str_of(field, "key").to_owned(), value.into());
        }
    }
    let mut payload = json!({ "tracker": tracker["tracker"], "token": token });
    if adding {
        payload["addAccount"] = true.into();
    } else if let Some(account) = tracker["accountId"].as_str() {
        payload["accountId"] = account.into();
    }
    if !fields.is_empty() {
        payload["fields"] = fields.into();
    }
    put(view, BUSY, true);
    view.scratch.remove(&error_key);
    let (session, id) = (view.session.clone(), id.to_owned());
    crate::session::request(
        &session,
        "issueTrackers.connect",
        payload,
        cx,
        move |view, result, cx| {
            view.scratch.remove(BUSY);
            // The field starts over: what was typed is stored now, or was refused.
            view.inputs.remove(&format!("{id}-secret"));
            match result {
                Ok(_) if adding => {
                    view.unfolded.remove(&format!("{id}-open"));
                    let form = format!("dialog-{id}");
                    view.scratch.retain(|key, _| !key.starts_with(&form));
                    view.inputs.retain(|key, _| !key.starts_with(&form));
                }
                Ok(_) => {}
                Err(error) => put(view, &error_key, error),
            }
            reload(view, cx);
            cx.notify();
        },
    );
    cx.notify();
}

/// A credential for another account of the tracker, kept beside the first.
fn add_account(
    view: &mut SettingsView,
    id: &str,
    tracker: &Value,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let form = format!("{id}add");
    let name = str_of(tracker, "displayName");
    let fold = format!("{form}-open");
    if !view.unfolded.contains(&fold) {
        return vec![
            Row::new(t("Another account"))
                .description(tr!(
                    "Connect a second {tracker} workspace or user.",
                    tracker = name
                ))
                .control(
                    widgets::outline_button(
                        SharedString::from(form),
                        Some("plus"),
                        t("Add account"),
                        true,
                        theme,
                    )
                    .on_click(cx.listener(move |view, _, _, cx| view.toggle_fold(&fold, cx))),
                )
                .render(theme),
        ];
    }
    let mut rows = credential_rows(view, &form, tracker, &Value::Null, theme, window, cx);
    let secret = secret_field(view, &form, tracker, false, true, window, cx);
    rows.push(
        Row::new(str_of(&tracker["credential"], "label").to_owned())
            .description_element(failed_line(
                div().child(tr!("For the new {tracker} account.", tracker = name)),
                &text(view, &format!("{form}-error")),
                theme,
            ))
            .control(div().flex().w(dp(224.)).child(secret))
            .render(theme),
    );
    rows
}

/// One picker per project: which of the tracker's scopes it reads, if any.
fn projects(
    view: &mut SettingsView,
    id: &str,
    tracker: &Value,
    bindings: &Map<String, Value>,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let scopes = tracker["scopes"].as_array().cloned().unwrap_or_default();
    let projects: Vec<(String, String)> = view
        .session
        .read(cx)
        .shell
        .projects
        .iter()
        .map(|project| (project.id.clone(), project.title.clone()))
        .collect();
    let any = !scopes.is_empty() || bindings.values().any(|binding| is_for(binding, tracker));
    if projects.is_empty() || !any {
        return Vec::new();
    }
    let mut rows = vec![
        Row::new(t("Projects"))
            .description(tr!("Pick one or more {tracker} {scope}s for each project. Their issues list beside the repository's own, and agents file new issues in the first one unless asked for another.", tracker = str_of(tracker, "displayName"), scope = str_of(tracker, "scopeNoun")))
            .render(theme),
    ];
    for (project, title) in projects {
        let picked = bound(bindings.get(&project), tracker);
        rows.push(
            Row::new(title)
                .control(scope_picker(
                    view,
                    &format!("{id}-{project}"),
                    project,
                    tracker,
                    &scopes,
                    picked,
                    theme,
                    cx,
                ))
                .render(theme),
        );
    }
    rows
}

#[allow(clippy::too_many_arguments)]
fn scope_picker(
    view: &mut SettingsView,
    id: &str,
    project: String,
    tracker: &Value,
    scopes: &[Value],
    picked: Vec<String>,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let mut options: Vec<(String, String)> = scopes
        .iter()
        .map(|scope| {
            (
                str_of(scope, "key").to_owned(),
                str_of(scope, "name").to_owned(),
            )
        })
        .collect();
    for key in &picked {
        if !options.iter().any(|(offered, _)| offered == key) {
            options.push((key.clone(), key.clone()));
        }
    }
    let label = if picked.is_empty() {
        t("Not bound").to_owned()
    } else {
        let names: Vec<&str> = picked
            .iter()
            .filter_map(|key| options.iter().find(|(offered, _)| offered == key))
            .map(|(_, name)| name.as_str())
            .collect();
        names.join(", ")
    };
    let menu = SharedString::from(format!("{id}-scopes"));
    let open = view.open_menu.as_ref() == Some(&menu);
    let trigger = widgets::select_trigger(menu.clone(), None, label, 224., theme)
        .on_click(cx.listener(move |view, _, _, cx| view.toggle_menu(menu.clone(), cx)));
    let full = picked.len() > MAX_ADDITIONAL_SCOPES;
    let popup = open.then(|| {
        let rows = options.into_iter().enumerate().map(|(index, (key, name))| {
            let checked = picked.contains(&key);
            let mut next = picked.clone();
            if checked {
                next.retain(|scope| *scope != key);
            } else {
                next.push(key.clone());
            }
            let (project, tracker) = (project.clone(), tracker.clone());
            crate::menu::checkbox(
                SharedString::from(format!("{id}-scope-{index}")),
                checked,
                format!("{name} ({key})"),
                theme,
            )
            .when(full && !checked, |row| row.opacity(0.64))
            .when(!full || checked, |row| {
                row.on_click(cx.listener(move |view, _, _, cx| {
                    bind(view, &project, &tracker, &next, cx);
                }))
            })
        });
        let rows: Vec<_> = rows.collect();
        deferred(
            div().absolute().top(dp(32.)).right_0().child(
                crate::menu::surface(theme)
                    .id(SharedString::from(format!("{id}-popup")))
                    .min_w(dp(224.))
                    .max_h(dp(320.))
                    .overflow_y_scroll()
                    .on_mouse_down_out(cx.listener(|view, _, _, cx| {
                        view.open_menu = None;
                        cx.notify();
                    }))
                    .children(rows),
            ),
        )
        .with_priority(1)
    });
    div()
        .relative()
        .flex_none()
        .child(trigger)
        .children(popup)
        .into_any_element()
}

/// `issueTrackerBindingFor`: the first scope is where agents file new issues.
fn binding_for(tracker: &Value, scopes: &[String]) -> Value {
    let Some((scope, additional)) = scopes.split_first() else {
        return Value::Null;
    };
    let mut binding = json!({ "tracker": tracker["tracker"], "scope": scope });
    if let Some(account) = tracker["accountId"].as_str() {
        binding["accountId"] = account.into();
    }
    if !additional.is_empty() {
        binding["additionalScopes"] = json!(additional);
    }
    binding
}

fn bind(
    view: &mut SettingsView,
    project: &str,
    tracker: &Value,
    scopes: &[String],
    cx: &mut Context<SettingsView>,
) {
    if view.scratch.contains_key(BUSY) {
        return;
    }
    let binding = binding_for(tracker, scopes);
    let mut payload = json!({ "projectId": project, "binding": binding });
    // An unbind names the account whose binding it drops.
    if binding.is_null()
        && let Some(account) = tracker["accountId"].as_str()
    {
        payload["accountId"] = account.into();
    }
    put(view, BUSY, true);
    let (session, project) = (view.session.clone(), project.to_owned());
    crate::session::request(
        &session,
        "issueTrackers.bindProject",
        payload,
        cx,
        move |view, result, cx| {
            view.scratch.remove(BUSY);
            match result {
                // Shown at once; the reload confirms it.
                Ok(_) => {
                    let key = if binding["accountId"].is_string() {
                        "accountBindings"
                    } else {
                        "bindings"
                    };
                    if let Some(Load::Ready(list)) = view.data.get_mut(LIST) {
                        for key in ["bindings", "accountBindings"] {
                            if let Some(map) = list[key].as_object_mut() {
                                map.remove(&project);
                            }
                        }
                        if !binding.is_null() {
                            list[key][&project] = binding;
                        }
                    }
                }
                Err(error) => crate::toast::show(
                    crate::toast::Toast::new(crate::toast::Kind::Error, t("Setting not saved"))
                        .description(error),
                    cx,
                ),
            }
            reload(view, cx);
            cx.notify();
        },
    );
    cx.notify();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_binding_belongs_to_the_account_it_was_made_with() {
        let first = json!({ "tracker": "linear" });
        let second = json!({ "tracker": "linear", "accountId": "a2" });
        let binding = binding_for(&second, &["ENG".into(), "OPS".into()]);
        assert_eq!(
            binding,
            json!({
                "tracker": "linear",
                "accountId": "a2",
                "scope": "ENG",
                "additionalScopes": ["OPS"],
            })
        );
        assert_eq!(bound(Some(&binding), &second), ["ENG", "OPS"]);
        assert!(bound(Some(&binding), &first).is_empty());
        assert!(binding_for(&first, &[]).is_null());
    }
}
