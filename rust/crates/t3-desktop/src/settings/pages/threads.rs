//! `ThreadsSettingsPanel`: new projects, new threads (`ProjectDefaultsSettings category="general"`),
//! snooze options, usage limits, auto-settle and text generation.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, deferred, div,
};
use serde_json::{Value, json};

use super::{Choice, FIT, choices};
use crate::i18n::t;
use crate::prefs::dp;
use crate::settings::lock::only_locked;
use crate::settings::widgets::{self, Row};
use crate::settings::{SettingsView, page_section, title};
use crate::theme::Theme;
use crate::ui::Tipped as _;
use crate::ui::icon;

/// `runtimeModeConfig`.
pub fn permission_choices() -> Vec<Choice> {
    [
        (
            "approval-required",
            t("Supervised"),
            t("Ask before commands and file changes."),
            "lock",
        ),
        (
            "auto-accept-edits",
            t("Auto-accept edits"),
            t("Auto-approve edits, ask before other actions."),
            "pen-line",
        ),
        (
            "auto",
            t("Auto"),
            t("Supported providers approve routine actions; others still ask."),
            "shield-check",
        ),
        (
            "full-access",
            t("Full access"),
            t("Allow commands and edits without prompts."),
            "shield-off",
        ),
    ]
    .into_iter()
    .map(|(value, label, description, icon)| Choice {
        icon: Some(icon),
        description: Some(description.into()),
        ..Choice::new(value, label)
    })
    .collect()
}

