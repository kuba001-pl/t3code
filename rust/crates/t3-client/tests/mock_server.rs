//! The client against an in-process WebSocket server that scripts the TS server's side.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use t3_client::t3_protocol::commands::Command;
use t3_client::t3_protocol::errors::RpcError;
use t3_client::t3_protocol::frame_parts::split_frame;
use t3_client::t3_protocol::shell::ShellStreamItem;
use t3_client::{
    CallError, Client, ConnectOptions, ConnectionStatus, FailureCause, FailureReason, Route,
    StreamEvent,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use url::Url;

const WAIT: Duration = Duration::from_secs(5);

struct MockServer {
    url: Url,
    connections: mpsc::UnboundedReceiver<MockConnection>,
}

struct MockConnection {
    socket: WebSocketStream<TcpStream>,
    uri: String,
    authorization: Option<String>,
}

impl MockServer {
    async fn start() -> Self {
        Self::start_with(None).await
    }

    /// `reject` answers every upgrade with that status and JSON body.
    async fn start_with(reject: Option<(u16, Value)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        Self::serve(listener, reject)
    }

    /// Descriptor requests answer as environment `env`.
    fn serve(listener: TcpListener, reject: Option<(u16, Value)>) -> Self {
        let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let (tx, connections) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut start = [0; 16];
                if stream
                    .peek(&mut start)
                    .await
                    .is_ok_and(|_| start.starts_with(b"GET /.well-known"))
                {
                    let body =
                        json!({"environmentId":"env","label":"Studio","serverVersion":"1.0.0",
                        "platform":{"os":"linux","arch":"x64"},"orchestrationProtocolVersion":2,
                        "capabilities":{}})
                        .to_string();
                    let _ = stream.read(&mut [0; 2048]).await;
                    let head = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all((head + &body).as_bytes()).await;
                    continue;
                }
                let seen = Arc::new(Mutex::new((String::new(), None)));
                let record = seen.clone();
                let reject = reject.clone();
                let callback = move |request: &Request, response: Response| {
                    *record.lock().unwrap() = (
                        request.uri().to_string(),
                        request
                            .headers()
                            .get("authorization")
                            .map(|v| v.to_str().unwrap().to_owned()),
                    );
                    match reject {
                        Some((status, body)) => {
                            let mut error = ErrorResponse::new(Some(body.to_string()));
                            *error.status_mut() = status.try_into().unwrap();
                            Err(error)
                        }
                        None => Ok(response),
                    }
                };
                let Ok(socket) = tokio_tungstenite::accept_hdr_async(stream, callback).await else {
                    continue;
                };
                let (uri, authorization) = seen.lock().unwrap().clone();
                let _ = tx.send(MockConnection {
                    socket,
                    uri,
                    authorization,
                });
            }
        });
        Self { url, connections }
    }

    fn options(&self) -> ConnectOptions {
        ConnectOptions::new(self.url.clone(), Some("secret-token".into()))
    }

    async fn accept(&mut self) -> MockConnection {
        timeout(WAIT, self.connections.recv())
            .await
            .expect("client connects")
            .unwrap()
    }
}

impl MockConnection {
    /// The next client message; `None` once the client closed the socket.
    async fn recv(&mut self) -> Option<Value> {
        loop {
            match timeout(WAIT, self.socket.next())
                .await
                .expect("client message")
            {
                Some(Ok(Message::Text(text))) => return Some(serde_json::from_str(&text).unwrap()),
                Some(Ok(Message::Close(_)) | Err(_)) | None => return None,
                Some(Ok(_)) => {}
            }
        }
    }

    async fn expect(&mut self) -> Value {
        self.recv().await.expect("socket open")
    }

    async fn send(&mut self, message: Value) {
        self.send_text(message.to_string()).await;
    }

    async fn send_text(&mut self, text: String) {
        self.socket.send(Message::text(text)).await.unwrap();
    }
}

fn exit_success(id: &Value, value: Value) -> Value {
    json!({"_tag":"Exit","requestId":id,"exit":{"_tag":"Success","value":value}})
}

fn exit_cause(id: &Value, cause: Value) -> Value {
    json!({"_tag":"Exit","requestId":id,"exit":{"_tag":"Failure","cause":[cause]}})
}

fn shell_snapshot() -> Value {
    json!({"kind":"snapshot","snapshot":{"schemaVersion":2,"snapshotSequence":41,
        "threads":[],"archivedThreads":[],"projects":[{"id":"p1","title":"demo",
        "workspaceRoot":"/tmp/demo","defaultModelSelection":null,"scripts":[],
        "createdAt":"2026-12-12T10:00:00.000Z","updatedAt":"2026-12-12T10:00:00.000Z",
        "notes":"x".repeat(60_000)}]}})
}

