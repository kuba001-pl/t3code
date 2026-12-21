//! `t3 workflow` (`cli/workflow.ts`): starts, inspects and steers runs on the server running on a
//! T3 home, through its `t3_workflow` tool. Works against a Node or a Rust server.

use serde_json::{Map, Value, json};

use crate::auth::{Auth, ClientMetadata, MCP_CLIENT_SUBJECT, SessionMethod};
use crate::config::{ServeFlags, ServerConfig};
use crate::secrets::SecretStore;

pub const USAGE: &str = "usage:
  t3 workflow start <name> --key <key> [--input '<json>']
  t3 workflow list [--status <status>] [--tag <tag>] [--subject <url or id>] [--limit <n>] [--before <run>]
  t3 workflow show <run>
  t3 workflow resume <run>
  t3 workflow cancel <run> [--reason '<why>']
  t3 workflow questions [--kind <kind>]
  t3 workflow signal '<json>' --run <run> --wait <name> [--id <id>]
  t3 workflow signal '<json>' --workflow <name> --channel <channel> [--id <id>]
  t3 workflow withdraw --run <run> --wait <name> [--reason '<why>']
  t3 workflow hooks
  t3 workflow store list [<prefix>]
  t3 workflow store set <key> '<json>'
  t3 workflow store delete <key>
Every command takes --base-dir <dir>; those that print runs or lists take --json.";

const STATUSES: &[&str] = &[
    "running",
    "waiting",
    "paused",
    "completed",
    "stopped",
    "skipped",
    "cancelled",
];

struct Flags {
    positional: Vec<String>,
    named: Map<String, Value>,
    json: bool,
}

impl Flags {
    /// `takes` names the value flags of this command and `count` its positional arguments.
    fn parse(
        args: &[String],
        takes: &[&str],
        count: std::ops::RangeInclusive<usize>,
    ) -> Result<Self, String> {
        let mut flags = Self {
            positional: Vec::new(),
            named: Map::new(),
            json: false,
        };
        let mut iter = args.iter();
        while let Some(arg) = iter.next() {
            let Some(name) = arg.strip_prefix("--") else {
                flags.positional.push(arg.clone());
                continue;
            };
            if name == "json" {
                flags.json = true;
                continue;
            }
            let (name, value) = match name.split_once('=') {
                Some((name, value)) => (name, Some(value.to_owned())),
                None => (name, None),
            };
            if name != "base-dir" && !takes.contains(&name) {
                return Err(format!("Unknown flag --{name}.\n{USAGE}"));
            }
            let value = value
                .or_else(|| iter.next().cloned())
                .ok_or_else(|| format!("--{name} needs a value.\n{USAGE}"))?;
            flags.named.insert(name.to_owned(), json!(value));
        }
        if !count.contains(&flags.positional.len()) {
            return Err(USAGE.to_owned());
        }
        Ok(flags)
    }

    fn get(&self, name: &str) -> Option<&str> {
        self.named.get(name).and_then(Value::as_str)
    }

    fn required(&self, name: &str) -> Result<&str, String> {
        self.get(name)
            .ok_or_else(|| format!("--{name} is required.\n{USAGE}"))
    }
}

fn parse_json(text: &str, what: &str) -> Result<Value, String> {
    serde_json::from_str(text).map_err(|_| format!("{what} is not valid JSON."))
}

/// Tool calls as a short-lived MCP client of the running server, signed out when dropped.
struct Tools {
    connection: rusqlite::Connection,
    session_id: String,
    token: String,
    origin: String,
}

