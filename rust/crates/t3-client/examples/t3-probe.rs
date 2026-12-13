//! Probes a T3 Code server: pair, print config, list projects and threads, follow one thread,
//! and optionally send a turn.
//!
//! ```sh
//! cargo run -p t3-client --example t3-probe -- --url http://127.0.0.1:3773 \
//!     --pair 'http://127.0.0.1:5733/pair#token=XXXX' --token-file /tmp/t3-token
//! cargo run -p t3-client --example t3-probe -- --url … --token-file /tmp/t3-token \
//!     --launch <projectId> --model devReplay/showcase --send "go" --approve accept
//! ```
//!
//! Flags: `--url`, `--pair <link|credential>`, `--token-file <path>` (written after pairing,
//! read otherwise), `--create-project <dir>`, `--thread <id>`, `--launch <projectId>`,
//! `--model <instance>/<model>`, `--runtime-mode <mode>`, `--send <text>`,
//! `--approve <decision>`, `--answer <text>`, `--interrupt` (stop the run once it is running),
//! `--interrupt-on-request` (stop the run while its first approval or question waits),
//! `--interrupt-on-text` (stop the run once assistant text streams),
//! `--interrupt-after-ms <ms>` (stop the run that long after it starts running),
//! `--errors` (provoke typed failures and defects), `--idle <secs>` (sit idle with streams open),
//! `--ping-idle <secs>`, `--capture <file.ndjson>`, `--timeout <secs>`,
//! `--dispatch <json>` (repeatable: raw commands sent once the thread stream synchronized,
//! `$THREAD` replaced and a missing `commandId` filled; the stream then settles for 2s),
//! `--queue <text>` / `--queue-auto <text>` / `--steer <text>` (once the run is running, send a follow-up as the web
//! composer's queue or auto mode, then wait for both runs).

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use t3_client::t3_protocol::commands::{
    Command, DeliveryIntent, DispatchMode, InitialMessage, MessageDispatch, RuntimeRequestRespond,
    ThreadLaunch, WorkspaceStrategy,
};
use t3_client::t3_protocol::common::{
    ApprovalDecision, CreationSource, InteractionMode, ModelSelection, RunStatus, RuntimeMode,
    new_id,
};
use t3_client::t3_protocol::config::ServerConfigEvent;
use t3_client::t3_protocol::http::parse_pairing_url;
use t3_client::t3_protocol::serde_util::Extra;
use t3_client::t3_protocol::shell::ShellStreamItem;
use t3_client::t3_protocol::thread::{
    DomainEventBody, MessageRole, RuntimeRequestStatus, ThreadStreamItem, TurnItemBody,
    UserInputQuestion,
};
use t3_client::{Client, ConnectOptions, Direction, StreamEvent, http};
use url::Url;

type Error = Box<dyn std::error::Error>;

#[derive(Default)]
struct Args {
    generate_title: bool,
    url: String,
    pair: Option<String>,
    token_file: Option<String>,
    create_project: Option<String>,
    project_mutate: Option<String>,
    thread: Option<String>,
    launch: Option<String>,
    model: Option<String>,
    runtime_mode: Option<String>,
    send: Option<String>,
    approve: Option<String>,
    answer: Option<String>,
    capture: Option<String>,
    interrupt: bool,
    interrupt_on_request: bool,
    interrupt_on_text: bool,
    interrupt_after_ms: Option<u64>,
    errors: bool,
    idle: u64,
    ping_idle: Option<u64>,
    timeout: u64,
    dispatch: Vec<String>,
    queue: Option<(String, bool)>,
    steer: bool,
    /// Send the follow-up once the run is `starting` instead of `running`.
    early: bool,
    /// Raw commands sent right after the follow-up (`$THREAD`, `$RUN` substituted).
    after_queue: Vec<String>,
}

