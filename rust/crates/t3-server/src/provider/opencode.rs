//! OpenCode 2 sessions (`packages/provider-opencode/src/server/v2/adapter.ts`, `openSession`): one
//! shared provider session per instance over the instance's `opencode serve` (`opencode_server.rs`)
//! and one OpenCode session per thread. The threads' turns, subagents and background work live in
//! the session's graph (`opencode_graph.rs`), which takes the server's events in order.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, watch};

use super::mcp::McpLease;
use super::opencode_adapter::{self as adapter, Ctx, DRIVER, OcTurn};
use super::opencode_goals::Goal;
use super::opencode_graph::{self as graph, Begin, Graph, Interrupted, Quiet};
use super::opencode_server::{self as server, Conn, HttpError, location, with_nulls};
use super::{
    ProviderError, Providers, RunStartContext, begin_run, canonical_session, failed, instructions,
    lock, read_payload, run_settled, session_events,
};
use crate::host::local_servers::has_agent_server_for_threads;
use crate::orchestration::goal_command::{self, GoalCommand};
use crate::orchestration::ids;
use crate::orchestration::sink::Event;
use crate::time::now_iso;

const INSTRUCTIONS_KEY: &str = "t3-code";
pub(super) const INTERRUPT_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const INVENTORY_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const REQUEST_REPLY_TIMEOUT: Duration = Duration::from_secs(10);
const RECONNECT_ATTEMPTS: usize = 5;
const EXIT_SETTLE: Duration = Duration::from_millis(50);
const RECONNECT_DELAY: Duration = Duration::from_secs(2);
const RECONNECT_WAIT: Duration = Duration::from_secs(30);
const RECONCILE_TIMEOUT: Duration = Duration::from_secs(15);
/// Marks a command's provider turn: the history cursor before it.
pub(super) const COMMAND_CURSOR: &str = "command-cursor:";
const MCP_TOOL_RELOAD_SETTLE: Duration = Duration::from_millis(250);
const BACKGROUND_WAIT_NOTE: &str = "To wait for a background shell you started (tests, a build), call `t3_background_wait` with `taskIds: [\"<shellId>\"]` before you end your turn. If it ends only after the user acts, such as approving a sign-in link you sent, also pass `needsUserAction: true`. Do not mark work you leave running, or PRs.";
/// Prompt rejections OpenCode answers before it queues anything, so no execution end follows.
const CLEAR_PROMPT_REJECTIONS: [&str; 5] = [
    "InvalidRequestError",
    "ConflictError",
    "UnauthorizedError",
    "CommandNotFoundError",
    "SkillNotFoundError",
];
const STREAM_LOST: &str = "The OpenCode event stream was lost and could not reconnect.";
const SESSION_GONE: &str =
    "The OpenCode session no longer exists. Send the message again to continue in a new session.";
pub(super) const UNANSWERED: &str = "OpenCode is waiting on a request T3 Code couldn't answer.";
const STILL_STOPPING: &str =
    "OpenCode is still stopping the previous turn. Send the message again in a moment.";
const DISMISSED: &str = "The user dismissed this question. Continue without an answer.";

/// A model's context window and variants as one directory's catalog lists them.
#[derive(Default)]
struct Catalog {
    windows: HashMap<String, i64>,
    variants: HashMap<String, HashSet<String>>,
}

/// `ThreadState`: one OpenCode session bound to an app thread, a subagent's included.
pub(super) struct ThreadState {
    pub(super) session_id: String,
    pub(super) app_thread_id: String,
    pub(super) directory: String,
    pub(super) agent: String,
    pub(super) model: Option<Value>,
    pub(super) rules: Option<Value>,
    grants: Vec<Value>,
    /// Folders the session may use besides its own (`policy.workspace.extraRoots`).
    pub(super) extra_roots: Vec<String>,
    instructions: Option<String>,
    title: Option<String>,
    /// T3's MCP server as registered: name, directory and credential.
    mcp: Option<(String, String, String)>,
    /// The user's servers as registered for this thread: name and directory (`userMcp`).
    user_mcp: Vec<(String, String)>,
    /// The running turn's provider turn id.
    pub(super) active: Option<String>,
    pub(super) stranded_steers: Vec<String>,
    /// A stopped run whose end may still arrive; its end is swallowed.
    pub(super) unsettled: bool,
    /// That run started, so the next start is another one's.
    pub(super) unsettled_started: bool,
    /// What the session last loaded the thread for (`providerThreadLoadKey`); a turn with the
    /// same key skips the reload.
    loaded_key: Option<String>,
    /// A forked session's own provider thread id, which its items and snapshots carry until the
    /// thread is loaded again; the run keeps the id it was created with.
    own_thread_id: Option<String>,
    pub(super) goal: Goal,
}

pub struct OcSession {
    pub(super) me: Weak<OcSession>,
    pub(super) providers: Weak<Providers>,
    pub(super) instance_id: String,
    pub(super) provider_session_id: String,
    conn: Mutex<Arc<Conn>>,
    payload: Mutex<Value>,
    pub(super) graph: tokio::sync::Mutex<Graph>,
    threads: Mutex<HashMap<String, Arc<Mutex<ThreadState>>>>,
    /// App threads bound to this session, in bind order.
    bound: Mutex<Vec<String>>,
    gates: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Sessions whose failed rollback may still be staged.
    staged_reverts: Mutex<HashSet<String>>,
    catalogs: Mutex<HashMap<String, Catalog>>,
    agent_rules: Mutex<HashMap<String, HashMap<String, Vec<Value>>>>,
    leases: Mutex<HashMap<String, McpLease>>,
    /// The threads' MCP sessions, for the user's tools in their rules.
    mcp: Arc<super::mcp::McpSessions>,
    router: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Set while the event stream is down and being reconnected.
    stream_lost: watch::Sender<bool>,
    last_activity: Mutex<tokio::time::Instant>,
    gone: AtomicBool,
}

#[derive(Default)]
pub struct Sessions {
    by_id: tokio::sync::Mutex<HashMap<String, Arc<OcSession>>>,
    /// Sessions of the instances that run OpenCode 1.x.
    pub(super) v1: super::opencode1::Sessions,
}

fn rule(action: &str, effect: &str) -> Value {
    json!({"action": action, "resource": "*", "effect": effect})
}

fn digest(thread_id: &str) -> String {
    Sha256::digest(thread_id.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// `t3McpServerName`.
fn mcp_server_name(thread_id: &str) -> String {
    format!("t3-code-{}", &digest(thread_id)[..16])
}

/// `userMcpServerPrefix`: each thread registers its own copies of the user's servers.
fn user_mcp_prefix(thread_id: &str) -> String {
    format!("t3u-{}", &digest(thread_id)[..8])
}

/// `UserToolRules`.
#[derive(Default)]
struct UserToolRules {
    /// Registered names of the thread's MCP servers.
    mcp_servers: Vec<String>,
    /// Registered names OpenCode may still hold that settings no longer give the thread.
    stale_mcp_servers: Vec<String>,
    disabled_skills: Vec<String>,
}

/// The patterns that cover the thread's other folders. A glob character in a path would allow
/// sibling folders too, so such a folder keeps asking.
pub(super) fn granted_folders(extra_roots: &[String]) -> impl Iterator<Item = String> {
    extra_roots
        .iter()
        .filter(|root| !root.contains(['*', '?']))
        .map(|root| format!("{}/*", root.strip_suffix('/').unwrap_or(root)))
}

/// `sessionRules`.
fn session_rules(
    (runtime_mode, interaction_mode): (&str, &str),
    extra_roots: &[String],
    paths: &[Value],
    grants: &[Value],
    mcp_name: &str,
    user: &UserToolRules,
) -> Value {
    let mut rules = if runtime_mode == "full-access" {
        vec![rule("*", "allow")]
    } else {
        vec![
            rule("shell", "ask"),
            rule(
                "edit",
                if runtime_mode == "auto-accept-edits" {
                    "allow"
                } else {
                    "ask"
                },
            ),
            rule("external_directory", "ask"),
        ]
    };
    if runtime_mode != "full-access" {
        // The thread's other folders count as workspace; `edit` still decides whether writes ask.
        rules.extend(granted_folders(extra_roots).map(
            |folder| json!({"action": "external_directory", "resource": folder, "effect": "allow"}),
        ));
        rules.extend(grants.iter().cloned());
    }
    if interaction_mode == "plan" {
        rules.push(rule("edit", "deny"));
    }
    rules.extend(paths.iter().cloned());
    rules.push(json!({"action": "t3-code-*", "resource": "*", "effect": "deny"}));
    rules.push(json!({"action": format!("{mcp_name}_*"), "resource": "*", "effect": "allow"}));
    rules.push(rule("t3u-*", "deny"));
    // Names may hold "_", so `docs_*` also matches `docs_wiki`'s tools: the longer pattern goes
    // last and wins.
    let mut named: Vec<Value> = user
        .mcp_servers
        .iter()
        .map(|name| rule(&format!("{name}_*"), "allow"))
        .chain(
            user.stale_mcp_servers
                .iter()
                .map(|name| rule(&format!("{name}_*"), "deny")),
        )
        .collect();
    named.sort_by_key(|entry| {
        entry["action"]
            .as_str()
            .map_or(0, |a| a.encode_utf16().count())
    });
    rules.extend(named);
    // Skills the user switched off follow every allow, including saved grants.
    rules.extend(
        user.disabled_skills
            .iter()
            .map(|name| json!({"action": "skill", "resource": name, "effect": "deny"})),
    );
    Value::Array(rules)
}

/// `sameRules`.
fn same_rules(left: Option<&Value>, right: &Value) -> bool {
    let (Some(Value::Array(left)), Value::Array(right)) = (left, right) else {
        return false;
    };
    left.len() == right.len()
        && left.iter().zip(right).all(|(left, right)| {
            left["action"] == right["action"]
                && left["resource"] == right["resource"]
                && left["effect"] == right["effect"]
        })
}

/// `agentPaths`.
fn agent_paths(rules: &Value) -> Vec<Value> {
    rules
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| {
            entry["effect"] == "allow"
                && entry["resource"] != "*"
                && (entry["action"] == "edit" || entry["action"] == "external_directory")
        })
        .map(|entry| json!({"action": entry["action"], "resource": entry["resource"], "effect": entry["effect"]}))
        .collect()
}

/// `modelRef`: the selection as OpenCode's model reference, `None` when it is not `provider/model`.
fn model_ref(selection: &Value, listed: Option<&HashSet<String>>) -> Option<Value> {
    let slug = selection["model"].as_str().unwrap_or_default().trim();
    let (provider, model) = slug.split_once('/')?;
    if provider.is_empty() || model.is_empty() {
        return None;
    }
    let selected = selection["options"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|option| option["id"] == "variant")
        .and_then(|option| option["value"].as_str())
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned);
    let variant = selected.filter(|variant| listed.is_none_or(|listed| listed.contains(variant)));
    let mut value = json!({"providerID": provider, "id": model});
    if let Some(variant) = variant {
        value["variant"] = json!(variant);
    }
    Some(value)
}

/// `sameModel`: a session created without a variant reports variant "default".
fn same_model(left: &Value, right: Option<&Value>) -> bool {
    let Some(right) = right else {
        return false;
    };
    let variant = |model: &Value| model["variant"].as_str().unwrap_or("default").to_owned();
    left["providerID"] == right["providerID"]
        && left["id"] == right["id"]
        && variant(left) == variant(right)
}

/// `withReportedModel`: the thread's metadata names the model OpenCode reports.
pub(super) fn with_reported_model(
    thread: &Value,
    model: &Value,
    instance_id: &str,
) -> Option<Value> {
    if !model.is_object() {
        return None;
    }
    let options = match model["variant"].as_str() {
        Some(variant) => json!([{"id": "variant", "value": variant}]),
        None => json!([]),
    };
    let selection = json!({
        "instanceId": instance_id,
        "model": format!(
            "{}/{}",
            model["providerID"].as_str().unwrap_or_default(),
            model["id"].as_str().unwrap_or_default()
        ),
        "options": options,
    });
    if thread["nativeMetadata"]["modelSelection"] == selection {
        return None;
    }
    let mut thread = thread.clone();
    let mut metadata = thread["nativeMetadata"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    metadata.insert("modelSelection".into(), selection);
    thread["nativeMetadata"] = Value::Object(metadata);
    Some(thread)
}

/// `promptFiles`: native images as `file://` URLs, only for a server sharing T3's attachments
/// folder and only for files that still exist (OpenCode rejects the whole prompt otherwise).
pub(super) fn prompt_files(conn: &Conn, attachments: &[Value], dir: &Path) -> Vec<Value> {
    if conn.external {
        return Vec::new();
    }
    attachments
        .iter()
        .filter(|attachment| super::attachments::is_native_image(attachment))
        .filter_map(|attachment| {
            let path = super::attachments::resolve_path(dir, attachment)?;
            if !path.exists() {
                return None;
            }
            let uri = url::Url::from_file_path(&path).ok()?;
            Some(json!({"uri": uri.as_str(), "name": attachment["name"]}))
        })
        .collect()
}

/// `SLASH_COMMAND_PATTERN`.
pub(super) fn starts_with_command(text: &str) -> bool {
    let slash = regex::Regex::new(r"^/[^\s/]+(?:\s|$)").expect("slash command");
    slash.is_match(text)
}

/// `trimMessageText`.
pub(super) fn trim_message_text(text: &str) -> String {
    let leading = regex::Regex::new(r"^\s*\n").expect("leading blank lines");
    let trimmed = leading.replace(text, "").trim_end().to_owned();
    let body = trimmed.trim_start().to_owned();
    if trimmed.contains('\n') && !starts_with_command(&body) {
        trimmed
    } else {
        body
    }
}

/// `sessionOfEvent`.
pub(super) fn session_of_event(event: &Value) -> Option<String> {
    if event["type"] == "form.created" {
        return event["data"]["form"]["sessionID"]
            .as_str()
            .map(str::to_owned);
    }
    event["data"]["sessionID"].as_str().map(str::to_owned)
}

/// `provider/model`.
pub(super) fn model_slug(model: &Value) -> String {
    format!(
        "{}/{}",
        model["providerID"].as_str().unwrap_or_default(),
        model["id"].as_str().unwrap_or_default()
    )
}

fn native_thread_scope(session_id: &str, instance_id: &str) -> String {
    format!(
        "provider:{DRIVER}:provider-instance:{}:native-thread:{}",
        ids::enc(instance_id),
        ids::enc(session_id)
    )
}

/// The provider thread of a subagent's OpenCode session.
pub(super) fn child_provider_thread_id(session_id: &str, instance_id: &str) -> String {
    format!(
        "provider-thread:{}",
        native_thread_scope(session_id, instance_id)
    )
}

/// The T3 thread that shows a subagent's OpenCode session.
pub(super) fn child_thread_id(session_id: &str, instance_id: &str) -> String {
    let scope = format!("thread:{}", native_thread_scope(session_id, instance_id));
    format!("thread:subagent:{}", &digest(&scope)[..16])
}

pub(super) fn agent_feedback(providers: &Providers) -> String {
    crate::server_config::read_settings(&providers.engine().config.settings_path())
        .get("agentFeedback")
        .and_then(|feedback| feedback.get("mode"))
        .and_then(Value::as_str)
        .unwrap_or("off")
        .to_owned()
}

pub(super) fn instance(providers: &Providers, instance_id: &str) -> Value {
    super::instance_entry(&providers.engine().config, instance_id)
}

pub(super) fn host_cwd() -> std::path::PathBuf {
    std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("/"))
}

