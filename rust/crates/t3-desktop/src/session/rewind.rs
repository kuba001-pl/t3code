//! "Edit from here": taking a thread back to before one of its messages, whose prompt and
//! attachments return to the composer (`useTimelineRewind`, `rewindToMessage`).

use std::time::Duration;

use gpui_kit::{Context, Entity, EventEmitter, SharedString, Task};
use serde_json::{Value, json};
use t3_client::Client;
use t3_client::store::ThreadDetail;
use t3_client::t3_protocol::common::{ChatAttachment, RunStatus, ThreadId, TurnItemId};
use t3_client::t3_protocol::thread::{Run, TurnItem, TurnItemBody};
use url::Url;

use super::queue::Delivery;
use super::{DraftRestored, Outgoing, Selection, Session};
use crate::attachments::{self, Attachment, Source};
use crate::i18n::t;

const TIMEOUT: Duration = Duration::from_secs(120);
const FAILED: &str = "Failed to revert thread state.";

/// A user message to go back to, and the run its thread then ends with.
#[derive(Clone)]
pub struct Target {
    pub thread: ThreadId,
    pub item: TurnItemId,
    pub turn_count: u64,
}

/// Asks what to take back (`openRevertConfirm`).
pub struct AskRewind {
    pub session: Entity<Session>,
    pub target: Target,
    /// The thread has files of its own, and a snapshot of them from then.
    pub files: bool,
}

impl EventEmitter<AskRewind> for Session {}

/// A rewind on its way.
pub struct Rewinding {
    pub thread: ThreadId,
    command: String,
    /// The newest run it takes back.
    witness: String,
    accepted: bool,
    message: Outgoing,
    _timeout: Task<()>,
}

/// `findRevertCheckpoint`.
fn checkpoint(detail: &ThreadDetail, turn_count: u64) -> Option<&Value> {
    detail.checkpoints.iter().rev().find(|checkpoint| {
        let run = checkpoint["appRunOrdinal"].as_u64();
        checkpoint["status"] != "stale"
            && (run == Some(turn_count)
                || run.is_none()
                    && checkpoint["ordinalWithinScope"] == turn_count
                    && (turn_count == 0 || checkpoint["conversationOnly"] == true))
            && !detail.checkpoint_scopes.iter().any(|scope| {
                scope["id"] == checkpoint["scopeId"] && scope["repositoryPath"].is_string()
            })
    })
}

/// The turn the thread ends with once it is back before the message at `row`
/// (`deriveRevertTurnCountByUserMessageId`); `None` where it can't go back.
pub fn turn_count(detail: &ThreadDetail, row: usize) -> Option<u64> {
    let projected = detail.rows.get(row)?;
    let TurnItemBody::UserMessage { input_intent, .. } = &projected.item.body else {
        return None;
    };
    let run = projected.item.base.run_id.as_ref()?;
    let starts = matches!(input_intent.as_str(), "turn_start" | "queued_turn");
    let live = detail
        .activity_run()
        .is_some_and(|activity| activity.id == *run);
    if projected.visibility == "inherited" || !starts || live {
        return None;
    }
    let names_a_run = |item: &TurnItem| {
        matches!(
            item.body.type_name(),
            "user_message" | "assistant_message" | "notification"
        )
    };
    let previous = detail.rows[..row]
        .iter()
        .rev()
        .filter(|row| row.visibility != "inherited" && names_a_run(&row.item))
        .filter_map(|row| row.item.base.run_id.as_ref())
        .find(|previous| *previous != run);
    let active = detail.thread.active_provider_thread_id.as_deref()?;
    let mut provider_threads = detail.provider_threads.iter();
    let provider_thread = provider_threads.find(|thread| thread["id"] == active)?;
    if provider_thread["providerSessionId"].is_null()
        || provider_thread["providerInstanceId"]
            != detail.thread.model_selection.instance_id.as_str()
    {
        return None;
    }
    match previous {
        None => checkpoint(detail, 0).map(|_| 0),
        Some(previous) => {
            let run = detail.runs.iter().find(|run| run.id == *previous)?;
            reaches(detail, provider_thread, run).then_some(run.ordinal)
        }
    }
}

