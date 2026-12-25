//! `SourceControlSettingsPanel`: repository defaults, the server's version control systems and
//! source control providers (`server.discoverSourceControl`), issue trackers
//! (`issueTrackers.list`) and commit / pull request writing.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div,
};
use serde_json::{Value, json};

use super::source_control_hosts as hosts;
use super::{Choice, FIT, choices};
use crate::i18n::t;
use crate::prefs::dp;
use crate::settings::widgets::{self, Row};
use crate::settings::{Load, SettingsView, page_section, title};
use crate::theme::Theme;
use crate::ui::Tipped as _;

/// An Effect `Option` as the wire sends it.
pub fn option(value: &Value) -> Option<&str> {
    if value["_tag"] == "Some" {
        value["value"].as_str()
    } else {
        value.as_str()
    }
}

/// `RedactedSensitiveText`: the account scrambled until clicked.
pub fn redact(account: &str) -> String {
    const ALPHABET: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
    let mut state = 0x811c_9dc5_u32;
    for unit in account.encode_utf16() {
        state = (state ^ u32::from(unit)).wrapping_mul(0x0100_0193);
    }
    let scramble = |c| {
        if matches!(c, '@' | '.' | '-' | '_') {
            return c;
        }
        state = (state ^ (state >> 13)).wrapping_mul(0x85eb_ca6b);
        state = (state ^ (state >> 16)).wrapping_mul(0xc2b2_ae35);
        let at = state.cast_signed().unsigned_abs() as usize % ALPHABET.len();
        char::from(ALPHABET[at])
    };
    account.chars().map(scramble).collect()
}

fn status_line(item: &Value, is_vcs: bool, revealed: bool) -> String {
    let label = item["label"].as_str().unwrap_or_default();
    let install = item["installHint"].as_str().unwrap_or_default();
    if is_vcs && item["implemented"].as_bool() == Some(false) {
        return tr!("Support for {} is coming soon.", _ = label);
    }
    if item["status"].as_str() != Some("available") {
        return tr!("Not available on this server: {hint}", hint = install);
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
                    || t("Authenticated").to_owned(),
                    |account| tr!("Authenticated as {account}", account),
                );
                match detail {
                    Some(detail) => format!("{base} · {detail}"),
                    None => base,
                }
            }
            Some("unauthenticated") if item.get("executable").is_none() => {
                tr!("Available. {hint}", hint = install)
            }
            Some("unauthenticated") => tr!(
                "{} is not authenticated on this server. Sign in or configure credentials using the {} tool on the server host to enable change request features.",
                _ = label,
                _ = item["executable"].as_str().unwrap_or_default()
            ),
            _ => tr!(
                "Could not verify {provider}. {detail}",
                provider = label,
                detail = detail.unwrap_or(install)
            ),
        };
    }
    t("Available").to_owned()
}

