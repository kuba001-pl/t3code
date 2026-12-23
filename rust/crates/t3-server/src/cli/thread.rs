//! `t3 thread` (`cli/thread.ts`): starts, messages and reads threads on the running server.

use std::io::Read as _;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};
use unicode_segmentation::UnicodeSegmentation as _;

use crate::mcp_oauth::js_trim;
use crate::orchestration::steer::is_native_maintenance;

use super::parser::Args;
use super::tools::{Tools, line, with_tools};
use super::{Failure, Outcome, thread_project, thread_run};

const TITLE_MAX_CHARS: usize = 80;
const CLIENT_LABEL: &str = "t3 thread cli";

/// The message argument, or stdin's text for `-`.
fn message(args: &Args) -> Result<String, Failure> {
    let argument = args.argument("message").unwrap_or_default();
    let text = if argument == "-" {
        let mut bytes = Vec::new();
        std::io::stdin()
            .read_to_end(&mut bytes)
            .map_err(|error| Failure::error("PlatformError", error))?;
        let text = String::from_utf8_lossy(&bytes);
        text.strip_prefix('\u{FEFF}').unwrap_or(&text).to_owned()
    } else {
        argument.to_owned()
    };
    if js_trim(&text).is_empty() {
        return Err(line("The message is empty."));
    }
    Ok(text)
}

fn thread_id(args: &Args) -> Result<String, Failure> {
    let argument = args.argument("thread").unwrap_or_default();
    match js_trim(argument) {
        "" => Err(line(format!("'{argument}' is not a thread id."))),
        id => Ok(id.to_owned()),
    }
}

/// `titleFromMessage`: the first line, cut between whole letters.
fn title_from_message(message: &str) -> String {
    static MARK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\p{M}").expect("mark pattern"));
    let first = js_trim(message)
        .split(['\r', '\n', '\u{2028}', '\u{2029}'])
        .next()
        .unwrap_or_default();
    let first = js_trim(first);
    let units = |text: &str| text.encode_utf16().count();
    if units(first) <= TITLE_MAX_CHARS {
        return first.to_owned();
    }
    let mut kept: Vec<&str> = Vec::new();
    let mut length = 0;
    let mut next = "";
    for segment in first.graphemes(true) {
        if length + units(segment) > TITLE_MAX_CHARS - 1 {
            next = segment;
            break;
        }
        kept.push(segment);
        length += units(segment);
    }
    // Some marks, such as Myanmar vowel signs, start a cluster of their own.
    while MARK.is_match(next) {
        let Some(letter) = kept.pop() else { break };
        next = letter;
    }
    format!("{}…", kept.concat().trim_end())
}

/// `launchModelSelection`: options depend on the model, so they need one that is named.
fn model_selection(args: &Args) -> Result<Option<Value>, Failure> {
    let given = args.all("option");
    let (instance, model) = match (args.text("provider"), args.text("model")) {
        (Some(instance), Some(model)) => (instance, model),
        (None, None) if given.is_empty() => return Ok(None),
        (None, None) => return Err(line("--option needs --provider and --model.")),
        _ => return Err(line("--provider and --model go together.")),
    };
    let mut options: Vec<Value> = Vec::new();
    for entry in given {
        let (id, value) = entry.split_once('=').unwrap_or_default();
        let (id, value) = (js_trim(id), js_trim(value));
        if id.is_empty() || value.is_empty() {
            return Err(line(format!("--option '{entry}' is not id=value.")));
        }
        if options.iter().any(|option| option["id"] == id) {
            return Err(line(format!("--option {id} is given more than once.")));
        }
        // Boolean options such as fastMode only match a boolean.
        let value = match value {
            "true" => json!(true),
            "false" => json!(false),
            value => json!(value),
        };
        options.push(json!({"id": id, "value": value}));
    }
    let mut selection = json!({"instanceId": instance, "model": model});
    if !options.is_empty() {
        selection["options"] = Value::Array(options);
    }
    Ok(Some(selection))
}

/// The JSON Schema `--output-schema` names.
fn output_schema(args: &Args) -> Result<Option<Value>, Failure> {
    let Some(path) = args.text("output-schema") else {
        return Ok(None);
    };
    std::fs::read_to_string(crate::workspace::paths::expand_home(path))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .filter(Value::is_object)
        .map(Some)
        .ok_or_else(|| line(format!("{path} does not hold a JSON Schema object.")))
}

