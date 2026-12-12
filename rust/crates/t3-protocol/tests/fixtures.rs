//! Decodes real frames captured from the TS dev server (Effect 4.2.0, orchestration protocol 2)
//! with `t3-probe --capture`, and checks that every typed value re-encodes to exactly the JSON
//! it came from.
//!
//! Each fixture line is `{"dir": "sent" | "received", "frame": "<one text frame>"}`. Scrubbing:
//! home paths, user name, hostname and emails replaced; provider account ids zeroed; config
//! `settings` replaced by `{}` and provider `skills` by `[]`; shell rows outside the probe's
//! scratch project dropped; the config snapshot kept only in `session-list`.

use std::collections::{BTreeSet, HashMap};

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use t3_protocol::commands::{Command, DispatchResult, ThreadLaunch, ThreadLaunchResult};
use t3_protocol::config::{ProbeResult, ServerConfigEvent, ServerConfigStreamEvent};
use t3_protocol::errors::RpcError;
use t3_protocol::methods;
use t3_protocol::rpc::{CauseReason, ClientMessage, Exit, RequestId, ServerMessage};
use t3_protocol::shell::{ShellStreamItem, SubscribeShellInput};
use t3_protocol::thread::{
    DomainEvent, DomainEventBody, SubscribeThreadInput, ThreadProjection, ThreadStreamItem,
    TurnItem, TurnItemBody,
};

const FIXTURES: &[&str] = &[
    "session-list",
    "turn-approval",
    "turn-dispatch-decline",
    "turn-question",
    "turn-interrupt",
    "errors-and-ping",
    "server-heartbeat",
];

const TYPED_ITEM_TYPES: &[&str] = &[
    "user_message",
    "assistant_message",
    "reasoning",
    "proposed_plan",
    "user_input_request",
    "approval_request",
    "command_execution",
];

const TYPED_EVENT_TYPES: &[&str] = &[
    "message.updated",
    "turn-item.updated",
    "run.created",
    "run.updated",
    "runtime-request.updated",
];

#[derive(serde::Deserialize)]
struct Record {
    dir: String,
    frame: String,
}

