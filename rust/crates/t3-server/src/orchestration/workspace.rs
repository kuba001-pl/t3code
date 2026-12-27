//! A launched run's workspace preparation (`ThreadLaunchService.prepareInBackground`): a new
//! worktree with its branch (fetched base, temporary name renamed from the first message), or
//! the project folder / an existing worktree; then the setup script, and the run's release.
//! Progress reaches clients as `prepared-run.progress` items and `subscribeWorktreeSetup`
//! snapshots; a failure fails the run and removes what it created.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension};
use serde_json::{Map, Value, json};
use tokio::sync::Notify;

use super::engine::{CommitError, OwnedCommand, Plan, Refusal};
use super::runtime::Orchestrator;
use super::sink::{Event, read_payload};
use super::{branch_name, commands, ids, mutations, parse_payload, setup_script, str_field};
use crate::vcs::{checkpoints, driver, refs, worktree as git};
use crate::workspace::task_folder_create::{self, Plan as FolderPlan, Request, Start};
use crate::workspace::task_folders::{Asker, ProjectCommands, TaskFolder};
use crate::workspace::worktree_setup::{self, Setup};

/// The agent waits for its branch name; a rate-limited provider would hold it for minutes.
const BRANCH_NAME_TIMEOUT: Duration = Duration::from_secs(20);
const CANCEL_POLL: Duration = Duration::from_millis(250);
const FAILURE_MESSAGE_MAX: usize = 4_096;

/// Why a preparation stopped: a step's failure (`ThreadLaunchError.operation` and its cause's
/// message), or a cancel.
#[derive(Debug)]
enum Failure {
    Step(&'static str, String),
    Cancelled,
}

impl Failure {
    /// `failureDetail`.
    fn detail(&self) -> String {
        match self {
            Self::Step(operation, detail) => format!(
                "Workspace preparation failed during {}: {detail}",
                operation.replace('-', " ")
            ),
            Self::Cancelled => "Workspace preparation failed: Worktree setup cancelled.".into(),
        }
    }
}

fn step<E: std::fmt::Display>(operation: &'static str) -> impl FnOnce(E) -> Failure {
    move |error| Failure::Step(operation, error.to_string())
}

fn git_step(operation: &'static str) -> impl FnOnce(driver::GitCommandError) -> Failure {
    move |error| Failure::Step(operation, error.message())
}

/// Stops a preparation between steps: `worktreeSetup.cancel`, or the run being stopped.
#[derive(Default)]
struct Cancel {
    flag: AtomicBool,
    notify: Notify,
}

impl Cancel {
    fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    fn check(&self) -> Result<(), Failure> {
        if self.flag.load(Ordering::SeqCst) {
            Err(Failure::Cancelled)
        } else {
            Ok(())
        }
    }

