//! The task editor (`ScheduledTaskEditorDialog` / `ScheduledTaskEditorForm`): "New task", a row's
//! "Edit" and a template's "Use template" open it over the settings modal. The draft lives in
//! `dialog-sched-*` scratch keys, so closing the dialog drops it.

use std::cell::RefCell;

use gpui_kit::component::Sizable as _;
use gpui_kit::component::input::{InputEvent, Textarea, TextareaState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, ClickEvent, ClipboardItem, Context, Entity, FontWeight, Hsla, InteractiveElement,
    IntoElement, ParentElement, SharedString, StatefulInteractiveElement, Styled, Window, deferred,
    div, px,
};
use gpui_kit::{AppContext as _, Focusable as _};
use serde_json::{Value, json};

use super::scheduled_tasks::{KEY, TEMPLATES, zone_label};
use super::{dialogs, wizard};
use crate::i18n::t;
use crate::menu;
use crate::prefs::dp;
use crate::settings::{Load, SettingsView, widgets};
use crate::theme::{Theme, radius};
use crate::ui::icon;

pub const DIALOG: &str = "scheduled-editor";

const TASK: &str = "dialog-sched-task";
const EDITING: &str = "dialog-sched-editing";
const TITLE: &str = "dialog-sched-title";
const PROMPT: &str = "dialog-sched-prompt";
const PROMPT_READY: &str = "dialog-sched-prompt-ready";
const MODE: &str = "dialog-sched-mode";
const INTERVAL: &str = "dialog-sched-interval";
const TIME: &str = "dialog-sched-time";
const RUN_AT: &str = "dialog-sched-run-at";
const SAVED_RUN_AT: &str = "dialog-sched-saved-run-at";
const WEEKDAYS: &str = "dialog-sched-weekdays";
const ENABLED: &str = "dialog-sched-enabled";
const PROJECT: &str = "dialog-sched-project";
const THREAD: &str = "dialog-sched-thread";
const SAVED_THREAD: &str = "dialog-sched-saved-thread";
const THREAD_MODE: &str = "dialog-sched-thread-mode";
const WORKSPACE: &str = "dialog-sched-workspace";
const BASE_REF: &str = "dialog-sched-base-ref";
const ORIGIN: &str = "dialog-sched-origin";
const CHECKOUT: &str = "dialog-sched-checkout";
const MODEL: &str = "dialog-sched-model";
const RUNTIME: &str = "dialog-sched-runtime";
const INTERACTION: &str = "dialog-sched-interaction";
const GATE: &str = "dialog-sched-gate";
const SIG_ENABLED: &str = "dialog-sched-sig-enabled";
const SIG_HEADER: &str = "dialog-sched-sig-header";
const SIG_ENCODING: &str = "dialog-sched-sig-encoding";
const SIG_PREFIX: &str = "dialog-sched-sig-prefix";
const SIG_SECRET: &str = "dialog-sched-sig-secret";
const MAX_AGE: &str = "dialog-sched-max-age";
const REPLAY: &str = "dialog-sched-replay";
const COALESCE: &str = "dialog-sched-coalesce";
const COALESCE_WINDOW: &str = "dialog-sched-coalesce-window";
const FILTERS: &str = "dialog-sched-filters";
const SAVED_FILTERS: &str = "dialog-sched-saved-filters";
const FILTER_SEQ: &str = "dialog-sched-filter-seq";
const SAVING: &str = "dialog-sched-saving";
const REFS: &str = "dialog-sched-refs";
const REFS_CWD: &str = "dialog-sched-refs-cwd";
const COPIED: &str = "dialog-sched-copied";
const ROTATING: &str = "dialog-sched-rotating";
const BRANCH_SEARCH: &str = "dialog-sched-branch-search";
const THREAD_SEARCH: &str = "dialog-sched-thread-search";

const DEFAULT_WEBHOOK_PROMPT: &str = "Handle this webhook:\n{{body}}";
const MIN_INTERVAL_MS: f64 = 60_000.;
const MAX_WEBHOOK_DELIVERY_AGE_MINUTES: i64 = 24 * 60;
const MAX_WEBHOOK_FILTERS: usize = 16;

/// `WEBHOOK_FILTER_OPS`.
const FILTER_OPS: [(&str, &str); 5] = [
    ("equals", "equals"),
    ("notEquals", "does not equal"),
    ("in", "is one of"),
    ("startsWith", "starts with"),
    ("exists", "exists"),
];

/// `THREAD_MODE_LABELS`.
const THREAD_MODES: [(&str, &str); 3] = [
    ("new_thread", "New thread each run"),
    ("continue", "One thread, continuing the conversation"),
    ("fresh_session", "One thread, fresh session each run"),
];

/// `WORKSPACE_MODE_LABELS`, in the select's order.
const WORKSPACE_MODES: [(&str, &str); 3] = [
    ("worktree", "Create a new worktree"),
    ("root", "Use the project checkout"),
    ("existing_worktree", "Use a specific checkout"),
];

/// `WEEKDAY_ORDER` with `WEEKDAY_SHORT`.
const WEEKDAYS_SHORT: [(i64, &str); 7] = [
    (1, "Mo"),
    (2, "Tu"),
    (3, "We"),
    (4, "Th"),
    (5, "Fr"),
    (6, "Sa"),
    (0, "Su"),
];

thread_local! {
    /// The prompt's textarea; `SettingsView::inputs` only holds single-line fields.
    static PROMPT_STATE: RefCell<Option<Entity<TextareaState>>> = const { RefCell::new(None) };
}

fn text(view: &SettingsView, key: &str) -> String {
    dialogs::text(view, key)
}

fn flag(view: &SettingsView, key: &str) -> bool {
    view.scratch.get(key).and_then(Value::as_bool) == Some(true)
}

fn put(view: &mut SettingsView, key: &str, value: impl Into<Value>) {
    view.scratch.insert(key.to_owned(), value.into());
}

pub fn is_open(view: &SettingsView) -> bool {
    wizard::kind(view).as_deref() == Some(DIALOG)
}

fn reset_dialog(view: &mut SettingsView) {
    view.scratch.retain(|key, _| !key.starts_with("dialog"));
    view.inputs.retain(|key, _| !key.starts_with("dialog-"));
    view.open_menu = None;
}

/// The page's `scheduledTasks.subscribe` snapshot.
fn list(view: &SettingsView) -> Option<&Value> {
    match view.loaded(KEY) {
        Some(Load::Ready(value)) => Some(value),
        _ => None,
    }
}

/// The environment's advertised capability (`serverConfig.environment.capabilities`).
fn capability(view: &SettingsView, name: &str, cx: &gpui_kit::App) -> bool {
    view.session.read(cx).server_config["environment"]["capabilities"][name] == true
}

fn connected(view: &SettingsView, cx: &gpui_kit::App) -> bool {
    let session = view.session.read(cx);
    session.client().is_some() && session.is_connected()
}

#[derive(Clone)]
struct ProjectEntry {
    id: String,
    title: String,
    root: String,
    pinned: bool,
    archived: bool,
    default_model: Option<Value>,
}

/// The projects the scope allows (`matchesScheduledTaskScope`).
fn scoped_projects(view: &SettingsView, cx: &gpui_kit::App) -> Vec<ProjectEntry> {
    let set = |value: Option<&Value>| value.is_some_and(|value| !value.is_null());
    view.session
        .read(cx)
        .shell
        .projects
        .iter()
        .filter(|project| {
            view.selected_project
                .as_deref()
                .is_none_or(|selected| project.id == selected)
        })
        .map(|project| ProjectEntry {
            id: project.id.clone(),
            title: project.title.clone(),
            root: project.workspace_root.clone(),
            pinned: set(project.extra.get("pinnedAt")),
            archived: set(project.extra.get("archivedAt")),
            default_model: project
                .default_model_selection
                .as_ref()
                .and_then(|selection| serde_json::to_value(selection).ok()),
        })
        .collect()
}

/// `defaultScheduledTaskProjectId`: a pinned open project, then any open one; an archived one
/// only when Settings is scoped to it.
fn default_project(projects: &[ProjectEntry], scoped: bool) -> String {
    let open: Vec<&ProjectEntry> = projects.iter().filter(|p| !p.archived).collect();
    open.iter()
        .find(|p| p.pinned)
        .or(open.first())
        .copied()
        .or(if scoped { projects.first() } else { None })
        .map(|p| p.id.clone())
        .unwrap_or_default()
}

/// The local wall time of an instant as a `datetime-local` value, shown with a space.
fn local_value(ms: i64) -> String {
    let local = ms.div_euclid(1000) + crate::time::local_offset();
    let (year, month, day) = crate::time::civil_from_days(local.div_euclid(86_400));
    let seconds = local.rem_euclid(86_400);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}",
        seconds / 3600,
        seconds % 3600 / 60
    )
}

/// Reads `YYYY-MM-DD HH:MM` (or with `T`) as local time.
fn parse_local(text: &str) -> Option<i64> {
    let text = text.trim();
    let (date, time) = text.split_once(['T', ' '])?;
    let mut date_parts = date.split('-');
    let year: i64 = date_parts.next()?.parse().ok()?;
    let month: i64 = date_parts.next()?.parse().ok()?;
    let day: i64 = date_parts.next()?.parse().ok()?;
    let (hour, minute) = time.trim().split_once(':')?;
    let (hour, minute): (i64, i64) = (hour.parse().ok()?, minute.parse().ok()?);
    if date_parts.next().is_some() || !(1..=12).contains(&month) || hour > 23 || minute > 59 {
        return None;
    }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days_in = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if day < 1 || day > days_in[(month - 1) as usize] || !(0..10_000).contains(&year) {
        return None;
    }
    let days = crate::time::days_from_civil(year, month, day);
    Some((days * 86_400 + hour * 3600 + minute * 60 - crate::time::local_offset()) * 1000)
}

/// `nextLocalHour`.
fn next_local_hour(now_ms: i64) -> i64 {
    let offset = crate::time::local_offset() * 1000;
    let local = now_ms + offset;
    (local.div_euclid(3_600_000) + 1) * 3_600_000 - offset
}

