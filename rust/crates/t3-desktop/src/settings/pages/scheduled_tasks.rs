//! Scheduled tasks (`ScheduledTasksSettings.tsx`) on this client's one environment: the task
//! rows with their switch and actions menu, or the empty state with templates and run tiles.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, Hsla, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, deferred, div, px, rgb,
};
use serde_json::{Value, json};

use crate::i18n::t;
use crate::prefs::dp;
use crate::settings::widgets::{self, Row};
use crate::settings::{Load, SettingsView};
use crate::theme::Theme;
use crate::ui::icon;

pub(super) const KEY: &str = "scheduled-tasks";
const BUSY: &str = "scheduled-busy";

/// `TASK_TEMPLATES`: icon, badge, title, description.
pub(super) const TEMPLATES: [(&str, &str, &str, &str); 3] = [
    (
        "package",
        "Daily at 02:00",
        "Nightly dependency check",
        "Update outdated dependencies and open a PR if tests pass.",
    ),
    (
        "inbox",
        "Weekdays at 09:30",
        "Triage new issues",
        "Label and summarize issues opened since yesterday.",
    ),
    (
        "flask-conical",
        "Every 6 hours",
        "Watch flaky tests",
        "Rerun the flaky suite and report tests that failed twice.",
    ),
];

/// `ScheduledTaskRunTiles`.
const RUN_TILES: [(&str, &str, &str); 3] = [
    (
        "alarm-clock",
        "On schedule",
        "The task starts at its time as long as the environment is running.",
    ),
    (
        "git-branch",
        "In its workspace",
        "A project checkout or a fresh worktree, with the model you chose.",
    ),
    (
        "message-square",
        "As a thread",
        "It lands in the sidebar as a thread, like any other run.",
    ),
];

pub fn page(
    view: &mut SettingsView,
    theme: &Theme,
    _window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let new_task = widgets::ghost_button(
        "scheduled-new",
        Some("plus"),
        Some(t("New task").into()),
        24.,
        theme,
    )
    .text_color(theme.muted_foreground)
    .on_click(cx.listener(|this, _, _, cx| {
        super::scheduled_editor::open(this, None, None, cx);
    }))
    .into_any_element();
    let mut body = div().flex().flex_col().gap_8();
    match view.loaded(KEY) {
        Some(Load::Failed(error)) => {
            body = body.child(widgets::group(
                vec![
                    Row::new(t("Could not load scheduled tasks"))
                        .description(error.clone())
                        .render(theme),
                ],
                theme,
            ));
        }
        Some(Load::Ready(value)) => {
            let all = value["tasks"].as_array().cloned().unwrap_or_default();
            let tasks: Vec<Value> = all
                .iter()
                .filter(|task| {
                    let server = view.session.read(cx).key;
                    let project = task["projectId"].as_str().unwrap_or_default();
                    view.shows_project(server, project, cx)
                })
                .cloned()
                .collect();
            if tasks.is_empty() && !all.is_empty() {
                body = body.child(widgets::group(
                    vec![
                        Row::new(t("No scheduled tasks"))
                            .description(t(
                                "No tasks match this environment and project selection.",
                            ))
                            .render(theme),
                    ],
                    theme,
                ));
            } else if tasks.is_empty() {
                body = body
                    .child(widgets::group(vec![empty_state(theme)], theme))
                    .child(tiles(
                        t("Start from an example"),
                        TEMPLATES
                            .iter()
                            .enumerate()
                            .map(|(index, (icon_name, badge, title, description))| {
                                template_tile(
                                    index,
                                    icon_name,
                                    t(badge),
                                    t(title),
                                    t(description),
                                    theme,
                                    cx,
                                )
                            })
                            .collect(),
                        theme,
                    ))
                    .child(tiles(
                        t("How a run works"),
                        RUN_TILES
                            .iter()
                            .map(|(icon_name, title, description)| {
                                tile(icon_name, t(title), t(description), theme).into_any_element()
                            })
                            .collect(),
                        theme,
                    ));
            } else {
                let zone = value["timeZone"].as_str();
                let rows = tasks
                    .iter()
                    .map(|task| task_row(view, task, zone, theme, cx))
                    .collect();
                body = body.child(widgets::group(rows, theme));
            }
        }
        _ => body = body.child(widgets::group(vec![skeleton(theme)], theme)),
    }
    vec![
        widgets::section(
            "scheduled-tasks",
            t("Scheduled tasks"),
            Some(new_task),
            None,
            body,
            theme,
        )
        .into_any_element(),
    ]
}