fn parse_args() -> Result<Args, Error> {
    let mut args = Args {
        timeout: 90,
        ..Args::default()
    };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let mut value = || it.next().ok_or_else(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--url" => args.url = value()?,
            "--pair" => args.pair = Some(value()?),
            "--token-file" => args.token_file = Some(value()?),
            "--create-project" => args.create_project = Some(value()?),
            "--project-mutate" => args.project_mutate = Some(value()?),
            "--thread" => args.thread = Some(value()?),
            "--launch" => args.launch = Some(value()?),
            "--model" => args.model = Some(value()?),
            "--generate-title" => args.generate_title = true,
            "--runtime-mode" => args.runtime_mode = Some(value()?),
            "--send" => args.send = Some(value()?),
            "--approve" => args.approve = Some(value()?),
            "--answer" => args.answer = Some(value()?),
            "--capture" => args.capture = Some(value()?),
            "--interrupt" => args.interrupt = true,
            "--interrupt-on-request" => args.interrupt_on_request = true,
            "--interrupt-on-text" => args.interrupt_on_text = true,
            "--interrupt-after-ms" => args.interrupt_after_ms = Some(value()?.parse()?),
            "--errors" => args.errors = true,
            "--idle" => args.idle = value()?.parse()?,
            "--ping-idle" => args.ping_idle = Some(value()?.parse()?),
            "--timeout" => args.timeout = value()?.parse()?,
            "--dispatch" => args.dispatch.push(value()?),
            "--queue" => args.queue = Some((value()?, false)),
            "--queue-auto" => args.queue = Some((value()?, true)),
            "--steer" => {
                args.queue = Some((value()?, true));
                args.steer = true;
            }
            "--steer-early" => {
                args.queue = Some((value()?, true));
                args.steer = true;
                args.early = true;
            }
            "--after-queue" => args.after_queue.push(value()?),
            other => return Err(format!("unknown flag {other}").into()),
        }
    }
    if args.url.is_empty() {
        return Err("--url is required".into());
    }
    Ok(args)
}

