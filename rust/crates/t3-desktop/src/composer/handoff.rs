//! The notice for a thread's move to a linked machine (`ThreadHandoffBanner.tsx`).

use gpui_kit::{App, Context, ParentElement, StatefulInteractiveElement, Styled, div};
use serde_json::{Value, json};
use t3_client::t3_protocol::shell::ServerKey;

use super::{Composer, Tint, notice_button, notice_dismiss, notice_row};
use crate::i18n::t;
use crate::session::{RequestThreadHandoff, Selection, Session, clones};
use crate::theme::Theme;
use crate::toast::{Kind, Toast};

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

impl Composer {
    /// `threadHandoffSendBlockReason`: the copy left behind takes no messages once the move is
    /// under way.
    pub(super) fn send_block(&self, cx: &App) -> Option<String> {
        let session = self.session.read(cx);
        if session.grants.deny("orchestration:operate") {
            return Some(t("This connection cannot change threads.").into());
        }
        // Saving a queued message sends nothing.
        if self.editing.is_none() && session.missing_folder().is_some() {
            return Some(t("Workspace folder missing").into());
        }
        let handoff = || {
            let Selection::Thread(id) = &session.selection else {
                return None;
            };
            let handoff = session.shell.threads.get(id)?.extra.get("handoff")?;
            let machine = text(&handoff["label"]);
            match handoff["state"].as_str()? {
                "departing" => Some(tr!("Moving to {machine}", machine)),
                "departed" => Some(tr!("Continues on {machine}", machine)),
                _ => None,
            }
        };
        let busy = || {
            let opens = matches!(session.selection, Selection::Thread(_));
            if session.rewinding.is_some() {
                Some(t("Rewinding conversation"))
            } else if opens && session.thread.read(cx).detail.is_none() {
                Some(t("Messages loading"))
            } else {
                None
            }
        };
        (handoff().or_else(|| busy().map(Into::into)))
            .or_else(|| session.clone_block().map(Into::into))
    }