/// `PageEmptyState className="py-8"` with the calendar icon stack.
fn empty_state(theme: &Theme) -> AnyElement {
    let card = |left: f32| {
        div()
            .absolute()
            .top_0()
            .left(px(left))
            .size(dp(35.))
            .rounded(dp(6.))
            .border_1()
            .border_color(theme.border)
            .bg(theme.card)
    };
    div()
        .flex()
        .flex_col()
        .items_center()
        .gap(dp(28.))
        .py_8()
        .child(
            div()
                .relative()
                .w(dp(50.))
                .h(dp(36.))
                .child(card(0.))
                .child(card(15.))
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .left(dp(7.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(dp(36.))
                        .rounded(dp(6.))
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.card)
                        .child(icon("calendar-clock", dp(18.), theme.foreground)),
                ),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap(dp(6.))
                .max_w(dp(480.))
                .text_center()
                .child(
                    div()
                        .text_sm()
                        .line_height(dp(20.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child(t("No scheduled tasks yet")),
                )
                .child(
                    div()
                        .text_sm()
                        .line_height(dp(20.))
                        .text_color(theme.muted_foreground)
                        .child(t(
                            "A task runs a prompt on a schedule, in a project checkout or a new \
                             worktree, and shows up in the sidebar as a thread when it runs.",
                        )),
                ),
        )
        .into_any_element()
}

/// `PageEmptyTiles wide`: a muted heading over equal columns.
fn tiles(title: &'static str, tiles: Vec<AnyElement>, theme: &Theme) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .flex()
                .items_center()
                .min_h(dp(28.))
                .text_sm()
                .line_height(dp(20.))
                .text_color(theme.muted_foreground)
                .child(title),
        )
        .child(div().flex().gap_3().children(tiles))
        .into_any_element()
}

/// `PageEmptyTile`: `rounded-xl border-border/60 bg-card/40 p-3`.
fn tile_frame(theme: &Theme) -> gpui_kit::Div {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .flex_1()
        .min_w_0()
        .p_3()
        .rounded(dp(12.))
        .border_1()
        .border_color(widgets::fade(theme.border, 0.6))
        .bg(if theme.is_dark() {
            widgets::fade(theme.card, 0.4)
        } else {
            widgets::over(widgets::fade(theme.card, 0.4), theme.background)
        })
}

fn tile_text(description: &'static str, theme: &Theme) -> [gpui_kit::Div; 2] {
    [
        div()
            .text_sm()
            .line_height(dp(20.))
            .text_color(theme.foreground),
        div()
            .text_xs()
            .line_height(dp(16.))
            .text_color(theme.muted_foreground)
            .child(description),
    ]
}

fn tile(
    icon_name: &'static str,
    title: &'static str,
    description: &'static str,
    theme: &Theme,
) -> gpui_kit::Div {
    let [heading, text] = tile_text(description, theme);
    tile_frame(theme)
        .child(
            heading
                .flex()
                .items_center()
                .gap_2()
                .child(icon(icon_name, dp(14.), theme.muted_foreground))
                .child(title),
        )
        .child(text)
}

/// A template tile: icon and schedule badge on top, then a "Use template" ghost button.
fn template_tile(
    index: usize,
    icon_name: &'static str,
    badge: &'static str,
    title: &'static str,
    description: &'static str,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let [heading, text] = tile_text(description, theme);
    let (badge_fg, badge_bg) = if theme.is_dark() {
        (rgb(0xf5f5f5).into(), gpui_kit::white().opacity(0.03))
    } else {
        (rgb(0x27272a).into(), rgb(0xfafafa).into())
    };
    tile_frame(theme)
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .mb_1()
                .child(icon(icon_name, dp(14.), theme.muted_foreground))
                .child(badge_label(badge, badge_fg, badge_bg)),
        )
        .child(heading.child(title))
        .child(text)
        .child(
            div().flex().mt_auto().pt_2().ml(dp(-8.)).child(
                widgets::ghost_button(
                    SharedString::from(format!("scheduled-template-{title}")),
                    None,
                    Some(t("Use template").into()),
                    24.,
                    theme,
                )
                .child(
                    icon("arrow-right", dp(14.), theme.muted_foreground)
                        .mx(dp(widgets::ICON_INSET)),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    super::scheduled_editor::open(this, None, Some(index), cx);
                })),
            ),
        )
        .into_any_element()
}

