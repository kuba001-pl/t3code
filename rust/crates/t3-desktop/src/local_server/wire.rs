//! Lines of JSON between the app and the server it started, over the socket that is the server's
//! standard input: the server asks for updates of the app, which reports how they go.

use std::os::fd::OwnedFd;
use std::process::Stdio;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::UnixStream;
use tokio::sync::{broadcast, mpsc};

const REPORTS_KEPT: usize = 256;

/// The app's end, for whichever server runs.
pub struct Wire {
    pub requests: mpsc::UnboundedReceiver<Value>,
    pub reports: broadcast::Sender<String>,
}

/// The servers' end.
#[derive(Clone)]
pub struct Line {
    requests: mpsc::UnboundedSender<Value>,
    reports: broadcast::Sender<String>,
}

pub fn new() -> (Wire, Line) {
    let (asks, requests) = mpsc::unbounded_channel();
    let (reports, _) = broadcast::channel(REPORTS_KEPT);
    let line = Line {
        requests: asks,
        reports: reports.clone(),
    };
    (Wire { requests, reports }, line)
}

impl Line {
    /// The standard input of a server, which reads `hello` first.
    pub fn open(&self, hello: String) -> std::io::Result<Stdio> {
        let (own, servers) = std::os::unix::net::UnixStream::pair()?;
        own.set_nonblocking(true)?;
        let own = UnixStream::from_std(own)?;
        tokio::spawn(self.clone().carry(own, hello));
        Ok(Stdio::from(OwnedFd::from(servers)))
    }

    /// Ends with the server, which closes its end.
    async fn carry(self, socket: UnixStream, hello: String) {
        let mut reports = self.reports.subscribe();
        let (heard, mut said) = socket.into_split();
        let mut heard = BufReader::new(heard).lines();
        if said
            .write_all(format!("{hello}\n").as_bytes())
            .await
            .is_err()
        {
            return;
        }
        loop {
            tokio::select! {
                line = heard.next_line() => match line {
                    Ok(Some(line)) => {
                        if let Ok(request) = serde_json::from_str(&line) {
                            let _ = self.requests.send(request);
                        }
                    }
                    _ => return,
                },
                report = reports.recv() => {
                    if let Ok(report) = report
                        && said.write_all(format!("{report}\n").as_bytes()).await.is_err()
                    {
                        return;
                    }
                }
            }
        }
    }
}
