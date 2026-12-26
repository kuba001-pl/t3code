//! What a client gets while the server starts (`rejectRequestsUntilServing`): the port is taken
//! before the database is opened, whose upgrade can take minutes, and every request until then is
//! told to come again, and how far the upgrade is.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::lan::PrivateOnly;
use crate::persistence::migrations::Progress;

const HEAD_LIMIT: usize = 64 * 1024;
const HEAD_TIME: Duration = Duration::from_secs(10);

#[derive(Clone, Default)]
pub struct Upgrade(Arc<Mutex<Option<Progress>>>);

impl Upgrade {
    pub fn set(&self, progress: Option<Progress>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = progress;
    }

    fn get(&self) -> Option<Progress> {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The port of a server that does not serve yet.
pub struct Starting {
    stop: oneshot::Sender<()>,
    task: JoinHandle<TcpListener>,
}

impl Starting {
    pub fn on(listener: TcpListener, private_only: bool, upgrade: Upgrade) -> Self {
        let (stop, mut stopped) = oneshot::channel();
        let private = private_only.then(PrivateOnly::default);
        let task = tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    biased;
                    _ = &mut stopped => return listener,
                    accepted = listener.accept() => accepted,
                };
                let Ok((stream, _)) = accepted else {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                };
                if let Some(private) = &private {
                    private.check(&stream);
                }
                let upgrade = upgrade.clone();
                tokio::spawn(tokio::time::timeout(HEAD_TIME, async move {
                    let _ = refuse(stream, &upgrade).await;
                }));
            }
        });
        Self { stop, task }
    }

    /// The listener, for the real server.
    pub async fn finish(self) -> std::io::Result<TcpListener> {
        let _ = self.stop.send(());
        self.task.await.map_err(std::io::Error::other)
    }
}

async fn refuse(mut stream: TcpStream, upgrade: &Upgrade) -> std::io::Result<()> {
    let mut head = Vec::new();
    while !head.windows(4).any(|end| end == b"\r\n\r\n") && head.len() < HEAD_LIMIT {
        if stream.read_buf(&mut head).await? == 0 {
            return Ok(());
        }
    }
    let head = String::from_utf8_lossy(&head).to_lowercase();
    let mut fields = head.lines().filter_map(|line| line.split_once(':'));
    let is_page = fields
        .clone()
        .any(|(name, value)| name == "accept" && value.contains("text/html"));
    let answer = if fields.any(|(name, _)| name == "upgrade") {
        "HTTP/1.1 503 Service Unavailable\r\nRetry-After: 1\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
            .to_owned()
    } else {
        answer(is_page, upgrade.get())
    };
    stream.write_all(answer.as_bytes()).await?;
    stream.shutdown().await
}

fn answer(is_page: bool, progress: Option<Progress>) -> String {
    let (kind, body) = if is_page {
        let message = progress.map_or_else(
            || "Starting T3 Code…".to_owned(),
            |Progress { current, total }| format!("Upgrading database ({current} of {total})"),
        );
        let body = format!(
            r#"<!doctype html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><meta http-equiv="refresh" content="1"><title>Starting T3 Code</title><style>:root{{color-scheme:light dark}}body{{margin:0;min-height:100vh;display:grid;place-content:center;text-align:center;font:16px system-ui}}h1{{font-size:20px}}p{{opacity:.7}}</style></head><body><h1>{message}</h1><p>The app will open when startup finishes.</p></body></html>"#
        );
        ("text/html", body)
    } else {
        let migration = progress.map_or_else(
            || "null".to_owned(),
            |Progress { current, total }| format!(r#"{{"current":{current},"total":{total}}}"#),
        );
        let body = format!(r#"{{"status":"starting","migration":{migration}}}"#);
        ("application/json", body)
    };
    format!(
        "HTTP/1.1 503 Service Unavailable\r\nretry-after: 1\r\nconnection: close\r\ncache-control: no-store\r\ncontent-type: {kind}; charset=utf-8\r\ncontent-security-policy: default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'\r\nx-content-type-options: nosniff\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    )
}
