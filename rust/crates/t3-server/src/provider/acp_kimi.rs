//! Whether a Kimi Code turn failed (`kimiAcp.ts`): Kimi (2.5.3, 2.6.1) answers a failed turn with
//! `end_turn` and no error, and only its main agent's `wire.jsonl` has the real outcome.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use super::muse_adapter::failure;

/// Kimi writes the outcome right after it answers the prompt.
const POLLS: usize = 40;
const POLL: Duration = Duration::from_millis(50);

/// The session's log as it is before the prompt.
pub(super) struct Watch {
    sessions: PathBuf,
    session_id: String,
    wire: Option<(PathBuf, u64)>,
}

fn find(sessions: &Path, session_id: &str) -> Option<PathBuf> {
    let workspaces = std::fs::read_dir(sessions).ok()?;
    let wire = |workspace: std::fs::DirEntry| {
        let agent = workspace.path().join(session_id).join("agents/main");
        agent.join("wire.jsonl")
    };
    workspaces.flatten().map(wire).find(|wire| wire.exists())
}

impl Watch {
    pub fn start(home: Option<String>, session_id: &str) -> Option<Self> {
        let is_word = |byte: u8| byte.is_ascii_alphanumeric() || b"_-".contains(&byte);
        if session_id.is_empty() || !session_id.bytes().all(is_word) {
            return None;
        }
        let home = home.filter(|home| !home.is_empty()).map(PathBuf::from);
        let home = home.or_else(|| {
            let user = std::env::var_os("HOME")?;
            Some(Path::new(&user).join(".kimi-code"))
        })?;
        let sessions = home.join("sessions");
        let wire = find(&sessions, session_id).map(|wire| {
            let size = std::fs::metadata(&wire).map_or(0, |info| info.len());
            (wire, size)
        });
        Some(Self {
            sessions,
            session_id: session_id.to_owned(),
            wire,
        })
    }

    /// The failure this prompt's turn ended with.
    pub async fn failure(self) -> Option<Value> {
        // A new session's log can first appear with its first prompt.
        let (wire, mut offset) = match self.wire {
            Some(wire) => wire,
            None => (find(&self.sessions, &self.session_id)?, 0),
        };
        for poll in 0..=POLLS {
            if poll > 0 {
                tokio::time::sleep(POLL).await;
            }
            if let Some(ended) = read_ended(&wire, &mut offset).ok()? {
                return describe(&ended);
            }
        }
        eprintln!("provider: Kimi's session log has no outcome for this turn");
        None
    }
}

/// The last outcome in the whole lines added since `offset`, which moves past them.
fn read_ended(wire: &Path, offset: &mut u64) -> std::io::Result<Option<Value>> {
    let mut file = std::fs::File::open(wire)?;
    file.seek(SeekFrom::Start(*offset))?;
    let mut added = Vec::new();
    file.read_to_end(&mut added)?;
    let whole = added.iter().rposition(|byte| *byte == b'\n');
    let whole = whole.map_or(0, |last| last + 1);
    *offset += whole as u64;
    let ended = added[..whole].split(|byte| *byte == b'\n').rev();
    Ok(ended
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .find(|record| {
            record["type"] == "turn.ended"
                && record["agentId"] == "main"
                && record["reason"].is_string()
        }))
}

fn describe(ended: &Value) -> Option<Value> {
    if ended["reason"] != "failed" {
        return None;
    }
    let error = &ended["error"];
    let code = error["code"].as_str();
    let class = match code {
        Some("provider.rate_limit") => "usage_limit",
        Some("provider.connection_error") => "transport_error",
        _ => "provider_error",
    };
    let message = error["message"].as_str();
    let message = message.unwrap_or("Kimi stopped this turn because of an error.");
    Some(failure(message, class, error["retryable"].as_bool(), code))
}
