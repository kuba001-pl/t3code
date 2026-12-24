//! What a running session lets T3 do with its MCP servers (`ProviderAdapterV2McpApps`,
//! `ProviderAdapterV2McpSignIn`): list and call an app's tools, read its resources, and sign a
//! server in. Only Claude and Codex have a way to; no request starts an agent.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::watch;
use url::Url;

use super::acp::AcpError;
use super::claude::ClaudeSession;
use super::codex::CodexSession;
use super::mcp_app;
use super::stream_json::StreamError;
use super::{Providers, lock};
use crate::orchestration::str_field;
use crate::workspace::wire::{error_defect, tagged_defect};

pub(crate) enum Failure {
    /// No agent process runs the thread any more.
    Stopped,
    /// The agent has no such thing.
    Unsupported,
    /// `ProviderMcpSignInError`: text for the person.
    SignIn(String),
    /// `ProviderAdapterProtocolError`, as the cause a client gets.
    Failed(Value),
}

/// A sign-in Codex started, waiting for its callback page on this machine to be opened.
pub(super) struct CodexSignIn {
    redirect: Url,
    state: String,
    succeeded: watch::Sender<Option<bool>>,
}

pub(crate) enum Live {
    Claude(Arc<ClaudeSession>),
    Codex {
        session: Arc<CodexSession>,
        thread_id: String,
        native: String,
    },
}

fn protocol(driver: &str, detail: &str, cause: Option<Value>) -> Failure {
    let message = format!("{driver} provider protocol error: {detail}.");
    Failure::Failed(tagged_defect(
        "ProviderAdapterProtocolError",
        message,
        cause,
    ))
}

fn claude_failure(detail: &str) -> impl FnOnce(StreamError) -> Failure + '_ {
    move |error| {
        let text = match error {
            StreamError::Refused(text) => text,
            StreamError::Closed => "Query closed before response received".to_owned(),
            StreamError::Spawn(error) => error.to_string(),
        };
        let cause = tagged_defect(
            "ClaudeAgentSdkQueryRunnerError",
            "Claude Agent SDK query failed.",
            Some(error_defect(text)),
        );
        protocol("claudeAgent", detail, Some(cause))
    }
}

fn codex_failure(detail: &str) -> impl FnOnce(AcpError) -> Failure + '_ {
    move |_| protocol("codex", detail, None)
}

/// `pastedUrl`: an address copied from the browser's bar, which can hide its scheme.
fn pasted_url(text: &str, scheme: &str) -> Option<Url> {
    let text = crate::mcp_oauth::js_trim(text);
    let has_scheme = text.split_once("://").is_some_and(|(scheme, _)| {
        scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
    });
    let url = if has_scheme {
        Url::parse(text)
    } else {
        Url::parse(&format!("{scheme}://{text}"))
    };
    url.ok()
}