#[tokio::test]
async fn connects_with_the_protocol_query_and_bearer_token() {
    let mut server = MockServer::start().await;
    let _client = Client::connect(server.options()).await.unwrap();
    let connection = server.accept().await;
    assert!(connection.uri.starts_with("/ws?"), "{}", connection.uri);
    assert!(connection.uri.contains("orchestrationProtocol=2"));
    assert!(connection.uri.contains("frameParts=1"));
    assert!(!connection.uri.contains("ackWindow"));
    assert_eq!(
        connection.authorization.as_deref(),
        Some("Bearer secret-token")
    );
}

#[tokio::test]
async fn rejected_upgrades_surface_the_error_body() {
    let body = json!({"_tag":"EnvironmentAuthInvalidError","code":"auth_invalid",
        "reason":"invalid_credential","credentialFailureReason":"session_revoked","traceId":"t"});
    let server = MockServer::start_with(Some((401, body))).await;
    let error = Client::connect(server.options())
        .await
        .err()
        .expect("rejected");
    assert_eq!(error.http_status, Some(401));
    assert_eq!(error.reason, FailureReason::Authentication);
    assert_eq!(error.cause, Some(FailureCause::SessionRevoked));
}

#[tokio::test]
async fn unary_calls_resolve_successes_failures_and_defects() {
    let mut server = MockServer::start().await;
    let client = Client::connect(server.options()).await.unwrap();
    let mut connection = server.accept().await;

    let probe = tokio::spawn({
        let client = client.clone();
        async move { client.probe().await }
    });
    let request = connection.expect().await;
    assert_eq!(request["_tag"], "Request");
    assert_eq!(request["tag"], "server.probe");
    assert_eq!(request["headers"], json!([]));
    assert!(request["id"].is_u64(), "ids are numbers");
    connection
        .send(exit_success(
            &request["id"],
            json!({"serverTime":"2026-12-12T10:00:00.000Z"}),
        ))
        .await;
    let result = probe.await.unwrap().unwrap();
    assert_eq!(
        result.server_time.as_deref(),
        Some("2026-12-12T10:00:00.000Z")
    );

    let dispatch = tokio::spawn({
        let client = client.clone();
        async move {
            client
                .dispatch(&Command::ThreadArchive {
                    command_id: "c1".into(),
                    thread_id: "missing".into(),
                })
                .await
        }
    });
    let request = connection.expect().await;
    assert_eq!(request["payload"]["type"], "thread.archive");
    connection
        .send(exit_cause(
            &request["id"],
            json!({"_tag":"Fail","error":{
            "_tag":"OrchestrationV2DispatchCommandError","commandId":"c1",
            "commandType":"thread.archive","message":"No orchestration projection exists"}}),
        ))
        .await;
    let error = dispatch.await.unwrap().unwrap_err();
    assert!(
        matches!(&error, CallError::Failed(e) if matches!(**e, RpcError::OrchestrationV2DispatchCommandError { .. })),
        "{error:?}"
    );

    let unknown = tokio::spawn({
        let client = client.clone();
        async move { client.call::<Value>("server.nope", json!({})).await }
    });
    let request = connection.expect().await;
    connection
        .send(exit_cause(
            &request["id"],
            json!({"_tag":"Die","defect":"Unknown request tag: server.nope"}),
        ))
        .await;
    let error = unknown.await.unwrap().unwrap_err();
    assert!(
        matches!(error, CallError::Defect(Value::String(_))),
        "{error:?}"
    );
}

#[tokio::test]
async fn stream_chunks_are_acked_and_split_frames_joined() {
    let mut server = MockServer::start().await;
    let client = Client::connect(server.options()).await.unwrap();
    let mut connection = server.accept().await;

    let mut shell = client.subscribe_shell().unwrap();
    let request = connection.expect().await;
    assert_eq!(request["tag"], "orchestration.subscribeShell");
    assert_eq!(request["payload"], json!({"requestCompletionMarker": true}));
    let id = request["id"].clone();

    let chunk =
        json!({"_tag":"Chunk","requestId":id,"values":[shell_snapshot(),{"kind":"synchronized"}]});
    let parts = split_frame(&chunk.to_string(), 16 * 1024);
    assert!(parts.len() > 2, "the chunk is split");
    for part in parts {
        connection.send_text(part).await;
    }
    // Backpressure: the ack goes out only once the consumer takes the chunk.
    let Some(Ok(StreamEvent::Item(ShellStreamItem::Snapshot { snapshot, .. }))) =
        shell.next().await
    else {
        panic!("snapshot expected")
    };
    assert_eq!(
        connection.expect().await,
        json!({"_tag":"Ack","requestId":id})
    );
    assert_eq!(snapshot.snapshot_sequence, 41);
    assert_eq!(
        snapshot.projects[0].extra["notes"].as_str().unwrap().len(),
        60_000
    );
    assert!(matches!(
        shell.next().await,
        Some(Ok(StreamEvent::Item(ShellStreamItem::Synchronized { .. })))
    ));

    connection
        .send(json!({"_tag":"Chunk","requestId":id,"values":[{"kind":"cursor","sequence":42}]}))
        .await;
    let cursor = shell.next().await;
    assert_eq!(
        connection.expect().await,
        json!({"_tag":"Ack","requestId":id})
    );
    assert!(matches!(
        cursor,
        Some(Ok(StreamEvent::Item(ShellStreamItem::Cursor {
            sequence: 42
        })))
    ));
}