fn load(name: &str) -> Vec<Record> {
    let path = format!(
        "{}/tests/fixtures/{name}.ndjson",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{path}: {e}"))
        .lines()
        .map(|line| serde_json::from_str(line).expect("fixture line"))
        .collect()
}

/// Decodes `raw` as `T` and requires the re-encoding to equal `raw`.
fn round_trip<T: DeserializeOwned + Serialize>(raw: &Value, what: &str) -> T {
    let decoded: T = serde_json::from_value(raw.clone())
        .unwrap_or_else(|e| panic!("{what} failed to decode: {e}\n{}", preview(raw)));
    let encoded = serde_json::to_value(&decoded).expect("re-encode");
    if encoded != *raw {
        panic!(
            "{what} did not round-trip\n raw: {}\n out: {}",
            preview(raw),
            preview(&encoded)
        );
    }
    decoded
}

fn preview(value: &Value) -> String {
    value.to_string().chars().take(600).collect()
}

/// What the fixtures exercised, so they keep covering the core protocol.
#[derive(Default)]
struct Seen(BTreeSet<String>);

impl Seen {
    fn add(&mut self, what: impl Into<String>) {
        self.0.insert(what.into());
    }

    fn turn_item(&mut self, item: &TurnItem) {
        let type_name = item.body.type_name().to_owned();
        if let TurnItemBody::Other(_) = item.body {
            assert!(
                !TYPED_ITEM_TYPES.contains(&type_name.as_str()),
                "typed item {type_name} fell through to Other"
            );
        }
        self.add(format!("item:{type_name}"));
    }

    fn projection(&mut self, projection: &ThreadProjection) {
        for item in &projection.turn_items {
            self.turn_item(item);
        }
        for row in &projection.visible_turn_items {
            self.turn_item(&row.item);
        }
    }

    fn event(&mut self, event: &DomainEvent) {
        let event_type = event.event_type().to_owned();
        if let DomainEventBody::Other { .. } = event.body {
            assert!(
                !TYPED_EVENT_TYPES.contains(&event_type.as_str()),
                "typed event {event_type} fell through to Other"
            );
            if let Some(thread) = event.app_thread() {
                thread.unwrap_or_else(|e| panic!("{event_type} payload is not an AppThread: {e}"));
                self.add("event:thread.* (AppThread)");
            }
        }
        if let DomainEventBody::TurnItemUpdated(item) = &event.body {
            self.turn_item(item);
        }
        self.add(format!("event:{event_type}"));
    }
}

fn check_fixture(name: &str, seen: &mut Seen) {
    let mut methods_by_id: HashMap<RequestId, String> = HashMap::new();
    for (index, record) in load(name).iter().enumerate() {
        let what = format!("{name}#{index} ({})", record.dir);
        let raw: Value = serde_json::from_str(&record.frame).expect("frame is JSON");
        assert!(
            raw.is_object(),
            "{what}: the TS peers write one message object per frame"
        );
        if record.dir == "sent" {
            let message: ClientMessage = round_trip(&raw, &what);
            seen.add(format!("sent:{}", raw["_tag"].as_str().unwrap()));
            if let ClientMessage::Request(request) = message {
                check_request(&request.tag, &request.payload, &what);
                methods_by_id.insert(request.id, request.tag);
            }
            continue;
        }
        let message: ServerMessage = round_trip(&raw, &what);
        seen.add(format!("received:{}", raw["_tag"].as_str().unwrap()));
        match message {
            ServerMessage::Chunk { request_id, values } => {
                assert!(!values.is_empty(), "{what}: empty chunk");
                let method = methods_by_id[&request_id].as_str();
                for value in &values {
                    check_stream_item(method, value, &what, seen);
                }
            }
            ServerMessage::Exit { request_id, exit } => {
                let method = methods_by_id[&request_id].as_str();
                check_exit(method, exit, &what, seen);
            }
            ServerMessage::Defect { .. } | ServerMessage::Pong => {}
        }
    }
}

fn check_request(method: &str, payload: &Value, what: &str) {
    match method {
        // `errors-and-ping` also sends a deliberately unknown command type.
        methods::DISPATCH_COMMAND if payload["type"] != "thread.levitate" => {
            round_trip::<Command>(payload, what);
        }
        methods::LAUNCH_THREAD => {
            round_trip::<ThreadLaunch>(payload, what);
        }
        methods::SUBSCRIBE_SHELL => {
            round_trip::<SubscribeShellInput>(payload, what);
        }
        methods::SUBSCRIBE_THREAD => {
            round_trip::<SubscribeThreadInput>(payload, what);
        }
        _ => {}
    }
}

fn check_stream_item(method: &str, value: &Value, what: &str, seen: &mut Seen) {
    match method {
        methods::SUBSCRIBE_SERVER_CONFIG => {
            let event: ServerConfigStreamEvent = round_trip(value, what);
            if let ServerConfigEvent::Snapshot { config } = &event.event {
                assert_eq!(
                    config.providers.len(),
                    value["config"]["providers"].as_array().unwrap().len(),
                    "{what}: a real provider was dropped as undecodable"
                );
            }
            seen.add(format!("config:{}", value["type"].as_str().unwrap()));
        }
        methods::SUBSCRIBE_SHELL => {
            round_trip::<ShellStreamItem>(value, what);
            let mut kind = value["kind"].as_str().unwrap().to_owned();
            if value.get("resolvedRepositoryIdentityRoots").is_some() {
                kind.push_str(" (enrichment)");
            }
            seen.add(format!("shell:{kind}"));
        }
        methods::SUBSCRIBE_THREAD => {
            let item: ThreadStreamItem = round_trip(value, what);
            seen.add(format!("thread:{}", value["kind"].as_str().unwrap()));
            match &item {
                ThreadStreamItem::Snapshot(snapshot) => seen.projection(&snapshot.projection),
                ThreadStreamItem::Event { event, .. } => seen.event(event),
                ThreadStreamItem::Synchronized | ThreadStreamItem::TextDelta(_) => {}
            }
        }
        other => panic!("{what}: no stream schema for {other}"),
    }
}

fn check_exit(method: &str, exit: Exit, what: &str, seen: &mut Seen) {
    match exit {
        Exit::Success { value } => {
            seen.add(format!("exit:success:{method}"));
            match method {
                methods::SERVER_PROBE => {
                    round_trip::<ProbeResult>(&value, what);
                }
                methods::DISPATCH_COMMAND => {
                    round_trip::<DispatchResult>(&value, what);
                }
                methods::LAUNCH_THREAD => {
                    let result: ThreadLaunchResult = round_trip(&value, what);
                    seen.projection(&result.projection);
                }
                _ => assert!(value.is_null(), "{what}: a stream ends with a null success"),
            }
        }
        Exit::Failure { cause } => {
            for reason in cause {
                match reason {
                    CauseReason::Fail { error } => {
                        let error: RpcError = round_trip(&error, what);
                        assert!(
                            !matches!(error, RpcError::Other(_)),
                            "{what}: untyped core error"
                        );
                        seen.add(format!("exit:fail:{}", error_tag(&error)));
                    }
                    CauseReason::Die { defect } => {
                        assert!(defect.is_string(), "{what}: request defects are strings");
                        seen.add("exit:die");
                    }
                    CauseReason::Interrupt { fiber_id } => {
                        assert!(
                            fiber_id.is_some(),
                            "{what}: live interrupts carry a fiber id"
                        );
                        seen.add("exit:interrupt");
                    }
                }
            }
        }
    }
}

fn error_tag(error: &RpcError) -> String {
    serde_json::to_value(error).unwrap()["_tag"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
fn every_fixture_frame_decodes_and_round_trips() {
    let mut seen = Seen::default();
    for name in FIXTURES {
        check_fixture(name, &mut seen);
    }
    let expected = [
        "sent:Request",
        "sent:Ack",
        "sent:Interrupt",
        "sent:Ping",
        "received:Chunk",
        "received:Exit",
        "received:Pong",
        "config:snapshot",
        "shell:snapshot",
        "shell:snapshot (enrichment)",
        "shell:synchronized",
        "shell:thread.updated",
        "thread:snapshot",
        "thread:synchronized",
        "thread:event",
        "event:message.updated",
        "event:turn-item.updated",
        "event:run.created",
        "event:run.updated",
        "event:runtime-request.updated",
        "event:thread.* (AppThread)",
        "item:user_message",
        "item:assistant_message",
        "item:reasoning",
        "item:approval_request",
        "item:user_input_request",
        "item:command_execution",
        "exit:success:orchestration.launchThread",
        "exit:success:orchestration.dispatchCommand",
        "exit:success:server.probe",
        "exit:fail:OrchestrationV2DispatchCommandError",
        "exit:fail:OrchestrationV2GetThreadProjectionError",
        "exit:die",
        "exit:interrupt",
    ];
    let missing: Vec<_> = expected
        .iter()
        .filter(|what| !seen.0.contains(**what))
        .collect();
    assert!(
        missing.is_empty(),
        "fixtures no longer cover {missing:?}; saw {:?}",
        seen.0
    );
}