pub fn render(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let base = view.str("addProjectBaseDirectory", cx);
    let base_field = view.text_field(
        "add-project-starts-in",
        &base,
        "~/",
        Some(288.),
        window,
        cx,
        |this, text, cx| this.update(vec![("addProjectBaseDirectory", Value::from(text))], cx),
    );
    let new_projects = vec![
        Row::new(title("add-project-starts-in"))
            .description(t(
                "Leave empty to use \"~/\" when the Add Project browser opens.",
            ))
            .reset(view.reset_for(
                "add-project-starts-in",
                "addProjectBaseDirectory",
                theme,
                cx,
            ))
            .control(base_field)
            .render(theme),
        view.switch_row(
            "ghq-clone-layout",
            t("Clones go to github.com/owner/repo under the folder above, like ghq."),
            "ghqCloneLayout",
            theme,
            cx,
        ),
    ];

    let project = view.in_project();
    let saved_model = view.value("defaultModelSelection", cx);
    let mut new_threads = vec![
        Row::new(t("Model"))
            .description(if project {
                t("Model for new threads in this project.")
            } else if saved_model.is_null() {
                t("Default model for new threads, selected automatically. Projects can override it.")
            } else {
                t("Default model for new threads. Projects can override it.")
            })
            .status_when(view.default_model_note(&saved_model, cx))
            .reset(view.reset_for("default-model", "defaultModelSelection", theme, cx))
            .control(view.model_control("default-model", "defaultModelSelection", false, theme, cx))
            .render(theme),
        Row::new(title("fallback-model"))
            .description(t(
                "Used for new threads when the default model's provider is out of usage.",
            ))
            .reset(view.reset_for("fallback-model", "fallbackModelSelection", theme, cx))
            .control(view.model_control("fallback-model", "fallbackModelSelection", true, theme, cx))
            .render(theme),
        view.select_row(
            "default-permissions",
            if project {
                t("Permissions for new threads in this project.")
            } else {
                t("Default permissions for new threads. Projects can override them.")
            },
            "defaultRuntimeMode",
            permission_choices(),
            FIT,
            theme,
            cx,
        ),
        Row::new(t("Workspace"))
            .description(if project {
                t("Where new threads in this project start.")
            } else {
                t("Where new threads start. Projects and their t3.json can override it.")
            })
            .reset(view.reset_for("new-threads", "defaultThreadEnvMode", theme, cx))
            .control(view.select(
                "new-threads",
                &match view.value("defaultThreadEnvMode", cx) {
                    Value::Null => Value::from("local"),
                    mode => mode,
                },
                choices(&[
                    ("local", t("Current checkout")),
                    ("worktree", t("New worktree")),
                ]),
                FIT,
                theme,
                cx,
                |this, value, cx| this.update(vec![("defaultThreadEnvMode", value)], cx),
            ))
            .render(theme),
    ];

    if project {
        // The fallback applies to every project of a machine.
        new_threads.remove(1);
    }
    let snooze = (!project).then(|| vec![snooze_presets(view, theme, window, cx)]);

    let usage_limits = vec![
        view.switch_row(
            "auto-resume-limited-threads",
            t("Automatically resume threads when their usage limits reset. You can cancel auto-resume in each thread."),
            "autoResumeLimitedThreads",
            theme,
            cx,
        ),
        view.switch_row(
            "snooze-limited-threads",
            t("Snooze threads until their usage limits reset. Enable auto-resume to continue the agent after the reset."),
            "snoozeLimitedThreads",
            theme,
            cx,
        ),
    ];

    let days = view.value("sidebarAutoSettleAfterDays", cx);
    let inactive_on = !days.is_null();
    let mut auto_settle = vec![
        view.switch_row(
            "auto-settle-merged-threads",
            t("Settle a thread when its pull request merges. Closed pull requests still settle automatically."),
            "sidebarAutoSettleOnMerge",
            theme,
            cx,
        ),
        Row::new(title("auto-settle-inactive-threads"))
            .description(t("Sidebar threads with no activity for this long settle automatically."))
            .reset(view.reset_for(
                "auto-settle-inactive-threads",
                "sidebarAutoSettleAfterDays",
                theme,
                cx,
            ))
            .control(view.switch(
                "auto-settle-inactive-threads",
                inactive_on,
                move |this, cx| {
                    let next = if inactive_on { Value::Null } else { Value::from(7) };
                    this.update(vec![("sidebarAutoSettleAfterDays", next)], cx);
                },
                theme,
                cx,
            ))
            .render(theme),
    ];
    if let Some(days) = days.as_i64() {
        let field = view.text_field(
            "days-before-auto-settle",
            &days.to_string(),
            "",
            Some(96.),
            window,
            cx,
            |this, text, cx| {
                // `AutoSettleDaysInput`: whole days from 1 to 365; anything else is put back.
                match text.trim().parse::<i64>() {
                    Ok(days) if (1..=365).contains(&days) => {
                        this.update(vec![("sidebarAutoSettleAfterDays", Value::from(days))], cx);
                    }
                    _ => cx.notify(),
                }
            },
        );
        auto_settle.push(
            Row::new(title("days-before-auto-settle"))
                .description(t("Any new activity un-settles a thread automatically."))
                .reset(only_locked(view.lock("sidebarAutoSettleAfterDays", cx)))
                .control(field)
                .render(theme),
        );
        let scoped = view
            .session
            .read(cx)
            .capabilities
            .as_ref()
            .and_then(|capabilities| serde_json::to_value(capabilities).ok())
            .is_some_and(|value| value["threadAutoSettlementScope"].as_bool() == Some(true));
        if scoped {
            auto_settle.push(
                Row::new(t("Keep threads with a PR"))
                    .description(
                        t("Inactivity does not settle threads with a pull request. Merge and close still do."),
                    )
                    .reset(view.reset_for(
                        "keep-threads-with-pr",
                        "sidebarAutoSettleKeepPullRequests",
                        theme,
                        cx,
                    ))
                    .control({
                        let keep = view.bool("sidebarAutoSettleKeepPullRequests", cx);
                        view.switch(
                            "keep-threads-with-pr",
                            keep,
                            move |this, cx| {
                                this.update(
                                    vec![("sidebarAutoSettleKeepPullRequests", Value::Bool(!keep))],
                                    cx,
                                );
                            },
                            theme,
                            cx,
                        )
                    })
                    .render(theme),
            );
        }
    }

    let instructions = view.str("threadTitleInstructions", cx);
    let instructions_field = view.text_area(
        "thread-title-instructions",
        &instructions,
        t("Keep titles to a few words. Lead with the main subject."),
        window,
        cx,
        |this, text, cx| this.update(vec![("threadTitleInstructions", Value::from(text))], cx),
    );
    let streaming = if view.mixed("responseStreamingMode", cx) {
        t("The selected targets use different streaming modes.")
    } else if view.str("responseStreamingMode", cx) == "paragraph" {
        t("Each paragraph or code block appears as soon as it is complete.")
    } else {
        t("Text appears once the agent finishes its turn.")
    };
    let advanced = vec![
        Row::new(title("thread-title-instructions"))
            .description(t(
                "Appended to the prompt for new and regenerated thread titles.",
            ))
            .reset(view.reset_for(
                "thread-title-instructions",
                "threadTitleInstructions",
                theme,
                cx,
            ))
            .children(instructions_field)
            .render(theme),
        view.select_row(
            "response-streaming",
            streaming,
            "responseStreamingMode",
            vec![
                Choice {
                    description: Some(t("Text appears once the agent finishes its turn.").into()),
                    ..Choice::new("turn", t("Wait for the full response"))
                },
                Choice {
                    description: Some(
                        t("Each paragraph or code block appears as soon as it is complete.").into(),
                    ),
                    ..Choice::new("paragraph", t("Show finished paragraphs"))
                },
            ],
            192.,
            theme,
            cx,
        ),
    ];
    let text_generation = vec![
        Row::new(title("text-generation-model"))
            .description(
                t("For thread titles and other generated text. Source control has its own setting. Text generators from Providers also appear here."),
            )
            .reset(view.reset_for(
                "text-generation-model",
                "textGenerationModelSelection",
                theme,
                cx,
            ))
            .control(view.model_control(
                "text-generation-model",
                "textGenerationModelSelection",
                false,
                theme,
                cx,
            ))
            .render(theme),
        view.switch_row(
            "prompt-suggestions",
            t("Show a predicted next message in the empty composer after a Claude or Codex turn. Tab uses it. Each is an extra cached request on your plan. Needs Codex 0.165+. Claude threads update on restart."),
            "promptSuggestionsEnabled",
            theme,
            cx,
        ),
        view.advanced("text-generation", advanced, theme, cx),
    ];

    let mut sections = vec![
        page_section("new-projects", t("New projects"), new_projects, theme),
        page_section("project-defaults", t("New threads"), new_threads, theme),
    ];
    sections.extend(snooze.map(|rows| page_section("snooze", t("Snooze"), rows, theme)));
    sections.extend([
        page_section("usage-limits", t("Usage limits"), usage_limits, theme),
        page_section("auto-settle", t("Auto-settle"), auto_settle, theme),
        page_section(
            "text-generation",
            t("Text generation"),
            text_generation,
            theme,
        ),
    ]);
    sections
}