    async fn cancelled(&self) {
        loop {
            let notified = self.notify.notified();
            if self.flag.load(Ordering::SeqCst) {
                return;
            }
            notified.await;
        }
    }
}

/// What preparation reads once: the run, its message, the thread's project.
struct Inputs {
    thread_id: String,
    command_id: String,
    /// None for a launch without a first message, which prepares a worktree for the thread.
    run_id: Option<String>,
    project_id: String,
    project_title: String,
    root: String,
    strategy: Value,
    message: Option<(String, Vec<Value>)>,
    /// Whose request the project's own code runs for (`projectCommandsFor`).
    asker: Asker,
    /// The base ref of a worktree a retry reuses (`reusedWorktree`).
    reused_base: Option<String>,
    /// `holdWorkspace`, released with the workspace.
    hold: Mutex<Option<worktree_setup::WorkspaceHold>>,
}

impl Inputs {
    fn release_workspace(&self) {
        self.hold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }
}

/// `projectCommandsFor`: an agent has the project's code run only from a thread in Full access,
/// the one it asked from or, when it named none, the one being prepared.
fn asker(thread_id: &str, thread: &Value, message: Option<&Value>) -> Asker {
    let created_by = message.map_or(&thread["createdBy"], |message| &message["createdBy"]);
    if created_by != "agent" {
        return Asker::linked(crate::mcp::tools::access::is_fenced(&thread["linkOrigin"]));
    }
    let sender = message.and_then(|message| str_field(message, "senderThreadId"));
    Asker::Agent {
        thread: sender.unwrap_or(thread_id).to_owned(),
        owner: thread_id.to_owned(),
    }
}

fn project_of(connection: &Connection, project_id: &str) -> Result<(String, String), Refusal> {
    let project: Option<(String, String)> = connection
        .query_row(
            "SELECT workspace_root, title FROM projection_projects
             WHERE project_id = ?1 AND deleted_at IS NULL",
            [project_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|error| Refusal(error.to_string()))?;
    project.ok_or_else(|| Refusal("Project no longer exists.".into()))
}

/// A launch without a first message: the thread and the strategy it asked for.
fn read_runless_inputs(
    connection: &Connection,
    thread_id: &str,
    command_id: &str,
    strategy: Value,
) -> Result<Option<Inputs>, Refusal> {
    let Some(thread) = read_payload(
        connection,
        "orchestration_v2_projection_threads",
        "thread_id",
        thread_id,
    )
    .map_err(|error| Refusal(error.to_string()))?
    else {
        return Ok(None);
    };
    let project_id = str_field(&thread, "projectId")
        .unwrap_or_default()
        .to_owned();
    let (root, project_title) = project_of(connection, &project_id)?;
    Ok(Some(Inputs {
        thread_id: thread_id.to_owned(),
        command_id: command_id.to_owned(),
        run_id: None,
        project_id,
        project_title,
        root,
        strategy,
        asker: asker(thread_id, &thread, None),
        message: None,
        reused_base: None,
        hold: Mutex::new(None),
    }))
}

fn read_inputs(
    connection: &Connection,
    thread_id: &str,
    command_id: &str,
) -> Result<Option<Inputs>, Refusal> {
    let sql = |error: rusqlite::Error| Refusal(error.to_string());
    let Some(thread) = read_payload(
        connection,
        "orchestration_v2_projection_threads",
        "thread_id",
        thread_id,
    )
    .map_err(sql)?
    else {
        return Ok(None);
    };
    let run: Option<String> = connection
        .query_row(
            "SELECT payload_json FROM orchestration_v2_projection_runs
             WHERE thread_id = ?1 AND status = 'preparing' ORDER BY ordinal LIMIT 1",
            [thread_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql)?;
    let Some(run) = run
        .map(|text| parse_payload(&text).map_err(sql))
        .transpose()?
    else {
        return Ok(None);
    };
    let project_id = str_field(&thread, "projectId")
        .unwrap_or_default()
        .to_owned();
    let (root, project_title) = project_of(connection, &project_id)?;
    let message = read_payload(
        connection,
        "orchestration_v2_projection_messages",
        "message_id",
        str_field(&run, "userMessageId").unwrap_or_default(),
    )
    .map_err(sql)?;
    let asker = asker(thread_id, &thread, message.as_ref());
    let message = message.map(|message| {
        (
            str_field(&message, "text").unwrap_or_default().to_owned(),
            message["attachments"]
                .as_array()
                .cloned()
                .unwrap_or_default(),
        )
    });
    let mut strategy = run
        .get("workspacePreparation")
        .cloned()
        .unwrap_or_else(|| json!({"type": "root"}));
    // `scheduleRunPreparation`: a retried worktree run whose worktree is bound keeps it.
    let mut reused_base = None;
    if strategy["type"] == "worktree"
        && let (Some(path), Some(branch)) = (
            str_field(&thread, "worktreePath"),
            str_field(&thread, "branch"),
        )
    {
        reused_base = Some(
            str_field(&strategy, "baseRef")
                .unwrap_or_default()
                .to_owned(),
        );
        strategy = json!({"type": "existing_worktree", "worktreePath": path, "branch": branch});
    }
    Ok(Some(Inputs {
        thread_id: thread_id.to_owned(),
        command_id: command_id.to_owned(),
        run_id: Some(str_field(&run, "id").unwrap_or_default().to_owned()),
        project_id,
        project_title,
        root,
        strategy,
        asker,
        reused_base,
        message,
        hold: Mutex::new(None),
    }))
}

/// `resolveProjectSettings(...).settings[key]`: the project's override, else the server's.
pub(crate) fn project_setting(
    settings: &Map<String, Value>,
    project_id: &str,
    key: &str,
) -> Option<Value> {
    settings
        .get("projectSettingsOverrides")
        .and_then(|overrides| overrides.get(project_id))
        .and_then(|project| project.get(key))
        .filter(|value| !value.is_null())
        .or_else(|| settings.get(key))
        .cloned()
}

fn project_text(
    settings: &Map<String, Value>,
    project_id: &str,
    key: &str,
    default: &str,
) -> String {
    project_setting(settings, project_id, key)
        .and_then(|value| value.as_str().map(|text| text.trim().to_owned()))
        .unwrap_or_else(|| default.to_owned())
}

/// The launch's worktree setup stages, fed by the worktree's creation (`CreateWorktreeProgress`).
struct SetupProgress {
    setup: Setup,
    reported_at: Mutex<Option<std::time::Instant>>,
}

/// `parseGitCloneProgressLine` recognizing a line, which is all the submodule stage needs.
fn is_clone_progress_line(line: &str) -> bool {
    let trimmed = line.trim();
    [
        "remote: Enumerating objects",
        "remote: Counting objects",
        "remote: Compressing objects",
        "Receiving objects",
        "Resolving deltas",
        "Updating files",
        "Checking out files",
        "Filtering content",
    ]
    .iter()
    .any(|prefix| trimmed.starts_with(prefix))
}

impl crate::vcs::worktree_create::Progress for SetupProgress {
    fn checkout(&self, percent: i64) {
        self.setup.stage("checkout", Some(percent), None);
    }

    fn submodules_started(&self) {
        self.setup.stage_status("checkout", "done", None);
        self.setup.stage_status("submodules", "running", None);
    }

    fn submodules_disabled(&self, source: &str) {
        let detail = format!("disabled in {source}");
        self.setup
            .stage_status("submodules", "skipped", Some(Some(&detail)));
    }

    fn submodule_line(&self, line: &str) {
        // Paths may contain quotes; git closes the path with "': ".
        static PATH: LazyLock<regex::Regex> =
            LazyLock::new(|| regex::Regex::new(r"^\s*Submodule path '(.+)': ").expect("valid"));
        if let Some(found) = PATH.captures(line) {
            self.setup.stage("submodules", None, Some(&found[1]));
            return;
        }
        if !is_clone_progress_line(line) {
            return;
        }
        // Git redraws on every percent; hold the websocket to one update a second.
        let mut reported = self
            .reported_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if reported.is_some_and(|at| at.elapsed() < Duration::from_secs(1)) {
            return;
        }
        *reported = Some(std::time::Instant::now());
        let detail = line.split_whitespace().collect::<Vec<_>>().join(" ");
        self.setup.stage("submodules", None, Some(&detail));
    }

    fn submodules_finished(&self, ok: bool, detail: Option<&str>) {
        if ok {
            self.setup.stage_status("submodules", "done", None);
        } else {
            let detail = detail.unwrap_or("submodule checkout failed");
            self.setup
                .stage_status("submodules", "warning", Some(Some(detail)));
        }
    }
}

/// What a failed or cancelled preparation must undo.
#[derive(Default)]
struct Created {
    worktree_path: Option<String>,
    branch: Option<String>,
    /// The root of the task folder the worktree belongs to.
    task_folder: Option<String>,
    rename: Option<tokio::task::JoinHandle<()>>,
    /// A rename ran, so the checkout may be on a branch of another name.
    renamed: bool,
    recorded: bool,
    released: bool,
}

/// `reservePreparation`: launches being prepared, so a retry does not prepare twice.
fn reserve(command_id: &str) -> Option<impl Drop> {
    static PREPARING: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);
    struct Reservation(String);
    impl Drop for Reservation {
        fn drop(&mut self) {
            PREPARING
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&self.0);
        }
    }
    PREPARING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(command_id.to_owned())
        .then(|| Reservation(command_id.to_owned()))
}

impl Orchestrator {
    /// Prepares the launched run's workspace and releases it, or fails it
    /// (`schedulePreparation` + `prepareInBackground`).
    pub async fn prepare_workspace(self: &Arc<Self>, thread_id: &str, command_id: &str) {
        let Some(_reservation) = reserve(command_id) else {
            return;
        };
        let read = {
            let (thread, command) = (thread_id.to_owned(), command_id.to_owned());
            self.engine
                .read(move |connection| {
                    Ok(read_inputs(connection, &thread, &command).map_err(|refusal| refusal.0))
                })
                .await
        };
        let inputs = match read {
            Ok(Ok(Some(inputs))) => inputs,
            Ok(Ok(None)) => return,
            Ok(Err(detail)) => {
                eprintln!("launch {command_id}: {detail}");
                return;
            }
            Err(error) => {
                eprintln!("launch {command_id}: {error}");
                return;
            }
        };
        self.run_preparation(inputs).await;
    }

    /// A launch without a first message prepares its new worktree with no run to queue behind:
    /// a message sent meanwhile waits for it (`holdWorkspace`), and a failure stays with the
    /// thread instead of failing a run.
    pub async fn prepare_runless_workspace(
        self: &Arc<Self>,
        thread_id: &str,
        command_id: &str,
        reservation: &str,
        strategy: Value,
        hold: worktree_setup::WorkspaceHold,
    ) {
        let Some(_reservation) = reserve(reservation) else {
            return;
        };
        let read = {
            let (thread, command) = (thread_id.to_owned(), command_id.to_owned());
            self.engine
                .read(move |connection| {
                    Ok(read_runless_inputs(connection, &thread, &command, strategy)
                        .map_err(|refusal| refusal.0))
                })
                .await
        };
        let inputs = match read {
            Ok(Ok(Some(inputs))) => inputs,
            Ok(Ok(None)) => return,
            Ok(Err(detail)) => {
                eprintln!("launch {command_id}: {detail}");
                return;
            }
            Err(error) => {
                eprintln!("launch {command_id}: {error}");
                return;
            }
        };
        *inputs
            .hold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(hold);
        self.run_preparation(inputs).await;
    }

