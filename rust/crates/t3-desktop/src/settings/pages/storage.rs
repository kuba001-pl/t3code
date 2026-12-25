//! `StorageSettings.tsx`, `DatabaseStorageNotice.tsx`: worktree cleanup, how long captures and
//! logs are kept, a cleanup by hand with its last report, and a database's freed space.

use gpui_kit::component::input::{Input, InputEvent};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Context, Focusable as _, InteractiveElement, IntoElement, MouseButton,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, Window, div,
};
use serde_json::{Value, json};

use super::maintenance::CLEANUP_UNSUPPORTED;
use super::{FIT, choices, diagnostics};
use crate::i18n::{counted, t};
use crate::prefs::dp;
use crate::settings::lock::only_locked;
use crate::settings::widgets::{self, Row};
use crate::settings::{Load, SettingsView, page_section, store, title};
use crate::theme::Theme;
use crate::toast::{Kind, Toast};
use crate::ui::icon;
use t3_client::t3_protocol::shell::ServerKey;

const STORAGE: &str = "storageCleanup";
const MOST_DAYS: i64 = 3650;
/// What a rule just switched on offers.
const FIRST_DAYS: i64 = 8;
const DISMISSED: &str = "database-storage-notice-dismissed";
const GIB: f64 = (1u64 << 30) as f64;

const POLICY: &str = "worktreeCleanup";

/// The rules on a machine: `resolveWorktreeCleanup` over what else it cleans up.
fn rules(view: &SettingsView, machine: ServerKey, cx: &App) -> Value {
    let mut rules = view.value_on(machine, STORAGE, cx);
    let policy = view.value_on(machine, POLICY, cx);
    match policy["mode"].as_str() {
        Some("custom") => {
            if let (Some(rules), Some(own)) = (rules.as_object_mut(), policy["rules"].as_object()) {
                rules.extend(own.clone());
            }
        }
        Some("off") => {
            for key in ["worktreeAfterDays", "worktreeSettledAfterDays"] {
                rules[key] = Value::Null;
            }
            for key in ["worktreeOnMerge", "worktreeOnDelete", "worktreeUnchanged"] {
                rules[key] = false.into();
            }
        }
        _ => {}
    }
    rules
}

/// The rules the page shows, those of the machine it reads from.
fn shown(view: &SettingsView, cx: &App) -> Value {
    let project = view.project_scope(cx).into_iter().next();
    let machine = project.map_or_else(|| view.session.read(cx).key, |(machine, _)| machine);
    rules(view, machine, cx)
}

/// A machine's worktree rules with one changed, as a policy of its own.
fn policy(
    view: &SettingsView,
    machine: ServerKey,
    change: Option<(&str, &Value)>,
    cx: &App,
) -> Value {
    let mut all = rules(view, machine, cx);
    if let Some((key, value)) = change {
        all[key] = value.clone();
    }
    if let Some(all) = all.as_object_mut() {
        all.retain(|key, _| key.starts_with("worktree"));
    }
    json!({ "mode": "custom", "rules": all })
}

fn save(view: &mut SettingsView, key: &str, value: Value, cx: &mut Context<SettingsView>) {
    let ours = key.starts_with("worktree");
    if ours && view.in_project() {
        customize(view, Some((key, value)), cx);
        return;
    }
    let targets = view.targets(cx);
    let (own, plain): (Vec<_>, Vec<_>) = (targets.into_iter())
        .partition(|target| ours && !view.value_on(*target, POLICY, cx).is_null());
    for target in own {
        let policy = policy(view, target, Some((key, &value)), cx);
        let patch = json!({ STORAGE: { key: value }, POLICY: policy });
        view.save_on(vec![target], patch, cx, |_, _, _| {});
    }
    if !plain.is_empty() {
        view.save_on(plain, json!({ STORAGE: { key: value } }), cx, |_, _, _| {});
    }
}

/// Gives the project rules of its own, the ones it follows now with `change`.
fn customize(
    view: &mut SettingsView,
    change: Option<(&str, Value)>,
    cx: &mut Context<SettingsView>,
) {
    let targets = view.targets(cx);
    let policies: Vec<(ServerKey, Value)> = (targets.into_iter())
        .map(|target| {
            let change = change.as_ref().map(|(key, value)| (*key, value));
            (target, policy(view, target, change, cx))
        })
        .collect();
    let change =
        |_: &SettingsView, machine: ServerKey, own: &mut serde_json::Map<String, Value>| {
            if let Some((_, policy)) = policies.iter().find(|(target, _)| *target == machine) {
                own.insert(POLICY.into(), policy.clone());
            }
        };
    view.change_project(change, cx);
}