/// Snooze presets as the editor holds them.
#[derive(Clone)]
enum Preset {
    After(i64),
    At(String, String),
}

fn parse(value: &Value) -> Vec<Preset> {
    value
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(|entry| match entry["kind"].as_str()? {
                    "after" => Some(Preset::After(entry["minutes"].as_i64()?)),
                    "at" => Some(Preset::At(
                        entry["day"].as_str()?.to_owned(),
                        entry["time"].as_str()?.to_owned(),
                    )),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

fn encode(presets: &[Preset]) -> Value {
    Value::Array(
        presets
            .iter()
            .map(|preset| match preset {
                Preset::After(minutes) => json!({ "kind": "after", "minutes": minutes }),
                Preset::At(day, time) => json!({ "kind": "at", "day": day, "time": time }),
            })
            .collect(),
    )
}

fn split(minutes: i64) -> (i64, &'static str) {
    if minutes % (24 * 60) == 0 {
        (minutes / (24 * 60), "days")
    } else if minutes % 60 == 0 {
        (minutes / 60, "hours")
    } else {
        (minutes, "minutes")
    }
}

fn unit_minutes(unit: &str) -> i64 {
    match unit {
        "days" => 24 * 60,
        "hours" => 60,
        _ => 1,
    }
}

const WHEN: [(&str, &str); 10] = [
    ("after", "In"),
    ("today", "Today"),
    ("tomorrow", "Tomorrow"),
    ("monday", "Monday"),
    ("tuesday", "Tuesday"),
    ("wednesday", "Wednesday"),
    ("thursday", "Thursday"),
    ("friday", "Friday"),
    ("saturday", "Saturday"),
    ("sunday", "Sunday"),
];

/// `ADD_CANDIDATES`: the defaults, then 30 minutes, Saturday 09:00 and a day.
fn next_candidate(presets: &[Preset]) -> Preset {
    let id = |preset: &Preset| match preset {
        Preset::After(minutes) => format!("after:{minutes}"),
        Preset::At(day, time) => format!("at:{day}:{time}"),
    };
    let used: Vec<String> = presets.iter().map(id).collect();
    [
        Preset::After(60),
        Preset::After(180),
        Preset::At("today".into(), "18:00".into()),
        Preset::At("tomorrow".into(), "09:00".into()),
        Preset::At("monday".into(), "09:00".into()),
        Preset::After(30),
        Preset::At("saturday".into(), "09:00".into()),
        Preset::After(24 * 60),
    ]
    .into_iter()
    .find(|candidate| !used.contains(&id(candidate)))
    .unwrap_or(Preset::After(60))
}

/// `SnoozePresetsRow`.
fn snooze_presets(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let value = view.value("snoozePresets", cx);
    let presets = parse(&value);
    let now = crate::time::now_ms();
    let save = |presets: Vec<Preset>| {
        move |this: &mut SettingsView, cx: &mut Context<SettingsView>| {
            this.update(vec![("snoozePresets", encode(&presets))], cx);
        }
    };
    // Listed soonest first, like the menu (`sortSnoozePresets`).
    let wake = |preset: &Preset| {
        crate::snooze::presets(Some(&encode(std::slice::from_ref(preset))), now)
            .into_iter()
            .find(|preview| preview.id != "indefinitely")
            .and_then(|preview| crate::time::parse_iso_ms(&preview.until))
            .unwrap_or(i64::MAX)
    };
    let mut order: Vec<usize> = (0..presets.len()).collect();
    order.sort_by_key(|index| wake(&presets[*index]));
    let mut rows: Vec<AnyElement> = Vec::new();
    for index in order {
        let preset = &presets[index];
        let when_value = match preset {
            Preset::After(_) => "after".to_owned(),
            Preset::At(day, _) => day.clone(),
        };
        let when = view.select(
            &format!("snooze-when-{index}"),
            &Value::from(when_value),
            choices(&WHEN),
            144.,
            theme,
            cx,
            {
                let presets = presets.clone();
                move |this, picked, cx| {
                    let mut next = presets.clone();
                    let picked = picked.as_str().unwrap_or("after").to_owned();
                    next[index] = match (&next[index], picked.as_str()) {
                        (Preset::After(minutes), "after") => Preset::After(*minutes),
                        (_, "after") => Preset::After(60),
                        (Preset::At(_, time), day) => Preset::At(day.to_owned(), time.clone()),
                        (Preset::After(_), day) => Preset::At(day.to_owned(), "09:00".into()),
                    };
                    save(next)(this, cx);
                }
            },
        );
        let mut line = div().flex().items_center().gap_2().h(dp(28.)).child(when);
        match preset {
            Preset::After(minutes) => {
                let (amount, unit) = split(*minutes);
                let step = |delta: i64| {
                    let presets = presets.clone();
                    move |this: &mut SettingsView, cx: &mut Context<SettingsView>| {
                        let mut next = presets.clone();
                        let amount = (amount + delta).max(1);
                        next[index] = Preset::After(amount * unit_minutes(unit));
                        save(next)(this, cx);
                    }
                };
                let minus = step(-1);
                let plus = step(1);
                let amount_field = view.unframed_field(
                    &format!("snooze-amount-{index}"),
                    &amount.to_string(),
                    "",
                    window,
                    cx,
                    {
                        let presets = presets.clone();
                        move |this, text, cx| {
                            if let Ok(amount) = text.trim().parse::<i64>()
                                && amount >= 1
                            {
                                let mut next = presets.clone();
                                next[index] = Preset::After(amount * unit_minutes(unit));
                                save(next)(this, cx);
                            } else {
                                cx.notify();
                            }
                        }
                    },
                );
                let stepper = |id: String, name: &'static str, disabled: bool| {
                    div()
                        .id(SharedString::from(id))
                        .flex()
                        .items_center()
                        .justify_center()
                        .w(dp(34.))
                        .h_full()
                        .when(disabled, |button| button.opacity(0.64))
                        .when(!disabled, Styled::cursor_pointer)
                        .child(icon(name, dp(16.), theme.foreground))
                };
                line = line
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .w(dp(128.))
                            .h(dp(28.))
                            .rounded(dp(8.))
                            .border_1()
                            .border_color(theme.input)
                            .bg(widgets::field_bg(theme))
                            .child(
                                stepper(format!("snooze-minus-{index}"), "minus", amount <= 1)
                                    .on_click(cx.listener(move |this, _, _, cx| minus(this, cx))),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .child(amount_field.text_center()),
                            )
                            .child(
                                stepper(format!("snooze-plus-{index}"), "plus", false)
                                    .on_click(cx.listener(move |this, _, _, cx| plus(this, cx))),
                            ),
                    )
                    .child(view.select(
                        &format!("snooze-unit-{index}"),
                        &Value::from(unit),
                        if amount == 1 {
                            choices(&[("minutes", "minute"), ("hours", "hour"), ("days", "day")])
                        } else {
                            choices(&[("minutes", "minutes"), ("hours", "hours"), ("days", "days")])
                        },
                        144.,
                        theme,
                        cx,
                        {
                            let presets = presets.clone();
                            move |this, picked, cx| {
                                let mut next = presets.clone();
                                next[index] = Preset::After(
                                    amount * unit_minutes(picked.as_str().unwrap_or("hours")),
                                );
                                save(next)(this, cx);
                            }
                        },
                    ));
            }
            Preset::At(_, time) => {
                let time_field = view.text_field(
                    &format!("snooze-time-{index}"),
                    time,
                    "09:00",
                    Some(128.),
                    window,
                    cx,
                    {
                        let presets = presets.clone();
                        move |this, text, cx| {
                            let valid = text.split_once(':').is_some_and(|(h, m)| {
                                h.parse::<u8>().is_ok_and(|h| h < 24)
                                    && m.len() == 2
                                    && m.parse::<u8>().is_ok_and(|m| m < 60)
                            });
                            if valid {
                                let mut next = presets.clone();
                                if let Preset::At(day, _) = &next[index] {
                                    next[index] = Preset::At(day.clone(), text.clone());
                                }
                                save(next)(this, cx);
                            } else {
                                cx.notify();
                            }
                        }
                    },
                );
                line = line
                    .child(
                        div()
                            .text_xs()
                            .line_height(dp(16.))
                            .text_color(theme.muted_foreground)
                            .child("at"),
                    )
                    .child(div().relative().child(time_field).child(
                        div().absolute().right(dp(10.)).top(dp(7.)).child(icon(
                            "clock",
                            dp(14.),
                            theme.foreground,
                        )),
                    ));
            }
        }
        let preview = crate::snooze::presets(Some(&encode(std::slice::from_ref(preset))), now)
            .into_iter()
            .find(|preview| preview.id != "indefinitely" && !preview.until.is_empty());
        let remove = {
            let mut next = presets.clone();
            next.remove(index);
            save(next)
        };
        line = line
            .child(div().flex_1())
            .children(preview.map(|preview| {
                div()
                    .flex()
                    .items_baseline()
                    .text_xs()
                    .line_height(dp(15.))
                    .child(div().text_color(theme.foreground).child(preview.label))
                    .child(
                        div()
                            .pl_1()
                            .text_color(theme.muted_foreground)
                            .child(preview.when),
                    )
            }))
            .child(
                widgets::ghost_button(
                    SharedString::from(format!("snooze-remove-{index}")),
                    None,
                    None,
                    28.,
                    theme,
                )
                .child(icon("x", dp(16.), theme.muted_foreground))
                .tip(t("Remove"))
                .on_click(cx.listener(move |this, _, _, cx| remove(this, cx))),
            );
        rows.push(line.into_any_element());
    }
    let menu: Vec<String> = crate::snooze::presets(Some(&value), now)
        .into_iter()
        .map(|preset| preset.label)
        .collect();
    let add = {
        let mut next = presets.clone();
        next.push(next_candidate(&presets));
        save(next)
    };
    let foreground = theme.foreground;
    let hover = theme.accent;
    Row::new(title("snooze-options"))
        .description(
            t("Choices in every snooze menu, listed soonest first. Weekdays mean the next one after today."),
        )
        .reset(view.reset_for("snooze-options", "snoozePresets", theme, cx))
        .children(
            div()
                .flex()
                .flex_col()
                .gap(dp(6.))
                .pt_3()
                .pb_3()
                .children(rows)
                .child(
                    div()
                        .text_xs()
                        .line_height(dp(16.))
                        .text_color(theme.muted_foreground)
                        .child(tr!("Menu now: {options}", options = menu.join(" · "))),
                )
                .child(
                    div()
                        .id("snooze-add")
                        .flex()
                        .items_center()
                        .gap(dp(6.))
                        .w(dp(108.))
                        .h(dp(28.))
                        .px(dp(6.))
                        .rounded(dp(6.))
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.muted_foreground)
                        .cursor_pointer()
                        .hover(move |style| style.bg(hover).text_color(foreground))
                        .child(icon("plus", dp(16.), theme.muted_foreground))
                        .child(t("Add option"))
                        .on_click(cx.listener(move |this, _, _, cx| add(this, cx))),
                ),
        )
        .render(theme)
}