    async fn run_preparation(self: &Arc<Self>, inputs: Inputs) {
        let thread_id = inputs.thread_id.as_str();
        let tracked =
            str_field(&inputs.strategy, "type") == Some("worktree") || inputs.reused_base.is_some();
        let cancel = Arc::new(Cancel::default());
        let setup = tracked.then(|| {
            let hook_cancel = cancel.clone();
            let (base_ref, stages): (Option<&str>, &[&str]) = match &inputs.reused_base {
                Some(base) => (Some(base), &["setup-script", "agent"]),
                None => (
                    str_field(&inputs.strategy, "baseRef"),
                    &["fetch", "checkout", "submodules", "setup-script", "agent"],
                ),
            };
            Setup::begin(
                thread_id,
                str_field(&inputs.strategy, "branch"),
                base_ref,
                stages,
                Box::new(move || hook_cancel.cancel()),
            )
        });
        let watcher = inputs
            .run_id
            .clone()
            .filter(|_| tracked)
            .map(|run_id| self.watch_run_stop(run_id, cancel.clone()));
        let mut created = Created::default();
        let outcome = self
            .prepare(&inputs, &cancel, setup.clone(), &mut created)
            .await;
        if let Some(watcher) = watcher {
            watcher.abort();
        }
        let Err(failure) = outcome else {
            inputs.release_workspace();
            return;
        };
        let cancelled = matches!(failure, Failure::Cancelled);
        let detail = failure.detail();
        if let Some(setup) = setup.as_ref() {
            setup.finish(
                if cancelled { "cancelled" } else { "failed" },
                (!cancelled).then_some(detail.as_str()),
            );
        }
        if tracked
            && let Some(path) = created.worktree_path.clone()
            && ((cancelled && !created.released) || !created.recorded)
        {
            if let Some(rename) = created.rename.take() {
                rename.abort();
                let _ = rename.await;
            }
            if created.renamed
                && let Ok(Some(branch)) = driver::current_branch(&path).await
            {
                created.branch = Some(branch);
            }
            self.remove_abandoned(&inputs, &path, &created).await;
        }
        if inputs.run_id.is_none() {
            // No run carries this failure, so the next message must not start in the checkout.
            if !cancelled {
                worktree_setup::fail_workspace(thread_id, &detail);
            }
            inputs.release_workspace();
            eprintln!(
                "launch {}: thread workspace preparation failed: {detail}",
                inputs.command_id
            );
            return;
        }
        if created.released {
            return;
        }
        self.fail_prepared_run(&inputs, &detail).await;
    }