    /// `useProjectCloneBanner`: the open project is still being cloned, or its clone failed.
    pub(super) fn clone_notice(
        &self,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> Option<(gpui_kit::Div, Tint)> {
        let session = self.session.read(cx);
        if let Some((title, failures)) = session.failed_copy() {
            let dismiss = notice_dismiss(
                "dismiss-file-copy",
                crate::i18n::meaning(0xa9c0_09dd_c444_e832, "Dismiss"),
                theme,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.session.update(cx, Session::dismiss_failed_copy);
            }));
            let (title, lines) = (title.to_owned(), failures.join("\n"));
            let row = notice_row("download", title, lines, dismiss, theme);
            return Some((row, Tint::of(theme.destructive, 0.32, theme)));
        }
        let clone = session.open_clone()?;
        let project = clone["projectId"].as_str()?.to_owned();
        let server = session.machine_of_project(&project).key;
        let name = clones::name(clone);
        let button =
            |id, label, act: fn(&mut Session, ServerKey, String, &mut Context<Session>)| {
                let project = project.clone();
                notice_button(id, label, theme).on_click(cx.listener(move |this, _, _, cx| {
                    let project = project.clone();
                    this.session
                        .update(cx, |session, cx| act(session, server, project, cx));
                }))
            };
        let actions = div().flex().flex_none().gap_1();
        let (tint, title, description, actions) = match clone["phase"].as_str()? {
            "running" => (
                Tint::none(theme),
                tr!("Cloning {name}", name),
                clones::progress(clone),
                actions.child(button("cancel-clone", t("Cancel"), Session::cancel_clone)),
            ),
            phase => {
                let actions = actions
                    .child(button(
                        "remove-cloned",
                        t("Remove project"),
                        Session::remove_cloned,
                    ))
                    .child(button("retry-clone", t("Retry"), Session::retry_clone));
                let error = clone["error"].as_str().unwrap_or_default().to_owned();
                if phase == "cancelled" {
                    let description = t("Retry to bring in the repository.").to_owned();
                    let title = tr!("Cancelled cloning {name}", name);
                    (
                        Tint::of(theme.warning, 0.28, theme),
                        title,
                        description,
                        actions,
                    )
                } else {
                    let title = tr!("Failed to clone {name}", name);
                    (
                        Tint::of(theme.destructive, 0.32, theme),
                        title,
                        error,
                        actions,
                    )
                }
            }
        };
        Some((
            notice_row("download", title, description, actions, theme),
            tint,
        ))
    }

    /// `threadHandoff.<action>` for the open thread, with a toast when it fails.
    fn answer_handoff(
        &mut self,
        action: &'static str,
        input: Value,
        failure: &'static str,
        cx: &mut Context<Self>,
    ) {
        self.handoff_busy = true;
        cx.notify();
        let this = cx.weak_entity();
        self.session.update(cx, |session, cx| {
            session.rpc(action, input, cx, move |_, result, cx| {
                let _ = this.update(cx, |this, cx| {
                    this.handoff_busy = false;
                    cx.notify();
                });
                if let Err(error) = result {
                    crate::toast::show(Toast::new(Kind::Error, failure).description(error), cx);
                }
            });
        });
    }

    pub(super) fn handoff_notice(
        &self,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> Option<(gpui_kit::Div, Tint)> {
        let session = self.session.read(cx);
        let Selection::Thread(id) = &session.selection else {
            return None;
        };
        let thread = session.shell.threads.get(id)?;
        let busy = self.handoff_busy;
        let input = json!({ "threadId": id });
        let plain = Tint::none(theme);
        let action = |id, label: String| {
            let button = notice_button(id, label, theme);
            if busy { button.opacity(0.64) } else { button }
        };
        let handoff = thread.extra.get("handoff").filter(|v| !v.is_null());
        let Some(handoff) = handoff else {
            // `threadAwaitsAdoption`
            let origin = thread.extra.get("linkOrigin").filter(|v| !v.is_null())?;
            let fenced = origin["access"] != "full-access" && origin["adopted"] != true;
            if !fenced || !id.starts_with("thread:import:") {
                return None;
            }
            let adopt = action("adopt-thread", t("Make it a normal thread").into()).on_click(
                cx.listener(move |this, _, _, cx| {
                    if !this.handoff_busy {
                        let failure = t("Could not make it a normal thread");
                        this.answer_handoff("threadHandoff.adopt", input.clone(), failure, cx);
                    }
                }),
            );
            let row = notice_row(
                "monitor-up",
                t("This thread was moved here over a limited link"),
                tr!(
                    "Its agent can change only what {origin} started here and cannot use this machine's links, until you make it a normal thread.",
                    origin = text(&origin["label"])
                ),
                adopt,
                theme,
            );
            return Some((row, plain));
        };
        let machine = text(&handoff["label"]);
        let row = match handoff["state"].as_str()? {
            "pending" => notice_row(
                "monitor-up",
                tr!("Moving to {machine} when this turn ends", machine),
                t("Sending a message keeps it here instead."),
                action("keep-thread", t("Keep it here").into()).on_click(cx.listener(
                    move |this, _, _, cx| {
                        if !this.handoff_busy {
                            let failure = t("Could not cancel the move");
                            this.answer_handoff("threadHandoff.cancel", input.clone(), failure, cx);
                        }
                    },
                )),
                theme,
            ),
            "departing" => notice_row(
                "monitor-up",
                tr!("Moving to {machine}…", machine),
                "",
                div(),
                theme,
            ),
            // With a connection to that machine the app goes to the thread there by itself.
            "departed" => notice_row(
                "monitor-up",
                tr!("This thread continues on {machine}", machine),
                t("This copy is read-only."),
                div(),
                theme,
            ),
            "failed" => {
                let handoff_id = text(&handoff["handoffId"]);
                if self.dismissed_handoffs.contains(&handoff_id) {
                    return None;
                }
                let again =
                    crate::thread_move::can_continue_elsewhere(session, thread).then(|| {
                        let thread = id.clone();
                        action("retry-move", t("Try again").into()).on_click(cx.listener(
                            move |this, _, _, cx| {
                                let thread = thread.clone();
                                this.session
                                    .update(cx, |_, cx| cx.emit(RequestThreadHandoff(thread)));
                            },
                        ))
                    });
                let mut input = input;
                input["handoffId"] = json!(handoff_id);
                let dismiss = notice_dismiss(
                    "dismiss-move",
                    crate::i18n::meaning(0xa9c0_09dd_c444_e832, "Dismiss"),
                    theme,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    // Hidden here at once; clearing it on the machine closes it everywhere.
                    this.dismissed_handoffs.insert(handoff_id.clone());
                    this.session.update(cx, |session, cx| {
                        session.rpc("threadHandoff.cancel", input.clone(), cx, |_, _, _| {});
                    });
                    cx.notify();
                }));
                let row = notice_row(
                    "triangle-alert",
                    tr!("Could not move to {machine}", machine),
                    text(&handoff["lastError"]),
                    div()
                        .flex()
                        .flex_none()
                        .gap_1()
                        .children(again)
                        .child(dismiss),
                    theme,
                );
                return Some((row, Tint::of(theme.destructive, 0.32, theme)));
            }
            _ => return None,
        };
        Some((row, plain))
    }
}