impl SettingsView {
    /// Whether the machines in scope start new threads with different models, and whether they all
    /// pick theirs (`defaultModelSelectionsAreMixed`, `automaticModel`).
    fn mixed_model(&self, cx: &gpui_kit::App) -> Option<bool> {
        let host = self.host.read(cx);
        let projects = self.project_scope(cx);
        let models: Vec<(Value, Value)> = (self.targets(cx).into_iter())
            .map(|target| {
                let stored = self.value_on(target, "defaultModelSelection", cx);
                let effective = if stored.is_null() {
                    let project = projects.iter().find(|(server, _)| *server == target);
                    let project = project.map(|(_, project)| project);
                    json!(host.machine(target).automatic_model(project))
                } else {
                    stored.clone()
                };
                (stored, effective)
            })
            .collect();
        (models.iter().any(|model| *model != models[0]))
            .then(|| models.iter().all(|(stored, _)| stored.is_null()))
    }

    /// The words under the Model row: the machines differ, or the saved model cannot run.
    pub(super) fn default_model_note(&self, saved: &Value, cx: &gpui_kit::App) -> Option<String> {
        match self.mixed_model(cx) {
            Some(true) => Some(
                t("Automatic defaults differ. Select one environment or choose a shared model to edit effort.")
                    .to_owned(),
            ),
            Some(false) => Some(
                t("Defaults differ. Select one environment or choose a shared model to edit effort.")
                    .to_owned(),
            ),
            None => provider_note(self.session.read(cx), saved),
        }
    }