async fn list(tools: &Tools, args: &Args) -> Outcome {
    let project = thread_project::resolve(tools, args.text("project").unwrap_or(".")).await?;
    let mut threads: Vec<Value> = Vec::new();
    let mut cursor = json!(0);
    while !cursor.is_null() {
        let mut page = tools
            .call(
                "t3_thread_list",
                json!({"projectId": project["id"], "includeSubagents": true, "limit": 100,
                    "cursor": cursor}),
                &["threads", "nextCursor"],
            )
            .await?;
        if let Value::Array(found) = page["threads"].take() {
            let listed = |thread: &Value| thread["relationshipToParent"] != "subagent";
            threads.extend(found.into_iter().filter(listed));
        }
        cursor = page["nextCursor"].take();
    }
    if args.flag("json") {
        println!("{}", Value::Array(threads));
        return Ok(());
    }
    for thread in threads {
        let text = |key: &str| thread[key].as_str().unwrap_or_default();
        let status = if thread["waitingForInput"] == true {
            "needs input"
        } else {
            text("status")
        };
        println!("{}  {status:<11}  {}", text("threadId"), text("title"));
    }
    Ok(())
}

async fn start(args: &Args) -> Outcome {
    let message = message(args)?;
    let output_schema = output_schema(args)?;
    let mut strategy = None;
    match (args.text("worktree"), args.text("branch")) {
        (None, Some(_)) => return Err(line("--branch needs --worktree <base-ref>.")),
        (None, None) => {}
        (Some(base), branch) => {
            let mut worktree = json!({"type": "worktree", "baseRef": base});
            if let Some(branch) = branch {
                worktree["branch"] = json!(branch);
            }
            strategy = Some(worktree);
        }
    }
    let model = model_selection(args)?;
    // A title read off a `/compact` message was not chosen, so the next message names the thread.
    let (title, generate) = match args.text("title") {
        Some(title) => (title.to_owned(), false),
        None => (
            title_from_message(&message),
            is_native_maintenance(&message, 0),
        ),
    };
    let title = js_trim(&title);
    if title.is_empty() {
        return Err(line("The title is empty."));
    }
    let mut launch = Map::new();
    launch.insert("projectId".into(), Value::Null);
    launch.insert("title".into(), json!(title));
    if generate || args.flag("generate-title") {
        launch.insert("generateTitle".into(), json!(true));
    }
    launch.insert("message".into(), json!(message));
    for (key, value) in [
        ("outputSchema", output_schema),
        ("workspaceStrategy", strategy),
        ("modelSelection", model),
    ] {
        if let Some(value) = value {
            launch.insert(key.into(), value);
        }
    }
    let json = args.flag("json");
    with_tools(args, CLIENT_LABEL, async |tools| {
        let project = args.argument("project").unwrap_or_default();
        let project = thread_project::resolve(tools, project).await?;
        launch.insert("projectId".into(), project["id"].clone());
        let launched = tools
            .call(
                "t3_thread_launch",
                Value::Object(launch),
                &["threadId", "projectId", "runId"],
            )
            .await?;
        let thread_id = launched["threadId"].as_str().unwrap_or_default();
        if args.flag("wait")
            && let Some(run_id) = launched["runId"].as_str()
        {
            if !json {
                eprintln!("Thread {thread_id}");
            }
            return thread_run::finish(tools, thread_id, run_id, json, true).await;
        }
        if json {
            let shown = json!({"threadId": thread_id, "projectId": launched["projectId"],
                "runId": launched["runId"]});
            println!("{shown}");
        } else {
            println!("{thread_id}");
        }
        Ok(())
    })
    .await
}