/// "Automatic worktree cleanup": whether a project follows its machines, cleans up by its own
/// rules, or not at all.
fn project_policy(
    view: &SettingsView,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> (AnyElement, bool) {
    let targets = view.targets(cx);
    let mode = |target: &ServerKey| {
        let own = view.projects_own(*target, POLICY, cx);
        let mode = own.as_ref().and_then(|own| own["mode"].as_str());
        mode.unwrap_or("inherit").to_owned()
    };
    let modes: Vec<String> = targets.iter().map(mode).collect();
    let mixed = modes.iter().any(|mode| *mode != modes[0]);
    let mode = modes.first().map_or("inherit", String::as_str).to_owned();
    let current = if mixed {
        Value::from(t("Mixed"))
    } else {
        Value::from(mode.clone())
    };
    let row = Row::new(t("Automatic worktree cleanup"))
        .description(match mode.as_str() {
            "off" => t("Keep this project's worktrees until you delete them manually."),
            "custom" => t("Use these rules for this project."),
            _ => t("Use each machine's worktree cleanup settings."),
        })
        .reset(view.reset_for("project-worktree-cleanup", POLICY, theme, cx))
        .control(view.select(
            "project-worktree-cleanup",
            &current,
            choices(&[
                ("inherit", t("Inherit")),
                ("off", crate::i18n::meaning(0x8e73_b883_d41d_4102, "Off")),
                (
                    "custom",
                    crate::i18n::meaning(0xd292_627e_33bc_2cc2, "Custom"),
                ),
            ]),
            FIT,
            theme,
            cx,
            |this, value, cx| match value.as_str() {
                Some("custom") => customize(this, None, cx),
                Some("off") => this.update(vec![(POLICY, json!({ "mode": "off" }))], cx),
                _ => this.update_project(&serde_json::Map::new(), &[POLICY], cx),
            },
        ))
        .render(theme);
    (row, !mixed && mode == "custom")
}

/// `ruleStatus`.
fn mixed(view: &SettingsView, key: &str, cx: &Context<SettingsView>) -> bool {
    let targets = view.targets(cx);
    let mut values = targets
        .iter()
        .map(|target| rules(view, *target, cx)[key].clone());
    let first = values.next();
    values.any(|value| Some(&value) != first.as_ref())
}

fn rule_row(
    view: &SettingsView,
    key: &str,
    title: &'static str,
    description: &'static str,
    control: AnyElement,
    theme: &Theme,
    cx: &Context<SettingsView>,
) -> AnyElement {
    let locked = if view.in_project() {
        None
    } else {
        let whole = if key.starts_with("worktree") {
            POLICY
        } else {
            STORAGE
        };
        (view.lock(whole, cx)).or_else(|| view.lock(&format!("{STORAGE}.{key}"), cx))
    };
    let mut row = Row::new(title)
        .description(description)
        .reset(only_locked(locked))
        .control(control);
    if mixed(view, key, cx) {
        row = row.status(t("Mixed across selected machines"));
    }
    row.render(theme)
}

fn rule_switch(
    view: &SettingsView,
    key: &'static str,
    title: &'static str,
    description: &'static str,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let on = shown(view, cx)[key] == true;
    let toggle = move |this: &mut SettingsView, cx: &mut Context<SettingsView>| {
        save(this, key, Value::Bool(!on), cx);
    };
    let control = view.switch(key, on, toggle, theme, cx);
    rule_row(view, key, title, description, control, theme, cx)
}

fn draft_key(key: &str) -> String {
    format!("retention:{key}")
}

/// Saves an age, or closes a draft nobody touched (`commit`, the row's `onBlur`).
fn settle(
    view: &mut SettingsView,
    key: &'static str,
    minimum: i64,
    text: &str,
    entered: bool,
    cx: &mut Context<SettingsView>,
) {
    let saved = shown(view, cx)[key].as_i64();
    let draft = view.scratch.remove(&draft_key(key));
    let typed = text.trim().parse::<i64>().ok();
    let days = match &draft {
        Some(draft) => {
            let held = draft["days"].as_i64();
            let touched = draft["touched"] == true || typed != held;
            typed.or(held).filter(|_| entered || touched)
        }
        // A rule switched off with its field still focused has nothing to save.
        None => typed.filter(|_| saved.is_some()),
    };
    if let Some(days) = days.map(|days| days.clamp(minimum, MOST_DAYS))
        && saved != Some(days)
    {
        save(view, key, days.into(), cx);
    }
    cx.notify();
}

/// `RetentionControl`: a rule's age in days with its switch. Saving an age can start a cleanup,
/// so switching a rule on only opens a draft.
fn retention(
    view: &mut SettingsView,
    key: &'static str,
    minimum: i64,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let saved = shown(view, cx)[key].as_i64();
    let draft = view
        .scratch
        .get(&draft_key(key))
        .and_then(|draft| draft["days"].as_i64());
    let days = draft.or(saved);
    let id = format!("retention-{key}");
    let field = days.map(|days| {
        let fresh = !view.inputs.contains_key(&id);
        let input = view.input(&id, "", &days.to_string(), window, cx);
        if fresh {
            let subscription = cx.subscribe_in(
                &input,
                window,
                move |this, input, event: &InputEvent, _, cx| {
                    let entered = matches!(event, InputEvent::PressEnter { .. });
                    if entered || matches!(event, InputEvent::Blur) {
                        let text = input.read(cx).value().to_string();
                        settle(this, key, minimum, &text, entered, cx);
                    }
                },
            );
            view.field_subscriptions.push(subscription);
        }
        let focused = input.read(cx).focus_handle(cx).is_focused(window);
        if !focused && input.read(cx).value().as_ref() != days.to_string() {
            input.update(cx, |input, cx| {
                input.set_value(days.to_string(), window, cx);
            });
        }
        let step = |name: &'static str, by: i64, cx: &mut Context<SettingsView>| {
            let input = input.clone();
            let hover = theme.accent;
            div()
                .id(SharedString::from(format!("{key}-{name}")))
                .flex()
                .items_center()
                .justify_center()
                .h_full()
                .w(dp(34.))
                .cursor_pointer()
                .hover(move |style| style.bg(hover))
                // The field keeps the focus: losing it saves what is held.
                .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
                .on_click(cx.listener(move |this, _, window, cx| {
                    let shown = input.read(cx).value().trim().parse::<i64>();
                    let next = (shown.unwrap_or(days) + by).clamp(minimum, MOST_DAYS);
                    input.update(cx, |input, cx| {
                        input.set_value(next.to_string(), window, cx);
                    });
                    if let Some(draft) = this.scratch.get_mut(&draft_key(key)) {
                        *draft = json!({ "days": next, "touched": true });
                    } else {
                        save(this, key, next.into(), cx);
                    }
                    cx.notify();
                }))
                .child(icon(name, dp(16.), theme.foreground))
        };
        let group = div()
            .flex()
            .flex_none()
            .items_center()
            .h(dp(28.))
            .rounded(dp(8.))
            .overflow_hidden()
            .border_1()
            .border_color(theme.input)
            .bg(widgets::field_bg(theme));
        let group = if focused {
            widgets::focus_ring(group, theme)
        } else {
            group
        };
        let shown = input.clone();
        group
            .on_key_down(
                cx.listener(move |this, event: &gpui_kit::KeyDownEvent, window, cx| {
                    let text = shown.read(cx).value().to_string();
                    let drafted = this.scratch.contains_key(&draft_key(key));
                    if event.keystroke.key != "escape"
                        || !drafted && text == saved.unwrap_or(days).to_string()
                    {
                        return;
                    }
                    cx.stop_propagation();
                    this.scratch.remove(&draft_key(key));
                    if let Some(saved) = saved {
                        shown.update(cx, |input, cx| {
                            input.set_value(saved.to_string(), window, cx);
                        });
                    }
                    cx.notify();
                }),
            )
            .child(step("minus", -1, cx))
            .child(
                div().w(dp(58.)).px(dp(9.)).child(
                    Input::new(&input)
                        .appearance(false)
                        .px_0()
                        .h(dp(26.))
                        .text_sm()
                        .text_right(),
                ),
            )
            .child(
                div()
                    .pr_2()
                    .text_xs()
                    .text_color(theme.foreground)
                    .child(counted(
                        usize::try_from(days).unwrap_or_default(),
                        "day",
                        "days",
                    )),
            )
            .child(step("plus", 1, cx))
    });
    let on = field.is_some();
    let switch = widgets::switch(
        SharedString::from(format!("{key}-switch")),
        on,
        false,
        theme,
    )
    .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
    .on_click(cx.listener(move |this, _, window, cx| {
        if !on {
            let draft = json!({ "days": FIRST_DAYS });
            this.scratch.insert(draft_key(key), draft);
            let first = FIRST_DAYS.to_string();
            let input = this.input(&format!("retention-{key}"), "", &first, window, cx);
            // Its own subscription comes with the next draw, before it can lose the focus.
            input.update(cx, |input, cx| {
                input.set_value(first, window, cx);
                input.focus(window, cx);
            });
        } else if this.scratch.remove(&draft_key(key)).is_none() {
            save(this, key, Value::Null, cx);
        }
        cx.notify();
    }));
    div()
        .flex()
        .items_center()
        .gap_3()
        .children(field)
        .when(!on, |row| {
            row.child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(crate::i18n::meaning(0x8e73_b883_d41d_4102, "Off")),
            )
        })
        .child(switch)
        .into_any_element()
}

