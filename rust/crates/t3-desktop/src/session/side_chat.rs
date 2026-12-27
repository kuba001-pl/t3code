//! Side chats (`useSideChat.ts`): forks of the open thread that show as a tab beside it.

use gpui_kit::{App, Context, EventEmitter};
use serde_json::json;
use t3_client::t3_protocol::commands::{Command, MessageDispatch};
use t3_client::t3_protocol::common::{ModelSelection, RunStatus, ThreadId};
use t3_client::t3_protocol::thread::Run;

use super::{DraftRestored, Outgoing, Selection, Session};
use crate::i18n::t;

/// A side chat to show in its parent's right panel.
pub struct OpenSideChat {
    pub parent: ThreadId,
    pub chat: ThreadId,
}
impl EventEmitter<OpenSideChat> for Session {}

/// A side chat this client deleted, whose tab goes with it.
pub struct SideChatDeleted(pub ThreadId);
impl EventEmitter<SideChatDeleted> for Session {}

/// A side chat on its way: forked, but not yet in the shell.
pub(super) struct Starting {
    parent: ThreadId,
    chat: Option<ThreadId>,
    /// `/side <message>`, and the model it goes to.
    message: Option<(Outgoing, Option<ModelSelection>)>,
    /// What its composer starts with.
    draft: Option<String>,
}

/// `/side [prompt]`, or its alias `/btw [prompt]`, as the whole message (`parseSideChatCommand`).
pub fn parse_command(text: &str) -> Option<String> {
    let text = text.trim();
    let word = text.split(char::is_whitespace).next()?;
    ["/side", "/btw"]
        .iter()
        .any(|command| word.eq_ignore_ascii_case(command))
        .then(|| text[word.len()..].trim().to_owned())
}

/// `orchestrationV2WorktreePending`: work started now would run in the project checkout instead
/// of the worktree the thread asked for.
fn worktree_pending(runs: &[Run]) -> bool {
    let latest = runs
        .iter()
        .filter(|run| match run.status {
            RunStatus::Queued => false,
            RunStatus::Cancelled => run.started_at.is_some(),
            _ => true,
        })
        .max_by_key(|run| {
            // An unfinished run counts as the latest.
            let ended = run.completed_at.as_ref();
            (ended.is_none(), ended, run.ordinal)
        });
    latest.is_some_and(|run| {
        run.started_at.is_none()
            && matches!(
                run.status,
                RunStatus::Preparing | RunStatus::Failed | RunStatus::Interrupted
            )
            && run
                .extra
                .get("workspacePreparation")
                .is_some_and(|preparation| preparation["type"] == "worktree")
    })
}

impl Session {
    /// `sideChatsOffered`: not in a pane, nor from a side chat or a subagent.
    pub fn side_chats_offered(&self) -> bool {
        let nested = match &self.selection {
            Selection::Thread(id) => self.shell.threads.get(id).is_some_and(|thread| {
                thread.is_side_chat()
                    || thread.lineage.relationship_to_parent.as_deref() == Some("subagent")
            }),
            _ => false,
        };
        !self.is_hosted()
            && !nested
            && self.supports("sideChats")
            && !self.grants.deny("orchestration:operate")
    }