/// The JS `String(number)` of a minute count.
fn number_text(value: f64) -> String {
    if value.fract() == 0. && value.abs() < 1e15 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

/// `TimeOfDay`'s pattern, which a native time input guarantees on the web.
fn valid_time(text: &str) -> bool {
    text.split_once(':').is_some_and(|(h, m)| {
        (1..=2).contains(&h.len())
            && h.parse::<u8>().is_ok_and(|h| h < 24)
            && m.len() == 2
            && m.parse::<u8>().is_ok_and(|m| m < 60)
    })
}

/// Opens the editor: a task to edit, a `TASK_TEMPLATES` index, or neither for a blank task.
pub fn open(
    view: &mut SettingsView,
    task: Option<Value>,
    template: Option<usize>,
    cx: &mut Context<SettingsView>,
) {
    reset_dialog(view);
    put(view, "dialog", DIALOG);
    put(view, SIG_HEADER, "x-hub-signature-256");
    put(view, SIG_ENCODING, "hex");
    put(view, SIG_PREFIX, "sha256=");
    put(view, FILTERS, Value::Array(Vec::new()));
    put(view, SAVED_FILTERS, Value::Array(Vec::new()));
    match task {
        Some(task) => load_task(view, &task),
        None => {
            put(view, ENABLED, true);
            put(view, MODE, "fixed");
            put(view, INTERVAL, "15");
            put(view, TIME, "09:00");
            put(view, WEEKDAYS, json!([1, 2, 3, 4, 5]));
            put(view, THREAD_MODE, "new_thread");
            put(view, WORKSPACE, "worktree");
            put(view, ORIGIN, true);
            put(view, RUNTIME, "full-access");
            put(view, INTERACTION, "default");
            put(view, MODEL, Value::Null);
            put(view, TASK, Value::Null);
            // `TASK_TEMPLATES[].draft`, with the template's title and description as the prompt.
            if let Some(&(_, _, title, description)) = template.and_then(|at| TEMPLATES.get(at)) {
                put(view, TITLE, t(title));
                put(view, PROMPT, t(description));
                match template {
                    Some(0) => {
                        put(view, TIME, "02:00");
                        put(view, WEEKDAYS, json!([0, 1, 2, 3, 4, 5, 6]));
                    }
                    Some(1) => put(view, TIME, "09:30"),
                    _ => {
                        put(view, MODE, "interval");
                        put(view, INTERVAL, "360");
                    }
                }
            }
            let projects = scoped_projects(view, cx);
            let project = default_project(&projects, view.selected_project.is_some());
            put(view, PROJECT, project);
        }
    }
    cx.notify();
}

/// `taskToDraft`.
fn load_task(view: &mut SettingsView, task: &Value) {
    let schedule = &task["schedule"];
    let kind = schedule["type"].as_str().unwrap_or("fixed_time");
    put(view, TASK, task.clone());
    put(view, EDITING, task["id"].clone());
    put(view, TITLE, task["title"].as_str().unwrap_or_default());
    put(view, PROMPT, task["prompt"].as_str().unwrap_or_default());
    put(view, ENABLED, task["enabled"].as_bool().unwrap_or(false));
    put(
        view,
        MODE,
        if kind == "fixed_time" { "fixed" } else { kind },
    );
    put(
        view,
        INTERVAL,
        if kind == "interval" {
            number_text((schedule["everyMs"].as_f64().unwrap_or(0.) / 60_000.).max(1.))
        } else {
            "15".into()
        },
    );
    put(
        view,
        TIME,
        if kind == "fixed_time" {
            format!("{:0>5}", schedule["timeOfDay"].as_str().unwrap_or_default())
        } else {
            "09:00".into()
        },
    );
    let run_at = schedule["runAt"].as_str().filter(|_| kind == "once");
    put(
        view,
        RUN_AT,
        run_at
            .and_then(crate::time::parse_iso_ms)
            .map(local_value)
            .unwrap_or_default(),
    );
    put(view, SAVED_RUN_AT, run_at.unwrap_or_default());
    let weekdays: Vec<i64> = schedule["weekdays"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_i64)
        .collect();
    put(
        view,
        WEEKDAYS,
        if kind == "fixed_time" && !weekdays.is_empty() {
            json!(weekdays)
        } else {
            json!([0, 1, 2, 3, 4, 5, 6])
        },
    );
    put(
        view,
        PROJECT,
        task["projectId"].as_str().unwrap_or_default(),
    );
    let thread = task["threadId"].as_str().unwrap_or_default();
    put(view, THREAD, thread);
    put(view, SAVED_THREAD, thread);
    put(
        view,
        THREAD_MODE,
        task["threadMode"].as_str().unwrap_or(if thread.is_empty() {
            "new_thread"
        } else {
            "continue"
        }),
    );
    workspace_draft(view, &task["workspaceStrategy"]);
    put(view, MODEL, task["modelSelection"].clone());
    put(
        view,
        RUNTIME,
        task["runtimeMode"].as_str().unwrap_or("full-access"),
    );
    put(
        view,
        INTERACTION,
        task["interactionMode"].as_str().unwrap_or("default"),
    );
    put(view, GATE, task["gateScript"].as_str().unwrap_or_default());
    let webhook = kind == "webhook";
    let signature = &schedule["signature"];
    if webhook && signature.is_object() {
        put(view, SIG_ENABLED, true);
        put(
            view,
            SIG_HEADER,
            signature["header"].as_str().unwrap_or_default(),
        );
        put(
            view,
            SIG_ENCODING,
            signature["encoding"].as_str().unwrap_or("hex"),
        );
        put(
            view,
            SIG_PREFIX,
            signature["prefix"].as_str().unwrap_or_default(),
        );
    }
    let dedupe = &schedule["dedupe"];
    if webhook {
        put(
            view,
            REPLAY,
            dedupe["replayKey"].as_str().unwrap_or_default(),
        );
        put(
            view,
            COALESCE,
            dedupe["coalesceKey"].as_str().unwrap_or_default(),
        );
        if let Some(window) = dedupe["coalesceWindowSeconds"].as_f64() {
            put(view, COALESCE_WINDOW, number_text(window));
        }
        if let Some(age) = schedule["maxDeliveryAgeMinutes"].as_f64() {
            put(view, MAX_AGE, number_text(age));
        }
        let mut rows = Vec::new();
        let mut saved = Vec::new();
        for filter in schedule["filters"].as_array().into_iter().flatten() {
            let op = filter["op"].as_str().unwrap_or("equals").to_owned();
            let value = match op.as_str() {
                "exists" => String::new(),
                "in" => filter["value"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", "),
                _ => filter["value"].as_str().unwrap_or_default().to_owned(),
            };
            let path = filter["path"].as_str().unwrap_or_default().to_owned();
            let id = next_filter_id(view);
            put(view, &format!("dialog-sched-fpath-{id}"), path.clone());
            put(view, &format!("dialog-sched-fvalue-{id}"), value.clone());
            rows.push(json!({ "id": id, "op": op }));
            saved.push(json!({ "path": path, "op": op, "value": value }));
        }
        put(view, FILTERS, rows);
        put(view, SAVED_FILTERS, saved);
    }
}

fn workspace_draft(view: &mut SettingsView, strategy: &Value) {
    let kind = strategy["type"].as_str().unwrap_or("worktree");
    put(view, WORKSPACE, kind);
    put(
        view,
        BASE_REF,
        if kind == "worktree" {
            strategy["baseRef"].as_str().unwrap_or_default()
        } else {
            ""
        },
    );
    put(
        view,
        ORIGIN,
        if kind == "worktree" {
            strategy["startFromOrigin"].as_bool().unwrap_or(false)
        } else {
            true
        },
    );
    put(
        view,
        CHECKOUT,
        if kind == "existing_worktree" {
            strategy["worktreePath"].as_str().unwrap_or_default()
        } else {
            ""
        },
    );
}

fn next_filter_id(view: &mut SettingsView) -> String {
    let next = view
        .scratch
        .get(FILTER_SEQ)
        .and_then(Value::as_u64)
        .unwrap_or(0)
        + 1;
    put(view, FILTER_SEQ, next);
    format!("f{next}")
}

/// `unbindDraftFromThread`.
fn unbind_thread(view: &mut SettingsView) {
    if text(view, THREAD).is_empty() {
        return;
    }
    put(view, THREAD, "");
    if text(view, WORKSPACE) == "root" {
        put(view, WORKSPACE, "worktree");
        put(view, ORIGIN, true);
    }
}

/// `changeDraftProject`.
fn change_project(view: &mut SettingsView, project: String) {
    if project == text(view, PROJECT) {
        return;
    }
    let saved = view.scratch.get(TASK).cloned().unwrap_or(Value::Null);
    if saved["projectId"].as_str() == Some(project.as_str()) {
        workspace_draft(view, &saved["workspaceStrategy"]);
        put(view, PROJECT, project);
        put(view, THREAD, saved["threadId"].as_str().unwrap_or_default());
        if text(view, THREAD_MODE) == "new_thread" {
            unbind_thread(view);
        }
        return;
    }
    unbind_thread(view);
    put(view, PROJECT, project);
    put(view, BASE_REF, "");
    put(view, CHECKOUT, "");
}

struct FilterRow {
    id: String,
    op: String,
    path: String,
    value: String,
}

fn filter_rows(view: &SettingsView) -> Vec<FilterRow> {
    view.scratch
        .get(FILTERS)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|row| {
            let id = row["id"].as_str().unwrap_or_default().to_owned();
            FilterRow {
                path: text(view, &format!("dialog-sched-fpath-{id}")),
                value: text(view, &format!("dialog-sched-fvalue-{id}")),
                op: row["op"].as_str().unwrap_or("equals").to_owned(),
                id,
            }
        })
        .collect()
}

/// `parseWebhookFilterDrafts`: each row checked against `ScheduledTaskWebhookFilter`.
fn parse_filters(rows: &[FilterRow]) -> Result<Vec<Value>, String> {
    if rows.len() > MAX_WEBHOOK_FILTERS {
        return Err(tr!("Use at most {max} filters.", max = MAX_WEBHOOK_FILTERS));
    }
    let mut filters = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        let number = index + 1;
        let path = row.path.trim();
        let path_ok = ["body", "headers", "query"].iter().any(|root| {
            path.strip_prefix(root)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
        });
        let filter = match row.op.as_str() {
            "exists" if path_ok => Some(json!({ "path": path, "op": "exists" })),
            "exists" => None,
            "in" => {
                let values: Vec<&str> = row
                    .value
                    .split(',')
                    .map(str::trim)
                    .filter(|item| !item.is_empty())
                    .collect();
                (path_ok && !values.is_empty())
                    .then(|| json!({ "path": path, "op": "in", "value": values }))
            }
            op => path_ok.then(|| json!({ "path": path, "op": op, "value": row.value })),
        };
        let Some(filter) = filter else {
            return Err(match row.op.as_str() {
                "exists" => {
                    tr!(
                        "Filter {number} needs a path under body, headers or query.",
                        number
                    )
                }
                "in" => tr!(
                    "Filter {number} needs a path under body, headers or query, and at least one value.",
                    number
                ),
                _ => tr!(
                    "Filter {number} needs a path under body, headers or query, and a value.",
                    number
                ),
            });
        };
        filters.push(filter);
    }
    Ok(filters)
}

/// `webhookFilterDraftsChanged`.
fn filters_changed(view: &SettingsView, rows: &[FilterRow]) -> bool {
    let saved: Vec<Value> = view
        .scratch
        .get(SAVED_FILTERS)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    saved.len() != rows.len()
        || saved.iter().zip(rows).any(|(saved, row)| {
            saved["path"].as_str() != Some(row.path.as_str())
                || saved["op"].as_str() != Some(row.op.as_str())
                || (row.op != "exists" && saved["value"].as_str() != Some(row.value.as_str()))
        })
}

/// `isWebhookDedupeTemplate`.
fn is_dedupe_template(template: &str) -> bool {
    let mut expressions = Vec::new();
    let mut remainder = String::new();
    let mut rest = template;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("{{") {
            let end = after.find(['{', '}']).unwrap_or(after.len());
            if after[end..].starts_with("}}") {
                expressions.push(&after[..end]);
                rest = &after[end + 2..];
                continue;
            }
        }
        let ch = rest.chars().next().unwrap_or_default();
        remainder.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    let valid = |expression: &str| {
        let expression = expression.trim();
        if expression == "request" {
            return true;
        }
        ["body", "headers", "query"].iter().any(|root| {
            expression.strip_prefix(root).is_some_and(|rest| {
                rest.is_empty()
                    || rest.strip_prefix('.').is_some_and(|rest| {
                        rest.split('.')
                            .all(|segment| !segment.trim_start().is_empty())
                    })
            })
        })
    };
    !expressions.is_empty()
        && expressions.iter().all(|expression| valid(expression))
        && !remainder.contains("{{")
        && !remainder.contains("}}")
}

/// `parseMaxDeliveryAge`: `Ok(None)` is no limit, `Err` is not a limit.
fn parse_max_age(text: &str) -> Result<Option<i64>, ()> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    match text.parse::<f64>() {
        Ok(minutes)
            if minutes.fract() == 0.
                && minutes > 0.
                && minutes <= MAX_WEBHOOK_DELIVERY_AGE_MINUTES as f64 =>
        {
            Ok(Some(minutes as i64))
        }
        _ => Err(()),
    }
}