    /// [`Self::model_picker`] with the options of its model beside it.
    pub(super) fn model_control(
        &self,
        id: &str,
        key: &'static str,
        none: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let picker = self.model_picker(id, key, none, theme, cx);
        let saved = self.value(key, cx);
        let differs = if key == "defaultModelSelection" {
            self.mixed_model(cx).is_some() || provider_note(self.session.read(cx), &saved).is_some()
        } else {
            self.mixed(key, cx)
        };
        let shown = if saved.is_null() && !none {
            self.automatic_selection(cx)
        } else {
            saved
        };
        let options = (!differs && !shown.is_null())
            .then(|| {
                self.model_options(id, &shown, theme, cx, move |this, next, cx| {
                    this.update(vec![(key, next)], cx);
                })
            })
            .flatten();
        div()
            .flex()
            .flex_wrap()
            .min_w_0()
            .items_center()
            .justify_end()
            .gap(dp(6.))
            .child(picker)
            .children(options)
            .into_any_element()
    }

    /// What a new thread starts with while no model is saved.
    fn automatic_selection(&self, cx: &gpui_kit::App) -> Value {
        let project = self.project_scope(cx).into_iter().next();
        let session = self.session.read(cx);
        json!(session.automatic_model(project.map(|(_, project)| project).as_ref()))
    }