fn json_enum<T: serde::de::DeserializeOwned>(text: &str) -> Result<T, Error> {
    Ok(serde_json::from_value(Value::String(text.to_owned()))?)
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    let args = parse_args()?;
    let base = Url::parse(&args.url)?;

    let descriptor = http::fetch_descriptor(&base).await?;
    println!(
        "server: {} ({}), version {}, protocol {}, {}/{}",
        descriptor.label,
        descriptor.environment_id,
        descriptor.server_version,
        descriptor.protocol_version(),
        descriptor.platform.os,
        descriptor.platform.arch,
    );

    let token = match (&args.pair, &args.token_file) {
        (Some(pair), token_file) => {
            let credential = parse_pairing_url(pair).map_or_else(|| pair.clone(), |(_, c)| c);
            let issued = http::pair(&base, &credential, Some("t3-probe")).await?;
            println!(
                "paired: {} token, expires in {}s, scope: {}",
                issued.token_type, issued.expires_in, issued.scope
            );
            if let Some(path) = token_file {
                // A full-scope bearer token: readable by this user only.
                use std::io::Write as _;
                use std::os::unix::fs::OpenOptionsExt as _;
                std::fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(0o600)
                    .open(path)?
                    .write_all(issued.access_token.as_bytes())?;
            }
            issued.access_token
        }
        (None, Some(path)) => std::fs::read_to_string(path)?.trim().to_owned(),
        (None, None) => return Err("pass --pair or --token-file".into()),
    };
    let session = http::auth_session(&base, &token).await?;
    println!(
        "session: authenticated={}, method={:?}, permissions={}",
        session.authenticated,
        session.session_method,
        session.permissions.as_deref().unwrap_or_default().join(" ")
    );

    let mut options = ConnectOptions::new(base, Some(token));
    if let Some(secs) = args.ping_idle {
        options.ping_idle = Duration::from_secs(secs);
    }
    if let Some(path) = &args.capture {
        let file = Arc::new(Mutex::new(std::fs::File::create(path)?));
        options.frame_tap = Some(Arc::new(move |direction, frame| {
            let dir = match direction {
                Direction::Sent => "sent",
                Direction::Received => "received",
            };
            let line = json!({"dir": dir, "frame": frame}).to_string();
            if let Ok(mut file) = file.lock() {
                let _ = writeln!(file, "{line}");
            }
        }));
    }
    let client = Client::connect(options).await?;
    let probe = client.probe().await?;
    println!("probe: serverTime={:?}", probe.server_time);
    if args.errors {
        probe_errors(&client).await;
    }

    let mut config_stream = client.subscribe_server_config()?;
    let config = loop {
        match config_stream.next().await {
            Some(Ok(StreamEvent::Item(event))) => match event.event {
                ServerConfigEvent::Snapshot { config }
                | ServerConfigEvent::CompactSnapshot { config } => {
                    break config;
                }
                _ => {}
            },
            Some(Ok(StreamEvent::Resubscribed)) => {}
            Some(Err(error)) => return Err(error.into()),
            None => return Err("config stream ended before a snapshot".into()),
        }
    };
    println!(
        "config: environment {} matches descriptor: {}; cwd {}; threadSnapshotPagination={}",
        config.environment.environment_id,
        config.environment.environment_id == descriptor.environment_id,
        config.cwd,
        config.flag("threadSnapshotPagination"),
    );
    for provider in &config.providers {
        let models: Vec<&str> = provider.models.iter().map(|m| m.slug.as_str()).collect();
        println!(
            "  provider {} ({}): {:?}, enabled={}, installed={}, auth={}, {} models: {}",
            provider.instance_id,
            provider.driver,
            provider.status,
            provider.enabled,
            provider.installed,
            provider.auth.status,
            models.len(),
            models
                .iter()
                .take(6)
                .copied()
                .collect::<Vec<_>>()
                .join(", "),
        );
    }

    if let Some(root) = &args.create_project {
        let project: Value = client
            .call(
                "projects.mutate",
                json!({"type":"project.create","commandId":new_id(),"projectId":new_id(),
                    "title":"t3-probe","workspaceRoot":root,"createWorkspaceRootIfMissing":true}),
            )
            .await?;
        println!("created project {} at {root}", project["id"]);
    }
    if let Some(mutation) = &args.project_mutate {
        let mut mutation: Value = serde_json::from_str(mutation)?;
        mutation["commandId"] = json!(new_id());
        let result = client.call::<Value>("projects.mutate", mutation).await;
        println!("projects.mutate: {result:?}");
    }

    let mut shell = client.subscribe_shell()?;
    let mut projects = HashMap::new();
    let mut threads = Vec::new();
    loop {
        match shell.next().await {
            Some(Ok(StreamEvent::Item(ShellStreamItem::Snapshot {
                snapshot,
                resolved_repository_identity_roots: None,
                ..
            }))) => {
                println!(
                    "shell snapshot: sequence {}, schemaVersion {}, {} projects, {} threads",
                    snapshot.snapshot_sequence,
                    snapshot.schema_version,
                    snapshot.projects.len(),
                    snapshot.threads.len()
                );
                projects = snapshot
                    .projects
                    .into_iter()
                    .map(|p| (p.id.clone(), p))
                    .collect();
                threads = snapshot.threads;
            }
            Some(Ok(StreamEvent::Item(ShellStreamItem::Synchronized { .. }))) => break,
            Some(Ok(StreamEvent::Item(other))) => {
                println!("shell item before synchronized: {other:?}");
            }
            Some(Ok(StreamEvent::Resubscribed)) => {}
            Some(Err(error)) => return Err(error.into()),
            None => return Err("shell stream ended before synchronized".into()),
        }
    }
    println!("shell synchronized");
    for project in projects.values() {
        println!(
            "  project {} \"{}\" at {}",
            project.id, project.title, project.workspace_root
        );
    }
    threads.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    for thread in threads.iter().take(15) {
        println!(
            "  thread {} \"{}\" [{:?}] project={} listed={} items={}",
            thread.id,
            thread.title,
            thread.status,
            thread.project_id,
            thread.is_listed(),
            thread.item_count
        );
    }

    if args.idle > 0 {
        println!("idling {}s with config and shell open", args.idle);
        let until = tokio::time::Instant::now() + Duration::from_secs(args.idle);
        while let Ok(item) = tokio::time::timeout_at(until, shell.next()).await {
            println!("  shell while idle: {item:?}");
        }
        println!(
            "still connected: probe {:?}",
            client.probe().await.map(|p| p.server_time)
        );
    }

    let model = args.model.as_deref().unwrap_or("devReplay/showcase");
    let (instance, model_slug) = model
        .split_once('/')
        .ok_or("--model is <instance>/<model>")?;
    let runtime_mode: RuntimeMode =
        json_enum(args.runtime_mode.as_deref().unwrap_or("approval-required"))?;

    let thread_id = if let Some(project_id) = &args.launch {
        let text = args.send.clone().unwrap_or_else(|| "go".into());
        let launch = ThreadLaunch {
            command_id: new_id(),
            creation_source: Some(CreationSource::Web),
            thread_id: Some(new_id()),
            project_id: project_id.clone(),
            // A generated title starts from the message, as the composer seeds it.
            title: if args.generate_title {
                text.lines()
                    .next()
                    .unwrap_or_default()
                    .chars()
                    .take(50)
                    .collect()
            } else {
                format!("Replay: {model_slug}")
            },
            generate_title: args.generate_title.then_some(true),
            model_selection: ModelSelection::new(instance, model_slug),
            runtime_mode,
            interaction_mode: InteractionMode::Default,
            workspace_strategy: WorkspaceStrategy::Root { branch: None },
            initial_message: Some(InitialMessage {
                message_id: Some(new_id()),
                text,
                attachments: vec![],
                extra: Extra::new(),
            }),
            extra: Extra::new(),
        };
        let launched = client.launch_thread(&launch).await?;
        println!(
            "launched thread {} (resumed={}, sequence={:?}, runs={})",
            launched.thread_id,
            launched.resumed,
            launched.sequence,
            launched.projection.runs.len()
        );
        Some(launched.thread_id)
    } else {
        args.thread.clone()
    };
    let Some(thread_id) = thread_id else {
        return Ok(());
    };

    let mut thread = client.subscribe_thread(&thread_id)?;
    let mut sent = args.launch.is_some();
    let mut answered = HashSet::new();
    let mut pending_questions = HashSet::new();
    let mut questions_by_request: HashMap<String, Vec<UserInputQuestion>> = HashMap::new();
    let mut interrupted = false;
    let mut interrupt_at: Option<tokio::time::Instant> = None;
    let mut current_run: Option<String> = None;
    let mut saw_activity = false;
    let mut queued = false;
    let mut finished_runs = HashSet::new();
    let mut deadline = tokio::time::Instant::now() + Duration::from_secs(args.timeout);
    loop {
        let wake = interrupt_at.map_or(deadline, |at: tokio::time::Instant| at.min(deadline));
        let next = tokio::time::timeout_at(wake, thread.next()).await;
        let Ok(next) = next else {
            if let Some(at) = interrupt_at.take()
                && at <= deadline
            {
                interrupted = true;
                let run_id = current_run.clone().unwrap_or_default();
                let interrupt = Command::RunInterrupt {
                    command_id: new_id(),
                    thread_id: thread_id.clone(),
                    run_id: run_id.clone(),
                    reason: None,
                    hold_queue: Some(true),
                };
                let result = client.dispatch(&interrupt).await?;
                println!(
                    "  dispatched run.interrupt {run_id} after the delay: sequence {}",
                    result.sequence
                );
                continue;
            }
            println!("timeout after {}s", args.timeout);
            break;
        };
        let item = match next {
            Some(Ok(StreamEvent::Item(item))) => item,
            Some(Ok(StreamEvent::Resubscribed)) => {
                println!("thread resubscribed");
                continue;
            }
            Some(Err(error)) => return Err(error.into()),
            None => break,
        };
        match item {
            ThreadStreamItem::Snapshot(snapshot) => {
                let p = &snapshot.projection;
                // A run already under way when the stream opened still counts as activity.
                saw_activity |= p.runs.iter().any(|run| run.status.is_active());
                println!(
                    "thread snapshot: sequence {}, \"{}\", {} runs, {} messages, {} turn items, {} visible, {} runtime requests",
                    snapshot.snapshot_sequence,
                    p.thread.title,
                    p.runs.len(),
                    p.messages.len(),
                    p.turn_items.len(),
                    p.visible_turn_items.len(),
                    p.runtime_requests.len()
                );
                for row in &p.visible_turn_items {
                    println!("  [{}] {}", row.position, describe_item(&row.item.body));
                }
                if let Some(run) = p.runs.iter().find(|run| run.status == RunStatus::Running)
                    && args.interrupt
                    && !interrupted
                {
                    interrupted = true;
                    current_run = Some(run.id.clone());
                    let interrupt = Command::RunInterrupt {
                        command_id: new_id(),
                        thread_id: thread_id.clone(),
                        run_id: run.id.clone(),
                        reason: None,
                        hold_queue: Some(true),
                    };
                    let result = client.dispatch(&interrupt).await?;
                    println!(
                        "  dispatched run.interrupt {}: sequence {}",
                        run.id, result.sequence
                    );
                }
            }
            ThreadStreamItem::Synchronized => {
                println!("thread synchronized");
                if !args.dispatch.is_empty() && !sent {
                    for raw in &args.dispatch {
                        let mut command: Value =
                            serde_json::from_str(&raw.replace("$THREAD", &thread_id))?;
                        if command.get("commandId").is_none() {
                            command["commandId"] = json!(new_id());
                        }
                        let result = client
                            .call::<Value>("orchestration.dispatchCommand", command.clone())
                            .await;
                        println!("dispatch {}: {result:?}", command["type"]);
                    }
                    sent = true;
                    deadline = tokio::time::Instant::now() + Duration::from_secs(2);
                } else if !sent && let Some(text) = &args.send {
                    let dispatch = Command::MessageDispatch(MessageDispatch::new(&thread_id, text));
                    let result = client.dispatch(&dispatch).await?;
                    println!("dispatched message.dispatch: sequence {}", result.sequence);
                    sent = true;
                } else if !sent {
                    break;
                }
            }
            ThreadStreamItem::Event { sequence, event } => {
                let summary = match &event.body {
                    DomainEventBody::MessageUpdated(m) => format!(
                        "{:?} message {} streaming={} text={}",
                        m.role,
                        m.id,
                        m.streaming,
                        preview(&m.text)
                    ),
                    DomainEventBody::TurnItemUpdated(item) => {
                        format!("{:?} {}", item.base.status, describe_item(&item.body))
                    }
                    DomainEventBody::RunCreated(run) | DomainEventBody::RunUpdated(run) => {
                        format!("run {} ordinal {} {:?}", run.id, run.ordinal, run.status)
                    }
                    DomainEventBody::RuntimeRequestUpdated(r) => format!(
                        "request {} kind={} {:?} decision={:?}",
                        r.id, r.kind, r.status, r.decision
                    ),
                    DomainEventBody::Other { .. } => String::new(),
                };
                println!("  #{sequence} {} {summary}", event.event_type());
                let mut respond = None;
                if let DomainEventBody::RunCreated(run) | DomainEventBody::RunUpdated(run) =
                    &event.body
                {
                    current_run = Some(run.id.clone());
                }
                match &event.body {
                    DomainEventBody::RuntimeRequestUpdated(request)
                        if request.status == RuntimeRequestStatus::Pending
                            && args.interrupt_on_request
                            && !interrupted =>
                    {
                        interrupted = true;
                        let run_id = current_run.clone().unwrap_or_default();
                        let interrupt = Command::RunInterrupt {
                            command_id: new_id(),
                            thread_id: thread_id.clone(),
                            run_id: run_id.clone(),
                            reason: None,
                            hold_queue: Some(true),
                        };
                        let result = client.dispatch(&interrupt).await?;
                        println!(
                            "  dispatched run.interrupt {run_id} while {} waits: sequence {}",
                            request.id, result.sequence
                        );
                    }
                    DomainEventBody::MessageUpdated(message)
                        if message.role == MessageRole::Assistant
                            && message.streaming
                            && args.interrupt_on_text
                            && !interrupted =>
                    {
                        interrupted = true;
                        let run_id = current_run.clone().unwrap_or_default();
                        let interrupt = Command::RunInterrupt {
                            command_id: new_id(),
                            thread_id: thread_id.clone(),
                            run_id: run_id.clone(),
                            reason: None,
                            hold_queue: Some(true),
                        };
                        let result = client.dispatch(&interrupt).await?;
                        println!(
                            "  dispatched run.interrupt {run_id} mid-stream: sequence {}",
                            result.sequence
                        );
                    }
                    DomainEventBody::RuntimeRequestUpdated(request)
                        if request.status == RuntimeRequestStatus::Pending =>
                    {
                        if !request.is_question() {
                            if let Some(decision) = &args.approve
                                && answered.insert(request.id.clone())
                            {
                                let decision: ApprovalDecision = json_enum(decision)?;
                                respond = Some(RuntimeRequestRespond::approval(
                                    &thread_id,
                                    &request.id,
                                    decision,
                                ));
                            }
                        } else if let Some(questions) = questions_by_request.get(&request.id) {
                            respond = answer_questions(
                                &thread_id,
                                &request.id,
                                questions,
                                &args,
                                &mut answered,
                            );
                        } else {
                            pending_questions.insert(request.id.clone());
                        }
                    }
                    // Questions come from the item, which may arrive after its request.
                    DomainEventBody::TurnItemUpdated(item) => {
                        if let TurnItemBody::UserInputRequest {
                            request_id,
                            questions,
                            ..
                        } = &item.body
                        {
                            if pending_questions.remove(request_id) {
                                respond = answer_questions(
                                    &thread_id,
                                    request_id,
                                    questions,
                                    &args,
                                    &mut answered,
                                );
                            }
                            questions_by_request.insert(request_id.clone(), questions.clone());
                        }
                    }
                    DomainEventBody::RunUpdated(run)
                        if args.queue.is_some()
                            && !queued
                            && run.status
                                == if args.early {
                                    RunStatus::Starting
                                } else {
                                    RunStatus::Running
                                } =>
                    {
                        queued = true;
                        let (text, auto) = args.queue.clone().unwrap_or_default();
                        let mut dispatch = MessageDispatch::new(&thread_id, &text);
                        if !auto {
                            dispatch.dispatch_mode = DispatchMode::QueueAfterActive;
                            dispatch.delivery_intent = None;
                        }
                        if args.steer {
                            dispatch.delivery_intent = Some(DeliveryIntent::Steer);
                        }
                        let result = client.dispatch(&Command::MessageDispatch(dispatch)).await?;
                        println!(
                            "  queued a follow-up behind {}: sequence {}",
                            run.id, result.sequence
                        );
                        for raw in &args.after_queue {
                            let mut command: Value = serde_json::from_str(
                                &raw.replace("$THREAD", &thread_id).replace("$RUN", &run.id),
                            )?;
                            if command.get("commandId").is_none() {
                                command["commandId"] = json!(new_id());
                            }
                            let result = client
                                .call::<Value>("orchestration.dispatchCommand", command.clone())
                                .await;
                            println!("  dispatch {}: {result:?}", command["type"]);
                        }
                    }
                    DomainEventBody::RunUpdated(run)
                        if run.status == RunStatus::Running
                            && interrupt_at.is_none()
                            && !interrupted
                            && let Some(delay) = args.interrupt_after_ms =>
                    {
                        interrupt_at =
                            Some(tokio::time::Instant::now() + Duration::from_millis(delay));
                    }
                    DomainEventBody::RunUpdated(run)
                        if args.interrupt && !interrupted && run.status == RunStatus::Running =>
                    {
                        interrupted = true;
                        let interrupt = Command::RunInterrupt {
                            command_id: new_id(),
                            thread_id: thread_id.clone(),
                            run_id: run.id.clone(),
                            reason: None,
                            hold_queue: Some(true),
                        };
                        let result = client.dispatch(&interrupt).await?;
                        println!(
                            "  dispatched run.interrupt {}: sequence {}",
                            run.id, result.sequence
                        );
                    }
                    _ => {}
                }
                if let Some(respond) = respond {
                    let request_id = respond.request_id.clone();
                    let result = client
                        .dispatch(&Command::RuntimeRequestRespond(respond))
                        .await?;
                    println!("  answered {request_id}: sequence {}", result.sequence);
                }
                if let DomainEventBody::RunUpdated(run) = &event.body {
                    saw_activity |= run.status.is_active();
                    if saw_activity
                        && !run.status.is_active()
                        && run.status != RunStatus::Queued
                        && finished_runs.insert(run.id.clone())
                    {
                        println!("run finished: {:?}", run.status);
                        if finished_runs.len() > usize::from(queued) {
                            break;
                        }
                    }
                }
            }
            ThreadStreamItem::TextDelta(delta) => println!("  text-delta {:?}", delta.target),
        }
    }
    drop(thread);
    drop(shell);
    drop(config_stream);
    // Let the interrupts reach the server before the socket closes.
    tokio::time::sleep(Duration::from_millis(200)).await;
    Ok(())
}