impl Tools {
    fn open(base_dir: Option<&str>, label: &str) -> Result<Self, String> {
        let config = ServerConfig::resolve(ServeFlags {
            base_dir: base_dir.map(str::to_owned),
            ..ServeFlags::default()
        })
        .map_err(|error| error.to_string())?;
        let running =
            crate::ownership::read_runtime_state(&config.state_dir.join("server-runtime.json"))
                .filter(|state| {
                    state["pid"]
                        .as_u64()
                        .is_some_and(crate::ownership::is_pid_alive)
                });
        let Some(origin) = running
            .as_ref()
            .and_then(|state| state["origin"].as_str())
            .map(str::to_owned)
        else {
            return Err(format!(
                "No running T3 Code server uses {}. Start T3 Code, then retry.",
                config.base_dir.display()
            ));
        };
        let key = SecretStore::new(config.secrets_dir())
            .get_or_create_random("server-signing-key", 32)
            .map_err(|error| format!("read the signing key: {error}"))?;
        let environment_id = crate::environment::load_or_create_environment_id(&config.state_dir)
            .map_err(|error| format!("read environment-id: {error}"))?;
        let auth = Auth::new(&config, 0, &environment_id, key);
        let connection =
            rusqlite::Connection::open(config.db_path()).map_err(|error| error.to_string())?;
        connection
            .execute_batch("PRAGMA busy_timeout = 5000;")
            .map_err(|error| error.to_string())?;
        // The CLI runs as the machine's owner.
        let issued = auth
            .issue_session_with_ceiling(
                &connection,
                MCP_CLIENT_SUBJECT,
                &["orchestration:read".into(), "orchestration:operate".into()],
                SessionMethod::Bearer,
                &ClientMetadata {
                    label: Some(label.to_owned()),
                    device_type: Some("bot".into()),
                    ..ClientMetadata::default()
                },
                Some("full-access"),
            )
            .map_err(|error| error.to_string())?;
        Ok(Self {
            connection,
            session_id: issued.session_id,
            token: issued.token,
            origin,
        })
    }

    async fn call(&self, tool: &str, arguments: &Value) -> Result<Value, String> {
        let result = crate::provider::mcp_bridge::call_tool(
            &format!("{}/mcp", self.origin),
            &format!("Bearer {}", self.token),
            ("t3-thread-cli", "t3-cli"),
            tool,
            arguments,
        )
        .await?;
        if result["isError"] == true {
            let text = result["content"][0]["text"]
                .as_str()
                .unwrap_or("The call failed.");
            // A server may answer with the failure as JSON.
            let failure = serde_json::from_str::<Value>(text).ok();
            return Err(failure
                .as_ref()
                .and_then(|failure| failure["message"].as_str())
                .unwrap_or(text)
                .to_owned());
        }
        Ok(result["structuredContent"].clone())
    }

    async fn workflow(&self, arguments: Value) -> Result<Value, String> {
        self.call("t3_workflow", &arguments).await
    }
}

impl Drop for Tools {
    fn drop(&mut self) {
        let _ = self.connection.execute(
            "UPDATE auth_sessions SET revoked_at = ?1 WHERE session_id = ?2 AND revoked_at IS NULL",
            [crate::time::now_iso(), self.session_id.clone()],
        );
    }
}

fn run_line(run: &Value) -> String {
    let text = |key: &str| run[key].as_str().unwrap_or_default();
    format!(
        "{}  {:<9}  {}  {}  {}",
        text("runId"),
        text("status"),
        text("workflow"),
        text("title"),
        text("detail")
    )
    .trim_end()
    .to_owned()
}