/// `deriveAvailableRevertTurnCounts`: the provider's conversation can go back to the end of
/// `run`. A file checkpoint alone can't restore it.
fn reaches(detail: &ThreadDetail, provider_thread: &Value, run: &Run) -> bool {
    let field = |name: &str| run.extra.get(name).and_then(Value::as_str);
    let from = field("providerThreadId");
    let handed_over = provider_thread["firstRunOrdinal"] == run.ordinal + 1
        && run.status == RunStatus::Failed
        && field("checkpointId").is_none()
        && from.is_some_and(|from| provider_thread["id"] != from)
        && detail
            .context_handoffs
            .iter()
            .find(|handoff| {
                let sources = handoff["fromProviderThreadIds"].as_array();
                handoff["toProviderThreadId"] == provider_thread["id"]
                    && sources.is_some_and(|ids| ids.iter().any(|id| id.as_str() == from))
                    && handoff["coveredRunOrdinals"]["to"] == run.ordinal
                    && handoff["strategy"] == "full_thread_summary"
                    && handoff["status"] == "ready"
            })
            .is_some_and(|handoff| handoff["delivery"]["status"] == "inline")
        && checkpoint(detail, run.ordinal)
            .is_some_and(|checkpoint| checkpoint["conversationOnly"] == true);
    let captured = detail.checkpoints.iter().any(|checkpoint| {
        checkpoint["runId"] == run.id.as_str()
            && !checkpoint["appRunOrdinal"].is_null()
            && checkpoint["status"] != "stale"
    });
    let on_this_thread = || {
        let attempt = field("activeAttemptId")?;
        let turn = detail
            .provider_turns
            .iter()
            .filter(|turn| turn["runAttemptId"] == attempt)
            .max_by_key(|turn| turn["ordinal"].as_u64())
            .or_else(|| {
                let attempt = detail.attempts.iter().find(|held| held["id"] == attempt)?;
                let id = attempt["providerTurnId"].as_str()?;
                detail.provider_turns.iter().find(|turn| turn["id"] == id)
            })?;
        Some(turn["providerThreadId"] == provider_thread["id"])
    };
    handed_over || captured && on_this_thread() == Some(true)
}

/// The message's attachments again, as files of the composer (`prepareRevertedMessageAttachments`).
async fn attachments_again(
    client: Client,
    base: Url,
    sent: Vec<ChatAttachment>,
    context: Option<Value>,
) -> Result<Vec<Attachment>, String> {
    let mut restored = Vec::with_capacity(sent.len());
    for attachment in &sent {
        let (image, fields) = match attachment {
            ChatAttachment::Image(fields) => (true, fields),
            ChatAttachment::File(fields) => (false, fields),
            ChatAttachment::Unknown(_) => {
                return Err(t("This message has an attachment that cannot be restored.").into());
            }
        };
        let missing = || format!("Could not load {}.", fields.name);
        let bytes = attachments::fetch(client.clone(), base.clone(), fields.into())
            .await
            .ok_or_else(missing)?;
        let size = bytes.len() as u64;
        let mut file = Attachment::new(
            image,
            fields.name.clone(),
            fields.mime_type.clone(),
            size,
            Source::Bytes(bytes.into()),
        );
        file.pasted_text = fields
            .extra
            .get("source")
            .is_some_and(|source| source["_tag"] == "pasted-text");
        // The prompt names it by its old id.
        let record = context
            .as_ref()
            .and_then(|context| context["records"].as_array())
            .and_then(|records| {
                records
                    .iter()
                    .find(|record| record["attachmentId"] == fields.id.as_str())
            });
        if let Some(id) = record
            .and_then(|record| record["contextId"].as_str())
            .and_then(|id| id.split_once('_'))
        {
            file.id = id.1.to_owned();
        }
        if image && let Source::Bytes(bytes) = &file.source {
            let (name, mime, bytes) = (file.name.clone(), file.mime.clone(), bytes.clone());
            let prepared = tokio::task::spawn_blocking(move || {
                attachments::prepare_image(&name, &mime, bytes, false)
            })
            .await
            .map_err(|_| missing())??;
            file.thumbnail = Some(prepared.thumbnail);
        }
        restored.push(file);
    }
    Ok(restored)
}