    /// `sideChatDisabledReason`.
    pub fn side_chat_blocked(&self, cx: &App) -> Option<&'static str> {
        let Selection::Thread(id) = &self.selection else {
            return Some(t("Side chats start after the first message."));
        };
        let thread = self.shell.threads.get(id)?;
        if thread.is_side_chat() {
            return Some(t("Side chats cannot start side chats."));
        }
        if thread.lineage.relationship_to_parent.as_deref() == Some("subagent") {
            return Some(t("Subagent threads cannot start side chats."));
        }
        if !self.supports("sideChats") {
            return Some(t(
                "Update this environment's T3 Code server to use side chats.",
            ));
        }
        let model = self.thread.read(cx);
        let pending = thread.worktree_path.is_none()
            && model
                .detail
                .as_ref()
                .is_some_and(|detail| worktree_pending(&detail.runs));
        pending.then_some(t("Available once the thread's worktree is set up."))
    }

    /// Forks the open thread into a side chat and shows it, after sending it `message`.
    pub fn start_side_chat(
        &mut self,
        message: Option<(Outgoing, Option<ModelSelection>)>,
        cx: &mut Context<Self>,
    ) {
        self.fork_side_chat(message, None, cx);
    }

    /// Forks the open thread into a side chat whose composer holds `draft`, unsent; false while
    /// another one starts.
    pub fn draft_side_chat(&mut self, draft: String, cx: &mut Context<Self>) -> bool {
        self.fork_side_chat(None, Some(draft), cx)
    }

    fn fork_side_chat(
        &mut self,
        message: Option<(Outgoing, Option<ModelSelection>)>,
        draft: Option<String>,
        cx: &mut Context<Self>,
    ) -> bool {
        let Selection::Thread(parent) = self.selection.clone() else {
            return false;
        };
        if self
            .side_chat
            .as_ref()
            .is_some_and(|starting| starting.chat.is_none())
        {
            return false;
        }
        self.side_chat = Some(Starting {
            parent: parent.clone(),
            chat: None,
            message,
            draft,
        });
        let fields = json!({
            "sourcePoint": {"type": "latest_stable"},
            "sideChat": true,
            "title": "Side chat",
        });
        self.fork_to(parent, fields, cx, |this, result, cx| match result {
            Ok(chat) => {
                if let Some(starting) = &mut this.side_chat {
                    starting.chat = Some(chat);
                }
                this.finish_side_chat(cx);
            }
            Err(error) => {
                if let Some(starting) = this.side_chat.take() {
                    this.side_chat_failed(starting, t("Could not start a side chat."), error, cx);
                }
            }
        });
        true
    }

    /// Once the forked thread is in the shell: sends its message, then shows the tab. Closing a
    /// tab whose side chat has no message deletes it, so the message goes first.
    pub(super) fn finish_side_chat(&mut self, cx: &mut Context<Self>) {
        let Some(starting) = self.side_chat.take_if(|starting| {
            starting
                .chat
                .as_ref()
                .is_some_and(|chat| self.shell.threads.contains_key(chat))
        }) else {
            return;
        };
        let (parent, Some(chat)) = (starting.parent.clone(), starting.chat.clone()) else {
            return;
        };
        let Some((message, model)) = &starting.message else {
            if let Some(draft) = starting.draft {
                crate::composer::keep_unsent(&chat, draft, cx);
            }
            cx.emit(OpenSideChat { parent, chat });
            return;
        };
        let mut dispatch = MessageDispatch::new(chat.clone(), message.body());
        dispatch.attachments = message.wire();
        dispatch.model_selection.clone_from(model);
        dispatch.title_seed = Some(crate::chips::title_seed(
            &message.text,
            &message.attachments,
        ));
        if let Some(context) = message.context.clone() {
            dispatch.extra.insert("context".into(), context);
        }
        let Ok(command) = serde_json::to_value(Command::MessageDispatch(dispatch)) else {
            return;
        };
        self.command(command, cx, move |this, error, cx| match error {
            None => cx.emit(OpenSideChat { parent, chat }),
            Some(error) => {
                this.discard_side_chat(&chat, cx);
                this.side_chat_failed(
                    starting,
                    t("Could not send the side chat message."),
                    error,
                    cx,
                );
            }
        });
    }

    fn side_chat_failed(
        &mut self,
        starting: Starting,
        title: &'static str,
        error: String,
        cx: &mut Context<Self>,
    ) {
        crate::toast::show(
            crate::toast::Toast::new(crate::toast::Kind::Error, title).description(error),
            cx,
        );
        if let Some((mut message, _)) = starting.message {
            message.text = format!("/side {}", message.text);
            cx.emit(DraftRestored {
                selection: Selection::Thread(starting.parent),
                focus: false,
                message,
            });
        }
    }

    /// Drops a side chat nothing was asked in; the server keeps one with a message.
    pub fn discard_side_chat(&mut self, chat: &ThreadId, cx: &mut Context<Self>) {
        if self
            .shell
            .threads
            .get(chat)
            .is_some_and(t3_client::t3_protocol::shell::ThreadShell::is_side_chat)
        {
            self.thread_command(
                "thread.delete",
                chat,
                json!({"onlyIfUnused": true}),
                cx,
                |_, _, _| {},
            );
        }
    }

    pub fn delete_side_chat(&mut self, chat: ThreadId, cx: &mut Context<Self>) {
        let id = chat.clone();
        self.thread_command("thread.delete", &id, json!({}), cx, |_, error, cx| {
            let Some(error) = error else {
                cx.emit(SideChatDeleted(chat));
                return;
            };
            crate::toast::show(
                crate::toast::Toast::new(
                    crate::toast::Kind::Error,
                    t("Could not delete the side chat"),
                )
                .description(error),
                cx,
            );
        });
    }
}

#[cfg(test)]
mod tests {
    use super::parse_command;

    #[test]
    fn only_a_whole_side_command_starts_a_side_chat() {
        assert_eq!(
            parse_command(" /side why?\nmore ").as_deref(),
            Some("why?\nmore")
        );
        assert_eq!(parse_command("/BTW").as_deref(), Some(""));
        assert_eq!(parse_command("/sideways"), None);
        assert_eq!(parse_command("see /side x"), None);
    }
}
