//! `SourceControlSettingsPanel`: repository defaults, the server's version control systems and
//! source control providers (`server.discoverSourceControl`), issue trackers
//! (`issueTrackers.list`) and commit / pull request writing.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px,
};
use serde_json::{Value, json};

use super::{Choice, choices};
use crate::settings::widgets::{self, Row};
use crate::settings::{Load, SettingsView, page_section, title};
use crate::theme::Theme;

/// An Effect `Option` as the wire sends it.
pub fn option(value: &Value) -> Option<&str> {
    if value["_tag"] == "Some" {
        value["value"].as_str()
    } else {
        value.as_str()
    }
}

/// `RedactedSensitiveText`: the account scrambled until clicked.
fn redact(account: &str) -> String {
    const ALPHABET: &[u8] = b"abcdefghijkmnpqrstuvwxyz23456789";
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    account
        .chars()
        .map(|c| {
            hash = (hash ^ c as u64).wrapping_mul(0x1000_0000_01b3);
            if c.is_ascii_alphanumeric() {
                ALPHABET[(hash % ALPHABET.len() as u64) as usize] as char
            } else {
                c
            }
        })
        .collect()
}

fn status_line(item: &Value, is_vcs: bool, revealed: bool) -> String {
    let label = item["label"].as_str().unwrap_or_default();
    let install = item["installHint"].as_str().unwrap_or_default();
    if is_vcs && item["implemented"].as_bool() == Some(false) {
        return format!("Support for {label} is coming soon.");
    }
    if item["status"].as_str() != Some("available") {
        return format!("Not available on this server: {install}");
    }
    let auth = &item["auth"];
    if auth.is_object() {
        let detail = option(&auth["detail"]);
        return match auth["status"].as_str() {
            Some("authenticated") => {
                let account = option(&auth["account"]).map(|account| {
                    if revealed {
                        account.to_owned()
                    } else {
                        redact(account)
                    }
                });
                let base = account.map_or_else(
                    || "Authenticated".to_owned(),
                    |account| format!("Authenticated as {account}"),
                );
                match detail {
                    Some(detail) => format!("{base} · {detail}"),
                    None => base,
                }
            }
            Some("unauthenticated") if item.get("executable").is_none() => {
                format!("Available. {install}")
            }
            Some("unauthenticated") => format!(
                "{label} is not authenticated on this server. Sign in or configure credentials using the {} tool on the server host to enable change request features.",
                item["executable"].as_str().unwrap_or_default()
            ),
            _ => format!("Could not verify {label}. {}", detail.unwrap_or(install)),
        };
    }
    "Available".to_owned()
}

/// `SourceControlItemMark`: the host's mark with a status dot on its top left corner, grey when
/// there is no `dot` colour.
fn status_mark(glyph: AnyElement, dot: Option<gpui_kit::Hsla>, theme: &Theme) -> AnyElement {
    div()
        .relative()
        .flex()
        .flex_none()
        .size(px(20.))
        .items_center()
        .justify_center()
        .child(glyph)
        .child(
            // `ring-2 ring-background` around a 0.5rem dot.
            div()
                .absolute()
                .left(px(-4.))
                .top(px(-4.))
                .size(px(12.))
                .rounded_full()
                .border_2()
                .border_color(theme.background)
                .bg(dot.unwrap_or_else(|| widgets::fade(theme.muted_foreground, 0.35))),
        )
        .into_any_element()
}