/// `WorktreeCleanupSection`.
pub fn worktrees(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let heading = t("Cleanup");
    let project = view.in_project();
    let unavailable = |reason| {
        super::maintenance::cleanup_unavailable("storage-worktrees", heading, reason, theme)
    };
    if project && !supported(view, "projectWorktreeCleanup", cx) {
        return unavailable("Update the selected machines to configure project worktree cleanup.");
    }
    if !supported(view, STORAGE, cx) {
        return unavailable(CLEANUP_UNSUPPORTED);
    }
    let mut first = None;
    if project {
        let (row, custom) = project_policy(view, theme, cx);
        if !custom {
            return page_section("storage-worktrees", heading, vec![row], theme);
        }
        first = Some(row);
    }
    let inactive = retention(view, "worktreeAfterDays", 1, theme, window, cx);
    let mut rows = vec![
        rule_switch(
            view,
            "worktreeOnDelete",
            t("Delete worktrees with deleted threads"),
            t(
                "Remove unused worktrees when active or archived threads are deleted. Worktrees with local changes are kept.",
            ),
            theme,
            cx,
        ),
        rule_switch(
            view,
            "worktreeOnMerge",
            t("Delete merged worktrees"),
            t(
                "Remove worktrees whose pull request is merged and whose commits are included in the default branch.",
            ),
            theme,
            cx,
        ),
        rule_row(
            view,
            "worktreeAfterDays",
            t("Delete inactive worktrees"),
            t(
                "Remove worktrees after their threads have been inactive for this many days. Branches and thread history are kept.",
            ),
            inactive,
            theme,
            cx,
        ),
    ];
    let mut more = Vec::new();
    if supported(view, "settledWorktreeCleanup", cx) {
        let settled = retention(view, "worktreeSettledAfterDays", 0, theme, window, cx);
        more.push(rule_row(
            view,
            "worktreeSettledAfterDays",
            t("Delete settled worktrees"),
            t("Remove worktrees this many days after their thread settles. Set 0 days to remove them at the next cleanup. Branches and thread history are kept."),
            settled,
            theme,
            cx,
        ));
    }
    more.push(rule_switch(
        view,
        "worktreeUnchanged",
        t("Delete unchanged worktrees"),
        t("Remove worktrees with no commits beyond the default branch."),
        theme,
        cx,
    ));
    if supported(view, "storageCleanupRun", cx) {
        more.push(keep_when(view, theme, cx));
    }
    rows.push(view.advanced("storage-worktrees", more, theme, cx));
    rows.splice(0..0, first);
    page_section("storage-worktrees", heading, rows, theme)
}

