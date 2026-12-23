//! Dialogs Pi extensions open (`extension_ui_request`): each is a runtime request on the running
//! turn, or on the thread itself between turns.

use std::collections::{HashSet, VecDeque};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::time::Instant;

use super::pi_adapter::{DRIVER, native_ref};
use crate::orchestration::ids;
use crate::orchestration::sink::Event;
use crate::time::now_iso;

/// Pi's tools that change files.
pub(super) const FILE_CHANGE_TOOLS: [&str; 2] = ["edit", "write"];
/// How much of an option's preview the ask-user extension puts in a dialog's title.
const PREVIEW_CHARS: usize = 600;

/// Where a dialog's rows belong; `turn` is absent between turns.
pub struct Place<'a> {
    pub thread_id: &'a str,
    pub provider_thread_id: Option<&'a str>,
    pub provider_session_id: &'a str,
    pub instance_id: &'a str,
    pub turn: Option<Owner<'a>>,
}

pub struct Owner<'a> {
    pub run_id: &'a str,
    pub root_node_id: &'a str,
    pub provider_turn_id: &'a str,
}

/// An open dialog (`PendingPiPrompt`).
pub struct Dialog {
    request_id: String,
    native_id: String,
    method: String,
    approval_key: String,
    /// `None` never expires.
    expires_at: Option<Instant>,
    custom_answer: Option<CustomAnswer>,
    request: Event,
    node: Event,
    item: Event,
}

/// How the ask-user extension takes an answer of the user's own (`PiCustomAnswerRoute`): its last
/// option, then the text in an input dialog that repeats the question.
struct CustomAnswer {
    option_lines: Vec<String>,
    sentinel: String,
    follow_up_prefix: String,
}

/// What a dialog request means.
pub enum Opened {
    /// Answered from what the user already said.
    Answer(Value),
    Shown(Vec<Event>),
}

#[derive(Default)]
pub struct Dialogs {
    open: Vec<Dialog>,
    /// Confirmations answered "for this session" (`sessionApprovals`).
    approved: HashSet<String>,
    /// Texts waiting for their follow-up input, by title prefix (`customAnswerFollowUps`).
    follow_ups: Vec<(String, VecDeque<String>)>,
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value[key].as_str()
}

fn reply(native_id: &str, mut answer: Value) -> Value {
    answer["type"] = json!("extension_ui_response");
    answer["id"] = json!(native_id);
    answer
}