/// `scheduleDraftErrors`.
fn schedule_errors(view: &SettingsView) -> Vec<(&'static str, String)> {
    let invalid_time = |description: &str| vec![(t("Invalid run time"), description.to_owned())];
    match text(view, MODE).as_str() {
        "once" => {
            if parse_local(&text(view, RUN_AT)).is_none() {
                return invalid_time(t("Pick a date and time."));
            }
            Vec::new()
        }
        "fixed" if !valid_time(&text(view, TIME)) => invalid_time(t("Pick a time.")),
        "webhook" => {
            if parse_max_age(&text(view, MAX_AGE)).is_err() {
                return vec![(
                    t("Invalid age limit"),
                    tr!(
                        "Enter whole minutes from 1 to {max}, or leave it blank.",
                        max = MAX_WEBHOOK_DELIVERY_AGE_MINUTES
                    ),
                )];
            }
            let mut errors = Vec::new();
            for (description, value) in [
                (
                    t("Duplicate request key must contain a valid request placeholder."),
                    text(view, REPLAY),
                ),
                (
                    t("Coalesce key must contain a valid request placeholder."),
                    text(view, COALESCE),
                ),
            ] {
                if !value.trim().is_empty() && !is_dedupe_template(value.trim()) {
                    errors.push((t("Invalid webhook settings"), description.to_owned()));
                }
            }
            let window = text(view, COALESCE_WINDOW);
            let window = window.trim();
            if !window.is_empty()
                && !window
                    .parse::<f64>()
                    .is_ok_and(|seconds| seconds.fract() == 0. && (10. ..=3600.).contains(&seconds))
            {
                errors.push((
                    t("Invalid webhook settings"),
                    t("Coalesce window must be whole seconds from 10 to 3600.").into(),
                ));
            }
            errors
        }
        _ => Vec::new(),
    }
}

/// `scheduleFromDraft`.
fn schedule_from_draft(view: &SettingsView) -> Option<Value> {
    if !schedule_errors(view).is_empty() {
        return None;
    }
    match text(view, MODE).as_str() {
        "once" => {
            let run_at = parse_local(&text(view, RUN_AT))?;
            let saved = text(view, SAVED_RUN_AT);
            if crate::time::parse_iso_ms(&saved)
                .is_some_and(|saved| saved.div_euclid(60_000) == run_at.div_euclid(60_000))
            {
                return Some(json!({ "type": "once", "runAt": saved }));
            }
            Some(json!({ "type": "once", "runAt": crate::time::iso_from_ms(run_at) }))
        }
        "webhook" => {
            let max_age = parse_max_age(&text(view, MAX_AGE)).ok()?;
            let replay = text(view, REPLAY).trim().to_owned();
            let coalesce = text(view, COALESCE).trim().to_owned();
            let window = text(view, COALESCE_WINDOW).trim().parse::<i64>().ok();
            let rows = filter_rows(view);
            let filters = parse_filters(&rows).ok()?;
            let secret = text(view, SIG_SECRET).trim().to_owned();
            let signature = if flag(view, SIG_ENABLED) {
                let mut signature = json!({
                    "header": text(view, SIG_HEADER).trim(),
                    "encoding": text(view, SIG_ENCODING),
                    "prefix": text(view, SIG_PREFIX),
                });
                if !secret.is_empty() {
                    signature["secret"] = json!(secret);
                }
                signature
            } else {
                Value::Null
            };
            let mut dedupe = serde_json::Map::new();
            if !replay.is_empty() {
                dedupe.insert("replayKey".into(), json!(replay));
            }
            if !coalesce.is_empty() {
                dedupe.insert("coalesceKey".into(), json!(coalesce));
            }
            if let Some(window) = window {
                dedupe.insert("coalesceWindowSeconds".into(), json!(window));
            }
            let mut schedule = json!({
                "type": "webhook",
                "signature": signature,
                "maxDeliveryAgeMinutes": max_age,
                "dedupe": dedupe,
            });
            if filters_changed(view, &rows) {
                schedule["filters"] = json!(filters);
            }
            Some(schedule)
        }
        "interval" => {
            let ms = (text(view, INTERVAL).trim().parse::<f64>().ok()? * 60_000.).round();
            (ms.is_finite() && ms.abs() < 9e15)
                .then(|| json!({ "type": "interval", "everyMs": ms as i64 }))
        }
        _ => {
            let mut days: Vec<i64> = weekdays(view);
            days.sort_unstable();
            let mut schedule = json!({ "type": "fixed_time", "timeOfDay": text(view, TIME) });
            if !days.is_empty() && days.len() != 7 {
                schedule["weekdays"] = json!(days);
            }
            Some(schedule)
        }
    }
}

fn weekdays(view: &SettingsView) -> Vec<i64> {
    view.scratch
        .get(WEEKDAYS)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_i64)
        .collect()
}

/// A usable provider model as the picker lists it: selection, label, instance.
struct ModelEntry {
    selection: Value,
    label: String,
    instance: String,
}

fn model_entries(view: &SettingsView, cx: &gpui_kit::App) -> Vec<ModelEntry> {
    let session = view.session.read(cx);
    session
        .usable_providers()
        .flat_map(|provider| {
            provider.models.iter().map(move |model| ModelEntry {
                selection: json!({ "instanceId": provider.instance_id, "model": model.slug }),
                label: model.name.clone(),
                instance: provider.instance_id.clone(),
            })
        })
        .collect()
}

/// `scheduledTaskDefaultModel`: the project's default, then the environment's, then the first
/// default model of an available provider.
fn default_model(view: &SettingsView, project: Option<&ProjectEntry>, cx: &gpui_kit::App) -> Value {
    let session = view.session.read(cx);
    let available: Vec<_> = session
        .usable_providers()
        .filter(|provider| provider.auth.status != "unauthenticated")
        .collect();
    let legacy = |model: &t3_client::t3_protocol::config::ServerProviderModel| {
        model.extra.get("isLegacy").and_then(Value::as_bool) == Some(true)
    };
    let configured = project.and_then(|project| project.default_model.clone());
    for selection in [
        configured,
        Some(session.server_settings["defaultModelSelection"].clone()),
    ]
    .into_iter()
    .flatten()
    {
        if available.iter().any(|provider| {
            selection["instanceId"].as_str() == Some(provider.instance_id.as_str())
                && provider
                    .models
                    .iter()
                    .find(|model| selection["model"].as_str() == Some(model.slug.as_str()))
                    .is_none_or(|model| !legacy(model))
        }) {
            return selection;
        }
    }
    let models: Vec<(&str, &str, bool)> = available
        .iter()
        .flat_map(|provider| {
            provider
                .models
                .iter()
                .filter(|model| !legacy(model))
                .map(|model| {
                    (
                        provider.instance_id.as_str(),
                        model.slug.as_str(),
                        model.is_default == Some(true),
                    )
                })
        })
        .collect();
    models
        .iter()
        .find(|(_, _, default)| *default)
        .or(models.first())
        .map(|(instance, model, _)| json!({ "instanceId": instance, "model": model }))
        .unwrap_or(Value::Null)
}

/// The selection a save sends: the draft's when its provider is still on, else the default.
fn active_model(view: &SettingsView, project: Option<&ProjectEntry>, cx: &gpui_kit::App) -> Value {
    let draft = view.scratch.get(MODEL).cloned().unwrap_or(Value::Null);
    let session = view.session.read(cx);
    let enabled = session.providers.iter().any(|provider| {
        session.has_on(provider, None)
            && draft["instanceId"].as_str() == Some(&provider.instance_id)
    });
    if !draft.is_null() && enabled {
        draft
    } else {
        default_model(view, project, cx)
    }
}

/// The form's view of its context: projects, the live task, what the server offers.
struct Form {
    projects: Vec<ProjectEntry>,
    selected_project: Option<ProjectEntry>,
    live_task: Value,
    editing_missing: bool,
    loaded: bool,
    connected: bool,
    offers_once: bool,
    offers_thread_modes: bool,
    offers_gate_scripts: bool,
    base_ref_loading: bool,
    worktree_base_ref: String,
    time_zone: Option<String>,
}

fn context(view: &SettingsView, cx: &gpui_kit::App) -> Form {
    let task = view.scratch.get(TASK).cloned().unwrap_or(Value::Null);
    let draft_project = text(view, PROJECT);
    let mut projects: Vec<ProjectEntry> = scoped_projects(view, cx)
        .into_iter()
        .filter(|project| {
            !project.archived
                || project.id == draft_project
                || task["projectId"].as_str() == Some(project.id.as_str())
        })
        .collect();
    projects.sort_by_key(|project| !project.pinned);
    let selected_id = if draft_project.is_empty() {
        projects.first().map(|p| p.id.clone()).unwrap_or_default()
    } else {
        draft_project
    };
    let selected_project = projects.iter().find(|p| p.id == selected_id).cloned();
    let list = list(view);
    let editing = text(view, EDITING);
    let live_task = match list {
        Some(list) => list["tasks"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|entry| !editing.is_empty() && entry["id"].as_str() == Some(editing.as_str()))
            .cloned()
            .unwrap_or(Value::Null),
        None => task.clone(),
    };
    let editing_missing = !editing.is_empty() && list.is_some() && live_task.is_null();
    let automatic = text(view, WORKSPACE) == "worktree" && text(view, BASE_REF).trim().is_empty();
    let refs = view.scratch.get(REFS);
    let refs_for_project = selected_project
        .as_ref()
        .is_some_and(|project| text(view, REFS_CWD) == project.root);
    let base_ref_loading = automatic
        && selected_project.is_some()
        && !(refs_for_project && refs.is_some_and(|refs| !refs.is_null()));
    let worktree_base_ref = worktree_base_ref(
        &text(view, BASE_REF),
        if refs_for_project { refs } else { None },
    );
    Form {
        offers_once: capability(view, "oneTimeSchedules", cx) || task["schedule"]["type"] == "once",
        offers_thread_modes: capability(view, "scheduledTaskThreadModes", cx),
        offers_gate_scripts: capability(view, "scheduledTaskGateScripts", cx),
        connected: connected(view, cx),
        loaded: list.is_some(),
        time_zone: list.and_then(|list| list["timeZone"].as_str().map(str::to_owned)),
        projects,
        selected_project,
        live_task,
        editing_missing,
        base_ref_loading,
        worktree_base_ref,
    }
}

/// `scheduledTaskWorktreeBaseRef`: an empty base is the default branch, else `main`/`master`.
fn worktree_base_ref(base_ref: &str, refs: Option<&Value>) -> String {
    let picked = base_ref.trim();
    if !picked.is_empty() {
        return picked.to_owned();
    }
    let refs: Vec<&Value> = refs
        .and_then(|refs| refs["refs"].as_array())
        .into_iter()
        .flatten()
        .collect();
    if let Some(default) = refs.iter().find(|r| r["isDefault"] == true) {
        return default["name"].as_str().unwrap_or("main").to_owned();
    }
    for name in ["main", "master"] {
        if let Some(found) = refs.iter().find(|r| {
            r["name"].as_str() == Some(name)
                || r["name"].as_str() == Some(&format!("origin/{name}"))
        }) {
            return found["name"].as_str().unwrap_or(name).to_owned();
        }
    }
    "main".into()
}