fn keep_when(view: &SettingsView, theme: &Theme, cx: &mut Context<SettingsView>) -> AnyElement {
    const KEY: &str = "worktreeKeepWhen";
    let kept = shown(view, cx)[KEY].clone();
    let differs = mixed(view, KEY, cx);
    let description = match kept.as_str() {
        Some("any-local-files") => t("Includes ignored files, except node_modules."),
        Some("tracked-changes") => t("Deletes untracked and ignored files, including .env."),
        _ => t("Keeps edits and untracked files. Deletes ignored files, including .env."),
    };
    let mut row = Row::new(title("storage-worktree-keep-when"))
        .description(description)
        .control(view.select(
            "storage-worktree-keep-when",
            if differs { &Value::Null } else { &kept },
            choices(&[
                ("any-local-files", t("Any local files")),
                ("uncommitted-changes", t("Uncommitted changes")),
                ("tracked-changes", t("Edited tracked files")),
            ]),
            FIT,
            theme,
            cx,
            |this, value, cx| save(this, KEY, value, cx),
        ));
    if differs {
        row = row.status(t("Mixed across selected machines"));
    }
    row.render(theme)
}

/// Every machine a change goes to has it.
pub(super) fn supported(view: &SettingsView, capability: &str, cx: &Context<SettingsView>) -> bool {
    let host = view.host.read(cx);
    (view.targets(cx).iter()).all(|key| host.machine(*key).supports(capability))
}

/// `StorageCleanupSections`.
pub fn sections(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let heading = t("Artifacts and logs");
    let mut sections = if supported(view, STORAGE, cx) {
        let captures = retention(view, "browserArtifactsAfterDays", 1, theme, window, cx);
        let logs = retention(view, "logsAfterDays", 1, theme, window, cx);
        let rows = vec![
            rule_row(
                view,
                "browserArtifactsAfterDays",
                t("Delete old browser artifacts"),
                t(
                    "Delete saved browser captures after this many days. Older capture links will no longer open.",
                ),
                captures,
                theme,
                cx,
            ),
            rule_row(
                view,
                "logsAfterDays",
                t("Delete old rotated logs"),
                t("Delete inactive rotated log files after this many days. Current logs are kept."),
                logs,
                theme,
                cx,
            ),
        ];
        vec![page_section("storage-artifacts", heading, rows, theme)]
    } else {
        let id = "storage-artifacts";
        vec![super::maintenance::cleanup_unavailable(
            id,
            heading,
            CLEANUP_UNSUPPORTED,
            theme,
        )]
    };
    if supported(view, STORAGE, cx) {
        sections.extend(cleanup(view, theme, cx));
    }
    sections.extend(database(view, theme, cx));
    sections
}

/// The machines in scope with a capability, by name.
fn machines(
    view: &SettingsView,
    capability: &str,
    cx: &Context<SettingsView>,
) -> Vec<(ServerKey, String)> {
    let host = view.host.read(cx);
    (view.targets(cx).into_iter())
        .filter(|key| host.machine(*key).supports(capability))
        .map(|key| (key, host.machine(key).environment_label().to_owned()))
        .collect()
}

