//! Editing a queued message in the composer (`useQueuedRunEdit.ts`). It has a draft of its own
//! while it lasts, so the thread's unsent text waits and comes back.

use std::collections::{HashMap, HashSet};

use gpui_kit::{Context, Window};
use serde_json::{Value, json};
use t3_client::t3_protocol::common::ThreadId;

use super::Composer;
use crate::attachments::{Attachment, BOOTSTRAP_PROMPT, Upload};
use crate::i18n::t;
use crate::session::queue::{Delivery, Queue};
use crate::session::{Outgoing, Selection};
use crate::toast::{Kind, Toast, show};

const PREFIX: &str = "queued:";

pub(super) fn is_queued_key(key: &str) -> bool {
    key.starts_with(PREFIX)
}

pub(super) struct Editing {
    pub thread: ThreadId,
    pub run: String,
    /// The message as it was.
    sent: Outgoing,
    /// Its uploads, which the queue still holds.
    pub kept: HashSet<String>,
    pub saving: bool,
}

impl Editing {
    pub fn key(&self) -> String {
        format!("{PREFIX}{}", self.run)
    }

    pub fn is_plain(&self) -> bool {
        super::stash::is_plain(&self.sent)
    }
}

impl Composer {
    /// The pencil, or Alt+Up. An empty `run` is "Cancel".
    pub(super) fn edit_queued(&mut self, run: &str, window: &mut Window, cx: &mut Context<Self>) {
        if run.is_empty() {
            self.end_edit(false, window, cx);
            return;
        }
        let model = self.session.read(cx).thread.read(cx);
        let Some(detail) = &model.detail else { return };
        if self.editing.is_some() || detail.pending_question().is_some() {
            return;
        }
        let queue = Queue::of(detail);
        let Some(queued) = queue.runs.iter().find(|queued| queued.run.id == run) else {
            return;
        };
        let Some(message) = queued.message.filter(|_| queued.guest().is_none()) else {
            return;
        };
        let context = message.extra.get("context").cloned();
        let split = crate::reply::split(&message.text, context.as_ref());
        let (reply, text) = match split {
            Some((record, rest)) => (Some(record.clone()), rest),
            None => (None, message.text.clone()),
        };
        let sent = Outgoing {
            text: if text == BOOTSTRAP_PROMPT {
                String::new()
            } else {
                text
            },
            context: context.clone(),
            attachments: Vec::new(),
            reply,
            fresh: false,
            compact: false,
            delivery: Delivery::Auto,
        };
        let attachments = message.attachments.clone();
        let editing = Editing {
            thread: detail.thread.id.clone(),
            run: run.to_owned(),
            sent,
            kept: HashSet::new(),
            saving: false,
        };
        if attachments.is_empty() {
            self.begin_edit(editing, window, cx);
            return;
        }
        let ids: Vec<String> = (attachments.iter())
            .filter_map(|sent| Some(json!(sent)["id"].as_str()?.to_owned()))
            .collect();
        let files = self
            .session
            .read(cx)
            .attachments_again(attachments, context);
        cx.spawn_in(window, async move |this, cx| {
            let files = files.await;
            let _ = this.update_in(cx, |this, window, cx| match files {
                Ok(mut files) => {
                    for (file, id) in files.iter_mut().zip(&ids) {
                        file.upload = Upload::Ready(id.clone());
                    }
                    let mut editing = editing;
                    editing.kept = ids.into_iter().collect();
                    editing.sent.attachments = files;
                    if this.editing.is_none() {
                        this.begin_edit(editing, window, cx);
                    }
                }
                Err(error) => {
                    let failed = Toast::new(Kind::Error, "Could not edit queued message");
                    show(failed.description(error), cx);
                }
            });
        })
        .detach();
    }

    fn begin_edit(&mut self, editing: Editing, window: &mut Window, cx: &mut Context<Self>) {
        if self.session.read(cx).selection != Selection::Thread(editing.thread.clone()) {
            return;
        }
        let records = editing
            .sent
            .context
            .as_ref()
            .map(|context| &context["records"]);
        let terminal: HashMap<String, Value> = (records.and_then(Value::as_array))
            .into_iter()
            .flatten()
            .filter_map(|record| {
                let id = record["contextId"].as_str()?.strip_prefix("terminal_")?;
                Some((id.to_owned(), record.clone()))
            })
            .collect();
        self.put_draft(&editing.key(), &editing.sent, terminal, cx);
        let run = editing.run.clone();
        self.editing = Some(editing);
        self.mark_editing(Some(run), cx);
        self.switch_draft(window, cx);
        self.focus(window, cx);
        cx.notify();
    }

    fn mark_editing(&self, run: Option<String>, cx: &mut Context<Self>) {
        let thread = self.session.read(cx).thread.clone();
        thread.update(cx, |model, cx| {
            model.end.editing = run;
            cx.notify();
        });
    }

