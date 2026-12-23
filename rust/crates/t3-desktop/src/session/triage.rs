//! "Triage an issue" (`useStartTriage`): the server writes the session files and starts cloning
//! the matching source, then a No project draft opens with the playbook linked.

use std::time::Duration;

use gpui_kit::{App, Context, SharedString};
use serde_json::{Value, json};
use t3_client::t3_protocol::common::ProjectId;

use super::queue::Delivery;
use super::{DraftRestored, Outgoing, Session};
use crate::i18n::t;
use crate::toast::{self, Kind, Toast};

pub const CLI_COMMAND: &str = "npx t3 triage";
const PENDING: &str = "triage-pending";

/// A draft is a triage draft while its message still links the playbook file
/// (`isTriagePrompt`).
pub fn is_prompt(text: &str) -> bool {
    text.contains("[triage-playbook.md](")
}

pub fn copy_command(cx: &mut App) {
    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(CLI_COMMAND.into()));
}

fn fail(reason: &str, cx: &mut App) {
    toast::dismiss(PENDING, cx);
    toast::show(
        Toast::new(Kind::Error, t("Could not start triage"))
            .description(tr!(
                "{description} Run {command} in a terminal on that machine instead.",
                description = reason,
                command = CLI_COMMAND
            ))
            .timeout(Duration::ZERO)
            .action(t("Copy command"), copy_command),
        cx,
    );
}

impl Session {
    pub fn start_triage(&mut self, cx: &mut Context<Self>) {
        if self.scratch_root().is_none() {
            fail(
                t("This machine cannot start threads without a project."),
                cx,
            );
            return;
        }
        let asked_from = (self.selection.clone(), self.page);
        // The palette is already closed, and a slow network can hold up the source lookup.
        let pending = cx.spawn(async move |_, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(400))
                .await;
            cx.update(|cx| {
                toast::show(
                    Toast::new(Kind::Loading, t("Starting triage…"))
                        .id(PENDING)
                        .timeout(Duration::ZERO),
                    cx,
                );
            });
        });
        let os = match std::env::consts::OS {
            "macos" => "macOS",
            "windows" => "Windows",
            _ => "Linux",
        };
        let client = json!({
            "label": "T3 Code Desktop",
            "deviceType": "desktop",
            "os": os,
            "surface": "desktop",
            "appVersion": env!("CARGO_PKG_VERSION"),
        });
        self.rpc(
            "server.prepareTriage",
            json!({ "client": client }),
            cx,
            move |this, result, cx| {
                let prompt = match result {
                    Ok(value) => value["prompt"].as_str().unwrap_or_default().to_owned(),
                    Err(error) => {
                        drop(pending);
                        fail(&error, cx);
                        return;
                    }
                };
                this.rpc(
                    "projects.ensureScratch",
                    json!({}),
                    cx,
                    move |this, result: Result<Value, String>, cx| {
                        drop(pending);
                        let project = match result {
                            Ok(value) => value["projectId"].as_str().map(str::to_owned),
                            Err(error) => {
                                fail(&error, cx);
                                return;
                            }
                        };
                        toast::dismiss(PENDING, cx);
                        // Gone elsewhere while waiting: the draft stays closed.
                        let Some(project) =
                            project.filter(|_| asked_from == (this.selection.clone(), this.page))
                        else {
                            return;
                        };
                        let project = ProjectId::from(project);
                        this.start_draft(project, cx);
                        cx.emit(DraftRestored {
                            selection: this.selection.clone(),
                            focus: false,
                            message: Outgoing {
                                text: prompt,
                                context: None,
                                attachments: Vec::new(),
                                reply: None,
                                fresh: false,
                                compact: false,
                                delivery: Delivery::Auto,
                            },
                        });
                    },
                );
            },
        );
    }

    /// The machine a triage draft runs on, and its server's version.
    pub fn triage_machine(&self) -> (SharedString, Option<SharedString>) {
        let version = self.server_config["environment"]["serverVersion"].as_str();
        (
            self.environment_label().to_owned().into(),
            version.map(|version| format!("v{version}").into()),
        )
    }
}
