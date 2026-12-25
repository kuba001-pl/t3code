//! What the git row offers for a repository's status (`GitActionsControl.logic.ts`).

use crate::i18n::t;
use serde_json::Value;

/// `VcsStatusResult`, from the status stream's local and remote halves.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    pub branch: Option<String>,
    pub changes: bool,
    pub ahead: u64,
    pub behind: u64,
    pub ahead_of_default: u64,
    pub upstream: bool,
    pub primary_remote: bool,
    pub default_ref: bool,
    pub open_pr: bool,
    /// The host's kind, which names its change requests.
    pub host: Option<String>,
}

impl Status {
    /// `None` until the folder's local status is known.
    pub fn of(local: Option<&Value>, remote: Option<&Value>) -> Option<Self> {
        let local = local?;
        let remote = remote.unwrap_or(&Value::Null);
        let count = |key: &str| remote[key].as_u64().unwrap_or_default();
        let flag = |value: &Value| value.as_bool() == Some(true);
        Some(Self {
            branch: local["refName"].as_str().map(str::to_owned),
            changes: flag(&local["hasWorkingTreeChanges"]),
            ahead: count("aheadCount"),
            behind: count("behindCount"),
            ahead_of_default: remote["aheadOfDefaultCount"]
                .as_u64()
                .unwrap_or_else(|| count("aheadCount")),
            upstream: flag(&remote["hasUpstream"]),
            primary_remote: flag(&local["hasPrimaryRemote"]),
            default_ref: flag(&local["isDefaultRef"]),
            open_pr: remote["pr"]["state"] == "open",
            host: local["sourceControlProvider"]["kind"]
                .as_str()
                .map(str::to_owned),
        })
    }

    pub fn terms(&self) -> Terms {
        Terms::of(self.host.as_deref())
    }
}

/// What the host calls a change request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Terms {
    pub short: &'static str,
    pub long: &'static str,
    /// `changeRequestTermKind`, which the web's messages choose their words by.
    pub term: &'static str,
}

