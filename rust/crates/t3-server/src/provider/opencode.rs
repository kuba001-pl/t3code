//! OpenCode 2 sessions (`packages/provider-opencode/src/server/v2/adapter.ts`, `openSession`): one
//! shared provider session per instance over the instance's `opencode serve` (`opencode_server.rs`),
//! one OpenCode session per thread, and one task per running turn that owns the turn's state
//! (`opencode_adapter.rs`) and takes the server's events for its session from the event router.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot};

use super::mcp::McpLease;
use super::opencode_adapter::{self as adapter, Ctx, DRIVER, OcTurn, Pending};
use super::opencode_server::{self as server, Conn, HttpError, location, with_nulls};
use super::{
    ProviderError, Providers, RunStartContext, Started, Writer, begin_run, canonical_session,
    checkpoint_effects, failed, finalize, instructions, lock, run_settled, session_events,
};
use crate::orchestration::commands::canonical_provider_thread;
use crate::orchestration::sink::Event;
use crate::time::now_iso;

const INSTRUCTIONS_KEY: &str = "t3-code";
const INTERRUPT_TIMEOUT: Duration = Duration::from_secs(10);
const INVENTORY_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_REPLY_TIMEOUT: Duration = Duration::from_secs(10);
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
const UNANSWERED: &str = "OpenCode is waiting on a request T3 Code couldn't answer.";

/// A model's context window and variants as one directory's catalog lists them.
#[derive(Default)]
struct Catalog {
    windows: HashMap<String, i64>,
    variants: HashMap<String, HashSet<String>>,
}

/// `ThreadState`: one OpenCode session bound to an app thread.
struct ThreadState {
    session_id: String,
    app_thread_id: String,
    directory: String,
    agent: String,
    model: Option<Value>,
    rules: Option<Value>,
    grants: Vec<Value>,
    instructions: Option<String>,
    title: Option<String>,
    /// T3's MCP server as registered: name, directory and credential.
    mcp: Option<(String, String, String)>,
    /// The user's servers as registered for this thread: name and directory (`userMcp`).
    user_mcp: Vec<(String, String)>,
    active: Option<Active>,
    stranded_steers: Vec<String>,
    /// A stopped run whose end may still arrive; its end is swallowed.
    unsettled: bool,
    /// What the session last loaded the thread for (`providerThreadLoadKey`); a turn with the
    /// same key skips the reload.
    loaded_key: Option<String>,
}

#[derive(Clone)]
struct Active {
    provider_turn_id: String,
    tx: mpsc::UnboundedSender<Msg>,
}

enum Msg {
    Event(Value),
    Interrupt(oneshot::Sender<Result<(), String>>),
    Respond {
        request_id: String,
        decision: Option<String>,
        answers: Option<Map<String, Value>>,
        reply: oneshot::Sender<Result<(), String>>,
    },
    Steer {
        message_id: String,
        text: String,
        attachments: Vec<Value>,
        reply: oneshot::Sender<Result<(), String>>,
    },
    PromptFailed(HttpError),
    StreamLost,
}

pub struct OcSession {
    instance_id: String,
    provider_session_id: String,
    conn: Arc<Conn>,
    payload: Mutex<Value>,
    threads: Mutex<HashMap<String, Arc<Mutex<ThreadState>>>>,
    /// App threads bound to this session, in bind order.
    bound: Mutex<Vec<String>>,
    /// Shown requests: runtime request id to the OpenCode session that asked.
    requests: Mutex<HashMap<String, String>>,
    catalogs: Mutex<HashMap<String, Catalog>>,
    agent_rules: Mutex<HashMap<String, HashMap<String, Vec<Value>>>>,
    leases: Mutex<HashMap<String, McpLease>>,
    /// The threads' MCP sessions, for the user's tools in their rules.
    mcp: Arc<super::mcp::McpSessions>,
    router: Mutex<Option<tokio::task::JoinHandle<()>>>,
    gone: std::sync::atomic::AtomicBool,
}