    /// Cancels the preparation once its run is stopped (`raceFirst` with the run's
    /// `interrupted`/`cancelled` update).
    fn watch_run_stop(
        self: &Arc<Self>,
        run_id: String,
        cancel: Arc<Cancel>,
    ) -> tokio::task::JoinHandle<()> {
        let orchestrator = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(CANCEL_POLL).await;
                let id = run_id.clone();
                let status = orchestrator
                    .engine
                    .read(move |connection| {
                        connection
                            .query_row(
                                "SELECT status FROM orchestration_v2_projection_runs WHERE run_id = ?1",
                                [&id],
                                |row| row.get::<_, String>(0),
                            )
                            .optional()
                    })
                    .await;
                if let Ok(Some(status)) = status
                    && matches!(status.as_str(), "interrupted" | "cancelled")
                {
                    cancel.cancel();
                    return;
                }
            }
        })
    }

    async fn thread_command(
        &self,
        command_id: String,
        command_type: &str,
        thread_id: &str,
        decide: impl FnOnce(&Connection) -> Result<Plan, Refusal> + Send + 'static,
    ) -> Result<i64, CommitError> {
        self.engine
            .command(
                OwnedCommand {
                    command_id,
                    command_type: command_type.into(),
                    thread_id: thread_id.to_owned(),
                },
                decide,
            )
            .await
    }

    /// `thread.metadata.update` as the orchestrator decides a client's.
    async fn metadata_update(&self, thread_id: &str, payload: Value) -> Result<i64, CommitError> {
        let settings = crate::server_config::read_settings(&self.engine.config.settings_path());
        let owned_thread = thread_id.to_owned();
        let command_id = str_field(&payload, "commandId")
            .unwrap_or_default()
            .to_owned();
        self.thread_command(
            command_id,
            "thread.metadata.update",
            thread_id,
            move |connection| {
                let cmd = mutations::Cmd::new(&payload, &owned_thread);
                let plan = mutations::decide_thread_mutation(
                    connection,
                    &cmd,
                    &settings,
                    &crate::time::now_iso(),
                )?;
                if plan.events.is_empty() {
                    return Err(Refusal(mutations::NO_EVENTS.into()));
                }
                Ok(plan)
            },
        )
        .await
    }

    async fn progress(&self, inputs: &Inputs, phase: &'static str) -> Result<(), Failure> {
        let Some(run) = inputs.run_id.clone() else {
            return Ok(());
        };
        let thread = inputs.thread_id.clone();
        self.thread_command(
            format!("{}:progress:{phase}", inputs.command_id),
            "prepared-run.progress",
            &inputs.thread_id,
            move |connection| commands::decide_prepared_progress(connection, &thread, &run, phase),
        )
        .await
        .map(|_| ())
        .map_err(step("update-thread"))
    }

    async fn prepare(
        self: &Arc<Self>,
        inputs: &Inputs,
        cancel: &Arc<Cancel>,
        setup: Option<Setup>,
        created: &mut Created,
    ) -> Result<(), Failure> {
        let settings = crate::server_config::read_settings(&self.engine.config.settings_path());
        let strategy = &inputs.strategy;
        let kind = str_field(strategy, "type").unwrap_or("root");
        let requested_branch = str_field(strategy, "branch").map(str::to_owned);
        let naming_mode = project_text(&settings, &inputs.project_id, "branchNamingMode", "static");
        let naming_prefix = project_text(&settings, &inputs.project_id, "branchNamePrefix", "t3");
        let generated_temporary = kind == "worktree" && requested_branch.is_none();
        let mut branch: Option<String> = if generated_temporary {
            let uuid = ids::uuid().replace('-', "");
            let temporary = branch_name::temporary(&uuid);
            Some(if naming_mode == "static" {
                let token: String = temporary
                    .chars()
                    .rev()
                    .take(8)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                branch_name::format_generated(&token, "static", &naming_prefix)
            } else {
                temporary
            })
        } else if kind == "root" && requested_branch.is_none() {
            commands::git_branch(&inputs.root)
        } else {
            requested_branch.clone()
        };
        let mut worktree_path = (kind == "existing_worktree")
            .then(|| str_field(strategy, "worktreePath").map(str::to_owned))
            .flatten();
        // The agent waits for this model call; start it now so it overlaps fetch and checkout.
        let mut branch_name_task = match (&inputs.message, &branch) {
            (Some((text, attachments)), Some(current))
                if inputs.reused_base.is_none()
                    && (kind == "worktree" || worktree_path.is_some())
                    && (generated_temporary || branch_name::is_temporary(current)) =>
            {
                Some(self.generate_branch_name(
                    inputs,
                    &settings,
                    worktree_path.as_deref().unwrap_or(&inputs.root),
                    text,
                    attachments,
                ))
            }
            _ => None,
        };
        if kind == "worktree" {
            let folder_plan = self
                .plan_task_folder(&inputs.project_id, strategy)
                .await
                .map_err(|error| Failure::Step("provision-worktree", error.detail))?;
            // A plain project folder has no branch of its own to fetch or start from.
            let project_is_repository = folder_plan
                .as_ref()
                .is_none_or(|plan| plan.project_is_repository);
            let base_ref = str_field(strategy, "baseRef")
                .unwrap_or_default()
                .to_owned();
            let start_from_origin = strategy["startFromOrigin"] == json!(true);
            self.progress(inputs, "worktree").await?;
            cancel.check()?;
            let mut start_ref = base_ref.clone();
            let mut base_ref_name = base_ref.clone();
            let remote = if start_from_origin && project_is_repository {
                git::resolve_worktree_base_remote(&inputs.root, &base_ref)
                    .await
                    .map_err(git_step("provision-worktree"))?
            } else {
                None
            };
            if let Some(setup) = setup.as_ref() {
                setup.stage_status(
                    "fetch",
                    if remote.is_some() {
                        "running"
                    } else {
                        "skipped"
                    },
                    None,
                );
            }
            let mut fetched = false;
            if let Some(remote) = &remote {
                if let Some(base) = git::fetch_worktree_base_commit(&inputs.root, remote)
                    .await
                    .map_err(git_step("provision-worktree"))?
                {
                    start_ref = base.commit_sha;
                    base_ref_name = format!("refs/remotes/{}", base.remote_ref_name);
                    fetched = true;
                }
                if let Some(setup) = setup.as_ref() {
                    setup.stage_status("fetch", "done", None);
                }
            }
            cancel.check()?;
            // `:/text` bases are commit searches, not refs.
            let resolves = !project_is_repository
                || fetched
                || start_ref.starts_with(':')
                || git::has_commit(
                    &inputs.root,
                    if start_ref == "-" {
                        "@{-1}"
                    } else {
                        &start_ref
                    },
                )
                .await
                .map_err(git_step("provision-worktree"))?;
            if !resolves {
                let remote_name = match &remote {
                    Some(remote) => Some(remote.remote_name.clone()),
                    None => git::resolve_primary_remote_name(&inputs.root).await.ok(),
                };
                if let Some((fallback_start, fallback_name)) =
                    fallback_base(&inputs.root, remote_name.as_deref()).await
                {
                    start_ref = fallback_start;
                    base_ref_name = fallback_name.clone();
                    if let Some(setup) = setup.as_ref() {
                        setup.update(|snapshot| snapshot["baseRef"] = json!(fallback_name));
                    }
                }
            }
            if let Some(current) = branch.clone()
                && project_is_repository
                && (generated_temporary || branch_name::is_temporary(&current))
            {
                let parts: Vec<&str> = current.split('/').collect();
                for depth in 1..parts.len() {
                    let parent = format!("refs/heads/{}", parts[..depth].join("/"));
                    if git::has_commit(&inputs.root, &parent)
                        .await
                        .map_err(git_step("provision-worktree"))?
                    {
                        branch = Some(if generated_temporary {
                            current.replace('/', "-")
                        } else {
                            branch_name::flatten_temporary(&current)
                        });
                        break;
                    }
                }
            }
            if let Some(setup) = setup.as_ref() {
                setup.stage_status("checkout", "running", None);
            }
            cancel.check()?;
            let new_branch = branch.clone().unwrap_or_default();
            let progress = setup.as_ref().map(|setup| {
                Arc::new(SetupProgress {
                    setup: setup.clone(),
                    reported_at: Mutex::new(None),
                }) as Arc<dyn crate::vcs::worktree_create::Progress>
            });
            let start = Start {
                ref_name: start_ref,
                base_ref_name,
            };
            let mut left_out = None;
            let (path, ref_name) = match &folder_plan {
                None => {
                    self.single_worktree(inputs, &settings, &base_ref, start, &new_branch, progress)
                        .await?
                }
                Some(plan) => {
                    let watcher = FolderWatcher {
                        setup: setup.as_ref(),
                        cancel,
                        claimed: Mutex::default(),
                    };
                    let request = Request {
                        plan,
                        branch: &new_branch,
                        project_start: start,
                        base_branch: Some(&base_ref),
                        start_from_origin,
                        asker: &inputs.asker,
                        progress,
                    };
                    let made = task_folder_create::create(&self.engine, request, &watcher).await;
                    let claimed = watcher
                        .claimed
                        .into_inner()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some((root, path, branch)) = claimed {
                        created.task_folder = Some(root);
                        created.worktree_path = Some(path);
                        created.branch = Some(branch);
                    }
                    cancel.check()?;
                    let made =
                        made.map_err(|error| Failure::Step("provision-worktree", error.detail))?;
                    left_out = task_folder_create::left_out_detail(&made.left_out);
                    (made.folder.project_path, made.branch)
                }
            };
            created.worktree_path = Some(path.clone());
            created.branch = Some(ref_name.clone());
            worktree_path = Some(path.clone());
            branch = Some(ref_name.clone());
            if let Some(setup) = setup.as_ref() {
                setup.update(|snapshot| {
                    snapshot["worktreePath"] = json!(path);
                    snapshot["branch"] = json!(ref_name);
                    for stage in snapshot["stages"].as_array_mut().into_iter().flatten() {
                        if stage["id"] == "submodules" && stage["status"] == "pending" {
                            stage["status"] = json!("skipped");
                            stage["detail"] = json!("none");
                        }
                    }
                });
                match &left_out {
                    None => setup.stage_status("checkout", "done", None),
                    Some(detail) => {
                        setup.stage_status("checkout", "warning", Some(Some(detail)));
                    }
                }
            }
        }
        // An existing worktree launched without a branch records its checkout's, kept out of
        // `branch` so a checkout on a temporary branch is not renamed.
        let recorded_branch = match (&branch, &worktree_path) {
            (Some(branch), _) => Some(branch.clone()),
            (None, Some(path)) => commands::git_branch(path),
            (None, None) => None,
        };
        // A reused worktree is not rewritten; that could undo the original branch rename.
        if inputs.reused_base.is_some() {
            created.recorded = true;
        } else if inputs.run_id.is_none() {
            let update = json!({
                "type": "thread.metadata.update",
                "commandId": format!("{}:workspace", inputs.command_id),
                "threadId": inputs.thread_id,
                "branch": recorded_branch,
                "worktreePath": worktree_path,
            });
            self.metadata_update(&inputs.thread_id, update)
                .await
                .map_err(step("update-thread"))?;
            created.recorded = true;
        } else {
            let thread = inputs.thread_id.clone();
            let (recorded, path) = (json!(recorded_branch), json!(worktree_path));
            self.thread_command(
                format!("{}:workspace", inputs.command_id),
                "thread.metadata.update",
                &inputs.thread_id,
                move |connection| {
                    commands::decide_workspace_ready(connection, &thread, recorded, path)
                },
            )
            .await
            .map_err(step("update-thread"))?;
            created.recorded = true;
        }
        created.rename = match (branch_name_task.take(), &worktree_path, &branch) {
            (Some(task), Some(path), Some(old)) => Some(self.rename_in_background(
                inputs,
                task,
                path.clone(),
                created.task_folder.clone(),
                old.clone(),
            )),
            (Some(task), ..) => {
                task.abort();
                None
            }
            _ => None,
        };
        created.renamed = created.rename.is_some();
        if worktree_path.is_some() {
            self.progress(inputs, "setup").await?;
        }
        if let Some(setup) = setup.as_ref() {
            setup.stage_status("setup-script", "running", None);
        }
        let script = match &worktree_path {
            Some(path) if inputs.asker.now(&self.engine).await == ProjectCommands::Permitted => {
                self.run_setup_script(inputs, &settings, path, setup.as_ref())
                    .await?
            }
            _ => None,
        };
        let mut async_script = None;
        match script {
            None => {
                if let Some(setup) = setup.as_ref() {
                    setup.stage_status("setup-script", "skipped", None);
                }
            }
            Some(mut started) if started.run_async => {
                // Record the result when the script ends, not after the agent starts.
                let setup = setup.clone();
                async_script = Some(tokio::spawn(async move {
                    let _ = started.await_completion(setup.as_ref()).await;
                }));
            }
            Some(mut started) => {
                let completion = started.await_completion(setup.as_ref());
                tokio::select! {
                    result = completion => result.map_err(|detail| Failure::Step("run-setup-script", detail))?,
                    () = cancel.cancelled() => {
                        crate::terminal::manager::get()
                            .close(&json!({"threadId": inputs.thread_id, "terminalId": started.terminal_id, "deleteHistory": true}))
                            .await;
                        return Err(Failure::Cancelled);
                    }
                }
            }
        }
        // The agent must start on the branch name the thread will show.
        if let Some(rename) = created.rename.as_mut() {
            tokio::select! {
                _ = rename => created.rename = None,
                () = cancel.cancelled() => {}
            }
        }
        cancel.check()?;
        worktree_setup::mark_uncancellable(&inputs.thread_id);
        if let Some(setup) = setup.as_ref() {
            setup.stage_status("agent", "running", None);
        }
        if inputs.run_id.is_some() {
            let settings_for_release = settings.clone();
            let (thread, release_id) = (
                inputs.thread_id.clone(),
                format!("{}:release", inputs.command_id),
            );
            self.thread_command(
                release_id.clone(),
                "prepared-run.release",
                &inputs.thread_id,
                move |connection| {
                    commands::decide_release(
                        connection,
                        &thread,
                        &release_id,
                        &settings_for_release,
                    )
                },
            )
            .await
            .map_err(step("release-run"))?;
        }
        created.released = true;
        inputs.release_workspace();
        if let Some(setup) = setup.as_ref() {
            setup.stage_status("agent", "done", None);
        }
        if let Some(script) = async_script {
            let _ = script.await;
        }
        if let Some(setup) = setup {
            setup.finish("done", None);
        }
        Ok(())
    }

    /// `ProjectSetupScriptRunner.runForThread`: starts the project's setup script in the
    /// worktree, observed (output tail, exit code) when the setup is tracked.
    async fn run_setup_script(
        &self,
        inputs: &Inputs,
        settings: &Map<String, Value>,
        worktree_path: &str,
        setup: Option<&Setup>,
    ) -> Result<Option<setup_script::Started>, Failure> {
        let project_id = inputs.project_id.clone();
        let scripts = self
            .engine
            .read(move |connection| {
                connection
                    .query_row(
                        "SELECT scripts_json FROM projection_projects WHERE project_id = ?1",
                        [&project_id],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()
            })
            .await
            .map_err(step("run-setup-script"))?
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .unwrap_or_else(|| json!([]));
        let resolved = setup_script::resolve_scripts(settings, &inputs.project_id, &scripts);
        let Some(script) = setup_script::setup_script(&resolved) else {
            return Ok(None);
        };
        let observe = setup.cloned().map(|setup| {
            let (sender, mut lines) = tokio::sync::mpsc::unbounded_channel::<String>();
            tokio::spawn(async move {
                while let Some(line) = lines.recv().await {
                    setup.append_tail("setup-script", &line);
                }
            });
            sender
        });
        let started = setup_script::start(
            &inputs.thread_id,
            &inputs.root,
            worktree_path,
            &script,
            observe,
            Some(setup_script::Gate {
                engine: self.engine.clone(),
                asker: inputs.asker.clone(),
            }),
        )
        .await
        .map_err(|detail| Failure::Step("run-setup-script", detail))?;
        if let Some(setup) = setup {
            let (name, command, terminal) = (
                started.name.clone(),
                started.command.clone(),
                started.terminal_id.clone(),
            );
            setup.update(|snapshot| {
                snapshot["setupScript"] =
                    json!({"name": name, "command": command, "terminalId": terminal});
            });
        }
        Ok(Some(started))
    }

    /// `TaskFolders.plan` with the repositories the launch chose, if it chose any.
    async fn plan_task_folder(
        &self,
        project_id: &str,
        strategy: &Value,
    ) -> Result<Option<FolderPlan>, task_folder_create::TaskFolderError> {
        let chosen: Option<Vec<String>> = strategy["repositories"].as_array().map(|chosen| {
            chosen
                .iter()
                .filter_map(|repository| str_field(repository, "path"))
                .map(str::to_owned)
                .collect()
        });
        task_folder_create::plan(&self.engine, project_id, chosen.as_deref()).await
    }

    /// The new worktree's path and branch, for a project that tracks no other repository.
    async fn single_worktree(
        &self,
        inputs: &Inputs,
        settings: &Map<String, Value>,
        base_ref: &str,
        start: Start,
        branch: &str,
        progress: Option<Arc<dyn crate::vcs::worktree_create::Progress>>,
    ) -> Result<(String, String), Failure> {
        let request = json!({
            "cwd": inputs.root,
            "refName": start.ref_name,
            "newRefName": branch,
            "baseRefName": start.base_ref_name,
            "path": null,
        });
        let directory = self.worktrees_directory(settings);
        let submodules = project_setting(settings, &inputs.project_id, "worktreeSubmodules")
            .and_then(|value| value.as_str().map(str::to_owned));
        let made = refs::create_worktree_with(
            &request,
            &directory,
            progress,
            submodules.as_deref(),
        )
        .await
        .map_err(|error| {
            if error.reason == Some("ref_not_found") {
                Failure::Step(
                    "provision-worktree",
                    format!(
                        "Base ref \"{base_ref}\" does not resolve to a commit in project \"{}\" ({}).",
                        inputs.project_title, inputs.root
                    ),
                )
            } else {
                Failure::Step("provision-worktree", error.message())
            }
        })?;
        let text = |key: &str| {
            made["worktree"][key]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        };
        Ok((text("path"), text("refName")))
    }

    fn worktrees_directory(&self, settings: &Map<String, Value>) -> String {
        let default_dir = self
            .engine
            .config
            .base_dir
            .join("worktrees")
            .to_string_lossy()
            .into_owned();
        let setting = settings
            .get("worktreesDirectory")
            .and_then(Value::as_str)
            .unwrap_or_default();
        crate::workspace::known::resolve_worktrees_directory(setting, &default_dir)
            .unwrap_or(default_dir)
    }

    /// `generateBranchNameFor`: the model's branch name for the first message, formatted with
    /// the naming settings, and whether it is exact (custom naming).
    fn generate_branch_name(
        self: &Arc<Self>,
        inputs: &Inputs,
        settings: &Map<String, Value>,
        cwd: &str,
        text: &str,
        attachments: &[Value],
    ) -> tokio::task::JoinHandle<Result<(String, bool), String>> {
        let mode = project_text(settings, &inputs.project_id, "branchNamingMode", "static");
        let prefix = project_text(settings, &inputs.project_id, "branchNamePrefix", "t3");
        let instructions = project_text(settings, &inputs.project_id, "branchNameInstructions", "");
        let selection = project_setting(
            settings,
            &inputs.project_id,
            "sourceControlWriterModelSelection",
        )
        .unwrap_or_else(|| super::titles::title_settings(settings, &inputs.project_id).0);
        let request = crate::provider::text_generation::TextRequest {
            operation: "generateBranchName",
            cwd: cwd.to_owned(),
            prompt: branch_name::prompt(text, attachments, &mode, &instructions),
            schema: crate::provider::text_generation::BRANCH_SCHEMA.to_owned(),
            accepts: |reply| reply.get("branch").is_some_and(Value::is_string),
            selection,
            project_id: inputs.project_id.clone(),
            attachments: attachments.to_vec(),
            investigates_for: None,
        };
        let orchestrator = self.clone();
        tokio::spawn(async move {
            let generated = tokio::time::timeout(
                BRANCH_NAME_TIMEOUT,
                orchestrator.providers.generate(request),
            )
            .await
            .map_err(|_| "Text generation timed out.".to_owned())??;
            let branch = generated["branch"].as_str().unwrap_or_default();
            Ok((
                branch_name::format_generated(branch, &mode, &prefix),
                mode == "custom",
            ))
        })
    }

    /// Renames the temporary branch to the generated name and records it on every thread on the
    /// checkout; a failure leaves the temporary name with a notice on the run.
    fn rename_in_background(
        self: &Arc<Self>,
        inputs: &Inputs,
        task: tokio::task::JoinHandle<Result<(String, bool), String>>,
        worktree_path: String,
        task_folder: Option<String>,
        old_branch: String,
    ) -> tokio::task::JoinHandle<()> {
        let orchestrator = self.clone();
        let (thread_id, command_id, run_id) = (
            inputs.thread_id.clone(),
            inputs.command_id.clone(),
            inputs.run_id.clone(),
        );
        tokio::spawn(async move {
            let renamed = async {
                let (name, exact) = task.await.map_err(|error| error.to_string())??;
                match &task_folder {
                    None => git::rename_branch(&worktree_path, &old_branch, &name, exact)
                        .await
                        .map_err(|error| error.message()),
                    Some(root) => task_folder_create::rename_branch(
                        &orchestrator.engine,
                        root,
                        &old_branch,
                        &name,
                        exact,
                    )
                    .await
                    .map_err(|error| error.detail),
                }
            }
            .await;
            let new_branch = match renamed {
                Ok(branch) => branch,
                Err(detail) => {
                    eprintln!("thread {thread_id}: worktree branch rename failed: {detail}");
                    if let Some(run_id) = &run_id {
                        orchestrator
                            .record_branch_rename_failure(&thread_id, run_id, &old_branch, &detail)
                            .await;
                    }
                    return;
                }
            };
            let update = json!({
                "type": "thread.metadata.update",
                "commandId": format!("{command_id}:branch-rename"),
                "threadId": thread_id,
                "branch": new_branch,
                "worktreePath": worktree_path,
                "expectedBranch": old_branch,
                "expectedWorktreePath": worktree_path,
            });
            if let Err(error) = orchestrator.metadata_update(&thread_id, update).await {
                eprintln!("thread {thread_id}: worktree branch update failed: {error}");
            }
            // Threads sharing the checkout follow the rename; reread for newly updated ones.
            let mut visited = vec![thread_id.clone()];
            loop {
                let (path, old) = (worktree_path.clone(), old_branch.clone());
                let sharing = orchestrator
                    .engine
                    .read(move |connection| sharing_threads(connection, &path, &old))
                    .await
                    .unwrap_or_default();
                let sharing: Vec<String> = sharing
                    .into_iter()
                    .filter(|id| !visited.contains(id))
                    .collect();
                if sharing.is_empty() {
                    break;
                }
                for id in sharing {
                    visited.push(id.clone());
                    let update = json!({
                        "type": "thread.metadata.update",
                        "commandId": format!("{command_id}:branch-rename:{id}"),
                        "threadId": id,
                        "branch": new_branch,
                        "expectedBranch": old_branch,
                        "expectedWorktreePath": worktree_path,
                    });
                    if let Err(error) = orchestrator.metadata_update(&id, update).await {
                        eprintln!("thread {id}: shared worktree branch update failed: {error}");
                    }
                }
            }
        })
    }

    /// `recordBranchRenameFailure`: a notice on the run that the branch kept its name.
    async fn record_branch_rename_failure(
        &self,
        thread_id: &str,
        run_id: &str,
        branch: &str,
        detail: &str,
    ) {
        let now = crate::time::now_iso();
        let item = json!({
            "id": ids::run_signal_item(run_id, "branch-rename"),
            "threadId": thread_id,
            "runId": run_id,
            "nodeId": null,
            "providerThreadId": null,
            "providerTurnId": null,
            "nativeItemRef": null,
            "parentItemId": null,
            "ordinal": 0,
            "status": "completed",
            "title": "Branch not renamed",
            "startedAt": now,
            "completedAt": now,
            "updatedAt": now,
            "type": "system_notice",
            "message": format!("Could not rename the worktree branch, so it stays {branch}. {detail}"),
        });
        let event = Event::new(thread_id, "turn-item.updated", &now, item).run(Some(run_id));
        if let Err(error) = self.engine.write(vec![event], Vec::new()).await {
            eprintln!("Could not record the branch rename failure: {error}");
        }
    }

    /// Removes a worktree its failed or cancelled preparation created, unless another thread
    /// uses it, then unbinds the thread.
    async fn remove_abandoned(&self, inputs: &Inputs, path: &str, created: &Created) {
        let (owner, checkout) = (
            inputs.thread_id.clone(),
            created
                .task_folder
                .clone()
                .unwrap_or_else(|| path.to_owned()),
        );
        let shared = self
            .engine
            .read(move |connection| worktree_is_shared(connection, &checkout, &owner))
            .await
            .unwrap_or(true);
        if shared {
            return;
        }
        let branch = created.branch.as_deref();
        let removed = match &created.task_folder {
            None => refs::remove_worktree(&inputs.root, path, true)
                .await
                .map_err(|error| error.message()),
            Some(root) => {
                task_folder_create::discard(&self.engine, root, branch, &inputs.asker).await
            }
        };
        if let Err(error) = removed {
            eprintln!("Failed to remove an abandoned thread worktree {path}: {error}");
            return;
        }
        if created.task_folder.is_none()
            && let Some(branch) = branch
            && let Err(error) = git::delete_local_branch(&inputs.root, branch, true).await
        {
            eprintln!("could not delete branch {branch}: {}", error.message());
        }
        let update = json!({
            "type": "thread.metadata.update",
            "commandId": format!("{}:cancel-workspace", inputs.command_id),
            "threadId": inputs.thread_id,
            "expectedWorktreePath": if created.recorded { json!(path) } else { Value::Null },
            "worktreePath": null,
            "branch": null,
        });
        let _ = self.metadata_update(&inputs.thread_id, update).await;
    }

    /// `failPreparedRun`: the run fails with the preparation's failure.
    async fn fail_prepared_run(&self, inputs: &Inputs, detail: &str) {
        let message: String = detail.chars().take(FAILURE_MESSAGE_MAX).collect();
        let failure = json!({
            "class": "validation_error",
            "message": message,
            "code": null,
            "retryable": false,
        });
        let settings = crate::server_config::read_settings(&self.engine.config.settings_path());
        let thread = inputs.thread_id.clone();
        let run = inputs.run_id.clone().unwrap_or_default();
        let failed = self
            .thread_command(
                format!("{}:fail", inputs.command_id),
                "prepared-run.fail",
                &inputs.thread_id,
                move |connection| {
                    commands::decide_prepared_fail(connection, &thread, &run, &failure, &settings)
                },
            )
            .await;
        if let Err(error) = failed {
            eprintln!(
                "launch {}: thread workspace preparation failed ({detail}); recording it failed: {error}",
                inputs.command_id
            );
        }
    }
}