pub(super) fn session_path(session_id: &str, rest: &str) -> String {
    format!(
        "/api/session/{}{rest}",
        url::form_urlencoded::byte_serialize(session_id.as_bytes()).collect::<String>()
    )
}

impl OcSession {
    /// The server connection, which a reconnect replaces.
    pub(super) fn conn(&self) -> Arc<Conn> {
        lock(&self.conn).clone()
    }

    pub(super) fn is_waiting(&self) -> bool {
        lock(&self.payload)["status"] == "waiting"
    }

    pub(super) fn thread_ids(&self) -> Vec<String> {
        lock(&self.threads).keys().cloned().collect()
    }

    pub(super) fn thread(&self, session_id: &str) -> Option<Arc<Mutex<ThreadState>>> {
        lock(&self.threads).get(session_id).cloned()
    }

    fn thread_for_app(&self, thread_id: &str) -> Option<Arc<Mutex<ThreadState>>> {
        lock(&self.threads)
            .values()
            .find(|state| lock(state).app_thread_id == thread_id)
            .cloned()
    }

    fn session_event(&self, thread_id: &str, payload: &Value) -> Event {
        Event::new(
            thread_id,
            "provider-session.updated",
            &now_iso(),
            canonical_session(payload.clone()),
        )
        .driver(Some(DRIVER))
        .instance(Some(&self.instance_id))
    }

    /// `setSessionStatus`: the record republished when its status changes, for `thread_id` here
    /// and for every other bound thread in its own commit.
    pub(super) fn set_status(&self, thread_id: &str, status: &str) -> Vec<Event> {
        let payload = {
            let mut payload = lock(&self.payload);
            if payload["status"] == status && payload["lastError"].is_null() {
                return Vec::new();
            }
            payload["status"] = json!(status);
            payload["lastError"] = Value::Null;
            payload["updatedAt"] = json!(now_iso());
            payload.clone()
        };
        let others: Vec<Event> = lock(&self.bound)
            .iter()
            .filter(|bound| *bound != thread_id)
            .map(|bound| self.session_event(bound, &payload))
            .collect();
        if !others.is_empty()
            && let Some(providers) = self.providers.upgrade()
        {
            tokio::spawn(async move {
                for event in others {
                    let _ = providers.engine().write(vec![event], Vec::new()).await;
                }
            });
        }
        vec![self.session_event(thread_id, &payload)]
    }

    /// `readModels`: the directory's catalog, kept once it lists anything.
    async fn read_models(&self, directory: &str) {
        let listed = tokio::time::timeout(
            INVENTORY_TIMEOUT,
            self.conn().get("/api/model", &location(directory)),
        )
        .await;
        let Ok(Ok(listed)) = listed else {
            return;
        };
        let models = listed["data"].as_array().cloned().unwrap_or_default();
        if models.is_empty() {
            return;
        }
        let mut catalog = Catalog::default();
        for model in models {
            let slug = format!(
                "{}/{}",
                model["providerID"].as_str().unwrap_or_default(),
                model["id"].as_str().unwrap_or_default()
            );
            if let Some(window) = model["limit"]["input"]
                .as_i64()
                .or_else(|| model["limit"]["context"].as_i64())
            {
                catalog.windows.insert(slug.clone(), window);
            }
            let variants = model["variants"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|variant| variant["id"].as_str().map(str::to_owned))
                .collect();
            catalog.variants.insert(slug, variants);
        }
        lock(&self.catalogs).insert(directory.trim_end_matches('/').to_owned(), catalog);
    }

    async fn read_models_once(&self, directory: &str) {
        let known = lock(&self.catalogs)
            .get(directory.trim_end_matches('/'))
            .is_some_and(|catalog| !catalog.windows.is_empty());
        if !known {
            self.read_models(directory).await;
        }
    }

    pub(super) fn window_of(&self, directory: &str, model: &str) -> Option<i64> {
        lock(&self.catalogs)
            .get(directory.trim_end_matches('/'))
            .and_then(|catalog| catalog.windows.get(model).copied())
    }

    fn listed_model_ref(&self, selection: &Value, directory: &str) -> Option<Value> {
        let catalogs = lock(&self.catalogs);
        let listed = catalogs
            .get(directory.trim_end_matches('/'))
            .and_then(|catalog| {
                catalog
                    .variants
                    .get(selection["model"].as_str().unwrap_or_default())
            });
        model_ref(selection, listed)
    }

    /// `pathsFor`: the agents' own path allows, read once per directory.
    async fn paths_for(&self, directory: &str, agents: &[&str]) -> Vec<Value> {
        let known = lock(&self.agent_rules).get(directory).cloned();
        let known = match known {
            Some(known) => known,
            None => {
                let listed = tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        if let Ok(list) = self.conn().get("/api/agent", &location(directory)).await
                            && list["data"].as_array().is_some_and(|data| !data.is_empty())
                        {
                            return list;
                        }
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                })
                .await;
                let Ok(listed) = listed else {
                    eprintln!("opencode: could not list agents; their path rules are skipped");
                    return Vec::new();
                };
                let known: HashMap<String, Vec<Value>> = listed["data"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|agent| {
                        Some((
                            agent["id"].as_str()?.to_owned(),
                            agent_paths(&agent["permissions"]),
                        ))
                    })
                    .collect();
                lock(&self.agent_rules).insert(directory.to_owned(), known.clone());
                known
            }
        };
        let mut seen = HashSet::new();
        let mut paths = Vec::new();
        for agent in agents {
            for entry in known.get(*agent).into_iter().flatten() {
                let key = format!("{}\u{0}{}", entry["action"], entry["resource"]);
                if seen.insert(key) {
                    paths.push(entry.clone());
                }
            }
        }
        paths
    }

    /// `rulesFor`.
    async fn rules_for(
        &self,
        directory: &str,
        agent: &str,
        (grants, extra_roots): (&[Value], &[String]),
        (runtime_mode, interaction_mode): (&str, &str),
        app_thread_id: &str,
        registered: &[(String, String)],
    ) -> Value {
        let plan = interaction_mode == "plan";
        let paths = if runtime_mode == "full-access" && !plan {
            Vec::new()
        } else if plan {
            self.paths_for(directory, &[agent, "plan"]).await
        } else {
            self.paths_for(directory, &[agent]).await
        };
        let tools = self
            .mcp
            .read(app_thread_id)
            .map(|config| config.tools)
            .unwrap_or_default();
        let mcp_servers: Vec<String> = if tools.servers.is_empty() {
            Vec::new()
        } else {
            let prefix = user_mcp_prefix(app_thread_id);
            tools
                .servers
                .iter()
                .map(|server| format!("{prefix}-{}", server["name"].as_str().unwrap_or_default()))
                .collect()
        };
        let user = UserToolRules {
            stale_mcp_servers: registered
                .iter()
                .map(|(name, _)| name.clone())
                .filter(|name| !mcp_servers.contains(name))
                .collect(),
            mcp_servers,
            disabled_skills: tools.disabled_skills,
        };
        session_rules(
            (runtime_mode, interaction_mode),
            extra_roots,
            &paths,
            grants,
            &mcp_server_name(app_thread_id),
            &user,
        )
    }

    /// `writeRules`.
    pub(super) async fn write_rules(
        &self,
        state: &Arc<Mutex<ThreadState>>,
        runtime_mode: &str,
        interaction_mode: &str,
    ) -> Result<(), HttpError> {
        let (directory, agent, grants, extra_roots, app_thread_id, session_id, current, registered) = {
            let state = lock(state);
            (
                state.directory.clone(),
                state.agent.clone(),
                state.grants.clone(),
                state.extra_roots.clone(),
                state.app_thread_id.clone(),
                state.session_id.clone(),
                state.rules.clone(),
                state.user_mcp.clone(),
            )
        };
        let rules = self
            .rules_for(
                &directory,
                &agent,
                (&grants, &extra_roots),
                (runtime_mode, interaction_mode),
                &app_thread_id,
                &registered,
            )
            .await;
        if !same_rules(current.as_ref(), &rules) {
            self.conn()
                .call(
                    reqwest::Method::PATCH,
                    &session_path(&session_id, ""),
                    &[],
                    Some(&with_nulls(
                        json!({"permissions": rules}),
                        &["metadata", "title"],
                    )),
                )
                .await?;
            lock(state).rules = Some(rules);
        }
        Ok(())
    }

    /// A subagent's session, registered like a thread's.
    pub(super) fn register_child(
        &self,
        session_id: &str,
        app_thread_id: &str,
        directory: &str,
    ) -> Arc<Mutex<ThreadState>> {
        self.thread(session_id)
            .unwrap_or_else(|| self.register(&json!({"id": session_id}), app_thread_id, directory))
    }

    /// `register`.
    fn register(
        &self,
        native: &Value,
        app_thread_id: &str,
        directory: &str,
    ) -> Arc<Mutex<ThreadState>> {
        let session_id = native["id"].as_str().unwrap_or_default().to_owned();
        let model = native
            .get("model")
            .filter(|model| model.is_object())
            .cloned();
        let agent = native["agent"].as_str().map(str::to_owned);
        let rules = native
            .get("permissions")
            .filter(|rules| rules.is_array())
            .cloned();
        let title = native["title"].as_str().map(str::to_owned);
        if let Some(existing) = self.thread(&session_id) {
            {
                let mut state = lock(&existing);
                state.model = model;
                state.directory = directory.to_owned();
                if let Some(agent) = agent {
                    state.agent = agent;
                }
                state.rules = rules;
                state.title = title;
            }
            return existing;
        }
        let state = Arc::new(Mutex::new(ThreadState {
            session_id: session_id.clone(),
            app_thread_id: app_thread_id.to_owned(),
            directory: directory.to_owned(),
            agent: agent.unwrap_or_else(|| "build".to_owned()),
            model,
            rules,
            grants: Vec::new(),
            extra_roots: Vec::new(),
            instructions: None,
            title,
            mcp: None,
            user_mcp: Vec::new(),
            active: None,
            stranded_steers: Vec::new(),
            unsettled: false,
            unsettled_started: false,
            loaded_key: None,
            own_thread_id: None,
            goal: Goal::default(),
        }));
        lock(&self.threads).insert(session_id, state.clone());
        state
    }

    /// Gone counts as removed: OpenCode forgets runtime servers when it restarts or evicts a
    /// Location.
    async fn remove_mcp(&self, name: &str, directory: &str) -> bool {
        let path = format!("/api/experimental/mcp/{name}");
        let removed = tokio::time::timeout(
            Duration::from_secs(5),
            self.conn()
                .call(reqwest::Method::DELETE, &path, &location(directory), None),
        )
        .await;
        match removed {
            Ok(Ok(_)) => true,
            Ok(Err(error)) if error.tag() == Some("McpServerNotFoundError") => true,
            _ => {
                eprintln!("opencode: could not remove an MCP server from OpenCode ({name})");
                false
            }
        }
    }

    /// A session's open permission requests and forms.
    async fn open_requests(&self, session_id: &str) -> Result<(Vec<Value>, Vec<Value>), HttpError> {
        let list = |value: &Value| {
            value["data"]
                .as_array()
                .or_else(|| value.as_array())
                .cloned()
                .unwrap_or_default()
        };
        let conn = self.conn();
        let permissions = conn
            .get(&session_path(session_id, "/permission"), &[])
            .await?;
        let forms = conn.get(&session_path(session_id, "/form"), &[]).await?;
        Ok((list(&permissions), list(&forms)))
    }

    /// `stopLeftoverRequests`: requests a previous server left open are rejected or cancelled.
    async fn stop_leftover_requests(&self, state: &Arc<Mutex<ThreadState>>) {
        let session_id = lock(state).session_id.clone();
        let listed =
            tokio::time::timeout(Duration::from_secs(5), self.open_requests(&session_id)).await;
        let Ok(Ok((permissions, forms))) = listed else {
            eprintln!("opencode: could not list a session's open requests");
            return;
        };
        if permissions.is_empty() && forms.is_empty() {
            return;
        }
        {
            let mut state = lock(state);
            state.unsettled = true;
            state.unsettled_started = false;
        }
        for request in permissions {
            let id = request["id"].as_str().unwrap_or_default();
            self.stop_stale(&session_id, "permission", id).await;
        }
        for form in forms {
            let id = form["id"].as_str().unwrap_or_default();
            self.stop_stale(&session_id, "form", id).await;
        }
    }

    /// `stopStaleRequest`.
    pub(super) async fn stop_stale(&self, session_id: &str, kind: &str, id: &str) {
        let request = async {
            if kind == "permission" {
                self.conn()
                    .post(
                        &session_path(session_id, &format!("/permission/{id}/reply")),
                        &with_nulls(json!({"decision": "reject"}), &["message"]),
                    )
                    .await
            } else {
                self.conn()
                    .call(
                        reqwest::Method::DELETE,
                        &session_path(session_id, &format!("/form/{id}")),
                        &[],
                        None,
                    )
                    .await
            }
        };
        let _ = tokio::time::timeout(REQUEST_REPLY_TIMEOUT, request).await;
    }

    /// Closes the session: T3's MCP servers are removed and the server is let go.
    async fn close(&self) {
        self.gone.store(true, Ordering::SeqCst);
        if let Some(router) = lock(&self.router).take() {
            router.abort();
        }
        let registered: Vec<(String, String)> = lock(&self.threads)
            .values()
            .flat_map(|state| {
                let state = lock(state);
                state
                    .mcp
                    .clone()
                    .map(|(name, directory, _)| (name, directory))
                    .into_iter()
                    .chain(state.user_mcp.clone())
                    .collect::<Vec<_>>()
            })
            .collect();
        futures_util::future::join_all(
            registered
                .iter()
                .map(|(name, directory)| self.remove_mcp(name, directory)),
        )
        .await;
        lock(&self.leases).clear();
        server::release(&self.instance_id, &self.conn()).await;
    }
}