/// `Badge` at its default size: 18px, `px-[3px]` inside a 1px transparent border, text-xs.
pub(super) fn badge_label(label: impl Into<SharedString>, color: Hsla, bg: Hsla) -> gpui_kit::Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .h(dp(18.))
        .px(dp(4.))
        .rounded(dp(4.))
        .bg(bg)
        .text_xs()
        .line_height(dp(16.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(color)
        .child(label.into())
}

/// `ScheduledTaskRowsSkeleton`, without the pulse (it would repaint every frame).
fn skeleton(theme: &Theme) -> AnyElement {
    let pill = |w: gpui_kit::DefiniteLength, h: f32| {
        div()
            .w(w)
            .h(px(h))
            .rounded_full()
            .bg(theme.muted.opacity(0.6))
    };
    div()
        .flex()
        .flex_col()
        .children((0..2).map(|index| {
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .px_4()
                .py_3()
                .when(index > 0, |row| {
                    row.border_t_1()
                        .border_color(widgets::fade(theme.border, 0.5))
                })
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .flex_1()
                        .min_w_0()
                        .child(pill(dp(160.).into(), 16.))
                        .child(pill(gpui_kit::relative(1.), 12.).max_w(dp(384.)))
                        .child(pill(dp(192.).into(), 12.)),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(pill(dp(36.).into(), 20.))
                        .child(
                            div()
                                .size(dp(28.))
                                .rounded(dp(8.))
                                .bg(theme.muted.opacity(0.6)),
                        ),
                )
        }))
        .into_any_element()
}

/// `formatTimeOfDay`: the wall time in the locale's hour cycle.
fn time_of_day(text: &str) -> String {
    let Some((hours, minutes)) = text
        .split_once(':')
        .and_then(|(h, m)| Some((h.parse::<u32>().ok()?, m.parse::<u32>().ok()?)))
    else {
        return text.to_owned();
    };
    if crate::time::hour12() {
        let suffix = if hours < 12 { "AM" } else { "PM" };
        let hour = match hours % 12 {
            0 => 12,
            hour => hour,
        };
        format!("{hour}:{minutes:02} {suffix}")
    } else {
        format!("{hours}:{minutes:02}")
    }
}

/// ICU's en-US names per IANA zone, generated with `Intl.DateTimeFormat`: zone, `shortGeneric`,
/// `short` in January and July, and the UTC offsets in minutes then.
const TIME_ZONES: &str = include_str!("time_zones.tsv");