/// A run waiting on a question never reaches a message queued behind it, so the message answers
/// the question instead, as the app's composer does. Returns the request answered.
async fn answer_question(
    tools: &Tools,
    thread_id: &str,
    message: &str,
) -> Result<Option<Value>, Failure> {
    let request = async |arguments: Value, fields: &[&str]| {
        let mut arguments = arguments;
        arguments["threadId"] = json!(thread_id);
        tools.call("t3_pending_request", arguments, fields).await
    };
    let several = |count: usize| {
        line(format!(
            "Thread {thread_id} is waiting on {count} questions. Answer them in T3 Code."
        ))
    };
    let pending = request(json!({"action": "list"}), &["requestIds"]).await?;
    let ids = pending["requestIds"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let id = match &ids[..] {
        [] => return Ok(None),
        [id] => id,
        _ => return Err(several(ids.len())),
    };
    let asked = request(json!({"action": "read", "requestId": id}), &["questions"]).await?;
    let questions = asked["questions"].as_array().cloned().unwrap_or_default();
    if questions.len() > 1 {
        return Err(several(questions.len()));
    }
    let answers: Map<String, Value> = questions
        .iter()
        .filter_map(|question| Some((question["id"].as_str()?.to_owned(), json!(message))))
        .collect();
    let respond = json!({"action": "respond", "requestId": id, "answers": answers});
    request(respond, &["sequence"]).await?;
    Ok(Some(id.clone()))
}

async fn send(args: &Args) -> Outcome {
    let thread_id = &thread_id(args)?;
    let message = message(args)?;
    let output_schema = output_schema(args)?;
    let (wait, json) = (args.flag("wait"), args.flag("json"));
    with_tools(args, CLIENT_LABEL, async |tools| {
        // Work already running when this is sent is not this message's to wait for.
        let follow_wakes = wait && thread_run::is_idle(tools, thread_id).await?;
        if let Some(request_id) = answer_question(tools, thread_id, &message).await? {
            if wait {
                let thread = thread_run::thread(tools, thread_id).await?;
                let run = thread["activeRunId"]
                    .as_str()
                    .or_else(|| thread["latestRunId"].as_str());
                if let Some(run) = run {
                    return thread_run::finish(tools, thread_id, run, json, follow_wakes).await;
                }
            }
            if json {
                let shown = json!({"threadId": thread_id, "requestId": request_id,
                    "delivery": "answered"});
                println!("{shown}");
            } else {
                println!("Answered.");
            }
            return Ok(());
        }
        let mut arguments = json!({"threadId": thread_id, "message": message, "mode": "queue"});
        if let Some(schema) = output_schema {
            arguments["outputSchema"] = schema;
        }
        let sent = tools
            .call("t3_thread_send", arguments, &["runId", "delivery"])
            .await?;
        if wait {
            let run = sent["runId"].as_str().unwrap_or_default();
            return thread_run::finish(tools, thread_id, run, json, follow_wakes).await;
        }
        if json {
            println!("{sent}");
        } else if sent["delivery"] == "queued" {
            println!("Queued.");
        } else {
            println!("Sent.");
        }
        Ok(())
    })
    .await
}

async fn show(args: &Args) -> Outcome {
    let thread_id = &thread_id(args)?;
    let count = usize::try_from(args.int("messages").unwrap_or(10)).unwrap_or_default();
    with_tools(args, CLIENT_LABEL, async |tools| {
        let (thread, latest) = thread_run::latest_messages(tools, thread_id, count).await?;
        let mut messages = Vec::new();
        for item in &latest {
            let role = if item["type"] == "assistant_message" {
                "assistant"
            } else if item["createdBy"] == "system" {
                "system"
            } else {
                "user"
            };
            let text = thread_run::full_text(tools, thread_id, item).await?;
            messages.push(json!({"role": role, "runId": item["runId"], "text": text}));
        }
        let error = thread_run::latest_error(tools, &thread).await?;
        if args.flag("json") {
            let shown = json!({"thread": thread, "messages": messages, "error": error});
            println!("{shown}");
            return Ok(());
        }
        let text = |key: &str| thread[key].as_str().unwrap_or_default();
        println!("{}", text("title"));
        println!(
            "{}  {}  {}/{}",
            text("threadId"),
            text("status"),
            text("providerInstanceId"),
            text("model")
        );
        if let Some(worktree) = thread["worktreePath"].as_str() {
            let branch = thread["branch"].as_str().unwrap_or("(no branch)");
            println!("{branch}  {worktree}");
        }
        let pending = thread["pendingRequestCount"].as_i64().unwrap_or_default();
        if pending > 0 {
            println!("Waiting for {pending} answer(s).");
        }
        if let Some(error) = error {
            println!("Error: {error}");
        }
        for message in &messages {
            let text = |key: &str| message[key].as_str().unwrap_or_default();
            println!("\n[{}]\n{}", text("role"), text("text"));
        }
        Ok(())
    })
    .await
}

async fn configure(args: &Args) -> Outcome {
    let thread_id = &thread_id(args)?;
    let selection = model_selection(args)?;
    with_tools(args, CLIENT_LABEL, async |tools| {
        let configure = async |arguments: Value, field: &str| {
            tools.call("t3_thread_configure", arguments, &[field]).await
        };
        if let Some(selection) = selection {
            let change = json!({"threadId": thread_id, "modelSelection": selection});
            configure(change, "sequence").await?;
        }
        let configured = configure(json!({"threadId": thread_id}), "modelSelection").await?;
        let selection = &configured["modelSelection"];
        if args.flag("json") {
            println!("{selection}");
            return Ok(());
        }
        let mut words = vec![format!(
            "{}/{}",
            selection["instanceId"].as_str().unwrap_or_default(),
            selection["model"].as_str().unwrap_or_default()
        )];
        for option in selection["options"].as_array().into_iter().flatten() {
            let id = option["id"].as_str().unwrap_or_default();
            words.push(match option["value"].as_str() {
                Some(value) => format!("{id}={value}"),
                None => format!("{id}={}", option["value"]),
            });
        }
        println!("{}", words.join("  "));
        Ok(())
    })
    .await
}

pub async fn run(command: &str, args: &Args) -> Outcome {
    match command {
        "list" => with_tools(args, CLIENT_LABEL, async |tools| list(tools, args).await).await,
        "start" => start(args).await,
        "send" => send(args).await,
        "show" => show(args).await,
        "configure" => configure(args).await,
        _ => Err(Failure::Help(Vec::new())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_first_line_is_cut_between_letters() {
        assert_eq!(title_from_message("  Fix it \nand more"), "Fix it");
        let cut = title_from_message(&"👩‍👩‍👧 ".repeat(20));
        assert!(cut.encode_utf16().count() <= TITLE_MAX_CHARS);
        assert!(cut.ends_with("👩‍👩‍👧…"), "{cut}");
    }
}
