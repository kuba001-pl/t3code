//! What one Codex app-server keeps beside its turns: how its threads were loaded, the account's
//! rate limits, what the person allowed for the session, and MCP Apps being read.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::watch;

use super::acp::{AcpError, Inbound};
use super::codex::{
    CodexSession, Loaded, SettledTurn, settle_exited_commands, thread_config, write_by_thread,
};
use super::codex_adapter::{CodexTurn, Pending, PendingKind};
use super::codex_failure::{changed_windows, merge_limits, reset_at};
use super::codex_items::{APP_READ, readable_app};
use super::codex_rewind::is_archived_error;
use super::codex_start::{background_compaction, config_read};
use super::{Engine, Providers, lock};
use crate::host::assets::store;
use crate::orchestration::str_field;
use crate::time::now_iso;

/// `MCP_APP_CAPTURE_TIMEOUT`.
const APP_CAPTURE_TIMEOUT: Duration = Duration::from_secs(20);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(10);

/// The names a thread override can address: Codex splits its keys on every dot
/// (`codexMcpServerNames`).
fn server_names(codex_config: &Value) -> HashSet<String> {
    codex_config["mcp_servers"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(name, server)| !name.contains('.') && server.is_object())
        .map(|(name, _)| name.clone())
        .collect()
}

/// `/\bthread \S+ is closing\b/i`.
fn is_closing_error(message: &str) -> bool {
    let words: Vec<String> = message.split_whitespace().map(str::to_lowercase).collect();
    words
        .windows(4)
        .any(|words| words[0] == "thread" && words[2] == "is" && words[3].starts_with("closing"))
}

/// The approvals an answer can hold for the whole session, with their legacy forms.
fn session_approval(method: &str) -> Option<(&'static str, &'static str)> {
    match method {
        "item/commandExecution/requestApproval" => Some(("command", "acceptForSession")),
        "item/fileChange/requestApproval" => Some(("file-change", "acceptForSession")),
        "execCommandApproval" => Some(("command", "approved_for_session")),
        "applyPatchApproval" => Some(("file-change", "approved_for_session")),
        _ => None,
    }
}

impl CodexSession {
    pub(super) fn inject(&self, message: Inbound) {
        let _ = self.injected.send(message);
    }

    /// `recordLoad`: a load in place adds servers but cannot change background compaction.
    pub(super) fn record_load(&self, native: &str, codex_config: &Value, compaction: bool) {
        let mut loaded = lock(&self.loaded);
        let load = loaded.entry(native.to_owned()).or_insert_with(|| Loaded {
            compaction,
            ..Loaded::default()
        });
        load.servers.extend(server_names(codex_config));
    }

    pub(super) fn is_stale(&self, native: &str, codex_config: &Value, compaction: bool) -> bool {
        let names = server_names(codex_config);
        lock(&self.loaded)
            .get(native)
            .is_some_and(|load| load.compaction != compaction || !load.servers.is_subset(&names))
    }

    /// `unsubscribeNativeThread`: Codex refuses a resume until it has closed the thread.
    pub(super) async fn unsubscribe(&self, native: &str) -> Result<(), AcpError> {
        let pending = {
            let mut closing = lock(&self.closing);
            let pending = closing.contains_key(native);
            closing
                .entry(native.to_owned())
                .or_insert_with(|| watch::Sender::new(()));
            pending
        };
        let answer = self
            .client
            .request("thread/unsubscribe", json!({"threadId": native}))
            .await?;
        if answer["status"] == "notLoaded" || (answer["status"] == "notSubscribed" && !pending) {
            lock(&self.closing).remove(native);
        }
        lock(&self.loaded).remove(native);
        Ok(())
    }

    /// `unsubscribe`, then Codex's own word that it closed the thread.
    pub(super) async fn unsubscribe_and_await_closed(&self, native: &str) -> Result<(), AcpError> {
        self.unsubscribe(native).await?;
        let closed = lock(&self.closing)
            .get(native)
            .map(watch::Sender::subscribe);
        if let Some(mut closed) = closed {
            // Closing the thread drops its sender.
            let _ = closed.changed().await;
        }
        Ok(())
    }

    /// `resumeNativeThread`: an archived thread is unarchived, and one Codex still closes is
    /// waited for.
    pub(super) async fn resume_thread(
        &self,
        native: &str,
        params: Value,
        codex_config: &Value,
        compaction: bool,
    ) -> Result<(), AcpError> {
        let resume = || self.client.request("thread/resume", params.clone());
        let resumed = match resume().await {
            Err(AcpError::Rpc { message, .. }) if is_archived_error(&message) => {
                self.client
                    .request("thread/unarchive", json!({"threadId": native}))
                    .await?;
                resume().await?
            }
            Err(AcpError::Rpc { message, .. }) if is_closing_error(&message) => {
                let closed = lock(&self.closing)
                    .get(native)
                    .map(watch::Sender::subscribe);
                if let Some(mut closed) = closed {
                    let _ = tokio::time::timeout(CLOSE_TIMEOUT, closed.changed()).await;
                }
                resume().await?
            }
            resumed => resumed?,
        };
        self.record_load(native, codex_config, compaction);
        // A resume applies new settings without sending thread/settings/updated.
        if resumed["thread"]["id"] == native {
            lock(&self.reported).settings(native, resumed["model"].as_str());
        }
        Ok(())
    }