    /// Goes back to the thread's own draft. With `keep`, changed text is added to it.
    pub(super) fn end_edit(&mut self, keep: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editing) = self.editing.take() else {
            return;
        };
        let key = editing.key();
        let text = self.input.read(cx).value().trim().to_owned();
        let files = self.drop_files(&key);
        let reply = self.reply.clone();
        let terminal = self.terminal_contexts.clone();
        self.mark_editing(None, cx);
        self.switch_draft(window, cx);
        super::attachments::forget_draft(&key, cx);
        let same = |a: &[Attachment], b: &[Attachment]| {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.id == b.id)
        };
        let changed = text != editing.sent.text.trim() || !same(&files, &editing.sent.attachments);
        if !keep || !changed || text.is_empty() && files.is_empty() {
            for file in &files {
                let kept = matches!(&file.upload, Upload::Ready(id) if editing.kept.contains(id));
                if !kept {
                    self.discard(file, cx);
                }
            }
            cx.notify();
            return;
        }
        let message = Outgoing {
            text,
            attachments: files,
            reply,
            ..editing.sent
        };
        let selection = Selection::Thread(editing.thread);
        self.restore(&selection, &message, terminal, window, cx);
        show(
            Toast::new(Kind::Info, t("Queued message is no longer queued"))
                .description(t("Your unsaved edit was kept in the composer.")),
            cx,
        );
        cx.notify();
    }

    /// The edit ends once its message left the queue, sent or removed.
    pub(super) fn follow_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editing) = self.editing.as_ref().filter(|editing| !editing.saving) else {
            return;
        };
        let model = self.session.read(cx).thread.read(cx);
        let gone = model.detail.as_ref().is_some_and(|detail| {
            let mut runs = Queue::of(detail).runs.into_iter();
            detail.thread.id == editing.thread && !runs.any(|queued| queued.run.id == editing.run)
        });
        if gone {
            self.end_edit(true, window, cx);
        }
    }

    /// Alt+Up: the last queued message, unless it is a guest's.
    pub(super) fn edit_latest(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.editing.is_some() {
            return false;
        }
        let model = self.session.read(cx).thread.read(cx);
        let latest = model.detail.as_ref().and_then(|detail| {
            let queue = Queue::of(detail);
            let latest = queue.runs.last().filter(|last| last.guest().is_none())?;
            Some(latest.run.id.clone())
        });
        let Some(run) = latest.filter(|_| self.session.read(cx).can_send()) else {
            return false;
        };
        self.edit_queued(&run, window, cx);
        true
    }

    pub(super) fn save_edit(
        &mut self,
        mut message: Outgoing,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(editing) = self.editing.as_mut().filter(|editing| !editing.saving) else {
            return;
        };
        editing.saving = true;
        // Context this composer has no chip for stays while the text still names it.
        let old = editing.sent.context.as_ref();
        let old = old
            .and_then(|context| context["records"].as_array())
            .cloned();
        let mut records = message.context.take().map_or_else(Vec::new, |context| {
            context["records"].as_array().cloned().unwrap_or_default()
        });
        for record in old.into_iter().flatten() {
            let id = record["contextId"].as_str().unwrap_or_default();
            let known = records.iter().any(|new| new["contextId"] == id);
            let removable = ["image_", "file_"].iter().any(|kind| id.starts_with(kind));
            if !known && !removable && message.text.contains(id) {
                records.push(record);
            }
        }
        message.context = Some(json!({ "version": 1, "records": records }));
        let (thread, run) = (editing.thread.clone(), editing.run.clone());
        let failing = thread.clone();
        let composer = cx.entity().downgrade();
        let window = window.window_handle();
        let held: Vec<String> = uploaded(&message.attachments).collect();
        self.session.update(cx, |session, cx| {
            session.edit_queued(&thread, &run, &message, cx, move |session, error, cx| {
                let saved = error.is_none();
                if let Some(error) = error {
                    session.fail(&failing, error, cx);
                }
                cx.defer(move |cx| {
                    let _ = window.update(cx, |_, window, cx| {
                        composer.update(cx, |this, cx| {
                            if let Some(editing) = &mut this.editing {
                                editing.saving = false;
                                if saved {
                                    // What it holds now belongs to the queue.
                                    editing.kept.extend(held);
                                }
                            }
                            if saved {
                                this.end_edit(false, window, cx);
                            }
                            cx.notify();
                        })
                    });
                });
            });
        });
        cx.notify();
    }
}

fn uploaded(files: &[Attachment]) -> impl Iterator<Item = String> + '_ {
    files.iter().filter_map(|file| match &file.upload {
        Upload::Ready(id) => Some(id.clone()),
        _ => None,
    })
}