fn discovery_row(
    view: &mut SettingsView,
    item: &Value,
    is_vcs: bool,
    offered: Option<&Value>,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let kind = item["kind"].as_str().unwrap_or_default().to_owned();
    let label = item["label"].as_str().unwrap_or_default().to_owned();
    let version = option(&item["version"]).map(str::to_owned);
    let not_ready = is_vcs && item["implemented"].as_bool() == Some(false);
    let revealed = view.unfolded.contains(&format!("reveal-{kind}"));
    let unauthenticated = item["auth"]["status"].as_str() == Some("unauthenticated")
        && item["status"].as_str() == Some("available");
    let tone = widgets::fade(theme.foreground, 0.8);
    let glyph = match kind.as_str() {
        "git" | "jj" => gpui_kit::img(SharedString::from(format!("images/vcs-{kind}.svg")))
            .size(px(18.))
            .into_any_element(),
        _ => crate::ui::host_mark(&kind, px(18.), tone),
    };
    let ready = item["status"].as_str() == Some("available");
    let dot = match () {
        () if not_ready => None,
        () if !is_vcs => (ready && item["auth"]["status"].as_str() == Some("authenticated"))
            .then_some(crate::device_setup::success()),
        () if ready => Some(crate::device_setup::success()),
        () => Some(theme.warning),
    };
    let status = status_line(item, is_vcs, revealed);
    let available = item["status"].as_str() == Some("available");
    let control = if is_vcs {
        widgets::switch(
            SharedString::from(format!("vcs-{kind}")),
            available && !not_ready,
            true,
            theme,
        )
        .into_any_element()
    } else {
        // `isSourceControlProviderOffered`: GitHub is offered unless turned off.
        let checked = offered
            .and_then(|offered| offered[&kind].as_bool())
            .unwrap_or(kind == "github");
        let kind_key = kind.clone();
        view.switch(
            &format!("offer-{kind}"),
            checked,
            move |this, cx| {
                this.update_server(
                    json!({ "offeredSourceControlProviders": { kind_key.clone(): !checked } }),
                    cx,
                );
            },
            theme,
            cx,
        )
    };
    let reveal_id = format!("reveal-{kind}");
    let hover = theme.muted.opacity(0.2);
    div()
        .flex()
        .items_center()
        .gap_8()
        .px_4()
        .py_3()
        .hover(move |row| row.bg(hover))
        .when(not_ready, |row| row.opacity(0.8))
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
                        .child(status_mark(glyph, dot, theme))
                        .child(
                            div()
                                .text_sm()
                                .line_height(px(20.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.foreground)
                                .child(label.clone()),
                        )
                        .when(not_ready, |title| {
                            title.child(
                                div()
                                    .h(px(16.))
                                    .px_1()
                                    .rounded(px(4.))
                                    .bg(theme.warning.opacity(if theme.is_dark() {
                                        0.16
                                    } else {
                                        0.08
                                    }))
                                    .text_size(px(10.))
                                    .line_height(px(16.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.warning_foreground)
                                    .child("Coming Soon"),
                            )
                        })
                        .when(unauthenticated && !is_vcs, |title| {
                            title.child(
                                div()
                                    .h(px(16.))
                                    .px_1()
                                    .rounded(px(4.))
                                    .bg(theme.foreground.opacity(0.031))
                                    .text_size(px(10.))
                                    .line_height(px(16.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.foreground)
                                    .child("Not authenticated"),
                            )
                        })
                        .children(version.filter(|_| available).map(|version| {
                            div()
                                .text_xs()
                                .font_family(crate::assets::MONO_FONT)
                                .text_color(theme.muted_foreground)
                                .child(version)
                        })),
                )
                .child(
                    div()
                        .id(SharedString::from(format!("status-{kind}")))
                        .text_xs()
                        .line_height(px(18.))
                        .text_color(widgets::fade(theme.muted_foreground, 0.8))
                        .child(status)
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.toggle_fold(&reveal_id, cx)),
                        ),
                ),
        )
        .when(!not_ready, |row| row.child(control))
        .into_any_element()
}

