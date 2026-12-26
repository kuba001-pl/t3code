//! `VcsStatusBroadcaster` (`apps/server/src/vcs/VcsStatusBroadcaster.ts`): one cached status per
//! checkout, shared by every subscriber. HEAD is watched (inotify) so checkouts made anywhere
//! publish; a remote poller per checkout fetches the upstream on the configured interval, backing
//! off while nothing changes; working-tree totals refresh on explicit refreshes (turn end,
//! branch and worktree operations) and when a poll sees refs move.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;

use super::driver::{self, GitCommandError};
use super::status;

const MAX_PENDING_CHANGES: usize = 16;
const IDLE_POLL_MAX_DELAY: Duration = Duration::from_secs(5 * 60);
const DEFAULT_FETCH_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Clone, Debug)]
struct Change {
    cwd: String,
    revision: u64,
    event: Value,
}

#[derive(Clone, Debug)]
struct BranchChange {
    cwd: String,
    ref_name: Option<String>,
    is_repo: bool,
    revision: u64,
}

#[derive(Clone)]
struct CachedLocal {
    fingerprint: String,
    value: Value,
    includes_branch_changes: bool,
}

#[derive(Clone)]
struct CachedRemote {
    branch: Option<String>,
    value: Value,
    fingerprint: String,
}

#[derive(Default, Clone)]
struct Cached {
    local: Option<CachedLocal>,
    remote: Option<CachedRemote>,
}

#[derive(Clone)]
struct Branch {
    ref_name: Option<String>,
    is_repo: bool,
    revision: u64,
    observation: u64,
}

struct Retained {
    count: usize,
    task: JoinHandle<()>,
}

#[derive(Default)]
struct State {
    cache: HashMap<String, Cached>,
    status_revision: u64,
    branch_revision: u64,
    branch_observation: u64,
    branches: HashMap<String, Branch>,
    detailed: HashMap<String, usize>,
    demand: HashMap<String, usize>,
    head_watchers: HashMap<String, Retained>,
    pollers: HashMap<String, Retained>,
    activity: HashMap<String, u64>,
    refs_generation: HashMap<String, (String, u64)>,
    generation_sequence: u64,
}

/// One full refresh's answer, shared by every caller that queued for it.
type SharedRefresh = Arc<tokio::sync::watch::Sender<Option<Result<Value, GitCommandError>>>>;

pub struct Broadcaster {
    state: Mutex<State>,
    /// `queuedRefreshesRef`: a cwd with a refresh running, and the follow-up callers share.
    queued_refreshes: Mutex<HashMap<String, Option<SharedRefresh>>>,
    changes: broadcast::Sender<Change>,
    branch_changes: broadcast::Sender<BranchChange>,
    local_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    remote_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    settings_path: Mutex<Option<std::path::PathBuf>>,
}

/// The process-wide broadcaster.
pub fn get() -> &'static Arc<Broadcaster> {
    static BROADCASTER: OnceLock<Arc<Broadcaster>> = OnceLock::new();
    BROADCASTER.get_or_init(|| {
        Arc::new(Broadcaster {
            state: Mutex::default(),
            queued_refreshes: Mutex::default(),
            changes: broadcast::channel(MAX_PENDING_CHANGES).0,
            branch_changes: broadcast::channel(MAX_PENDING_CHANGES).0,
            local_locks: Mutex::default(),
            remote_locks: Mutex::default(),
            settings_path: Mutex::default(),
        })
    })
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `normalizeCwd`: the real path, or the path as given.
pub fn normalize_cwd(cwd: &str) -> String {
    std::fs::canonicalize(cwd).map_or_else(|_| cwd.to_owned(), |p| p.to_string_lossy().into_owned())
}

fn keyed(
    map: &Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    cwd: &str,
) -> Arc<tokio::sync::Mutex<()>> {
    lock(map).entry(cwd.to_owned()).or_default().clone()
}

fn files_digest(files: &[Value]) -> String {
    let rows: Vec<Value> = files
        .iter()
        .map(|f| json!([f["path"], f["insertions"], f["deletions"]]))
        .collect();
    let digest = Sha256::digest(Value::Array(rows).to_string().as_bytes());
    digest.iter().take(16).map(|b| format!("{b:02x}")).collect()
}