#[derive(Default)]
pub struct Sessions {
    by_id: tokio::sync::Mutex<HashMap<String, Arc<OcSession>>>,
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

/// `sessionRules`.
fn session_rules(
    runtime_mode: &str,
    interaction_mode: &str,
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
fn with_reported_model(thread: &Value, model: &Value, instance_id: &str) -> Option<Value> {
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

/// `trimMessageText`.
/// `promptFiles`: native images as `file://` URLs, only for a server sharing T3's attachments
/// folder and only for files that still exist (OpenCode rejects the whole prompt otherwise).
fn prompt_files(conn: &Conn, attachments: &[Value], providers: &Providers) -> Vec<Value> {
    if conn.external {
        return Vec::new();
    }
    let dir = providers.engine().config.attachments_dir();
    attachments
        .iter()
        .filter(|attachment| super::attachments::is_native_image(attachment))
        .filter_map(|attachment| {
            let path = super::attachments::resolve_path(&dir, attachment)?;
            if !path.exists() {
                return None;
            }
            let uri = url::Url::from_file_path(&path).ok()?;
            Some(json!({"uri": uri.as_str(), "name": attachment["name"]}))
        })
        .collect()
}

fn trim_message_text(text: &str) -> String {
    let leading = regex::Regex::new(r"^\s*\n").expect("leading blank lines");
    let trimmed = leading.replace(text, "").trim_end().to_owned();
    let body = trimmed.trim_start().to_owned();
    let slash = regex::Regex::new(r"^/[^\s/]+(?:\s|$)").expect("slash command");
    if trimmed.contains('\n') && !slash.is_match(&body) {
        trimmed
    } else {
        body
    }
}

/// `sessionOfEvent`.
fn session_of_event(event: &Value) -> Option<String> {
    if event["type"] == "form.created" {
        return event["data"]["form"]["sessionID"]
            .as_str()
            .map(str::to_owned);
    }
    event["data"]["sessionID"].as_str().map(str::to_owned)
}

fn is_execution_end(kind: &str) -> bool {
    matches!(
        kind,
        "session.execution.succeeded"
            | "session.execution.failed"
            | "session.execution.interrupted"
    )
}

fn agent_feedback(providers: &Providers) -> String {
    crate::server_config::read_settings(&providers.engine().config.settings_path())
        .get("agentFeedback")
        .and_then(|feedback| feedback.get("mode"))
        .and_then(Value::as_str)
        .unwrap_or("off")
        .to_owned()
}

fn instance(providers: &Providers, instance_id: &str) -> Value {
    crate::server_config::read_settings(&providers.engine().config.settings_path())
        .get("providerInstances")
        .and_then(|instances| instances.get(instance_id))
        .cloned()
        .unwrap_or(Value::Null)
}

fn host_cwd() -> std::path::PathBuf {
    std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("/"))
}

fn semver_at_least(version: &str, minimum: (u64, u64, u64)) -> bool {
    let mut parts = version
        .trim_start_matches('v')
        .split(['.', '-', '+'])
        .map(|part| part.parse::<u64>().unwrap_or(0));
    let found = (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    );
    found >= minimum
}

fn session_path(session_id: &str, rest: &str) -> String {
    format!(
        "/api/session/{}{rest}",
        url::form_urlencoded::byte_serialize(session_id.as_bytes()).collect::<String>()
    )
}

impl OcSession {
    fn thread(&self, session_id: &str) -> Option<Arc<Mutex<ThreadState>>> {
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
    fn set_status(&self, thread_id: &str, status: &str, engine: &Arc<super::Engine>) -> Vec<Event> {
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
        if !others.is_empty() {
            let engine = engine.clone();
            tokio::spawn(async move {
                for event in others {
                    let _ = engine.write(vec![event], Vec::new()).await;
                }
            });
        }
        vec![self.session_event(thread_id, &payload)]
    }

    /// The status a settled turn leaves the session in.
    fn idle_status(&self) -> &'static str {
        if !lock(&self.requests).is_empty() {
            return "waiting";
        }
        let running = lock(&self.threads)
            .values()
            .any(|state| lock(state).active.is_some());
        if running { "running" } else { "ready" }
    }

    /// `readModels`: the directory's catalog, kept once it lists anything.
    async fn read_models(&self, directory: &str) {
        let listed = tokio::time::timeout(
            INVENTORY_TIMEOUT,
            self.conn.get("/api/model", &location(directory)),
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

    fn window_of(&self, directory: &str, model: &str) -> Option<i64> {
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
                        if let Ok(list) = self.conn.get("/api/agent", &location(directory)).await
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
        grants: &[Value],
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
            runtime_mode,
            interaction_mode,
            &paths,
            grants,
            &mcp_server_name(app_thread_id),
            &user,
        )
    }

    /// `writeRules`.
    async fn write_rules(
        &self,
        state: &Arc<Mutex<ThreadState>>,
        runtime_mode: &str,
        interaction_mode: &str,
    ) -> Result<(), HttpError> {
        let (directory, agent, grants, app_thread_id, session_id, current, registered) = {
            let state = lock(state);
            (
                state.directory.clone(),
                state.agent.clone(),
                state.grants.clone(),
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
                &grants,
                (runtime_mode, interaction_mode),
                &app_thread_id,
                &registered,
            )
            .await;
        if !same_rules(current.as_ref(), &rules) {
            self.conn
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
            instructions: None,
            title,
            mcp: None,
            user_mcp: Vec::new(),
            active: None,
            stranded_steers: Vec::new(),
            unsettled: false,
            loaded_key: None,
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
            self.conn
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

    /// `stopLeftoverRequests`: requests a previous server left open are rejected or cancelled.
    async fn stop_leftover_requests(&self, state: &Arc<Mutex<ThreadState>>) {
        let session_id = lock(state).session_id.clone();
        let listed = tokio::time::timeout(Duration::from_secs(5), async {
            let permissions = self
                .conn
                .get(&session_path(&session_id, "/permission"), &[])
                .await?;
            let forms = self
                .conn
                .get(&session_path(&session_id, "/form"), &[])
                .await?;
            Ok::<_, HttpError>((permissions, forms))
        })
        .await;
        let Ok(Ok((permissions, forms))) = listed else {
            eprintln!("opencode: could not list a session's open requests");
            return;
        };
        let list = |value: &Value| {
            value["data"]
                .as_array()
                .or_else(|| value.as_array())
                .cloned()
                .unwrap_or_default()
        };
        let (permissions, forms) = (list(&permissions), list(&forms));
        if permissions.is_empty() && forms.is_empty() {
            return;
        }
        lock(state).unsettled = true;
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
    async fn stop_stale(&self, session_id: &str, kind: &str, id: &str) {
        let request = async {
            if kind == "permission" {
                self.conn
                    .post(
                        &session_path(session_id, &format!("/permission/{id}/reply")),
                        &with_nulls(json!({"decision": "reject"}), &["message"]),
                    )
                    .await
            } else {
                self.conn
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
        self.gone.store(true, std::sync::atomic::Ordering::SeqCst);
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
        server::release(&self.instance_id, &self.conn).await;
    }
}

/// Routes the server's events to the turn running in the session each names.
async fn route_events(session: Weak<OcSession>, mut events: mpsc::UnboundedReceiver<Value>) {
    while let Some(event) = events.recv().await {
        let Some(session) = session.upgrade() else {
            return;
        };
        let kind = event["type"].as_str().unwrap_or_default().to_owned();
        let Some(session_id) = session_of_event(&event) else {
            continue;
        };
        let Some(state) = session.thread(&session_id) else {
            continue;
        };
        let (active, unsettled) = {
            let mut state = lock(&state);
            if is_execution_end(&kind) && state.unsettled {
                state.unsettled = false;
                continue;
            }
            (state.active.clone(), state.unsettled)
        };
        match active {
            Some(active) => {
                let _ = active.tx.send(Msg::Event(event));
            }
            None if unsettled && (kind == "permission.asked" || kind == "form.created") => {
                let (kind, id) = if kind == "permission.asked" {
                    (
                        "permission",
                        event["data"]["id"].as_str().unwrap_or_default().to_owned(),
                    )
                } else {
                    (
                        "form",
                        event["data"]["form"]["id"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned(),
                    )
                };
                session.stop_stale(&session_id, kind, &id).await;
            }
            None => {}
        }
    }
    // Reconnecting is not ported: every running turn fails and the next turn opens a new session.
    let Some(session) = session.upgrade() else {
        return;
    };
    session
        .gone
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let actives: Vec<Active> = lock(&session.threads)
        .values()
        .filter_map(|state| lock(state).active.clone())
        .collect();
    for active in actives {
        let _ = active.tx.send(Msg::StreamLost);
    }
}

impl Sessions {
    async fn get(&self, provider_session_id: &str) -> Option<Arc<OcSession>> {
        self.by_id.lock().await.get(provider_session_id).cloned()
    }

    pub async fn live_ids(&self) -> Vec<String> {
        self.by_id.lock().await.keys().cloned().collect()
    }

    /// `openSession`: borrows the server, subscribes before any call, and reads the cwd's models.
    async fn open(
        &self,
        providers: &Arc<Providers>,
        start: &RunStartContext,
        provider_session_id: &str,
    ) -> Result<Arc<OcSession>, ProviderError> {
        let mut sessions = self.by_id.lock().await;
        if let Some(session) = sessions.get(provider_session_id)
            && !session.gone.load(std::sync::atomic::Ordering::SeqCst)
        {
            return Ok(session.clone());
        }
        if let Some(stale) = sessions.remove(provider_session_id) {
            stale.close().await;
        }
        let instance_id = start.instance_id().to_owned();
        let open_error = |detail: String| {
            eprintln!("opencode: session failed to open: {detail}");
            ProviderError::SessionOpen {
                driver: DRIVER.to_owned(),
                provider_session_id: provider_session_id.to_owned(),
            }
        };
        let launch =
            super::status_opencode::launch_of(&instance(providers, &instance_id), &host_cwd());
        let conn = server::borrow(&instance_id, &launch)
            .await
            .map_err(open_error)?;
        // Node routes 1.x to its v1 adapter, which this server does not have.
        if !super::status_opencode::is_v2(&conn.version) {
            server::release(&instance_id, &conn).await;
            return Err(open_error(format!(
                "OpenCode {} is not supported; this server runs OpenCode 2.x sessions only.",
                conn.version
            )));
        }
        let events = match conn.subscribe().await {
            Ok(events) => events,
            Err(error) => {
                server::release(&instance_id, &conn).await;
                return Err(open_error(error.message()));
            }
        };
        let now = now_iso();
        let native_goals = semver_at_least(&conn.version, (2, 2, 5));
        let session = Arc::new(OcSession {
            instance_id: instance_id.clone(),
            provider_session_id: provider_session_id.to_owned(),
            conn,
            payload: Mutex::new(canonical_session(json!({
                "id": provider_session_id,
                "driver": DRIVER,
                "providerInstanceId": instance_id,
                "status": "ready",
                "cwd": start.cwd,
                "model": start.model(),
                "capabilities": adapter::capabilities(native_goals),
                "createdAt": now,
                "updatedAt": now,
                "lastError": null,
            }))),
            threads: Mutex::new(HashMap::new()),
            bound: Mutex::new(Vec::new()),
            requests: Mutex::new(HashMap::new()),
            catalogs: Mutex::new(HashMap::new()),
            agent_rules: Mutex::new(HashMap::new()),
            leases: Mutex::new(HashMap::new()),
            mcp: providers.mcp.clone(),
            router: Mutex::new(None),
            gone: std::sync::atomic::AtomicBool::new(false),
        });
        *lock(&session.router) = Some(tokio::spawn(route_events(Arc::downgrade(&session), events)));
        session.read_models(&start.cwd).await;
        sessions.insert(provider_session_id.to_owned(), session.clone());
        Ok(session)
    }

    pub async fn interrupt(
        &self,
        provider_session_id: &str,
        provider_turn_id: &str,
    ) -> Option<Result<(), String>> {
        let session = self.get(provider_session_id).await?;
        let active = lock(&session.threads)
            .values()
            .filter_map(|state| lock(state).active.clone())
            .find(|active| active.provider_turn_id == provider_turn_id);
        let Some(active) = active else {
            return Some(Ok(()));
        };
        let (reply, answer) = oneshot::channel();
        if active.tx.send(Msg::Interrupt(reply)).is_err() {
            return Some(Ok(()));
        }
        Some(answer.await.unwrap_or(Ok(())))
    }

    /// `steerTurn`.
    pub async fn steer(
        &self,
        provider_session_id: &str,
        provider_turn_id: &str,
        message: &super::SteerMessage,
    ) -> Option<Result<(), String>> {
        let session = self.get(provider_session_id).await?;
        let not_active = || format!("OpenCode turn {provider_turn_id} is not active");
        let active = lock(&session.threads)
            .values()
            .filter_map(|state| lock(state).active.clone())
            .find(|active| active.provider_turn_id == provider_turn_id);
        let Some(active) = active else {
            return Some(Err(not_active()));
        };
        let (reply, answer) = oneshot::channel();
        let steer = Msg::Steer {
            message_id: message.message_id.clone(),
            text: message.text.clone(),
            attachments: message.attachments.clone(),
            reply,
        };
        if active.tx.send(steer).is_err() {
            return Some(Err(not_active()));
        }
        Some(answer.await.unwrap_or_else(|_| Err(not_active())))
    }

    /// `respondToRuntimeRequest`; `Ok(false)` when no OpenCode session showed the request.
    pub async fn respond(
        &self,
        provider_session_id: &str,
        request_id: &str,
        decision: Option<&str>,
        answers: Option<&Map<String, Value>>,
    ) -> Result<bool, ProviderError> {
        let Some(session) = self.get(provider_session_id).await else {
            return Ok(false);
        };
        let no_request = || failed(format!("No pending OpenCode request {request_id}"));
        let asking = lock(&session.requests).get(request_id).cloned();
        let active = asking
            .and_then(|session_id| session.thread(&session_id))
            .and_then(|state| lock(&state).active.clone())
            .ok_or_else(no_request)?;
        let (reply, answer) = oneshot::channel();
        active
            .tx
            .send(Msg::Respond {
                request_id: request_id.to_owned(),
                decision: decision.map(str::to_owned),
                answers: answers.cloned(),
                reply,
            })
            .map_err(|_| no_request())?;
        answer.await.map_err(|_| no_request())?.map_err(failed)?;
        Ok(true)
    }

    /// `unloadThread`: a thread with no running turn is forgotten and its MCP server removed.
    pub async fn detach(&self, provider_session_id: &str, thread_id: &str) -> bool {
        let Some(session) = self.get(provider_session_id).await else {
            return false;
        };
        let Some(state) = session.thread_for_app(thread_id) else {
            return true;
        };
        let (session_id, mcp, idle, user_mcp) = {
            let state = lock(&state);
            (
                state.session_id.clone(),
                state.mcp.clone(),
                state.active.is_none(),
                state.user_mcp.clone(),
            )
        };
        if !idle {
            return true;
        }
        lock(&session.threads).remove(&session_id);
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
        taken.into_iter().map(|(id, _)| id).collect()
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
        server::shutdown().await;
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
    let key = |native_id: &str| {
        json!({
            "providerThread": native_id,
            "modelSelection": start.run["modelSelection"],
            "runtimePolicy": [start.runtime_mode, start.interaction_mode, directory],
        })
        .to_string()
    };
    if let Some(id) = recorded.as_deref()
        && let Some(state) = session.thread(id)
        && lock(&state).loaded_key == Some(key(id))
    {
        return Ok((state, Value::Null));
    }
    if let Some(session_id) = recorded {
        session.read_models_once(&directory).await;
        let native = session
            .conn
            .get(&session_path(&session_id, ""), &[])
            .await
            .map_err(|error| error.load_message())?;
        let native = native.get("data").cloned().unwrap_or(native);
        let loaded = session.thread(&session_id).is_some();
        let native_directory = native["location"]["directory"].as_str().map(str::to_owned);
        let state = session.register(&native, &start.thread_id, &directory);
        if !loaded {
            session.stop_leftover_requests(&state).await;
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
                .conn
                .post(
                    &session_path(&session_id, "/move"),
                    &json!({"directory": directory}),
                )
                .await
                .map_err(|error| error.load_message())?;
        }
        lock(&state).loaded_key = Some(key(&session_id));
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
            &[],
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
        .conn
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
    lock(&state).loaded_key = Some(key(created["id"].as_str().unwrap_or_default()));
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
            session.conn.call(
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
    if fresh && !semver_at_least(&session.conn.version, (2, 2, 6)) {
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
        .filter(|_| !session.conn.external)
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
            session.conn.call(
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
        if mcp_available && fresh && !semver_at_least(&session.conn.version, (2, 2, 6)) {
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
            .conn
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
            session.conn.call(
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
    start: RunStartContext,
    run_id: &str,
) -> Result<(), ProviderError> {
    let instance_id = start.instance_id().to_owned();
    let provider_session_id = super::session_id_for(DRIVER, &instance_id, &start.thread_id);
    let engine = providers.engine().clone();
    let session = providers
        .opencode
        .open(providers, &start, &provider_session_id)
        .await?;
    let attached = {
        let mut bound = lock(&session.bound);
        let attached = !bound.contains(&start.thread_id);
        if attached {
            bound.push(start.thread_id.clone());
        }
        attached
    };
    if let Some((credential, _)) = start.prepare_mcp(providers, true).await {
        let mut leases = lock(&session.leases);
        if !leases.contains_key(&start.thread_id) {
            leases.insert(start.thread_id.clone(), providers.mcp.hold(&credential));
        }
    }
    if attached {
        let payload = lock(&session.payload).clone();
        engine
            .write(
                vec![
                    Event::new(
                        &start.thread_id,
                        "provider-session.attached",
                        &now_iso(),
                        payload,
                    )
                    .driver(Some(DRIVER))
                    .instance(Some(&instance_id)),
                ],
                Vec::new(),
            )
            .await
            .map_err(|error| failed(error.to_string()))?;
    }
    let (state, reported_model) = load_thread(&session, &start)
        .await
        .map_err(ProviderError::ThreadLoad)?;
    let session_id = lock(&state).session_id.clone();
    if let Some(active) = &lock(&state).active {
        return Err(failed(format!(
            "OpenCode session {session_id} already has an active turn ({})",
            active.provider_turn_id
        )));
    }
    let handoffs = providers
        .prepare_handoffs(&start, &session_id, true, false)
        .await?;
    let payload = lock(&session.payload).clone();
    let mut events = session_events(&start.thread_id, DRIVER, &instance_id, &payload, false);
    let run_ordinal = start.run["ordinal"].clone();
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
            thread["pendingBackgroundTasks"] = json!([]);
            if thread.get("goal").is_none() {
                thread["goal"] = Value::Null;
            }
            handoffs.shape_running_thread(&start, thread, false);
        },
    );
    events.extend(begun);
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
    let provider_turn = json!({
        "id": crate::orchestration::ids::provider_turn(DRIVER, &native_turn_id),
        "providerThreadId": started.provider_thread_id,
        "nodeId": started.root_node_id,
        "runAttemptId": started.attempt["id"],
        "nativeTurnRef": adapter::native_ref(&prompt_id, "weak"),
        "ordinal": start.provider_turn_ordinal,
        "status": "running",
        "startedAt": now_iso(),
        "completedAt": null,
    });
    let window = session.window_of(&start.cwd, start.model());
    let turn = OcTurn::new(
        Ctx {
            thread_id: start.thread_id.clone(),
            run_id: run_id.to_owned(),
            root_node_id: started.root_node_id.clone(),
            provider_thread_id: started.provider_thread_id.clone(),
            instance_id: instance_id.clone(),
            session_id: session_id.clone(),
        },
        provider_turn,
        window,
    );

    // Setup before the turn begins; a failure here fails the run start.
    let setup = async {
        let agent = if start.interaction_mode == "plan" {
            "plan"
        } else {
            "build"
        };
        if lock(&state).agent != agent {
            session
                .conn
                .post(
                    &session_path(&session_id, "/agent"),
                    &json!({"agent": agent}),
                )
                .await?;
            lock(&state).agent = agent.to_owned();
        }
        session
            .write_rules(&state, &start.runtime_mode, &start.interaction_mode)
            .await?;
        // A root thread's seed or generated title is left to OpenCode, which titles the session.
        let title = start.thread_title.trim();
        if start.title_pinned && !title.is_empty() && lock(&state).title.as_deref() != Some(title) {
            let written = tokio::time::timeout(
                REQUEST_REPLY_TIMEOUT,
                session.conn.call(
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
        if let Some(model) = session.listed_model_ref(&start.run["modelSelection"], &start.cwd) {
            let current = lock(&state).model.clone();
            if !same_model(&model, current.as_ref()) {
                session
                    .conn
                    .post(
                        &session_path(&session_id, "/model"),
                        &json!({"model": model}),
                    )
                    .await?;
                lock(&state).model = Some(model);
            }
        }
        cancel_stranded_steers(&session, &state).await;
        prepare_turn(providers, &session, &state, &start).await
    };
    let malformed = session
        .listed_model_ref(&start.run["modelSelection"], &start.cwd)
        .is_none();
    if !malformed {
        setup.await.map_err(|error| failed(error.message()))?;
    }

    // `beginTurn`.
    let (tx, rx) = mpsc::unbounded_channel();
    lock(&state).active = Some(Active {
        provider_turn_id: turn.provider_turn_id(),
        tx: tx.clone(),
    });
    let mut opening = session.set_status(&start.thread_id, "running", &engine);
    opening.push(turn.running_event());
    // The adapter's own record carries no context usage; only the run start's write does.
    started.provider_thread["contextUsage"] = Value::Null;
    let mut thread = started.provider_thread.clone();
    thread["status"] = json!("active");
    thread["updatedAt"] = json!(now_iso());
    let thread = canonical_provider_thread(thread);
    opening.push(turn.event(
        "provider-thread.updated",
        &started.root_node_id,
        thread.clone(),
    ));
    let writer = Writer::new(engine.clone(), started.streaming);
    writer.emit(opening);
    let mut runner = TurnRunner {
        providers: providers.clone(),
        session: session.clone(),
        state: state.clone(),
        turn,
        started,
        thread,
        writer: Some(writer),
        pending: Vec::new(),
        steers: HashSet::new(),
        settled_inbox: HashSet::new(),
        held_end: None,
        done: false,
        stop_seen: false,
    };
    if malformed {
        let failure = super::cursor_adapter::failure(
            &format!(
                "OpenCode model '{}' must use provider/model format",
                start.model()
            ),
            "validation_error",
            None,
        );
        runner.finish("failed", Some(failure)).await;
        return Ok(());
    }
    // `submit`.
    let text = start.text.trim().to_owned();
    let compact = text == "/compact" && start.attachments.is_empty();
    runner.turn.unsent = false;
    let conn = session.conn.clone();
    let prompt_path = if compact {
        session_path(&session_id, "/compact")
    } else {
        session_path(&session_id, "/prompt")
    };
    let body = if compact {
        json!({"id": prompt_id})
    } else {
        let mut body = json!({"id": prompt_id});
        body["text"] = json!(trim_message_text(&super::attachments::text_with_paths(
            &handoffs.prompt(&start.text),
            &start.attachments,
            &providers.engine().config.attachments_dir(),
        )));
        let files = prompt_files(&conn, &start.attachments, providers);
        if !files.is_empty() {
            body["files"] = json!(files);
        }
        with_nulls(body, &["delivery", "resume"])
    };
    tokio::spawn(async move {
        if let Err(error) = conn.post(&prompt_path, &body).await {
            let _ = tx.send(Msg::PromptFailed(error));
        }
    });
    tokio::spawn(runner.run(rx));
    Ok(())
}

struct TurnRunner {
    providers: Arc<Providers>,
    session: Arc<OcSession>,
    state: Arc<Mutex<ThreadState>>,
    turn: OcTurn,
    started: Started,
    /// The provider thread as last published.
    thread: Value,
    writer: Option<Writer>,
    pending: Vec<Pending>,
    steers: HashSet<String>,
    settled_inbox: HashSet<String>,
    held_end: Option<(String, Option<Value>)>,
    done: bool,
    stop_seen: bool,
}

impl TurnRunner {
    fn emit(&self, events: Vec<Event>) {
        if let Some(writer) = &self.writer {
            writer.emit(events);
        }
    }

    fn session_id(&self) -> String {
        self.turn.ctx.session_id.clone()
    }

    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<Msg>) {
        let engine = self.providers.engine().clone();
        let stopped = super::settled_by_command(&engine, &self.started.run_id);
        tokio::pin!(stopped);
        while !self.done {
            tokio::select! {
                message = rx.recv() => match message {
                    Some(message) => self.handle(message).await,
                    None => break,
                },
                () = &mut stopped, if !self.stop_seen => {
                    self.stop_seen = true;
                    let _ = self.interrupt().await;
                }
            }
        }
    }

    async fn handle(&mut self, message: Msg) {
        match message {
            Msg::Event(event) => self.on_event(&event).await,
            Msg::Interrupt(reply) => {
                let result = self.interrupt().await;
                let _ = reply.send(result);
            }
            Msg::Respond {
                request_id,
                decision,
                answers,
                reply,
            } => {
                let result = self
                    .respond(&request_id, decision.as_deref(), answers.as_ref())
                    .await;
                let _ = reply.send(result);
            }
            Msg::Steer {
                message_id,
                text,
                attachments,
                reply,
            } => {
                let result = self.steer(&message_id, &text, &attachments).await;
                let _ = reply.send(result);
            }
            Msg::PromptFailed(error) => {
                if error.tag() == Some("SessionNotFoundError") {
                    let failure =
                        super::cursor_adapter::failure(SESSION_GONE, "provider_error", None);
                    self.finish_with("failed", Some(failure), "broken").await;
                    let session_id = self.session_id();
                    lock(&self.session.threads).remove(&session_id);
                    return;
                }
                if !CLEAR_PROMPT_REJECTIONS.contains(&error.tag().unwrap_or_default()) {
                    lock(&self.state).unsettled = true;
                }
                // `makeProviderFailure({ cause })`: none of the client's errors carry curated text.
                let failure = super::cursor_adapter::failure("", "provider_error", None);
                self.finish("failed", Some(failure)).await;
            }
            Msg::StreamLost => {
                let failure = super::cursor_adapter::failure(STREAM_LOST, "transport_error", None);
                self.finish("failed", Some(failure)).await;
            }
        }
    }

    async fn on_event(&mut self, event: &Value) {
        let kind = event["type"].as_str().unwrap_or_default();
        let data = &event["data"];
        match kind {
            "permission.asked" => self.on_permission(data),
            "form.created" => self.on_form(&data["form"]).await,
            "permission.replied" | "form.replied" | "form.cancelled" => {
                let native_id = if kind == "permission.replied" {
                    data["requestID"].as_str()
                } else {
                    data["id"].as_str().or_else(|| data["formID"].as_str())
                }
                .unwrap_or_default();
                let Some(index) = self
                    .pending
                    .iter()
                    .position(|entry| entry.native_id == native_id)
                else {
                    return;
                };
                if self.pending[index].answering {
                    return;
                }
                let answered = kind == "form.replied"
                    || (kind == "permission.replied" && data["reply"] != "reject");
                let entry = self.pending.remove(index);
                let mut events = self
                    .turn
                    .settle_request(&entry, if answered { "resolved" } else { "cancelled" });
                events.splice(0..0, self.forget_request(&entry));
                self.emit(events);
            }
            "session.model.selected" | "session.step.started" => {
                if kind == "session.model.selected" {
                    lock(&self.state).model = Some(data["model"].clone());
                }
                if let Some(thread) =
                    with_reported_model(&self.thread, &data["model"], &self.turn.ctx.instance_id)
                {
                    let mut thread = thread;
                    thread["updatedAt"] = json!(now_iso());
                    self.thread = canonical_provider_thread(thread);
                    let event = self.turn.event(
                        "provider-thread.updated",
                        &self.turn.ctx.root_node_id,
                        self.thread.clone(),
                    );
                    self.emit(vec![event]);
                }
                if kind == "session.step.started" {
                    let events = self.turn.on_event(event);
                    self.emit(events);
                }
            }
            "session.inbox.cancelled" | "session.inbox.delivered" => {
                let inbox_id = data["inboxID"].as_str().unwrap_or_default().to_owned();
                if self.steers.remove(&inbox_id) {
                    self.settled_inbox.insert(inbox_id);
                    if kind == "session.inbox.cancelled" {
                        self.end_if_settled().await;
                    }
                }
            }
            "session.execution.started" => self.held_end = None,
            "session.execution.succeeded" => {
                let status = if self.turn.interrupted {
                    "interrupted"
                } else {
                    "completed"
                };
                self.end_execution(status, None).await;
            }
            "session.execution.interrupted" => self.end_execution("interrupted", None).await,
            "session.execution.failed" => {
                let failure = adapter::error_failure(&data["error"], None);
                self.end_execution("failed", Some(failure)).await;
            }
            _ => {
                if kind == "session.step.ended" || kind == "session.step.failed" {
                    self.turn.window = self
                        .session
                        .window_of(&lock(&self.state).directory.clone(), &self.model_slug());
                }
                let events = self.turn.on_event(event);
                self.emit(events);
            }
        }
    }

    fn model_slug(&self) -> String {
        self.started.run["modelSelection"]["model"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }

    /// `forgetRequest`: the session leaves waiting once no request is open.
    fn forget_request(&self, entry: &Pending) -> Vec<Event> {
        let request_id = entry.request["id"].as_str().unwrap_or_default();
        let removed = lock(&self.session.requests).remove(request_id).is_some();
        let waiting = lock(&self.session.payload)["status"] == "waiting";
        if removed && waiting && lock(&self.session.requests).is_empty() {
            return self.session.set_status(
                &self.turn.ctx.thread_id,
                "running",
                self.providers.engine(),
            );
        }
        Vec::new()
    }

    /// Node persists session updates as they happen while the request waits in the run's commit
    /// queue, so the waiting session lands ahead of the request.
    fn show(&mut self, pending: Pending, events: Vec<Event>) {
        lock(&self.session.requests).insert(
            pending.request["id"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            self.session_id(),
        );
        self.pending.push(pending);
        let mut waiting =
            self.session
                .set_status(&self.turn.ctx.thread_id, "waiting", self.providers.engine());
        waiting.extend(events);
        self.emit(waiting);
    }

    /// `onPermissionAsked`.
    fn on_permission(&mut self, data: &Value) {
        let native_id = data["id"].as_str().unwrap_or_default().to_owned();
        if self
            .pending
            .iter()
            .any(|entry| entry.native_id == native_id)
        {
            return;
        }
        let action = data["action"].as_str().unwrap_or_default().to_owned();
        let tool = data["source"]["id"]
            .as_str()
            .and_then(|id| self.turn.tool_name(id));
        let strings = |value: &Value| -> Vec<String> {
            value
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        };
        let resources = strings(&data["resources"]);
        let save = strings(&data["save"]);
        let mut options = vec![
            json!({"decision": "cancel", "label": "Cancel"}),
            json!({"decision": "decline", "label": "Decline"}),
        ];
        if !save.is_empty() {
            options.push(json!({"decision": "acceptForSession",
                "label": adapter::session_grant_label(&action, &save)}));
        }
        options.push(json!({"decision": "accept", "label": "Approve"}));
        let body = json!({
            "type": "approval_request",
            "requestKind": adapter::permission_kind(&action, tool.as_deref()),
            "prompt": if resources.is_empty() { action.clone() } else { resources.join("\n") },
            "options": options,
        });
        let (pending, events) = self.turn.show_request(
            &self.session.provider_session_id,
            "permission",
            &native_id,
            &action,
            resources,
            save,
            Value::Null,
            body,
        );
        self.show(pending, events);
    }

    /// `onFormCreated`.
    async fn on_form(&mut self, form: &Value) {
        let native_id = form["id"].as_str().unwrap_or_default().to_owned();
        if self
            .pending
            .iter()
            .any(|entry| entry.native_id == native_id)
        {
            return;
        }
        match adapter::form_questions(form) {
            Ok(questions) => {
                let (pending, events) = self.turn.show_request(
                    &self.session.provider_session_id,
                    "form",
                    &native_id,
                    "",
                    Vec::new(),
                    Vec::new(),
                    form.clone(),
                    json!({"type": "user_input_request", "questions": questions}),
                );
                self.show(pending, events);
            }
            Err(unsupported) => {
                eprintln!("opencode: declined a form T3 Code cannot show ({unsupported})");
                let session_id = self.session_id();
                let cancelled = tokio::time::timeout(
                    REQUEST_REPLY_TIMEOUT,
                    self.session.conn.call(
                        reqwest::Method::DELETE,
                        &session_path(&session_id, &format!("/form/{native_id}")),
                        &[],
                        None,
                    ),
                )
                .await;
                if !matches!(cancelled, Ok(Ok(_))) {
                    self.abandon().await;
                    return;
                }
                lock(&self.state).unsettled = true;
                let failure = super::cursor_adapter::failure(
                    &format!(
                        "OpenCode asked for {unsupported}, which T3 Code can't show. The question was declined."
                    ),
                    "provider_error",
                    None,
                );
                self.finish("failed", Some(failure)).await;
            }
        }
    }

    /// `abandonRequest`.
    async fn abandon(&mut self) {
        eprintln!("opencode: could not answer a request; ending its turn");
        lock(&self.state).unsettled = true;
        let failure = super::cursor_adapter::failure(UNANSWERED, "provider_error", None);
        self.finish("failed", Some(failure)).await;
        let session_id = self.session_id();
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            self.session.conn.call(
                reqwest::Method::POST,
                &session_path(&session_id, "/interrupt"),
                &[],
                None,
            ),
        )
        .await;
    }

    /// `respondToRuntimeRequest`.
    async fn respond(
        &mut self,
        request_id: &str,
        decision: Option<&str>,
        answers: Option<&Map<String, Value>>,
    ) -> Result<(), String> {
        let Some(index) = self
            .pending
            .iter()
            .position(|entry| entry.request["id"] == request_id && !entry.answering)
        else {
            return Err(format!("No pending OpenCode request {request_id}"));
        };
        let permission = self.pending[index].native_type == "permission";
        if permission && decision.is_none() {
            return Err(format!(
                "OpenCode approval request {request_id} requires a decision"
            ));
        }
        self.pending[index].answering = true;
        let entry = self.pending[index].clone();
        let session_id = self.session_id();
        if permission && matches!(decision, Some("acceptForSession" | "acceptAlways")) {
            {
                let mut state = lock(&self.state);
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
            let (runtime, interaction) = (
                self.started.attempt["startedModes"]["runtimeMode"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                self.started.attempt["startedModes"]["interactionMode"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            );
            if let Err(error) = self
                .session
                .write_rules(&self.state, &runtime, &interaction)
                .await
            {
                eprintln!("opencode: could not save a session grant: {error}");
            }
        }
        if permission && decision == Some("decline") {
            let _ = tokio::time::timeout(
                REQUEST_REPLY_TIMEOUT,
                self.session.conn.post(
                    &session_path(&session_id, "/synthetic"),
                    &with_nulls(
                        json!({"text": adapter::declined_note(&entry.action, &entry.resources),
                            "delivery": "steer", "resume": false}),
                        &["description", "id"],
                    ),
                ),
            )
            .await;
        }
        let has_form_answer = answers.is_some() && !matches!(decision, Some("decline" | "cancel"));
        let gone = |error: &HttpError| {
            matches!(
                error.tag(),
                Some(
                    "PermissionNotFoundError"
                        | "SessionNotFoundError"
                        | "FormNotFoundError"
                        | "FormAlreadySettledError"
                )
            )
        };
        let delivery = async {
            if permission {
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
                self.session
                    .conn
                    .post(
                        &session_path(
                            &session_id,
                            &format!("/permission/{}/reply", entry.native_id),
                        ),
                        &body,
                    )
                    .await
            } else if has_form_answer {
                let answer = adapter::form_answer(&entry.form, answers.unwrap_or(&Map::new()));
                self.session
                    .conn
                    .post(
                        &session_path(&session_id, &format!("/form/{}/reply", entry.native_id)),
                        &json!({"answer": answer}),
                    )
                    .await
            } else {
                self.session
                    .conn
                    .call(
                        reqwest::Method::DELETE,
                        &session_path(&session_id, &format!("/form/{}", entry.native_id)),
                        &[],
                        None,
                    )
                    .await
            }
        };
        let delivered = match tokio::time::timeout(REQUEST_REPLY_TIMEOUT, delivery).await {
            Ok(Ok(_)) => true,
            Ok(Err(error)) => gone(&error),
            Err(_) => false,
        };
        if let Some(index) = self
            .pending
            .iter()
            .position(|candidate| candidate.request["id"] == request_id)
        {
            self.pending.remove(index);
        }
        let events = self.forget_request(&entry);
        self.emit(events);
        if !delivered {
            self.abandon().await;
            if !permission && has_form_answer {
                return Err(format!(
                    "Failed to respond to OpenCode request {request_id}."
                ));
            }
        }
        Ok(())
    }

    /// `steerTurn`.
    async fn steer(
        &mut self,
        message_id: &str,
        text: &str,
        attachments: &[Value],
    ) -> Result<(), String> {
        let not_active = || {
            format!(
                "OpenCode turn {} is not active",
                self.turn.provider_turn_id()
            )
        };
        if self.turn.interrupted || self.done {
            return Err(not_active());
        }
        let session_id = self.session_id();
        let inbox_id = format!("msg_t3_steer_{session_id}:{message_id}");
        if self.settled_inbox.contains(&inbox_id) {
            return Ok(());
        }
        self.steers.insert(inbox_id.clone());
        lock(&self.state)
            .stranded_steers
            .retain(|id| *id != inbox_id);
        let mut body = json!({"id": inbox_id});
        body["text"] = json!(trim_message_text(&super::attachments::text_with_paths(
            text,
            attachments,
            &self.providers.engine().config.attachments_dir(),
        )));
        let files = prompt_files(&self.session.conn, attachments, &self.providers);
        if !files.is_empty() {
            body["files"] = json!(files);
        }
        body["delivery"] = json!("steer");
        let body = with_nulls(body, &["resume"]);
        match self
            .session
            .conn
            .post(&session_path(&session_id, "/prompt"), &body)
            .await
        {
            Ok(_) => Ok(()),
            Err(error) => {
                self.steers.remove(&inbox_id);
                lock(&self.state).stranded_steers.push(inbox_id);
                self.end_if_settled().await;
                Err(error.message())
            }
        }
    }

    /// `interruptTurn`.
    async fn interrupt(&mut self) -> Result<(), String> {
        if self.done {
            return Ok(());
        }
        self.turn.interrupted = true;
        let session_id = self.session_id();
        let reply = tokio::time::timeout(
            INTERRUPT_TIMEOUT,
            self.session.conn.call(
                reqwest::Method::POST,
                &session_path(&session_id, "/interrupt"),
                &[],
                None,
            ),
        )
        .await;
        let reply = match reply {
            Err(_) => {
                return Err(format!(
                    "OpenCode did not confirm the interrupt of turn {} in time.",
                    self.turn.provider_turn_id()
                ));
            }
            Ok(Err(error)) => {
                self.turn.interrupted = false;
                return Err(error.message());
            }
            Ok(Ok(reply)) => reply,
        };
        let interrupted = reply["interrupted"]
            .as_bool()
            .or_else(|| reply["data"]["interrupted"].as_bool())
            .unwrap_or(false);
        if interrupted || self.done {
            return Ok(());
        }
        if self.held_end.is_some() {
            lock(&self.state).unsettled = true;
            self.finish("interrupted", None).await;
            cancel_stranded_steers(&self.session, &self.state).await;
            return Ok(());
        }
        if self.turn.unsent {
            self.finish("interrupted", None).await;
            return Ok(());
        }
        self.turn.interrupted = false;
        Err(format!(
            "OpenCode session {session_id} had nothing running to stop"
        ))
    }

    /// `endExecution`: a pending steer starts another execution that owns this turn.
    async fn end_execution(&mut self, status: &str, failure: Option<Value>) {
        if status == "completed" && !self.steers.is_empty() {
            self.held_end = Some((status.to_owned(), failure));
            return;
        }
        self.finish(status, failure).await;
    }

    /// `endIfSettled`.
    async fn end_if_settled(&mut self) {
        if self.steers.is_empty()
            && let Some((status, failure)) = self.held_end.take()
        {
            self.finish(&status, failure).await;
        }
    }

    async fn finish(&mut self, status: &str, failure: Option<Value>) {
        self.finish_with(status, failure, "reusable").await;
    }

    /// `finishTurn`.
    async fn finish_with(&mut self, status: &str, failure: Option<Value>, disposition: &str) {
        if self.done {
            return;
        }
        self.done = true;
        let prompt_dropped = status == "interrupted" && self.turn.unsent;
        let mut events = Vec::new();
        {
            let mut state = lock(&self.state);
            state.active = None;
            state.stranded_steers.extend(self.steers.drain());
        }
        for entry in std::mem::take(&mut self.pending) {
            let request_id = entry.request["id"].as_str().unwrap_or_default().to_owned();
            lock(&self.session.requests).remove(&request_id);
            events.extend(self.turn.settle_request(&entry, "cancelled"));
        }
        let window = self
            .session
            .window_of(&lock(&self.state).directory.clone(), &self.model_slug());
        if window.is_some() {
            self.turn.window = window;
        }
        let (closing, terminal) = self.turn.finish(status, failure.as_ref(), prompt_dropped);
        events.extend(closing);
        let engine = self.providers.engine().clone();
        // Node persists the session update as it happens, ahead of the burst still queued for the
        // run, so it lands before this finish's other events.
        let mut events: Vec<Event> = self
            .session
            .set_status(
                &self.turn.ctx.thread_id,
                self.session.idle_status(),
                &engine,
            )
            .into_iter()
            .chain(events)
            .collect();
        events.push(terminal);
        let mut thread = self.thread.clone();
        thread["status"] = json!(if disposition == "broken" {
            "error"
        } else {
            "idle"
        });
        thread["updatedAt"] = json!(now_iso());
        let thread = canonical_provider_thread(thread);
        events.push(self.turn.event(
            "provider-thread.updated",
            &self.turn.ctx.root_node_id,
            thread.clone(),
        ));
        if let Some(failure) = &failure {
            events.push(self.turn.failure_item(failure));
        }
        if failure
            .as_ref()
            .is_some_and(|failure| failure["class"] == "usage_limit")
        {
            let status = self.providers.status.clone();
            let instance_id = self.started.instance_id.clone();
            tokio::spawn(async move { status.refresh_usage(&instance_id).await });
        }
        let Some(writer) = self.writer.take() else {
            return;
        };
        writer.emit(events);
        let mut started = self.started.clone();
        started.provider_thread = thread;
        if self.stop_seen || run_settled(&engine, &started.run_id).await {
            writer.finish(Vec::new(), Vec::new()).await;
        } else {
            let terminal = finalize(&engine, &started, status, Vec::new()).await;
            writer.finish(terminal, checkpoint_effects(&started)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_access_rules_keep_mcp_to_the_thread() {
        let rules = session_rules(
            "full-access",
            "default",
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