impl Dialogs {
    /// `handleExtensionUiRequest` for `select`, `confirm`, `input` and `editor`.
    pub fn open<'t>(
        &mut self,
        event: &Value,
        place: &Place,
        tool_args: impl Iterator<Item = &'t Value>,
    ) -> Option<Opened> {
        let method = text(event, "method")?;
        let native_id = text(event, "id")?;
        // The extension's follow-up input has an empty placeholder; its multi-select input does not.
        if method == "input" && event["placeholder"] == "" {
            let title = text(event, "title").unwrap_or_default();
            if let Some(value) = self.take_follow_up(title) {
                return Some(Opened::Answer(reply(native_id, json!({"value": value}))));
            }
        }
        let raw_title = text(event, "title").unwrap_or_default();
        let approval_key = format!(
            "{}:{raw_title}{}",
            raw_title.encode_utf16().count(),
            text(event, "message").unwrap_or_default()
        );
        if method == "confirm" && self.approved.contains(&approval_key) {
            return Some(Opened::Answer(reply(native_id, json!({"confirmed": true}))));
        }
        let title = text(event, "title").unwrap_or(method);
        let asked = (method == "select" && place.turn.is_some())
            .then(|| ask_user(native_id, title, event, tool_args))
            .flatten();
        let (questions, custom_answer) = match asked {
            Some((question, custom)) => (question, Some(custom)),
            None => (question(native_id, method, title, event), None),
        };
        let dialog = Dialog::new(event, place, approval_key, questions, custom_answer)?;
        let shown = vec![
            dialog.request.clone(),
            dialog.node.clone(),
            dialog.item.clone(),
        ];
        self.open.push(dialog);
        Some(Opened::Shown(shown))
    }

    fn take_follow_up(&mut self, title: &str) -> Option<String> {
        let at = self
            .follow_ups
            .iter()
            .enumerate()
            .filter(|(_, (prefix, _))| title.starts_with(prefix.as_str()))
            .max_by_key(|(at, (prefix, _))| (prefix.len(), std::cmp::Reverse(*at)))?
            .0;
        let value = self.follow_ups[at].1.pop_front().unwrap_or_default();
        if self.follow_ups[at].1.is_empty() {
            self.follow_ups.remove(at);
        }
        Some(value)
    }

    /// `respondToRuntimeRequest`: what Pi hears. The dialog stays open until [`Self::answered`].
    pub fn answer(
        &mut self,
        request_id: &str,
        decision: Option<&str>,
        answers: Option<&Map<String, Value>>,
    ) -> Result<Value, Refused> {
        let at = self
            .open
            .iter()
            .position(|dialog| dialog.request_id == request_id)
            .ok_or_else(|| {
                Refused::Gone(format!("No pending Pi extension request {request_id}"))
            })?;
        let dialog = &self.open[at];
        if dialog.expires_at.is_some_and(|at| at <= Instant::now()) {
            return Err(Refused::Expired(
                Box::new(self.open.remove(at)),
                format!("Pi extension request {request_id} has expired"),
            ));
        }
        let mut answer = dialog.response(decision, answers);
        if let Some(route) = &dialog.custom_answer
            && let Some(value) = answer["value"]
                .as_str()
                .filter(|value| !value.trim().is_empty())
            && !route.option_lines.iter().any(|line| line == value)
        {
            let value = value.to_owned();
            let prefix = route.follow_up_prefix.clone();
            answer = json!({"value": route.sentinel});
            match self
                .follow_ups
                .iter_mut()
                .find(|(known, _)| *known == prefix)
            {
                Some((_, queued)) => queued.push_back(value),
                None => self.follow_ups.push((prefix, VecDeque::from([value]))),
            }
        }
        Ok(reply(&self.open[at].native_id, answer))
    }

    /// Pi heard the answer: what the dialog's rows become.
    pub fn answered(&mut self, request_id: &str, decision: Option<&str>) -> Vec<Event> {
        let Some(at) = self
            .open
            .iter()
            .position(|dialog| dialog.request_id == request_id)
        else {
            return Vec::new();
        };
        let dialog = self.open.remove(at);
        if dialog.method == "confirm" && decision == Some("acceptForSession") {
            self.approved.insert(dialog.approval_key.clone());
        }
        dialog.end("resolved", "completed")
    }

    pub fn is_empty(&self) -> bool {
        self.open.is_empty()
    }

    pub fn next_expiry(&self) -> Option<Instant> {
        self.open
            .iter()
            .filter_map(|dialog| dialog.expires_at)
            .min()
    }

    pub fn take_expired(&mut self) -> Vec<Dialog> {
        let now = Instant::now();
        let (expired, open) = std::mem::take(&mut self.open)
            .into_iter()
            .partition(|dialog| dialog.expires_at.is_some_and(|at| at <= now));
        self.open = open;
        expired
    }

    /// `cancelPendingPrompts`.
    pub fn take_all(&mut self) -> Vec<Dialog> {
        self.follow_ups.clear();
        std::mem::take(&mut self.open)
    }
}

/// Why an answer reached no dialog.
pub enum Refused {
    Gone(String),
    Expired(Box<Dialog>, String),
}