/// What a launch learns while its task folder is made.
struct FolderWatcher<'a> {
    setup: Option<&'a Setup>,
    cancel: &'a Cancel,
    /// The folder's root, its project folder and the branch.
    claimed: Mutex<Option<(String, String, String)>>,
}

impl task_folder_create::Watcher for FolderWatcher<'_> {
    fn claimed(&self, folder: &TaskFolder, branch: &str) {
        *self
            .claimed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((
            folder.root.clone(),
            folder.project_path.clone(),
            branch.to_owned(),
        ));
    }

    fn repository(&self, name: &str, done: usize, total: usize) {
        if let Some(setup) = self.setup {
            let detail = format!("{name} ({done} of {total})");
            setup.stage("checkout", None, Some(&detail));
        }
    }

    async fn cancelled(&self) {
        self.cancel.cancelled().await;
    }
}

/// `worktreeFallbackBase`: a recorded base that no longer resolves re-bases on the remote's
/// default branch, then on the checked-out branch or commit.
async fn fallback_base(cwd: &str, remote_name: Option<&str>) -> Option<(String, String)> {
    if let Some(remote) = remote_name
        && let Some(default_branch) = driver::resolve_default_branch_name(cwd, remote, &[]).await
    {
        let target = git::RemoteBase {
            remote_name: remote.to_owned(),
            branch_name: default_branch.clone(),
        };
        match git::fetch_worktree_base_commit(cwd, &target).await {
            Ok(Some(base)) => {
                return Some((
                    base.commit_sha,
                    format!("refs/remotes/{}", base.remote_ref_name),
                ));
            }
            Ok(None) => {}
            // Only a failed fetch can fall back to the tracking ref; a completed one that found
            // no branch means the ref is stale.
            Err(_) => {
                let tracking = format!("refs/remotes/{remote}/{default_branch}");
                if git::has_commit(cwd, &tracking).await.unwrap_or(false) {
                    return Some((tracking.clone(), tracking));
                }
            }
        }
    }
    if let Some(current) = commands::git_branch(cwd) {
        return Some((current.clone(), current));
    }
    git::has_commit(cwd, "HEAD")
        .await
        .unwrap_or(false)
        .then(|| ("HEAD".to_owned(), "HEAD".to_owned()))
}