/// `vcs.listRefs` for the selected project, once per checkout (`usePaginatedBranches`).
fn ensure_refs(view: &mut SettingsView, cwd: &str, cx: &mut Context<SettingsView>) {
    if text(view, REFS_CWD) == cwd {
        return;
    }
    put(view, REFS_CWD, cwd);
    put(view, REFS, Value::Null);
    let cwd = cwd.to_owned();
    let settings = cx.entity().downgrade();
    view.session.update(cx, |session, cx| {
        session.rpc(
            "vcs.listRefs",
            json!({ "cwd": cwd, "limit": 100 }),
            cx,
            move |_, result, cx| {
                let _ = settings.update(cx, |view, cx| {
                    if text(view, REFS_CWD) != cwd || !is_open(view) {
                        return;
                    }
                    put(
                        view,
                        REFS,
                        result.unwrap_or_else(|_| json!({ "refs": [], "error": true })),
                    );
                    cx.notify();
                });
            },
        );
    });
}

fn report(title: &str, description: impl Into<SharedString>, cx: &mut Context<SettingsView>) {
    crate::toast::show(
        crate::toast::Toast::new(crate::toast::Kind::Error, title.to_owned())
            .description(description),
        cx,
    );
}

/// `submit`: the checks in the web's order, then `scheduledTasks.upsert`.
pub fn save(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    let ctx = context(view, cx);
    if flag(view, SAVING)
        || ctx.editing_missing
        || !ctx.connected
        || !ctx.loaded
        || ctx.base_ref_loading
    {
        return;
    }
    let selection = active_model(view, ctx.selected_project.as_ref(), cx);
    let title = text(view, TITLE).trim().to_owned();
    let prompt = text(view, PROMPT).trim().to_owned();
    if title.is_empty()
        || prompt.is_empty()
        || ctx.selected_project.is_none()
        || selection.is_null()
    {
        report(
            t("Scheduled task is incomplete"),
            t("Add a title, prompt, project, and model."),
            cx,
        );
        return;
    }
    let mode = text(view, MODE);
    if mode == "webhook"
        && let Err(error) = parse_filters(&filter_rows(view))
    {
        report(t("Invalid filter"), error, cx);
        return;
    }
    let Some(schedule) = schedule_from_draft(view) else {
        for (title, description) in schedule_errors(view) {
            report(title, description, cx);
        }
        if mode == "interval" {
            report(
                t("Invalid interval"),
                t("Enter an interval of at least one minute."),
                cx,
            );
        }
        return;
    };
    let has_secret = ctx.live_task["schedule"]["type"] == "webhook"
        && ctx.live_task["webhook"]["hasSecret"] == true;
    let signature = &schedule["signature"];
    if schedule["type"] == "webhook"
        && signature.is_object()
        && (signature["header"].as_str().is_none_or(str::is_empty)
            || (signature.get("secret").is_none() && !has_secret))
    {
        report(
            t("Signing secret is required"),
            t("Enter the signature header and secret."),
            cx,
        );
        return;
    }
    if schedule["type"] == "interval"
        && schedule["everyMs"]
            .as_f64()
            .is_none_or(|ms| !ms.is_finite() || ms < MIN_INTERVAL_MS || ms > 9_007_199_254_740_991.)
    {
        report(
            t("Invalid interval"),
            t("Enter an interval of at least one minute."),
            cx,
        );
        return;
    }
    if schedule["type"] == "once" && !ctx.offers_once {
        report(
            t("Once is not available here"),
            t(
                "This environment runs an older T3 Code. Update it to schedule a one-time task, or pick another schedule.",
            ),
            cx,
        );
        return;
    }
    let workspace = text(view, WORKSPACE);
    let checkout = text(view, CHECKOUT).trim().to_owned();
    if workspace == "existing_worktree" && checkout.is_empty() {
        report(
            t("Checkout path is required"),
            t("Enter the path of the checkout to run in."),
            cx,
        );
        return;
    }
    let strategy = match workspace.as_str() {
        "root" => json!({ "type": "root" }),
        "existing_worktree" => json!({ "type": "existing_worktree", "worktreePath": checkout }),
        _ => json!({
            "type": "worktree",
            "baseRef": ctx.worktree_base_ref,
            "startFromOrigin": flag(view, ORIGIN),
        }),
    };
    let thread = text(view, THREAD);
    let mut input = json!({
        "title": title,
        "prompt": prompt,
        "enabled": flag(view, ENABLED),
        "schedule": schedule,
        "projectId": ctx.selected_project.as_ref().map(|p| p.id.clone()),
        "threadId": if thread.is_empty() { Value::Null } else { json!(thread) },
        "workspaceStrategy": strategy,
        "modelSelection": selection,
        "runtimeMode": text(view, RUNTIME),
        "interactionMode": text(view, INTERACTION),
        "creationSource": "web",
    });
    let editing = text(view, EDITING);
    if !editing.is_empty() {
        input["id"] = json!(editing);
        input["requireExisting"] = json!(true);
    }
    if thread.is_empty() && !text(view, SAVED_THREAD).is_empty() {
        input["unbindThread"] = json!(true);
    }
    if ctx.offers_thread_modes {
        input["threadMode"] = json!(text(view, THREAD_MODE));
    }
    if ctx.offers_gate_scripts {
        let gate = text(view, GATE).trim().to_owned();
        input["gateScript"] = if gate.is_empty() {
            Value::Null
        } else {
            json!(gate)
        };
    }
    put(view, SAVING, true);
    cx.notify();
    let settings = cx.entity().downgrade();
    view.session.update(cx, |session, cx| {
        session.rpc("scheduledTasks.upsert", input, cx, move |_, result, cx| {
            // Re-reading the list subscribes through the session, which is mid-update here.
            cx.defer(move |cx| {
                let _ = settings.update(cx, |view, cx| {
                    view.scratch.remove(SAVING);
                    match result {
                        Err(error) => report(t("Could not save scheduled task"), error, cx),
                        Ok(_) => {
                            if is_open(view) {
                                wizard::close(view, cx);
                            }
                            view.data.remove(KEY);
                            super::opened(view, cx);
                        }
                    }
                    cx.notify();
                });
            });
        });
    });
}

/// `Label` (`text-sm/4 font-medium`).
pub(super) fn label(text: impl Into<SharedString>, theme: &Theme) -> gpui_kit::Div {
    div()
        .text_sm()
        .line_height(dp(16.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.foreground)
        .child(text.into())
}

pub(super) fn text_sm(text: impl Into<SharedString>, color: Hsla) -> gpui_kit::Div {
    div()
        .text_sm()
        .line_height(dp(20.))
        .text_color(color)
        .child(text.into())
}

pub(super) fn text_xs(text: impl Into<SharedString>, color: Hsla) -> gpui_kit::Div {
    div()
        .text_xs()
        .line_height(dp(16.))
        .text_color(color)
        .child(text.into())
}

/// `Field`: the label (with an optional hint on the right) over its control.
fn field(
    label_text: &str,
    hint: Option<&str>,
    control: impl IntoElement,
    theme: &Theme,
) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(dp(6.))
        .child(
            label(label_text.to_owned(), theme)
                .flex()
                .items_baseline()
                .justify_between()
                .children(hint.map(|hint| {
                    div()
                        .font_weight(FontWeight::NORMAL)
                        .text_size(dp(11.))
                        .text_color(widgets::fade(theme.muted_foreground, 0.8))
                        .child(hint.to_owned())
                })),
        )
        .child(control)
        .into_any_element()
}

/// A `Field` around a Base UI select: its hidden form input is the last child, so `space-y-1.5`
/// leaves 6px under the trigger too.
fn select_field(label_text: &str, control: impl IntoElement, theme: &Theme) -> AnyElement {
    div()
        .pb(dp(6.))
        .child(field(label_text, None, control, theme))
        .into_any_element()
}

/// `DialogPanel` between a header and a bordered footer: `p-6 pt-1`, scrolling.
pub(super) fn panel(id: &str, content: impl IntoElement) -> AnyElement {
    div()
        .id(SharedString::from(id.to_owned()))
        .flex()
        .flex_col()
        .min_h_0()
        .flex_shrink(1.)
        .overflow_y_scroll()
        .child(div().px_6().pt_1().pb_6().child(content))
        .into_any_element()
}

/// `Select` with `SelectTrigger size="sm"`, its list opened over the trigger with the picked
/// item aligned to it (Base UI's `alignItemWithTrigger`).
#[allow(clippy::too_many_arguments)]
pub(super) fn select(
    view: &SettingsView,
    id: &str,
    lead: Option<AnyElement>,
    label: SharedString,
    options: Vec<(String, SharedString, Option<SharedString>)>,
    current: &str,
    disabled: bool,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
    on_pick: impl Fn(&mut SettingsView, String, &mut Window, &mut Context<SettingsView>)
    + Clone
    + 'static,
) -> AnyElement {
    let menu_id = SharedString::from(format!("{id}-select"));
    let open = !disabled && view.open_menu.as_ref() == Some(&menu_id);
    let trigger = widgets::select_trigger(menu_id.clone(), lead, label, 0., theme)
        .w_full()
        .when(disabled, |trigger| trigger.opacity(0.64).cursor_default())
        .when(!disabled, |trigger| {
            trigger.on_click(cx.listener({
                let menu_id = menu_id.clone();
                move |this, _, _, cx| this.toggle_menu(menu_id.clone(), cx)
            }))
        });
    let popup = open.then(|| {
        let at = options
            .iter()
            .position(|(value, _, _)| value == current)
            .unwrap_or(0);
        let selected_bg = theme.foreground.opacity(0.08);
        let hover = theme.accent;
        let rows: Vec<AnyElement> = options
            .into_iter()
            .enumerate()
            .map(|(index, (value, label, detail))| {
                let selected = value == current;
                let on_pick = on_pick.clone();
                let row = div()
                    .id(SharedString::from(format!("{id}-option-{index}")))
                    .flex()
                    .flex_col()
                    .justify_center()
                    .min_h(dp(28.))
                    .px_2()
                    .py_1()
                    .rounded(dp(4.))
                    .text_sm()
                    .line_height(dp(20.))
                    .text_color(theme.foreground)
                    .whitespace_nowrap()
                    .cursor_pointer()
                    .when(selected, |row| row.bg(selected_bg))
                    .hover(move |style| style.bg(hover))
                    .child(label.clone())
                    .children(detail.map(|detail| {
                        div()
                            .max_w(dp(288.))
                            .overflow_hidden()
                            .text_ellipsis()
                            .text_xs()
                            .line_height(dp(16.))
                            .text_color(theme.muted_foreground)
                            .child(detail)
                    }))
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        this.open_menu = None;
                        on_pick(this, value.clone(), window, cx);
                        cx.notify();
                    }));
                menu::reachable(row, label, hover).into_any_element()
            })
            .collect();
        deferred(
            div()
                .absolute()
                .top(dp(-5. - 28. * at as f32))
                .left(dp(-3.))
                .right(dp(-27.))
                .child(
                    menu::surface(theme)
                        .id(SharedString::from(format!("{id}-popup")))
                        .max_h(dp(320.))
                        .overflow_y_scroll()
                        .on_mouse_down_out(cx.listener(|this, _, _, cx| this.pressed_outside(cx)))
                        .children(rows),
                ),
        )
        .with_priority(2)
    });
    div()
        .relative()
        .w_full()
        .min_w_0()
        .child(trigger)
        .children(popup)
        .into_any_element()
}