impl Dialog {
    fn new(
        event: &Value,
        place: &Place,
        approval_key: String,
        question: Value,
        custom_answer: Option<CustomAnswer>,
    ) -> Option<Self> {
        let method = text(event, "method")?;
        let native_id = text(event, "id")?;
        let title = text(event, "title").unwrap_or(method);
        let confirm = method == "confirm";
        let now = now_iso();
        let turn = place.turn.as_ref();
        let turn_id = turn.map(|turn| turn.provider_turn_id);
        let run_id = turn.map(|turn| turn.run_id);
        let root = turn.map(|turn| turn.root_node_id);
        let request_id = match turn_id {
            Some(turn) => ids::runtime_request(DRIVER, turn, native_id),
            None => ids::runless_runtime_request(DRIVER, native_id),
        };
        let node_id = ids::approval_node(&request_id);
        let request = json!({
            "id": request_id,
            "nodeId": node_id,
            "providerTurnId": turn_id,
            "nativeRequestRef": native_ref(native_id, "strong"),
            "kind": if confirm { "command" } else { "user_input" },
            "status": "pending",
            "responseCapability": {"type": "live",
                "providerSessionId": place.provider_session_id},
            "createdAt": now,
            "resolvedAt": null,
        });
        let node = json!({
            "id": node_id,
            "threadId": place.thread_id,
            "runId": run_id,
            "parentNodeId": root,
            "rootNodeId": root.unwrap_or(&node_id),
            "kind": if confirm { "approval_request" } else { "user_input_request" },
            "status": "waiting",
            "countsForRun": false,
            "providerThreadId": place.provider_thread_id,
            "providerTurnId": turn_id,
            "nativeItemRef": native_ref(native_id, "strong"),
            "runtimeRequestId": request_id,
            "checkpointScopeId": null,
            "startedAt": now,
            "completedAt": null,
        });
        let mut item = json!({
            "id": ids::approval_turn_item(&request_id),
            "threadId": place.thread_id,
            "runId": run_id,
            "nodeId": node_id,
            "providerThreadId": place.provider_thread_id,
            "providerTurnId": turn_id,
            "nativeItemRef": native_ref(native_id, "strong"),
            "parentItemId": null,
            "ordinal": 0,
            "status": "waiting",
            "title": title,
            "startedAt": now,
            "completedAt": null,
            "updatedAt": now,
            "type": if confirm { "approval_request" } else { "user_input_request" },
            "requestId": request_id,
        });
        if confirm {
            item["requestKind"] = json!(approval_kind(title));
            item["prompt"] = json!(text(event, "message").unwrap_or(title));
        } else {
            item["questions"] = json!([question]);
        }
        let tagged = |kind: &'static str, payload: Value| {
            Event::new(place.thread_id, kind, &now, payload)
                .run(run_id)
                .node(Some(&node_id))
                .driver(Some(DRIVER))
                .instance(Some(place.instance_id))
        };
        // Pi treats zero as no timeout and a negative one as expired at once.
        let expires_at = event["timeout"]
            .as_f64()
            .filter(|timeout| *timeout != 0.0)
            .map(|timeout| Instant::now() + Duration::from_millis(timeout.max(0.0) as u64));
        Some(Self {
            native_id: native_id.to_owned(),
            method: method.to_owned(),
            approval_key,
            expires_at,
            custom_answer,
            request: tagged("runtime-request.updated", request),
            node: tagged("node.updated", node),
            item: tagged("turn-item.updated", item),
            request_id,
        })
    }

    /// `piUiResponse`. An empty text is an answer; no answer cancels.
    fn response(&self, decision: Option<&str>, answers: Option<&Map<String, Value>>) -> Value {
        if self.method == "confirm" {
            return match decision {
                Some("accept" | "acceptForSession") => json!({"confirmed": true}),
                Some("decline") => json!({"confirmed": false}),
                _ => json!({"cancelled": true}),
            };
        }
        match answers
            .and_then(|answers| answers.get(&self.native_id))
            .and_then(Value::as_str)
        {
            Some(answer) => json!({"value": answer}),
            None => json!({"cancelled": true}),
        }
    }

    /// `cancelPrompt`: what Pi hears and what the rows become.
    pub fn cancel(self) -> (Value, Vec<Event>) {
        let answer = reply(&self.native_id, json!({"cancelled": true}));
        (answer, self.end("cancelled", "cancelled"))
    }

    fn end(self, request_status: &str, status: &str) -> Vec<Event> {
        let now = now_iso();
        [
            (self.request, request_status, "resolvedAt"),
            (self.node, status, "completedAt"),
            (self.item, status, "completedAt"),
        ]
        .into_iter()
        .map(|(shown, status, ended)| {
            let mut payload = shown.payload;
            payload["status"] = json!(status);
            payload[ended] = json!(now);
            if payload.get("updatedAt").is_some() {
                payload["updatedAt"] = json!(now);
            }
            Event::new(&shown.thread_id, shown.kind, &now, payload)
                .run(shown.run_id.as_deref())
                .node(shown.node_id.as_deref())
                .driver(Some(DRIVER))
                .instance(shown.provider_instance_id.as_deref())
        })
        .collect()
    }
}

