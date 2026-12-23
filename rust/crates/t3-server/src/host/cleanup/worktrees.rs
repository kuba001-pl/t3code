//! `cleanWorktrees`: which threads' worktrees and scratch folders the rules let go. Every check
//! that keeps one runs before anything is deleted, and again under the folder's lease.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, PoisonError};

use serde_json::{Map, Value, json};

use super::inspect::{self, Branch, Submodules, inside, read_names};
use super::measure::{Repositories, measure, measure_bounded};
use super::rules::{self, DAY_MS, Head, KeepWhen, Limits, Rules, id, ms};
use super::{Fault, entry, exists, first_line, leftovers, orphans};
use crate::SharedState;
use crate::orchestration::shell::{self, Location};
use crate::vcs::driver::{self, Opts};
use crate::vcs::status_pr::{self, CommitLookupError, Lookups};
use crate::vcs::worktree::{resolve_commit, resolve_primary_remote_name};
use crate::vcs::worktree_removal::is_linked_worktree;
use crate::workspace::task_folders::{self, Checkout, Phase, TaskFolder, Verdict};
use crate::workspace::{known, lease, paths};

/// Give settle scripts time to open terminals that protect the worktree.
const SETTLE_SCRIPT_GRACE_MS: i64 = 60_000;

#[derive(Clone, Copy)]
pub struct Input<'a> {
    pub state: &'a SharedState,
    pub settings: &'a Map<String, Value>,
    pub now: i64,
    pub manual: bool,
}

enum Outcome {
    /// Nothing is there, so there is nothing to report.
    Gone,
    Keep {
        reason: String,
        /// A provider session stop or finished deletion work can clear the reason.
        clears: bool,
    },
    Removed {
        reason: String,
        bytes: Option<u64>,
    },
    /// A folder of several checkouts, each reported on its own.
    TaskFolder {
        reason: String,
        removal: task_folders::Removal,
        bytes: HashMap<String, Option<u64>>,
    },
}

fn keep(reason: impl Into<String>) -> Outcome {
    Outcome::Keep {
        reason: reason.into(),
        clears: false,
    }
}

fn wait_for_stop(reason: &str) -> Outcome {
    Outcome::Keep {
        reason: reason.into(),
        clears: true,
    }
}

/// `sentence`.
fn sentence(text: &str) -> String {
    let mut chars = text.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

fn format_days(count: i64) -> String {
    if count == 1 {
        "1 day".into()
    } else {
        format!("{count} days")
    }
}

fn real_path(path: &str) -> Result<String, Fault> {
    std::fs::canonicalize(path)
        .map(|real| real.to_string_lossy().into_owned())
        .map_err(|error| Fault::io(&error, "realPath", path))
}

/// `resolveWorktreeT3Home(baseDir) === baseDir`: a git worktree's dev home is seeded from real
/// data, so its threads and any copied settings can point at the developer's real worktrees.
fn is_worktree_dev_home(base: &str) -> bool {
    let mut directory = base.to_owned();
    loop {
        let git_path = paths::join(&[&directory, ".git"]);
        if let Ok(info) = std::fs::metadata(&git_path) {
            let contents = std::fs::read_to_string(&git_path).unwrap_or_default();
            let target = contents
                .lines()
                .find_map(|line| line.trim().strip_prefix("gitdir:"))
                .map(|target| paths::normalize(&target.trim().replace('\\', "/")))
                .unwrap_or_default();
            let segments: Vec<&str> = target.split('/').filter(|s| !s.is_empty()).collect();
            let linked = segments.len() >= 3 && segments[segments.len() - 2] == "worktrees";
            return info.is_file() && linked && paths::join(&[&directory, ".t3"]) == base;
        }
        let parent = paths::dirname(&directory);
        if parent == directory {
            return false;
        }
        directory = parent;
    }
}

/// A worktree some thread names, with every live thread that shares it.
struct Candidate<'a> {
    /// Who owns it.
    thread: &'a Value,
    deleted: bool,
    path: String,
    /// The path with its links resolved; threads may store one checkout under several spellings.
    key: String,
    group: Vec<&'a Value>,
    rules: Rules,
    project_root: Option<String>,
    /// No project threads have no branch; their folders sit directly in the scratch root.
    scratch: bool,
}

impl<'a> Candidate<'a> {
    fn members(&self) -> Vec<&'a Value> {
        let owner = self.deleted.then_some(self.thread);
        owner
            .into_iter()
            .chain(self.group.iter().copied())
            .collect()
    }

    fn branch(&self) -> Option<&'a str> {
        self.thread["branch"].as_str()
    }

    fn project_id(&self) -> Option<&'a str> {
        self.thread["projectId"].as_str()
    }
}

/// What one sweep already asked the repositories.
#[derive(Default)]
struct Remotes {
    /// Failures are kept too, so one broken repository costs one fetch per sweep.
    refreshed: HashMap<(String, String), Result<(), Fault>>,
    default_branches: HashMap<(String, String), Option<String>>,
}

enum Due {
    Yes(String),
    No(String),
}

struct Sweep<'a> {
    input: Input<'a>,
    limits: Limits,
    roots: Vec<String>,
    scratch_root: Option<String>,
    canonical: Mutex<HashMap<String, String>>,
    projects: &'a [Value],
    by_id: HashMap<&'a str, &'a Value>,
    live_keys: Vec<String>,
}

fn canonical(cache: &Mutex<HashMap<String, String>>, target: &str) -> String {
    let resolved = paths::resolve(&[target]);
    let mut cache = cache.lock().unwrap_or_else(PoisonError::into_inner);
    cache
        .entry(resolved)
        .or_insert_with_key(|resolved| real_path(resolved).unwrap_or_else(|_| resolved.clone()))
        .clone()
}

impl<'a> Sweep<'a> {
    fn canonical(&self, target: &str) -> String {
        canonical(&self.canonical, target)
    }

    /// `occupies`: a cwd in a deleted folder cannot be resolved, so stored spellings are compared
    /// too.
    fn occupies(&self, worktrees: &[String], target: &str) -> bool {
        let targets = [paths::resolve(&[target]), self.canonical(target)];
        worktrees.iter().any(|worktree| {
            targets
                .iter()
                .any(|cwd| cwd == worktree || inside(worktree, cwd))
        })
    }

    fn has_terminal(&self, worktrees: &[String]) -> bool {
        crate::terminal::manager::get()
            .list_metadata()
            .iter()
            .filter(|terminal| matches!(terminal["status"].as_str(), Some("starting" | "running")))
            .any(|terminal| {
                ["worktreePath", "cwd"].iter().any(|key| {
                    terminal[*key]
                        .as_str()
                        .is_some_and(|path| self.occupies(worktrees, path))
                })
            })
    }