fn report_key(machine: ServerKey) -> String {
    format!("storage-cleanup:{machine:?}")
}

/// `hasRules`: something would be cleaned up on this machine.
fn has_rules(settings: &Value) -> bool {
    let set = |rules: &Value, key: &str| match &rules[key] {
        Value::Bool(on) => *on,
        value => !value.is_null(),
    };
    let worktrees = |rules: &Value| {
        [
            "worktreeAfterDays",
            "worktreeSettledAfterDays",
            "worktreeOnMerge",
            "worktreeOnDelete",
            "worktreeUnchanged",
        ]
        .iter()
        .any(|key| set(rules, key))
    };
    let storage = &settings[STORAGE];
    let own = &settings["worktreeCleanup"];
    let machine = match own["mode"].as_str() {
        Some("custom") => worktrees(&own["rules"]),
        Some("off") => false,
        _ => worktrees(storage),
    };
    let projects = settings["projectSettingsOverrides"].as_object();
    machine
        || set(storage, "browserArtifactsAfterDays")
        || set(storage, "logsAfterDays")
        || projects.is_some_and(|projects| {
            projects.values().any(|project| {
                let cleanup = &project["worktreeCleanup"];
                cleanup["mode"] == "custom" && worktrees(&cleanup["rules"])
            })
        })
}

fn last_run(report: &Value) -> String {
    let when = report["finishedAt"].as_str().unwrap_or_default();
    let when = crate::time::relative_ago(when, crate::time::now());
    let bytes = diagnostics::bytes(report["bytesFreed"].as_f64().unwrap_or_default());
    match report["counts"]["failed"].as_u64().unwrap_or_default() {
        0 => tr!("Last run {when}. {bytes} recovered.", when, bytes),
        count => tr!(
            "Last run {when}. {bytes} recovered. {count} items couldn't be removed.",
            when,
            bytes,
            count
        ),
    }
}

fn counts(report: &Value) -> String {
    let count = |key: &str| report["counts"][key].as_u64().unwrap_or_default();
    let (removed, kept) = (count("removed"), count("kept"));
    match count("failed") {
        0 => tr!("{removed} removed, {kept} kept", removed, kept),
        failed => tr!(
            "{removed} removed, {kept} kept, {failed} failed",
            removed,
            kept,
            failed
        ),
    }
}

/// `lastRunSummary`.
fn summary(entries: &[(&str, String)], machines: usize) -> String {
    let Some((_, first)) = entries.first() else {
        return String::new();
    };
    if machines <= 1 {
        return first.clone();
    }
    if entries.len() == machines && entries.iter().all(|(_, counts)| counts == first) {
        return tr!("{counts} on every machine", counts = first);
    }
    let named = entries
        .iter()
        .map(|(label, counts)| format!("{label}: {counts}"));
    named.collect::<Vec<_>>().join(" · ")
}