    /// Loads a thread Codex unloaded, with its own saved settings: the session's model and folder
    /// belong to whichever thread opened this app-server.
    pub(super) async fn load_idle(
        &self,
        providers: &Providers,
        thread_id: &str,
        native: &str,
    ) -> Result<(), AcpError> {
        // Codex resumes in the thread's saved folder, whose project config can add servers.
        let read = self.client.request(
            "thread/read",
            json!({"threadId": native, "includeTurns": false}),
        );
        let read = tokio::time::timeout(Duration::from_secs(10), read).await;
        let read = read.ok().and_then(Result::ok).unwrap_or_default();
        let codex_config = config_read(&self.client(), &read["thread"]["cwd"]).await;
        let compaction = background_compaction(providers);
        let mcp = providers.mcp.read(thread_id);
        let config = thread_config(thread_id, None, &codex_config, mcp.as_ref(), compaction);
        let params = json!({"threadId": native, "excludeTurns": true, "config": config});
        self.resume_thread(native, params, &codex_config, compaction)
            .await
    }

    /// `thread/closed`: the thread's terminals ended with it, without a word about their commands.
    pub(super) async fn on_closed(&self, providers: &Providers, params: &Value) {
        let Some(native) = params["threadId"].as_str() else {
            return;
        };
        lock(&self.closing).remove(native);
        lock(&self.loaded).remove(native);
        self.goals.end_orphan(native, None);
        let mut events = Vec::new();
        lock(&self.settled_turns).retain(|_, settled| {
            if settled.native_thread_id != native {
                return true;
            }
            let running: Vec<String> = settled
                .turn
                .running_commands()
                .into_iter()
                .map(|(id, _)| id)
                .collect();
            events.extend(settled.turn.close_commands(&running, "interrupted"));
            settled.turn.has_background_work()
        });
        let _ = write_by_thread(providers.engine(), events).await;
    }

    /// Keeps a finished turn whose commands, images or apps are not done.
    pub(super) fn retain_background(
        self: &Arc<Self>,
        engine: &Arc<Engine>,
        native: &str,
        turn: CodexTurn,
    ) {
        if !turn.has_background_work() {
            return;
        }
        let runs_commands = !turn.running_commands().is_empty();
        let native_turn = turn.ctx.native_turn_id.clone();
        lock(&self.settled_turns).insert(
            native_turn.clone(),
            SettledTurn {
                native_thread_id: native.to_owned(),
                turn,
                unknown: HashSet::new(),
                offered: HashSet::new(),
            },
        );
        if runs_commands {
            tokio::spawn(settle_exited_commands(
                engine.clone(),
                self.clone(),
                native.to_owned(),
                native_turn,
            ));
        }
    }

    /// `account/rateLimits/updated`: a failed run that waits for the limit learns when it resets,
    /// and the provider's usage moves with every turn.
    pub(super) async fn on_rate_limits(&self, providers: &Providers, params: &Value) {
        let update = &params["rateLimits"];
        let (previous, snapshot) = {
            let mut limits = lock(&self.limits);
            let previous = limits.clone();
            merge_limits(&mut limits, update);
            (previous, limits.clone())
        };
        let mut rows = Vec::new();
        for row in lock(&self.limited).values_mut() {
            let failure = &row.payload["failure"];
            if !failure["resetAt"].is_null() {
                continue;
            }
            let Some(reset) = reset_at(failure, &snapshot) else {
                continue;
            };
            let now = now_iso();
            row.payload["failure"]["resetAt"] = json!(reset);
            row.payload["updatedAt"] = json!(now);
            row.occurred_at = now;
            rows.push(row.clone());
        }
        let _ = write_by_thread(providers.engine(), rows).await;
        let windows = changed_windows(update, &previous);
        if !windows.is_empty() {
            providers.status.apply_usage(&self.instance_id(), windows);
        }
    }

    /// `readUsageLimitReset`: a run's first request can be refused before Codex pushed a limit.
    pub(super) async fn read_limits(&self, sent: &Value) {
        let read = self.client.request("account/rateLimits/read", Value::Null);
        let Ok(Ok(read)) = tokio::time::timeout(Duration::from_secs(10), read).await else {
            eprintln!("codex: usage limit reset not read");
            return;
        };
        let by_id = &read["rateLimitsByLimitId"]["codex"];
        let limits = if by_id.is_null() {
            &read["rateLimits"]
        } else {
            by_id
        };
        let mut current = lock(&self.limits);
        // A report that landed during the read is newer.
        if *current == *sent {
            merge_limits(&mut current, limits);
        }
    }