/// `scheduleTimeZoneLabel`: "UTC", the instant's short name when there is a run time ("GMT+1",
/// "EDT"), else the generic one ("Poland Time", "ET").
pub(super) fn zone_label(time_zone: Option<&str>, run_at: Option<&str>) -> Option<String> {
    let zone = time_zone?;
    if matches!(zone, "Etc/UTC" | "UTC" | "GMT") {
        return Some("UTC".into());
    }
    let row = TIME_ZONES
        .lines()
        .find(|line| line.split('\t').next() == Some(zone))?;
    let fields: Vec<&str> = row.split('\t').collect();
    let [_, generic, january, july, _, july_offset] = fields[..] else {
        return None;
    };
    let Some(run_at) = run_at.and_then(crate::time::parse_iso) else {
        return Some(generic.to_owned());
    };
    if january == july {
        return Some(january.to_owned());
    }
    // Without the zone's rules, the season decides: this machine's offset when the server shares
    // its zone, else the run's month (April to October is the July side).
    let local = std::fs::read_link("/etc/localtime").is_ok_and(|path| {
        path.to_string_lossy()
            .ends_with(&format!("zoneinfo/{zone}"))
    });
    let summer = if local {
        july_offset.parse::<i64>().ok() == Some(crate::time::local_offset() / 60)
    } else {
        let (_, month, _) = crate::time::civil_from_days(run_at.div_euclid(86_400));
        (4..=10).contains(&month)
    };
    Some(if summer { july } else { january }.to_owned())
}

/// `scheduleLabel`.
fn schedule_label(schedule: &Value, zone: Option<&str>) -> String {
    match schedule["type"].as_str() {
        Some("webhook") => t("On webhook").into(),
        Some("once") => {
            let at = schedule["runAt"].as_str().unwrap_or_default();
            tr!("Once, {time}", time = crate::time::clock(at))
        }
        Some("interval") => {
            let ms = schedule["everyMs"].as_f64().unwrap_or(0.);
            let minutes = ms / 60_000.;
            if minutes.fract() == 0. {
                tr!("Every {minutes} min", minutes)
            } else {
                tr!("Every {seconds} sec", seconds = (ms / 1000.).round())
            }
        }
        _ => {
            let mut days: Vec<i64> = schedule["weekdays"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_i64)
                .filter(|day| (0..=6).contains(day))
                .collect();
            days.sort_unstable();
            days.dedup();
            let mut time = time_of_day(schedule["timeOfDay"].as_str().unwrap_or_default());
            if let Some(zone) = zone {
                time = format!("{time} {zone}");
            }
            if days.is_empty() || days.len() == 7 {
                tr!("Daily at {time}", time)
            } else if days == [1, 2, 3, 4, 5] {
                tr!("Weekdays at {time}", time)
            } else {
                let days: Vec<&str> = (days.iter())
                    .map(|day| crate::i18n::short_weekday(*day as usize))
                    .collect();
                tr!("{days} at {time}", days = days.join(", "), time)
            }
        }
    }
}

/// `scheduledRelativeLabel` for a future run.
fn next_run_label(iso: &str) -> String {
    let Some(at) = crate::time::parse_iso_ms(iso) else {
        return t("Not scheduled").into();
    };
    let diff = at - crate::time::now_ms();
    if diff <= 0 {
        return crate::time::relative_ago(iso, crate::time::now());
    }
    let minutes = (diff as f64 / 60_000.).ceil() as i64;
    if minutes < 2 {
        return t("in under a minute").into();
    }
    if minutes < 60 {
        return tr!("in {minutes}m", minutes);
    }
    let hours = (minutes as f64 / 60.).round() as i64;
    if hours < 24 {
        return tr!("in {hours}h", hours);
    }
    tr!("in {days}d", days = (hours as f64 / 24.).round() as i64)
}

/// `taskScheduleLine`: when the task runs, on one line.
pub fn schedule_line(task: &Value, zone: Option<&str>) -> String {
    let zone = zone_label(zone, task["nextRunAt"].as_str());
    let schedule = schedule_label(&task["schedule"], zone.as_deref());
    if let Some(policy) = task["blockedByPolicy"].as_str() {
        format!("{schedule} · {policy}")
    } else if task["enabled"] != true {
        format!("{schedule} · {}", t("paused"))
    } else if let Some(next) = task["nextRunAt"].as_str() {
        format!(
            "{schedule} · {}",
            tr!("next {time}", time = next_run_label(next))
        )
    } else {
        schedule
    }
}