/// `Button variant="outline" size="sm"` as a full-width combobox trigger.
fn combo_trigger(
    id: &str,
    icon_name: &'static str,
    label: impl Into<SharedString>,
    disabled: bool,
    theme: &Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let hover = if theme.is_dark() {
        widgets::fade(theme.input, 0.64)
    } else {
        theme.accent
    };
    div()
        .id(SharedString::from(id.to_owned()))
        .flex()
        .items_center()
        .gap(dp(6.))
        .w_full()
        .h(dp(28.))
        .px(dp(10.))
        .rounded(radius())
        .border_1()
        .border_color(theme.input)
        .bg(widgets::field_bg(theme))
        .shadow(widgets::shadow_xs(theme))
        .text_sm()
        .line_height(dp(20.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.foreground)
        .when(disabled, |trigger| trigger.opacity(0.64))
        .when(!disabled, |trigger| {
            trigger.cursor_pointer().hover(move |style| style.bg(hover))
        })
        .child(icon(icon_name, dp(14.), theme.muted_foreground).flex_none())
        .child(crate::ui::middle_truncate(label.into()).flex_1().min_w_0())
        .child(icon("chevron-down", dp(14.), theme.muted_foreground).flex_none())
}

/// `ComboboxPopup className="w-80"` with `ComboboxSearchInput`, rows and an optional footer.
#[allow(clippy::too_many_arguments)]
fn combo_popup(
    view: &mut SettingsView,
    id: &str,
    search_key: &str,
    placeholder: &str,
    rows: Vec<(String, String)>,
    current: &str,
    empty: &str,
    footer: Option<AnyElement>,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
    on_pick: impl Fn(&mut SettingsView, String, &mut Context<SettingsView>) + Clone + 'static,
) -> AnyElement {
    let search = view.bare_text_field(
        search_key,
        &text(view, search_key),
        placeholder,
        window,
        cx,
        {
            let key = search_key.to_owned();
            move |this, next, cx| {
                put(this, &key, next);
                cx.notify();
            }
        },
    );
    let field = view.inputs.get(search_key).map(|state| {
        let state = state.read(cx);
        (
            gpui_kit::Focusable::focus_handle(state, cx),
            !state.value().trim().is_empty(),
        )
    });
    let picks = field.as_ref().is_some_and(|(_, typed)| *typed);
    let hover = theme.foreground.opacity(0.09);
    let list: Vec<AnyElement> = rows
        .into_iter()
        .enumerate()
        .map(|(index, (value, title))| {
            let selected = value == current;
            let on_pick = on_pick.clone();
            let name = title.clone();
            let row = div()
                .id(SharedString::from(format!("{id}-row-{index}")))
                .flex()
                .items_center()
                .min_h(dp(28.))
                .px_2()
                .py_1()
                .rounded(dp(4.))
                .text_sm()
                .line_height(dp(20.))
                .text_color(theme.foreground)
                .cursor_pointer()
                .when(selected, |row| row.bg(theme.foreground.opacity(0.06)))
                .when(picks && index == 0, |row| row.bg(hover))
                .hover(move |style| style.bg(hover))
                .child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(title),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.open_menu = None;
                    on_pick(this, value.clone(), cx);
                    cx.notify();
                }));
            menu::reachable(row, name, hover).into_any_element()
        })
        .collect();
    let empty_row = list.is_empty().then(|| {
        div()
            .p_2()
            .text_center()
            .child(text_sm(empty.to_owned(), theme.muted_foreground))
    });
    deferred(
        div().absolute().top(dp(32.)).left_0().child(
            menu::panel(theme)
                .when_some(field, |popup, (field, typed)| {
                    popup.searched_by(field, typed)
                })
                .id(SharedString::from(format!("{id}-popup")))
                .flex()
                .flex_col()
                .w(dp(320.))
                .on_mouse_down_out(cx.listener(|this, _, _, cx| this.pressed_outside(cx)))
                .child(
                    div().px_3().pt(dp(10.)).child(
                        div()
                            .relative()
                            .flex()
                            .items_center()
                            .pb(dp(6.))
                            .border_b_1()
                            .border_color(widgets::fade(theme.border, 0.7))
                            .child(icon(
                                "search",
                                dp(16.),
                                widgets::fade(theme.muted_foreground, 0.55),
                            ))
                            .child(div().flex_1().min_w_0().pl_1().child(search)),
                    ),
                )
                .children(empty_row)
                .when(!list.is_empty(), |popup| {
                    popup.child(
                        menu::List::new(SharedString::from(format!("{id}-list")))
                            .max_h(dp(288.))
                            .p_1()
                            .children(list),
                    )
                })
                .children(footer),
        ),
    )
    .with_priority(2)
    .into_any_element()
}

/// `ToggleGroup` (segmented): the schedule types.
pub(super) fn segmented(
    options: Vec<(&'static str, &'static str, bool)>,
    current: &str,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
    on_pick: impl Fn(&mut SettingsView, &'static str, &mut Window, &mut Context<SettingsView>)
    + Clone
    + 'static,
) -> AnyElement {
    let dark = theme.is_dark();
    let pressed = if dark {
        widgets::fade(theme.input, 0.72)
    } else {
        theme.background
    };
    let hover = if dark {
        widgets::fade(theme.input, 0.32)
    } else {
        widgets::fade(theme.background, 0.55)
    };
    let foreground = theme.foreground;
    div()
        .flex()
        .gap(dp(2.))
        .p(dp(2.))
        .rounded(radius())
        .bg(widgets::fade(theme.input, 0.4))
        .children(options.into_iter().map(|(value, label, disabled)| {
            let active = value == current;
            let on_pick = on_pick.clone();
            div()
                .id(SharedString::from(format!("sched-mode-{value}")))
                .flex()
                .items_center()
                .h(dp(24.))
                .px(dp(11.))
                .rounded(dp(6.))
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .whitespace_nowrap()
                .when(active, |toggle| {
                    toggle
                        .bg(pressed)
                        .text_color(theme.foreground)
                        .when(!dark, |toggle| toggle.shadow(widgets::shadow_xs(theme)))
                })
                .when(!active, |toggle| toggle.text_color(theme.muted_foreground))
                .when(disabled, |toggle| toggle.opacity(0.64))
                .when(!disabled && !active, |toggle| {
                    toggle
                        .cursor_pointer()
                        .hover(move |style| style.bg(hover).text_color(foreground))
                })
                .when(!disabled, |toggle| {
                    toggle.on_click(cx.listener(move |this, _, window, cx| {
                        on_pick(this, value, window, cx);
                        cx.notify();
                    }))
                })
                .child(label)
        }))
        .into_any_element()
}

/// `ToggleGroup multiple variant="outline" size="sm"`: the joined weekday buttons, no lines between them.
fn weekday_group(view: &SettingsView, theme: &Theme, cx: &mut Context<SettingsView>) -> AnyElement {
    let picked = weekdays(view);
    let dark = theme.is_dark();
    let (rest_bg, pressed_bg, hover_bg) = if dark {
        (
            widgets::fade(theme.input, 0.32),
            theme.input,
            widgets::fade(theme.input, 0.64),
        )
    } else {
        (
            theme.background,
            widgets::fade(theme.input, 0.64),
            theme.accent,
        )
    };
    let last = WEEKDAYS_SHORT.len() - 1;
    div()
        .flex()
        .children(
            WEEKDAYS_SHORT
                .iter()
                .enumerate()
                .map(|(index, (day, label))| {
                    let day = *day;
                    let label = &t(label);
                    let on = picked.contains(&day);
                    div()
                        .id(SharedString::from(format!("sched-day-{day}")))
                        .flex()
                        .items_center()
                        .justify_center()
                        .h(dp(28.))
                        .min_w(dp(28.))
                        .px(dp(5.))
                        .border_t_1()
                        .border_b_1()
                        .when(index == 0, |toggle| toggle.border_l_1().rounded_l(radius()))
                        .when(index == last, |toggle| {
                            toggle.border_r_1().rounded_r(radius())
                        })
                        .border_color(theme.input)
                        .bg(if on { pressed_bg } else { rest_bg })
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .cursor_pointer()
                        .when(!on, |toggle| toggle.hover(move |style| style.bg(hover_bg)))
                        .child(*label)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let mut days = weekdays(this);
                            if on {
                                days.retain(|d| *d != day);
                            } else {
                                days.push(day);
                            }
                            if !days.is_empty() {
                                put(this, WEEKDAYS, json!(days));
                            }
                            cx.notify();
                        }))
                }),
        )
        .into_any_element()
}

/// The prompt's textarea (`Textarea className="max-h-64"`), made on the dialog's first render.
fn prompt_state(
    view: &mut SettingsView,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Entity<TextareaState> {
    if flag(view, PROMPT_READY)
        && let Some(state) = PROMPT_STATE.with(|state| state.borrow().clone())
    {
        return state;
    }
    let value = text(view, PROMPT);
    let state = cx.new(|cx| {
        TextareaState::new(window, cx)
            .auto_grow(3, 12)
            .default_value(value)
    });
    view.field_subscriptions.push(cx.subscribe_in(
        &state,
        window,
        |this, state: &Entity<TextareaState>, event: &InputEvent, _, cx| match event {
            InputEvent::Change => {
                let value = state.read(cx).value().to_string();
                put(this, PROMPT, value);
                cx.notify();
            }
            InputEvent::Focus | InputEvent::Blur => cx.notify(),
            InputEvent::PressEnter { .. } => {}
        },
    ));
    PROMPT_STATE.with(|slot| *slot.borrow_mut() = Some(state.clone()));
    put(view, PROMPT_READY, true);
    state
}

fn focus_ring(focused: bool, theme: &Theme) -> impl Fn(gpui_kit::Div) -> gpui_kit::Div {
    let ring = theme.ring;
    move |field: gpui_kit::Div| {
        if !focused {
            return field;
        }
        field.border_color(ring).shadow(vec![gpui_kit::BoxShadow {
            color: ring.opacity(0.24),
            offset: gpui_kit::point(px(0.), px(0.)),
            blur_radius: px(0.),
            spread_radius: dp(4.),
            inset: true,
        }])
    }
}

/// `webhookAddress`: the public URL, else the environment's own address with a note.
fn webhook_address(
    endpoint: &Value,
    base: Option<&url::Url>,
) -> (String, bool, Option<&'static str>) {
    if let Some(url) = endpoint["url"].as_str() {
        return (url.to_owned(), true, None);
    }
    let path = endpoint["path"].as_str().unwrap_or_default();
    let Some(url) = base.and_then(|base| base.join(path).ok()) else {
        return (
            path.to_owned(),
            false,
            Some(t("Link this environment to T3 Connect for a public URL.")),
        );
    };
    let loopback = match url.host() {
        Some(url::Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    (
        url.to_string(),
        true,
        Some(if loopback {
            t("Only this computer can call this address. Link T3 Connect for a public URL.")
        } else {
            t(
                "Works wherever this environment's address is reachable, for example over Tailscale or your own proxy. Link T3 Connect for a public URL.",
            )
        }),
    )
}

/// `WebhookEndpointField`: the URL with Copy and Rotate, or a note until the first save.
fn endpoint_field(
    view: &SettingsView,
    task: &Value,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let endpoint = &task["webhook"];
    if task.is_null() || !endpoint.is_object() {
        return text_sm(t("The URL appears after you save."), theme.muted_foreground)
            .into_any_element();
    }
    let base = view.session.read(cx).media().map(|(base, _)| base.clone());
    let (address, copyable, note) = webhook_address(endpoint, base.as_ref());
    let rotating = flag(view, ROTATING);
    let copied = flag(view, COPIED);
    let id = task["id"].as_str().unwrap_or_default().to_owned();
    let copy_text = address.clone();
    let url_box = widgets::field(theme, None)
        .flex_1()
        .min_w_0()
        .h(dp(32.))
        .px(dp(11.))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .child(address),
        );
    div()
        .flex()
        .flex_col()
        .gap(dp(6.))
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(url_box)
                .child(
                    widgets::outline_button(
                        "sched-webhook-copy",
                        Some("copy"),
                        if copied { t("Copied") } else { t("Copy") },
                        false,
                        theme,
                    )
                    .when(!copyable, |button| button.opacity(0.64))
                    .when(copyable, |button| {
                        button.on_click(cx.listener(move |this, _, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone()));
                            put(this, COPIED, true);
                            cx.notify();
                            cx.spawn(async move |this, cx| {
                                cx.background_executor()
                                    .timer(std::time::Duration::from_secs(2))
                                    .await;
                                let _ = this.update(cx, |this, cx| {
                                    this.scratch.remove(COPIED);
                                    cx.notify();
                                });
                            })
                            .detach();
                        }))
                    }),
                )
                .child(
                    widgets::outline_button(
                        "sched-webhook-rotate",
                        None,
                        crate::i18n::meaning(0x6402_ef27_1989_506f, "Rotate"),
                        false,
                        theme,
                    )
                    .when(rotating, |button| button.opacity(0.64))
                    .when(!rotating, |button| {
                        button.on_click(cx.listener(move |this, _, _, cx| {
                            let id = id.clone();
                            this.confirm(
                                t("Rotate this webhook URL?"),
                                t("The current URL stops working."),
                                move |this, cx| rotate(this, id.clone(), cx),
                                cx,
                            );
                        }))
                    }),
                ),
        )
        .children(note.map(|note| text_xs(note, theme.muted_foreground)))
        .into_any_element()
}