    /// The model trigger and its list (`ProviderModelPicker` in settings): the provider's mark
    /// and the model's name; `none` offers "None" first.
    pub fn model_picker(
        &self,
        id: &str,
        key: &'static str,
        none: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let selection = self.value(key, cx);
        let session = self.session.read(cx);
        let generators = text_generators(&session.server_settings);
        let mut entries: Vec<(Value, String, AnyElement)> = Vec::new();
        // Text generators write titles and source control text, but never review guides.
        let generates = matches!(
            key,
            "textGenerationModelSelection"
                | "sourceControlWriterModelSelection"
                | "speechPostProcessingModelSelection"
        );
        if generates {
            for (instance, label, model) in &generators {
                entries.push((
                    json!({ "instanceId": instance, "model": model }),
                    model.clone(),
                    letter_badge(label, theme).into_any_element(),
                ));
            }
        }
        for provider in session.usable_providers() {
            for model in &provider.models {
                entries.push((
                    json!({ "instanceId": provider.instance_id, "model": model.slug }),
                    model.name.clone(),
                    crate::ui::provider_icon(
                        provider.instance_id.as_ref(),
                        session,
                        dp(16.),
                        theme,
                    ),
                ));
            }
        }
        let matches = |entry: &Value, selection: &Value| {
            entry["instanceId"] == selection["instanceId"] && entry["model"] == selection["model"]
        };
        let shown = if selection.is_null() && !none {
            self.automatic_selection(cx)
        } else {
            selection.clone()
        };
        let current = entries
            .iter()
            .position(|(value, _, _)| matches(value, &shown));
        let menu_id = SharedString::from(format!("{id}-model"));
        let open = self.open_menu.as_ref() == Some(&menu_id);
        let mixed = if key == "defaultModelSelection" {
            (self.mixed_model(cx)).map(|automatic| match automatic {
                true => t("Automatic (mixed)"),
                false => t("Mixed"),
            })
        } else {
            self.mixed(key, cx).then(|| t("Mixed"))
        };
        let differs = mixed.is_some();
        let label = match current {
            _ if mixed.is_some() => mixed.unwrap_or_default().to_owned(),
            Some(at) => entries[at].1.clone(),
            None if shown.is_null() => {
                crate::i18n::meaning(0x3677_31ba_52fe_87d8, "None").to_owned()
            }
            None => shown["model"]
                .as_str()
                .unwrap_or(crate::i18n::meaning(0x3677_31ba_52fe_87d8, "None"))
                .to_owned(),
        };
        let lead = current.map(|at| {
            let (value, _, _) = &entries[at];
            if generates
                && let Some((_, label, _)) = generators
                    .iter()
                    .find(|(instance, _, _)| value["instanceId"] == **instance)
            {
                letter_badge(label, theme).into_any_element()
            } else {
                crate::ui::provider_icon(
                    value["instanceId"].as_str().unwrap_or_default(),
                    session,
                    dp(16.),
                    theme,
                )
            }
        });
        let trigger = widgets::field(theme, None)
            .id(menu_id.clone())
            .gap(dp(6.))
            .px(dp(8.))
            .cursor_pointer()
            .children(lead)
            .child(div().line_height(dp(22.)).child(label))
            .on_click(cx.listener({
                let menu_id = menu_id.clone();
                move |this, _, _, cx| this.toggle_menu(menu_id.clone(), cx)
            }));
        let mut rows: Vec<AnyElement> = Vec::new();
        if open {
            let mut options: Vec<(Value, String, Option<AnyElement>)> = Vec::new();
            if none {
                options.push((
                    Value::Null,
                    crate::i18n::meaning(0x3677_31ba_52fe_87d8, "None").into(),
                    None,
                ));
            }
            for (value, label, mark) in entries {
                options.push((value, label, Some(mark)));
            }
            for (index, (value, label, mark)) in options.into_iter().enumerate() {
                let selected =
                    matches(&value, &selection) || (value.is_null() && selection.is_null());
                rows.push(
                    widgets::menu_item(
                        SharedString::from(format!("{id}-model-{index}")),
                        mark,
                        label,
                        selected,
                        false,
                        theme,
                    )
                    .when(selected, |row| row.bg(theme.accent))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_menu = None;
                        let kept = if differs {
                            Value::Null
                        } else {
                            this.value(key, cx)
                        };
                        let next = super::model_options::pick(&kept, value.clone());
                        this.update(vec![(key, next)], cx);
                    }))
                    .into_any_element(),
                );
            }
        }
        let popup = open.then(|| {
            deferred(
                div().absolute().top(dp(32.)).right_0().child(
                    crate::menu::surface(theme)
                        .id(SharedString::from(format!("{id}-model-popup")))
                        .min_w(dp(224.))
                        .max_h(dp(320.))
                        .overflow_y_scroll()
                        .on_mouse_down_out(cx.listener(|this, _, _, cx| this.pressed_outside(cx)))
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
}

/// Why the saved default model cannot run now (`providerNote`).
fn provider_note(session: &crate::session::Session, saved: &Value) -> Option<String> {
    let instance = saved["instanceId"].as_str()?;
    let Some(provider) = (session.providers.iter()).find(|entry| entry.instance_id == instance)
    else {
        return Some(t("This provider is not available on this environment.").to_owned());
    };
    let name = crate::composer::model_picker::provider_name(provider);
    if !session.has_on(provider, None) {
        return Some(tr!("{provider} is turned off.", provider = name));
    }
    (provider.availability.as_deref() == Some("unavailable"))
        .then(|| tr!("{provider} is unavailable.", provider = name))
}

/// The model a role of its own starts from: the first of `held` that can be used now.
pub(super) fn usable_model<'a>(
    session: &crate::session::Session,
    held: impl IntoIterator<Item = &'a Value>,
    generators: bool,
) -> Value {
    let generators = if generators {
        text_generators(&session.server_settings)
    } else {
        Vec::new()
    };
    held.into_iter()
        .find(|held| {
            held["instanceId"].as_str().is_some_and(|instance| {
                generators.iter().any(|(id, ..)| id == instance)
                    || session
                        .usable_providers()
                        .any(|provider| provider.instance_id.as_str() == instance)
            })
        })
        .cloned()
        .unwrap_or_else(|| json!(session.automatic_model(None)))
}

/// `textGenerators` entries that are on: id, label, and the model they answer with.
fn text_generators(settings: &Value) -> Vec<(String, String, String)> {
    let selected = &settings["textGenerationModelSelection"];
    settings["textGenerators"]
        .as_object()
        .map(|generators| {
            generators
                .iter()
                .filter(|(_, generator)| generator["enabled"].as_bool() != Some(false))
                .map(|(id, generator)| {
                    let model = if selected["instanceId"].as_str() == Some(id) {
                        selected["model"].as_str().unwrap_or_default().to_owned()
                    } else {
                        generator["model"].as_str().unwrap_or_default().to_owned()
                    };
                    (
                        id.clone(),
                        generator["label"].as_str().unwrap_or(id).to_owned(),
                        model,
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

/// A text generator's mark: its label's first letter in a 16px tile.
fn letter_badge(label: &str, theme: &Theme) -> impl IntoElement {
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(dp(16.))
        .rounded(dp(6.))
        .border_1()
        .border_color(theme.border)
        .bg(theme.card)
        .text_size(dp(8.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.foreground)
        .child(
            label
                .chars()
                .next()
                .map(|c| c.to_uppercase().to_string())
                .unwrap_or_default(),
        )
}