/// Opens the editor on a task another part of the window shows.
pub fn edit(view: &mut SettingsView, task: Value, cx: &mut Context<SettingsView>) {
    super::scheduled_editor::open(view, Some(task), None, cx);
}

/// `scheduledTasks.setEnabled` / `runNow` / `delete`, then a fresh snapshot.
fn act(
    view: &mut SettingsView,
    method: &'static str,
    payload: Value,
    cx: &mut Context<SettingsView>,
) {
    if view.scratch.contains_key(BUSY) {
        return;
    }
    view.scratch.insert(BUSY.into(), Value::Bool(true));
    view.open_menu = None;
    cx.notify();
    let settings = cx.entity().downgrade();
    view.session.update(cx, |session, cx| {
        session.rpc(method, payload, cx, move |_, result, cx| {
            // Re-reading the list subscribes through the session, which is mid-update here.
            cx.defer(move |cx| {
                let _ = settings.update(cx, |view, cx| {
                    view.scratch.remove(BUSY);
                    if let Err(error) = result {
                        crate::toast::show(
                            crate::toast::Toast::new(
                                crate::toast::Kind::Error,
                                t("Could not update scheduled task"),
                            )
                            .description(error),
                            cx,
                        );
                    }
                    // The page reads `scheduledTasks.subscribe` once; read it again for the change.
                    view.data.remove(KEY);
                    super::opened(view, cx);
                    cx.notify();
                });
            });
        });
    });
}