/// `scheduledTasks.rotateWebhookToken`; the dialog shows the new URL from the answer.
fn rotate(view: &mut SettingsView, id: String, cx: &mut Context<SettingsView>) {
    put(view, ROTATING, true);
    cx.notify();
    let settings = cx.entity().downgrade();
    view.session.update(cx, |session, cx| {
        session.rpc(
            "scheduledTasks.rotateWebhookToken",
            json!({ "id": id }),
            cx,
            move |_, result, cx| {
                cx.defer(move |cx| {
                    let _ = settings.update(cx, |view, cx| {
                        view.scratch.remove(ROTATING);
                        match result {
                            Err(error) => report(t("Could not rotate webhook URL"), error, cx),
                            Ok(answer) => {
                                if is_open(view) && answer["task"].is_object() {
                                    put(view, TASK, answer["task"].clone());
                                }
                                view.data.remove(KEY);
                                super::opened(view, cx);
                            }
                        }
                        cx.notify();
                    });
                });
            },
        );
    });
}

/// `WebhookFiltersField`.
fn filters_field(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let rows = filter_rows(view);
    let full = rows.len() >= MAX_WEBHOOK_FILTERS;
    let mut column = div().flex().flex_col().gap_2().child(
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .min_w_0()
                    .child(label(t("Filters"), theme))
                    .child(text_sm(
                        t("Run only when every filter matches. Other requests are logged as filtered. Separate “is one of” values with commas; a value can't contain a comma."),
                        theme.muted_foreground,
                    )),
            )
            .child(
                widgets::outline_button("sched-filter-add", Some("plus"), t("Add filter"), false, theme)
                    .when(full, |button| button.opacity(0.64))
                    .when(!full, |button| {
                        button.on_click(cx.listener(|this, _, _, cx| {
                            let id = next_filter_id(this);
                            let mut rows = this
                                .scratch
                                .get(FILTERS)
                                .and_then(Value::as_array)
                                .cloned()
                                .unwrap_or_default();
                            rows.push(json!({ "id": id, "op": "equals" }));
                            put(this, FILTERS, rows);
                            cx.notify();
                        }))
                    }),
            ),
    );
    for (index, row) in rows.into_iter().enumerate() {
        let path_key = format!("dialog-sched-fpath-{}", row.id);
        let value_key = format!("dialog-sched-fvalue-{}", row.id);
        let path = dialogs::input(
            view,
            &path_key,
            "body.action",
            false,
            false,
            theme,
            window,
            cx,
        );
        let remove_id = row.id.clone();
        let op_id = row.id.clone();
        let op_label = FILTER_OPS
            .iter()
            .find(|(op, _)| *op == row.op)
            .map_or(t("equals"), |(_, label)| t(label));
        let op_select = select(
            view,
            &format!("sched-filter-op-{}", row.id),
            None,
            op_label.into(),
            FILTER_OPS
                .iter()
                .map(|(op, label)| ((*op).to_owned(), SharedString::from(t(label)), None))
                .collect(),
            &row.op,
            false,
            theme,
            cx,
            move |this, op, _, cx| {
                if let Some(rows) = this.scratch.get_mut(FILTERS).and_then(Value::as_array_mut) {
                    for entry in rows {
                        if entry["id"].as_str() == Some(op_id.as_str()) {
                            entry["op"] = json!(op);
                        }
                    }
                }
                cx.notify();
            },
        );
        let value = (row.op != "exists").then(|| {
            let placeholder = if row.op == "in" {
                "opened, reopened"
            } else {
                "opened"
            };
            div().flex_1().min_w_0().child(dialogs::input(
                view,
                &value_key,
                placeholder,
                false,
                false,
                theme,
                window,
                cx,
            ))
        });
        column = column.child(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .pt_1()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(div().flex_1().min_w_0().child(path))
                        .child(
                            widgets::ghost_button(
                                SharedString::from(format!("sched-filter-remove-{index}")),
                                Some("trash-2"),
                                None,
                                28.,
                                theme,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    if let Some(rows) =
                                        this.scratch.get_mut(FILTERS).and_then(Value::as_array_mut)
                                    {
                                        rows.retain(|entry| {
                                            entry["id"].as_str() != Some(remove_id.as_str())
                                        });
                                    }
                                    cx.notify();
                                },
                            )),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(div().w(dp(176.)).flex_none().child(op_select))
                        .children(value),
                ),
        );
    }
    column.into_any_element()
}

/// A labelled row with a switch on the right (Require signature, Enabled).
fn switch_row(
    id: &'static str,
    title: &str,
    description: &str,
    checked: bool,
    key: &'static str,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap_4()
        .child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .min_w_0()
                .child(label(title.to_owned(), theme))
                .child(text_sm(description.to_owned(), theme.muted_foreground)),
        )
        .child(
            widgets::switch(id, checked, false, theme).on_click(cx.listener(
                move |this, _, _, cx| {
                    put(this, key, !checked);
                    cx.notify();
                },
            )),
        )
        .into_any_element()
}

/// `ScheduledTaskDestination`.
fn destination(
    view: &mut SettingsView,
    ctx: &Form,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let mode = text(view, THREAD_MODE);
    let thread = text(view, THREAD);
    let project = ctx
        .selected_project
        .as_ref()
        .map(|p| p.id.clone())
        .unwrap_or_default();
    let disabled = flag(view, SAVING) || !ctx.connected || !ctx.offers_thread_modes;
    let (current_label, rows) = {
        let session = view.session.read(cx);
        let bound = (!thread.is_empty())
            .then(|| session.shell.threads.get(&thread))
            .flatten();
        let current_label = if !thread.is_empty() {
            bound
                .map(|shell| shell.title.trim().to_owned())
                .filter(|title| !title.is_empty())
                .unwrap_or_else(|| tr!("Thread {id}", id = thread))
        } else if mode == "new_thread" {
            t("New thread each run").into()
        } else {
            t("Started by the first run").into()
        };
        let query = text(view, THREAD_SEARCH).trim().to_lowercase();
        let matches = |title: &str| query.is_empty() || title.to_lowercase().contains(&query);
        let mut others: Vec<_> = session
            .shell
            .threads
            .values()
            .filter(|shell| {
                shell.project_id == project
                    && shell.archived_at.is_none()
                    && shell.id != thread
                    && matches(&shell.title)
            })
            .collect();
        others.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        let mut rows: Vec<(String, String)> = Vec::new();
        if !thread.is_empty() && matches(&current_label) {
            rows.push((thread.clone(), current_label.clone()));
        }
        rows.extend(others.into_iter().map(|shell| {
            let title = shell.title.trim();
            (
                shell.id.clone(),
                if title.is_empty() {
                    t("Untitled thread").to_owned()
                } else {
                    title.to_owned()
                },
            )
        }));
        (current_label, rows)
    };
    let detail = match (mode.as_str(), thread.is_empty()) {
        ("new_thread", _) => t("Each run starts a new thread with the workspace and model below."),
        ("continue", true) => t(
            "The first run starts a thread with the workspace and model below. Later runs continue that conversation.",
        ),
        (_, true) => t(
            "The first run starts a thread with the workspace and model below. Later runs post there, each in a fresh session without earlier runs' context.",
        ),
        ("continue", false) => {
            t("Each run continues this conversation, in its workspace and with its current model.")
        }
        _ => t("Each run starts a fresh session in this thread, without earlier runs' context."),
    };
    let mut column = div().flex().flex_col().gap(dp(6.));
    if ctx.offers_thread_modes {
        let label = THREAD_MODES
            .iter()
            .find(|(value, _)| *value == mode)
            .map_or(t("New thread each run"), |(_, label)| t(label));
        column = column.child(select(
            view,
            "sched-thread-mode",
            None,
            label.into(),
            THREAD_MODES
                .iter()
                .map(|(value, label)| ((*value).to_owned(), SharedString::from(t(label)), None))
                .collect(),
            &mode,
            false,
            theme,
            cx,
            |this, mode, _, cx| {
                if mode == "new_thread" {
                    unbind_thread(this);
                }
                put(this, THREAD_MODE, mode);
                cx.notify();
            },
        ));
    }
    if mode != "new_thread" {
        let menu_id = SharedString::from("sched-thread-combo");
        let open = !disabled && view.open_menu.as_ref() == Some(&menu_id);
        let trigger = combo_trigger(
            "sched-thread-combo",
            "message-square",
            current_label,
            disabled,
            theme,
        )
        .when(!disabled, |trigger| {
            trigger.on_click(cx.listener(|this, _, _, cx| {
                put(this, THREAD_SEARCH, "");
                this.inputs.remove(THREAD_SEARCH);
                this.toggle_menu("sched-thread-combo", cx);
            }))
        });
        let popup = open.then(|| {
            combo_popup(
                view,
                "sched-thread",
                THREAD_SEARCH,
                t("Search all threads..."),
                rows,
                &thread,
                t("No threads found."),
                None,
                theme,
                window,
                cx,
                |this, id, cx| {
                    put(this, THREAD, id);
                    cx.notify();
                },
            )
        });
        column = column.child(div().relative().child(trigger).children(popup));
    }
    column = column.child(
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(text_sm(detail, theme.muted_foreground))
            .when(mode != "new_thread", |details| {
                details.child(text_sm(
                    t("Deleting the thread also deletes this task."),
                    theme.muted_foreground,
                ))
            }),
    );
    field(t("Destination"), None, column, theme)
}