/// `CleanupSection`.
fn cleanup(
    view: &mut SettingsView,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Option<AnyElement> {
    let machines = machines(view, "storageCleanupRun", cx);
    if machines.is_empty() {
        return None;
    }
    for (machine, _) in &machines {
        let key = report_key(*machine);
        view.load_stream_on(
            *machine,
            &key,
            "server.getStorageCleanupReport",
            json!({}),
            cx,
        );
    }
    let host = view.host.read(cx);
    let allowed: Vec<ServerKey> = machines
        .iter()
        .map(|(machine, _)| *machine)
        .filter(|machine| !host.machine(*machine).grants.deny("orchestration:operate"))
        .collect();
    let rules = (machines.iter()).any(|(key, _)| has_rules(&host.machine(*key).server_settings));
    let reports: Vec<(&str, Option<&Value>, String)> = machines
        .iter()
        .map(|(machine, label)| {
            let (report, line) = match view.data.get(&report_key(*machine)) {
                Some(Load::Ready(report)) if !report.is_null() => (Some(report), last_run(report)),
                Some(Load::Ready(_)) => (None, t("Cleanup hasn't run yet.").to_owned()),
                Some(Load::Failed(_)) => (None, t("Could not load the last run.").to_owned()),
                Some(Load::Loading) | None => (None, t("Loading last run…").to_owned()),
            };
            (label.as_str(), report, line)
        })
        .collect();
    let lines: Vec<String> = if rules {
        let many = machines.len() > 1;
        reports
            .iter()
            .map(|(label, _, line)| {
                if many {
                    format!("{label}: {line}")
                } else {
                    line.clone()
                }
            })
            .collect()
    } else {
        vec![t("Turn on a cleanup rule to use this.").to_owned()]
    };
    let pending = view.scratch.contains_key("storage-cleanup");
    let locked = pending || !rules || allowed.is_empty();
    let label = if pending {
        t("Deleting…")
    } else {
        t("Delete now")
    };
    let button = widgets::outline_button("storage-delete-now", None, label, false, theme)
        .when(locked, |button| button.opacity(0.64).cursor_default())
        .when(!locked, |button| {
            button.on_click(cx.listener(move |this, _, _, cx| run(this, allowed.clone(), cx)))
        });
    let now = Row::new(title("storage-delete-now"))
        .description_element(div().flex().flex_col().children(lines))
        .control(button)
        .render(theme);
    let ran: Vec<(&str, &Value)> = reports
        .iter()
        .filter_map(|(label, report, _)| Some((*label, (*report)?)))
        .collect();
    let results = (!ran.is_empty()).then(|| {
        let said: Vec<_> = ran
            .iter()
            .map(|(label, report)| (*label, counts(report)))
            .collect();
        let open = view.unfolded.contains("storage-cleanup-last-run");
        let rows = ran.iter().filter(|_| open);
        let rows = rows.flat_map(|(label, report)| results(label, report, theme));
        folded(
            t("Last run"),
            summary(&said, view.targets(cx).len()),
            open,
            rows.collect(),
            theme,
            cx,
        )
    });
    let body = div()
        .flex()
        .flex_col()
        .gap(dp(4.))
        .child(widgets::group(vec![now], theme))
        .children(results);
    let id = "storage-cleanup";
    let section = widgets::section(id, t("Cleanup"), None, None, body, theme);
    Some(section.into_any_element())
}

/// `FoldedSettingsSection` with its header inside.
fn folded(
    heading: &'static str,
    summary: String,
    open: bool,
    rows: Vec<AnyElement>,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let head = div()
        .id("storage-cleanup-last-run")
        .flex()
        .items_center()
        .gap_2()
        .min_h(dp(44.))
        .px_4()
        .py_2()
        .cursor_pointer()
        .on_click(cx.listener(|this, _, _, cx| {
            this.toggle_fold("storage-cleanup-last-run", cx);
        }))
        .child(icon(
            if open {
                "chevron-down"
            } else {
                "chevron-right"
            },
            dp(16.),
            theme.muted_foreground,
        ))
        .child(
            div()
                .flex_none()
                .text_sm()
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child(heading),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(summary),
        );
    let mut all = vec![widgets::tabbed(head, theme).into_any_element()];
    all.extend(rows);
    widgets::group(all, theme).into_any_element()
}

/// `CleanupResults`.
fn results(machine: &str, report: &Value, theme: &Theme) -> Vec<AnyElement> {
    let entries = report["entries"].as_array().map_or(&[][..], Vec::as_slice);
    let mut rows: Vec<AnyElement> = entries
        .iter()
        .map(|entry| result_row(machine, entry, theme))
        .collect();
    let omitted = report["omittedCount"].as_u64().unwrap_or_default();
    let note = |words: String| {
        div()
            .px_4()
            .py(dp(10.))
            .text_xs()
            .line_height(dp(16.))
            .text_color(theme.muted_foreground)
            .child(words)
            .into_any_element()
    };
    if omitted > 0 {
        rows.push(note(tr!(
            "{environment}: {count} more results.",
            environment = machine,
            count = omitted
        )));
    } else if entries.is_empty() {
        rows.push(note(tr!("{}: Nothing needed cleanup.", _ = machine)));
    }
    rows
}

fn result_row(machine: &str, entry: &Value, theme: &Theme) -> AnyElement {
    let text = |key: &str| entry[key].as_str().filter(|text| !text.is_empty());
    let path = text("path");
    let name = match entry["kind"].as_str() {
        Some("worktree") if entry["threadId"].is_null() => path,
        Some("worktree") => path.and_then(|path| {
            let mut parts = path.rsplit(['/', '\\']);
            parts.find(|part| !part.is_empty())
        }),
        Some("logs") => Some(t("Rotated logs")),
        _ => Some(t("Browser artifacts")),
    };
    let fact = |label: &'static str, value: &str, code: bool, bright: bool| {
        div()
            .flex()
            .gap_3()
            .child(div().flex_none().w(dp(52.)).child(label))
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .when(bright, |value| {
                        value.text_color(theme.foreground.opacity(0.8))
                    })
                    .when(code, |value| value.font_family(crate::prefs::mono_font()))
                    .child(value.to_owned()),
            )
    };
    let facts = div()
        .flex()
        .flex_col()
        .gap_1()
        .pl_3()
        .border_l_1()
        .border_color(widgets::fade(theme.border, 0.6))
        .child(fact(t("Machine"), machine, false, true))
        .children(text("projectPath").map(|path| fact(t("Project"), path, true, true)))
        .children(path.map(|path| fact(t("Folder"), path, true, true)))
        .children(text("threadTitle").map(|title| fact(t("Thread"), title, false, false)));
    let failed = entry["outcome"] == "failed";
    let description = div()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .when(failed, |reason| reason.text_color(theme.destructive))
                .child(text("reason").unwrap_or_default().to_owned()),
        )
        .child(facts);
    let bytes = entry["bytes"].as_f64();
    let mut size = Vec::new();
    if entry["outcome"] == "removed" || entry["outcome"] == "kept" && bytes.is_some() {
        if entry["kind"] != "worktree"
            && let Some(files) = entry["files"].as_u64()
        {
            let files = usize::try_from(files).unwrap_or(usize::MAX);
            size.push(counted(files, "{n} file", "{n} files"));
        }
        size.extend(bytes.map(diagnostics::bytes));
    }
    let row = Row::new(name.unwrap_or(t("Worktrees")).to_owned()).description_element(description);
    if size.is_empty() {
        return row.render(theme);
    }
    row.control(
        div()
            .text_xs()
            .text_color(theme.muted_foreground)
            .child(size.join(" · ")),
    )
    .render(theme)
}

