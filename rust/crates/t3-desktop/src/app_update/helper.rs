//! This app's own `t3` finds, checks, unpacks and starts releases (`cli/app_release.rs`). It says
//! one line of JSON per step.

use std::process::Stdio;

use serde::Deserialize;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, BufReader};
use tokio::sync::mpsc;

use super::notes::RawNote;
use crate::cli_command::CommandState;
use crate::local_server::{self, Home};

pub const COMMAND: &str = "__app-release";

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Line {
    #[serde(rename_all = "camelCase")]
    Supported {
        /// Why this machine gets no nightly releases.
        nightly_blocked: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    Found {
        version: String,
        release_date: Option<String>,
        notes: Vec<RawNote>,
    },
    UpToDate,
    Progress {
        percent: f64,
    },
    Installed {
        version: String,
    },
    Command {
        state: CommandState,
    },
    Failed {
        message: String,
    },
}

/// Asks this app's own `t3`; the lines end after one that is an answer.
pub fn ask(step: &str, home: &Home, args: &[&str]) -> mpsc::UnboundedReceiver<Line> {
    let mut command = tokio::process::Command::new(local_server::program());
    command
        .args([COMMAND, step])
        .arg(&home.base)
        .args(args)
        // Closed when this app ends, which ends the updater too.
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let (lines, receiver) = mpsc::unbounded_channel();
    drop(crate::bridge::spawn(async move {
        let failed = |message: String| Line::Failed { message };
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                let _ = lines.send(failed(error.to_string()));
                return;
            }
        };
        let (Some(out), Some(mut errors)) = (child.stdout.take(), child.stderr.take()) else {
            return;
        };
        let mut out = BufReader::new(out).lines();
        let read = async {
            while let Ok(Some(line)) = out.next_line().await {
                let Ok(line) = serde_json::from_str::<Line>(&line) else {
                    continue;
                };
                let is_answer = !matches!(line, Line::Progress { .. });
                if lines.send(line).is_err() || is_answer {
                    return true;
                }
            }
            false
        };
        let mut said = String::new();
        let (answered, _) = tokio::join!(read, errors.read_to_string(&mut said));
        if !answered {
            let _ = lines.send(failed(said.trim().to_owned()));
        }
    }));
    receiver
}