impl Session {
    /// The files of a sent message, for the composer.
    pub fn attachments_again(
        &self,
        sent: Vec<ChatAttachment>,
        context: Option<Value>,
    ) -> impl Future<Output = Result<Vec<Attachment>, String>> + 'static + use<> {
        let route = self
            .client()
            .cloned()
            .zip(self.media().map(|(base, _)| base.clone()));
        let files = route.map(|(client, base)| {
            crate::bridge::spawn(attachments_again(client, base, sent, context))
        });
        async move {
            let files = match files {
                Some(files) => files.await,
                None => None,
            };
            files.unwrap_or_else(|| Err(t("The environment is not connected.").into()))
        }
    }

    /// The pencil of a sent message.
    pub fn ask_rewind(&mut self, target: Target, cx: &mut Context<Self>) {
        let model = self.thread.read(cx);
        let Some(detail) = model.detail.as_ref() else {
            return;
        };
        if self.rewinding.is_some() {
            return;
        }
        let instance = &detail.thread.model_selection.instance_id;
        let supported = self
            .providers
            .iter()
            .find(|provider| provider.instance_id == *instance)
            .is_some_and(|provider| {
                provider.extra.get("supportsConversationRollback") != Some(&json!(false))
            })
            && !self.grants.deny("orchestration:operate");
        let refusal = if !supported {
            Some(
                t("This provider does not support reverting conversation history. Start a new thread instead.")
                    .into(),
            )
        } else if !self.can_send() {
            let label = self.environment_label().to_owned();
            Some(tr!(
                "Reconnect {environment} before reverting checkpoints.",
                environment = label
            ))
        } else if model.busy || detail.activity_run().is_some() {
            Some(t("Interrupt the current turn before reverting checkpoints.").into())
        } else {
            None
        };
        if let Some(refusal) = refusal {
            self.notice = Some(SharedString::from(refusal));
            cx.notify();
            return;
        }
        let files = detail.thread.worktree_path.is_some()
            && checkpoint(detail, target.turn_count).is_some_and(|checkpoint| {
                checkpoint["status"] == "ready" && checkpoint["conversationOnly"] != true
            });
        let ask = AskRewind {
            session: cx.entity(),
            target,
            files,
        };
        // The dialog belongs to the window, not to the pane beside its chat.
        match &self.host {
            Some(host) => host.update(cx, |_, cx| cx.emit(ask)),
            None => cx.emit(ask),
        }
    }

    pub fn rewind(&mut self, target: Target, restore_files: bool, cx: &mut Context<Self>) {
        self.notice = None;
        if let Err(error) = self.start_rewind(target, restore_files, cx) {
            self.notice = Some(error.into());
        }
        cx.notify();
    }

    fn start_rewind(
        &mut self,
        target: Target,
        restore_files: bool,
        cx: &mut Context<Self>,
    ) -> Result<(), &'static str> {
        const CHANGED: &str = "The thread has changed. Select a message to rewind again.";
        let model = self.thread.read(cx);
        let detail = model
            .detail
            .as_ref()
            .filter(|detail| detail.thread.id == target.thread && self.rewinding.is_none())
            .ok_or(t(CHANGED))?;
        let item = detail
            .rows
            .iter()
            .map(|row| &row.item)
            .find(|item| item.base.id == target.item)
            .ok_or(t(CHANGED))?;
        let TurnItemBody::UserMessage {
            text,
            attachments,
            extra,
            ..
        } = &item.body
        else {
            return Err(t(CHANGED));
        };
        let witness = detail
            .runs
            .iter()
            .filter(|run| {
                run.ordinal > target.turn_count
                    && matches!(
                        run.status,
                        RunStatus::Completed
                            | RunStatus::Interrupted
                            | RunStatus::Failed
                            | RunStatus::Cancelled
                    )
            })
            .max_by_key(|run| run.ordinal)
            .ok_or(t(CHANGED))?
            .id
            .clone();
        let checkpoint = checkpoint(detail, target.turn_count).ok_or(t(CHANGED))?;
        let fields = json!({
            "restoreFiles": restore_files,
            "scopeId": checkpoint["scopeId"],
            "checkpointId": checkpoint["id"],
        });
        let (client, base) = self
            .client()
            .cloned()
            .zip(self.media().map(|(base, _)| base.clone()))
            .ok_or(t("The environment is not connected."))?;
        let context = extra.get("context").cloned();
        let reply = crate::reply::split(text, context.as_ref())
            .map(|(record, rest)| (record.clone(), rest));
        let (reply, text) = match reply {
            Some((record, rest)) => (Some(record), rest),
            None => (None, text.clone()),
        };
        let message = Outgoing {
            text: if text == attachments::BOOTSTRAP_PROMPT {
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
        let timeout = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(TIMEOUT).await;
            let _ = this.update(cx, |this, cx| {
                this.end_rewind(
                    Err(t("Timed out waiting for the thread to rewind.").into()),
                    cx,
                );
            });
        });
        let command = uuid::Uuid::new_v4().to_string();
        self.rewinding = Some(Rewinding {
            thread: target.thread.clone(),
            command: command.clone(),
            witness,
            accepted: false,
            message,
            _timeout: timeout,
        });
        let restored = crate::bridge::spawn(attachments_again(
            client,
            base,
            attachments.clone(),
            context,
        ));
        cx.spawn(async move |this, cx| {
            let restored = restored
                .await
                .unwrap_or_else(|| Err(t("The environment is not connected.").into()));
            let _ = this.update(cx, |this, cx| {
                let Some(rewinding) = this
                    .rewinding
                    .as_mut()
                    .filter(|rewinding| rewinding.command == command)
                else {
                    return;
                };
                match restored {
                    Ok(files) => rewinding.message.attachments = files,
                    Err(error) => return this.end_rewind(Err(error), cx),
                }
                let mut fields = fields;
                fields["commandId"] = command.clone().into();
                this.thread_command(
                    "checkpoint.rollback",
                    &target.thread,
                    fields,
                    cx,
                    move |this, error, cx| {
                        let Some(rewinding) = this
                            .rewinding
                            .as_mut()
                            .filter(|rewinding| rewinding.command == command)
                        else {
                            return;
                        };
                        match error {
                            Some(error) => this.end_rewind(Err(error), cx),
                            None => {
                                rewinding.accepted = true;
                                this.follow_rewind(cx);
                            }
                        }
                    },
                );
            });
        })
        .detach();
        Ok(())
    }

    /// Ends the rewind once the thread shows how it went (`waitForRevertedMessage`).
    pub(crate) fn follow_rewind(&mut self, cx: &mut Context<Self>) {
        let Some(rewinding) = &self.rewinding else {
            return;
        };
        let model = self.thread.read(cx);
        if model.thread_id.as_ref() != Some(&rewinding.thread) {
            // Left while it runs: its thread shows how it went, and the prompt waits there.
            if rewinding.accepted {
                self.end_rewind(Ok(Vec::new()), cx);
            }
            return;
        }
        let Some(detail) = model.detail.as_ref() else {
            return;
        };
        let outcome = |name: &str| {
            detail
                .thread
                .extra
                .get(name)
                .filter(|outcome| outcome["requestId"] == rewinding.command.as_str())
        };
        if let Some(failure) = outcome("rollbackFailure") {
            let message = failure["message"].as_str().unwrap_or(t(FAILED)).to_owned();
            self.end_rewind(Err(message), cx);
            return;
        }
        let rolled_back = detail
            .runs
            .iter()
            .any(|run| run.id == rewinding.witness && run.status == RunStatus::RolledBack);
        if !rewinding.accepted || !rolled_back {
            return;
        }
        let kept: Vec<String> = outcome("rollbackUnrestored")
            .and_then(|outcome| outcome["repositories"].as_array())
            .into_iter()
            .flatten()
            .filter_map(|name| name.as_str().map(str::to_owned))
            .collect();
        self.end_rewind(Ok(kept), cx);
    }

    fn end_rewind(&mut self, result: Result<Vec<String>, String>, cx: &mut Context<Self>) {
        let Some(rewinding) = self.rewinding.take() else {
            return;
        };
        match result {
            Ok(kept) => {
                if !kept.is_empty() {
                    crate::toast::show(
                        crate::toast::Toast::new(
                            crate::toast::Kind::Warning,
                            t("Some repositories were not rewound"),
                        )
                        .description(tr!(
                            "{repositories} had no snapshot from before these turns, so they keep the changes. Check the uncommitted changes there.",
                            count = kept.len(),
                            repositories = kept.join(", ")
                        )),
                        cx,
                    );
                }
                cx.emit(DraftRestored {
                    selection: Selection::Thread(rewinding.thread),
                    message: rewinding.message,
                    focus: true,
                });
            }
            Err(error) => self.notice = Some(error.into()),
        }
        cx.notify();
    }
}