/// `WorktreeBaseBranchPicker`: "From <ref>" with the refs list and "Start from remote".
fn base_branch(
    view: &mut SettingsView,
    ctx: &Form,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let cwd = ctx.selected_project.as_ref().map(|p| p.root.clone());
    if let Some(cwd) = cwd.as_deref() {
        ensure_refs(view, cwd, cx);
    }
    let disabled = flag(view, SAVING) || !ctx.connected || cwd.is_none();
    let value = if ctx.base_ref_loading {
        String::new()
    } else {
        ctx.worktree_base_ref.clone()
    };
    let origin = flag(view, ORIGIN);
    let refs: Vec<Value> = view
        .scratch
        .get(REFS)
        .and_then(|refs| refs["refs"].as_array())
        .cloned()
        .unwrap_or_default();
    let remote = refs
        .iter()
        .find(|r| r["name"].as_str() == Some(value.as_str()))
        .map(|r| r["isRemote"] == true);
    let label = if value.is_empty() {
        t("Select ref").to_owned()
    } else if origin && remote == Some(false) {
        tr!("From {branch} (remote)", branch = value)
    } else {
        tr!("From {branch}", branch = value)
    };
    let menu_id = SharedString::from("sched-branch-combo");
    let open = !disabled && view.open_menu.as_ref() == Some(&menu_id);
    let trigger = combo_trigger("sched-branch-combo", "git-branch", label, disabled, theme).when(
        !disabled,
        |trigger| {
            trigger.on_click(cx.listener(|this, _, _, cx| {
                put(this, BRANCH_SEARCH, "");
                this.inputs.remove(BRANCH_SEARCH);
                this.toggle_menu("sched-branch-combo", cx);
            }))
        },
    );
    let popup = open.then(|| {
        let query = text(view, BRANCH_SEARCH).trim().to_lowercase();
        let loading = view.scratch.get(REFS).is_none_or(Value::is_null);
        let rows: Vec<(String, String)> = refs
            .iter()
            .filter_map(|r| r["name"].as_str())
            .filter(|name| query.is_empty() || name.to_lowercase().contains(&query))
            .map(|name| (name.to_owned(), name.to_owned()))
            .collect();
        let track = if origin { theme.primary } else { theme.input };
        let thumb = if origin || !theme.is_dark() {
            theme.background
        } else {
            theme.muted_foreground
        };
        let footer = div()
            .id("sched-start-from-origin")
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .px_3()
            .py_2()
            .border_t_1()
            .border_color(theme.border.opacity(0.6))
            .cursor_pointer()
            .text_xs()
            .on_click(cx.listener(move |this, _, _, cx| {
                put(this, ORIGIN, !origin);
                cx.notify();
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(dp(6.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.muted_foreground)
                    .child(icon("refresh-cw", dp(12.), theme.muted_foreground))
                    .child(crate::i18n::meaning(
                        0x24f2_07ab_3dee_1a15,
                        "Start from remote",
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .w(dp(26.))
                    .h(dp(16.))
                    .p(dp(2.))
                    .rounded_full()
                    .bg(track)
                    .when(origin, Styled::justify_end)
                    .child(div().size(dp(12.)).rounded_full().bg(thumb)),
            )
            .into_any_element();
        combo_popup(
            view,
            "sched-branch",
            BRANCH_SEARCH,
            t("Search refs..."),
            rows,
            &value,
            if loading {
                t("Loading refs...")
            } else {
                t("No refs found.")
            },
            Some(footer),
            theme,
            window,
            cx,
            |this, name, cx| {
                put(this, BASE_REF, name);
                cx.notify();
            },
        )
    });
    select_field(
        t("Base branch"),
        div().relative().child(trigger).children(popup),
        theme,
    )
}

/// `ProviderModelPicker` in settings: the provider's mark and the model's name.
fn model_picker(
    view: &SettingsView,
    ctx: &Form,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let thread = text(view, THREAD);
    let disabled = flag(view, SAVING) || !ctx.connected || !thread.is_empty();
    let shown = if thread.is_empty() {
        active_model(view, ctx.selected_project.as_ref(), cx)
    } else {
        view.session
            .read(cx)
            .shell
            .threads
            .get(&thread)
            .and_then(|shell| serde_json::to_value(&shell.model_selection).ok())
            .unwrap_or(Value::Null)
    };
    let active = shown.clone();
    let entries = model_entries(view, cx);
    let current = entries.iter().position(|entry| {
        entry.selection["instanceId"] == shown["instanceId"]
            && entry.selection["model"] == shown["model"]
    });
    let label = match current {
        Some(at) => entries[at].label.clone(),
        None => shown["model"].as_str().unwrap_or("Select model").to_owned(),
    };
    let lead = shown["instanceId"]
        .as_str()
        .map(|instance| crate::ui::provider_icon(instance, view.session.read(cx), dp(16.), theme));
    let menu_id = SharedString::from("sched-model");
    let open = !disabled && view.open_menu.as_ref() == Some(&menu_id);
    let trigger = widgets::field(theme, None)
        .id(menu_id.clone())
        .gap(dp(6.))
        .px(dp(8.))
        .when(disabled, |trigger| trigger.opacity(0.64))
        .when(!disabled, |trigger| {
            trigger
                .cursor_pointer()
                .on_click(cx.listener(|this, _, _, cx| this.toggle_menu("sched-model", cx)))
        })
        .children(lead)
        .child(div().line_height(dp(22.)).child(label));
    let popup = open.then(|| {
        let rows: Vec<AnyElement> = entries
            .into_iter()
            .enumerate()
            .map(|(index, entry)| {
                let selected = current == Some(index);
                let mark = crate::ui::provider_icon(
                    &entry.instance,
                    view.session.read(cx),
                    dp(16.),
                    theme,
                );
                let (shown, selection) = (shown.clone(), entry.selection.clone());
                widgets::menu_item(
                    SharedString::from(format!("sched-model-{index}")),
                    Some(mark),
                    entry.label,
                    selected,
                    false,
                    theme,
                )
                .when(selected, |row| row.bg(theme.accent))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.open_menu = None;
                    let picked = super::model_options::pick(&shown, selection.clone());
                    put(this, MODEL, picked);
                    cx.notify();
                }))
                .into_any_element()
            })
            .collect();
        deferred(
            div().absolute().top(dp(32.)).left_0().child(
                menu::surface(theme)
                    .id("sched-model-popup")
                    .min_w(dp(224.))
                    .max_h(dp(320.))
                    .overflow_y_scroll()
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| this.pressed_outside(cx)))
                    .children(rows),
            ),
        )
        .with_priority(2)
    });
    // A run that goes on in a thread has the options of that thread.
    let options = (thread.is_empty() && !disabled)
        .then(|| {
            view.model_options("sched-model", &active, theme, cx, |this, selection, cx| {
                put(this, MODEL, selection);
                cx.notify();
            })
        })
        .flatten();
    field(
        t("Model"),
        None,
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(dp(6.))
            .child(div().relative().child(trigger).children(popup))
            .children(options),
        theme,
    )
}

/// The schedule section: type toggle, then the fields of the picked type.
fn schedule_section(
    view: &mut SettingsView,
    ctx: &Form,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let mode = text(view, MODE);
    let task = view.scratch.get(TASK).cloned().unwrap_or(Value::Null);
    let legacy = task["schedule"]["type"] == "interval"
        && task["schedule"]["everyMs"]
            .as_f64()
            .is_some_and(|ms| ms < MIN_INTERVAL_MS);
    let mut options = vec![("fixed", t("At a time"), false)];
    if ctx.offers_once || mode == "once" {
        options.push(("once", t("Once"), false));
    }
    options.push(("interval", t("Every interval"), false));
    options.push(("webhook", t("On webhook"), false));
    let toggle = segmented(options, &mode, theme, cx, |this, mode, window, cx| {
        if mode == "once" && text(this, RUN_AT).is_empty() {
            let suggested = next_local_hour(crate::time::now_ms());
            put(this, RUN_AT, local_value(suggested));
            put(this, SAVED_RUN_AT, crate::time::iso_from_ms(suggested));
        }
        if mode == "webhook" && text(this, PROMPT).trim().is_empty() {
            put(this, PROMPT, DEFAULT_WEBHOOK_PROMPT);
            if let Some(state) = PROMPT_STATE.with(|state| state.borrow().clone()) {
                state.update(cx, |state, cx| {
                    state.set_value(DEFAULT_WEBHOOK_PROMPT, window, cx);
                });
            }
        }
        put(this, MODE, mode);
    });
    let body: AnyElement = match mode.as_str() {
        "webhook" => webhook_fields(view, ctx, theme, window, cx),
        "once" => div()
            .flex()
            .items_center()
            .gap_2()
            .child(label(
                crate::i18n::meaning(0xb2c8_55fe_7aff_25cf, "Run on"),
                theme,
            ))
            .child(div().w(dp(224.)).child(dialogs::input(
                view,
                RUN_AT,
                "YYYY-MM-DD HH:MM",
                false,
                false,
                theme,
                window,
                cx,
            )))
            .into_any_element(),
        "interval" => {
            let unit = if text(view, INTERVAL).trim().parse::<f64>() == Ok(1.) {
                "minute"
            } else {
                "minutes"
            };
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(label(t("Run every"), theme))
                .child(div().w(dp(96.)).child(dialogs::input(
                    view, INTERVAL, "", false, false, theme, window, cx,
                )))
                .child(text_xs(unit, theme.muted_foreground))
                .into_any_element()
        }
        _ => {
            let zone = zone_label(ctx.time_zone.as_deref(), None);
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(label(t("Run at"), theme))
                        .child(
                            div()
                                .relative()
                                .w(dp(128.))
                                .child(dialogs::input(
                                    view, TIME, "09:00", false, false, theme, window, cx,
                                ))
                                .child(div().absolute().right(dp(11.)).top(dp(9.)).child(icon(
                                    "clock",
                                    dp(14.),
                                    theme.foreground,
                                ))),
                        )
                        .children(zone.map(|zone| text_xs(zone, theme.muted_foreground)))
                        .child(text_xs("on", theme.muted_foreground)),
                )
                .child(weekday_group(view, theme, cx))
                .into_any_element()
        }
    };
    div()
        .flex()
        .flex_col()
        .gap_3()
        .when(legacy, |section| {
            section.child(text_sm(
                t("This task uses a legacy interval below one minute. Saving updates it to at least one minute."),
                theme.muted_foreground,
            ))
        })
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_2()
                .child(label(t("Schedule"), theme))
                .child(toggle),
        )
        .child(body)
        .into_any_element()
}

fn webhook_fields(
    view: &mut SettingsView,
    ctx: &Form,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let muted = theme.muted_foreground;
    let input = |view: &mut SettingsView,
                 key: &str,
                 placeholder: &str,
                 window: &mut Window,
                 cx: &mut Context<SettingsView>| {
        dialogs::input(view, key, placeholder, false, false, theme, window, cx)
    };
    let endpoint = endpoint_field(view, &ctx.live_task.clone(), theme, cx);
    let max_age = input(view, MAX_AGE, t("Run every request"), window, cx);
    let filters = filters_field(view, theme, window, cx);
    let replay = input(view, REPLAY, "{{headers.delivery-id}}", window, cx);
    let coalesce = input(view, COALESCE, "{{body.id}}", window, cx);
    let coalesce_window = input(view, COALESCE_WINDOW, "120", window, cx);
    let signature_enabled = flag(view, SIG_ENABLED);
    let signature = signature_enabled.then(|| {
        let header = input(view, SIG_HEADER, "", window, cx);
        let prefix = input(
            view,
            SIG_PREFIX,
            crate::i18n::meaning(0xba30_0074_2703_0d21, "None"),
            window,
            cx,
        );
        let encoding = text(view, SIG_ENCODING);
        let encoding_select = select(
            view,
            "sched-sig-encoding",
            None,
            encoding.clone().into(),
            vec![
                ("hex".into(), "hex".into(), None),
                ("base64".into(), "base64".into(), None),
            ],
            &encoding,
            false,
            theme,
            cx,
            |this, value, _, cx| {
                put(this, SIG_ENCODING, value);
                cx.notify();
            },
        );
        let stored = ctx.live_task["schedule"]["type"] == "webhook"
            && ctx.live_task["webhook"]["hasSecret"] == true;
        let secret = dialogs::input(
            view,
            SIG_SECRET,
            if stored {
                t("Unchanged")
            } else {
                t("Shared secret")
            },
            true,
            false,
            theme,
            window,
            cx,
        );
        let cell = |content: AnyElement| div().flex_1().min_w_0().child(content);
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .gap_3()
                    .child(cell(field(t("Header"), None, header, theme)))
                    .child(cell(field(t("Prefix"), None, prefix, theme))),
            )
            .child(
                div()
                    .flex()
                    .gap_3()
                    .child(cell(select_field(t("Encoding"), encoding_select, theme)))
                    .child(cell(field(
                        crate::i18n::meaning(0xd850_6254_b2ca_66a2, "Secret"),
                        None,
                        secret,
                        theme,
                    ))),
            )
    });
    div()
        .flex()
        .flex_col()
        .gap_4()
        .child(endpoint)
        .child(text_xs(
            tr!("Each request runs the prompt. Use {bodyPath}, {headerName}, {queryName}, {body} or {request} in the prompt; only what it names reaches the agent.", bodyPath = "{{body.path}}", headerName = "{{headers.name}}", queryName = "{{query.name}}", body = "{{body}}", request = "{{request}}"),
            muted,
        ))
        .child(field(
            t("Skip requests older than"),
            Some(t("minutes, optional")),
            max_age,
            theme,
        ))
        .child(filters)
        .child(field(
            t("Duplicate request key"),
            Some(t("template, optional")),
            replay,
            theme,
        ))
        .child(text_xs(
            t("Requests with the same key run only once within 7 days."),
            muted,
        ))
        .child(field(
            t("Coalesce key"),
            Some(t("template, optional")),
            coalesce,
            theme,
        ))
        .child(field(
            t("Coalesce window"),
            Some(t("seconds, 10–3600")),
            coalesce_window,
            theme,
        ))
        .child(text_xs(
            t("Coalescing runs the latest payload once when the window from the first delivery closes. Empty keys run normally."),
            muted,
        ))
        .child(switch_row(
            "sched-signature",
            t("Require signature"),
            t("Reject requests without a valid HMAC-SHA256 signature of the body."),
            signature_enabled,
            SIG_ENABLED,
            theme,
            cx,
        ))
        .children(signature)
        .into_any_element()
}

