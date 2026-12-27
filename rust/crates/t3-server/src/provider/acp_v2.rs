//! ACP v2 agents (`packages/effect-acp/src/client.ts`): the client keeps speaking the v1 shapes,
//! and this translates each message for an agent whose `initialize` answer is a v2 one.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

use super::acp::AcpError;

/// The update an agent sent that T3 does not know.
pub const UNKNOWN: &str = "_t3_unknown";

fn known_content(content: &Value) -> Value {
    match content["type"].as_str() {
        Some("text" | "image" | "audio" | "resource_link" | "resource") => content.clone(),
        kind => json!({"type": UNKNOWN, "originalType": kind}),
    }
}

fn known_tool_content(content: &Value) -> Value {
    match content["type"].as_str() {
        Some("content") => {
            let mut content = content.clone();
            content["content"] = known_content(&content["content"]);
            content
        }
        Some("terminal" | "diff") => content.clone(),
        kind => json!({"type": UNKNOWN, "originalType": kind}),
    }
}

/// Options keep their v1 names; kinds T3 cannot show are left out.
fn known_options(options: &Value) -> Value {
    let known = options
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|option| {
            if !matches!(option["type"].as_str(), Some("boolean" | "select")) {
                return None;
            }
            let mut option = option.as_object()?.clone();
            let id = option.shift_remove("configId")?;
            option.insert("id".into(), id);
            Some(Value::Object(option))
        });
    Value::Array(known.collect())
}

fn map_field(object: &mut Value, field: &str, map: impl Fn(&Value) -> Value) {
    if let Some(Value::Array(entries)) = object.get_mut(field) {
        for entry in entries {
            *entry = map(entry);
        }
    }
}

/// `normalizeSessionUpdate`.
pub(super) fn update(update: &mut Value) {
    match update["sessionUpdate"].as_str().unwrap_or_default() {
        "user_message_chunk" | "agent_message_chunk" | "agent_thought_chunk" => {
            update["content"] = known_content(&update["content"]);
        }
        "user_message" | "agent_message" | "agent_thought" => {
            map_field(update, "content", known_content);
        }
        "tool_call_update" => map_field(update, "content", known_tool_content),
        "tool_call_content_chunk" => {
            update["content"] = known_tool_content(&update["content"]);
        }
        "config_option_update" => {
            update["configOptions"] = known_options(&update["configOptions"]);
        }
        "available_commands_update" => map_field(update, "availableCommands", |command| {
            let mut command = command.clone();
            if command["input"]["type"] != "text" {
                command["input"] = Value::Null;
            }
            command
        }),
        "state_update"
        | "terminal_update"
        | "terminal_output_chunk"
        | "plan_update"
        | "plan_removed"
        | "session_info_update"
        | "usage_update"
        | "compaction_update"
        | "compaction_summary_chunk" => {}
        "notice" if is_notice(update) => {}
        other => {
            *update = json!({"sessionUpdate": UNKNOWN, "originalSessionUpdate": other,
                "raw": update.clone()});
        }
    }
}

fn is_notice(update: &Value) -> bool {
    update["title"]
        .as_str()
        .is_some_and(|title| !title.is_empty())
        && update["severity"].is_string()
        && matches!(
            update.get("description"),
            None | Some(Value::Null | Value::String(_))
        )
}

/// What `normalizeV1SessionUpdate` changes: a malformed notice must not be read as one.
pub fn check_v1_update(update: &mut Value) {
    if update["sessionUpdate"] == "notice" && !is_notice(update) {
        *update = json!({"sessionUpdate": UNKNOWN, "originalSessionUpdate": "notice"});
    }
}

/// `normalizePermissionRequest`.
fn permission(params: &mut Value, request_id: &Value) {
    if params.get("toolCall").is_some() {
        return;
    }
    let subject = &params["subject"];
    let mut call = if subject["type"] == "tool_call" {
        let mut call = subject["toolCall"].clone();
        map_field(&mut call, "content", known_tool_content);
        call
    } else {
        let command = subject["type"] == "command";
        let named = subject["toolCallId"].as_str().filter(|_| command);
        // `acpRequestIdentity`: a numbered request is told from one named by the same digits.
        let id = named
            .or(request_id.as_str())
            .map_or_else(|| format!("$t3:jsonrpc:number:{request_id}"), str::to_owned);
        json!({"toolCallId": id, "title": params["title"],
            "kind": if command { "execute" } else { "other" }})
    };
    if let Value::Object(call) = &mut call {
        call.retain(|_, value| !value.is_null());
    }
    params["toolCall"] = call;
}

fn typed_servers(params: &mut Value) {
    map_field(params, "mcpServers", |server| {
        if server.get("type").is_some() {
            return server.clone();
        }
        let mut typed = Map::from_iter([("type".to_owned(), json!("stdio"))]);
        typed.extend(server.as_object().cloned().unwrap_or_default());
        Value::Object(typed)
    });
}

