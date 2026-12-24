//! `t3 workflow` (`cli/workflow.ts`): starts, inspects and steers workflow runs through the
//! `t3_workflow` tool of the running server.

use serde_json::{Value, json};

use super::parser::Args;
use super::tools::{Tools, line, with_tools};
use super::{Failure, Outcome};

const LABEL: &str = "t3 thread cli";
const RUN: &[&str] = &["run", "steps"];

fn parse_json(text: &str, what: &str) -> Result<Value, Failure> {
    serde_json::from_str(text).map_err(|_| line(format!("{what} is not valid JSON.")))
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

fn items(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn print_line(parts: &[&str]) {
    println!("{}", parts.join("  ").trim_end());
}

fn print_run_line(run: &Value) {
    let status = format!("{:<9}", text(run, "status"));
    print_line(&[
        text(run, "runId"),
        &status,
        text(run, "workflow"),
        text(run, "title"),
        text(run, "detail"),
    ]);
}

fn print_run(result: &Value, json: bool) {
    let run = &result["run"];
    if json {
        println!("{}", json!({"run": run, "steps": result["steps"]}));
        return;
    }
    print_run_line(run);
    for step in items(&result["steps"]) {
        let mut line = format!(
            "  {:<9}  {:<5}  {}",
            text(step, "status"),
            text(step, "kind"),
            text(step, "name")
        );
        if step["attempts"].as_u64().is_some_and(|tries| tries > 1) {
            line.push_str(&format!("  ({} tries)", step["attempts"]));
        }
        if let Some(environment) = step["environmentId"].as_str() {
            line.push_str(&format!("  in {environment}"));
        }
        if let Some(detail) = step["detail"].as_str() {
            line.push_str(&format!("  {detail}"));
        }
        println!("{line}");
    }
    if !run["result"].is_null() {
        println!("{}", run["result"]);
    }
}

/// The tool's arguments for `action`, with each of `names` (flag, field) the command was given.
fn request(action: &str, args: &Args, names: &[(&str, &str)]) -> Value {
    let mut request = json!({"action": action});
    for (flag, field) in names {
        if let Some(value) = args.text(flag) {
            request[*field] = json!(value);
        }
    }
    request
}

/// Calls `t3_workflow` once and answers its result.
async fn ask(args: &Args, request: Value, fields: &[&str]) -> Result<Value, Failure> {
    with_tools(args, LABEL, async |tools| {
        tools.call("t3_workflow", request, fields).await
    })
    .await
}

pub async fn run(path: &[&str], args: &Args) -> Outcome {
    let json = args.declares("json") && args.flag("json");
    match path {
        ["start"] => {
            let input = parse_json(args.text("input").unwrap_or("{}"), "--input")?;
            let key = args.text("key").unwrap_or_default();
            if key.trim().is_empty() {
                return Err(line("--key cannot be blank."));
            }
            let mut request = request("start", args, &[("workflow", "workflow")]);
            request["input"] = input;
            request["idempotencyKey"] = json!(key);
            print_run(&ask(args, request, RUN).await?, json);
        }
        ["list"] => list(args).await?,
        ["show"] => {
            let request = request("read", args, &[("run", "runId")]);
            print_run(&ask(args, request, RUN).await?, json);
        }
        [action @ ("resume" | "cancel")] => {
            let result = with_tools(args, LABEL, async |tools| steer(tools, action, args).await);
            print_run(&result.await?, json);
        }
        ["signal"] => signal(args).await?,
        ["withdraw"] => {
            let names = [("run", "runId"), ("wait", "wait"), ("reason", "reason")];
            let request = request("withdraw", args, &names);
            let result = ask(args, request, &["run", "steps", "withdrawal"]).await?;
            if result["withdrawal"] == "not_open" {
                // Stderr, so --json output stays the run alone.
                eprintln!(
                    "Run {} has no open question \"{}\"; nothing to withdraw.",
                    args.text("run").unwrap_or_default(),
                    args.text("wait").unwrap_or_default()
                );
            }
            print_run(&result, json);
        }
        ["questions"] => {
            let request = request("questions", args, &[("kind", "kind")]);
            let asked = ask(args, request, &["questions"]).await?;
            if json {
                println!("{}", asked["questions"]);
                return Ok(());
            }
            for question in items(&asked["questions"]) {
                print_line(&["runId", "name", "kind"].map(|key| text(question, key)));
                println!("{}", question["request"]);
            }
        }
        ["hooks"] => {
            let listed = ask(args, request("hooks", args, &[]), &["hooks"]).await?;
            if json {
                println!("{}", listed["hooks"]);
                return Ok(());
            }
            for hook in items(&listed["hooks"]) {
                println!(
                    "{}",
                    ["workflow", "name", "path"]
                        .map(|key| text(hook, key))
                        .join("  ")
                );
            }
        }
        ["store", command] => store(command, args).await?,
        _ => return Err(Failure::Help(Vec::new())),
    }
    Ok(())
}

async fn list(args: &Args) -> Outcome {
    let names = ["status", "tag", "subject", "before"].map(|name| (name, name));
    let mut request = request("list", args, &names);
    if let Some(limit) = args.int("limit") {
        request["limit"] = json!(limit);
    }
    let mut listed = ask(args, request, &["runs"]).await?;
    if listed["more"] == true
        && let Some(last) = items(&listed["runs"]).last()
    {
        eprintln!(
            "More runs follow: pass --before {} for the next page.",
            text(last, "runId")
        );
    }
    if args.text("status").is_none()
        && let Some(runs) = listed["runs"].as_array_mut()
    {
        // A workflow skips what was never its to do, and that is most of what a trigger brings.
        runs.retain(|run| run["status"] != "skipped" || !run["parentRunId"].is_null());
    }
    if args.flag("json") {
        println!("{}", listed["runs"]);
        return Ok(());
    }
    items(&listed["runs"]).for_each(print_run_line);
    Ok(())
}

/// Resumes or cancels a run, unless that would leave it as it is.
async fn steer(tools: &Tools, action: &str, args: &Args) -> Result<Value, Failure> {
    let read = request("read", args, &[("run", "runId")]);
    let before = tools.call("t3_workflow", read, RUN).await?;
    let run = &before["run"];
    let acts = if action == "cancel" {
        run["endedAt"].is_null()
    } else {
        run["status"] == "paused"
    };
    if !acts {
        // Stderr, so --json output stays the run alone.
        eprintln!(
            "Run {} is {}; nothing to {action}.",
            text(run, "runId"),
            text(run, "status")
        );
        return Ok(before);
    }
    let change = request(action, args, &[("run", "runId"), ("reason", "reason")]);
    tools.call("t3_workflow", change, RUN).await
}

/// The title of the thread this command runs in, whose agent answers through it.
async fn calling_thread(args: &Args) -> Option<String> {
    let thread = std::env::var("T3CODE_THREAD_ID").ok()?.trim().to_owned();
    if thread.is_empty() {
        return None;
    }
    let read = json!({"threadId": thread, "limit": 1, "runLimit": 1});
    let read = with_tools(args, LABEL, async |tools| {
        tools.call("t3_thread_read", read, &["thread"]).await
    });
    let title = text(&read.await.ok()?["thread"], "title").trim().to_owned();
    (!title.is_empty()).then_some(title)
}

async fn signal(args: &Args) -> Outcome {
    let value = parse_json(args.text("value").unwrap_or_default(), "The value")?;
    let given = |name: &str| args.text(name).is_some();
    if (given("run") || given("wait")) && (given("workflow") || given("channel")) {
        return Err(line(
            "Address a signal with --run and --wait, or with --workflow and --channel, not both.",
        ));
    }
    if !(given("run") && given("wait") || given("workflow") && given("channel")) {
        return Err(line(
            "Address a signal with --run and --wait, or with --workflow and --channel.",
        ));
    }
    let names = [
        ("run", "runId"),
        ("wait", "wait"),
        ("workflow", "workflow"),
        ("channel", "channel"),
        ("id", "signalId"),
    ];
    let mut request = request("signal", args, &names);
    request["value"] = value;
    let label = calling_thread(args).await;
    let label = label.as_deref().unwrap_or("t3 workflow signal");
    let sent = with_tools(args, label, async |tools| {
        tools.call("t3_workflow", request, &["delivery"]).await
    })
    .await?;
    println!(
        "{}",
        if sent["alreadyDelivered"] == true {
            "Already delivered."
        } else if sent["delivery"] == "delivered" {
            "Delivered."
        } else {
            "Kept until a run waits for it."
        }
    );
    Ok(())
}

async fn store(command: &str, args: &Args) -> Outcome {
    let key = || args.text("key").unwrap_or_default();
    match command {
        "list" => {
            let mut request = json!({"action": "store"});
            if let Some(prefix) = args.text("prefix").filter(|prefix| !prefix.is_empty()) {
                request["key"] = json!(prefix);
            }
            let kept = ask(args, request, &["entries"]).await?;
            if args.flag("json") {
                println!("{}", kept["entries"]);
                return Ok(());
            }
            for entry in items(&kept["entries"]) {
                println!("{}\n{}", text(entry, "key"), entry["value"]);
            }
        }
        "set" => {
            let value = parse_json(args.text("value").unwrap_or_default(), "The value")?;
            let request = json!({"action": "store_set", "key": key(), "value": value});
            ask(args, request, &["entries"]).await?;
            println!("Set {}.", key());
        }
        _ => {
            let request = json!({"action": "store_delete", "key": key()});
            ask(args, request, &["entries"]).await?;
            println!("Deleted {}.", key());
        }
    }
    Ok(())
}