/// `follow`: hands every event of the server to the graph, and reconnects when the stream ends.
async fn follow(session: Weak<OcSession>, mut events: mpsc::UnboundedReceiver<Value>) {
    loop {
        while let Some(event) = events.recv().await {
            let Some(session) = session.upgrade() else {
                return;
            };
            let Some(providers) = session.providers.upgrade() else {
                return;
            };
            let mut graph = session.graph.lock().await;
            if session_of_event(&event).is_some_and(|id| graph.is_owned(&id)) {
                *lock(&session.last_activity) = tokio::time::Instant::now();
            }
            Box::pin(graph.handle(&session, event)).await;
            graph.flush(&providers).await;
        }
        let Some(session) = session.upgrade() else {
            return;
        };
        let Some(providers) = session.providers.upgrade() else {
            return;
        };
        if session.gone.load(Ordering::SeqCst) {
            return;
        }
        eprintln!("opencode: lost the event stream; reconnecting");
        session.stream_lost.send_replace(true);
        session.set_startup_phase(Some("connecting")).await;
        let next = Box::pin(reconnect(&session, &providers)).await;
        session.set_startup_phase(None).await;
        if let Some(next) = next {
            events = next;
            session.stream_lost.send_replace(false);
            continue;
        }
        eprintln!("opencode: could not reconnect to the event stream; failing the session");
        session.gone.store(true, Ordering::SeqCst);
        let mut graph = session.graph.lock().await;
        Box::pin(graph.fail_all(&session, STREAM_LOST)).await;
        graph.flush(&providers).await;
        drop(graph);
        session.fail(STREAM_LOST).await;
        return;
    }
}

/// Failures that repeat however long a live server is waited for.
fn permanent(error: &HttpError) -> bool {
    matches!(
        error.tag(),
        Some("UnauthorizedError" | "InvalidRequestError" | "InvalidCursorError")
    ) || ((400..500).contains(&error.status) && !matches!(error.status, 408 | 425 | 429))
}

/// `whileAlive`: retries an owned server's request until it answers or the process exits. The
/// error says whether trying another server can help.
async fn while_alive<T, Fut: Future<Output = Result<T, HttpError>>>(
    conn: &Conn,
    mut request: impl FnMut() -> Fut,
) -> Result<T, bool> {
    if conn.external {
        return request().await.map_err(|_| true);
    }
    let mut exited = conn.exited.clone();
    let answered = async {
        let mut delay = RECONNECT_DELAY;
        loop {
            match request().await {
                Ok(answer) => return Ok(answer),
                Err(error) if permanent(&error) => return Err(false),
                Err(_) => tokio::time::sleep(delay).await,
            }
            delay = (delay * 2).min(Duration::from_secs(30));
        }
    };
    tokio::select! {
        answer = answered => answer,
        _ = exited.wait_for(Option::is_some) => Err(true),
    }
}

/// `reconnect`: a server that dropped its stream or restarted is borrowed again, and what
/// happened meanwhile is read from its history.
async fn reconnect(
    session: &Arc<OcSession>,
    providers: &Arc<Providers>,
) -> Option<mpsc::UnboundedReceiver<Value>> {
    let instance_id = session.instance_id.as_str();
    // A dying server's socket closes just before the process is gone; borrowing it again would
    // only cost a retry.
    tokio::time::sleep(EXIT_SETTLE).await;
    for attempt in 0..RECONNECT_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(RECONNECT_DELAY).await;
        }
        let launch =
            super::status_opencode::launch_of(&instance(providers, instance_id), &host_cwd());
        let Ok(next) = server::borrow(instance_id, &launch).await else {
            continue;
        };
        let events = match while_alive(&next, || next.subscribe()).await {
            Ok(events) => events,
            Err(retry) => {
                server::release(instance_id, &next).await;
                if retry {
                    continue;
                }
                return None;
            }
        };
        let previous = std::mem::replace(&mut *lock(&session.conn), next.clone());
        server::release(instance_id, &previous).await;
        // A restarted server forgot T3's MCP servers; the next turn adds them again.
        for state in lock(&session.threads).values() {
            let mut state = lock(state);
            state.mcp = None;
            state.goal.forget();
        }
        session.graph.lock().await.forget_leads();
        let native_goals = session.supports_goals();
        lock(&session.payload)["capabilities"]["turns"]["supportsNativeGoals"] =
            json!(native_goals);
        if native_goals {
            session.read_goals().await;
        }
        for session_id in session.thread_ids() {
            let mut graph = session.graph.lock().await;
            Box::pin(graph.recover_shells(session, &session_id)).await;
            graph.flush(providers).await;
        }
        let recovered = if next.external {
            tokio::time::timeout(RECONCILE_TIMEOUT, reconcile(session, providers))
                .await
                .map_err(|_| true)
                .and_then(|result| result.map_err(|_| true))
        } else {
            while_alive(&next, || reconcile(session, providers)).await
        };
        match recovered {
            Ok(()) => return Some(events),
            Err(true) => {}
            Err(false) => return None,
        }
    }
    None
}

/// `reconcile`.
async fn reconcile(session: &Arc<OcSession>, providers: &Arc<Providers>) -> Result<(), HttpError> {
    let background = {
        let graph = session.graph.lock().await;
        if !graph.needs_reconcile() {
            return Ok(());
        }
        graph.background_roots()
    };
    let mut active = session.active_sessions().await?;
    let running = session.graph.lock().await.begin_reconcile(&active);
    for turn in &running {
        let history = match &turn.start {
            None => Some(Vec::new()),
            Some(start) => match session.history(&turn.session_id, start.as_deref()).await {
                Ok(history) => Some(history),
                Err(error) if error.tag() == Some("SessionNotFoundError") => None,
                Err(error) => return Err(error),
            },
        };
        if history.is_none() {
            active.remove(&turn.session_id);
        }
        let mut graph = session.graph.lock().await;
        Box::pin(graph.recover(session, turn, history, &active)).await;
        graph.flush(providers).await;
    }
    {
        let mut graph = session.graph.lock().await;
        Box::pin(graph.recover_images(session)).await;
        graph.flush(providers).await;
    }
    let owned: Vec<String> = {
        let mut graph = session.graph.lock().await;
        graph.end_lost_background(session, &active, &background);
        graph.flush(providers).await;
        active
            .iter()
            .filter(|id| graph.is_owned(id))
            .cloned()
            .collect()
    };
    for root in background {
        let session = session.clone();
        tokio::spawn(async move { session.stop_strays(&root).await });
    }
    // Replies may settle during these reads; an older snapshot must not ask again.
    let known: HashSet<String> = session
        .graph
        .lock()
        .await
        .pending
        .iter()
        .map(|entry| entry.native_id.clone())
        .collect();
    let mut listed = HashMap::new();
    for id in owned {
        let requests = session.open_requests(&id).await?;
        listed.insert(id, requests);
    }
    let mut graph = session.graph.lock().await;
    Box::pin(graph.sync_requests(session, &listed, &known)).await;
    graph.flush(providers).await;
    Ok(())
}

/// Reads what running background shells print, every two seconds.
async fn poll_shells(session: Weak<OcSession>) {
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let Some(session) = session.upgrade() else {
            return;
        };
        let Some(providers) = session.providers.upgrade() else {
            return;
        };
        if session.gone.load(Ordering::SeqCst) {
            return;
        }
        let shells = session.graph.lock().await.shell_snapshots();
        for (id, directory, cursor, output) in shells {
            let read =
                graph::fetch_shell_output(&session, &id, &directory, cursor, output, false).await;
            if let Some((next, output)) = read {
                let mut graph = session.graph.lock().await;
                graph.grow_shell(&id, cursor, next, output);
                graph.flush(&providers).await;
            }
        }
    }
}

/// `ProviderSessionManager`'s idle release: the session closes once none of its threads ran a turn
/// or reported anything for [`super::IDLE_TIMEOUT`]; while others are busy, only this thread is
/// unloaded. Background work and a dev server an agent started keep it open.
pub(super) fn schedule_idle_release(
    providers: &Arc<Providers>,
    session: &OcSession,
    thread_id: &str,
    session_id: &str,
    turn_id: u64,
) {
    let (providers, session) = (Arc::downgrade(providers), session.me.clone());
    let (thread_id, session_id) = (thread_id.to_owned(), session_id.to_owned());
    tokio::spawn(async move {
        let mut pin = super::idle::Pin::default();
        loop {
            tokio::time::sleep(super::IDLE_TIMEOUT).await;
            let (Some(providers), Some(session)) = (providers.upgrade(), session.upgrade()) else {
                return;
            };
            if session.gone.load(Ordering::SeqCst) {
                return;
            }
            let last_activity = *lock(&session.last_activity);
            let (all_idle, own_work, any_work) = {
                let graph = session.graph.lock().await;
                // The thread's own next turn starts the next wait.
                if graph.newest_turn(&session_id) != Some(turn_id) {
                    return;
                }
                (
                    !graph.any_active(),
                    graph.has_background(&session_id),
                    graph.has_any_background(),
                )
            };
            if all_idle {
                if last_activity.elapsed() < super::IDLE_TIMEOUT {
                    continue;
                }
                let bound = lock(&session.bound).clone();
                let serves = has_agent_server_for_threads(bound).await;
                if (serves || any_work) && pin.holds(last_activity, serves) {
                    continue;
                }
                release_idle(&providers, &session).await;
                return;
            }
            if own_work || has_agent_server_for_threads(vec![thread_id.clone()]).await {
                continue;
            }
            providers
                .opencode
                .detach(&session.provider_session_id, &thread_id)
                .await;
            let now = now_iso();
            let event = Event::new(
                &thread_id,
                "provider-session.detached",
                &now,
                json!({
                    "providerSessionId": session.provider_session_id,
                    "detachedAt": now,
                    "reason": "Idle thread unloaded from the shared provider session.",
                }),
            )
            .driver(Some(DRIVER))
            .instance(Some(&session.instance_id));
            if let Err(error) = providers.engine().write(vec![event], Vec::new()).await {
                eprintln!("opencode: failed to record the idle detach: {error}");
            }
            return;
        }
    });
}

async fn release_idle(providers: &Arc<Providers>, session: &Arc<OcSession>) {
    {
        let mut sessions = providers.opencode.by_id.lock().await;
        let live = sessions
            .get(&session.provider_session_id)
            .is_some_and(|live| Arc::ptr_eq(live, session));
        if !live || session.graph.lock().await.any_active() {
            return;
        }
        sessions.remove(&session.provider_session_id);
    }
    session.close().await;
    let mut payload = lock(&session.payload).clone();
    payload["status"] = json!("stopped");
    payload["updatedAt"] = json!(now_iso());
    let bound = lock(&session.bound).clone();
    for thread in bound {
        let events = session_events(&thread, DRIVER, &session.instance_id, &payload, false);
        if let Err(error) = providers.engine().write(events, Vec::new()).await {
            eprintln!("opencode: failed to record the idle stop: {error}");
        }
    }
}

impl Sessions {
    async fn get(&self, provider_session_id: &str) -> Option<Arc<OcSession>> {
        self.by_id.lock().await.get(provider_session_id).cloned()
    }

    /// The shared sessions that still run background work of this thread
    /// (`hasPendingBackgroundWorkForThread`).
    pub async fn busy_ids(&self, thread_id: &str) -> Vec<String> {
        let sessions: Vec<(String, Arc<OcSession>)> = {
            let sessions = self.by_id.lock().await;
            sessions
                .iter()
                .map(|(id, session)| (id.clone(), session.clone()))
                .collect()
        };
        let mut busy = Vec::new();
        for (id, session) in sessions {
            if session.graph.lock().await.thread_has_background(thread_id) {
                busy.push(id);
            }
        }
        busy
    }

    /// Whether the native session still runs background work; `None` when the provider session
    /// is not an OpenCode one.
    pub async fn works_in(&self, provider_session_id: &str, native: Option<&str>) -> Option<bool> {
        if let Some(works) = self.v1.has_background_work(provider_session_id).await {
            return Some(works);
        }
        let session = self.by_id.lock().await.get(provider_session_id).cloned()?;
        let graph = session.graph.lock().await;
        Some(native.is_some_and(|native| graph.has_background(native)))
    }