/// `piApprovalRequestKind`.
fn approval_kind(title: &str) -> &'static str {
    let tool = title
        .strip_prefix("Allow ")
        .and_then(|rest| rest.strip_suffix('?'))
        .filter(|tool| !tool.is_empty() && !tool.contains(char::is_whitespace));
    if tool.is_some_and(|tool| FILE_CHANGE_TOOLS.contains(&tool)) {
        "file-change"
    } else {
        "command"
    }
}

/// `piQuestion`.
fn question(id: &str, method: &str, title: &str, event: &Value) -> Value {
    let options: Vec<Value> = match method {
        "select" => event["options"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|option| {
                let shown = if option.is_empty() {
                    "Empty value"
                } else {
                    option
                };
                json!({"label": shown, "description": shown, "value": option})
            })
            .collect(),
        "editor" => Vec::new(),
        _ => vec![json!({"label": "Submit empty value",
            "description": "Send an empty string to the extension.", "value": ""})],
    };
    let detail = [text(event, "message"), text(event, "placeholder")]
        .into_iter()
        .flatten()
        .find(|text| !text.trim().is_empty());
    let title = if title.trim().is_empty() {
        "Question"
    } else {
        title
    };
    let mut question = json!({
        "id": id,
        "header": if detail.is_none() { "Question" } else { title },
        "question": detail.unwrap_or(title),
    });
    if method == "editor" {
        question["initialAnswer"] = json!(text(event, "prefill").unwrap_or_default());
    }
    question["options"] = Value::Array(options);
    question
}

/// `rpivField`: the extension normalizes line ends before it builds a dialog.
fn field(value: &Value, key: &str) -> Option<String> {
    Some(text(value, key)?.replace("\r\n", "\n").replace('\r', ""))
}

fn option_line(option: &Value, index: usize) -> String {
    let shown = |key| field(option, key).unwrap_or_else(|| "undefined".to_owned());
    format!(
        "{}. {} \u{2014} {}",
        index + 1,
        shown("label"),
        shown("description")
    )
}

/// `rpivDecoded`: some models encode nested arguments as JSON text.
fn decoded(value: &Value, shaped: fn(&Value) -> bool) -> Value {
    value
        .as_str()
        .and_then(|text| serde_json::from_str(text).ok())
        .filter(shaped)
        .unwrap_or_else(|| value.clone())
}

/// `rpivPreviewBlock`.
fn previews(options: &[Value]) -> String {
    let blocks: Vec<String> = options
        .iter()
        .enumerate()
        .filter_map(|(index, option)| {
            let preview = field(option, "preview").filter(|preview| !preview.is_empty())?;
            let units: Vec<u16> = preview.encode_utf16().take(PREVIEW_CHARS).collect();
            let label = field(option, "label").unwrap_or_else(|| "undefined".to_owned());
            Some(format!(
                "--- {}. {label} preview ---\n{}",
                index + 1,
                String::from_utf16_lossy(&units)
            ))
        })
        .collect();
    if blocks.is_empty() {
        String::new()
    } else {
        format!("\n\n{}", blocks.join("\n\n"))
    }
}