/// Provokes each failure shape: unknown method, undecodable payload, typed domain error.
async fn probe_errors(client: &Client) {
    let unknown = client.call::<Value>("server.nope", json!({})).await;
    println!("unknown method: {unknown:?}");
    let undecodable = client
        .call::<Value>(
            "orchestration.dispatchCommand",
            json!({"type":"thread.levitate","commandId":new_id()}),
        )
        .await;
    println!("undecodable payload: {undecodable:?}");
    let missing = client
        .dispatch(&Command::ThreadArchive {
            command_id: new_id(),
            thread_id: "thread-that-does-not-exist".into(),
        })
        .await;
    println!("archive missing thread: {missing:?}");
    let missing_thread = client.subscribe_thread("thread-that-does-not-exist");
    if let Ok(mut stream) = missing_thread {
        println!("subscribe missing thread: {:?}", stream.next().await);
    }
}

/// Answers every question with `--answer`, or else its first option (`value ?? label`).
fn answer_questions(
    thread_id: &str,
    request_id: &str,
    questions: &[UserInputQuestion],
    args: &Args,
    answered: &mut HashSet<String>,
) -> Option<RuntimeRequestRespond> {
    if !answered.insert(request_id.to_owned()) {
        return None;
    }
    let answers = questions
        .iter()
        .map(|question| {
            let answer = args.answer.clone().or_else(|| {
                question
                    .options
                    .first()
                    .map(|option| option.value.clone().unwrap_or_else(|| option.label.clone()))
            });
            (question.id.clone(), json!(answer.unwrap_or_default()))
        })
        .collect();
    Some(RuntimeRequestRespond::answers(
        thread_id, request_id, answers,
    ))
}

fn describe_item(body: &TurnItemBody) -> String {
    match body {
        TurnItemBody::UserMessage { text, .. } => format!("user_message {}", preview(text)),
        TurnItemBody::AssistantMessage {
            text, streaming, ..
        } => {
            format!("assistant_message streaming={streaming} {}", preview(text))
        }
        TurnItemBody::Reasoning { text, .. } => format!("reasoning {}", preview(text)),
        TurnItemBody::ApprovalRequest {
            request_id,
            request_kind,
            ..
        } => format!("approval_request {request_kind} {request_id}"),
        TurnItemBody::UserInputRequest { questions, .. } => {
            format!("user_input_request {} questions", questions.len())
        }
        TurnItemBody::CommandExecution { input, .. } => {
            format!("command_execution {}", preview(input))
        }
        other => other.type_name().to_owned(),
    }
}

fn preview(text: &str) -> String {
    let flat: String = text
        .chars()
        .take(60)
        .map(|c| if c == '\n' { ' ' } else { c })
        .collect();
    format!(
        "{flat:?}{}",
        if text.chars().count() > 60 { "…" } else { "" }
    )
}