    pub async fn live_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.by_id.lock().await.keys().cloned().collect();
        ids.extend(self.v1.live_ids().await);
        ids
    }

    /// `openSession`: borrows the server, subscribes before any call, and reads the cwd's models.
    async fn open(
        &self,
        providers: &Arc<Providers>,
        instance_id: &str,
        cwd: &str,
        model: &str,
        provider_session_id: &str,
    ) -> Result<Arc<OcSession>, ProviderError> {
        let is_open = |sessions: &HashMap<String, Arc<OcSession>>| {
            sessions
                .get(provider_session_id)
                .filter(|session| !session.gone.load(Ordering::SeqCst))
                .cloned()
        };
        if let Some(session) = is_open(&*self.by_id.lock().await) {
            return Ok(session);
        }
        let _installed = providers.installations.hold(instance_id).await;
        let mut sessions = self.by_id.lock().await;
        if let Some(session) = is_open(&sessions) {
            return Ok(session);
        }
        if let Some(stale) = sessions.remove(provider_session_id) {
            stale.close().await;
        }
        let instance_id = instance_id.to_owned();
        let open_error = |detail: String| {
            eprintln!("opencode: session failed to open: {detail}");
            ProviderError::SessionOpen(super::open_failure_text(DRIVER, provider_session_id))
        };
        let launch =
            super::status_opencode::launch_of(&instance(providers, &instance_id), &host_cwd());
        let conn = server::borrow(&instance_id, &launch)
            .await
            .map_err(open_error)?;
        let events = match conn.subscribe().await {
            Ok(events) => events,
            Err(error) => {
                server::release(&instance_id, &conn).await;
                return Err(open_error(error.message()));
            }
        };
        let now = now_iso();
        let native_goals = adapter::has_native_goals(&conn.version);
        let session = Arc::new_cyclic(|me| OcSession {
            me: me.clone(),
            providers: Arc::downgrade(providers),
            instance_id: instance_id.clone(),
            provider_session_id: provider_session_id.to_owned(),
            conn: Mutex::new(conn),
            graph: tokio::sync::Mutex::new(Graph::new(&instance_id)),
            payload: Mutex::new(canonical_session(json!({
                "id": provider_session_id,
                "driver": DRIVER,
                "providerInstanceId": instance_id,
                "status": "ready",
                "cwd": cwd,
                "model": model,
                "capabilities": adapter::capabilities(native_goals),
                "createdAt": now,
                "updatedAt": now,
                "lastError": null,
            }))),
            threads: Mutex::new(HashMap::new()),
            bound: Mutex::new(Vec::new()),
            gates: Mutex::new(HashMap::new()),
            staged_reverts: Mutex::new(HashSet::new()),
            catalogs: Mutex::new(HashMap::new()),
            agent_rules: Mutex::new(HashMap::new()),
            leases: Mutex::new(HashMap::new()),
            mcp: providers.mcp.clone(),
            router: Mutex::new(None),
            stream_lost: watch::Sender::new(false),
            last_activity: Mutex::new(tokio::time::Instant::now()),
            gone: AtomicBool::new(false),
        });
        *lock(&session.router) = Some(tokio::spawn(follow(Arc::downgrade(&session), events)));
        tokio::spawn(poll_shells(Arc::downgrade(&session)));
        session.read_models(cwd).await;
        sessions.insert(provider_session_id.to_owned(), session.clone());
        Ok(session)
    }

    pub async fn interrupt(
        &self,
        provider_session_id: &str,
        provider_turn_id: &str,
    ) -> Option<Result<(), ProviderError>> {
        if let Some(result) = self
            .v1
            .interrupt(provider_session_id, provider_turn_id)
            .await
        {
            return Some(result);
        }
        let session = self.get(provider_session_id).await?;
        Some(Box::pin(session.interrupt_turn(provider_turn_id)).await)
    }

    /// `steerTurn`.
    pub async fn steer(
        &self,
        provider_session_id: &str,
        provider_turn_id: &str,
        message: &super::SteerMessage,
    ) -> Option<Result<(), String>> {
        if let Some(result) = self
            .v1
            .steer(provider_session_id, provider_turn_id, message)
            .await
        {
            return Some(result);
        }
        let session = self.get(provider_session_id).await?;
        Some(Box::pin(session.steer_turn(provider_turn_id, message)).await)
    }

    /// `respondToRuntimeRequest`; `Ok(false)` when no OpenCode session showed the request.
    pub async fn respond(
        &self,
        provider_session_id: &str,
        request_id: &str,
        decision: Option<&str>,
        answers: Option<&Map<String, Value>>,
    ) -> Result<bool, ProviderError> {
        if let Some(result) = self
            .v1
            .respond(provider_session_id, request_id, decision, answers)
            .await
        {
            return result.map(|()| true).map_err(failed);
        }
        let Some(session) = self.get(provider_session_id).await else {
            return Ok(false);
        };
        Box::pin(session.respond(request_id, decision, answers))
            .await
            .map_err(failed)?;
        Ok(true)
    }

    /// `awaitBackgroundTasks` for the thread's OpenCode session; `None` when it is not live here.
    pub async fn await_background_tasks(
        &self,
        provider_session_id: &str,
        thread_id: &str,
        task_ids: &[String],
        awaited: bool,
        needs_user_action: bool,
    ) -> Option<Vec<String>> {
        let session = self.get(provider_session_id).await?;
        let providers = session.providers.upgrade()?;
        let Some(state) = session.thread_for_app(thread_id) else {
            return Some(Vec::new());
        };
        let session_id = lock(&state).session_id.clone();
        let mut graph = session.graph.lock().await;
        let matched = graph.await_tasks(&session_id, task_ids, awaited, needs_user_action);
        graph.flush(&providers).await;
        Some(matched)
    }

    /// `unloadThread`: a thread with no running turn or background work is forgotten and its MCP
    /// server removed.
    pub async fn detach(&self, provider_session_id: &str, thread_id: &str) -> bool {
        if self.v1.detach(provider_session_id).await {
            return true;
        }
        let Some(session) = self.get(provider_session_id).await else {
            return false;
        };
        let Some(state) = session.thread_for_app(thread_id) else {
            return true;
        };
        let (session_id, mcp, user_mcp) = {
            let state = lock(&state);
            (
                state.session_id.clone(),
                state.mcp.clone(),
                state.user_mcp.clone(),
            )
        };
        let Some(children) = session.graph.lock().await.unload(&session_id) else {
            return true;
        };
        {
            let mut threads = lock(&session.threads);
            threads.remove(&session_id);
            for child in children {
                threads.remove(&child);
            }
        }
        lock(&session.bound).retain(|bound| bound != thread_id);
        lock(&session.leases).remove(thread_id);
        if let Some((name, directory, _)) = mcp {
            session.remove_mcp(&name, &directory).await;
        }
        for (name, directory) in user_mcp {
            session.remove_mcp(&name, &directory).await;
        }
        true
    }

    /// The session closes, with every thread it serves.
    pub async fn release(&self, provider_session_id: &str) -> bool {
        if self.v1.detach(provider_session_id).await {
            return true;
        }
        let Some(session) = self.by_id.lock().await.remove(provider_session_id) else {
            return false;
        };
        session.close().await;
        true
    }

    /// `closeInstance`: the instance's OpenCode sessions close; their ids, for the release
    /// records.
    pub async fn release_instance(&self, instance_id: &str) -> Vec<String> {
        let taken: Vec<(String, Arc<OcSession>)> = {
            let mut sessions = self.by_id.lock().await;
            let ids: Vec<String> = sessions
                .iter()
                .filter(|(_, session)| session.instance_id == instance_id)
                .map(|(id, _)| id.clone())
                .collect();
            ids.into_iter()
                .filter_map(|id| sessions.remove(&id).map(|session| (id, session)))
                .collect()
        };
        futures_util::future::join_all(taken.iter().map(|(_, session)| session.close())).await;
        server::close(Some(instance_id)).await;
        let mut released = self.v1.release_instance(instance_id).await;
        released.extend(taken.into_iter().map(|(id, _)| id));
        released
    }

    pub async fn shutdown(&self) {
        let sessions: Vec<Arc<OcSession>> = self
            .by_id
            .lock()
            .await
            .drain()
            .map(|(_, session)| session)
            .collect();
        futures_util::future::join_all(sessions.iter().map(|session| session.close())).await;
        self.v1.shutdown().await;
        server::close(None).await;
    }
}

/// `providerThreadLoadKey`.
pub(super) fn load_key(start: &RunStartContext, session_id: &str) -> String {
    json!({
        "providerThread": session_id,
        "modelSelection": start.run["modelSelection"],
        "runtimePolicy": [start.runtime_mode, start.interaction_mode, start.cwd, start.workspace_instructions(), start.workspace.extra_roots],
    })
    .to_string()
}

/// `forkThread`: the source's OpenCode session copied up to the forked turn.
async fn fork_thread(
    session: &Arc<OcSession>,
    start: &RunStartContext,
    fork: &super::native_fork::NativeFork,
) -> Result<(Arc<Mutex<ThreadState>>, Value), String> {
    let source = &fork.source_provider_thread;
    let provider_thread_id = source["id"].as_str().unwrap_or_default();
    let source_id = source["nativeThreadRef"]["nativeId"]
        .as_str()
        .ok_or_else(|| format!("Provider thread {provider_thread_id} has no OpenCode session."))?;
    let _gate = session.exclusive(source_id).await;
    session.ensure_quiet(source_id, "fork").await?;
    let before = match &fork.provider_turn_id {
        None => None,
        Some(turn_id) => {
            let selected = fork
                .source_provider_turns
                .iter()
                .find(|turn| turn["id"] == turn_id.as_str())
                .ok_or_else(|| format!("OpenCode fork boundary turn {turn_id} was not found"))?;
            session
                .boundary_after(
                    source_id,
                    &fork.source_provider_turns,
                    provider_thread_id,
                    selected["ordinal"].as_i64().unwrap_or_default(),
                    true,
                )
                .await?
        }
    };
    let body = json!({"before": before});
    let forked = session
        .conn()
        .post(&session_path(source_id, "/fork"), &body)
        .await
        .map_err(|error| error.message())?;
    let forked = forked.get("data").cloned().unwrap_or(forked);
    let state = session.register(&forked, &start.thread_id, &start.cwd);
    lock(&state).extra_roots = start.workspace.extra_roots.clone();
    session
        .write_rules(&state, &start.runtime_mode, &start.interaction_mode)
        .await
        .map_err(|error| error.message())?;
    // A fork inherits the source's directory.
    let forked_id = forked["id"].as_str().unwrap_or_default();
    if forked["location"]["directory"]
        .as_str()
        .is_some_and(|directory| directory != start.cwd)
    {
        session
            .conn()
            .post(
                &session_path(forked_id, "/move"),
                &json!({"directory": start.cwd}),
            )
            .await
            .map_err(|error| error.message())?;
    }
    {
        let mut state = lock(&state);
        state.loaded_key = Some(load_key(start, forked_id));
        state.own_thread_id = Some(format!(
            "provider-thread:provider:{DRIVER}:native-thread:{}",
            ids::enc(forked_id)
        ));
    }
    Ok((state, forked["model"].clone()))
}

/// `rollbackThread`: the provider thread the rewind leaves. Without `rewind` the session only
/// opens, for the thread's next turn.
pub(super) async fn rollback_thread(
    providers: &Arc<Providers>,
    target: &super::RollbackTarget<'_>,
) -> Result<Value, ProviderError> {
    let provider_thread = target.provider_thread;
    let instance_id = provider_thread["providerInstanceId"]
        .as_str()
        .unwrap_or_default();
    let provider_session_id = super::shared_session_id(instance_id);
    let session = providers
        .opencode
        .open(
            providers,
            instance_id,
            target.cwd,
            target.model,
            &provider_session_id,
        )
        .await?;
    if session.bind(target.thread_id) {
        session
            .record_attached(providers.engine(), target.thread_id)
            .await?;
    }
    if !target.rewind {
        return Ok(provider_thread.clone());
    }
    let provider_thread_id = provider_thread["id"].as_str().unwrap_or_default();
    let session_id = provider_thread["nativeThreadRef"]["nativeId"]
        .as_str()
        .ok_or_else(|| {
            failed(format!(
                "Provider thread {provider_thread_id} has no OpenCode session."
            ))
        })?;
    let _gate = session.exclusive(session_id).await;
    session
        .ensure_quiet(session_id, "roll back")
        .await
        .map_err(failed)?;
    if session.thread(session_id).is_none() {
        let native = session
            .conn()
            .get(&session_path(session_id, ""), &[])
            .await
            .map_err(|error| failed(error.message()))?;
        let native = native.get("data").cloned().unwrap_or(native);
        let directory = native["location"]["directory"]
            .as_str()
            .unwrap_or(target.cwd)
            .to_owned();
        let state = session.register(&native, target.thread_id, &directory);
        session.stop_leftover_requests(&state).await;
        session
            .ensure_quiet(session_id, "roll back")
            .await
            .map_err(failed)?;
    }
    let boundary = session
        .boundary_after(
            session_id,
            target.provider_thread_turns,
            provider_thread_id,
            target
                .target_turn
                .and_then(|turn| turn["ordinal"].as_i64())
                .unwrap_or_default(),
            false,
        )
        .await
        .map_err(failed)?;
    if let Some(boundary) = &boundary {
        session
            .roll_back_to(session_id, boundary)
            .await
            .map_err(failed)?;
    }
    // After a cut, a failed read must not fail the rollback; without one it is the only check.
    let head = match session.conversation_head(session_id).await {
        Ok(head) => head,
        Err(error) if boundary.is_some() => {
            eprintln!("opencode: could not read the new conversation head: {error}");
            None
        }
        Err(error) => return Err(failed(error)),
    };
    let mut snapshot = provider_thread.clone();
    snapshot["providerSessionId"] = json!(provider_session_id);
    snapshot["nativeConversationHeadRef"] =
        head.map_or(Value::Null, |head| adapter::native_ref(&head, "weak"));
    snapshot["status"] = json!("idle");
    snapshot["updatedAt"] = json!(now_iso());
    Ok(snapshot)
}

impl OcSession {
    /// What a session had going before this server loaded it: its goal and its shells.
    async fn load_background(&self, start: &RunStartContext, state: &Arc<Mutex<ThreadState>>) {
        let session_id = lock(state).session_id.clone();
        if self.supports_goals() {
            let read = tokio::time::timeout(INVENTORY_TIMEOUT, self.read_goal(&session_id));
            if !matches!(read.await, Ok(Ok(_))) {
                eprintln!("opencode: could not read a thread's goal");
            }
        }
        let mut thread = start.provider_thread.clone();
        thread["providerSessionId"] = json!(self.provider_session_id);
        thread["status"] = json!("idle");
        if let Some(goal) = &lock(state).goal.shown {
            thread["goal"] = goal.clone();
        }
        let mut graph = self.graph.lock().await;
        graph.adopt(state, thread);
        Box::pin(graph.recover_shells(self, &session_id)).await;
        if let Some(providers) = self.providers.upgrade() {
            graph.flush(&providers).await;
        }
    }
}