#[tokio::test]
async fn dropping_a_subscription_interrupts_it() {
    let mut server = MockServer::start().await;
    let client = Client::connect(server.options()).await.unwrap();
    let mut connection = server.accept().await;

    let thread = client.subscribe_thread("t1").unwrap();
    let request = connection.expect().await;
    assert_eq!(
        request["payload"],
        json!({"threadId":"t1","requestCompletionMarker":true})
    );
    drop(thread);
    assert_eq!(
        connection.expect().await,
        json!({"_tag":"Interrupt","requestId":request["id"]})
    );
}

#[tokio::test]
async fn defects_fail_every_pending_request() {
    let mut server = MockServer::start().await;
    let client = Client::connect(server.options()).await.unwrap();
    let mut connection = server.accept().await;

    let mut shell = client.subscribe_shell().unwrap();
    connection.expect().await;
    let probe = tokio::spawn({
        let client = client.clone();
        async move { client.probe().await }
    });
    connection.expect().await;
    connection
        .send(
            json!({"_tag":"Defect","defect":{"name":"Error","message":"Invalid request id: true"}}),
        )
        .await;
    assert!(matches!(probe.await.unwrap(), Err(CallError::Defect(_))));
    assert!(matches!(
        shell.next().await,
        Some(Err(CallError::Defect(_)))
    ));
    assert!(shell.next().await.is_none());
}

#[tokio::test]
async fn pings_when_idle_and_drops_a_silent_socket() {
    let mut server = MockServer::start().await;
    let mut options = server.options();
    options.ping_idle = Duration::from_millis(100);
    options.ping_timeout = Duration::from_millis(400);
    options.reconnect = false;
    let client = Client::connect(options).await.unwrap();
    let mut connection = server.accept().await;

    assert_eq!(connection.expect().await, json!({"_tag":"Ping"}));
    connection.send(json!({"_tag":"Pong"})).await;
    assert_eq!(
        connection.expect().await,
        json!({"_tag":"Ping"}),
        "pings again after idling"
    );

    let probe = tokio::spawn({
        let client = client.clone();
        async move { client.probe().await }
    });
    // Stay silent: the client gives up and closes the socket.
    loop {
        match connection.recv().await {
            None => break,
            Some(message) => assert!(
                message["_tag"] == "Ping" || message["_tag"] == "Request",
                "{message}"
            ),
        }
    }
    assert!(matches!(probe.await.unwrap(), Err(CallError::Disconnected)));
}

#[tokio::test]
async fn reconnects_and_resubscribes_open_streams() {
    let mut server = MockServer::start().await;
    let client = Client::connect(server.options()).await.unwrap();
    let mut first = server.accept().await;

    let mut thread = client.subscribe_thread("t1").unwrap();
    let request = first.expect().await;
    let probe = tokio::spawn({
        let client = client.clone();
        async move { client.probe().await }
    });
    first.expect().await;
    drop(first);

    assert!(
        matches!(probe.await.unwrap(), Err(CallError::Disconnected)),
        "in-flight calls fail on socket loss"
    );
    let mut second = server.accept().await;
    let resubscribe = second.expect().await;
    assert_eq!(resubscribe["tag"], request["tag"]);
    assert_eq!(resubscribe["payload"], request["payload"]);
    assert!(matches!(
        thread.next().await,
        Some(Ok(StreamEvent::Resubscribed))
    ));

    second
        .send(json!({"_tag":"Chunk","requestId":resubscribe["id"],"values":[{"kind":"synchronized"}]}))
        .await;
    assert!(matches!(
        thread.next().await,
        Some(Ok(StreamEvent::Item(_)))
    ));
    assert_eq!(second.expect().await["_tag"], "Ack");
}