impl Terms {
    pub fn of(host: Option<&str>) -> Self {
        match host {
            Some("gitlab") => Self {
                short: "MR",
                long: "merge request",
                term: "mr",
            },
            Some("unknown") => Self {
                short: "change request",
                long: "change request",
                term: "cr",
            },
            _ => Self {
                short: "PR",
                long: "pull request",
                term: "pr",
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Commit,
    Push,
    CreatePr,
    CommitPush,
    CommitPushPr,
}

impl Action {
    /// `GitStackedAction`.
    pub fn wire(self) -> &'static str {
        match self {
            Self::Commit => "commit",
            Self::Push => "push",
            Self::CreatePr => "create_pr",
            Self::CommitPush => "commit_push",
            Self::CommitPushPr => "commit_push_pr",
        }
    }

    pub fn can_commit(self) -> bool {
        matches!(self, Self::Commit | Self::CommitPush | Self::CommitPushPr)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Quick {
    Run(Action),
    Pull,
    Publish,
    /// Nothing to do; the hint says why.
    Hint,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuickAction {
    pub label: String,
    pub kind: Quick,
    pub hint: Option<String>,
}

impl QuickAction {
    fn run(label: impl Into<String>, action: Action) -> Self {
        Self {
            label: label.into(),
            kind: Quick::Run(action),
            hint: None,
        }
    }

    fn hint(label: &str, hint: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            kind: Quick::Hint,
            hint: Some(hint.into()),
        }
    }
}

/// `resolveQuickAction`.
pub fn quick_action(status: Option<&Status>, busy: bool) -> QuickAction {
    if busy {
        return QuickAction::hint(
            crate::i18n::meaning(0xe970_81b5_4486_4b59, "Commit"),
            t("Git action in progress."),
        );
    }
    let Some(s) = status else {
        return QuickAction::hint(
            crate::i18n::meaning(0xe970_81b5_4486_4b59, "Commit"),
            t("Git status is unavailable."),
        );
    };
    let Terms { term, .. } = s.terms();
    if s.branch.is_none() {
        return QuickAction::hint(
            crate::i18n::meaning(0xe970_81b5_4486_4b59, "Commit"),
            tr!(
                "Create and checkout a ref before pushing or opening a pull request.",
                term
            ),
        );
    }
    let ahead = s.ahead > 0;
    let behind = s.behind > 0;
    let push_only = s.open_pr || s.default_ref;
    if s.changes {
        if behind || (!s.upstream && !s.primary_remote) {
            return QuickAction::run(
                crate::i18n::meaning(0xe970_81b5_4486_4b59, "Commit"),
                Action::Commit,
            );
        }
        if push_only {
            return QuickAction::run(t("Commit & push"), Action::CommitPush);
        }
        return QuickAction::run(tr!("Commit, push & PR", term), Action::CommitPushPr);
    }
    let up_to_date = || {
        QuickAction::hint(
            crate::i18n::meaning(0xe970_81b5_4486_4b59, "Commit"),
            t("Branch is up to date. No action needed."),
        )
    };
    let push = || {
        if push_only {
            QuickAction::run(t("Push"), Action::Push)
        } else {
            QuickAction::run(tr!("Push & create PR", term), Action::CreatePr)
        }
    };
    if !s.upstream {
        if !s.primary_remote {
            return QuickAction {
                label: t("Publish repository").into(),
                kind: Quick::Publish,
                hint: None,
            };
        }
        return match (ahead, s.open_pr) {
            (true, _) => push(),
            (false, true) => up_to_date(),
            (false, false) => QuickAction::hint(t("Push"), t("No local commits to push.")),
        };
    }
    match (ahead, behind) {
        (true, true) => QuickAction::hint(
            t("Sync ref"),
            t("Branch has diverged from upstream. Rebase/merge first."),
        ),
        (false, true) => QuickAction {
            label: t("Pull").into(),
            kind: Quick::Pull,
            hint: None,
        },
        (true, false) => push(),
        (false, false) if !s.open_pr && s.ahead_of_default > 0 && !s.default_ref => {
            QuickAction::run(tr!("Create PR", term), Action::CreatePr)
        }
        (false, false) => up_to_date(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuItem {
    pub label: String,
    pub action: Action,
    /// Why it can't run now.
    pub disabled: Option<String>,
}

/// `buildMenuItems` with `getMenuActionDisabledReason`.
pub fn menu_items(status: Option<&Status>, busy: bool) -> Vec<MenuItem> {
    let Some(s) = status else {
        return Vec::new();
    };
    let Terms { term, .. } = s.terms();
    let reason = |ready: bool, why: &dyn Fn() -> String| {
        (busy || !ready).then(|| {
            if busy {
                t("Git action in progress.").to_owned()
            } else {
                why()
            }
        })
    };
    let mut items = vec![MenuItem {
        label: crate::i18n::meaning(0xe970_81b5_4486_4b59, "Commit").into(),
        action: Action::Commit,
        disabled: reason(s.changes, &|| {
            t("Worktree is clean. Make changes before committing.").into()
        }),
    }];
    if !s.primary_remote {
        return items;
    }
    let on_branch = s.branch.is_some();
    items.push(MenuItem {
        label: t("Push").into(),
        action: Action::Push,
        disabled: reason(on_branch && s.behind == 0 && s.ahead > 0, &|| {
            if !on_branch {
                t("Detached HEAD: check out a branch before pushing.").into()
            } else if s.behind > 0 {
                t("Branch is behind upstream. Pull/rebase before pushing.").into()
            } else {
                t("No local commits to push.").into()
            }
        }),
    });
    if !s.open_pr {
        items.push(MenuItem {
            label: tr!("Create PR", term),
            action: Action::CreatePr,
            disabled: reason(
                on_branch && s.ahead_of_default > 0 && s.behind == 0,
                &|| {
                    if !on_branch {
                        tr!("Detached HEAD: check out a branch before creating a pull request.", term)
                    } else if s.ahead_of_default == 0 {
                        tr!("No local commits to include in a pull request.", term)
                    } else {
                        tr!("Branch is behind upstream. Pull/rebase before creating a pull request.", term)
                    }
                },
            ),
        });
    }
    items
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DefaultBranchCopy {
    pub title: String,
    pub description: String,
    pub proceed: String,
}

/// `resolveDefaultBranchActionDialogCopy`.
pub fn default_branch_copy(
    action: Action,
    branch: &str,
    commits: bool,
    Terms { term, .. }: Terms,
) -> DefaultBranchCopy {
    let pushes_only = matches!(action, Action::Push | Action::CommitPush);
    let (title, description, proceed) = match (pushes_only, commits) {
        (true, true) => (
            t("Commit & push to default ref?").to_owned(),
            tr!(
                "This action will commit and push changes on \"{branch}\". You can continue on this ref or create a feature ref and run the same action there.",
                branch
            ),
            tr!("Commit & push to {branch}", branch),
        ),
        (true, false) => (
            t("Push to default ref?").to_owned(),
            tr!(
                "This action will push local commits on \"{branch}\". You can continue on this ref or create a feature ref and run the same action there.",
                branch
            ),
            tr!("Push to {branch}", branch),
        ),
        (false, true) => (
            tr!("Commit, push & create PR from default ref?", term),
            tr!(
                "This action will commit, push, and create a pull request on \"{branch}\". You can continue on this ref or create a feature ref and run the same action there.",
                branch,
                term
            ),
            tr!("Commit, push & create PR", term),
        ),
        (false, false) => (
            tr!("Push & create PR from default ref?", term),
            tr!(
                "This action will push local commits and create a pull request on \"{branch}\". You can continue on this ref or create a feature ref and run the same action there.",
                branch,
                term
            ),
            tr!("Push & create PR", term),
        ),
    };
    DefaultBranchCopy {
        title,
        description,
        proceed,
    }
}

/// `resolveFeatureBranchUnavailableReason`: the server names a feature branch from the commit it
/// makes, so the action must commit something.
pub fn no_feature_branch(action: Action, branch: &str, changes: bool) -> Option<String> {
    if !changes {
        Some(tr!(
            "There are no changes to commit, so a feature branch can't be named. Create a branch yourself or continue on {branch}.",
            branch
        ))
    } else if !action.can_commit() {
        Some(tr!(
            "This action doesn't commit your changes, so a feature branch can't be named. Create a branch yourself or continue on {branch}.",
            branch
        ))
    } else {
        None
    }
}

/// `formatGitActionElapsed`.
pub fn elapsed(seconds: u64) -> String {
    if seconds < 60 {
        meant!(0x714f_c585_94f9_60e9, "{seconds}s", seconds)
    } else {
        meant!(
            0xe52d_745d_b2bf_c09c,
            "{minutes}m {seconds}s",
            minutes = seconds / 60,
            seconds = seconds % 60
        )
    }
}

/// The Changes row's counts and what they compare against (`None`: uncommitted).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    pub insertions: u64,
    pub deletions: u64,
    pub base: Option<String>,
}

/// `resolveChangesTotals`: the Diff panel's branch comparison, else the status's own counts.
pub fn changes(local: Option<&Value>, preview: Option<&Value>) -> Option<Totals> {
    let read = |value: &Value| {
        value.is_object().then(|| Totals {
            insertions: value["insertions"].as_u64().unwrap_or_default(),
            deletions: value["deletions"].as_u64().unwrap_or_default(),
            base: value["baseRef"].as_str().map(str::to_owned),
        })
    };
    if let Some(preview) = preview
        && let Some(files) = preview["files"].as_array()
    {
        let sum = |key: &str| files.iter().filter_map(|file| file[key].as_u64()).sum();
        return Some(Totals {
            insertions: sum("additions"),
            deletions: sum("deletions"),
            base: preview["baseRef"].as_str().map(str::to_owned),
        });
    }
    let local = local?;
    let some = |totals: &Totals| totals.insertions > 0 || totals.deletions > 0;
    let branch = read(&local["branchChanges"]);
    let tree = read(&local["workingTree"]).map(|tree| Totals { base: None, ..tree });
    branch
        .clone()
        .filter(some)
        .or_else(|| tree.clone().filter(some))
        .or(branch)
        .or(tree)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status() -> Status {
        Status {
            branch: Some("feature".into()),
            upstream: true,
            primary_remote: true,
            ..Status::default()
        }
    }

    #[test]
    fn quick_action_follows_the_repository() {
        let label = |status: Status| quick_action(Some(&status), false).label;
        let dirty = Status {
            changes: true,
            ..status()
        };
        assert_eq!(label(dirty.clone()), "Commit, push & PR");
        assert_eq!(
            label(Status {
                default_ref: true,
                ..dirty.clone()
            }),
            "Commit & push"
        );
        assert_eq!(label(Status { behind: 1, ..dirty }), "Commit");
        assert_eq!(
            label(Status {
                behind: 1,
                ..status()
            }),
            "Pull"
        );
        assert_eq!(
            label(Status {
                ahead: 1,
                behind: 1,
                ..status()
            }),
            "Sync ref"
        );
        assert_eq!(
            label(Status {
                upstream: false,
                primary_remote: false,
                ..status()
            }),
            "Publish repository"
        );
        assert_eq!(
            label(Status {
                ahead: 2,
                host: Some("gitlab".into()),
                ..status()
            }),
            "Push & create MR"
        );
        assert_eq!(quick_action(Some(&status()), false).kind, Quick::Hint);
    }

    #[test]
    fn a_dirty_tree_shows_when_the_branch_adds_nothing() {
        let local = serde_json::json!({
            "branchChanges": {"insertions": 0, "deletions": 0, "baseRef": "main"},
            "workingTree": {"insertions": 3, "deletions": 1},
        });
        assert_eq!(
            changes(Some(&local), None),
            Some(Totals {
                insertions: 3,
                deletions: 1,
                base: None
            })
        );
    }
}
