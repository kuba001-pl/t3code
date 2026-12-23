//! Whether T3 Code may read an agent's own usage files and sign-in (`UsageAccessDialog.tsx`).

use std::collections::HashSet;

use gpui_kit::{
    AnyElement, Context, Entity, EventEmitter, FocusHandle, FontWeight, IntoElement, ParentElement,
    Render, StatefulInteractiveElement, Styled, Window, div, px,
};
use serde_json::{Value, json};
use t3_client::t3_protocol::shell::ServerKey;

use super::UsageView;
use crate::dialog::{self, Dismissed};
use crate::i18n::t;
use crate::prefs::dp;
use crate::session::{Machine, Session};
use crate::settings::pages::providers::driver_label;
use crate::settings::widgets;
use crate::toast::{self, Kind, Toast};
use crate::ui::theme;

const TITLE: &str = "Show agent usage?";
const INTRO: &str = "T3 Code reads these from each agent, system-wide. Pick which agents to allow.";
const FAILED: &str = "Could not save usage access";

/// `UsageAccessPrompt`.
#[derive(Clone, PartialEq)]
pub struct Prompt {
    pub machine: ServerKey,
    pub instance: String,
    pub driver: String,
}

impl Prompt {
    fn key(&self) -> (ServerKey, String) {
        (self.machine, self.instance.clone())
    }
}

/// A machine, its name, and the agents asked about on it with their names.
type Group = (ServerKey, String, Vec<(Prompt, String)>);

/// `usageAccessReadsLabel`.
fn reads(driver: &str) -> &'static str {
    match driver {
        "claudeAgent" | "grok" | "antigravity" => t("Session history and sign-in"),
        "opencode" => t("Usage database and Go key"),
        "cursor" => t("Account usage from Cursor"),
        _ => t("Session history"),
    }
}

/// `unansweredUsageAccessRequests`: checked against the live settings, as a scan can run long.
fn unanswered(machine: &Machine, summary: &Value) -> Vec<Prompt> {
    if !machine.may("providers:manage") || machine.server_settings.is_null() {
        return Vec::new();
    }
    let instances = &machine.server_settings["providerInstances"];
    (summary["accessRequests"].as_array().into_iter())
        .flatten()
        .filter_map(|request| {
            let instance = request["instanceId"].as_str()?;
            let known = (machine.providers.iter())
                .any(|provider| provider.instance_id == instance && provider.enabled);
            (known && instances[instance]["usageAccess"].is_null()).then(|| Prompt {
                machine: machine.key,
                instance: instance.to_owned(),
                driver: request["driver"].as_str().unwrap_or_default().to_owned(),
            })
        })
        .collect()
}

impl UsageView {
    pub(super) fn access_prompts(&self, cx: &Context<Self>) -> Vec<Prompt> {
        let Some(replies) = self.replies() else {
            return Vec::new();
        };
        (self.session.read(cx).listed_machines().into_iter())
            .filter(|machine| machine.is_connected() && self.counts(machine.key))
            .filter_map(|machine| {
                let summary = replies.get(&machine.key)?.summary.as_ref()?;
                Some(unanswered(machine, summary))
            })
            .flatten()
            .collect()
    }
}

/// The question: the Usage page's content until it is answered, or a dialog for one agent.
pub struct Question {
    session: Entity<Session>,
    pub prompts: Vec<Prompt>,
    is_dialog: bool,
    declined: HashSet<(ServerKey, String)>,
    /// The answers still to be saved.
    saving: usize,
    failed: bool,
    focus: [FocusHandle; 2],
}

impl EventEmitter<Dismissed> for Question {}

impl Question {
    pub fn new(session: Entity<Session>, cx: &mut Context<Self>) -> Self {
        Self {
            session,
            prompts: Vec::new(),
            is_dialog: false,
            declined: HashSet::new(),
            saving: 0,
            failed: false,
            focus: [cx.focus_handle(), cx.focus_handle()],
        }
    }

    /// Asks for one agent from outside the page.
    pub fn dialog(
        session: Entity<Session>,
        prompt: Prompt,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let question = Self::new(session, cx);
        window.focus(&question.focus[0], cx);
        Self {
            prompts: vec![prompt],
            is_dialog: true,
            ..question
        }
    }

    fn answer(&mut self, allow: bool, cx: &mut Context<Self>) {
        if self.saving > 0 {
            return;
        }
        self.saving = self.prompts.len();
        self.failed = false;
        cx.notify();
        for prompt in self.prompts.clone() {
            let allowed = allow && !self.declined.contains(&prompt.key());
            let view = cx.entity().downgrade();
            self.session.update(cx, |session, cx| {
                let settings = &session.machine(prompt.machine).server_settings;
                let mut instance = settings["providerInstances"][&prompt.instance].clone();
                if !instance.is_object() {
                    instance = json!({ "driver": prompt.driver });
                }
                instance["usageAccess"] = if allowed { "allowed" } else { "denied" }.into();
                let input = json!({ "patch": {}, "providerInstanceMutation": {
                    "operation": "upsert", "instanceId": prompt.instance, "instance": instance,
                } });
                session.rpc_on(
                    prompt.machine,
                    "server.updateSettings",
                    input,
                    cx,
                    move |_, result, cx| {
                        cx.defer(move |cx| {
                            let _ = view.update(cx, |view, cx| view.saved(result.err(), cx));
                        });
                    },
                );
            });
        }
    }