/// `ScheduledTaskRow`.
fn task_row(
    view: &SettingsView,
    task: &Value,
    zone: Option<&str>,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let id = task["id"].as_str().unwrap_or_default().to_owned();
    let title = task["title"].as_str().unwrap_or_default().to_owned();
    let enabled = task["enabled"].as_bool().unwrap_or(false);
    let webhook = task["schedule"]["type"] == "webhook";
    let denied = {
        let session = view.session.read(cx);
        session.grants.deny("orchestration:operate")
    };
    let busy = denied || view.scratch.contains_key(BUSY);
    let state = if let Some(policy) = task["blockedByPolicy"].as_str() {
        policy.to_owned()
    } else if !enabled {
        crate::i18n::meaning(0x93ef_e2d3_1392_f93f, "Paused").into()
    } else if webhook {
        t("Listening").into()
    } else if let Some(next) = task["nextRunAt"].as_str() {
        tr!("Next run {}", _ = next_run_label(next))
    } else {
        t("Not scheduled").into()
    };
    let last = task["lastRunStatus"].as_str().unwrap_or("never");
    let success: Hsla = rgb(0x00_bc_7d).into();
    let info: Hsla = rgb(0x2b_7f_ff).into();
    let tint = if theme.is_dark() { 0.16 } else { 0.08 };
    let status_badge = match last {
        "failed" => Some((
            crate::i18n::meaning(0x3151_fa57_7f0a_6433, "Failed"),
            theme.error_foreground,
            theme.destructive.opacity(tint),
        )),
        "succeeded" => Some((
            t("Succeeded"),
            theme.success_foreground,
            success.opacity(tint),
        )),
        "running" => Some((
            crate::i18n::meaning(0xfc52_382a_95ac_165d, "Running"),
            theme.info_foreground,
            info.opacity(tint),
        )),
        _ => None,
    };
    let status = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_2()
        .child(format!(
            "{} · {state}",
            schedule_label(
                &task["schedule"],
                zone_label(zone, task["nextRunAt"].as_str()).as_deref()
            )
        ))
        .children(status_badge.map(|(label, fg, bg)| badge_label(label, fg, bg)))
        .children(task["lastRunError"].as_str().map(|error| {
            div()
                .text_color(theme.error_foreground)
                .child(error.to_owned())
        }));

    let menu_id = SharedString::from(format!("scheduled-menu-{id}"));
    let open = view.open_menu.as_ref() == Some(&menu_id);
    let item = |key: &str, icon_name: &'static str, label: &'static str| {
        widgets::menu_item(
            SharedString::from(format!("scheduled-{key}-{id}")),
            Some(icon(icon_name, dp(16.), theme.foreground.opacity(0.8)).into_any_element()),
            label,
            false,
            false,
            theme,
        )
        .h(dp(28.))
    };
    let popup = open.then(|| {
        let (run_id, delete_id) = (id.clone(), id.clone());
        let delete_title = title.clone();
        deferred(
            div().absolute().top(dp(32.)).right_0().child(
                crate::menu::surface(theme)
                    .id(SharedString::from(format!("scheduled-popup-{id}")))
                    .min_w(dp(160.))
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| this.pressed_outside(cx)))
                    .child(
                        item(
                            "edit",
                            "pencil",
                            crate::i18n::meaning(0xb0d6_a54d_a63a_a886, "Edit"),
                        )
                        .on_click(cx.listener({
                            let task = task.clone();
                            move |this, _, _, cx| {
                                this.open_menu = None;
                                super::scheduled_editor::open(this, Some(task.clone()), None, cx);
                            }
                        })),
                    )
                    .when(!webhook, |menu| {
                        menu.child(item("run", "play", t("Run now")).on_click(cx.listener(
                            move |this, _, _, cx| {
                                act(this, "scheduledTasks.runNow", json!({ "id": run_id }), cx);
                            },
                        )))
                    })
                    .when(webhook, |menu| {
                        menu.child(item("deliveries", "inbox", t("Deliveries")).on_click(
                            cx.listener({
                                let task = task.clone();
                                move |this, _, _, cx| {
                                    this.open_menu = None;
                                    super::scheduled_deliveries::open(this, task.clone(), cx);
                                }
                            }),
                        ))
                    })
                    .child(div().mx_1().my_1().h(px(1.)).bg(theme.border))
                    .child(
                        item(
                            "delete",
                            "trash-2",
                            crate::i18n::meaning(0xfdf2_73ca_647a_967f, "Delete"),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open_menu = None;
                            let id = delete_id.clone();
                            this.confirm(
                                tr!("Delete \"{title}\"?", title = delete_title),
                                t("This cannot be undone."),
                                move |this, cx| {
                                    act(this, "scheduledTasks.delete", json!({ "id": id }), cx);
                                },
                                cx,
                            );
                        })),
                    ),
            ),
        )
        .with_priority(1)
        .into_any_element()
    });
    let switch_id = id.clone();
    let control = div()
        .flex()
        .items_center()
        .gap_2()
        .child(
            widgets::switch(
                SharedString::from(format!("scheduled-enabled-{id}")),
                enabled,
                busy,
                theme,
            )
            .when(!denied, |switch| {
                switch.on_click(cx.listener(move |this, _, _, cx| {
                    act(
                        this,
                        "scheduledTasks.setEnabled",
                        json!({ "id": switch_id, "enabled": !enabled }),
                        cx,
                    );
                }))
            }),
        )
        .child(
            div()
                .relative()
                .child(
                    widgets::ghost_button(menu_id.clone(), Some("ellipsis"), None, 28., theme)
                        .when(busy, |button| button.opacity(0.64))
                        .when(!denied, |button| {
                            button.on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_menu(menu_id.clone(), cx);
                            }))
                        }),
                )
                .children(popup),
        );
    Row::new(title)
        .description_element(
            div()
                .line_clamp(2)
                .child(task["prompt"].as_str().unwrap_or_default().to_owned()),
        )
        .status(status)
        .control(control)
        .render(theme)
}