/// `ensureThread` / `resumeThread`: the thread's OpenCode session, created or reloaded.
async fn load_thread(
    session: &Arc<OcSession>,
    start: &RunStartContext,
) -> Result<(Arc<Mutex<ThreadState>>, Value), String> {
    let directory = start.cwd.clone();
    let recorded = start.provider_thread["nativeThreadRef"]["nativeId"]
        .as_str()
        .map(str::to_owned);
    if let Some(id) = recorded.as_deref()
        && let Some(state) = session.thread(id)
        && lock(&state).loaded_key == Some(load_key(start, id))
    {
        return Ok((state, Value::Null));
    }
    if let Some(session_id) = recorded {
        session.read_models_once(&directory).await;
        let native = session
            .conn()
            .get(&session_path(&session_id, ""), &[])
            .await
            .map_err(|error| error.load_message())?;
        let native = native.get("data").cloned().unwrap_or(native);
        let loaded = session.thread(&session_id).is_some();
        let native_directory = native["location"]["directory"].as_str().map(str::to_owned);
        let state = session.register(&native, &start.thread_id, &directory);
        lock(&state).extra_roots = start.workspace.extra_roots.clone();
        if !loaded {
            session.stop_leftover_requests(&state).await;
            session.load_background(start, &state).await;
        }
        session
            .write_rules(&state, &start.runtime_mode, &start.interaction_mode)
            .await
            .map_err(|error| error.load_message())?;
        if native_directory
            .as_deref()
            .is_some_and(|native| native != directory)
        {
            session
                .conn()
                .post(
                    &session_path(&session_id, "/move"),
                    &json!({"directory": directory}),
                )
                .await
                .map_err(|error| error.load_message())?;
        }
        {
            let mut state = lock(&state);
            state.loaded_key = Some(load_key(start, &session_id));
            state.own_thread_id = None;
        }
        return Ok((state, native["model"].clone()));
    }
    session.read_models_once(&directory).await;
    let model = session
        .listed_model_ref(&start.run["modelSelection"], &directory)
        .ok_or_else(|| {
            format!(
                "opencode provider protocol error: OpenCode model '{}' must use provider/model format.",
                start.model()
            )
        })?;
    let permissions = session
        .rules_for(
            &directory,
            "build",
            (&[], &start.workspace.extra_roots),
            (&start.runtime_mode, &start.interaction_mode),
            &start.thread_id,
            &[],
        )
        .await;
    let body = with_nulls(
        json!({"location": {"directory": directory}, "model": model, "permissions": permissions}),
        &["agent", "id", "metadata", "parentID", "title"],
    );
    let created = session
        .conn()
        .post("/api/session", &body)
        .await
        .map_err(|error| error.load_message())?;
    let created = created.get("data").cloned().unwrap_or(created);
    let native = json!({
        "id": created["id"],
        "model": created["model"],
        "agent": created["agent"],
        "permissions": permissions,
    });
    let state = session.register(&native, &start.thread_id, &directory);
    lock(&state).loaded_key = Some(load_key(start, created["id"].as_str().unwrap_or_default()));
    Ok((state, created["model"].clone()))
}

/// `prepareUserMcp`: the thread's own servers registered every turn, since idle Location eviction
/// drops them, and the ones settings no longer give it removed. One OpenCode rejects is logged
/// and the turn still runs. The user's servers don't depend on reaching T3, so an external
/// OpenCode server gets them too.
async fn prepare_user_mcp(
    session: &Arc<OcSession>,
    state: &Arc<Mutex<ThreadState>>,
    thread_id: &str,
    directory: &str,
    mcp_session: Option<&crate::mcp::sessions::McpProviderSessionConfig>,
) {
    let servers = mcp_session
        .map(|config| config.tools.servers.as_slice())
        .unwrap_or_default();
    let tracked = lock(state).user_mcp.clone();
    if servers.is_empty() && tracked.is_empty() {
        return;
    }
    let prefix = user_mcp_prefix(thread_id);
    let named =
        |server: &Value| format!("{prefix}-{}", server["name"].as_str().unwrap_or_default());
    let wanted: Vec<String> = servers.iter().map(named).collect();
    // One whose removal fails stays tracked, so the next turn or Stop retries it.
    let mut kept = Vec::new();
    for (name, at) in tracked {
        let still_wanted = at == directory && wanted.contains(&name);
        if still_wanted || !session.remove_mcp(&name, &at).await {
            kept.push((name, at));
        }
    }
    lock(state).user_mcp = kept;
    let mut fresh = false;
    for server in servers {
        let name = named(server);
        {
            // Tracked before the add, so Stop also removes one an interruption cut short.
            let mut state = lock(state);
            if !state
                .user_mcp
                .iter()
                .any(|(known, at)| *known == name && at == directory)
            {
                state.user_mcp.push((name.clone(), directory.to_owned()));
                fresh = true;
            }
        }
        let transport = &server["transport"];
        let config = if transport["type"] == "stdio" {
            let mut command = vec![transport["command"].clone()];
            command.extend(transport["args"].as_array().cloned().unwrap_or_default());
            json!({"type": "local", "command": command,
                "environment": crate::host::agent_tools::variable_record(&transport["env"])})
        } else {
            json!({"type": "remote", "url": transport["url"],
                "headers": crate::host::agent_tools::variable_record(&transport["headers"])})
        };
        // Re-adding an unchanged config keeps its existing connection.
        let added = tokio::time::timeout(
            INVENTORY_TIMEOUT,
            session.conn().call(
                reqwest::Method::PUT,
                &format!("/api/experimental/mcp/{name}"),
                &location(directory),
                Some(&json!({"config": config})),
            ),
        )
        .await;
        if !matches!(added, Ok(Ok(_))) {
            eprintln!(
                "opencode: could not add an MCP server to OpenCode ({})",
                server["name"].as_str().unwrap_or_default()
            );
        }
    }
    if fresh && !adapter::semver_at_least(&session.conn().version, (2, 2, 6)) {
        tokio::time::sleep(MCP_TOOL_RELOAD_SETTLE).await;
    }
}

/// `prepareTurn`: T3's MCP server registered for the thread, and the instructions put when changed.
async fn prepare_turn(
    providers: &Arc<Providers>,
    session: &Arc<OcSession>,
    state: &Arc<Mutex<ThreadState>>,
    start: &RunStartContext,
) -> Result<(), HttpError> {
    let mcp_session = providers.mcp.read(&start.thread_id);
    let directory = start.cwd.clone();
    let name = mcp_server_name(&start.thread_id);
    let wanted = mcp_session
        .as_ref()
        .filter(|_| !session.conn().external)
        .map(|config| {
            (
                name.clone(),
                directory.clone(),
                config.authorization_header.clone(),
            )
        });
    let current = lock(state).mcp.clone();
    if let Some((current_name, current_directory, current_credential)) = &current
        && wanted.as_ref().is_none_or(|(_, directory, credential)| {
            current_directory != directory || current_credential != credential
        })
    {
        session.remove_mcp(current_name, current_directory).await;
        lock(state).mcp = None;
    }
    let mut mcp_available = false;
    if let (Some(wanted), Some(config)) = (wanted, mcp_session.as_ref()) {
        let fresh = lock(state).mcp.is_none();
        let added = tokio::time::timeout(
            INVENTORY_TIMEOUT,
            session.conn().call(
                reqwest::Method::PUT,
                &format!("/api/experimental/mcp/{name}"),
                &location(&directory),
                Some(&json!({"config": {
                    "type": "remote",
                    "url": config.endpoint,
                    "headers": {"Authorization": wanted.2},
                    "oauth": false,
                }})),
            ),
        )
        .await;
        mcp_available = matches!(added, Ok(Ok(_)));
        if mcp_available {
            lock(state).mcp = Some(wanted);
        } else {
            eprintln!("opencode: could not add T3 Code's MCP server to OpenCode");
        }
        if mcp_available && fresh && !adapter::semver_at_least(&session.conn().version, (2, 2, 6)) {
            tokio::time::sleep(MCP_TOOL_RELOAD_SETTLE).await;
        }
    }
    prepare_user_mcp(
        session,
        state,
        &start.thread_id,
        &directory,
        mcp_session.as_ref(),
    )
    .await;
    let feedback = if mcp_available {
        agent_feedback(providers)
    } else {
        "off".to_owned()
    };
    let capability = |name: &str| {
        mcp_session
            .as_ref()
            .is_some_and(|config| config.capabilities.iter().any(|c| c == name))
    };
    let runtime = instructions::runtime_instructions(&instructions::RuntimeInstructions {
        harness: "OpenCode",
        agent_feedback: &feedback,
        model: Some(start.model()),
        model_name: None,
        reasoning_effort: None,
        pull_request_linking: true,
        workspace: &start.workspace_instructions(),
    });
    let parts = [
        Some(runtime),
        instructions::orchestration_system_prompt(
            mcp_available,
            capability("device"),
            capability("preview"),
        ),
        mcp_available.then(|| BACKGROUND_WAIT_NOTE.to_owned()),
    ];
    let value = parts
        .into_iter()
        .flatten()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    let (session_id, known) = {
        let state = lock(state);
        (state.session_id.clone(), state.instructions.clone())
    };
    if known.as_deref() != Some(value.as_str()) {
        session
            .conn()
            .call(
                reqwest::Method::PUT,
                &format!(
                    "/api/experimental/session/{session_id}/instructions/entries/{INSTRUCTIONS_KEY}"
                ),
                &[],
                Some(&json!({"value": value})),
            )
            .await?;
        lock(state).instructions = Some(value);
    }
    Ok(())
}

/// `cancelStrandedSteers`.
async fn cancel_stranded_steers(session: &OcSession, state: &Arc<Mutex<ThreadState>>) {
    let (session_id, stranded) = {
        let state = lock(state);
        (state.session_id.clone(), state.stranded_steers.clone())
    };
    for inbox_id in stranded {
        let cancelled = tokio::time::timeout(
            REQUEST_REPLY_TIMEOUT,
            session.conn().call(
                reqwest::Method::DELETE,
                &session_path(&session_id, &format!("/inbox/{inbox_id}")),
                &[],
                None,
            ),
        )
        .await;
        if matches!(cancelled, Ok(Ok(_))) {
            lock(state).stranded_steers.retain(|id| *id != inbox_id);
        } else {
            eprintln!("opencode: could not take back a steer");
        }
    }
}