/// `oauthCallbackUrl`: the pasted address, if it answers this sign-in.
fn callback_url(text: &str, sign_in: &CodexSignIn) -> Option<Url> {
    let expected = &sign_in.redirect;
    let url = pasted_url(text, expected.scheme())?;
    let all = |name: &str| -> Vec<String> {
        url.query_pairs()
            .filter(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
            .collect()
    };
    let (states, codes, errors) = (all("state"), all("code"), all("error"));
    let one = |values: &[String]| matches!(values, [value] if !value.is_empty());
    let answers = (one(&codes) && errors.is_empty()) || (one(&errors) && codes.is_empty());
    (text.encode_utf16().count() <= 16_384
        && url.origin() == expected.origin()
        && url.path() == expected.path()
        && url.username().is_empty()
        && url.password().is_none_or(str::is_empty)
        && url.fragment().is_none_or(str::is_empty)
        && matches!(states.as_slice(), [state] if *state == sign_in.state)
        && answers)
        .then_some(url)
}

impl Providers {
    /// The session behind a provider thread, when its agent runs and reaches MCP servers.
    pub(crate) async fn mcp_live(&self, provider_thread: &Value) -> Result<Live, Failure> {
        let Some(id) = str_field(provider_thread, "providerSessionId") else {
            return Err(Failure::Stopped);
        };
        let native = str_field(&provider_thread["nativeThreadRef"], "nativeId");
        if self.claude.has(id).await {
            let live = self.claude.live(id, native.unwrap_or_default()).await;
            return live.map(Live::Claude).ok_or(Failure::Stopped);
        }
        if let Some(session) = self.codex.find(id).await {
            let native = native.ok_or_else(|| {
                let thread = str_field(provider_thread, "id").unwrap_or_default();
                let detail =
                    format!("Provider thread {thread} is missing a native Codex thread id.");
                protocol("codex", &detail, None)
            })?;
            return Ok(Live::Codex {
                session,
                thread_id: str_field(provider_thread, "appThreadId")
                    .unwrap_or_default()
                    .to_owned(),
                native: native.to_owned(),
            });
        }
        Err(if self.is_live(id).await {
            Failure::Unsupported
        } else {
            Failure::Stopped
        })
    }
}

/// `list_permission_rules`: every rule in effect; an error when Claude skipped a settings file.
async fn claude_rules(session: &ClaudeSession) -> Result<Vec<Value>, StreamError> {
    let read = session
        .control(json!({"subtype": "list_permission_rules"}))
        .await?;
    let state = &read["state"];
    let skipped = state["errors"].as_array().map_or(0, Vec::len);
    if skipped > 0 {
        let text = format!("Claude skipped {skipped} settings file(s)");
        return Err(StreamError::Refused(text));
    }
    let is_rule = |rule: &Value| {
        matches!(rule["behavior"].as_str(), Some("allow" | "deny" | "ask"))
            && rule["rule"].is_string()
            && (rule["notInEffect"].is_null() || rule["notInEffect"].is_boolean())
    };
    match state["rules"].as_array() {
        Some(rules) if rules.iter().all(is_rule) => Ok(rules.clone()),
        _ => Err(StreamError::Refused(
            "Claude's permission rules have an unknown shape".to_owned(),
        )),
    }
}

/// `claudeRulesMayCoverMcpTools`: broader than Claude's matcher, which also knows server aliases
/// T3 cannot list. A false match only refuses a card's call, or asks first.
fn may_cover(rules: &[Value], behaviors: &[&str]) -> bool {
    rules.iter().any(|entry| {
        let rule = entry["rule"].as_str().unwrap_or_default();
        let name = rule.split('(').next().unwrap_or_default();
        behaviors.iter().any(|one| entry["behavior"] == *one)
            && entry["notInEffect"] != true
            && (name.starts_with("mcp__") || name.contains('*'))
    })
}

/// `claudeMcpToolForApps`: apps expect MCP's `*Hint` names and an input schema, which the CLI does
/// not report. A card's calls skip Claude's permission check, so a tool counts as read-only only
/// when no ask or deny rule may cover it.
fn claude_tool(tool: &Value, rules: Option<&[Value]>) -> Value {
    let reported = &tool["annotations"];
    let mut annotations = json!({});
    let is_free = rules.is_some_and(|rules| !may_cover(rules, &["ask", "deny"]));
    for (from, to) in [
        ("readOnly", "readOnlyHint"),
        ("destructive", "destructiveHint"),
        ("openWorld", "openWorldHint"),
    ] {
        let value = reported.get(from);
        if let Some(value) = value.filter(|value| from != "readOnly" || **value != true || is_free)
        {
            annotations[to] = value.clone();
        }
    }
    let mut listed = json!({"name": tool["name"]});
    if let Some(description) = tool.get("description") {
        listed["description"] = description.clone();
    }
    listed["inputSchema"] = json!({"type": "object"});
    if let Some(meta) = tool.get("_meta") {
        listed["_meta"] = meta.clone();
    }
    listed["annotations"] = annotations;
    listed
}

/// `mcpAppServerStatuses`: servers can connect after an app was shown, and then one's tool names
/// can hide another's.
async fn claude_servers(session: &ClaudeSession, server: &str) -> Result<Vec<Value>, Failure> {
    if !session.shows_apps() {
        let detail = "This Claude process does not support MCP Apps.";
        return Err(protocol("claudeAgent", detail, None));
    }
    let servers = session
        .mcp_servers()
        .await
        .map_err(claude_failure("Failed to list Claude MCP tools."))?;
    if mcp_app::claude_overlaps(&servers, server) {
        let detail = "Another MCP server's tool names overlap this app's server.";
        return Err(protocol("claudeAgent", detail, None));
    }
    Ok(servers)
}

fn claude_tools<'a>(servers: &'a [Value], server: &str) -> &'a [Value] {
    let server = servers.iter().find(|one| one["name"] == server);
    server
        .and_then(|server| server["tools"].as_array())
        .map_or(&[], Vec::as_slice)
}