/// `SourceControlItemMark`: the host's mark with a status dot on its top left corner, grey when
/// there is no `dot` colour.
pub(super) fn status_mark(
    glyph: AnyElement,
    dot: Option<gpui_kit::Hsla>,
    theme: &Theme,
) -> AnyElement {
    div()
        .relative()
        .flex()
        .flex_none()
        .size(dp(20.))
        .items_center()
        .justify_center()
        .child(glyph)
        .child(
            // `ring-2 ring-background` around a 0.5rem dot.
            div()
                .absolute()
                .left(dp(-4.))
                .top(dp(-4.))
                .size(dp(12.))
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
) -> gpui_kit::Div {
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
            .size(dp(18.))
            .into_any_element(),
        _ => crate::ui::host_mark(&kind, dp(18.), tone),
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
                this.update_machines(
                    json!({ "offeredSourceControlProviders": { kind_key.clone(): !checked } }),
                    cx,
                );
            },
            theme,
            cx,
        )
    };
    let reveal_id = format!("reveal-{kind}");
    let expander = (!is_vcs && hosts::expands(&kind)).then(|| {
        let fold = format!("host-{kind}");
        let open = view.unfolded.contains(&fold);
        widgets::ghost_button(
            SharedString::from(format!("{fold}-toggle")),
            Some(if open { "chevron-up" } else { "chevron-down" }),
            None,
            24.,
            theme,
        )
        .on_click(cx.listener(move |view, _, _, cx| view.toggle_fold(&fold, cx)))
    });
    div()
        .flex()
        .items_center()
        .gap_3()
        .px_4()
        .py_3()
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
                                .line_height(dp(20.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.foreground)
                                .child(label.clone()),
                        )
                        .when(not_ready, |title| {
                            title.child(
                                div()
                                    .h(dp(16.))
                                    .px_1()
                                    .rounded(dp(4.))
                                    .bg(theme.warning.opacity(if theme.is_dark() {
                                        0.16
                                    } else {
                                        0.08
                                    }))
                                    .text_size(dp(10.))
                                    .line_height(dp(16.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.warning_foreground)
                                    .child(t("Coming Soon")),
                            )
                        })
                        .when(unauthenticated && !is_vcs, |title| {
                            title.child(
                                div()
                                    .h(dp(16.))
                                    .px_1()
                                    .rounded(dp(4.))
                                    .bg(theme.foreground.opacity(0.031))
                                    .text_size(dp(10.))
                                    .line_height(dp(16.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.foreground)
                                    .child(t("Not authenticated")),
                            )
                        })
                        .children(version.filter(|_| available).map(|version| {
                            div()
                                .text_xs()
                                .font_family(crate::prefs::mono_font())
                                .text_color(theme.muted_foreground)
                                .child(version)
                        })),
                )
                .child(
                    div()
                        .id(SharedString::from(format!("status-{kind}")))
                        .text_xs()
                        .line_height(dp(18.))
                        .text_color(widgets::fade(theme.muted_foreground, 0.8))
                        .child(status)
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.toggle_fold(&reveal_id, cx)),
                        ),
                ),
        )
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap_2()
                .children(expander)
                .when(!not_ready, |controls| controls.child(control)),
        )
}

/// A provider's row, with its settings under it once opened.
fn provider_row(
    view: &mut SettingsView,
    item: &Value,
    offered: &Value,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let kind = item["kind"].as_str().unwrap_or_default();
    let open = view.unfolded.contains(&format!("host-{kind}")) && hosts::expands(kind);
    let head = discovery_row(view, item, false, Some(offered), theme, cx);
    let hover = theme.muted.opacity(0.2);
    let body = open.then(|| {
        div()
            .px_4()
            .pt_1()
            .pb_4()
            .child(hosts::render(view, item, theme, window, cx))
    });
    div()
        .flex()
        .flex_col()
        .hover(move |row| row.bg(hover))
        .child(head)
        .children(body)
        .into_any_element()
}