/// Threads bound to this checkout that still record `branch`.
fn sharing_threads(
    connection: &Connection,
    path: &str,
    branch: &str,
) -> rusqlite::Result<Vec<String>> {
    let mut statement = connection.prepare(
        "SELECT thread_id FROM orchestration_v2_projection_threads
         WHERE json_extract(payload_json, '$.worktreePath') = ?1
           AND json_extract(payload_json, '$.branch') = ?2
           AND json_extract(payload_json, '$.deletedAt') IS NULL",
    )?;
    let rows = statement.query_map([path, branch], |row| row.get(0))?;
    rows.collect()
}

/// `worktreeIsShared`: another thread, archived ones included, is bound inside the checkout.
fn worktree_is_shared(connection: &Connection, root: &str, owner: &str) -> rusqlite::Result<bool> {
    let real = |path: &str| {
        std::fs::canonicalize(path)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| path.to_owned())
    };
    let checkout = real(root);
    let mut statement = connection.prepare(
        "SELECT thread_id, json_extract(payload_json, '$.worktreePath')
         FROM orchestration_v2_projection_threads
         WHERE json_extract(payload_json, '$.worktreePath') IS NOT NULL
           AND json_extract(payload_json, '$.deletedAt') IS NULL",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (thread, path) = row?;
        if thread == owner {
            continue;
        }
        let bound = real(&path);
        if bound == checkout || bound.starts_with(&format!("{checkout}/")) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `resolvesIn`: whether a worktree of `repository` can start from a base that names no commit yet.
#[allow(clippy::result_large_err)]
async fn base_resolves(
    repository: &str,
    base_ref: &str,
    start_from_origin: bool,
) -> Result<bool, driver::GitCommandError> {
    // The remote may have deleted the branch; ask it rather than trusting the name.
    if start_from_origin
        && let Some(remote) = git::resolve_worktree_base_remote(repository, base_ref).await?
        && git::fetch_worktree_base_commit(repository, &remote)
            .await?
            .is_some()
    {
        return Ok(true);
    }
    // Git accepts remote-tracking branches; let it decide when any matching ref exists.
    if git::has_ref_named(repository, base_ref).await? {
        return Ok(true);
    }
    Ok(!git::has_commit(repository, "HEAD").await?)
}

/// A launch refused before anything is written (`ThreadLaunchBaseRefError` and its siblings):
/// the error's name and message.
pub struct LaunchRefusal {
    pub name: &'static str,
    pub message: String,
}

impl Orchestrator {
    /// `resolveClientWorkspaceStrategy` then `checkWorktreeBase`: a person's worktree request in a
    /// plain folder runs in the folder; a base ref or branch that cannot work is refused early.
    pub async fn check_launch(
        &self,
        launch: &mut t3_protocol::commands::ThreadLaunch,
    ) -> Result<(), LaunchRefusal> {
        self.check_launch_from(launch, true).await
    }

    /// `checkWorktreeBase` alone, for an agent's launch: a worktree in a plain folder is refused.
    pub async fn check_worktree_base(
        &self,
        launch: &mut t3_protocol::commands::ThreadLaunch,
    ) -> Result<(), LaunchRefusal> {
        self.check_launch_from(launch, false).await
    }

    async fn check_launch_from(
        &self,
        launch: &mut t3_protocol::commands::ThreadLaunch,
        client: bool,
    ) -> Result<(), LaunchRefusal> {
        use t3_protocol::commands::WorkspaceStrategy;
        // `rejectCommandsDuringClone`: no thread starts on a tree that is still being cloned.
        let probe = json!({"type": "thread.create", "projectId": launch.project_id.clone()});
        if let Some(refusal) = crate::forge::project_clone::reject_during_clone(&probe) {
            return Err(LaunchRefusal {
                name: "OrchestrationDispatchCommandError",
                message: refusal["message"].as_str().unwrap_or_default().to_owned(),
            });
        }
        let WorkspaceStrategy::Worktree {
            base_ref,
            branch,
            extra,
        } = &launch.workspace_strategy
        else {
            return Ok(());
        };
        let (base_ref, branch) = (base_ref.clone(), branch.clone());
        let start_from_origin = extra.get("startFromOrigin") == Some(&json!(true));
        let chose_repositories = extra
            .get("repositories")
            .and_then(Value::as_array)
            .is_some_and(|repositories| !repositories.is_empty());
        let (project_id, command_id) = (launch.project_id.clone(), launch.command_id.clone());
        let read = self
            .engine
            .read(move |connection| {
                let project: Option<(String, String)> = connection
                    .query_row(
                        "SELECT workspace_root, title FROM projection_projects
                         WHERE project_id = ?1 AND deleted_at IS NULL",
                        [&project_id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?;
                let accepted: bool = connection.query_row(
                    "SELECT EXISTS (SELECT 1 FROM orchestration_command_receipts
                         WHERE command_id = ?1 AND status = 'accepted')",
                    [&command_id],
                    |row| row.get(0),
                )?;
                Ok((project, accepted))
            })
            .await;
        let Ok((Some((root, title)), accepted)) = read else {
            return Ok(());
        };
        // `launch` runs a No project thread in a folder of its own.
        if crate::workspace::projects::scratch_root(&self.engine.db)
            .is_some_and(|scratch| crate::workspace::paths::resolve(&[&root]) == scratch)
        {
            launch.workspace_strategy = WorkspaceStrategy::Root { branch: None };
            return Ok(());
        }
        // A repository Git cannot read is not "no repository".
        if client
            && !chose_repositories
            && matches!(checkpoints::is_git_repository(&root).await, Ok(false))
            && matches!(
                task_folder_create::plan(&self.engine, &launch.project_id, None).await,
                Ok(None)
            )
        {
            // A person's worktree request in a plain folder with nothing to check out runs there.
            launch.workspace_strategy = WorkspaceStrategy::Root { branch: None };
            return Ok(());
        }
        if accepted {
            return Ok(());
        }
        let strategy = serde_json::to_value(&launch.workspace_strategy).unwrap_or_default();
        let folder_plan = self
            .plan_task_folder(&launch.project_id, &strategy)
            .await
            .map_err(|error| LaunchRefusal {
                name: "TaskFolderError",
                message: error.detail,
            })?;
        // Each repository of a plain project folder starts from its own default branch.
        if folder_plan
            .as_ref()
            .is_some_and(|plan| !plan.project_is_repository)
        {
            return Ok(());
        }
        let repository = driver::repository_root(&root).await;
        let has_commit = |reference: String| {
            let root = root.clone();
            async move { git::has_commit(&root, &reference).await.unwrap_or(true) }
        };
        let base_commit = base_ref.starts_with(':')
            || has_commit(if base_ref == "-" {
                "@{-1}".into()
            } else {
                base_ref.clone()
            })
            .await;
        let local_branches = match &branch {
            Some(_) => git::list_local_branch_names(&root)
                .await
                .unwrap_or_default(),
            None => Vec::new(),
        };
        if repository.is_none() {
            // Git found one it could not use, such as a folder of another owner.
            if let Err(unusable) = checkpoints::is_git_repository(&root).await {
                eprintln!(
                    "could not use the repository at {root}: {}",
                    unusable.detail()
                );
                return Err(LaunchRefusal {
                    name: "ThreadLaunchRepositoryUnusableError",
                    message: format!(
                        "Git cannot use the repository of project \"{title}\" ({root}), so it cannot get a worktree. Check the repository's Git configuration, such as a core.worktree that points outside the project folder."
                    ),
                });
            }
            return Err(LaunchRefusal {
                name: "ThreadLaunchNotRepositoryError",
                message: format!("Project \"{title}\" ({root}) is not a Git repository."),
            });
        }
        let mut resolves = base_commit
            || base_resolves(&root, &base_ref, start_from_origin)
                .await
                .unwrap_or(true);
        // A selected repository with the base starts there; the project folder falls back to its
        // default branch.
        for repository in folder_plan.iter().flat_map(|plan| &plan.repositories) {
            if resolves {
                break;
            }
            let named = if base_ref == "-" { "@{-1}" } else { &base_ref };
            resolves = match git::has_commit(&repository.path, named).await {
                Ok(false) => base_resolves(&repository.path, &base_ref, start_from_origin)
                    .await
                    .unwrap_or(true),
                _ => true,
            };
        }
        if !resolves {
            return Err(LaunchRefusal {
                name: "ThreadLaunchBaseRefError",
                message: format!(
                    "Base ref \"{base_ref}\" does not resolve to a commit in project \"{title}\" ({root})."
                ),
            });
        }
        let Some(branch) = branch else {
            return Ok(());
        };
        if local_branches.contains(&branch) {
            return Err(LaunchRefusal {
                name: "ThreadLaunchBranchExistsError",
                message: format!("Branch \"{branch}\" already exists in project \"{title}\"."),
            });
        }
        // Provisioning flattens temporary names that collide, so only explicit names are refused.
        if branch_name::is_temporary(&branch) {
            return Ok(());
        }
        if let Some(conflicting) = local_branches.iter().find(|existing| {
            existing.starts_with(&format!("{branch}/"))
                || branch.starts_with(&format!("{existing}/"))
        }) {
            return Err(LaunchRefusal {
                name: "ThreadLaunchBranchConflictError",
                message: format!(
                    "Branch \"{branch}\" cannot be created in project \"{title}\": branch \"{conflicting}\" exists."
                ),
            });
        }
        Ok(())
    }
}