impl Live {
    pub(crate) async fn list_tools(
        &self,
        providers: &Providers,
        server: &str,
    ) -> Result<Vec<Value>, Failure> {
        match self {
            Self::Claude(session) => {
                let servers = claude_servers(session, server).await?;
                let rules = claude_rules(session).await.ok();
                let tools = claude_tools(&servers, server).iter();
                Ok(tools
                    .map(|tool| claude_tool(tool, rules.as_deref()))
                    .collect())
            }
            Self::Codex { native, .. } => {
                let request = json!({"threadId": native, "serverName": server,
                    "detail": "toolsAndAuthOnly"});
                let listed = self
                    .codex(providers, "mcpServerStatus/list", request)
                    .await
                    .map_err(codex_failure("Failed to list Codex MCP tools."))?;
                let servers = listed["data"].as_array().into_iter().flatten();
                let tools = servers
                    .filter(|one| one["name"] == server)
                    .find_map(|one| one["tools"].as_object());
                Ok(tools
                    .into_iter()
                    .flat_map(|tools| tools.values().cloned())
                    .collect())
            }
        }
    }

    pub(crate) async fn call_tool(
        &self,
        providers: &Providers,
        server: &str,
        tool: &str,
        arguments: &Value,
    ) -> Result<Value, Failure> {
        match self {
            Self::Claude(session) => {
                let servers = claude_servers(session, server).await?;
                let named = |tool: &str| mcp_app::claude_tool_name(server, tool);
                let name = named(tool);
                // `refresh.weather` and `refresh_weather` reach Claude as one name.
                let same = claude_tools(&servers, server)
                    .iter()
                    .filter(|one| one["name"].as_str().is_some_and(|one| named(one) == name));
                if same.count() > 1 {
                    let detail = "Another tool on this MCP server has the same Claude tool name.";
                    return Err(protocol("claudeAgent", detail, None));
                }
                // `mcp_call` skips Claude's permission check, so its deny rules are applied here.
                let unread = format!(
                    "Claude's permission rules could not be read, so {name} was not called."
                );
                let rules = claude_rules(session)
                    .await
                    .map_err(claude_failure(&unread))?;
                if may_cover(&rules, &["deny"]) {
                    let detail =
                        format!("A Claude deny rule may cover {name}, so it was not called.");
                    return Err(protocol("claudeAgent", &detail, None));
                }
                let result = session
                    .control(
                        json!({"subtype": "mcp_call", "tool": name, "arguments": arguments,
                        "result_not_for_model": true}),
                    )
                    .await
                    .map_err(claude_failure("Claude MCP tool call failed."))?;
                Ok(mcp_app::claude_call_result(Some(&result)))
            }
            Self::Codex { native, .. } => {
                let request = json!({"threadId": native, "server": server, "tool": tool,
                    "arguments": arguments});
                let answer = self
                    .codex(providers, "mcpServer/tool/call", request)
                    .await
                    .map_err(codex_failure("Codex MCP tool call failed."))?;
                let mut result = json!({"content": answer["content"]});
                if let Some(structured) = answer.get("structuredContent") {
                    result["structuredContent"] = structured.clone();
                }
                if answer["isError"] == true {
                    result["isError"] = json!(true);
                }
                if let Some(meta) = answer.get("_meta") {
                    result["_meta"] = meta.clone();
                }
                Ok(result)
            }
        }
    }

    pub(crate) async fn read_resource(
        &self,
        providers: &Providers,
        server: &str,
        uri: &str,
    ) -> Result<Value, Failure> {
        let read = match self {
            Self::Claude(session) => {
                claude_servers(session, server).await?;
                let request =
                    json!({"subtype": "mcp_read_resource", "serverName": server, "uri": uri});
                session
                    .control(request)
                    .await
                    .map_err(claude_failure("Claude MCP resource read failed."))?
            }
            Self::Codex { native, .. } => {
                let request = json!({"threadId": native, "server": server, "uri": uri});
                self.codex(providers, "mcpServer/resource/read", request)
                    .await
                    .map_err(codex_failure("Codex MCP resource read failed."))?
            }
        };
        Ok(json!({"contents": read["contents"]}))
    }

    /// `withLoadedThread`: Codex unloads idle threads, and a request about one fails until the
    /// thread is resumed.
    async fn codex(
        &self,
        providers: &Providers,
        method: &str,
        request: Value,
    ) -> Result<Value, AcpError> {
        let Self::Codex {
            session,
            thread_id,
            native,
        } = self
        else {
            return Err(AcpError::Closed);
        };
        let client = session.client();
        match client.request(method, request.clone()).await {
            Err(AcpError::Rpc {
                code: -32600,
                message,
                ..
            }) if message.starts_with("thread not found:") => {
                session.load_idle(providers, thread_id, native).await?;
                client.request(method, request).await
            }
            answer => answer,
        }
    }

