//! What `thread.copyReference` copies (`copyThreadReference.ts`): the open right panel tab's own
//! link, path or commit, else the thread's pull request or a link to the thread.

use gpui_kit::{App, ClipboardItem};
use t3_client::t3_protocol::shell::ThreadShell;

use crate::i18n::{choice, t};
use crate::session::{Selection, Session};
use crate::toast::{Kind, Toast};

/// `ActiveReferenceCopyTarget`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyTarget {
    pub title: &'static str,
    pub terms: &'static [&'static str],
    pub value: String,
    pub description: String,
    copied: &'static str,
}

impl CopyTarget {
    fn new(
        title: &'static str,
        copied: &'static str,
        terms: &'static [&'static str],
        value: String,
    ) -> Self {
        Self {
            title,
            terms,
            description: value.clone(),
            value,
            copied,
        }
    }

    pub fn pull_request(url: String) -> Self {
        let (title, copied) = if url.contains("/-/merge_requests/") {
            (choice("Copy PR link", "mr"), choice("PR link copied", "mr"))
        } else {
            (t("Copy PR link"), t("PR link copied"))
        };
        let terms = &[
            "copy",
            "pull request",
            "pr",
            "mr",
            "link",
            "url",
            "reference",
        ];
        Self::new(title, copied, terms, url)
    }

    pub fn issue(url: String) -> Self {
        let terms = &["copy", "issue", "link", "url", "reference"];
        Self::new(t("Copy issue link"), t("Issue link copied"), terms, url)
    }

    pub fn file(path: String) -> Self {
        let terms = &["copy", "file", "path", "link", "reference"];
        Self::new(t("Copy file path"), t("File path copied"), terms, path)
    }

    pub fn folder(path: String) -> Self {
        let terms = &["copy", "folder", "directory", "path", "files", "reference"];
        Self::new(t("Copy folder path"), t("Folder path copied"), terms, path)
    }

    pub fn commit(sha: String) -> Self {
        let terms = &["copy", "commit", "sha", "hash", "diff", "reference"];
        Self::new(t("Copy commit SHA"), t("Commit SHA copied"), terms, sha)
    }

    /// `threadChipCopyTarget`.
    pub fn thread(environment: Option<&str>, id: &str, title: &str) -> Self {
        let link = format!(
            "https://app.t3.codes/threads/{}/{id}",
            environment.unwrap_or_default()
        );
        let terms = &["copy", "thread", "thread id", "link", "reference"];
        Self {
            description: title.to_owned(),
            ..Self::new(t("Copy thread"), t("Thread copied"), terms, link)
        }
    }

    /// `resolveThreadReferenceCopyTarget` for the open thread.
    pub fn open_thread(session: &Session) -> Option<Self> {
        let Selection::Thread(id) = &session.selection else {
            return None;
        };
        let thread = session.shell.threads.get(id)?;
        Some(match pull_request_url(thread) {
            Some(url) => Self::pull_request(url),
            None => Self::thread(session.environment_id(), id, &thread.title),
        })
    }

    pub fn copy(&self, cx: &mut App) {
        cx.write_to_clipboard(ClipboardItem::new_string(self.value.clone()));
        crate::toast::show(
            Toast::new(Kind::Success, self.copied)
                .id("copy-reference")
                .description(self.description.clone())
                .timeout(std::time::Duration::from_millis(2_500)),
            cx,
        );
    }
}

/// The thread's current pull request: the newest open link, else the last updated one, else the
/// branch's.
pub fn pull_request_url(thread: &ThreadShell) -> Option<String> {
    let set = |name: &str| thread.extra.get(name).filter(|link| !link.is_null());
    let link = crate::pr_detail::current_link(thread)
        .or_else(|| set("linkedPullRequest"))
        .or_else(|| set("branchPullRequest"))?;
    link["url"].as_str().map(str::to_owned)
}
