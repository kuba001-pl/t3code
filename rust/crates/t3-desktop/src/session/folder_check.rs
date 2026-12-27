//! Whether the folder the open thread's agent could not find is still missing
//! (`workspaceRecovery` in `ChatView.tsx`).

use gpui_kit::Context;
use serde_json::{Value, json};
use t3_client::t3_protocol::common::ThreadId;
use t3_client::t3_protocol::shell::{ServerKey, ThreadShell};

use super::{Selection, Session};

const PREFIX: &str = "This thread's workspace folder no longer exists or is not a directory: ";
const OLD_SUFFIX: &str = ". Restore the folder at this path before retrying.";
const CODE: &str = "t3_workspace_missing";

/// `missingWorkspacePath`.
fn missing_path(error: &str) -> Option<&str> {
    let path = error.strip_prefix(PREFIX)?;
    Some(path.strip_suffix(OLD_SUFFIX).unwrap_or(path))
}

/// The thread's error is about its folder, which has a notice of its own.
pub fn is_about_folder(thread: &ThreadShell) -> bool {
    let text = |name: &str| thread.extra.get(name).and_then(Value::as_str);
    text("lastErrorCode") == Some(CODE) || text("lastError").and_then(missing_path).is_some()
}

/// The folder asked about, and the failure that named it.
#[derive(Clone, PartialEq, Eq)]
struct Question {
    server: ServerKey,
    path: String,
    failure: String,
}

#[derive(Default)]
pub(super) struct FolderCheck {
    asked: Option<Question>,
    pending: bool,
    /// The folder is back, or could not be looked at, which must not block sending.
    passes: bool,
}

/// What the notice says and offers.
#[derive(Clone, PartialEq)]
pub struct MissingFolder {
    pub thread: ThreadId,
    pub path: String,
    /// The project's own folder is missing, not a worktree.
    pub of_project: bool,
    pub can_move: bool,
    pub checking: bool,
}

impl Session {
    fn folder_question(&self) -> Option<Question> {
        let Selection::Thread(id) = &self.selection else {
            return None;
        };
        let thread = self.shell.threads.get(id)?;
        let text = |name: &str| thread.extra.get(name).and_then(Value::as_str);
        let path = missing_path(text("lastError")?)?;
        let root = self.project_root(&thread.project_id);
        let folder = thread.worktree_path.clone().or(root)?;
        (folder == path).then(|| Question {
            server: thread.server,
            path: folder,
            failure: text("lastErrorSource")
                .or(thread.latest_run_id.as_deref())
                .unwrap_or(id)
                .to_owned(),
        })
    }

    /// Looks for the folder once for each failure.
    pub(super) fn follow_folder(&mut self, cx: &mut Context<Self>) {
        let question = self.folder_question();
        if self.folder_check.asked == question {
            return;
        }
        let asks = question.is_some();
        self.folder_check = FolderCheck {
            asked: question,
            ..FolderCheck::default()
        };
        if asks {
            self.check_folder(cx);
        }
    }

    /// "Check again".
    pub fn check_folder(&mut self, cx: &mut Context<Self>) {
        let Some(question) = self.folder_check.asked.clone() else {
            return;
        };
        if std::mem::replace(&mut self.folder_check.pending, true) {
            return;
        }
        cx.notify();
        let input = json!({ "paths": [question.path] });
        let server = question.server;
        self.rpc_on(
            server,
            "filesystem.getMetadata",
            input,
            cx,
            move |this, result, cx| {
                if this.folder_check.asked.as_ref() != Some(&question) {
                    return;
                }
                this.folder_check.pending = false;
                this.folder_check.passes =
                    result.map_or(true, |found| found["entries"][0]["kind"] == "directory");
                cx.notify();
            },
        );
    }

    /// The open thread cannot go on because its folder is gone.
    pub fn missing_folder(&self) -> Option<MissingFolder> {
        let question = self.folder_question()?;
        let check = &self.folder_check;
        let current = check.asked.as_ref() == Some(&question);
        if current && check.passes {
            return None;
        }
        let Selection::Thread(id) = &self.selection else {
            return None;
        };
        let thread = self.shell.threads.get(id)?;
        let project = (self.shell.projects.iter()).find(|project| project.id == thread.project_id);
        Some(MissingFolder {
            thread: id.clone(),
            path: question.path,
            of_project: thread.worktree_path.is_none()
                && !project.is_some_and(|project| self.is_scratch(project)),
            can_move: thread.archived_at.is_none()
                && !self
                    .machine(thread.server)
                    .grants
                    .deny("orchestration:operate")
                && crate::thread_move::can_move(self, thread),
            checking: current && check.pending,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_folder_from_old_and_new_errors() {
        let error = format!("{PREFIX}/srv/a. b");
        assert_eq!(missing_path(&error), Some("/srv/a. b"));
        assert_eq!(
            missing_path(&format!("{error}{OLD_SUFFIX}")),
            Some("/srv/a. b")
        );
        assert_eq!(missing_path("Something else"), None);
    }
}