    pub(super) fn instance_id(&self) -> String {
        str_field(&lock(&self.payload), "providerInstanceId")
            .unwrap_or_default()
            .to_owned()
    }

    /// The answer an approval gets without asking: Full access runs what Codex deems dangerous,
    /// and the person can have allowed the kind for the session. A managed network's asks enforce
    /// the user's allowlist, so they always ask.
    pub(super) fn standing_answer(
        &self,
        runtime_mode: &str,
        method: &str,
        params: &Value,
    ) -> Option<Value> {
        let (kind, answer) = session_approval(method)?;
        let network = !params["networkApprovalContext"].is_null()
            || params["proposedNetworkPolicyAmendments"]
                .as_array()
                .is_some_and(|amendments| !amendments.is_empty());
        if method == "item/commandExecution/requestApproval"
            && runtime_mode == "full-access"
            && !network
        {
            return Some(json!({"decision": "accept"}));
        }
        let native = asking_thread(params)?;
        lock(&self.approvals)
            .get(native)
            .is_some_and(|(mode, kinds)| mode == runtime_mode && kinds.contains(kind))
            .then(|| json!({"decision": answer}))
    }

    /// The person allowed this kind of request for the session.
    pub(super) fn allow(&self, pending: &Pending) {
        let Some((native, runtime_mode)) = &pending.asked_in else {
            return;
        };
        let kind = match (&pending.kind, str_field(&pending.request, "kind")) {
            (PendingKind::Approval | PendingKind::LegacyApproval, Some("command")) => "command",
            (PendingKind::Approval | PendingKind::LegacyApproval, Some("file-change")) => {
                "file-change"
            }
            _ => return,
        };
        let mut approvals = lock(&self.approvals);
        let (mode, kinds) = approvals
            .entry(native.clone())
            .or_insert_with(|| (runtime_mode.clone(), HashSet::new()));
        if mode == runtime_mode {
            kinds.insert(kind);
        }
    }

    /// `endSessionApprovalsOnModeChange`.
    pub(super) fn end_approvals(&self, native: &str, runtime_mode: &str) {
        lock(&self.approvals).retain(|thread, (mode, _)| thread != native || mode == runtime_mode);
    }

    /// `captureMcpApp`: reads the page a finished call shows; the call's row waits for it.
    pub(super) fn capture_app(self: &Arc<Self>, providers: &Arc<Providers>, params: &Value) {
        let item = &params["item"];
        let (Some(uri), Some(turn), Some(native)) = (
            readable_app(item).map(str::to_owned),
            str_field(params, "turnId"),
            str_field(params, "threadId"),
        ) else {
            return;
        };
        let thread = self
            .turn_thread(turn)
            .or_else(|| lock(&self.phase).app_by_native.get(native).cloned())
            .unwrap_or_default();
        let attachments = providers.engine().config.attachments_dir();
        let (server, tool) = (item["server"].clone(), item["tool"].clone());
        let mut read = json!({"threadId": native, "turnId": turn, "itemId": item["id"],
            "app": null, "file": null});
        let session = self.clone();
        tokio::spawn(async move {
            let request = json!({"threadId": read["threadId"], "server": server, "uri": uri});
            let answer = session.client.request("mcpServer/resource/read", request);
            match tokio::time::timeout(APP_CAPTURE_TIMEOUT, answer).await {
                Ok(Ok(answer)) => {
                    let app = super::mcp_app::snapshot(
                        &attachments,
                        &thread,
                        server.as_str().unwrap_or_default(),
                        tool.as_str().unwrap_or_default(),
                        &uri,
                        &answer["contents"],
                    );
                    if let Some(app) = app {
                        let id = app["attachmentId"].as_str().unwrap_or_default();
                        read["file"] =
                            json!(store::resolve_relative(&attachments, &format!("{id}.html")));
                        read["app"] = app;
                    }
                }
                Ok(Err(error)) => eprintln!("mcp app not read: server={server} {error}"),
                Err(_) => eprintln!("mcp app not read in time: server={server}"),
            }
            session.inject(Inbound::Notification {
                method: APP_READ.to_owned(),
                params: read,
            });
        });
    }

    /// A person stops one command; its end is not news to the agent (`onCommandStop`). A running
    /// turn's command counts too, as it can outlive the turn.
    pub(super) fn stop_command(&self, item_id: &str) {
        let left_running = lock(&self.settled_turns).values().any(|settled| {
            let commands = settled.turn.running_commands();
            commands.iter().any(|(id, _)| id == item_id)
        });
        if left_running || !lock(&self.turns).is_empty() {
            lock(&self.stopped_commands).insert(item_id.to_owned());
        }
    }

    pub(super) fn keep_command(&self, item_id: &str) {
        lock(&self.stopped_commands).remove(item_id);
    }
}

/// The native thread an approval came from; older app-servers name the conversation.
pub(super) fn asking_thread(params: &Value) -> Option<&str> {
    params["threadId"]
        .as_str()
        .or_else(|| params["conversationId"].as_str())
}