fn project_local(local: &Value, omit_files: bool) -> Value {
    if !omit_files {
        return local.clone();
    }
    let mut local = local.clone();
    let files = local["workingTree"]["files"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let tree = &mut local["workingTree"];
    tree["files"] = json!([]);
    tree["filesOmitted"] = json!(true);
    tree["fileCount"] = json!(files.len());
    if !files.is_empty() {
        tree["filesDigest"] = json!(files_digest(&files));
    }
    status::in_status_order(local)
}

fn project_event(event: &Value, omit_files: bool) -> Value {
    if !omit_files || event["_tag"] == "remoteUpdated" {
        return event.clone();
    }
    let mut event = event.clone();
    event["local"] = project_local(&event["local"], true);
    event
}

impl Broadcaster {
    pub fn set_settings_path(&self, path: std::path::PathBuf) {
        *lock(&self.settings_path) = Some(path);
    }

    /// The background activity profile's fetch interval (zero disables fetching).
    fn fetch_interval(&self) -> Duration {
        let path = lock(&self.settings_path).clone();
        path.map(|p| crate::server_config::read_settings(&p))
            .map(|s| crate::host::settings_patch::automatic_git_fetch_interval_ms(&s))
            .filter(|ms| ms.is_finite() && *ms >= 0.0)
            .map_or(DEFAULT_FETCH_INTERVAL, |ms| {
                Duration::from_millis(ms as u64)
            })
    }

    /// `shouldRunScopeWork({type: "vcs-status", cwd})`.
    fn leased(&self, cwd: &str) -> bool {
        let settings = lock(&self.settings_path)
            .clone()
            .map(|path| crate::server_config::read_settings(&path))
            .unwrap_or_default();
        crate::host::background::get().should_run_scope_work(
            &serde_json::json!({"type": "vcs-status", "cwd": cwd}),
            &settings,
        )
    }

    fn wants_branch_changes(&self, cwd: &str) -> bool {
        lock(&self.state).demand.contains_key(cwd)
    }

    fn note_activity(state: &mut State, cwd: &str) {
        if let Some(count) = state.activity.get_mut(cwd) {
            *count += 1;
        }
    }

    fn publish_change(&self, state: &mut State, cwd: &str, event: Value) {
        Self::note_activity(state, cwd);
        state.status_revision += 1;
        let _ = self.changes.send(Change {
            cwd: cwd.to_owned(),
            revision: state.status_revision,
            event,
        });
    }

    fn publish_branch(&self, cwd: &str, ref_name: Option<String>, is_repo: bool, observation: u64) {
        let mut state = lock(&self.state);
        if let Some(previous) = state.branches.get_mut(cwd) {
            if previous.observation > observation {
                return;
            }
            if previous.ref_name == ref_name && previous.is_repo == is_repo {
                previous.observation = observation;
                return;
            }
        }
        state.branch_revision += 1;
        let revision = state.branch_revision;
        state.branches.insert(
            cwd.to_owned(),
            Branch {
                ref_name: ref_name.clone(),
                is_repo,
                revision,
                observation,
            },
        );
        Self::note_activity(&mut state, cwd);
        let _ = self.branch_changes.send(BranchChange {
            cwd: cwd.to_owned(),
            ref_name,
            is_repo,
            revision,
        });
    }

    fn next_observation(&self) -> u64 {
        let mut state = lock(&self.state);
        state.branch_observation += 1;
        state.branch_observation
    }

    async fn read_local(&self, cwd: &str) -> Result<(Value, bool), GitCommandError> {
        let include = self.wants_branch_changes(cwd);
        let local = status::local_status(cwd, include).await?;
        if !include && self.wants_branch_changes(cwd) {
            return Ok((status::local_status(cwd, true).await?, true));
        }
        Ok((local, include))
    }

    fn update_cached_local(
        &self,
        cwd: &str,
        local: &Value,
        includes: bool,
        observation: u64,
        publish: bool,
    ) {
        let fingerprint = local.to_string();
        let ref_name = local["refName"].as_str().map(str::to_owned);
        let is_repo = local["isRepo"].as_bool().unwrap_or(false);
        {
            let mut state = lock(&self.state);
            let previous = state.cache.get(cwd).cloned().unwrap_or_default();
            let remote = previous.remote.clone().filter(|r| r.branch == ref_name);
            let local_changed =
                previous.local.as_ref().map(|l| &l.fingerprint) != Some(&fingerprint);
            let remote_cleared = previous.remote.is_some() && remote.is_none();
            state.cache.insert(
                cwd.to_owned(),
                Cached {
                    local: Some(CachedLocal {
                        fingerprint,
                        value: local.clone(),
                        includes_branch_changes: includes,
                    }),
                    remote,
                },
            );
            drop(state);
            self.publish_branch(cwd, ref_name, is_repo, observation);
            let mut state = lock(&self.state);
            if publish && remote_cleared {
                self.publish_change(
                    &mut state,
                    cwd,
                    json!({"_tag": "remoteUpdated", "remote": null}),
                );
            }
            if publish && local_changed {
                self.publish_change(
                    &mut state,
                    cwd,
                    json!({"_tag": "localUpdated", "local": local}),
                );
            }
        }
    }

    fn update_cached_remote(
        &self,
        cwd: &str,
        remote: Option<CachedRemote>,
        publish: bool,
    ) -> Value {
        let mut state = lock(&self.state);
        let previous = state.cache.get(cwd).cloned().unwrap_or_default();
        let local_branch = previous
            .local
            .as_ref()
            .map(|l| l.value["refName"].as_str().map(str::to_owned));
        let next = remote.filter(|r| Some(&r.branch) == local_branch.as_ref());
        let changed = previous.remote.as_ref().map(|r| &r.fingerprint)
            != next.as_ref().map(|r| &r.fingerprint);
        let value = next.as_ref().map_or(Value::Null, |r| r.value.clone());
        state.cache.insert(
            cwd.to_owned(),
            Cached {
                remote: next,
                ..previous
            },
        );
        if publish && changed {
            self.publish_change(
                &mut state,
                cwd,
                json!({"_tag": "remoteUpdated", "remote": value}),
            );
        }
        value
    }

    async fn load_local(&self, cwd: &str, publish: bool) -> Result<Value, GitCommandError> {
        let observation = self.next_observation();
        let (local, includes) = self.read_local(cwd).await?;
        self.update_cached_local(cwd, &local, includes, observation, publish);
        Ok(local)
    }

    async fn get_or_load_local_unlocked(
        &self,
        cwd: &str,
        reload: bool,
    ) -> Result<Value, GitCommandError> {
        let cached = lock(&self.state)
            .cache
            .get(cwd)
            .and_then(|c| c.local.clone());
        if let Some(cached) = cached
            && !reload
        {
            if cached.includes_branch_changes || !self.wants_branch_changes(cwd) {
                let branch = driver::current_branch(cwd).await?;
                if branch.as_deref() == cached.value["refName"].as_str() {
                    return Ok(cached.value);
                }
            }
            return self.load_local(cwd, true).await;
        }
        self.load_local(cwd, false).await
    }

    async fn get_or_load_local(&self, cwd: &str, reload: bool) -> Result<Value, GitCommandError> {
        let guard = keyed(&self.local_locks, cwd);
        let _held = guard.lock().await;
        self.get_or_load_local_unlocked(cwd, reload).await
    }

    async fn refresh_local_core(&self, cwd: &str) -> Result<Value, GitCommandError> {
        let guard = keyed(&self.local_locks, cwd);
        let _held = guard.lock().await;
        self.load_local(cwd, true).await
    }

    fn status_parts(&self, cwd: &str) -> Option<(Value, Option<Value>)> {
        let state = lock(&self.state);
        let cached = state.cache.get(cwd)?;
        let local = cached.local.as_ref()?.value.clone();
        Some((local, cached.remote.as_ref().map(|r| r.value.clone())))
    }

    /// The generation clients compare to reload an open branch picker, bumped when refs move.
    fn refs_generation(&self, cwd: &str, digest: Option<String>) -> Option<u64> {
        let digest = digest?;
        let mut state = lock(&self.state);
        if let Some((known, generation)) = state.refs_generation.get(cwd)
            && *known == digest
        {
            return Some(*generation);
        }
        let previous = state.refs_generation.get(cwd).map(|(_, g)| *g);
        let generation = match previous {
            Some(_) => {
                state.generation_sequence += 1;
                state.generation_sequence
            }
            None => {
                state.generation_sequence += 1;
                state.generation_sequence
            }
        };
        state
            .refs_generation
            .insert(cwd.to_owned(), (digest, generation));
        Some(generation)
    }

    /// `readRemoteStatus`: the remote part for the branch still checked out after the read.
    async fn read_remote(
        &self,
        cwd: &str,
        refresh_upstream: bool,
        poll: bool,
    ) -> Result<(Option<CachedRemote>, bool, Option<String>), GitCommandError> {
        let branch = driver::current_branch(cwd).await?;
        let previous = lock(&self.state)
            .cache
            .get(cwd)
            .and_then(|c| c.remote.clone());
        let digest = if poll {
            if refresh_upstream {
                status::refresh_upstream_if_stale(
                    cwd,
                    Some(
                        &branch
                            .as_ref()
                            .map(|b| format!("refs/heads/{b}"))
                            .unwrap_or_default(),
                    ),
                )
                .await;
            }
            status::ref_snapshot_digest(cwd).await
        } else {
            None
        };
        let remote = match status::remote_status_details(cwd, refresh_upstream && !poll).await? {
            None => None,
            Some((mut value, details)) => {
                let settings = Value::Object(
                    lock(&self.settings_path)
                        .clone()
                        .map(|path| crate::server_config::read_settings(&path))
                        .unwrap_or_default(),
                );
                super::status_pr::apply(&settings, cwd, &details, &mut value).await;
                Some(value)
            }
        };
        let revision = if poll {
            self.refs_generation(cwd, digest.clone())
        } else {
            previous
                .as_ref()
                .and_then(|p| p.value.get("refsRevision"))
                .and_then(Value::as_u64)
                .or_else(|| lock(&self.state).refs_generation.get(cwd).map(|(_, g)| *g))
        };
        let value = match remote {
            None => Value::Null,
            Some(mut value) => {
                if let Some(revision) = revision {
                    value["refsRevision"] = json!(revision);
                }
                value
            }
        };
        let current = driver::current_branch(cwd).await?;
        let cached_ref = lock(&self.state).cache.get(cwd).and_then(|c| {
            c.local
                .as_ref()
                .map(|l| l.value["refName"].as_str().map(str::to_owned))
        });
        let refreshed_local = branch != current || cached_ref != Some(current.clone());
        if refreshed_local {
            self.refresh_local_core(cwd).await?;
        }
        let fingerprint = value.to_string();
        Ok((
            (branch == current).then_some(CachedRemote {
                branch,
                value,
                fingerprint,
            }),
            refreshed_local,
            digest,
        ))
    }

    /// One poll: remote status, and local totals again when refs moved since the last local read.
    async fn refresh_remote_status(
        &self,
        cwd: &str,
        refresh_upstream: bool,
        last_digest: &mut Option<String>,
    ) -> Result<(), GitCommandError> {
        let guard = keyed(&self.remote_locks, cwd);
        let _held = guard.lock().await;
        let (remote, refreshed_local, digest) =
            self.read_remote(cwd, refresh_upstream, true).await?;
        if digest.is_none() || digest != *last_digest {
            if !refreshed_local {
                self.refresh_local_core(cwd).await?;
            }
            *last_digest = digest;
        }
        self.update_cached_remote(cwd, remote, true);
        Ok(())
    }

    async fn refresh_remote_and_local_totals(
        &self,
        cwd: &str,
        digest_before: Option<String>,
    ) -> Result<Value, GitCommandError> {
        let guard = keyed(&self.remote_locks, cwd);
        let _held = guard.lock().await;
        let refresh_upstream = !self.fetch_interval().is_zero();
        // Bump the PR lookup epoch after earlier remote writers have finished.
        super::status_pr::bump_epoch(cwd);
        let (remote, _, _) = self.read_remote(cwd, refresh_upstream, false).await?;
        self.update_cached_remote(cwd, remote, true);
        let after = status::ref_snapshot_digest(cwd).await;
        if digest_before.is_none() || after != digest_before {
            self.refresh_local_core(cwd).await?;
        }
        let (local, remote) = self
            .status_parts(cwd)
            .unwrap_or_else(|| (status::non_repository_local(), None));
        Ok(status::merge_status(&local, remote.as_ref()))
    }

    /// `vcs.refreshStatus` (`shareQueuedRefreshStatus`): one full refresh runs per cwd, and
    /// everyone asking meanwhile shares the single one queued after it.
    pub async fn refresh_status(
        self: &Arc<Self>,
        raw_cwd: &str,
        local_only: bool,
    ) -> Result<Value, GitCommandError> {
        if local_only {
            return self.refresh_status_now(raw_cwd, true).await;
        }
        let requested: SharedRefresh = Arc::new(tokio::sync::watch::channel(None).0);
        let (shared, start) = {
            let mut queued = lock(&self.queued_refreshes);
            match queued.get_mut(raw_cwd) {
                None => {
                    queued.insert(raw_cwd.to_owned(), None);
                    (requested.clone(), true)
                }
                Some(follow_up) => (follow_up.get_or_insert(requested).clone(), false),
            }
        };
        let mut answer = shared.subscribe();
        if start {
            // Owned by the broadcaster, so one caller going away does not cancel it for the rest.
            let this = self.clone();
            let cwd = raw_cwd.to_owned();
            tokio::spawn(async move { this.run_queued_refreshes(cwd, shared).await });
        }
        let result = answer
            .wait_for(Option::is_some)
            .await
            .map(|value| value.clone())
            .ok()
            .flatten();
        result.unwrap_or_else(|| {
            Err(GitCommandError::new(
                "VcsStatusBroadcaster.refreshStatus",
                "git",
                raw_cwd,
                "The status refresh ended without an answer.",
            ))
        })
    }

    /// `runQueuedRefreshes`.
    async fn run_queued_refreshes(self: Arc<Self>, raw_cwd: String, first: SharedRefresh) {
        let mut next = first;
        loop {
            let result = self.refresh_status_now(&raw_cwd, false).await;
            next.send_replace(Some(result));
            let mut queued = lock(&self.queued_refreshes);
            match queued.get(&raw_cwd).cloned().flatten() {
                None => {
                    queued.remove(&raw_cwd);
                    return;
                }
                Some(follow_up) => {
                    queued.insert(raw_cwd.clone(), None);
                    next = follow_up;
                }
            }
        }
    }

    async fn refresh_status_now(
        self: &Arc<Self>,
        raw_cwd: &str,
        local_only: bool,
    ) -> Result<Value, GitCommandError> {
        let cwd = normalize_cwd(raw_cwd);
        self.retain_demand(&cwd);
        let result = async {
            if local_only {
                let (digest, local) = tokio::join!(
                    status::ref_snapshot_digest(&cwd),
                    self.refresh_local_core(&cwd)
                );
                local?;
                let (local, remote) = self
                    .status_parts(&cwd)
                    .unwrap_or_else(|| (status::non_repository_local(), None));
                return Ok((status::merge_status(&local, remote.as_ref()), digest));
            }
            let before = status::ref_snapshot_digest(&cwd).await;
            self.refresh_local_core(&cwd).await?;
            let merged = self.refresh_remote_and_local_totals(&cwd, before).await?;
            Ok((merged, status::ref_snapshot_digest(&cwd).await))
        }
        .await;
        self.release_demand(&cwd);
        let (mut merged, digest) = result?;
        if let Some(digest) = digest {
            merged["refsDigest"] = json!(digest);
        }
        Ok(merged)
    }

    /// `refreshLocalStatus`, for callers that changed the working tree (turn end, `projects.*`).
    pub async fn refresh_local_status(
        self: &Arc<Self>,
        raw_cwd: &str,
    ) -> Result<Value, GitCommandError> {
        self.refresh_local_core(&normalize_cwd(raw_cwd)).await
    }

    /// `refreshGitStatus` in `ws.ts`: a full refresh whose failure is only logged.
    pub fn refresh_in_background(self: &Arc<Self>, raw_cwd: &str) {
        let this = self.clone();
        let cwd = raw_cwd.to_owned();
        tokio::spawn(async move {
            let _ = this.refresh_status(&cwd, false).await;
        });
    }

    /// `refreshGitStatus` awaited, as the handlers that tap it do.
    pub async fn refresh_git_status(self: &Arc<Self>, raw_cwd: &str) {
        let _ = self.refresh_status(raw_cwd, false).await;
    }

    /// `refreshAfterCheckout`: returns once the new branch is published.
    pub async fn refresh_after_checkout(self: &Arc<Self>, raw_cwd: &str) {
        let cwd = normalize_cwd(raw_cwd);
        let _ = self.refresh_local_core(&cwd).await;
        let this = self.clone();
        tokio::spawn(async move {
            let _ = this.refresh_remote_and_local_totals(&cwd, None).await;
        });
    }

    fn retain_demand(&self, cwd: &str) {
        *lock(&self.state).demand.entry(cwd.to_owned()).or_default() += 1;
    }

    fn release_demand(&self, cwd: &str) {
        let mut state = lock(&self.state);
        if let Some(count) = state.demand.get_mut(cwd) {
            *count -= 1;
            if *count == 0 {
                state.demand.remove(cwd);
            }
        }
    }

    async fn read_head_branch(
        &self,
        cwd: &str,
    ) -> Result<(u64, Option<String>, bool), GitCommandError> {
        let observation = self.next_observation();
        let ref_name = driver::current_branch(cwd).await?;
        let is_repo = ref_name.is_some() || driver::repository_root(cwd).await.is_some();
        Ok((observation, ref_name, is_repo))
    }

    async fn refresh_branch_core(
        &self,
        cwd: &str,
    ) -> Result<(Option<String>, bool, u64), GitCommandError> {
        let guard = keyed(&self.local_locks, cwd);
        let _held = guard.lock().await;
        let branch_of = |this: &Self, local: &Value| {
            lock(&this.state).branches.get(cwd).map_or_else(
                || {
                    (
                        local["refName"].as_str().map(str::to_owned),
                        local["isRepo"].as_bool().unwrap_or(false),
                        0,
                    )
                },
                |b| (b.ref_name.clone(), b.is_repo, b.revision),
            )
        };
        if lock(&self.state).detailed.contains_key(cwd) {
            let local = self.get_or_load_local_unlocked(cwd, false).await?;
            return Ok(branch_of(self, &local));
        }
        let (observation, ref_name, is_repo) = self.read_head_branch(cwd).await?;
        if let Some(cached) = lock(&self.state).cache.get_mut(cwd) {
            cached.local = None;
        }
        if lock(&self.state).detailed.contains_key(cwd) {
            let local = self.load_local(cwd, true).await?;
            return Ok(branch_of(self, &local));
        }
        self.publish_branch(cwd, ref_name.clone(), is_repo, observation);
        let revision = lock(&self.state)
            .branches
            .get(cwd)
            .map_or(0, |b| b.revision);
        Ok((ref_name, is_repo, revision))
    }

    /// `vcs.refreshBranch`.
    pub async fn refresh_branch(self: &Arc<Self>, raw_cwd: &str) -> Result<(), GitCommandError> {
        let cwd = normalize_cwd(raw_cwd);
        if !lock(&self.state).detailed.contains_key(&cwd) {
            self.refresh_branch_core(&cwd).await?;
            return Ok(());
        }
        let (observation, ref_name, is_repo) = self.read_head_branch(&cwd).await?;
        self.publish_branch(&cwd, ref_name, is_repo, observation);
        let this = self.clone();
        tokio::spawn(async move {
            let _ = this.refresh_branch_core(&cwd).await;
        });
        Ok(())
    }

    /// A checkout seen by the HEAD watch: publish the branch, then reconcile detailed status.
    async fn on_head_event(&self, cwd: &str) -> Result<(), GitCommandError> {
        if lock(&self.state).detailed.contains_key(cwd) {
            let (observation, ref_name, is_repo) = self.read_head_branch(cwd).await?;
            self.publish_branch(cwd, ref_name, is_repo, observation);
            let has_remote = lock(&self.state)
                .cache
                .get(cwd)
                .is_some_and(|c| c.remote.is_some());
            if has_remote {
                let guard = keyed(&self.remote_locks, cwd);
                let _held = guard.lock().await;
                let (remote, refreshed_local, _) = self.read_remote(cwd, false, false).await?;
                if !refreshed_local {
                    self.refresh_local_core(cwd).await?;
                }
                self.update_cached_remote(cwd, remote, true);
            } else {
                self.refresh_local_core(cwd).await?;
            }
            Ok(())
        } else {
            self.refresh_branch_core(cwd).await.map(|_| ())
        }
    }

    fn retain_head_watcher(self: &Arc<Self>, cwd: &str) {
        let mut state = lock(&self.state);
        if let Some(existing) = state.head_watchers.get_mut(cwd)
            && !existing.task.is_finished()
        {
            existing.count += 1;
            return;
        }
        let count = state.head_watchers.get(cwd).map_or(0, |r| r.count) + 1;
        let this = self.clone();
        let watched = cwd.to_owned();
        let task = tokio::spawn(async move { this.watch_head(watched).await });
        state
            .head_watchers
            .insert(cwd.to_owned(), Retained { count, task });
    }

    fn release_head_watcher(&self, cwd: &str) {
        let mut state = lock(&self.state);
        if let Some(existing) = state.head_watchers.get_mut(cwd) {
            existing.count -= 1;
            if existing.count == 0
                && let Some(retained) = state.head_watchers.remove(cwd)
            {
                retained.task.abort();
            }
        }
    }

    /// Watches the folder holding HEAD (git replaces HEAD by renaming HEAD.lock) and reacts to
    /// HEAD, index and a removed HEAD.lock; a plain folder waits for its `.git` first.
    async fn watch_head(self: Arc<Self>, cwd: String) {
        use notify::Watcher;
        let Some((mut watcher, mut rx)) = change_watcher() else {
            return;
        };
        let head = match driver::head_path(&cwd).await {
            Some(head) => head,
            None => {
                if watcher
                    .watch(
                        std::path::Path::new(&cwd),
                        notify::RecursiveMode::NonRecursive,
                    )
                    .is_err()
                {
                    return;
                }
                loop {
                    if let Some(head) = driver::head_path(&cwd).await {
                        let _ = watcher.unwatch(std::path::Path::new(&cwd));
                        let _ = self.on_head_event(&cwd).await;
                        break head;
                    }
                    if rx.recv().await.is_none() {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        };
        let directory = crate::workspace::paths::dirname(&head);
        if watcher
            .watch(
                std::path::Path::new(&directory),
                notify::RecursiveMode::NonRecursive,
            )
            .is_err()
        {
            return;
        }
        // Reftable repos keep a static HEAD placeholder and replace tables.list (and commondir's
        // in worktrees).
        let reftable = crate::workspace::paths::join(&[&directory, "reftable"]);
        if std::path::Path::new(&reftable).is_dir() {
            let _ = watcher.watch(
                std::path::Path::new(&reftable),
                notify::RecursiveMode::NonRecursive,
            );
            let common =
                std::fs::read_to_string(crate::workspace::paths::join(&[&directory, "commondir"]))
                    .ok()
                    .map(|value| value.trim().to_owned())
                    .filter(|value| !value.is_empty())
                    .map(|value| {
                        crate::workspace::paths::resolve(&[&directory, &value, "reftable"])
                    });
            if let Some(common) = common.filter(|c| *c != reftable)
                && std::path::Path::new(&common).is_dir()
            {
                let _ = watcher.watch(
                    std::path::Path::new(&common),
                    notify::RecursiveMode::NonRecursive,
                );
            }
        }
        while let Some(event) = rx.recv().await {
            let relevant = event.paths.iter().any(|p| {
                let name = p
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                name == "HEAD"
                    || name == "index"
                    || (name == "HEAD.lock" && event.kind.is_remove())
                    || (name == "tables.list" && !event.kind.is_remove())
            });
            if !relevant {
                continue;
            }
            // A rebase moves HEAD many times; one refresh covers whatever arrived meanwhile.
            while rx.try_recv().is_ok() {}
            let mut delay = Duration::from_secs(1);
            while self.on_head_event(&cwd).await.is_err() {
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(30));
            }
        }
    }

    fn retain_poller(self: &Arc<Self>, cwd: &str, refresh_immediately: bool) {
        let mut state = lock(&self.state);
        if let Some(existing) = state.pollers.get_mut(cwd) {
            existing.count += 1;
            return;
        }
        let this = self.clone();
        let polled = cwd.to_owned();
        let task = tokio::spawn(async move { this.poll(polled, refresh_immediately).await });
        state
            .pollers
            .insert(cwd.to_owned(), Retained { count: 1, task });
    }

    fn release_poller(&self, cwd: &str) {
        let mut state = lock(&self.state);
        if let Some(existing) = state.pollers.get_mut(cwd) {
            existing.count -= 1;
            if existing.count == 0
                && let Some(retained) = state.pollers.remove(cwd)
            {
                retained.task.abort();
                state.activity.remove(cwd);
            }
        }
    }

    /// `makeRemoteRefreshLoop`.
    async fn poll(self: Arc<Self>, cwd: String, refresh_immediately: bool) {
        let mut needs_initial = refresh_immediately;
        let mut failures = 0u32;
        let (mut streak, mut ticks, mut seen_activity) = (0u32, 0u64, 0u64);
        let mut last_digest = None;
        if !needs_initial {
            let interval = self.fetch_interval();
            tokio::time::sleep(if interval.is_zero() {
                DEFAULT_FETCH_INTERVAL
            } else {
                interval
            })
            .await;
        }
        lock(&self.state).activity.insert(cwd.clone(), 0);
        loop {
            let configured = self.fetch_interval();
            let active = if configured.is_zero() {
                DEFAULT_FETCH_INTERVAL
            } else {
                configured
            };
            let mut delay = active;
            let run = if configured.is_zero() && !needs_initial {
                false
            } else {
                ticks += 1;
                let max_idle =
                    (IDLE_POLL_MAX_DELAY.as_millis() / active.as_millis().max(1)).max(1) as u64;
                let activity = lock(&self.state).activity.get(&cwd).copied().unwrap_or(0);
                needs_initial
                    || activity != seen_activity
                    || ticks >= 2u64.saturating_pow(streak).min(max_idle)
            };
            // Only a client lease on this folder (in the foreground, unless the profile is
            // performance) keeps fetching after the first refresh.
            let run = run && (needs_initial || self.leased(&cwd));
            if run {
                let result = self
                    .refresh_remote_status(&cwd, !configured.is_zero(), &mut last_digest)
                    .await;
                if let Err(error) = &result {
                    eprintln!(
                        "vcs: remote status poll failed for {cwd}: {}",
                        error.message()
                    );
                }
                let activity = lock(&self.state).activity.get(&cwd).copied().unwrap_or(0);
                if result.is_ok() {
                    needs_initial = false;
                    failures = 0;
                    streak = if activity == seen_activity {
                        (streak + 1).min(30)
                    } else {
                        0
                    };
                } else {
                    streak = 0;
                    failures += 1;
                    let backoff = Duration::from_secs(30)
                        .saturating_mul(2u32.saturating_pow(failures - 1))
                        .min(Duration::from_secs(15 * 60));
                    delay = backoff.max(active);
                }
                ticks = 0;
                seen_activity = activity;
            }
            tokio::time::sleep(delay).await;
        }
    }

    /// `subscribeVcsStatus`.
    pub async fn stream_status(
        self: &Arc<Self>,
        raw_cwd: &str,
        include_remote: bool,
        omit_files: bool,
    ) -> Result<mpsc::Receiver<Vec<Value>>, GitCommandError> {
        let cwd = normalize_cwd(raw_cwd);
        let first = {
            let mut state = lock(&self.state);
            let count = state.detailed.entry(cwd.clone()).or_default();
            *count += 1;
            *count == 1
        };
        if include_remote {
            self.retain_demand(&cwd);
        }
        let mut changes = self.changes.subscribe();
        self.retain_head_watcher(&cwd);
        let release = {
            let this = self.clone();
            let cwd = cwd.clone();
            move || {
                {
                    let mut state = lock(&this.state);
                    if let Some(count) = state.detailed.get_mut(&cwd) {
                        *count -= 1;
                        if *count == 0 {
                            state.detailed.remove(&cwd);
                        }
                    }
                }
                if include_remote {
                    this.release_demand(&cwd);
                    this.release_poller(&cwd);
                }
                this.release_head_watcher(&cwd);
            }
        };
        let loaded = match self.get_or_load_local(&cwd, first).await {
            Ok(local) => local,
            Err(error) => {
                if include_remote {
                    // The poller was never retained; release only what was taken.
                    let mut state = lock(&self.state);
                    if let Some(count) = state.detailed.get_mut(&cwd) {
                        *count -= 1;
                        if *count == 0 {
                            state.detailed.remove(&cwd);
                        }
                    }
                    drop(state);
                    self.release_demand(&cwd);
                    self.release_head_watcher(&cwd);
                } else {
                    release();
                }
                return Err(error);
            }
        };
        let (snapshot_revision, cached) = {
            let state = lock(&self.state);
            (state.status_revision, state.cache.get(&cwd).cloned())
        };
        let mut latest_local = cached
            .as_ref()
            .and_then(|c| c.local.as_ref().map(|l| l.value.clone()))
            .unwrap_or(loaded);
        let mut latest_remote = cached
            .as_ref()
            .and_then(|c| c.remote.as_ref().map(|r| r.value.clone()))
            .unwrap_or(Value::Null);
        if include_remote {
            self.retain_poller(&cwd, cached.as_ref().is_none_or(|c| c.remote.is_none()));
        }
        let (tx, rx) = mpsc::channel::<Vec<Value>>(MAX_PENDING_CHANGES);
        let snapshot = json!({"_tag": "snapshot", "local": project_local(&latest_local, omit_files), "remote": latest_remote});
        let _ = tx.try_send(vec![snapshot]);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = tx.closed() => break,
                    change = changes.recv() => match change {
                        Ok(first) => {
                            // Changes already waiting go out in one chunk, as Effect streams do.
                            let mut batch = Vec::new();
                            let mut next = Some(first);
                            while let Some(change) = next.take() {
                                if change.cwd == cwd && change.revision > snapshot_revision {
                                    match change.event["_tag"].as_str() {
                                        Some("localUpdated") => latest_local = change.event["local"].clone(),
                                        Some("remoteUpdated") => latest_remote = change.event["remote"].clone(),
                                        _ => {}
                                    }
                                    batch.push(project_event(&change.event, omit_files));
                                }
                                next = changes.try_recv().ok();
                            }
                            if !batch.is_empty() && tx.send(batch).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            let mut catch_up = vec![
                                json!({"_tag": "remoteUpdated", "remote": null}),
                                json!({"_tag": "localUpdated", "local": project_local(&latest_local, omit_files)}),
                            ];
                            if !latest_remote.is_null() {
                                catch_up.push(json!({"_tag": "remoteUpdated", "remote": latest_remote}));
                            }
                            if tx.send(catch_up).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    },
                }
            }
            release();
        });
        Ok(rx)
    }

    /// `subscribeVcsBranch`.
    pub async fn stream_branch(
        self: &Arc<Self>,
        raw_cwd: &str,
    ) -> Result<mpsc::Receiver<Vec<Value>>, GitCommandError> {
        let cwd = normalize_cwd(raw_cwd);
        let mut changes = self.branch_changes.subscribe();
        self.retain_head_watcher(&cwd);
        let (ref_name, is_repo, revision) = match self.refresh_branch_core(&cwd).await {
            Ok(branch) => branch,
            Err(error) => {
                self.release_head_watcher(&cwd);
                return Err(error);
            }
        };
        let (tx, rx) = mpsc::channel::<Vec<Value>>(MAX_PENDING_CHANGES);
        let mut last = (ref_name.clone(), is_repo);
        let _ = tx.try_send(vec![json!({"refName": ref_name, "isRepo": is_repo})]);
        let this = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = tx.closed() => break,
                    change = changes.recv() => {
                        let next = match change {
                            Ok(change) if change.cwd == cwd && change.revision > revision => (change.ref_name, change.is_repo),
                            Ok(_) => continue,
                            Err(broadcast::error::RecvError::Lagged(_)) => {
                                let state = lock(&this.state);
                                match state.branches.get(&cwd) {
                                    Some(b) => (b.ref_name.clone(), b.is_repo),
                                    None => continue,
                                }
                            }
                            Err(broadcast::error::RecvError::Closed) => break,
                        };
                        if next == last {
                            continue;
                        }
                        last = next.clone();
                        if tx.send(vec![json!({"refName": next.0, "isRepo": next.1})]).await.is_err() {
                            break;
                        }
                    }
                }
            }
            this.release_head_watcher(&cwd);
        });
        Ok(rx)
    }
}

/// Without reads, which count as events too: git opening HEAD would start the next refresh.
fn change_watcher() -> Option<(
    notify::RecommendedWatcher,
    mpsc::UnboundedReceiver<notify::Event>,
)> {
    let (tx, events) = mpsc::unbounded_channel();
    let watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        if let Ok(event) = event
            && !event.kind.is_access()
        {
            let _ = tx.send(event);
        }
    });
    Some((watcher.ok()?, events))
}

#[cfg(test)]
mod tests {
    use notify::Watcher;

    #[tokio::test]
    async fn reading_head_is_no_change() {
        let folder = tempfile::tempdir().unwrap();
        let head = folder.path().join("HEAD");
        std::fs::write(&head, "ref: refs/heads/main\n").unwrap();
        let (mut watcher, mut events) = super::change_watcher().unwrap();
        watcher
            .watch(folder.path(), notify::RecursiveMode::NonRecursive)
            .unwrap();
        std::fs::read(&head).unwrap();
        std::fs::remove_file(&head).unwrap();
        let first = events.recv().await.unwrap();
        assert!(first.kind.is_remove(), "{first:?}");
    }
}