fn print_run(result: &Value, json: bool) {
    if json {
        println!(
            "{}",
            json!({"run": result["run"], "steps": result["steps"]})
        );
        return;
    }
    println!("{}", run_line(&result["run"]));
    for step in result["steps"].as_array().into_iter().flatten() {
        let text = |key: &str| step[key].as_str().unwrap_or_default();
        let mut line = format!(
            "  {:<9}  {:<5}  {}",
            text("status"),
            text("kind"),
            text("name")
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
    if !result["run"]["result"].is_null() {
        println!("{}", result["run"]["result"]);
    }
}

/// `arguments` with each of `names` the command was given, under the tool's name for it.
fn with(mut arguments: Value, flags: &Flags, names: &[(&str, &str)]) -> Value {
    for (flag, field) in names {
        if let Some(value) = flags.get(flag) {
            arguments[*field] = json!(value);
        }
    }
    arguments
}

const LABEL: &str = "t3 thread cli";

pub async fn run(args: &[String]) -> Result<(), String> {
    let Some(command) = args.first() else {
        return Err(USAGE.to_owned());
    };
    let rest = &args[1..];
    match command.as_str() {
        "start" => {
            let flags = Flags::parse(rest, &["input", "key"], 1..=1)?;
            let input = parse_json(flags.get("input").unwrap_or("{}"), "--input")?;
            let key = flags.required("key")?;
            if key.trim().is_empty() {
                return Err("--key cannot be blank.".into());
            }
            let tools = Tools::open(flags.get("base-dir"), LABEL)?;
            let started = tools
                .workflow(
                    json!({"action": "start", "workflow": flags.positional[0], "input": input,
                    "idempotencyKey": key}),
                )
                .await?;
            print_run(&started, flags.json);
        }
        "list" => {
            let flags = Flags::parse(
                rest,
                &["status", "tag", "subject", "limit", "before"],
                0..=0,
            )?;
            let mut query = with(
                json!({"action": "list"}),
                &flags,
                &[
                    ("status", "status"),
                    ("tag", "tag"),
                    ("subject", "subject"),
                    ("before", "before"),
                ],
            );
            if flags
                .get("status")
                .is_some_and(|status| !STATUSES.contains(&status))
            {
                return Err(format!("--status is one of {}.", STATUSES.join(", ")));
            }
            if let Some(limit) = flags.get("limit") {
                let limit = limit
                    .parse::<u64>()
                    .ok()
                    .filter(|limit| (1..=500).contains(limit))
                    .ok_or("--limit is a number from 1 to 500.")?;
                query["limit"] = json!(limit);
            }
            let tools = Tools::open(flags.get("base-dir"), LABEL)?;
            let listed = tools.workflow(query).await?;
            let runs = listed["runs"].as_array().cloned().unwrap_or_default();
            if listed["more"] == true
                && let Some(last) = runs.last()
            {
                eprintln!(
                    "More runs follow: pass --before {} for the next page.",
                    last["runId"].as_str().unwrap_or_default()
                );
            }
            // A workflow skips what was never its to do, and that is most of what a trigger brings.
            let shown: Vec<Value> = runs
                .into_iter()
                .filter(|run| {
                    flags.get("status").is_some()
                        || run["status"] != "skipped"
                        || !run["parentRunId"].is_null()
                })
                .collect();
            if flags.json {
                println!("{}", json!(shown));
            } else {
                for run in &shown {
                    println!("{}", run_line(run));
                }
            }
        }
        "show" => {
            let flags = Flags::parse(rest, &[], 1..=1)?;
            let tools = Tools::open(flags.get("base-dir"), LABEL)?;
            let found = tools
                .workflow(json!({"action": "read", "runId": flags.positional[0]}))
                .await?;
            print_run(&found, flags.json);
        }
        "resume" | "cancel" => {
            let takes: &[&str] = if command == "cancel" {
                &["reason"]
            } else {
                &[]
            };
            let flags = Flags::parse(rest, takes, 1..=1)?;
            let run_id = &flags.positional[0];
            let tools = Tools::open(flags.get("base-dir"), LABEL)?;
            let before = tools
                .workflow(json!({"action": "read", "runId": run_id}))
                .await?;
            let run = &before["run"];
            let acts = if command == "cancel" {
                run["endedAt"].is_null()
            } else {
                run["status"] == "paused"
            };
            if !acts {
                // Stderr, so --json output stays the run alone.
                eprintln!(
                    "Run {run_id} is {}; nothing to {command}.",
                    run["status"].as_str().unwrap_or_default()
                );
                print_run(&before, flags.json);
                return Ok(());
            }
            let after = tools
                .workflow(with(
                    json!({"action": command, "runId": run_id}),
                    &flags,
                    &[("reason", "reason")],
                ))
                .await?;
            print_run(&after, flags.json);
        }
        "signal" => {
            let flags = Flags::parse(rest, &["run", "wait", "workflow", "channel", "id"], 1..=1)?;
            let value = parse_json(&flags.positional[0], "The value")?;
            let given = |name: &str| flags.get(name).is_some();
            if (given("run") || given("wait")) && (given("workflow") || given("channel")) {
                return Err("Address a signal with --run and --wait, or with --workflow and --channel, not both.".into());
            }
            if !(given("run") && given("wait") || given("workflow") && given("channel")) {
                return Err(
                    "Address a signal with --run and --wait, or with --workflow and --channel."
                        .into(),
                );
            }
            let tools = Tools::open(
                flags.get("base-dir"),
                &signal_label(flags.get("base-dir")).await,
            )?;
            let sent = tools
                .workflow(with(
                    json!({"action": "signal", "value": value}),
                    &flags,
                    &[
                        ("run", "runId"),
                        ("wait", "wait"),
                        ("workflow", "workflow"),
                        ("channel", "channel"),
                        ("id", "signalId"),
                    ],
                ))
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
        }
        "withdraw" => {
            let flags = Flags::parse(rest, &["run", "wait", "reason"], 0..=0)?;
            let (run, wait) = (flags.required("run")?, flags.required("wait")?);
            let tools = Tools::open(flags.get("base-dir"), LABEL)?;
            let result = tools
                .workflow(with(
                    json!({"action": "withdraw", "runId": run, "wait": wait}),
                    &flags,
                    &[("reason", "reason")],
                ))
                .await?;
            if result["withdrawal"] == "not_open" {
                eprintln!("Run {run} has no open question \"{wait}\"; nothing to withdraw.");
            }
            print_run(&result, flags.json);
        }
        "questions" => {
            let flags = Flags::parse(rest, &["kind"], 0..=0)?;
            let tools = Tools::open(flags.get("base-dir"), LABEL)?;
            let asked = tools
                .workflow(with(
                    json!({"action": "questions"}),
                    &flags,
                    &[("kind", "kind")],
                ))
                .await?;
            if flags.json {
                println!("{}", asked["questions"]);
                return Ok(());
            }
            for question in asked["questions"].as_array().into_iter().flatten() {
                let text = |key: &str| question[key].as_str().unwrap_or_default();
                println!(
                    "{}",
                    format!("{}  {}  {}", text("runId"), text("name"), text("kind")).trim_end()
                );
                println!("{}", question["request"]);
            }
        }
        "hooks" => {
            let flags = Flags::parse(rest, &[], 0..=0)?;
            let tools = Tools::open(flags.get("base-dir"), LABEL)?;
            let listed = tools.workflow(json!({"action": "hooks"})).await?;
            if flags.json {
                println!("{}", listed["hooks"]);
                return Ok(());
            }
            for hook in listed["hooks"].as_array().into_iter().flatten() {
                let text = |key: &str| hook[key].as_str().unwrap_or_default();
                println!("{}  {}  {}", text("workflow"), text("name"), text("path"));
            }
        }
        "store" => store(rest).await?,
        "help" | "--help" | "-h" => println!("{USAGE}"),
        _ => return Err(USAGE.to_owned()),
    }
    Ok(())
}

/// An agent answers through this command, so its answer is named after its thread.
async fn signal_label(base_dir: Option<&str>) -> String {
    let fallback = || "t3 workflow signal".to_owned();
    let Some(thread_id) = std::env::var("T3CODE_THREAD_ID")
        .ok()
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty())
    else {
        return fallback();
    };
    let Ok(tools) = Tools::open(base_dir, LABEL) else {
        return fallback();
    };
    tools
        .call(
            "t3_thread_read",
            &json!({"threadId": thread_id, "limit": 1, "runLimit": 1}),
        )
        .await
        .ok()
        .and_then(|read| {
            read["thread"]["title"]
                .as_str()
                .map(|title| title.trim().to_owned())
        })
        .filter(|title| !title.is_empty())
        .unwrap_or_else(fallback)
}

async fn store(args: &[String]) -> Result<(), String> {
    let Some(command) = args.first() else {
        return Err(USAGE.to_owned());
    };
    let rest = &args[1..];
    match command.as_str() {
        "list" => {
            let flags = Flags::parse(rest, &[], 0..=1)?;
            let mut query = json!({"action": "store"});
            if let Some(prefix) = flags.positional.first().filter(|prefix| !prefix.is_empty()) {
                query["key"] = json!(prefix);
            }
            let kept = Tools::open(flags.get("base-dir"), LABEL)?
                .workflow(query)
                .await?;
            if flags.json {
                println!("{}", kept["entries"]);
                return Ok(());
            }
            for entry in kept["entries"].as_array().into_iter().flatten() {
                println!("{}", entry["key"].as_str().unwrap_or_default());
                println!("{}", entry["value"]);
            }
        }
        "set" => {
            let flags = Flags::parse(rest, &[], 2..=2)?;
            let value = parse_json(&flags.positional[1], "The value")?;
            let key = &flags.positional[0];
            Tools::open(flags.get("base-dir"), LABEL)?
                .workflow(json!({"action": "store_set", "key": key, "value": value}))
                .await?;
            println!("Set {key}.");
        }
        "delete" => {
            let flags = Flags::parse(rest, &[], 1..=1)?;
            let key = &flags.positional[0];
            Tools::open(flags.get("base-dir"), LABEL)?
                .workflow(json!({"action": "store_delete", "key": key}))
                .await?;
            println!("Deleted {key}.");
        }
        _ => return Err(USAGE.to_owned()),
    }
    Ok(())
}