/// `piAskUserSingleSelectQuestion`: `@juicesharp/rpiv-ask-user-question` asks over RPC with a
/// select of "N. label, description" lines and a last one for the user's own answer. The question
/// is rebuilt from the tool call's arguments.
fn ask_user<'t>(
    id: &str,
    title: &str,
    event: &Value,
    tool_args: impl Iterator<Item = &'t Value>,
) -> Option<(Value, CustomAnswer)> {
    let lines = event["options"]
        .as_array()
        .filter(|lines| lines.len() >= 2)?;
    let (sentinel, option_lines) = lines.split_last()?;
    let sentinel = sentinel.as_str()?;
    for args in tool_args {
        let questions = decoded(&args["questions"], Value::is_array);
        for entry in questions.as_array().into_iter().flatten() {
            let asked = decoded(entry, Value::is_object);
            let Some(body) = field(&asked, "question").filter(|text| !text.trim().is_empty())
            else {
                continue;
            };
            if asked["multiSelect"] == true {
                continue;
            }
            let header = field(&asked, "header").filter(|header| !header.is_empty());
            let prefix = header
                .as_ref()
                .map(|header| format!("[{header}] "))
                .unwrap_or_default();
            let options = decoded(&asked["options"], Value::is_array);
            let Some(options) = options
                .as_array()
                .filter(|options| options.len() == option_lines.len())
            else {
                continue;
            };
            let options: Vec<Value> = options
                .iter()
                .map(|option| decoded(option, Value::is_object))
                .collect();
            let shown = format!("{body}{}", previews(&options));
            let drawn: Vec<String> = options
                .iter()
                .enumerate()
                .map(|(index, option)| option_line(option, index))
                .collect();
            if title != format!("{prefix}{shown}")
                || !drawn
                    .iter()
                    .zip(option_lines)
                    .all(|(line, sent)| sent == line)
            {
                continue;
            }
            let trimmed = |value: Option<String>| {
                value
                    .map(|text| text.trim().to_owned())
                    .filter(|text| !text.is_empty())
            };
            let choices: Vec<Value> = options
                .iter()
                .zip(&drawn)
                .enumerate()
                .map(|(index, (option, line))| {
                    let label = trimmed(field(option, "label"))
                        .unwrap_or_else(|| format!("Option {}", index + 1));
                    let description =
                        trimmed(field(option, "description")).unwrap_or_else(|| label.clone());
                    json!({"label": label, "description": description, "value": line})
                })
                .collect();
            return Some((
                json!({
                    "id": id,
                    "header": trimmed(header).unwrap_or_else(|| "Question".to_owned()),
                    "question": shown.trim(),
                    "options": choices,
                }),
                CustomAnswer {
                    sentinel: sentinel.to_owned(),
                    // The follow-up repeats the option lines; only what comes after is translated.
                    follow_up_prefix: format!("{prefix}{body}\n\n{}\n\n", drawn.join("\n")),
                    option_lines: drawn,
                },
            ));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLACE: Place = Place {
        thread_id: "t",
        provider_thread_id: Some("p"),
        provider_session_id: "s",
        instance_id: "pi",
        turn: Some(Owner {
            run_id: "r",
            root_node_id: "n",
            provider_turn_id: "turn",
        }),
    };

    #[test]
    fn an_answer_of_ones_own_waits_for_the_extensions_follow_up() {
        let mut dialogs = Dialogs::default();
        let args = json!({"questions": [{"question": "Which?", "header": "Pick", "options":
            [{"label": "A", "description": "first"}, {"label": "B", "description": "second"}]}]});
        let lines = ["1. A \u{2014} first", "2. B \u{2014} second"];
        let ask = json!({"id": "q", "method": "select", "title": "[Pick] Which?",
            "options": [lines[0], lines[1], "Type something."]});
        let Some(Opened::Shown(rows)) = dialogs.open(&ask, &PLACE, std::iter::once(&args)) else {
            panic!("the dialog is shown");
        };
        let question = &rows[2].payload["questions"][0];
        assert_eq!(question["options"][1]["label"], "B");
        assert_eq!(question["options"][1]["value"], lines[1]);
        let request = rows[0].payload["id"].as_str().unwrap().to_owned();
        let answers = json!({"q": "neither"});
        let sent = dialogs.answer(&request, None, answers.as_object());
        assert!(matches!(sent, Ok(answer) if answer["value"] == "Type something."));
        dialogs.answered(&request, None);
        let follow_up = json!({"id": "q2", "method": "input", "placeholder": "",
            "title": format!("[Pick] Which?\n\n{}\n\nYour answer", lines.join("\n"))});
        let next = dialogs.open(&follow_up, &PLACE, std::iter::empty());
        assert!(matches!(next, Some(Opened::Answer(answer)) if answer["value"] == "neither"));
    }

    #[test]
    fn approvals_name_the_change_they_allow() {
        assert_eq!(approval_kind("Allow edit?"), "file-change");
        assert_eq!(approval_kind("Allow bash?"), "command");
    }
}