/// The `provider-turn.start` effect for an OpenCode 2 run.
#[allow(clippy::too_many_lines)]
pub(crate) async fn start_turn(
    providers: &Arc<Providers>,
    mut start: RunStartContext,
    run_id: &str,
) -> Result<(), ProviderError> {
    let instance_id = start.instance_id().to_owned();
    let (launch, v2) = super::opencode1::resolve(providers, &instance_id).await;
    if !v2 {
        return super::opencode1::start_turn(providers, &launch, start, run_id).await;
    }
    let provider_session_id = super::shared_session_id(&instance_id);
    let engine = providers.engine().clone();
    let session = providers
        .opencode
        .open(
            providers,
            &instance_id,
            &start.cwd,
            start.model(),
            &provider_session_id,
        )
        .await?;
    let attached = session.bind(&start.thread_id);
    if let Some((credential, _)) = start.prepare_mcp(providers, true).await {
        let mut leases = lock(&session.leases);
        if !leases.contains_key(&start.thread_id) {
            leases.insert(start.thread_id.clone(), providers.mcp.hold(&credential));
        }
    }
    if attached {
        session.record_attached(&engine, &start.thread_id).await?;
    }
    if super::background_compaction::nothing_to_compact(providers, &start, run_id, None).await? {
        return Ok(());
    }
    // A fork's first run forks the source's OpenCode session (`loadProviderThread`).
    let mut forked = None;
    if start.provider_thread["nativeThreadRef"]["nativeId"].is_null()
        && let Some(fork) = start.native_fork.clone()
    {
        if fork.eligible {
            match Box::pin(fork_thread(&session, &start, &fork)).await {
                Ok(loaded) => forked = Some((fork, loaded)),
                Err(error) => {
                    // `ProviderAdapterForkThreadError` wraps the cause, so the notice names the
                    // thread.
                    let failure = format!(
                        "Failed to fork {DRIVER} provider thread {}.",
                        fork.source_provider_thread["id"]
                            .as_str()
                            .unwrap_or_default()
                    );
                    if start.will_retry {
                        return Err(failed(format!("{failure} {error}")));
                    }
                    eprintln!(
                        "provider: Starting a native fork in a fresh native session: {error}"
                    );
                    providers
                        .native_fork_fallback(&mut start, &fork, Some(failure))
                        .await?;
                }
            }
        } else {
            providers
                .native_fork_fallback(&mut start, &fork, None)
                .await?;
        }
    }
    let (state, reported_model) = match &forked {
        Some((_, loaded)) => loaded.clone(),
        None => load_thread(&session, &start)
            .await
            .map_err(|error| start.load_failure(error))?,
    };
    if let Some(goal) = lock(&state).goal.shown.clone() {
        start.provider_thread["goal"] = goal;
    }
    let session_id = lock(&state).session_id.clone();
    let own_thread_id = lock(&state).own_thread_id.clone();
    if let Some(active) = &lock(&state).active {
        return Err(failed(format!(
            "OpenCode session {session_id} already has an active turn ({active})"
        )));
    }
    let handoffs = providers
        .prepare_handoffs(&start, &session_id, true, false)
        .await?;
    let payload = lock(&session.payload).clone();
    let mut events = session_events(&start.thread_id, DRIVER, &instance_id, &payload, false);
    let run_ordinal = start.run["ordinal"].clone();
    let background = session.graph.lock().await.background_tasks(&session_id);
    let (mut started, begun) = begin_run(
        &start,
        run_id,
        DRIVER,
        &provider_session_id,
        &session_id,
        |thread| {
            if let Some(reported) = with_reported_model(thread, &reported_model, &instance_id) {
                *thread = reported;
            }
            if thread["firstRunOrdinal"].is_null() {
                thread["firstRunOrdinal"] = run_ordinal.clone();
            }
            thread["lastRunOrdinal"] = run_ordinal.clone();
            if own_thread_id.is_none() {
                thread["pendingBackgroundTasks"] = background.clone();
                if thread.get("goal").is_none() {
                    thread["goal"] = Value::Null;
                }
            }
            handoffs.shape_running_thread(&start, thread, forked.is_some());
        },
    );
    let mut begun = begun;
    if let Some((fork, _)) = &forked {
        begun.insert(1, fork.consumed_event(&start, &started.provider_thread));
    }
    events.extend(begun);
    handoffs.place_recovery_item(&start, run_id, &mut events);
    engine
        .write(events, Vec::new())
        .await
        .map_err(|error| failed(error.to_string()))?;
    engine
        .write(handoffs.marked(&start, run_id, "pending"), Vec::new())
        .await
        .map_err(|error| failed(error.to_string()))?;
    if run_settled(&engine, run_id).await {
        return Ok(());
    }
    engine
        .write(handoffs.marked(&start, run_id, "inline"), Vec::new())
        .await
        .map_err(|error| failed(error.to_string()))?;

    let native_turn_id = format!(
        "{session_id}:attempt:{}",
        started.attempt["id"].as_str().unwrap_or_default()
    );
    let prompt_id = format!(
        "msg_t3_turn_{session_id}:{}",
        started.attempt["id"].as_str().unwrap_or_default()
    );
    let native_ref = if start.provider_continuation {
        format!(
            "{session_id}:wake:{}",
            started.attempt["id"].as_str().unwrap_or_default()
        )
    } else {
        prompt_id.clone()
    };
    let provider_turn = json!({
        "id": ids::provider_turn(DRIVER, &native_turn_id),
        "providerThreadId": started.provider_thread_id,
        "nodeId": started.root_node_id,
        "runAttemptId": started.attempt["id"],
        "nativeTurnRef": adapter::native_ref(&native_ref, "weak"),
        "ordinal": start.provider_turn_ordinal,
        "status": "running",
        "startedAt": now_iso(),
        "completedAt": null,
    });
    let window = session.window_of(&start.cwd, start.model());
    let turn = OcTurn::new(
        Ctx {
            thread_id: start.thread_id.clone(),
            run_id: Some(run_id.to_owned()),
            event_run_id: run_id.to_owned(),
            scope: String::new(),
            root_node_id: started.root_node_id.clone(),
            provider_thread_id: own_thread_id
                .clone()
                .unwrap_or_else(|| started.provider_thread_id.clone()),
            instance_id: instance_id.clone(),
            session_id: session_id.clone(),
        },
        provider_turn,
        window,
    );

    session.wait_for_stream().await?;
    let gate = session.exclusive(&session_id).await;
    let awaiting_start = !start.provider_continuation && lock(&state).unsettled;
    let still_stopping = awaiting_start && session.still_stopping(&state).await?;

    // Setup before the turn begins; a failure here fails the run start.
    let setup = async {
        let agent = if start.interaction_mode == "plan" {
            "plan"
        } else {
            "build"
        };
        if lock(&state).agent != agent {
            session
                .conn()
                .post(
                    &session_path(&session_id, "/agent"),
                    &json!({"agent": agent}),
                )
                .await?;
            lock(&state).agent = agent.to_owned();
        }
        lock(&state).extra_roots = start.workspace.extra_roots.clone();
        session
            .write_rules(&state, &start.runtime_mode, &start.interaction_mode)
            .await?;
        // A root thread's seed or generated title is left to OpenCode, which titles the session.
        let title = start.thread_title.trim();
        if start.title_pinned && !title.is_empty() && lock(&state).title.as_deref() != Some(title) {
            let written = tokio::time::timeout(
                REQUEST_REPLY_TIMEOUT,
                session.conn().call(
                    reqwest::Method::PATCH,
                    &session_path(&session_id, ""),
                    &[],
                    Some(&with_nulls(
                        json!({"title": title}),
                        &["metadata", "permissions"],
                    )),
                ),
            )
            .await;
            if matches!(written, Ok(Ok(_))) {
                lock(&state).title = Some(title.to_owned());
            }
        }
        // Running subagents outlive this turn, so their rules follow the thread's.
        let children = session.graph.lock().await.running_children(&session_id);
        for child in children {
            lock(&child).extra_roots = start.workspace.extra_roots.clone();
            let written = tokio::time::timeout(
                REQUEST_REPLY_TIMEOUT,
                session.write_rules(&child, &start.runtime_mode, &start.interaction_mode),
            )
            .await;
            if !matches!(written, Ok(Ok(()))) {
                eprintln!("opencode: could not write a subagent's rules");
            }
        }
        if let Some(model) = session.listed_model_ref(&start.run["modelSelection"], &start.cwd) {
            let current = lock(&state).model.clone();
            if !same_model(&model, current.as_ref()) {
                session
                    .conn()
                    .post(
                        &session_path(&session_id, "/model"),
                        &json!({"model": model}),
                    )
                    .await?;
                lock(&state).model = Some(model);
            }
        }
        cancel_stranded_steers(&session, &state).await;
        if lock(&session.staged_reverts).contains(&session_id) {
            session.clear_revert(&session_id).await;
        }
        prepare_turn(providers, &session, &state, &start).await
    };
    let malformed = session
        .listed_model_ref(&start.run["modelSelection"], &start.cwd)
        .is_none();
    // The adapter's own record carries no context usage; only the run start's write does.
    started.provider_thread["contextUsage"] = Value::Null;
    if !malformed && !still_stopping && !start.provider_continuation {
        if let Err(error) = Box::pin(setup).await {
            // `forgetProviderThreadLoaded`: the next run loads the thread again.
            lock(&state).loaded_key = None;
            return Err(failed(error.message()));
        }
    } else {
        drop(setup);
    }

    let app_thread = {
        let id = start.thread_id.clone();
        engine
            .read(move |connection| {
                read_payload(
                    connection,
                    "orchestration_v2_projection_threads",
                    "thread_id",
                    &id,
                )
            })
            .await
            .map_err(|error| failed(error.to_string()))?
            .unwrap_or_default()
    };
    let begin = Begin {
        started,
        own_thread_id,
        turn,
        app_thread,
        model: start.model().to_owned(),
        directory: start.cwd.clone(),
        awaiting_start: awaiting_start && !still_stopping,
    };
    let mut graph = session.graph.lock().await;
    *lock(&session.last_activity) = tokio::time::Instant::now();
    let turn_id = graph.begin(&session, &state, begin);
    if start.provider_continuation {
        let message_id = start.run["userMessageId"].as_str().unwrap_or_default();
        Box::pin(graph.run_wake(&session, &session_id, message_id)).await;
    } else if still_stopping || malformed {
        let failure = if still_stopping {
            super::cursor_adapter::failure(STILL_STOPPING, "provider_error", None)
        } else {
            let message = format!(
                "OpenCode model '{}' must use provider/model format",
                start.model()
            );
            super::cursor_adapter::failure(&message, "validation_error", None)
        };
        Box::pin(graph.finish(&session, &session_id, "failed", Some(failure), "reusable")).await;
    } else {
        Box::pin(graph.take_running_wake(&session, &session_id)).await;
    }
    graph.flush(providers).await;
    drop(graph);
    drop(gate);
    watch_for_stop(&session, &engine, run_id, turn_id);
    if start.provider_continuation {
        tokio::spawn(async move { session.stop_strays(&session_id).await });
        return Ok(());
    }
    if still_stopping || malformed {
        return Ok(());
    }
    let submission = Submission {
        session_id,
        turn_id,
        prompt_id,
        // OpenCode goes on with the conversation it has when a prompt brings nothing.
        text: if handoffs.resumes_natively(&start, true) {
            String::new()
        } else {
            handoffs.prompt(&start.text)
        },
        attachments: start.attachments.clone(),
        directory: start.cwd.clone(),
    };
    tokio::spawn(async move {
        if let Err(error) = Box::pin(session.submit(&submission)).await {
            Box::pin(session.submit_failed(&submission, &error)).await;
        }
    });
    Ok(())
}

/// Stops the turn when a command settles its run first.
fn watch_for_stop(
    session: &Arc<OcSession>,
    engine: &Arc<super::Engine>,
    run_id: &str,
    turn_id: u64,
) {
    let stopped = super::settled_by_command(engine, run_id);
    let session = Arc::downgrade(session);
    tokio::spawn(async move {
        stopped.await;
        let Some(session) = session.upgrade() else {
            return;
        };
        let stop = session.graph.lock().await.stop_seen(turn_id);
        if let Some(provider_turn_id) = stop {
            let _ = Box::pin(session.interrupt_turn(&provider_turn_id)).await;
        }
    });
}

/// A turn's prompt on its way to OpenCode.
struct Submission {
    session_id: String,
    turn_id: u64,
    prompt_id: String,
    text: String,
    attachments: Vec<Value>,
    directory: String,
}

/// `commandOf`.
pub(super) fn command_of(text: &str) -> Option<(&str, &str)> {
    let rest = text.trim().strip_prefix('/')?;
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    (end > 0).then(|| (&rest[..end], rest[end..].trim_start()))
}

impl OcSession {
    /// Binds an app thread to this session; whether it was not bound yet.
    fn bind(&self, thread_id: &str) -> bool {
        let mut bound = lock(&self.bound);
        let new = !bound.iter().any(|known| known == thread_id);
        if new {
            bound.push(thread_id.to_owned());
        }
        new
    }

    async fn record_attached(
        &self,
        engine: &Arc<super::Engine>,
        thread_id: &str,
    ) -> Result<(), ProviderError> {
        let payload = lock(&self.payload).clone();
        let event = Event::new(thread_id, "provider-session.attached", &now_iso(), payload)
            .driver(Some(DRIVER))
            .instance(Some(&self.instance_id));
        engine
            .write(vec![event], Vec::new())
            .await
            .map_err(|error| failed(error.to_string()))?;
        Ok(())
    }

    /// `exclusive`: a turn's setup, a rollback and a fork of one session take turns.
    async fn exclusive(&self, session_id: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let gate = lock(&self.gates)
            .entry(session_id.to_owned())
            .or_default()
            .clone();
        gate.lock_owned().await
    }

    /// `ensureQuiet`: history is only cut or copied while nothing writes to it.
    async fn ensure_quiet(&self, session_id: &str, verb: &str) -> Result<(), String> {
        let still_working =
            || format!("Cannot {verb} OpenCode session {session_id} while it is still working");
        let quiet = self
            .graph
            .lock()
            .await
            .quiet(session_id, verb == "roll back");
        let ask = match quiet {
            Quiet::Busy => return Err(still_working()),
            Quiet::Yes => return Ok(()),
            Quiet::Unknown => None,
            Quiet::Stopped(turn_id) => Some(turn_id),
        };
        let active = tokio::time::timeout(INVENTORY_TIMEOUT, self.active_sessions())
            .await
            .map_err(|_| "OpenCode did not answer in time.".to_owned())?
            .map_err(|error| error.message())?;
        if active.contains(session_id) {
            return Err(still_working());
        }
        let Some(turn_id) = ask else {
            return Ok(());
        };
        let Some(providers) = self.providers.upgrade() else {
            return Ok(());
        };
        let mut graph = self.graph.lock().await;
        // A run that started during the check may postdate OpenCode's answer.
        if graph.newest_turn(session_id) != Some(turn_id) {
            return Err(still_working());
        }
        if graph.active_turn(session_id) == Some(turn_id) {
            graph.busy.remove(session_id);
            graph.mark_ended(session_id);
            Box::pin(graph.finish(self, session_id, "interrupted", None, "reusable")).await;
            graph.flush(&providers).await;
        }
        Ok(())
    }

    /// `isPrompt`.
    async fn is_prompt(&self, session_id: &str, message_id: &str) -> Result<bool, String> {
        let id: String = url::form_urlencoded::byte_serialize(message_id.as_bytes()).collect();
        let path = session_path(session_id, &format!("/message/{id}"));
        let read = tokio::time::timeout(REQUEST_REPLY_TIMEOUT, self.conn().get(&path, &[]))
            .await
            .map_err(|_| "OpenCode did not answer in time.".to_owned())?;
        match read {
            Ok(message) => {
                let message = message.get("data").cloned().unwrap_or(message);
                Ok(matches!(
                    message["type"].as_str(),
                    Some("user" | "synthetic")
                ))
            }
            Err(error) if error.tag() == Some("MessageNotFoundError") => Ok(false),
            Err(error) => Err(error.message()),
        }
    }

    /// `boundaryAfter`: the message the first turn after `kept` begins at, `None` at the end.
    async fn boundary_after(
        &self,
        session_id: &str,
        turns: &[Value],
        provider_thread_id: &str,
        kept: i64,
        fork: bool,
    ) -> Result<Option<String>, String> {
        let mut later: Vec<&Value> = turns
            .iter()
            .filter(|turn| {
                turn["providerThreadId"] == provider_thread_id
                    && turn["ordinal"].as_i64().unwrap_or_default() > kept
                    && turn["promptDropped"] != true
                    && !turn["nativeTurnRef"]["nativeId"]
                        .as_str()
                        .is_some_and(|id| id.contains(":wake:"))
            })
            .collect();
        later.sort_by_key(|turn| turn["ordinal"].as_i64().unwrap_or_default());
        for turn in later {
            let native = turn["nativeTurnRef"]["nativeId"].as_str();
            if let Some(cursor) = native.and_then(|id| id.strip_prefix(COMMAND_CURSOR)) {
                let from = if cursor.is_empty() {
                    ("order", "asc")
                } else {
                    ("cursor", cursor)
                };
                let path = session_path(session_id, "/message");
                let conn = self.conn();
                let page = tokio::time::timeout(
                    REQUEST_REPLY_TIMEOUT,
                    conn.get(&path, &[from, ("limit", "1")]),
                )
                .await
                .map_err(|_| "OpenCode did not answer in time.".to_owned())?
                .map_err(|error| error.message())?;
                return Ok(page["data"][0]["id"].as_str().map(str::to_owned));
            }
            let prompt = native.filter(|id| id.starts_with("msg_"));
            if let Some(prompt) = prompt
                && self.is_prompt(session_id, prompt).await?
            {
                return Ok(Some(prompt.to_owned()));
            }
            if fork || prompt.is_none() {
                return Err(
                    "T3 Code could not locate the exact turn boundary in this OpenCode conversation."
                        .to_owned(),
                );
            }
        }
        Ok(None)
    }