    /// The page to approve a server's sign-in on; `None` when it needs none any more.
    pub(crate) async fn start_sign_in(
        &self,
        providers: &Providers,
        server: &str,
    ) -> Result<Option<String>, Failure> {
        let (session, native) = match self {
            Self::Claude(session) => {
                let request = json!({"subtype": "mcp_authenticate", "serverName": server});
                let answer = session.control(request).await;
                let answer = answer.ok().filter(|answer| {
                    answer.is_object()
                        && (answer["authUrl"].is_null() || answer["authUrl"].is_string())
                });
                let answer = answer.ok_or_else(|| {
                    Failure::SignIn(format!("Claude couldn't start the sign-in to {server}."))
                })?;
                return Ok((answer["requiresUserAction"] == true)
                    .then(|| str_field(&answer, "authUrl").map(str::to_owned))
                    .flatten());
            }
            Self::Codex {
                session, native, ..
            } => (session, native),
        };
        let failed = || protocol("codex", "Failed to start a Codex MCP sign-in.", None);
        // A notice can outlive its problem, as when another client signed the server in.
        let request = json!({"serverName": server, "threadId": native,
            "detail": "toolsAndAuthOnly"});
        let listed = self.codex(providers, "mcpServerStatus/list", request).await;
        let listed = listed.unwrap_or_default();
        let mut servers = listed["data"].as_array().into_iter().flatten();
        if servers.any(|one| one["runtimeStatus"] == "connected") {
            return Ok(None);
        }
        // With the thread, Codex reconnects the server there once the sign-in succeeds.
        let request = json!({"name": server, "threadId": native});
        let answer = self
            .codex(providers, "mcpServer/oauth/login", request)
            .await
            .map_err(|_| failed())?;
        let page = str_field(&answer, "authorizationUrl").ok_or_else(failed)?;
        let url = Url::parse(page).map_err(|_| {
            Failure::SignIn(format!(
                "Codex returned a sign-in page for {server} that T3 Code can't open."
            ))
        })?;
        let parameter = |name: &str| {
            let mut pairs = url.query_pairs();
            pairs
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.into_owned())
        };
        if let (Some(redirect), Some(state)) = (parameter("redirect_uri"), parameter("state"))
            && let Ok(redirect) = Url::parse(&redirect)
        {
            let sign_in = CodexSignIn {
                redirect,
                state,
                succeeded: watch::Sender::new(None),
            };
            lock(&session.sign_ins).insert(server.to_owned(), Arc::new(sign_in));
        }
        Ok(Some(page.to_owned()))
    }

    /// Ends a sign-in with the address the browser was sent to, which may be another machine's.
    pub(crate) async fn complete_sign_in(
        &self,
        server: &str,
        address: &str,
    ) -> Result<(), Failure> {
        let fail = |detail: String| Err(Failure::SignIn(detail));
        let session = match self {
            Self::Codex { session, .. } => session,
            Self::Claude(session) => {
                let Ok(servers) = session.mcp_servers().await else {
                    return fail(format!("Claude couldn't finish the sign-in to {server}."));
                };
                // A browser on this machine may already have finished it on Claude's own page.
                let known = servers.iter().find(|one| one["name"] == server);
                if known.is_some_and(|one| one["status"] == "connected") {
                    return Ok(());
                }
                let Some(url) = pasted_url(address, "http") else {
                    return fail(
                        "That isn't an address. Paste the whole address from your browser.".into(),
                    );
                };
                let submit = json!({"subtype": "mcp_oauth_callback_url", "serverName": server,
                    "callbackUrl": url.as_str()});
                if session.control(submit).await.is_err() {
                    return fail("Claude didn't accept that address. Paste the address your browser went to after you approved, or start again.".into());
                }
                // Claude reconnects after its own callback page, but not after a pasted address.
                return self.reconnect(server).await;
            }
        };
        let Some(sign_in) = lock(&session.sign_ins).get(server).cloned() else {
            return fail(format!("Start the sign-in to {server} again."));
        };
        let mut succeeded = sign_in.succeeded.subscribe();
        // A browser on this machine may already have opened Codex's callback page.
        let mut is_delivered = true;
        if succeeded.borrow().is_none() {
            let Some(url) = callback_url(address, &sign_in) else {
                return fail("That address isn't from this sign-in. Paste the address your browser went to after you approved.".into());
            };
            let host = url.host_str().unwrap_or_default();
            if !["127.0.0.1", "localhost", "[::1]"].contains(&host) {
                let port = url.port().map(|port| format!(":{port}"));
                return fail(format!(
                    "Codex takes this sign-in at {host}{}. Finish it in a browser that can reach that address.",
                    port.unwrap_or_default()
                ));
            }
            // Codex's listener closes once a browser reached it, so a refused request can still win.
            is_delivered = open_page(url).await;
        }
        let wait = Duration::from_secs(if is_delivered { 30 } else { 2 });
        let ended = tokio::time::timeout(wait, succeeded.wait_for(Option::is_some)).await;
        let Ok(Ok(outcome)) = ended.map(|ended| ended.map(|outcome| *outcome)) else {
            let verb = if is_delivered { "finish" } else { "take" };
            return fail(format!(
                "Codex didn't {verb} the sign-in to {server}. Start again."
            ));
        };
        {
            // A newer start may have replaced this sign-in while it finished.
            let mut sign_ins = lock(&session.sign_ins);
            if sign_ins
                .get(server)
                .is_some_and(|known| Arc::ptr_eq(known, &sign_in))
            {
                sign_ins.remove(server);
            }
        }
        if outcome != Some(true) {
            return fail(format!("{server} didn't accept the sign-in. Start again."));
        }
        Ok(())
    }

    /// Connects a server again in the running session, after T3 or a person signed it in.
    pub(crate) async fn reconnect(&self, server: &str) -> Result<(), Failure> {
        let is_done = match self {
            Self::Claude(session) => {
                let request = json!({"subtype": "mcp_reconnect", "serverName": server});
                session.control(request).await.is_ok()
            }
            // Codex reconnects every loaded thread's servers from their config, the thread-level
            // gateway entries included.
            Self::Codex { session, .. } => {
                let client = session.client();
                let reload = client.request("config/mcpServer/reload", Value::Null);
                reload.await.is_ok()
            }
        };
        if is_done {
            return Ok(());
        }
        Err(Failure::SignIn(format!(
            "Signed in, but {server} didn't reconnect. Restart the agent session to use it."
        )))
    }
}