/// A server ends the stream of a subscriber that fell behind, and the socket stays.
#[tokio::test]
async fn a_subscription_its_server_ended_starts_over() {
    let mut server = MockServer::start().await;
    let client = Client::connect(server.options()).await.unwrap();
    let mut socket = server.accept().await;

    let mut thread = client.subscribe_thread("t1").unwrap();
    let request = socket.expect().await;
    socket.send(exit_success(&request["id"], Value::Null)).await;
    assert!(matches!(
        thread.next().await,
        Some(Ok(StreamEvent::Resubscribed))
    ));
    let again = socket.expect().await;
    assert_eq!(again["tag"], request["tag"]);
    assert_ne!(again["id"], request["id"]);

    // Attaching ends with its terminal.
    let mut terminal = client
        .stream::<Value>("terminal.attach", json!({}))
        .unwrap();
    let request = socket.expect().await;
    socket.send(exit_success(&request["id"], Value::Null)).await;
    assert!(terminal.next().await.is_none());
}

#[tokio::test]
async fn a_lost_socket_never_repeats_a_streamed_command() {
    let mut server = MockServer::start().await;
    let client = Client::connect(server.options()).await.unwrap();
    let mut first = server.accept().await;

    let mut run = client
        .stream_once::<Value>("git.runStackedAction", json!({"action": "commit"}))
        .unwrap();
    first.expect().await;
    drop(first);
    assert!(matches!(
        run.next().await,
        Some(Err(CallError::Disconnected))
    ));

    let mut second = server.accept().await;
    let _probe = tokio::spawn(async move { client.probe().await });
    assert_eq!(second.expect().await["tag"], "server.probe");
}

/// Waits until the status matches, so no test depends on how fast an attempt runs.
async fn wait_for(
    client: &Client,
    matches: impl Fn(&ConnectionStatus) -> bool,
) -> ConnectionStatus {
    let mut status = client.status();
    timeout(WAIT, status.wait_for(|status| matches(status)))
        .await
        .expect("status")
        .unwrap()
        .clone()
}

#[tokio::test]
async fn a_client_started_before_its_server_connects_on_retry() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let mut options = ConnectOptions::new(
        Url::parse(&format!("http://{address}")).unwrap(),
        Some("secret-token".into()),
    );
    options.environment_id = Some("env".into());
    let client = Client::start(options);
    let _shell = client.subscribe_shell().unwrap();
    let down = wait_for(&client, |status| {
        matches!(
            status,
            ConnectionStatus::Reconnecting {
                failure: Some(_),
                ..
            }
        )
    })
    .await;
    let ConnectionStatus::Reconnecting { failure, .. } = down else {
        unreachable!()
    };
    assert_eq!(failure.unwrap().reason, FailureReason::Network);

    let mut server = MockServer::serve(TcpListener::bind(address).await.unwrap(), None);
    client.retry();
    let mut connection = server.accept().await;
    assert_eq!(
        connection.expect().await["tag"],
        "orchestration.subscribeShell"
    );
    wait_for(&client, |status| {
        matches!(status, ConnectionStatus::Connected { .. })
    })
    .await;
}

#[tokio::test]
async fn an_address_held_by_another_machine_never_sees_the_token() {
    let mut other = MockServer::start().await;
    let mut options = other.options();
    options.environment_id = Some("mine".into());
    let client = Client::start(options);
    let ConnectionStatus::Blocked(error) = wait_for(&client, |status| {
        matches!(status, ConnectionStatus::Blocked(_))
    })
    .await
    else {
        unreachable!()
    };
    assert_eq!(error.reason, FailureReason::Configuration);
    assert!(
        other.connections.try_recv().is_err(),
        "no socket was opened"
    );

    // The address that does answer as the environment is used once it is added.
    let mine = Route {
        base_url: other.url.clone(),
        token: Some("t".into()),
    };
    client.set_routes(vec![mine], Some("env".into()));
    client.retry();
    assert_eq!(
        other.accept().await.authorization.as_deref(),
        Some("Bearer t")
    );
}

#[tokio::test]
async fn a_dead_route_falls_through_to_the_next() {
    let dead = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut server = MockServer::start().await;
    let mut options = server.options();
    let live = options.routes.remove(0);
    // Accepts TCP and never answers, like a sleeping machine behind a proxy.
    let silent = Url::parse(&format!("http://{}", dead.local_addr().unwrap())).unwrap();
    options.routes = vec![
        Route {
            base_url: silent,
            token: Some("other".into()),
        },
        live,
    ];
    options.environment_id = Some("env".into());
    let client = Client::start(options);
    assert_eq!(
        server.accept().await.authorization.as_deref(),
        Some("Bearer secret-token")
    );
    let connected = wait_for(&client, |status| {
        matches!(status, ConnectionStatus::Connected { .. })
    });
    assert_eq!(
        connected.await,
        ConnectionStatus::Connected {
            route: server.url.clone(),
            refused: Vec::new()
        }
    );
}