pub fn render(
    view: &mut SettingsView,
    theme: &Theme,
    _window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let method = match view.value("pullRequestMergeMethod", cx) {
        Value::Null => Value::from("last"),
        method => method,
    };
    let repositories = vec![
        Row::new("Automatically pull")
            .description(
                "Keeps the default branch current when the checkout has no local changes or commits. Projects can override it.",
            )
            .reset(view.reset_for("default-auto-pull", "defaultAutoPull", theme, cx))
            .control({
                let on = view.bool("defaultAutoPull", cx);
                view.switch(
                    "default-auto-pull",
                    on,
                    move |this, cx| this.update(vec![("defaultAutoPull", Value::Bool(!on))], cx),
                    theme,
                    cx,
                )
            })
            .render(theme),
        view.switch_row(
            "remove-agent-credits-on-merge",
            "Remove recognized agent credit lines from merge and squash messages on hosts that support it, keeping human co-authors. Includes auto-merge. Excludes merge queues, stack merges, and existing commits.",
            "removeAgentCreditsOnMerge",
            theme,
            cx,
        ),
        Row::new(title("pull-request-merge-method"))
            .description(
                "Pull requests start with this method. Last selected reuses whatever you chose most recently on this device.",
            )
            .reset(view.reset_for("default-merge-method", "pullRequestMergeMethod", theme, cx))
            .control(view.select(
                "default-merge-method",
                &method,
                choices(&[
                    ("last", "Last selected"),
                    ("merge", "Merge"),
                    ("squash", "Squash and merge"),
                    ("rebase", "Rebase and merge"),
                    ("fast-forward", "Fast-forward merge"),
                ]),
                160.,
                theme,
                cx,
                |this, value, cx| {
                    let value = if value == "last" { Value::Null } else { value };
                    this.update(vec![("pullRequestMergeMethod", value)], cx);
                },
            ))
            .render(theme),
    ];

    let offered = view.session.read(cx).server_settings["offeredSourceControlProviders"].clone();
    let (vcs_rows, provider_rows): (Vec<AnyElement>, Vec<AnyElement>) =
        match view.loaded("source-control").cloned() {
            Some(Load::Ready(result)) => {
                let vcs = result["versionControlSystems"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                let providers = result["sourceControlProviders"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                (
                    vcs.iter()
                        .map(|item| discovery_row(view, item, true, None, theme, cx))
                        .collect(),
                    providers
                        .iter()
                        .map(|item| discovery_row(view, item, false, Some(&offered), theme, cx))
                        .collect(),
                )
            }
            Some(Load::Failed(error)) => {
                let notice = |error: &str| {
                    widgets::empty(
                        "git-pull-request-arrow",
                        "Could not scan the server environment",
                        Some(error.to_owned().into()),
                        None,
                        theme,
                    )
                    .into_any_element()
                };
                (vec![notice(&error)], vec![notice(&error)])
            }
            _ => {
                let loading = || {
                    div()
                        .px_4()
                        .py_3()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("Scanning the server environment…")
                        .into_any_element()
                };
                (vec![loading()], vec![loading()])
            }
        };
    let rescan = widgets::ghost_button(
        "source-control-rescan",
        Some("refresh-cw"),
        None,
        24.,
        theme,
    )
    .tooltip(crate::ui::tip("Rescan server environment"))
    .on_click(cx.listener(|this, _, _, cx| {
        this.reload(
            "source-control",
            "server.discoverSourceControl",
            json!({}),
            cx,
        );
    }))
    .into_any_element();

    let trackers = view
        .loaded("issue-trackers")
        .and_then(|load| match load {
            Load::Ready(value) => Some(value.clone()),
            _ => None,
        })
        .unwrap_or(Value::Null);
    let tracker_row = |kind: &str, label: &'static str, missing: &'static str| {
        let connection = trackers["connections"]
            .as_array()
            .or_else(|| trackers.as_array())
            .and_then(|list| {
                list.iter()
                    .find(|entry| entry["kind"] == kind || entry["tracker"] == kind)
            })
            .cloned();
        let usable = connection.as_ref().is_some_and(|connection| {
            connection["connected"].as_bool() == Some(true) && connection["account"].is_string()
        });
        let status = match connection {
            Some(connection) if connection["connected"].as_bool() == Some(true) => {
                connection["account"].as_str().map_or_else(
                    || "Connected".to_owned(),
                    |account| format!("Connected as {account}"),
                )
            }
            _ => missing.to_owned(),
        };
        div()
            .flex()
            .flex_col()
            .gap_1()
            .px_4()
            .py_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(status_mark(
                        crate::ui::host_mark(kind, px(18.), widgets::fade(theme.foreground, 0.8)),
                        usable.then_some(crate::device_setup::success()),
                        theme,
                    ))
                    .child(
                        div()
                            .text_sm()
                            .line_height(px(20.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.foreground)
                            .child(label),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .line_height(px(18.))
                    .text_color(widgets::fade(theme.muted_foreground, 0.8))
                    .child(status),
            )
            .into_any_element()
    };
    let issue_trackers = vec![
        tracker_row(
            "linear",
            "Linear",
            "Not connected. Add your personal API key to list its issues.",
        ),
        tracker_row(
            "jira",
            "Jira",
            "Not connected. Add your API token to list its issues.",
        ),
    ];

    let style = view.value("sourceControlWritingStyle", cx);
    let mode = style["mode"]
        .as_str()
        .unwrap_or("repo_conventions")
        .to_owned();
    let description = match mode.as_str() {
        "conventional_commits" => {
            "Conventional Commit prefixes, with short pull request titles and descriptions."
        }
        "custom" => {
            "Your instructions shape commit messages and pull request titles and descriptions."
        }
        _ => {
            "Commit messages and pull request titles and descriptions match each project's history."
        }
    };
    let writing = vec![
        Row::new(title("source-control-writing-style"))
            .description(description)
            .reset(view.reset_for("source-control-writing", "sourceControlWritingStyle", theme, cx))
            .control(view.select(
                "source-control-writing",
                &Value::from(mode),
                vec![
                    Choice::new("repo_conventions", "Repository conventions"),
                    Choice::new("conventional_commits", "Conventional Commits"),
                    Choice::new("custom", "Custom instructions"),
                ],
                224.,
                theme,
                cx,
                move |this, value, cx| {
                    let mut next = style.clone();
                    next["mode"] = value;
                    this.update(vec![("sourceControlWritingStyle", next)], cx);
                },
            ))
            .render(theme),
        view.switch_row(
            "review-guides",
            "Add a Guide tab to pull requests. An agent explains the changes and points out decisions that need review.",
            "reviewGuidesEnabled",
            theme,
            cx,
        ),
        view.advanced(
            "source-control-writing",
            vec![Row::new(title("source-control-writer-model"))
                .description("Writes commit messages and pull request titles and descriptions.")
                .control(view.model_picker(
                    "source-control-writer-model",
                    "sourceControlWriterModelSelection",
                    false,
                    theme,
                    cx,
                ))
                .render(theme)],
            theme,
            cx,
        ),
    ];

    vec![
        page_section(
            "source-control-defaults",
            "Repositories",
            repositories,
            theme,
        ),
        widgets::section(
            "version-control",
            "Version Control",
            Some(rescan),
            None,
            widgets::group(vcs_rows, theme),
            theme,
        )
        .into_any_element(),
        page_section(
            "source-control-providers",
            "Source control providers",
            provider_rows,
            theme,
        ),
        page_section("issue-trackers", "Issue trackers", issue_trackers, theme),
        page_section(
            "source-control-writing",
            "Commits & pull requests",
            writing,
            theme,
        ),
    ]
}