pub fn render(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let method = match view.value("pullRequestMergeMethod", cx) {
        Value::Null => Value::from("last"),
        method => method,
    };
    let project = view.in_project();
    let repositories = vec![
        Row::new(t("Automatically pull"))
            .description(if project {
                t("Keeps this project's default branch current when the checkout has no local changes or commits.")
            } else {
                t("Keeps the default branch current when the checkout has no local changes or commits. Projects can override it.")
            })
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
            t("Remove recognized agent credit lines from merge and squash messages on hosts that support it, keeping human co-authors. Includes auto-merge. Excludes merge queues, stack merges, and existing commits."),
            "removeAgentCreditsOnMerge",
            theme,
            cx,
        ),
        Row::new(title("pull-request-merge-method"))
            .description(if project {
                t("Pull requests in this project start with this method.")
            } else {
                t("Pull requests start with this method. Last selected reuses whatever you chose most recently on this device.")
            })
            .reset(view.reset_for("default-merge-method", "pullRequestMergeMethod", theme, cx))
            .control(view.select(
                "default-merge-method",
                &method,
                choices(&[
                    ("last", t("Last selected")),
                    ("merge", t("Merge")),
                    ("squash", t("Squash and merge")),
                    ("rebase", t("Rebase and merge")),
                    ("fast-forward", t("Fast-forward merge")),
                ]),
                FIT,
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
                        .map(|item| {
                            let hover = theme.muted.opacity(0.2);
                            discovery_row(view, item, true, None, theme, cx)
                                .hover(move |row| row.bg(hover))
                                .into_any_element()
                        })
                        .collect(),
                    providers
                        .iter()
                        .map(|item| provider_row(view, item, &offered, theme, window, cx))
                        .collect(),
                )
            }
            Some(Load::Failed(error)) => {
                let notice = |error: &str| {
                    widgets::empty(
                        "git-pull-request-arrow",
                        t("Could not scan the server environment"),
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
    .tip(t("Rescan server environment"))
    .on_click(cx.listener(|this, _, _, cx| {
        this.reload(
            "source-control",
            "server.discoverSourceControl",
            json!({}),
            cx,
        );
    }))
    .into_any_element();

    let issue_trackers = super::issue_trackers::rows(view, theme, window, cx);

    let writing = writing(view, theme, window, cx);

    let mut sections = vec![
        page_section(
            "source-control-defaults",
            t("Repositories"),
            repositories,
            theme,
        ),
        widgets::section(
            "version-control",
            t("Version Control"),
            Some(rescan),
            None,
            widgets::group(vcs_rows, theme),
            theme,
        )
        .into_any_element(),
        page_section(
            "source-control-providers",
            t("Source control providers"),
            provider_rows,
            theme,
        ),
    ];
    if !issue_trackers.is_empty() {
        sections.push(page_section(
            "issue-trackers",
            t("Issue trackers"),
            issue_trackers,
            theme,
        ));
    }
    sections.push(page_section(
        "source-control-writing",
        t("Commits & pull requests"),
        writing,
        theme,
    ));
    sections
}

/// `SourceControlWritingSettingsSection`.
fn writing(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    const STYLE: &str = "sourceControlWritingStyle";
    let style = view.value(STYLE, cx);
    let plain = crate::settings::store::default_of(STYLE);
    let mixed = view.mixed(STYLE, cx);
    let mode = style["mode"]
        .as_str()
        .unwrap_or("repo_conventions")
        .to_owned();
    let description = match mode.as_str() {
        "conventional_commits" => {
            t("Conventional Commit prefixes, with short pull request titles and descriptions.")
        }
        "custom" => {
            t("Your instructions shape commit messages and pull request titles and descriptions.")
        }
        _ => t(
            "Commit messages and pull request titles and descriptions match each project's history.",
        ),
    };
    let own = (mode == "custom").then(|| {
        view.text_area(
            "source-control-instructions",
            style["customInstructions"].as_str().unwrap_or_default(),
            t("Keep commit subjects under 60 characters. Keep pull request descriptions short and plain."),
            window,
            cx,
            |this, text, cx| save_style(this, &[("customInstructions", text.into())], cx),
        )
    });
    let select = {
        let current = if mixed {
            Value::from(t("Mixed"))
        } else {
            Value::from(mode)
        };
        view.select(
            "source-control-writing",
            &current,
            vec![
                Choice::new("repo_conventions", t("Repository conventions")),
                Choice::new("conventional_commits", t("Conventional Commits")),
                Choice::new("custom", t("Custom instructions")),
            ],
            224.,
            theme,
            cx,
            |this, value, cx| save_style(this, &[("mode", value)], cx),
        )
    };
    let style_reset = saved(
        view,
        "source-control-writing",
        &["mode", "customInstructions"],
        &style,
        &plain,
        theme,
        cx,
    );
    let row = Row::new(title("source-control-writing-style"))
        .description(description)
        .reset(style_reset)
        .control(select);
    let mut rows = vec![
        Row {
            children: own,
            ..row
        }
        .render(theme),
        view.switch_row(
            "review-guides",
            t("Add a Guide tab to pull requests. An agent explains the changes and points out decisions that need review."),
            "reviewGuidesEnabled",
            theme,
            cx,
        ),
    ];
    if view.bool("reviewGuidesEnabled", cx) {
        rows.push(own_model(
            view,
            "review-guide-model",
            "reviewGuideModelSelection",
            t("Must be a coding agent: it reads the pull request over many steps. Off uses the writer model, or Codex or Claude if that model is a text generator."),
            theme,
            cx,
        ));
        let instructions = view.str("reviewGuideInstructions", cx);
        let field = view.text_area(
            "review-guide-instructions",
            &instructions,
            t("Show service interfaces before implementations. Skip test files unless they change behavior. Keep summaries to two sentences."),
            window,
            cx,
            |this, text, cx| {
                this.update(vec![("reviewGuideInstructions", Value::from(text))], cx);
            },
        );
        rows.push(
            Row::new(title("review-guide-instructions"))
                .description(t("Your preferences for review guides: what to show first, dwell on, or skip. The guide's format and coverage stay the same."))
                .reset(view.reset_for(
                    "review-guide-instructions",
                    "reviewGuideInstructions",
                    theme,
                    cx,
                ))
                .children(field)
                .render(theme),
        );
    }
    let templates = style["followChangeRequestTemplates"] == true;
    let templates_reset = saved(
        view,
        "follow-change-request-templates",
        &["followChangeRequestTemplates"],
        &style,
        &plain,
        theme,
        cx,
    );
    let advanced = vec![
        Row::new(title("follow-change-request-templates"))
            .description(t(
                "Use the repository's pull request template when it has one.",
            ))
            .reset(templates_reset)
            .control(view.switch(
                "follow-change-request-templates",
                templates,
                move |this, cx| {
                    save_style(
                        this,
                        &[("followChangeRequestTemplates", (!templates).into())],
                        cx,
                    );
                },
                theme,
                cx,
            ))
            .render(theme),
        own_model(
            view,
            "source-control-writer-model",
            "sourceControlWriterModelSelection",
            t(
                "Model for commit messages, pull request text, and branch or bookmark names. When disabled, use the text generation model configured for this environment.",
            ),
            theme,
            cx,
        ),
    ];
    rows.push(view.advanced("source-control-writing", advanced, theme, cx));
    rows
}

/// Saves fields of the writing style beside the ones it holds.
fn save_style(
    view: &mut SettingsView,
    fields: &[(&'static str, Value)],
    cx: &mut Context<SettingsView>,
) {
    let mut next = view.value("sourceControlWritingStyle", cx);
    for (field, value) in fields {
        next[*field] = value.clone();
    }
    view.update(vec![("sourceControlWritingStyle", next)], cx);
}

/// The marks of a row that holds only some `fields` of the writing style.
fn saved(
    view: &SettingsView,
    id: &'static str,
    fields: &'static [&'static str],
    style: &Value,
    plain: &Value,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> crate::settings::lock::Saved {
    const STYLE: &str = "sourceControlWritingStyle";
    let mut saved = view.reset_for(id, STYLE, theme, cx);
    let project = view.in_project();
    let plain = if project {
        &view.machines_value(STYLE, cx)
    } else {
        plain
    };
    let changed = fields.iter().any(|field| style[*field] != plain[*field]);
    let plain = plain.clone();
    saved.marks = (changed && saved.locked.is_none()).then(|| {
        widgets::reset_button(SharedString::from(format!("{id}-reset")), theme)
            .tip(if project {
                t("Reset to inherited value")
            } else {
                t("Reset to default")
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                let fields: Vec<_> = fields
                    .iter()
                    .map(|field| (*field, plain[*field].clone()))
                    .collect();
                save_style(this, &fields, cx);
                if this.in_project() && this.value(STYLE, cx) == plain {
                    this.update_project(&serde_json::Map::new(), &[STYLE], cx);
                }
            }))
            .into_any_element()
    });
    saved
}

/// A switch for a model of its own, with the picker beside it while it is on.
pub(super) fn own_model(
    view: &SettingsView,
    id: &'static str,
    key: &'static str,
    description: &'static str,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let guide = key == "reviewGuideModelSelection";
    let cleanup = key == "speechPostProcessingModelSelection";
    let on = !view.value(key, cx).is_null();
    let start = {
        let text = view.value("textGenerationModelSelection", cx);
        let writer = view.value("sourceControlWriterModelSelection", cx);
        let session = view.session.read(cx);
        let held = if guide {
            vec![&writer, &text]
        } else {
            vec![&text]
        };
        super::threads::usable_model(session, held, !guide)
    };
    let usable = !start.is_null();
    let picker = (on && usable).then(|| view.model_control(id, key, false, theme, cx));
    let toggle = widgets::switch(
        SharedString::from(format!("{id}-switch")),
        on,
        !on && !usable,
        theme,
    );
    let toggle = toggle.when(on || usable, |toggle| {
        toggle.on_click(cx.listener(move |this, _, _, cx| {
            let next = if on { Value::Null } else { start.clone() };
            this.update(vec![(key, next)], cx);
        }))
    });
    Row::new(title(id))
        .description(description)
        .reset(match view.reset_for(id, key, theme, cx) {
            saved if cleanup || view.in_project() => saved,
            saved => crate::settings::lock::only_locked(saved.locked),
        })
        .control(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_end()
                .gap_2()
                .when(on && !usable, |row| {
                    row.child(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(t("No text generation providers available.")),
                    )
                })
                .children(picker)
                .child(toggle),
        )
        .render(theme)
}