    /// `clearRevert`: OpenCode 2.0.18 runs even an unstaged clear, so its end is waited for.
    async fn clear_revert(&self, session_id: &str) -> bool {
        let settled = self.graph.lock().await.watch_clear(session_id);
        let conn = self.conn();
        let path = session_path(session_id, "/revert");
        let cleared = tokio::time::timeout(REQUEST_REPLY_TIMEOUT, async {
            conn.call(reqwest::Method::DELETE, &path, &[], None)
                .await
                .is_ok()
                && settled.await.is_ok()
        })
        .await
        .unwrap_or(false);
        self.graph.lock().await.forget_clear(session_id);
        if cleared {
            lock(&self.staged_reverts).remove(session_id);
        }
        cleared
    }

    /// `rollBackTo`: only the conversation moves; files are T3's checkpoints'.
    async fn roll_back_to(&self, session_id: &str, boundary: &str) -> Result<(), String> {
        let conn = self.conn();
        let step = |path: String, body: Option<Value>| {
            let conn = conn.clone();
            async move {
                tokio::time::timeout(
                    REQUEST_REPLY_TIMEOUT,
                    conn.call(reqwest::Method::POST, &path, &[], body.as_ref()),
                )
                .await
                .map_err(|_| "OpenCode did not answer in time.".to_owned())?
                .map_err(|error| error.message())
            }
        };
        let stage = step(
            session_path(session_id, "/revert/stage"),
            Some(json!({"messageID": boundary, "files": false})),
        );
        let result = match stage.await {
            Ok(_) => step(session_path(session_id, "/revert/commit"), None).await,
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            // A revert left staged would be committed by the next prompt.
            if !self.clear_revert(session_id).await {
                lock(&self.staged_reverts).insert(session_id.to_owned());
            }
            return Err(error);
        }
        Ok(())
    }

    /// The newest prompt left after a rollback.
    async fn conversation_head(&self, session_id: &str) -> Result<Option<String>, String> {
        let path = session_path(session_id, "/message");
        let query = [("type", "user"), ("order", "desc"), ("limit", "1")];
        let conn = self.conn();
        let page = tokio::time::timeout(REQUEST_REPLY_TIMEOUT, conn.get(&path, &query))
            .await
            .map_err(|_| "OpenCode did not answer in time.".to_owned())?
            .map_err(|error| error.message())?;
        Ok(page["data"][0]["id"].as_str().map(str::to_owned))
    }

    /// `setStartupPhase`, on every bound thread.
    async fn set_startup_phase(&self, phase: Option<&str>) {
        let payload = {
            let mut payload = lock(&self.payload);
            match phase {
                Some(phase) => payload["startupPhase"] = json!(phase),
                None => {
                    if let Value::Object(fields) = &mut *payload {
                        fields.remove("startupPhase");
                    }
                }
            }
            payload["updatedAt"] = json!(now_iso());
            payload.clone()
        };
        self.publish(&payload).await;
    }

    /// Writes a session record on every bound thread.
    async fn publish(&self, payload: &Value) {
        let Some(providers) = self.providers.upgrade() else {
            return;
        };
        let events: Vec<Event> = lock(&self.bound)
            .iter()
            .map(|bound| self.session_event(bound, payload))
            .collect();
        for event in events {
            let _ = providers.engine().write(vec![event], Vec::new()).await;
        }
    }

    /// A turn waits out a reconnect, and fails when the stream stays down.
    async fn wait_for_stream(&self) -> Result<(), ProviderError> {
        let mut lost = self.stream_lost.subscribe();
        let live = tokio::time::timeout(RECONNECT_WAIT, lost.wait_for(|lost| !*lost)).await;
        if matches!(live, Ok(Ok(_))) && !self.gone.load(Ordering::SeqCst) {
            return Ok(());
        }
        Err(failed(STREAM_LOST.to_owned()))
    }

    /// Whether the stopped run a thread waits on still runs; it is interrupted again if so.
    async fn still_stopping(&self, state: &Arc<Mutex<ThreadState>>) -> Result<bool, ProviderError> {
        let session_id = lock(state).session_id.clone();
        let active = tokio::time::timeout(INVENTORY_TIMEOUT, self.active_sessions())
            .await
            .map_err(|_| failed("OpenCode did not answer in time.".to_owned()))?
            .map_err(|error| failed(error.message()))?;
        if active.contains(&session_id) {
            self.interrupt_native(&session_id, INTERRUPT_TIMEOUT).await;
            return Ok(true);
        }
        lock(state).unsettled = false;
        Ok(false)
    }

    /// The session status `failAll` leaves, on every bound thread.
    async fn fail(&self, message: &str) {
        let payload = {
            let mut payload = lock(&self.payload);
            payload["status"] = json!("error");
            payload["lastError"] = json!(message);
            payload["updatedAt"] = json!(now_iso());
            payload.clone()
        };
        self.publish(&payload).await;
    }

    /// `client.session.active`: the sessions OpenCode runs right now.
    async fn active_sessions(&self) -> Result<HashSet<String>, HttpError> {
        let active = self.conn().get("/api/session/active", &[]).await?;
        Ok(active["data"]
            .as_object()
            .or_else(|| active.as_object())
            .map(|active| active.keys().cloned().collect())
            .unwrap_or_default())
    }