/// `normalizeInitializeResponse`.
fn initialized(result: &Value) -> Value {
    let present = |value: &Value| !value.is_null();
    let capabilities = &result["capabilities"];
    let session = &capabilities["session"];
    let (prompt, mcp) = (&session["prompt"], &session["mcp"]);
    let mut agent = json!({
        "loadSession": present(session),
        "promptCapabilities": {
            "image": present(&prompt["image"]),
            "audio": present(&prompt["audio"]),
            "embeddedContext": present(&prompt["embeddedContext"]),
        },
        "mcpCapabilities": {
            "stdio": present(&mcp["stdio"]),
            "http": present(&mcp["http"]),
            "acp": present(&mcp["acp"]),
        },
    });
    if present(session) {
        let mut supported = json!({"list": {}, "resume": {}, "close": {}});
        for name in ["delete", "fork", "additionalDirectories"] {
            if present(&session[name]) {
                supported[name] = json!({});
            }
        }
        agent["sessionCapabilities"] = supported;
    }
    let methods = result["authMethods"].as_array();
    if methods.is_some_and(|methods| !methods.is_empty()) {
        agent["auth"] = json!({"logout": {}});
    }
    let mut out = json!({
        "protocolVersion": result["protocolVersion"],
        "agentInfo": result["info"],
        "agentCapabilities": agent,
    });
    if let Some(methods) = methods {
        let known = methods.iter().filter_map(|method| {
            let mut method = method.as_object()?.clone();
            let id = method.shift_remove("methodId")?;
            method.insert("id".into(), id);
            let kind = method.get("type").and_then(Value::as_str);
            match kind {
                Some("agent" | "env_var") => {}
                Some("terminal") => {
                    if let Some(Value::Array(env)) = method.get("env") {
                        let env: Map<String, Value> = env
                            .iter()
                            .filter_map(|entry| {
                                Some((entry["name"].as_str()?.to_owned(), entry["value"].clone()))
                            })
                            .collect();
                        method.insert("env".into(), Value::Object(env));
                    }
                }
                _ => return None,
            }
            Some(Value::Object(method))
        });
        out["authMethods"] = Value::Array(known.collect());
    }
    if let Some(meta) = result.get("_meta") {
        out["_meta"] = meta.clone();
    }
    out
}

/// What an answer is to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Asked {
    Initialize,
    Configuration,
    Prompt,
}

struct Prompt {
    request: i64,
    answered: bool,
    /// The agent took the prompt up (`workAccepted`): an idle state before that is older than it.
    working: bool,
}

/// One agent's protocol generation, and its prompts still running: a v2 agent answers a prompt
/// when it accepts it and tells its end in a `state_update`.
#[derive(Default)]
pub struct Generation {
    v2: bool,
    asked: HashMap<i64, Asked>,
    /// By session.
    prompts: HashMap<String, Prompt>,
    /// Prompts that ended before the agent answered their request.
    ended: HashMap<i64, Value>,
}

impl Generation {
    /// Translates a request to the agent. An error answers it without sending it.
    pub fn request(
        &mut self,
        id: i64,
        method: &str,
        mut params: Value,
    ) -> Result<(String, Value), AcpError> {
        if method == "initialize" {
            self.asked.insert(id, Asked::Initialize);
        }
        if !self.v2 {
            return Ok((method.to_owned(), params));
        }
        let mut sent = method;
        match method {
            "authenticate" => sent = "auth/login",
            "logout" => sent = "auth/logout",
            "session/set_model" | "session/set_mode" => {
                return Err(AcpError::Rpc {
                    code: -32601,
                    message: format!("Method not found: {method}"),
                    data: Value::Null,
                });
            }
            "session/new" | "session/fork" | "session/resume" | "session/load" => {
                typed_servers(&mut params);
                if method == "session/load" {
                    sent = "session/resume";
                    params["replayFrom"] = json!({"type": "start"});
                }
                self.asked.insert(id, Asked::Configuration);
            }
            "session/set_config_option" => {
                if params["type"] != "boolean" {
                    params["type"] = json!("id");
                }
                self.asked.insert(id, Asked::Configuration);
            }
            "session/prompt" => {
                let session = params["sessionId"].as_str().unwrap_or_default().to_owned();
                if self.prompts.contains_key(&session) {
                    return Err(AcpError::Rpc {
                        code: -32603,
                        message: format!("ACP session '{session}' already has an active prompt."),
                        data: Value::Null,
                    });
                }
                self.prompts.insert(
                    session,
                    Prompt {
                        request: id,
                        answered: false,
                        working: false,
                    },
                );
                self.asked.insert(id, Asked::Prompt);
            }
            _ => {}
        }
        Ok((sent.to_owned(), params))
    }