    /// `threadsElsewhereInFolder`: threads bound to another checkout or a subdirectory inside the
    /// removed folder share it.
    fn elsewhere(&self, candidate: &Candidate<'_>, guarded: &[String], keys: &[String]) -> usize {
        keys.iter()
            .filter(|key| **key != candidate.key && self.occupies(guarded, key))
            .count()
    }

    /// `pendingSettleScripts.has`.
    async fn settle_script_queued(&self, ids: &[String]) -> Result<bool, Fault> {
        let pending = crate::orchestration::settle_scripts::pending(self.input.state).await?;
        Ok(ids.iter().any(|id| pending.contains(id)))
    }

    /// `containsProjectRoot`.
    fn contains_project(worktrees: &[String], roots: &[&str]) -> bool {
        let contains = |project: &str| {
            worktrees
                .iter()
                .any(|worktree| project == worktree || inside(worktree, project))
        };
        roots.iter().any(|root| {
            let resolved = paths::resolve(&[root]);
            contains(&resolved) || real_path(&resolved).is_ok_and(|real| contains(&real))
        })
    }

    /// `worktreePathReason`: symlinked parents are allowed, never a symlinked worktree directory.
    fn path_reason(&self, path: &str) -> Result<Option<&'static str>, Fault> {
        let real = real_path(path)?;
        let parent = real_path(&paths::dirname(path))?;
        if real != paths::join(&[&parent, &paths::basename(path)]) {
            return Ok(Some("worktree is a symbolic link"));
        }
        if !self.roots.iter().any(|root| inside(root, &real)) {
            return Ok(Some("outside the managed worktree folder"));
        }
        let linked = match is_linked_worktree(path) {
            Ok(linked) => linked,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => {
                return Err(Fault::io(&error, "stat", &paths::join(&[path, ".git"])));
            }
        };
        Ok((!linked).then_some("not a linked worktree"))
    }

    /// `scratchKeepReason`: nothing can bring a scratch folder's files back, so these hold
    /// whatever the retention says.
    async fn scratch_keep_reason(
        &self,
        candidate: &Candidate<'_>,
    ) -> Result<Option<Outcome>, Fault> {
        let folder = &candidate.path;
        let parent = real_path(&paths::dirname(folder))?;
        if real_path(folder)? != paths::join(&[&parent, &paths::basename(folder)]) {
            return Ok(Some(keep("folder is a symbolic link")));
        }
        // Every file here is untracked, and only "tracked-changes" lets cleanup delete those.
        if candidate.rules.keep_when != KeepWhen::TrackedChanges
            && let Some(file) = read_names(folder)?
                .iter()
                .find(|name| *name != "node_modules")
        {
            return Ok(Some(keep(format!("has local files ({file})"))));
        }
        // Each run of a scheduled task works on what its earlier runs left in the folder.
        let scheduled: Vec<String> = self
            .input
            .state
            .read(|connection| {
                connection
                    .prepare(
                        "SELECT thread_id FROM scheduled_tasks
                         WHERE enabled = 1 AND thread_id IS NOT NULL",
                    )?
                    .query_map([], |row| row.get(0))?
                    .collect()
            })
            .await?;
        Ok(candidate
            .group
            .iter()
            .any(|member| scheduled.iter().any(|thread| thread == id(member)))
            .then(|| keep("thread has a scheduled task")))
    }

    /// `blockedSinceCheck`: re-reads this path's threads and sessions so new activity cancels the
    /// removal.
    async fn blocked_since_check(
        &self,
        candidate: &Candidate<'a>,
        guarded: &[String],
        chain: &[&'a Value],
    ) -> Result<Option<Outcome>, Fault> {
        let state = self.input.state;
        let thread = candidate.thread;
        let (projects, bindings) = state
            .read(|connection| {
                let bindings: Vec<(String, String)> = connection
                    .prepare(
                        "SELECT thread_id, json_extract(payload_json, '$.worktreePath')
                         FROM orchestration_v2_projection_threads
                         WHERE deleted_at IS NULL
                           AND json_extract(payload_json, '$.worktreePath') IS NOT NULL",
                    )?
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect::<rusqlite::Result<_>>()?;
                Ok((shell::read_project_shells(connection)?, bindings))
            })
            .await?;
        let roots: Vec<&str> = candidate
            .project_root
            .iter()
            .map(String::as_str)
            .chain(projects.iter().filter_map(|p| p["workspaceRoot"].as_str()))
            .collect();
        if Self::contains_project(guarded, &roots) {
            return Ok(Some(keep("contains a project checkout")));
        }
        let keys: Vec<String> = bindings
            .iter()
            .map(|(_, path)| self.canonical(path))
            .collect();
        let latest: Vec<String> = bindings
            .into_iter()
            .zip(&keys)
            .filter(|(_, key)| **key == candidate.key)
            .map(|((thread, _), _)| thread)
            .collect();
        let elsewhere = self.elsewhere(candidate, guarded, &keys);
        if elsewhere > 0 {
            let threads = candidate.members().len() + elsewhere;
            return Ok(Some(keep(format!("shared by {threads} threads"))));
        }
        if self.has_terminal(guarded) {
            return Ok(Some(wait_for_stop("open terminal")));
        }
        if self.settle_script_queued(&latest).await? {
            return Ok(Some(wait_for_stop("settle script is queued")));
        }
        if candidate.deleted {
            let settings = state.host.settings.get();
            if !Rules::resolve(&settings, candidate.project_id()).on_delete {
                return Ok(Some(keep("thread or cleanup settings changed since check")));
            }
            // Durable deletion cleanup must succeed or be explicitly cancelled before removing
            // its checkout.
            let owner = id(thread).to_owned();
            let pending: Vec<String> = state
                .read(move |connection| {
                    connection
                        .prepare(
                            "SELECT status FROM orchestration_v2_effect_outbox
                             WHERE thread_id = ?1 AND status NOT IN ('succeeded', 'cancelled')",
                        )?
                        .query_map([owner], |row| row.get(0))?
                        .collect()
                })
                .await?;
            // Failed effects never retry, so only running work can finish and free the path.
            if pending.iter().any(|status| status != "failed") {
                return Ok(Some(wait_for_stop("thread deletion is still pending")));
            }
            if !pending.is_empty() {
                return Ok(Some(keep("thread deletion is still pending")));
            }
        }
        let ancestors: Vec<String> = chain.iter().skip(1).map(|t| id(t).to_owned()).collect();
        let (latest, ancestors, sessions) = state
            .read(move |connection| {
                let read = |ids: &[String]| -> rusqlite::Result<Vec<Value>> {
                    let shells = ids
                        .iter()
                        .map(|id| shell::read_thread_shell(connection, id));
                    shells.filter_map(Result::transpose).collect()
                };
                let sessions: Vec<String> = connection
                    .prepare(
                        "SELECT payload_json FROM orchestration_v2_projection_provider_sessions
                         WHERE status != 'stopped'",
                    )?
                    .query_map([], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                Ok((read(&latest)?, read(&ancestors)?, sessions))
            })
            .await?;
        let owners: Vec<&Value> = candidate
            .deleted
            .then_some(thread)
            .into_iter()
            .chain(&latest)
            .collect();
        let same_owner = rules::owner(&owners)
            .is_some_and(|owner| id(owner) == id(thread) && owner["branch"] == thread["branch"]);
        let changed = |shell: &Value| {
            let Some(previous) = candidate.group.iter().find(|m| id(m) == id(shell)) else {
                return true;
            };
            shell["branch"] != thread["branch"]
                || shell["settledAt"] != previous["settledAt"]
                || (!shell["settledAt"].is_null() && shell["updatedAt"] != previous["updatedAt"])
                || !rules::is_worktree_idle(shell, self.input.now, self.limits)
                || shell["worktreePath"]
                    .as_str()
                    .map(|p| self.canonical(p))
                    .as_ref()
                    != Some(&candidate.key)
                || rules::activity_at(shell) != rules::activity_at(previous)
        };
        if latest.len() != candidate.group.len() || !same_owner || latest.iter().any(changed) {
            return Ok(Some(wait_for_stop(
                "thread activity or shared worktree changed since check",
            )));
        }
        if let [_, .., settled] = chain {
            let by_id: HashMap<&str, &Value> = latest
                .iter()
                .chain(&ancestors)
                .map(|t| (id(t), t))
                .collect();
            let current = latest.iter().find(|shell| id(shell) == id(thread));
            let same = current.is_some_and(|current| {
                rules::settlement_chain(current, &by_id, self.input.now, self.limits)
                    .last()
                    .is_some_and(|now| {
                        ["id", "settledAt", "updatedAt"]
                            .iter()
                            .all(|key| now[*key] == settled[*key])
                    })
            });
            if !same {
                return Ok(Some(keep("parent settlement changed since check")));
            }
        }
        // Sessions can outlive their run and can be shared across app threads. Ready persisted
        // ones may have released their runtime; only live sessions protect the path.
        for session in sessions {
            let session: Value =
                serde_json::from_str(&session).map_err(|error| Fault(error.to_string()))?;
            let (Some(cwd), Some(session)) = (session["cwd"].as_str(), session["id"].as_str())
            else {
                return Err(Fault("A provider session has an unknown shape.".into()));
            };
            if self.occupies(guarded, cwd) && state.orchestrator.providers.is_live(session).await {
                return Ok(Some(wait_for_stop("provider session is still open")));
            }
        }
        Ok(None)
    }

    /// `settingsChangedSinceCheck`.
    fn settings_changed(&self, candidate: &Candidate<'_>) -> bool {
        let settings = self.input.state.host.settings.get();
        Limits::read(&settings) != self.limits
            || Rules::resolve(&settings, candidate.project_id()) != candidate.rules
    }

    /// `followBranch`: nothing watches an idle worktree, so its threads still record the branch it
    /// left. Record the checked-out one so the next sweep can apply the rules to it.
    async fn follow_branch(&self, worktree: &str) {
        let Ok(cwd) = real_path(worktree) else {
            return;
        };
        let checked_out = async || driver::current_branch(&cwd).await.ok().flatten();
        let Some(branch) = checked_out().await else {
            return;
        };
        let state = self.input.state;
        let (real, wanted) = (cwd.clone(), branch.clone());
        let sharing = state
            .read(move |connection| {
                let bindings: Vec<(String, String)> = connection
                    .prepare(
                        "SELECT thread_id, json_extract(payload_json, '$.worktreePath')
                         FROM orchestration_v2_projection_threads
                         WHERE deleted_at IS NULL
                           AND json_extract(payload_json, '$.worktreePath') IS NOT NULL",
                    )?
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect::<rusqlite::Result<_>>()?;
                let mut sharing = Vec::new();
                for (thread, path) in bindings {
                    if path != real && real_path(&path).ok().as_ref() != Some(&real) {
                        continue;
                    }
                    if let Some(shell) = shell::read_thread_shell(connection, &thread)?
                        && shell["worktreePath"] == path.as_str()
                        && shell["branch"] != wanted.as_str()
                    {
                        sharing.push((thread, path, shell["branch"].clone()));
                    }
                }
                Ok(sharing)
            })
            .await
            .unwrap_or_default();
        // A generated rename or another checkout may have run since.
        if sharing.is_empty() || checked_out().await.as_ref() != Some(&branch) {
            return;
        }
        for (thread, path, expected) in sharing {
            let command = json!({
                "type": "thread.metadata.update",
                "commandId": uuid::Uuid::new_v4().to_string(),
                "threadId": thread,
                "branch": branch,
                "expectedBranch": expected,
                "expectedWorktreePath": path,
            });
            if let Err(error) = state.orchestrator.dispatch_json(command).await {
                eprintln!("Worktree branch update was rejected for {thread}: {error}");
            }
        }
    }

    async fn branch_pull_request(
        &self,
        worktree: &str,
        branch: &str,
    ) -> Result<Option<Value>, Fault> {
        let options = Lookups {
            refresh: true,
            retry_failure: self.input.manual,
            include_head_repository: true,
        };
        let settings = crate::forge::settings(self.input.state);
        status_pr::branch_pull_request_with(&settings, worktree, branch, options)
            .await
            .map_err(|message| Fault(first_line(&message).to_owned()))
    }

    /// Whether the merge and unchanged rules, which read Git, let the worktree go.
    async fn git_rules(
        &self,
        candidate: &Candidate<'a>,
        remotes: &mut Remotes,
        head: &str,
        detached: bool,
        finished: Finished<'_>,
    ) -> Result<Due, Fault> {
        let worktree = candidate.path.as_str();
        let rules = &candidate.rules;
        let not_due = || Due::No(finished.not_due.to_owned());
        let repository = paths::resolve(&[candidate.project_root.as_deref().unwrap_or_default()]);
        let listed = driver::exec(
            "StorageCleanup.listRemotes",
            &repository,
            &["remote"],
            Opts::default(),
        )
        .await?;
        let remote = if listed.stdout.trim().is_empty() {
            None
        } else {
            Some(resolve_primary_remote_name(&repository).await?)
        };
        let (default_ref, default_branch) = match &remote {
            None => {
                if !finished.unchanged_applies {
                    return Ok(if rules.unchanged {
                        not_due()
                    } else {
                        Due::No("no remote is configured for merged-worktree cleanup".into())
                    });
                }
                let head = driver::exec(
                    "StorageCleanup.resolveProjectBranch",
                    &repository,
                    &["symbolic-ref", "--quiet", "HEAD"],
                    Opts::lenient(),
                )
                .await?;
                if head.exit_code != 0 {
                    return Ok(Due::No("project branch is unavailable".into()));
                }
                let name = driver::trim_ascii(&head.stdout).to_owned();
                let branch = name.strip_prefix("refs/heads/").unwrap_or(&name).to_owned();
                (name, branch)
            }
            Some(remote) => {
                let key = (repository.clone(), remote.clone());
                let known = remotes.default_branches.get(&key).cloned();
                let branch = match known {
                    Some(branch) => branch,
                    None => {
                        let local =
                            driver::resolve_default_branch_name(&repository, remote, &[]).await;
                        let branch = match local {
                            None => inspect::remote_default_branch(&repository, remote).await,
                            local => local,
                        };
                        remotes.default_branches.insert(key, branch.clone());
                        branch
                    }
                };
                let Some(branch) = branch else {
                    return Ok(Due::No("default branch is unavailable".into()));
                };
                let default_ref = format!("refs/remotes/{remote}/{branch}");
                let key = (repository.clone(), default_ref.clone());
                if !remotes.refreshed.contains_key(&key) {
                    let fetched =
                        inspect::fetch_remote_tracking_branch(&repository, remote, &branch).await;
                    remotes.refreshed.insert(key.clone(), fetched);
                }
                remotes.refreshed[&key].clone()?;
                (default_ref, branch)
            }
        };
        let base = resolve_commit(worktree, &default_ref).await?;
        let integrated = inspect::is_integrated(worktree, &base, head).await?;
        if !detached && integrated && finished.unchanged_applies {
            return Ok(Due::Yes(
                if remote.is_none() {
                    "no commits beyond the project branch"
                } else {
                    "no commits beyond the default branch"
                }
                .into(),
            ));
        }
        if remote.is_none() {
            return Ok(if integrated {
                not_due()
            } else {
                Due::No("has commits beyond the project branch".into())
            });
        }
        // A subagent's isolated branch ships through its parent's pull request or a direct merge,
        // never a pull request of its own, so a finished one counts once on the default.
        let subagent_finished =
            rules.on_merge && rules::is_subagent(candidate.thread) && finished.settled;
        if !detached && integrated && subagent_finished {
            return Ok(Due::Yes("work is on the default branch".into()));
        }
        let facts = |branch, checked_out| Head {
            branch,
            default_branch: &default_branch,
            sha: head,
            integrated,
            checked_out,
        };
        if detached {
            // A review checkout sits on the pull request's head, under a branch name of its own.
            let settings = crate::forge::settings(self.input.state);
            let pull_request = status_pr::commit_pull_request(&settings, worktree, head)
                .await
                .map_err(|error| match error {
                    CommitLookupError::Git(error) => Fault::from(*error),
                    CommitLookupError::Provider(message) => Fault(first_line(&message).to_owned()),
                })?;
            let branch = pull_request
                .as_ref()
                .and_then(|pr| pr["headRef"].as_str())
                .unwrap_or_default();
            let facts = Head {
                integrated: false,
                ..facts(branch, false)
            };
            return Ok(
                if rules::pull_request_merged(pull_request.as_ref(), &facts) {
                    Due::Yes("pull request was merged".into())
                } else {
                    not_due()
                },
            );
        }
        if rules.on_merge
            && let Some(branch) = candidate.branch()
        {
            let pull_request = self.branch_pull_request(worktree, branch).await?;
            let checked_out = match &pull_request {
                Some(pr) if pr["state"] == "merged" && pr["headRef"] != branch => {
                    let key = format!("branch.{branch}.t3-pull-request");
                    driver::read_config_value(worktree, &key).await.as_deref() == pr["url"].as_str()
                }
                _ => false,
            };
            if rules::pull_request_merged(pull_request.as_ref(), &facts(branch, checked_out)) {
                return Ok(Due::Yes("pull request was merged".into()));
            }
        }
        // Squash and rebase merges leave a subagent's commits off the default branch, so its work
        // counts as shipped when a parent's merged pull request head contains it.
        if subagent_finished {
            let mut seen = HashSet::from([id(candidate.thread)]);
            let mut child = candidate.thread;
            while rules::is_subagent(child) {
                let parent = rules::parent(child, &self.by_id).filter(|p| seen.insert(id(p)));
                let Some(parent) = parent else { break };
                child = parent;
                let Some(branch) = parent["branch"]
                    .as_str()
                    .filter(|branch| Some(*branch) != candidate.branch())
                else {
                    continue;
                };
                let pull_request = self.branch_pull_request(worktree, branch).await?;
                let merged_head = pull_request
                    .as_ref()
                    .filter(|pr| pr["state"] == "merged" && pr["baseRef"] == *default_branch)
                    .and_then(|pr| pr["headSha"].as_str())
                    .filter(|sha| {
                        (40..=64).contains(&sha.len())
                            && sha.bytes().all(|byte| byte.is_ascii_hexdigit())
                    });
                let Some(merged_head) = merged_head else {
                    continue;
                };
                let operation = "StorageCleanup.shippedThroughParent";
                if inspect::is_ancestor(operation, worktree, head, merged_head).await? {
                    return Ok(Due::Yes("parent's pull request was merged".into()));
                }
            }
        }
        Ok(not_due())
    }

    async fn remove_scratch(
        &self,
        candidate: &Candidate<'a>,
        guarded: &[String],
        chain: &[&'a Value],
        reason: String,
    ) -> Result<Outcome, Fault> {
        let folder = &candidate.path;
        let blocked = async || -> Result<Option<Outcome>, Fault> {
            if let Some(kept) = self.scratch_keep_reason(candidate).await? {
                return Ok(Some(kept));
            }
            self.blocked_since_check(candidate, guarded, chain).await
        };
        if let Some(kept) = blocked().await? {
            return Ok(kept);
        }
        let inspection = measure_bounded(folder, Repositories::PlainFolder, &[]).await;
        if let Some(reason) = inspection.reason {
            return Ok(keep(reason));
        }
        let _lease = lease::exclusive(folder).await;
        // Walked again under the lease: a repository deleted with the folder is gone for good.
        let last = measure_bounded(folder, Repositories::PlainFolder, &[]).await;
        if let Some(reason) = last.reason {
            return Ok(keep(reason));
        }
        // The walk takes time, so the cheap checks run last, right before removal.
        if let Some(kept) = blocked().await? {
            return Ok(kept);
        }
        if self.settings_changed(candidate) {
            return Ok(keep("settings changed since check"));
        }
        // The stored path stays so the next turn recreates the folder, empty.
        let removing = folder.clone();
        tokio::task::spawn_blocking(move || std::fs::remove_dir_all(removing))
            .await
            .map_err(|error| Fault(error.to_string()))?
            .map_err(|error| Fault::io(&error, "remove", folder))?;
        Ok(Outcome::Removed {
            reason,
            bytes: inspection.bytes,
        })
    }

    /// The last checks and the removal of a worktree the rules let go.
    async fn remove(
        &self,
        candidate: &Candidate<'a>,
        guarded: &[String],
        chain: &[&'a Value],
        head: &str,
        merged_head: Option<&str>,
        reason: String,
    ) -> Result<Outcome, Fault> {
        let worktree = candidate.path.as_str();
        let rules = &candidate.rules;
        // A full status walks the whole checkout, so only a removable worktree pays for it.
        if let Some(changes) = inspect::local_changes(worktree, rules, &[]).await? {
            return Ok(keep(changes));
        }
        if let Some(kept) = self.blocked_since_check(candidate, guarded, chain).await? {
            return Ok(kept);
        }
        // Inspect before the lease; provider startup must not wait for directory traversal.
        let inspection = measure(worktree, Repositories::Checkout).await;
        if let Some(reason) = inspection.reason {
            return Ok(keep(reason));
        }
        let _lease = lease::exclusive(worktree).await;
        if let Some(reason) = self.path_reason(worktree)? {
            return Ok(keep(reason));
        }
        if let Some(kept) = self.blocked_since_check(candidate, guarded, chain).await? {
            return Ok(kept);
        }
        let branch = inspect::branch_changed(worktree, candidate.branch(), merged_head).await?;
        if branch != Branch::Same {
            return Ok(keep("repository or branch changed since check"));
        }
        if resolve_commit(worktree, "HEAD").await? != head {
            return Ok(keep("commit changed since check"));
        }
        if let Some(changes) = inspect::local_changes(worktree, rules, &[]).await? {
            return Ok(keep(changes));
        }
        if self.settings_changed(candidate) {
            return Ok(keep("settings changed since check"));
        }
        let force = match inspect::submodule_removal(worktree, rules).await {
            Submodules::Keep(reason) => return Ok(keep(reason)),
            Submodules::Remove { force } => force,
        };
        if force && let Some(changes) = inspect::local_changes(worktree, rules, &[]).await? {
            return Ok(keep(changes));
        }
        let repository = inspect::worktree_repository(worktree).await?;
        // Forced removal already discards local files; do not widen its final-check window.
        if rules.keep_when == KeepWhen::TrackedChanges && !force {
            inspect::clean_untracked(worktree).await?;
        }
        let admin_dir = inspect::worktree_admin_dir(worktree).await?;
        // Git requires force for submodules; recursive checks above cannot make removal atomic.
        if let Err(error) = inspect::remove_worktree(&repository, worktree, force).await {
            leftovers::note(
                &self.input.state.config,
                &admin_dir,
                &report_entry(candidate, "kept", ""),
            );
            return Err(error);
        }
        if let Some(root) = &candidate.project_root {
            status_pr::bump_epoch(root);
        }
        // Branch and path stay, so the next turn can recreate the checkout.
        Ok(Outcome::Removed {
            reason,
            bytes: inspection.bytes,
        })
    }

    /// `removeTaskFolder`. `passed` is unset when age, settling or deletion lets the folder go
    /// whatever its commits.
    async fn remove_task_folder(
        &self,
        candidate: &Candidate<'a>,
        folder: &TaskFolder,
        guarded: &[String],
        chain: &[&'a Value],
        passed: Option<PassedHead<'_>>,
        reason: String,
    ) -> Result<Outcome, Fault> {
        if let Some(kept) = self.blocked_since_check(candidate, guarded, chain).await? {
            return Ok(kept);
        }
        let _lease = lease::exclusive(&candidate.path).await;
        if let Some(kept) = self.blocked_since_check(candidate, guarded, chain).await? {
            return Ok(kept);
        }
        if self.settings_changed(candidate) {
            return Ok(keep("settings changed since check"));
        }
        let state = self.input.state;
        let engine = &state.orchestrator.engine;
        let inspection = FolderInspection {
            sweep: self,
            candidate,
            folder,
            passed,
            seen: Mutex::default(),
        };
        let fenced = crate::mcp::tools::access::is_fenced(&candidate.thread["linkOrigin"]);
        let removing = task_folders::Removing {
            forget: candidate.deleted,
            asker: &task_folders::Asker::linked(fenced),
            leftovers: false,
            delete_branch: None,
            keep_branch_in: HashSet::new(),
        };
        let removal = task_folders::remove(engine, folder, &removing, &inspection).await?;
        let seen = inspection
            .seen
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        for (path, _) in &removal.kept {
            if let Some(admin_dir) = seen.get(path).and_then(|seen| seen.admin_dir.as_ref()) {
                let mut entry = report_entry(candidate, "kept", "");
                entry["path"] = json!(path);
                leftovers::note(&state.config, admin_dir, &entry);
            }
        }
        if let Some(root) = &candidate.project_root {
            status_pr::bump_epoch(root);
        }
        Ok(Outcome::TaskFolder {
            reason,
            removal,
            bytes: seen
                .into_iter()
                .map(|(path, seen)| (path, seen.bytes))
                .collect(),
        })
    }

    async fn clean(
        &self,
        candidate: &Candidate<'a>,
        remotes: &mut Remotes,
    ) -> Result<Outcome, Fault> {
        let Sweep { input, limits, .. } = self;
        let now = input.now;
        let (thread, group, rules) = (candidate.thread, &candidate.group, &candidate.rules);
        let task_folder =
            task_folders::find(&input.state.orchestrator.engine, &candidate.path).await?;
        // Terminals, sessions and project folders anywhere in a task folder protect all of it.
        let guarded = match &task_folder {
            None => vec![candidate.path.clone(), candidate.key.clone()],
            Some(folder) => vec![folder.root.clone(), self.canonical(&folder.root)],
        };
        match std::path::Path::new(&guarded[0]).try_exists() {
            Ok(true) => {}
            Ok(false) => return Ok(Outcome::Gone),
            // A stored path under a regular file cannot exist.
            Err(error) if error.kind() == std::io::ErrorKind::NotADirectory => {
                return Ok(Outcome::Gone);
            }
            Err(error) => return Err(Fault::io(&error, "access", &guarded[0])),
        }
        if candidate.deleted && !rules.on_delete {
            return Ok(keep("no rules apply"));
        }
        let members = candidate.members();
        let elsewhere = self.elsewhere(candidate, &guarded, &self.live_keys);
        if elsewhere > 0 || (members.len() > 1 && rules::owner(&members).is_none()) {
            let threads = members.len() + elsewhere;
            return Ok(keep(format!("shared by {threads} threads")));
        }
        let Some(project_root) = &candidate.project_root else {
            return Ok(keep("project is unavailable"));
        };
        if !group
            .iter()
            .all(|member| rules::is_worktree_idle(member, now, *limits))
        {
            return Ok(wait_for_stop("thread is running or has pending work"));
        }
        if thread["branch"].is_null() && !candidate.scratch {
            return Ok(keep("thread has no branch"));
        }
        if group
            .iter()
            .any(|member| member["branch"] != thread["branch"])
        {
            return Ok(keep(
                "a subagent thread's branch differs from this worktree's branch",
            ));
        }
        if self.has_terminal(&guarded) {
            return Ok(wait_for_stop("open terminal"));
        }
        let ids: Vec<String> = members.iter().map(|member| id(member).to_owned()).collect();
        if self.settle_script_queued(&ids).await? {
            return Ok(wait_for_stop("settle script is queued"));
        }
        let chain = if candidate.deleted {
            Vec::new()
        } else {
            rules::settlement_chain(thread, &self.by_id, now, *limits)
        };
        let activity = group.iter().map(|member| rules::activity_at(member)).max();
        let since = |at: Option<i64>| now - at.max(activity).unwrap_or(i64::MAX);
        if group
            .iter()
            .chain(chain.iter().skip(1))
            .filter(|member| !member["settledAt"].is_null())
            .any(|member| since(ms(member, "updatedAt")) < SETTLE_SCRIPT_GRACE_MS)
        {
            return Ok(wait_for_stop("settled moments ago"));
        }
        let idle_for = since(None);
        let settled_for = chain.last().map(|settled| since(ms(settled, "settledAt")));
        let old = !candidate.deleted && rules.after_days.is_some_and(|d| idle_for > d * DAY_MS);
        let settled = settled_for
            .zip(rules.settled_after_days)
            .is_some_and(|(settled_for, days)| settled_for >= days * DAY_MS);
        let in_days = |time: i64| time.div_euclid(DAY_MS);
        // A worktree is unchanged before its first commit, so only finished threads qualify.
        let unchanged_applies =
            rules.unchanged && (!chain.is_empty() || !thread["archivedAt"].is_null());
        let due = if candidate.deleted {
            Some("thread was deleted".to_owned())
        } else if old {
            Some(format!("inactive for {}", format_days(in_days(idle_for))))
        } else {
            settled_for
                .filter(|_| settled)
                .map(|time| format!("settled for {}", format_days(in_days(time))))
        };
        let not_due = match (rules.after_days, rules.settled_after_days, settled_for) {
            (Some(days), ..) => {
                format!(
                    "inactive for {} of {}",
                    in_days(idle_for),
                    format_days(days)
                )
            }
            (None, Some(_), None) => "not settled".into(),
            (None, Some(days), Some(time)) => {
                format!("settled for {} of {}", in_days(time), format_days(days))
            }
            _ if rules.on_merge => "not merged".into(),
            _ if unchanged_applies => "has commits beyond the default branch".into(),
            _ if rules.unchanged => "not settled".into(),
            _ => "no rules apply".into(),
        };
        if candidate.scratch {
            // The merge and unchanged rules read Git, which a scratch folder does not have.
            let timed = rules.after_days.is_some() || rules.settled_after_days.is_some();
            return match due {
                Some(reason) => {
                    Box::pin(self.remove_scratch(candidate, &guarded, &chain, reason)).await
                }
                None if timed => Ok(keep(not_due)),
                None => Ok(keep("no rules apply")),
            };
        }
        // Only Git-based rules can make a not-yet-due worktree eligible, so skip Git otherwise.
        if due.is_none() && !unchanged_applies && !rules.on_merge {
            return Ok(keep(not_due));
        }
        if let Some(folder) = &task_folder {
            if let Some(reason) = due {
                let passed = None;
                return Box::pin(
                    self.remove_task_folder(candidate, folder, &guarded, &chain, passed, reason),
                )
                .await;
            }
            // The merge and unchanged rules read the thread's branch in the project checkout.
            if !folder.project_is_worktree {
                return Ok(keep(not_due));
            }
            // Only the task folder's root was checked above; its checkout may already be gone.
            if !exists(&candidate.path)? {
                return Ok(Outcome::Gone);
            }
        }
        if let Some(reason) = self.path_reason(&candidate.path)? {
            return Ok(keep(reason));
        }
        let roots: Vec<&str> = std::iter::once(project_root.as_str())
            .chain(
                self.projects
                    .iter()
                    .filter_map(|p| p["workspaceRoot"].as_str()),
            )
            .collect();
        if Self::contains_project(&[candidate.path.clone(), candidate.key.clone()], &roots) {
            return Ok(keep("contains a project checkout"));
        }
        let changed = inspect::branch_changed(&candidate.path, candidate.branch(), None).await?;
        // Only the merge rule can show that a detached commit on no branch survives removal.
        let detached = changed == Branch::Detached && due.is_none() && rules.on_merge;
        if changed != Branch::Same && !detached {
            // A deleted owner cannot follow, so its remaining subagents stay on its branch.
            if !candidate.deleted {
                self.follow_branch(&candidate.path).await;
            }
            return Ok(keep("repository or branch changed"));
        }
        let head = resolve_commit(&candidate.path, "HEAD").await?;
        let reason = match due {
            Some(reason) => reason,
            None => {
                let finished = Finished {
                    settled: !chain.is_empty(),
                    unchanged_applies,
                    not_due: &not_due,
                };
                let rules =
                    Box::pin(self.git_rules(candidate, remotes, &head, detached, finished)).await?;
                match rules {
                    Due::Yes(reason) => reason,
                    Due::No(_) if detached => {
                        self.follow_branch(&candidate.path).await;
                        return Ok(keep("repository or branch changed"));
                    }
                    Due::No(reason) => return Ok(keep(reason)),
                }
            }
        };
        let merged_head = detached.then_some(head.as_str());
        if let Some(folder) = &task_folder {
            let passed = Some(PassedHead {
                head: &head,
                merged: merged_head,
            });
            return Box::pin(
                self.remove_task_folder(candidate, folder, &guarded, &chain, passed, reason),
            )
            .await;
        }
        Box::pin(self.remove(candidate, &guarded, &chain, &head, merged_head, reason)).await
    }
}

/// The project checkout's commit the merge or unchanged rule passed.
#[derive(Clone, Copy)]
struct PassedHead<'a> {
    head: &'a str,
    /// Set when the commit is on no branch and a merged pull request holds it.
    merged: Option<&'a str>,
}

/// `unshippedReason`: the project checkout passed the rule at `head`; any other checkout's commits
/// must be on a remote or on its repository's own branch, or removing it loses them.
async fn unshipped(
    checkout: &Checkout,
    head: &str,
    is_project: bool,
) -> Result<Option<&'static str>, Fault> {
    let commit = resolve_commit(&checkout.worktree, "HEAD").await?;
    if is_project {
        return Ok((commit != head).then_some("commit changed since check"));
    }
    let pushed = driver::exec(
        "StorageCleanup.checkoutPushed",
        &checkout.worktree,
        &[
            "for-each-ref",
            "--count=1",
            "--format=%(refname)",
            "--contains",
            &commit,
            "refs/remotes",
        ],
        Opts::default(),
    )
    .await?;
    let operation = "StorageCleanup.checkoutMerged";
    let shipped = !pushed.stdout.trim().is_empty()
        || inspect::is_ancestor(operation, &checkout.repository, &commit, "HEAD").await?;
    Ok((!shipped).then_some("has commits that are not merged or pushed"))
}

#[derive(Default)]
struct Seen {
    bytes: Option<u64>,
    admin_dir: Option<String>,
}

struct FolderInspection<'s, 'a> {
    sweep: &'s Sweep<'a>,
    candidate: &'s Candidate<'a>,
    folder: &'s TaskFolder,
    passed: Option<PassedHead<'s>>,
    seen: Mutex<HashMap<String, Seen>>,
}

impl FolderInspection<'_, '_> {
    /// `inspectCheckout`: the checks a single worktree passes before removal, for one checkout of a
    /// task folder. `nested` are the checkouts inside it, which have checks of their own.
    async fn check(
        &self,
        checkout: &Checkout,
        phase: Phase,
        nested: &[String],
        bytes: &mut Option<u64>,
    ) -> Result<Verdict, Fault> {
        let stay = |reason: String| {
            Ok(Verdict {
                keep: Some(reason),
                force: false,
            })
        };
        let Self {
            sweep,
            candidate,
            passed,
            ..
        } = *self;
        let (worktree, rules) = (checkout.worktree.as_str(), &candidate.rules);
        let is_project = worktree == self.folder.project_path;
        if let Some(reason) = sweep.path_reason(worktree)? {
            return stay(reason.into());
        }
        let merged = passed
            .and_then(|passed| passed.merged)
            .filter(|_| is_project);
        if inspect::branch_changed(worktree, None, merged).await? != Branch::Same {
            return stay("repository or branch changed".into());
        }
        if let Some(changes) = inspect::local_changes(worktree, rules, nested).await? {
            return stay(changes);
        }
        if let Some(passed) = passed
            && let Some(reason) = unshipped(checkout, passed.head, is_project).await?
        {
            return stay(reason.into());
        }
        let skipped = match phase {
            Phase::Teardown => nested,
            Phase::Remove => &[],
        };
        let measured = measure_bounded(worktree, Repositories::Checkout, skipped).await;
        *bytes = measured.bytes;
        if let Some(reason) = measured.reason {
            return stay(reason.into());
        }
        // Measuring takes time, and what follows deletes ignored files under these rules.
        if sweep.settings_changed(candidate) {
            return stay("settings changed since check".into());
        }
        // Before anything is deleted: a submodule may be the reason this checkout stays whole.
        let force = match inspect::submodule_removal(worktree, rules).await {
            Submodules::Keep(reason) => return stay(reason),
            Submodules::Remove { force } => {
                force || inspect::nested_gitlinks_only(worktree, nested).await?
            }
        };
        if phase == Phase::Remove && rules.keep_when == KeepWhen::TrackedChanges && !force {
            inspect::clean_untracked(worktree).await?;
        }
        let keep = if force {
            inspect::local_changes(worktree, rules, nested).await?
        } else {
            None
        };
        Ok(Verdict { keep, force })
    }
}

impl task_folders::Inspect for FolderInspection<'_, '_> {
    async fn inspect(&self, checkout: &Checkout, phase: Phase) -> Verdict {
        let admin_dir = inspect::worktree_admin_dir(&checkout.worktree).await.ok();
        // Removed before the checkout holding them, which then sees their gitlinks gone.
        let nested: Vec<String> = self
            .folder
            .repositories()
            .iter()
            .filter(|other| inside(&checkout.worktree, &other.worktree))
            .map(|other| paths::relative(&checkout.worktree, &other.worktree))
            .collect();
        let mut bytes = None;
        let verdict = self
            .check(checkout, phase, &nested, &mut bytes)
            .await
            .unwrap_or_else(|error| Verdict {
                keep: Some(error.0),
                force: false,
            });
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        seen.insert(checkout.worktree.clone(), Seen { bytes, admin_dir });
        verdict
    }
}

/// What a thread's own state says to the rules that read Git.
struct Finished<'a> {
    settled: bool,
    unchanged_applies: bool,
    not_due: &'a str,
}

fn report_entry(candidate: &Candidate<'_>, outcome: &str, reason: &str) -> Value {
    let mut entry = entry("worktree", outcome, reason);
    entry["path"] = json!(candidate.path);
    entry["projectPath"] = json!(candidate.project_root);
    entry["threadId"] = candidate.thread["id"].clone();
    entry["threadTitle"] = candidate.thread["title"].clone();
    entry
}

/// Deleted threads that named a folder, each with its project's folder.
async fn read_deleted(state: &SharedState) -> Result<Vec<(Value, String)>, Fault> {
    let rows: Vec<(String, String)> = state
        .read(|connection| {
            connection
                .prepare(
                    "SELECT t.payload_json, p.workspace_root
                     FROM orchestration_v2_projection_threads t
                     JOIN projection_projects p ON p.project_id = t.project_id
                     WHERE t.deleted_at IS NOT NULL",
                )?
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect()
        })
        .await?;
    rows.into_iter()
        .map(|(payload, root)| {
            serde_json::from_str(&payload)
                .map(|thread| (thread, root))
                .map_err(|error| Fault(error.to_string()))
        })
        .collect()
}

/// `cleanWorktrees`: whether a deleted thread's worktree waits for a session to stop, and the
/// deleted threads' worktrees that were kept.
pub async fn clean(
    input: Input<'_>,
    sizes: &mut orphans::Sizes,
    entries: &mut Vec<Value>,
) -> Result<(bool, Vec<String>), Fault> {
    let Input {
        state,
        settings,
        now,
        manual,
    } = input;
    if !rules::any_policy(settings, Rules::enabled) {
        return Ok((false, Vec::new()));
    }
    let base = paths::resolve(&[&state.config.base_dir.to_string_lossy()]);
    let mut directories = known::managed_directories(&state.config);
    if is_worktree_dev_home(&base) {
        directories.truncate(1);
    }
    let roots: Vec<String> = directories
        .iter()
        .filter_map(|directory| real_path(directory).ok())
        .filter(|root| paths::dirname(root) != *root)
        .collect();
    let scratch_root = real_path(&paths::join(&[&base, "scratch"])).ok();
    let cache = Mutex::default();
    let key_of = |thread: &Value| {
        let path = thread["worktreePath"].as_str()?;
        Some(canonical(&cache, path))
    };
    let in_scratch = |key: &str| {
        scratch_root
            .as_ref()
            .is_some_and(|root| paths::dirname(key) == *root)
    };
    // A deleted thread without a branch owns only a scratch folder; any other path is not its own.
    let deleted: Vec<(Value, String, String)> = read_deleted(state)
        .await?
        .into_iter()
        .filter_map(|(thread, root)| {
            let key = key_of(&thread)?;
            (!thread["branch"].is_null() || in_scratch(&key)).then_some((thread, root, key))
        })
        .collect();
    let (projects, threads) = state
        .read(|connection| {
            let mut threads = shell::read_thread_shells(connection, Location::Active)?;
            threads.extend(shell::read_thread_shells(connection, Location::Archive)?);
            Ok((shell::read_project_shells(connection)?, threads))
        })
        .await?;
    // Threads by the folder they share, in the order the folders were first named.
    let mut groups: Vec<(String, Vec<&Value>)> = Vec::new();
    let mut live_keys = Vec::new();
    let mut positions: HashMap<String, usize> = HashMap::new();
    for thread in &threads {
        let Some(key) = key_of(thread) else { continue };
        live_keys.push(key.clone());
        let position = *positions.entry(key.clone()).or_insert_with(|| {
            groups.push((key, Vec::new()));
            groups.len() - 1
        });
        groups[position].1.push(thread);
    }
    let candidate = |thread, key: String, root: Option<&str>, group| {
        let thread: &Value = thread;
        let project_id = thread["projectId"].as_str();
        let project_root = root.map(str::to_owned).or_else(|| {
            projects
                .iter()
                .find(|project| project["id"].as_str() == project_id)
                .and_then(|project| project["workspaceRoot"].as_str())
                .map(str::to_owned)
        });
        Candidate {
            thread,
            deleted: root.is_some(),
            path: paths::resolve(&[thread["worktreePath"].as_str().unwrap_or_default()]),
            scratch: thread["branch"].is_null() && in_scratch(&key),
            key,
            group,
            rules: Rules::resolve(settings, project_id),
            project_root,
        }
    };
    let mut candidates: Vec<Candidate<'_>> = groups
        .into_iter()
        .map(|(key, group)| {
            // A deleted thread still owns the worktree its remaining subagents share, but only
            // deletion cleanup acts on it; otherwise the live rules apply.
            let owner = deleted.iter().find(|(thread, _, deleted_key)| {
                let mut members = vec![thread];
                members.extend(&group);
                *deleted_key == key
                    && Rules::resolve(settings, thread["projectId"].as_str()).on_delete
                    && rules::owner(&members).is_some_and(|owner| std::ptr::eq(owner, thread))
            });
            match owner {
                Some((thread, root, _)) => candidate(thread, key, Some(root.as_str()), group),
                None => {
                    let owner = rules::owner(&group).unwrap_or(group[0]);
                    candidate(owner, key, None, group)
                }
            }
        })
        .collect();
    candidates.extend(
        deleted
            .iter()
            .filter(|(_, _, key)| !positions.contains_key(key))
            .map(|(thread, root, key)| {
                candidate(thread, key.clone(), Some(root.as_str()), Vec::new())
            }),
    );
    let sweep = Sweep {
        input,
        limits: Limits::read(settings),
        roots,
        scratch_root,
        canonical: cache,
        projects: &projects,
        by_id: threads.iter().map(|thread| (id(thread), thread)).collect(),
        live_keys,
    };
    let mut remotes = Remotes::default();
    let (mut waiting, mut kept) = (false, Vec::new());
    for candidate in candidates.iter().filter(|c| c.rules.enabled()) {
        let deletion = candidate.deleted && candidate.rules.on_delete;
        let outcome = Box::pin(sweep.clean(candidate, &mut remotes)).await;
        match outcome {
            Ok(Outcome::Gone) => {}
            Ok(Outcome::Keep { reason, clears }) => {
                waiting |= deletion && clears;
                if deletion {
                    kept.push(candidate.path.clone());
                }
                entries.push(report_entry(candidate, "kept", &sentence(&reason)));
            }
            Ok(Outcome::Removed { reason, bytes }) => {
                let mut entry = report_entry(candidate, "removed", &sentence(&reason));
                entry["bytes"] = json!(bytes);
                entries.push(entry);
            }
            Ok(Outcome::TaskFolder {
                reason,
                removal,
                bytes,
            }) => {
                if deletion && !removal.kept.is_empty() {
                    kept.push(candidate.path.clone());
                }
                for path in &removal.removed {
                    let mut entry = report_entry(candidate, "removed", &sentence(&reason));
                    entry["path"] = json!(path);
                    entry["bytes"] = json!(bytes.get(path).copied().flatten());
                    entries.push(entry);
                }
                for (path, reason) in &removal.kept {
                    let mut entry = report_entry(candidate, "kept", &sentence(reason));
                    entry["path"] = json!(path);
                    entries.push(entry);
                }
            }
            Err(error) => {
                eprintln!(
                    "storage cleanup failed for the worktree of {}: {}",
                    id(candidate.thread),
                    error.0
                );
                if deletion {
                    kept.push(candidate.path.clone());
                }
                entries.push(report_entry(candidate, "failed", &error.0));
            }
        }
    }
    orphans::report(
        state,
        &sweep.roots,
        sweep.scratch_root.as_deref(),
        now,
        manual,
        sizes,
        entries,
    )
    .await?;
    Ok((waiting, kept))
}