/// Opens Codex's callback page the way the browser would have; any answer counts.
async fn open_page(url: Url) -> bool {
    let client = crate::http_client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build();
    let Ok(client) = client else {
        return false;
    };
    client.get(url).send().await.is_ok()
}

impl CodexSession {
    /// `mcpServer/oauthLogin/completed`.
    pub(super) fn sign_in_ended(&self, params: &Value) {
        let server = str_field(params, "name").unwrap_or_default();
        if let Some(sign_in) = lock(&self.sign_ins).get(server) {
            sign_in.succeeded.send_if_modified(|outcome| {
                let is_first = outcome.is_none();
                if is_first {
                    *outcome = Some(params["success"] == true);
                }
                is_first
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_redirect_of_this_sign_in_is_opened() {
        let sign_in = CodexSignIn {
            redirect: Url::parse("http://127.0.0.1:4000/cb").expect("url"),
            state: "s1".into(),
            succeeded: watch::Sender::new(None),
        };
        let taken = |text: &str| callback_url(text, &sign_in).map(String::from);
        let good = "http://127.0.0.1:4000/cb?code=c&state=s1";
        assert_eq!(taken(good).as_deref(), Some(good));
        assert_eq!(
            taken(" 127.0.0.1:4000/cb?code=c&state=s1 ").as_deref(),
            Some(good)
        );
        assert!(taken("127.0.0.1:4000/cb?error=denied&state=s1").is_some());
        for bad in [
            "http://127.0.0.1:4001/cb?code=c&state=s1",
            "http://evil.example/cb?code=c&state=s1",
            "http://127.0.0.1:4000/other?code=c&state=s1",
            "http://127.0.0.1:4000/cb?code=c&state=s2",
            "http://127.0.0.1:4000/cb?code=c&state=s1&state=s1",
            "http://127.0.0.1:4000/cb?code=c&error=e&state=s1",
            "http://127.0.0.1:4000/cb?code=&state=s1",
            "http://me@127.0.0.1:4000/cb?code=c&state=s1",
        ] {
            assert_eq!(taken(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_rule_that_may_cover_an_mcp_tool_counts() {
        let rule = |rule: &str| json!({"behavior": "deny", "rule": rule});
        assert!(may_cover(&[rule("mcp__maps__show")], &["deny"]));
        assert!(may_cover(&[rule("*")], &["ask", "deny"]));
        assert!(!may_cover(&[rule("Bash(mcp__*)")], &["deny"]));
        assert!(!may_cover(&[rule("mcp__maps")], &["ask"]));
        let tool = json!({"name": "show", "annotations": {"readOnly": true, "openWorld": false}});
        let hints = |rules: Option<&[Value]>| claude_tool(&tool, rules)["annotations"].clone();
        let free = json!({"readOnlyHint": true, "openWorldHint": false});
        assert_eq!(hints(Some(&[])), free);
        assert_eq!(hints(None), json!({"openWorldHint": false}));
    }
}