    /// Translates the agent's answer. `None` while the prompt it accepted still runs.
    pub fn answer(
        &mut self,
        id: i64,
        result: Result<Value, AcpError>,
    ) -> Option<Result<Value, AcpError>> {
        let Some(asked) = self.asked.remove(&id) else {
            return Some(result);
        };
        let mut answer = match result {
            Ok(answer) => answer,
            Err(error) => {
                self.prompts.retain(|_, prompt| prompt.request != id);
                self.ended.remove(&id);
                return Some(Err(error));
            }
        };
        match asked {
            Asked::Initialize => {
                // Shipped v1 agents answer with a protocol version of 2 as well.
                self.v2 = answer.get("info").is_some();
                if self.v2 {
                    answer = initialized(&answer);
                }
            }
            Asked::Configuration => {
                // Models and modes are options in v2; its schema has no lists of them.
                if let Value::Object(fields) = &mut answer {
                    fields.shift_remove("models");
                    fields.shift_remove("modes");
                }
                if answer.get("configOptions").is_some() {
                    answer["configOptions"] = known_options(&answer["configOptions"]);
                }
            }
            Asked::Prompt => {
                if let Some(end) = self.ended.remove(&id) {
                    return Some(Ok(end));
                }
                for prompt in self.prompts.values_mut() {
                    prompt.answered |= prompt.request == id;
                }
                return None;
            }
        }
        Some(Ok(answer))
    }

    /// Translates a notification or request from the agent. Returns the prompt it ended.
    pub fn incoming(&mut self, method: &str, message: &mut Value) -> Option<(i64, Value)> {
        let Some(id) = message.get("id").cloned() else {
            if method != "session/update" {
                return None;
            }
            let params = &mut message["params"];
            if !self.v2 {
                check_v1_update(&mut params["update"]);
                return None;
            }
            update(&mut params["update"]);
            let state = &params["update"];
            let session = params["sessionId"].as_str().unwrap_or_default();
            if state["sessionUpdate"] != "state_update" || state["state"] != "idle" {
                if takes_up_prompt(state)
                    && let Some(prompt) = self.prompts.get_mut(session)
                {
                    prompt.working = true;
                }
                return None;
            }
            if !self.prompts.get(session)?.working {
                return None;
            }
            let prompt = self.prompts.remove(session)?;
            let end = end_of(state);
            if prompt.answered {
                return Some((prompt.request, end));
            }
            self.ended.insert(prompt.request, end);
            return None;
        };
        if self.v2 && method == "session/request_permission" {
            permission(&mut message["params"], &id);
        }
        None
    }
}

fn takes_up_prompt(update: &Value) -> bool {
    matches!(
        update["sessionUpdate"].as_str(),
        Some(
            "state_update"
                | "user_message"
                | "user_message_chunk"
                | "agent_message"
                | "agent_message_chunk"
                | "agent_thought"
                | "agent_thought_chunk"
                | "tool_call_update"
                | "tool_call_content_chunk"
        )
    )
}

/// The answer to a prompt whose work ended with this idle state.
pub fn end_of(state: &Value) -> Value {
    let mut end = json!({"stopReason": "end_turn"});
    for key in ["stopReason", "usage", "error", "_meta"] {
        if let Some(value) = state.get(key).filter(|value| !value.is_null()) {
            end[key] = value.clone();
        }
    }
    end
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v2() -> Generation {
        let mut generation = Generation::default();
        generation.request(1, "initialize", json!({})).unwrap();
        generation.answer(1, Ok(json!({"protocolVersion": 2, "info": {"name": "a"}})));
        generation
    }

    #[test]
    fn a_v2_prompt_ends_when_the_agent_is_idle_and_was_answered() {
        let state = |state: &str| {
            json!({"method": "session/update", "params": {"sessionId": "s",
                "update": {"sessionUpdate": "state_update", "state": state}}})
        };
        let (idle, running) = (|| state("idle"), || state("running"));
        let end = json!({"stopReason": "end_turn"});
        let mut generation = v2();
        let prompt = json!({"sessionId": "s"});
        generation
            .request(2, "session/prompt", prompt.clone())
            .unwrap();
        // An idle state from before the prompt does not end it.
        assert_eq!(generation.incoming("session/update", &mut idle()), None);
        assert!(generation.answer(2, Ok(json!({}))).is_none());
        generation.incoming("session/update", &mut running());
        let ended = generation.incoming("session/update", &mut idle());
        assert_eq!(ended, Some((2, end.clone())));
        // The end can outrun the answer.
        generation.request(3, "session/prompt", prompt).unwrap();
        generation.incoming("session/update", &mut running());
        assert_eq!(generation.incoming("session/update", &mut idle()), None);
        assert_eq!(generation.answer(3, Ok(json!({}))).unwrap().unwrap(), end);
    }

    #[test]
    fn a_v1_agent_that_reports_version_2_stays_untranslated() {
        let mut generation = Generation::default();
        generation.request(1, "initialize", json!({})).unwrap();
        let answer = json!({"protocolVersion": 2, "agentInfo": {"name": "a"}});
        let kept = generation.answer(1, Ok(answer.clone())).unwrap().unwrap();
        assert_eq!(kept, answer);
        let (method, _) = generation.request(2, "session/load", json!({})).unwrap();
        assert_eq!(method, "session/load");
    }
}