/// `deleteNow`: a sweep on every machine in scope that allows it.
fn run(view: &mut SettingsView, machines: Vec<ServerKey>, cx: &mut Context<SettingsView>) {
    view.scratch
        .insert("storage-cleanup".into(), machines.len().into());
    cx.notify();
    let this = cx.weak_entity();
    view.host.update(cx, |host, cx| {
        for machine in machines {
            let this = this.clone();
            let label = host.machine(machine).environment_label().to_owned();
            let method = "server.runStorageCleanup";
            host.rpc_on(machine, method, json!({}), cx, move |_, result, cx| {
                let failure = match &result {
                    Ok(report) => {
                        let entries = report["entries"].as_array();
                        let failed = entries.into_iter().flatten();
                        let mut failed = failed.filter(|entry| entry["outcome"] == "failed");
                        failed.next().map(|entry| {
                            let reason = entry["reason"].as_str().unwrap_or_default();
                            (tr!("Cleanup failed on {label}", label), reason.to_owned())
                        })
                    }
                    Err(error) => {
                        let title = tr!("Could not run cleanup on {label}", label);
                        Some((title, error.clone()))
                    }
                };
                if let Some((title, reason)) = failure {
                    crate::toast::show(Toast::new(Kind::Error, title).description(reason), cx);
                }
                cx.defer(move |cx| {
                    let _ = this.update(cx, |view, cx| {
                        let waiting = view.scratch.get("storage-cleanup");
                        match waiting.and_then(Value::as_u64).unwrap_or(1) {
                            0 | 1 => drop(view.scratch.remove("storage-cleanup")),
                            left => {
                                let left = Value::from(left - 1);
                                view.scratch.insert("storage-cleanup".into(), left);
                            }
                        }
                        if let Ok(report) = result {
                            view.data.insert(report_key(machine), Load::Ready(report));
                        }
                        cx.notify();
                    });
                });
            });
        }
    });
}