/// The dialog card over the settings modal; a click outside keeps the draft
/// (`disablePointerDismissal`).
pub fn render(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let ctx = context(view, cx);
    let saving = flag(view, SAVING);
    let editing = !text(view, EDITING).is_empty();
    let task = view.scratch.get(TASK).cloned().unwrap_or(Value::Null);

    let machine = {
        let session = view.session.read(cx);
        session.icon()
    };
    let environment = view.session.read(cx).environment_label().to_owned();
    let runs_on = select(
        view,
        "sched-environment",
        Some(icon(machine, dp(16.), theme.muted_foreground).into_any_element()),
        environment.clone().into(),
        vec![("this".into(), environment.into(), None)],
        "this",
        !task.is_null() || saving,
        theme,
        cx,
        |_, _, _, _| {},
    );

    let fresh_title = !view.inputs.contains_key(TITLE);
    let title = dialogs::input(
        view,
        TITLE,
        t("e.g. Check for Sentry issues"),
        false,
        false,
        theme,
        window,
        cx,
    );
    // The dialog focuses its first tab stop: Runs on for a new task (no ring after a click), Name
    // when editing, where Runs on is disabled.
    if fresh_title
        && editing
        && let Some(state) = view.inputs.get(TITLE).cloned()
    {
        state.update(cx, |state, cx| state.focus(window, cx));
    }

    let destination = destination(view, &ctx, theme, window, cx);

    let all_titles: Vec<String> = view
        .session
        .read(cx)
        .shell
        .projects
        .iter()
        .map(|project| project.title.clone())
        .collect();
    let project_options = ctx
        .projects
        .iter()
        .map(|project| {
            let duplicate = all_titles
                .iter()
                .filter(|title| **title == project.title)
                .count()
                > 1;
            (
                project.id.clone(),
                SharedString::from(project.title.clone()),
                duplicate.then(|| SharedString::from(project.root.clone())),
            )
        })
        .collect();
    let selected_project_id = ctx
        .selected_project
        .as_ref()
        .map(|p| p.id.clone())
        .unwrap_or_default();
    let project_label = ctx
        .selected_project
        .as_ref()
        .map_or(t("Select a project").to_owned(), |p| p.title.clone());
    let project = select(
        view,
        "sched-project",
        None,
        project_label.into(),
        project_options,
        &selected_project_id,
        false,
        theme,
        cx,
        |this, id, _, cx| {
            change_project(this, id);
            cx.notify();
        },
    );
    let workspace_mode = text(view, WORKSPACE);
    let workspace_label = WORKSPACE_MODES
        .iter()
        .find(|(value, _)| *value == workspace_mode)
        .map_or(t("Create a new worktree"), |(_, label)| t(label));
    let workspace = select(
        view,
        "sched-workspace",
        None,
        workspace_label.into(),
        WORKSPACE_MODES
            .iter()
            .map(|(value, label)| ((*value).to_owned(), SharedString::from(t(label)), None))
            .collect(),
        &workspace_mode,
        false,
        theme,
        cx,
        |this, mode, _, cx| {
            put(this, WORKSPACE, mode);
            cx.notify();
        },
    );
    let workspace_detail = match workspace_mode.as_str() {
        "worktree" => Some(base_branch(view, &ctx, theme, window, cx)),
        "existing_worktree" => {
            let input = dialogs::input(
                view,
                CHECKOUT,
                "/path/to/checkout",
                false,
                false,
                theme,
                window,
                cx,
            );
            Some(field(t("Checkout path"), None, input, theme))
        }
        _ => None,
    };

    let prompt_state = prompt_state(view, window, cx);
    let prompt_focused = prompt_state.read(cx).focus_handle(cx).is_focused(window);
    let prompt = div()
        .rounded(radius())
        .border_1()
        .border_color(theme.input)
        .bg(widgets::field_bg(theme))
        .shadow(widgets::shadow_xs(theme))
        .text_sm()
        .line_height(dp(20.))
        .map(focus_ring(prompt_focused, theme))
        .relative()
        .when(prompt_state.read(cx).value().is_empty(), |field| {
            field.child(crate::ui::textarea_hint(
                t("What should the agent do each time this runs?"),
                11.,
                5.,
                theme,
            ))
        })
        .child(crate::ui::resizable(
            "sched-prompt-resize",
            (68., 254.),
            move |height| {
                Textarea::new(&prompt_state)
                    .appearance(false)
                    .small()
                    .px(dp(3.))
                    .py(dp(3.))
                    .when_some(height, Textarea::h)
                    .into_any_element()
            },
        ));

    let model = model_picker(view, &ctx, theme, cx);
    let schedule = schedule_section(view, &ctx, theme, window, cx);
    let gate = (ctx.offers_gate_scripts && text(view, MODE) != "webhook").then(|| {
        let input = dialogs::input(
            view,
            GATE,
            "test -n \"$(git status --porcelain)\"",
            false,
            false,
            theme,
            window,
            cx,
        );
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(field(t("Gate script"), Some("optional"), input, theme))
            .child(text_xs(
                t("Runs before each scheduled run. The agent starts only if it exits 0."),
                theme.muted_foreground,
            ))
    });
    let enabled = switch_row(
        "sched-enabled",
        t("Enabled"),
        t("Disabled tasks stay saved but do not run."),
        flag(view, ENABLED),
        ENABLED,
        theme,
        cx,
    );

    let cell = |content: AnyElement| div().flex_1().min_w_0().child(content);
    let form = div()
        .relative()
        .flex()
        .flex_col()
        .gap_5()
        .when(saving, |form| form.opacity(0.64))
        .when(!ctx.connected, |form| {
            form.child(text_sm(
                t("Reconnect this environment before saving."),
                theme.destructive,
            ))
        })
        .child(select_field(t("Runs on"), runs_on, theme))
        .when(ctx.editing_missing, |form| {
            form.child(text_xs(
                t("This scheduled task no longer exists."),
                theme.destructive,
            ))
        })
        .child(field(t("Name"), None, title, theme))
        .child(destination)
        .child(
            div()
                .flex()
                .gap_3()
                .child(cell(select_field(t("Project"), project, theme)))
                .child(cell(select_field(t("Workspace"), workspace, theme))),
        )
        .children(workspace_detail)
        .child(field(t("Prompt"), None, prompt, theme))
        .child(model)
        .child(schedule)
        .children(gate)
        .child(enabled)
        // `fieldset disabled` while saving.
        .when(saving, |form| {
            form.child(div().id("sched-form-busy").absolute().inset_0().occlude())
        });

    let can_save =
        !saving && !ctx.editing_missing && ctx.connected && ctx.loaded && !ctx.base_ref_loading;
    let footer = wizard::bordered_footer(
        vec![
            widgets::outline_button("sched-cancel", None, t("Cancel"), false, theme)
                .when(saving, |button| button.opacity(0.64))
                .when(!saving, |button| {
                    button.on_click(cx.listener(|this, _, window, cx| {
                        wizard::close(this, cx);
                        window.focus(&this.focus_handle_of(), cx);
                    }))
                })
                .into_any_element(),
            wizard::primary_button(
                "sched-save",
                if editing {
                    t("Save task")
                } else {
                    t("Create task")
                },
                !can_save,
                theme,
            )
            .when(can_save, |button| {
                button.on_click(cx.listener(|this, _, _, cx| save(this, cx)))
            })
            .into_any_element(),
        ],
        theme,
    );
    let card = wizard::card(
        "sched-editor",
        576.,
        vec![
            wizard::header(
                if editing { t("Edit task") } else { t("New task") },
                Some(
                    div()
                        .child(
                            t("Run a prompt automatically on an interval, at a fixed time, once at a set date, or when a webhook is called."),
                        )
                        .into_any_element(),
                ),
                None,
                theme,
            ),
            panel("sched-editor-panel", form),
            footer,
        ],
        theme,
        cx,
    );
    div()
        .id("sched-editor-root")
        .size_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .child(card)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedupe_templates_need_a_request_placeholder() {
        assert!(is_dedupe_template("{{body.id}}"));
        assert!(is_dedupe_template("{{headers.delivery-id}}:{{ request }}"));
        assert!(!is_dedupe_template("plain"));
        assert!(!is_dedupe_template("{{env.HOME}}"));
        assert!(!is_dedupe_template("{{body.id}} }}"));
        assert!(!is_dedupe_template("{{body.}}"));
    }

    #[test]
    fn filters_parse_like_the_schema() {
        let row = |path: &str, op: &str, value: &str| FilterRow {
            id: String::new(),
            op: op.into(),
            path: path.into(),
            value: value.into(),
        };
        assert_eq!(
            parse_filters(&[row(" body.action ", "in", "opened, ,reopened")]).unwrap(),
            vec![json!({ "path": "body.action", "op": "in", "value": ["opened", "reopened"] })]
        );
        assert_eq!(
            parse_filters(&[row("headers", "exists", "x")]).unwrap(),
            vec![json!({ "path": "headers", "op": "exists" })]
        );
        assert_eq!(
            parse_filters(&[row("bodyx", "equals", "a")]).unwrap_err(),
            "Filter 1 needs a path under body, headers or query, and a value."
        );
    }

    #[test]
    fn worktree_base_falls_back_to_the_default_branch() {
        let refs =
            json!({ "refs": [{ "name": "origin/master" }, { "name": "dev", "isDefault": true }] });
        assert_eq!(worktree_base_ref("", Some(&refs)), "dev");
        let refs = json!({ "refs": [{ "name": "origin/master" }] });
        assert_eq!(worktree_base_ref(" ", Some(&refs)), "origin/master");
        assert_eq!(worktree_base_ref("", None), "main");
        assert_eq!(worktree_base_ref(" feature ", None), "feature");
    }

    #[test]
    fn local_times_round_trip() {
        let at = parse_local("2026-11-02 15:00").unwrap();
        assert_eq!(local_value(at), "2026-11-02 15:00");
        assert_eq!(parse_local("2026-11-02T15:00"), Some(at));
        assert_eq!(parse_local("2026-02-30 10:00"), None);
        assert_eq!(next_local_hour(at + 1), at + 3_600_000);
    }
}