    /// A session's messages, newest first, down to `until`.
    async fn history(
        &self,
        session_id: &str,
        until: Option<&str>,
    ) -> Result<Vec<Value>, HttpError> {
        let path = session_path(session_id, "/message");
        let mut messages = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let page = match &cursor {
                None => {
                    self.conn()
                        .get(&path, &[("limit", "50"), ("order", "desc")])
                        .await?
                }
                Some(cursor) => {
                    self.conn()
                        .get(&path, &[("limit", "50"), ("cursor", cursor)])
                        .await?
                }
            };
            let data = page["data"].as_array().cloned().unwrap_or_default();
            let empty = data.is_empty();
            for message in data {
                let last = until.is_some_and(|until| message["id"] == until);
                messages.push(message);
                if last {
                    return Ok(messages);
                }
            }
            cursor = page["cursor"]["next"].as_str().map(str::to_owned);
            if empty || cursor.is_none() {
                return Ok(messages);
            }
        }
    }

    /// `POST /interrupt`; `None` when OpenCode did not answer in time.
    pub(super) async fn interrupt_native(
        &self,
        session_id: &str,
        timeout: Duration,
    ) -> Option<Result<Value, HttpError>> {
        tokio::time::timeout(
            timeout,
            self.conn().call(
                reqwest::Method::POST,
                &session_path(session_id, "/interrupt"),
                &[],
                None,
            ),
        )
        .await
        .ok()
    }

    /// Whether the session is stopped, or gone, after an interrupt.
    async fn reached(&self, session_id: &str) -> bool {
        match self.interrupt_native(session_id, INTERRUPT_TIMEOUT).await {
            Some(Ok(_)) => true,
            Some(Err(error)) => error.tag() == Some("SessionNotFoundError"),
            None => false,
        }
    }

    /// Cancels a form; whether OpenCode took it. `message` lets a subagent's step go on.
    pub(super) async fn cancel_form(
        &self,
        session_id: &str,
        form_id: &str,
        message: Option<&str>,
    ) -> bool {
        let body = message.map(|message| json!({"message": message}));
        let cancelled = tokio::time::timeout(
            REQUEST_REPLY_TIMEOUT,
            self.conn().call(
                reqwest::Method::DELETE,
                &session_path(session_id, &format!("/form/{form_id}")),
                &[],
                body.as_ref(),
            ),
        )
        .await;
        match cancelled {
            Ok(Ok(_)) => true,
            Ok(Err(error)) => request_gone(&error),
            Err(_) => false,
        }
    }

    /// `stopStrays`: children only a dropped wake knew.
    async fn stop_strays(&self, session_id: &str) {
        let strays = self.graph.lock().await.strays_of(session_id);
        for child in strays {
            if self.reached(&child).await {
                self.graph.lock().await.forget_stray(&child);
            }
        }
    }

    /// `stopBackground`. Children are interrupted off the lock: a child that does not answer must
    /// not hold up every event.
    async fn stop_background(&self, providers: &Arc<Providers>, session_id: &str) {
        let stop = {
            let mut graph = self.graph.lock().await;
            let stop = Box::pin(graph.begin_stop(self, session_id)).await;
            graph.flush(providers).await;
            stop
        };
        let mut unreached = HashSet::new();
        let mut asked = HashSet::new();
        for child in stop.children.iter().flat_map(|(_, children)| children) {
            if asked.insert(child.clone()) && !self.reached(child).await {
                unreached.insert(child.clone());
            }
        }
        for caller in &stop.follow_ups {
            self.interrupt_native(caller, INTERRUPT_TIMEOUT).await;
        }
        {
            let mut graph = self.graph.lock().await;
            Box::pin(graph.finish_stop(self, session_id, stop, &unreached)).await;
            graph.flush(providers).await;
        }
        self.stop_strays(session_id).await;
    }

    /// `interruptTurn`. A user's Stop also ends the thread's background work.
    async fn interrupt_turn(&self, provider_turn_id: &str) -> Result<(), ProviderError> {
        let Some(providers) = self.providers.upgrade() else {
            return Ok(());
        };
        let found = self.graph.lock().await.thread_of_turn(provider_turn_id);
        let Some((session_id, active)) = found else {
            return Ok(());
        };
        self.stop_background(&providers, &session_id).await;
        let Some(turn_id) = active else {
            return Ok(());
        };
        if !self
            .graph
            .lock()
            .await
            .set_interrupted(&session_id, turn_id, true)
        {
            return Ok(());
        }
        let reply = match self.interrupt_native(&session_id, INTERRUPT_TIMEOUT).await {
            None => {
                if self.graph.lock().await.active_turn(&session_id) != Some(turn_id) {
                    return Ok(());
                }
                return Err(ProviderError::Unresponsive(format!(
                    "OpenCode did not confirm the interrupt of turn {provider_turn_id} in time."
                )));
            }
            Some(Err(error)) => {
                self.graph
                    .lock()
                    .await
                    .set_interrupted(&session_id, turn_id, false);
                return Err(failed(error.message()));
            }
            Some(Ok(reply)) => reply,
        };
        let stopped = reply["interrupted"]
            .as_bool()
            .or_else(|| reply["data"]["interrupted"].as_bool())
            .unwrap_or(false);
        let mut graph = self.graph.lock().await;
        if stopped {
            // Recovery may hold the terminal event behind a blocked history read.
            if *self.stream_lost.borrow() && graph.active_turn(&session_id) == Some(turn_id) {
                graph.mark_unsettled(&session_id);
                Box::pin(graph.finish(self, &session_id, "interrupted", None, "reusable")).await;
                graph.flush(&providers).await;
            }
            return Ok(());
        }
        let outcome = Box::pin(graph.interrupted(self, &session_id, turn_id)).await;
        graph.flush(&providers).await;
        drop(graph);
        match outcome {
            Interrupted::Done => Ok(()),
            Interrupted::Retract => {
                if let Some(state) = self.thread(&session_id) {
                    cancel_stranded_steers(self, &state).await;
                }
                Ok(())
            }
            Interrupted::Idle => Err(failed(format!(
                "OpenCode session {session_id} had nothing running to stop"
            ))),
        }
    }

    /// `skillsMentioned`: the `$skill` mentions OpenCode knows. A directory it is still scanning
    /// lists none or some of its skills; its model list answers once the scan has ended.
    async fn skills_mentioned(&self, directory: &str, text: &str) -> Vec<String> {
        let mut mentioned: Vec<String> = Vec::new();
        for (_, _, name) in super::cursor_skills::mentions(text) {
            if !mentioned.contains(&name) {
                mentioned.push(name);
            }
        }
        if mentioned.is_empty() {
            return mentioned;
        }
        let mut known = self.list_ids("/api/skill", directory, "id").await;
        if mentioned.iter().any(|name| !known.contains(name)) {
            self.read_models(directory).await;
            known.extend(self.list_ids("/api/skill", directory, "id").await);
        }
        mentioned.retain(|name| known.contains(name));
        mentioned
    }

    async fn list_ids(&self, path: &str, directory: &str, key: &str) -> HashSet<String> {
        let listed = tokio::time::timeout(
            INVENTORY_TIMEOUT,
            self.conn().get(path, &location(directory)),
        )
        .await;
        let Ok(Ok(listed)) = listed else {
            return HashSet::new();
        };
        listed["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|entry| entry[key].as_str().map(str::to_owned))
            .collect()
    }

    /// The prompt request's body.
    async fn prompt_body(
        &self,
        id: &str,
        text: &str,
        attachments: &[Value],
        directory: &str,
        providers: &Providers,
    ) -> Value {
        let skills = self.skills_mentioned(directory, text).await;
        let mut body = json!({"id": id});
        body["text"] = json!(trim_message_text(&super::attachments::text_with_paths(
            text,
            attachments,
            &providers.engine().config.attachments_dir(),
        )));
        let dir = providers.engine().config.attachments_dir();
        let files = prompt_files(&self.conn(), attachments, &dir);
        if !files.is_empty() {
            body["files"] = json!(files);
        }
        if !skills.is_empty() {
            body["skills"] = skills.iter().map(|id| json!({"id": id})).collect();
        }
        body
    }

    /// `submit`.
    async fn submit(self: &Arc<Self>, submission: &Submission) -> Result<(), HttpError> {
        let Some(providers) = self.providers.upgrade() else {
            return Ok(());
        };
        let (session_id, turn_id) = (submission.session_id.as_str(), submission.turn_id);
        let text = submission.text.trim();
        let bare = submission.attachments.is_empty();
        let goal = goal_command::parse(&submission.text, submission.attachments.len())
            .filter(|_| self.supports_goals());
        if goal == Some(GoalCommand::Show) {
            if self.graph.lock().await.sending(session_id, turn_id) {
                self.read_goal(session_id).await.map_err(|_| HttpError {
                    status: 0,
                    body: Value::Null,
                })?;
                self.finish_control(&providers, submission).await;
            }
            return Ok(());
        }
        if bare && text == "/compact" {
            if !self.graph.lock().await.sending(session_id, turn_id) {
                return Ok(());
            }
            let body = with_nulls(json!({"id": submission.prompt_id}), &["delivery"]);
            self.conn()
                .post(&session_path(session_id, "/compact"), &body)
                .await?;
            return Ok(());
        }
        if let Some((name, arguments)) = command_of(text).filter(|_| bare) {
            let commands = self
                .list_ids("/api/command", &submission.directory, "name")
                .await;
            if commands.contains(name) {
                let ends = matches!(goal, Some(GoalCommand::Pause | GoalCommand::Clear));
                return self
                    .submit_command(&providers, submission, name, arguments, ends)
                    .await;
            }
        }
        let body = self
            .prompt_body(
                &submission.prompt_id,
                &submission.text,
                &submission.attachments,
                &submission.directory,
                &providers,
            )
            .await;
        if !self.graph.lock().await.sending(session_id, turn_id) {
            return Ok(());
        }
        self.conn()
            .post(
                &session_path(session_id, "/prompt"),
                &with_nulls(body, &["delivery", "resume"]),
            )
            .await?;
        Ok(())
    }

    /// `finishControl`: a goal command that starts no execution ends its own turn.
    async fn finish_control(&self, providers: &Arc<Providers>, submission: &Submission) {
        let session_id = submission.session_id.as_str();
        let mut graph = self.graph.lock().await;
        if graph.active_turn(session_id) == Some(submission.turn_id) {
            Box::pin(graph.finish(self, session_id, "completed", None, "reusable")).await;
            graph.flush(providers).await;
        }
    }

    /// A `/command`: its request takes no prompt id, so the history before it marks its place, and
    /// it answers only once the whole execution ended.
    async fn submit_command(
        self: &Arc<Self>,
        providers: &Arc<Providers>,
        submission: &Submission,
        name: &str,
        arguments: &str,
        ends_goal: bool,
    ) -> Result<(), HttpError> {
        let (session_id, turn_id) = (submission.session_id.as_str(), submission.turn_id);
        let messages = session_path(session_id, "/message");
        let newest = self
            .conn()
            .get(&messages, &[("limit", "1"), ("order", "desc")])
            .await?;
        let before = newest["data"][0]["id"].as_str().map(str::to_owned);
        let started = {
            let mut graph = self.graph.lock().await;
            if !graph.sending(session_id, turn_id) {
                return Ok(());
            }
            graph.command_boundary(
                session_id,
                turn_id,
                before.clone(),
                newest["cursor"]["previous"].as_str(),
            );
            graph.watch_start(session_id)
        };
        let conn = self.conn();
        let path = session_path(session_id, "/command");
        let body = with_nulls(json!({"name": name, "text": arguments}), &["delivery"]);
        if ends_goal {
            match conn.post(&path, &body).await {
                // Codex takes pausing or clearing a missing goal as done, so this does too.
                Err(error)
                    if error.tag() != Some("CommandExecutionError")
                        || error.body["message"] != "No goal is set." =>
                {
                    return Err(error);
                }
                _ => {}
            }
            self.finish_control(providers, submission).await;
            return Ok(());
        }
        let mut reply = tokio::spawn(async move { conn.post(&path, &body).await });
        tokio::select! {
            answer = &mut reply => {
                answer.map_err(|_| HttpError { status: 0, body: Value::Null })??;
            }
            // Once started, the execution's events own the turn.
            Ok(()) = started => return Ok(()),
        }
        // A command that never prompts the model starts no execution, so no event ends its turn.
        if !self.graph.lock().await.command_idle(session_id, turn_id) {
            return Ok(());
        }
        let active = tokio::time::timeout(INVENTORY_TIMEOUT, self.active_sessions()).await;
        let Ok(Ok(active)) = active else {
            self.settle_unchecked(providers, submission).await;
            return Ok(());
        };
        if active.contains(session_id) {
            return Ok(());
        }
        let ran = tokio::time::timeout(
            INVENTORY_TIMEOUT,
            self.ran_since(session_id, before.as_deref()),
        )
        .await;
        let Ok(Ok(ran)) = ran else {
            self.settle_unchecked(providers, submission).await;
            return Ok(());
        };
        if ran {
            return Ok(());
        }
        let mut graph = self.graph.lock().await;
        if graph.command_idle(session_id, turn_id) {
            let interrupted = graph
                .turn_mut(session_id, turn_id)
                .is_some_and(|turn| turn.interrupted);
            let status = if interrupted {
                "interrupted"
            } else {
                "completed"
            };
            Box::pin(graph.end_execution(self, session_id, (status.to_owned(), None))).await;
            graph.flush(providers).await;
        }
        Ok(())
    }

    /// Whether an execution left anything in the history after `before`.
    async fn ran_since(&self, session_id: &str, before: Option<&str>) -> Result<bool, HttpError> {
        let path = session_path(session_id, "/message");
        let mut cursor: Option<String> = None;
        loop {
            let query = match &cursor {
                None => ("order", "desc"),
                Some(cursor) => ("cursor", cursor.as_str()),
            };
            let page = self.conn().get(&path, &[("limit", "1"), query]).await?;
            let Some(message) = page["data"].get(0) else {
                return Ok(false);
            };
            if before.is_some_and(|before| message["id"] == before) {
                return Ok(false);
            }
            if matches!(
                message["type"].as_str(),
                Some("user" | "assistant" | "idle")
            ) {
                return Ok(true);
            }
            cursor = page["cursor"]["next"].as_str().map(str::to_owned);
            if cursor.is_none() {
                return Ok(false);
            }
        }
    }

    /// A command whose outcome is unknown fails visibly; the next turn checks again.
    async fn settle_unchecked(&self, providers: &Arc<Providers>, submission: &Submission) {
        eprintln!("opencode: could not check whether a command ran");
        let session_id = submission.session_id.as_str();
        let mut graph = self.graph.lock().await;
        if !graph.command_idle(session_id, submission.turn_id)
            || graph.holds_end(submission.turn_id)
        {
            return;
        }
        graph.mark_unsettled(session_id);
        let interrupted = graph
            .turn_mut(session_id, submission.turn_id)
            .is_some_and(|turn| turn.interrupted);
        let (status, failure) = if interrupted {
            ("interrupted", None)
        } else {
            let failure = super::cursor_adapter::failure(
                "T3 Code couldn't confirm how the OpenCode command ended.",
                "provider_error",
                None,
            );
            ("failed", Some(failure))
        };
        Box::pin(graph.finish(self, session_id, status, failure, "reusable")).await;
        graph.flush(providers).await;
    }

    /// The prompt never reached OpenCode, or OpenCode refused it.
    async fn submit_failed(&self, submission: &Submission, error: &HttpError) {
        let Some(providers) = self.providers.upgrade() else {
            return;
        };
        let session_id = submission.session_id.as_str();
        let mut graph = self.graph.lock().await;
        if graph.active_turn(session_id) != Some(submission.turn_id) {
            return;
        }
        if error.tag() == Some("SessionNotFoundError") {
            let failure = super::cursor_adapter::failure(SESSION_GONE, "provider_error", None);
            Box::pin(graph.finish(self, session_id, "failed", Some(failure), "broken")).await;
            graph.flush(&providers).await;
            graph.unload(session_id);
            drop(graph);
            lock(&self.threads).remove(session_id);
            return;
        }
        if !CLEAR_PROMPT_REJECTIONS.contains(&error.tag().unwrap_or_default()) {
            graph.mark_unsettled(session_id);
        }
        // `makeProviderFailure({ cause })`: none of the client's errors carry curated text.
        let failure = super::cursor_adapter::failure("", "provider_error", None);
        Box::pin(graph.finish(self, session_id, "failed", Some(failure), "reusable")).await;
        graph.flush(&providers).await;
    }

    /// `steerTurn`.
    async fn steer_turn(
        &self,
        provider_turn_id: &str,
        message: &super::SteerMessage,
    ) -> Result<(), String> {
        let not_active = || format!("OpenCode turn {provider_turn_id} is not active");
        let providers = self.providers.upgrade().ok_or_else(not_active)?;
        let steer = self
            .graph
            .lock()
            .await
            .begin_steer(provider_turn_id, &message.message_id)
            .ok_or_else(not_active)?;
        if !steer.fresh {
            return Ok(());
        }
        let mut body = self
            .prompt_body(
                &steer.inbox_id,
                &message.text,
                &message.attachments,
                &steer.directory,
                &providers,
            )
            .await;
        body["delivery"] = json!("steer");
        {
            let mut graph = self.graph.lock().await;
            if !graph.steerable(&steer) {
                Box::pin(graph.drop_steer(self, &steer, false)).await;
                graph.flush(&providers).await;
                return Err(not_active());
            }
        }
        let sent = self
            .conn()
            .post(
                &session_path(&steer.session_id, "/prompt"),
                &with_nulls(body, &["resume"]),
            )
            .await;
        let Err(error) = sent else {
            return Ok(());
        };
        let stranded = !CLEAR_PROMPT_REJECTIONS.contains(&error.tag().unwrap_or_default());
        let mut graph = self.graph.lock().await;
        Box::pin(graph.drop_steer(self, &steer, stranded)).await;
        graph.flush(&providers).await;
        Err(error.message())
    }

    /// `respondToRuntimeRequest`.
    async fn respond(
        &self,
        request_id: &str,
        decision: Option<&str>,
        answers: Option<&Map<String, Value>>,
    ) -> Result<(), String> {
        let no_request = || format!("No pending OpenCode request {request_id}");
        let providers = self.providers.upgrade().ok_or_else(no_request)?;
        let (entry, asker_id, asker, subagent, modes) = {
            let mut graph = self.graph.lock().await;
            let entry = graph
                .pending
                .iter_mut()
                .find(|entry| entry.request["id"] == request_id && !entry.answering)
                .ok_or_else(no_request)?;
            if entry.native_type == "permission" && decision.is_none() {
                return Err(format!(
                    "OpenCode approval request {request_id} requires a decision"
                ));
            }
            entry.answering = true;
            let entry = entry.clone();
            let (asker_id, asker, subagent) = graph.asker(&entry).ok_or_else(no_request)?;
            let modes = graph.modes_above(&asker_id);
            (entry, asker_id, asker, subagent, modes)
        };
        let permission = entry.native_type == "permission";
        let session_id = entry.session_id.as_str();
        if permission && matches!(decision, Some("acceptForSession" | "acceptAlways")) {
            {
                let mut state = lock(&asker);
                for resource in &entry.save {
                    let known = state.grants.iter().any(|grant| {
                        grant["action"] == entry.action.as_str()
                            && grant["resource"] == resource.as_str()
                    });
                    if !known {
                        state.grants.push(
                            json!({"action": entry.action, "resource": resource, "effect": "allow"}),
                        );
                    }
                }
            }
            if let Err(error) = self.write_rules(&asker, &modes.0, &modes.1).await {
                eprintln!("opencode: could not save a session grant: {error}");
            }
        }
        if permission && decision == Some("decline") {
            let _ = tokio::time::timeout(
                REQUEST_REPLY_TIMEOUT,
                self.conn().post(
                    &session_path(session_id, "/synthetic"),
                    &with_nulls(
                        json!({"text": adapter::declined_note(&entry.action, &entry.resources),
                            "delivery": "steer", "resume": false}),
                        &["description", "id"],
                    ),
                ),
            )
            .await;
        }
        let answer = answers.filter(|_| !matches!(decision, Some("decline" | "cancel")));
        let delivered = if !permission && answer.is_none() {
            // Without a message OpenCode aborts the step, and a background subagent never reports.
            self.cancel_form(session_id, &entry.native_id, subagent.then_some(DISMISSED))
                .await
        } else {
            let (path, body) = if permission {
                let approves = matches!(
                    decision,
                    Some("accept" | "acceptForSession" | "acceptAlways")
                );
                let mut body = json!({"decision": if approves { "once" } else { "reject" }});
                body["message"] = if decision == Some("decline") {
                    json!(adapter::DECLINED)
                } else {
                    Value::Null
                };
                (format!("/permission/{}/reply", entry.native_id), body)
            } else {
                let answer = adapter::form_answer(&entry.form, answer.unwrap_or(&Map::new()));
                (
                    format!("/form/{}/reply", entry.native_id),
                    json!({"answer": answer}),
                )
            };
            let sent = tokio::time::timeout(
                REQUEST_REPLY_TIMEOUT,
                self.conn().post(&session_path(session_id, &path), &body),
            )
            .await;
            match sent {
                Ok(Ok(_)) => true,
                Ok(Err(error)) => request_gone(&error),
                Err(_) => false,
            }
        };
        let mut graph = self.graph.lock().await;
        graph.forget_request(self, &entry.native_id);
        if !delivered {
            Box::pin(graph.abandon(self, &asker_id)).await;
        }
        graph.flush(&providers).await;
        if !delivered && !permission && answer.is_some() {
            return Err(format!(
                "Failed to respond to OpenCode request {request_id}."
            ));
        }
        Ok(())
    }
}

/// `permissionGone` / `formGone`: nothing is left to answer.
fn request_gone(error: &HttpError) -> bool {
    matches!(
        error.tag(),
        Some(
            "PermissionNotFoundError"
                | "SessionNotFoundError"
                | "FormNotFoundError"
                | "FormAlreadySettledError"
        )
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_access_rules_keep_mcp_to_the_thread() {
        let rules = session_rules(
            ("full-access", "default"),
            &["/other".to_owned()],
            &[],
            &[],
            "t3-code-abc",
            &UserToolRules::default(),
        );
        assert_eq!(
            rules,
            json!([
                {"action": "*", "resource": "*", "effect": "allow"},
                {"action": "t3-code-*", "resource": "*", "effect": "deny"},
                {"action": "t3-code-abc_*", "resource": "*", "effect": "allow"},
                {"action": "t3u-*", "resource": "*", "effect": "deny"},
            ])
        );
    }

    #[test]
    fn model_ref_drops_unlisted_variants() {
        let selection = json!({"model": "opencode/big-pickle",
            "options": [{"id": "variant", "value": "high"}]});
        let listed: HashSet<String> = ["low".to_owned()].into();
        assert_eq!(
            model_ref(&selection, Some(&listed)),
            Some(json!({"providerID": "opencode", "id": "big-pickle"}))
        );
        assert!(model_ref(&json!({"model": "big-pickle"}), None).is_none());
    }
}