    fn saved(&mut self, error: Option<String>, cx: &mut Context<Self>) {
        self.saving -= 1;
        // One toast, however many answers failed.
        if let Some(error) = error
            && !std::mem::replace(&mut self.failed, true)
        {
            toast::show(Toast::new(Kind::Error, t(FAILED)).description(error), cx);
        }
        if self.saving == 0 && !self.failed {
            cx.emit(Dismissed);
        }
        cx.notify();
    }

    fn rows(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = theme(cx).clone();
        let session = self.session.read(cx);
        let mut groups: Vec<Group> = Vec::new();
        for prompt in &self.prompts {
            let machine = session.machine(prompt.machine);
            let provider =
                (machine.providers.iter()).find(|provider| provider.instance_id == prompt.instance);
            let label = provider
                .and_then(|provider| provider.display_name.clone())
                .unwrap_or_else(|| driver_label(&prompt.driver));
            let row = (prompt.clone(), label);
            match groups.iter_mut().find(|(key, ..)| *key == prompt.machine) {
                Some((_, _, rows)) => rows.push(row),
                None => groups.push((
                    machine.key,
                    machine.environment_label().to_owned(),
                    vec![row],
                )),
            }
        }
        let several = groups.len() > 1;
        let saving = self.saving > 0;
        div()
            .flex()
            .flex_col()
            .gap_4()
            .children(groups.into_iter().map(|(_, label, rows)| {
                let title = several.then(|| {
                    div()
                        .px_1()
                        .text_xs()
                        .line_height(dp(16.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.muted_foreground)
                        .child(label)
                });
                let rows = rows.into_iter().map(|(prompt, label)| {
                    let key = prompt.key();
                    let allowed = !self.declined.contains(&key);
                    let id = format!("usage-access-{}-{}", key.0, key.1);
                    let mut toggle = widgets::switch(
                        gpui_kit::ElementId::Name(id.into()),
                        allowed,
                        saving,
                        &theme,
                    );
                    if !saving {
                        toggle = toggle.on_click(cx.listener(move |this, _, _, cx| {
                            if !this.declined.remove(&key) {
                                this.declined.insert(key.clone());
                            }
                            cx.notify();
                        }));
                    }
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .px(dp(14.))
                        .py_3()
                        .child(crate::ui::driver_icon(&prompt.driver, dp(20.), &theme))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .flex_1()
                                .min_w_0()
                                .gap(dp(2.))
                                .child(super::heading(label))
                                .child(
                                    div()
                                        .text_xs()
                                        .line_height(dp(16.))
                                        .text_color(theme.muted_foreground)
                                        .child(reads(&prompt.driver)),
                                ),
                        )
                        .child(toggle)
                        .into_any_element()
                });
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .children(title)
                    .child(widgets::group(rows.collect(), &theme))
            }))
    }

    fn actions(&self, cx: &mut Context<Self>) -> [AnyElement; 2] {
        let theme = theme(cx).clone();
        let saving = self.saving > 0;
        let none = (self.prompts.iter()).all(|prompt| self.declined.contains(&prompt.key()));
        let mut deny = dialog::outline_button(
            false,
            "usage-deny",
            t("Don't allow"),
            &self.focus[0],
            &theme,
        );
        if saving {
            deny = deny.opacity(0.64).cursor_default();
        } else {
            deny = deny.on_click(cx.listener(|this, _, _, cx| this.answer(false, cx)));
        }
        let mut allow =
            dialog::submit_button(false, t("Allow"), saving || none, &self.focus[1], &theme);
        if !saving && !none {
            allow = allow.on_click(cx.listener(|this, _, _, cx| this.answer(true, cx)));
        }
        [deny.into_any_element(), allow.into_any_element()]
    }
}

impl Render for Question {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let rows = self.rows(cx);
        let actions = self.actions(cx);
        if self.is_dialog {
            let view = cx.weak_entity();
            return dialog::Frame {
                id: "usage-access-dialog",
                width: 448.,
                title: t(TITLE).into(),
                description: Some(t(INTRO).into()),
                stops: self.focus.to_vec(),
                ..Default::default()
            }
            .render(
                rows,
                dialog::footer(&theme).children(actions),
                &theme,
                move |_, cx| {
                    let _ = view.update(cx, |_, cx| cx.emit(Dismissed));
                },
            )
            .into_any_element();
        }
        let height = f32::from(window.viewport_size().height) * 0.7;
        div()
            .flex()
            .flex_col()
            .justify_center()
            .mx_auto()
            .w_full()
            .max_w(dp(384.))
            .min_h(px(height.min(544.)))
            .gap_5()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_xl()
                            .line_height(dp(27.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(t(TITLE)),
                    )
                    .child(
                        div()
                            .text_sm()
                            .line_height(dp(20.))
                            .text_color(theme.muted_foreground)
                            .child(t(INTRO)),
                    ),
            )
            .child(rows)
            .child(div().flex().justify_end().gap_2().children(actions))
            .into_any_element()
    }
}