/// `DatabaseStorageNotice`: machines whose database still holds a GiB or more of freed pages.
fn database(
    view: &mut SettingsView,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Option<AnyElement> {
    let machines = machines(view, "databaseStorage", cx);
    let key = |machine: ServerKey| format!("database-storage:{machine:?}");
    for (machine, _) in &machines {
        view.load_stream_on(
            *machine,
            &key(*machine),
            "server.getDatabaseStorage",
            json!({}),
            cx,
        );
    }
    let dismissed = store::client_value(DISMISSED, cx);
    let host = view.host.read(cx);
    let mut shown: Vec<(ServerKey, String, String, Value, bool)> = machines
        .into_iter()
        .filter_map(|(machine, label)| {
            let Some(Load::Ready(status)) = view.data.get(&key(machine)) else {
                return None;
            };
            let id = host.machine(machine).environment_id()?.to_owned();
            let held = status["reclaimableBytes"].as_f64()?;
            let hidden = (dismissed.as_array().into_iter().flatten()).any(|known| *known == *id);
            if hidden || status["incrementalVacuumEnabled"] == true || held < GIB {
                return None;
            }
            let may = !host.machine(machine).grants.deny("orchestration:operate");
            let here = may && status["canReclaim"] == true;
            Some((machine, label, id, status.clone(), here))
        })
        .collect();
    if shown.is_empty() {
        return None;
    }
    let held = |status: &Value| status["reclaimableBytes"].as_f64().unwrap_or_default();
    shown.sort_by(|a, b| held(&b.3).total_cmp(&held(&a.3)));
    let mut rows = vec![
        Row::new(t("Reclaim freed database space"))
            .description(if shown.iter().all(|row| row.4) {
                t("These databases still hold space freed by history cleanup.")
            } else {
                t("These databases still hold space freed by history cleanup. Run the command on each machine to reclaim it. It restarts the background service. Quit the desktop app first if it hosts the environment.")
            })
            .render(theme),
    ];
    for (machine, label, id, status, here) in shown {
        rows.push(freed(view, machine, label, id, &status, here, theme, cx));
    }
    Some(page_section("storage-database", t("Database"), rows, theme))
}

#[allow(clippy::too_many_arguments)]
fn freed(
    view: &SettingsView,
    machine: ServerKey,
    label: String,
    id: String,
    status: &Value,
    here: bool,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let held = status["reclaimableBytes"].as_f64().unwrap_or_default();
    let all = status["databaseBytes"].as_f64().unwrap_or_default();
    let amount = format!("{} GiB", crate::locale::tenths(held / GIB));
    // `databaseReclaimMinutes`.
    let minutes = ((all - held) / GIB / 2.).ceil().max(1.) as i64;
    let name = tr!("{amount} on {environment}", amount, environment = label);
    let dismiss = widgets::ghost_button(
        SharedString::from(format!("dismiss-{id}")),
        None,
        Some(t("Dismiss").into()),
        24.,
        theme,
    )
    .on_click(cx.listener(move |_, _, _, cx| {
        let mut known = store::client_value(DISMISSED, cx);
        if !known.is_array() {
            known = json!([]);
        }
        if let Some(known) = known.as_array_mut() {
            known.push(Value::from(id.clone()));
        }
        store::set_client(vec![(DISMISSED.into(), known)], cx);
        cx.notify();
    }));
    let buttons = |first: AnyElement| {
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(dp(6.))
            .child(first)
            .child(dismiss)
    };
    if !here {
        let command = status["compactCommand"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let copied = command.clone();
        let copy = widgets::outline_button("copy-command", None, t("Copy command"), true, theme)
            .on_click(move |_, _, cx| {
                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(copied.clone()));
            });
        return Row::new(name)
            .description_element(div().font_family(crate::prefs::mono_font()).child(command))
            .control(buttons(copy.into_any_element()))
            .render(theme);
    }
    let waiting = format!("reclaim:{machine:?}");
    let failure = status["reclaimFailure"].as_str();
    let restarting = failure.is_none() && view.scratch.contains_key(&waiting);
    let title = tr!("Reclaim {} on {}?", _ = amount, _ = label);
    let words = tr!(
        "T3 Code on {} stops, rebuilds its database, and starts again. It will be offline for about {} min. Running agents stop when it restarts.",
        _ = label,
        _ = minutes
    );
    let button = widgets::outline_button(
        "reclaim",
        None,
        if restarting {
            t("Restarting…")
        } else {
            t("Reclaim")
        },
        true,
        theme,
    )
    .when(restarting, |button| button.opacity(0.64).cursor_default())
    .when(!restarting, |button| {
        button.on_click(cx.listener(move |this, _, _, cx| {
            let (label, amount, waiting) = (label.clone(), amount.clone(), waiting.clone());
            this.confirm_as(
                title.clone(),
                words.clone(),
                t("Restart and reclaim"),
                move |view, cx| {
                    let ask = (label.clone(), amount.clone(), waiting.clone());
                    reclaim(view, machine, ask, minutes, cx);
                },
                cx,
            );
        }))
    });
    Row::new(name)
        .description(match failure {
            None => tr!(
                "Restarts T3 Code there. It will be offline for about {minutes} min.",
                minutes
            ),
            Some(reason) => tr!("The last attempt failed: {reason}", reason),
        })
        .control(buttons(button.into_any_element()))
        .render(theme)
}

fn reclaim(
    view: &mut SettingsView,
    machine: ServerKey,
    (label, amount, waiting): (String, String, String),
    minutes: i64,
    cx: &mut Context<SettingsView>,
) {
    view.scratch.insert(waiting.clone(), Value::Bool(true));
    cx.notify();
    let this = cx.weak_entity();
    let method = "server.reclaimDatabaseSpace";
    view.host.update(cx, |host, cx| {
        host.rpc_on(machine, method, json!({}), cx, move |_, result, cx| {
            let toast = match result {
                Ok(_) => Toast::new(
                    Kind::Success,
                    tr!(
                        "Reclaiming {amount} on {environment}",
                        amount,
                        environment = label
                    ),
                )
                .description(tr!(
                    "T3 Code there restarts and is back in about {minutes} min.",
                    minutes
                )),
                Err(error) => {
                    cx.defer(move |cx| {
                        let _ = this.update(cx, |view, cx| {
                            view.scratch.remove(&waiting);
                            cx.notify();
                        });
                    });
                    let title = tr!(
                        "Could not reclaim space on {environment}",
                        environment = label
                    );
                    Toast::new(Kind::Error, title).description(error)
                }
            };
            crate::toast::show(toast, cx);
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rule_of_the_machine_or_of_one_project_lets_a_cleanup_run() {
        let off = json!({ "logsAfterDays": null, "worktreeOnMerge": false });
        assert!(!has_rules(&json!({ STORAGE: off })));
        assert!(has_rules(&json!({ STORAGE: { "worktreeAfterDays": 0 } })));
        assert!(!has_rules(&json!({
            STORAGE: { "worktreeOnMerge": true },
            "worktreeCleanup": { "mode": "off" },
        })));
        assert!(has_rules(&json!({
            STORAGE: off,
            "projectSettingsOverrides": {
                "p": { "worktreeCleanup": { "mode": "custom", "rules": { "worktreeOnDelete": true } } },
            },
        })));
    }
}
