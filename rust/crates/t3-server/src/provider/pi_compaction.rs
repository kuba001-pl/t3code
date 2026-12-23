//! Pi's side of background compaction (`PiAdapter.prepareCompaction`): a copy of the session is
//! compacted while its turn keeps working and handed to T3's extension in the live Pi, which uses
//! it the next time Pi compacts.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use base64::Engine as _;
use serde_json::{Value, json};
use tokio::sync::oneshot;

use super::background_compaction::{Failure, enabled};
use super::pi::{PiSession, REQUEST_TIMEOUT, resolve};
use super::{Providers, lock};
use crate::orchestration::str_field;

pub(super) const POINT_STATUS: &str = "t3-compaction-point";
const POINT_COMMAND: &str = "t3-compaction-point";
const PREPARED_COMMAND: &str = "t3-prepared-compaction";
/// `PI_BACKGROUND_COMPACTION_TIMEOUT_MS`.
const COMPACT_TIMEOUT: Duration = Duration::from_secs(20 * 60);

/// What a live Pi reports and holds for background compaction.
#[derive(Default)]
pub(super) struct Bridge {
    /// The model Pi runs and the context size at which it compacts.
    point: Mutex<Option<(String, i64)>>,
    reporting: AtomicBool,
    /// The extension may hold a prepared compaction.
    installed: AtomicBool,
    compacting: AtomicBool,
    compactions: AtomicU64,
    /// Models a Pi without extensions cannot load.
    unsupported: Mutex<HashSet<String>>,
    /// Hand-offs and clears reach the extension in the order decided here.
    hand_off: tokio::sync::Mutex<()>,
}

impl Bridge {
    pub(super) fn compaction_started(&self) {
        self.compacting.store(true, Ordering::SeqCst);
        self.compactions.fetch_add(1, Ordering::SeqCst);
    }

    /// `true` when the extension may still hold a compaction to clear.
    pub(super) fn compaction_ended(&self) -> bool {
        self.compacting.store(false, Ordering::SeqCst);
        self.installed.load(Ordering::SeqCst)
    }

    pub(super) fn point_reported(&self, status: &Value) {
        let point = status["statusText"]
            .as_str()
            .and_then(|text| serde_json::from_str::<Value>(text).ok())
            .unwrap_or_default();
        if point["cleared"] == true {
            self.installed.store(false, Ordering::SeqCst);
        }
        *lock(&self.point) = str_field(&point, "model")
            .map(str::to_owned)
            .zip(point["tokens"].as_i64().filter(|tokens| *tokens > 0));
    }

    pub(super) fn forget_point(&self) {
        lock(&self.point).take();
    }

    /// `isInstalled`.
    pub(super) fn is_installed(&self) -> bool {
        self.installed.load(Ordering::SeqCst)
    }

    /// `compactionThreshold`.
    pub(super) fn threshold(&self) -> Option<i64> {
        let (model, tokens) = lock(&self.point).clone()?;
        (!lock(&self.unsupported).contains(&model)).then_some(tokens)
    }
}

fn model_key(state: &Value) -> Option<(String, String)> {
    let part = |key: &str| str_field(&state["model"], key).map(str::to_owned);
    part("provider").zip(part("id"))
}

impl PiSession {
    fn holds(&self, file: &str) -> bool {
        !self.gone.load(Ordering::SeqCst) && *lock(&self.native_thread_id) == file
    }

    /// `handPreparedCompaction`; `None` clears what the extension holds.
    async fn hand_compaction(&self, prepared: Option<(&Value, u64)>) -> Result<(), String> {
        let bridge = &self.compaction;
        let _order = bridge.hand_off.lock().await;
        let mut message = format!("/{PREPARED_COMMAND}");
        if let Some((payload, compactions_at_copy)) = prepared {
            if bridge.compacting.load(Ordering::SeqCst)
                || bridge.compactions.load(Ordering::SeqCst) != compactions_at_copy
            {
                return Err("Pi compacted by itself since the copy was taken".into());
            }
            bridge.installed.store(true, Ordering::SeqCst);
            message.push(' ');
            message
                .push_str(&base64::engine::general_purpose::STANDARD.encode(payload.to_string()));
        }
        let result = self
            .request(
                json!({"type": "prompt", "message": message}),
                REQUEST_TIMEOUT,
            )
            .await?;
        if str_field(&result, "disposition").is_some_and(|taken| taken != "handled") {
            return Err("T3 Code's Pi extension did not take the prepared compaction".into());
        }
        if prepared.is_none() {
            bridge.installed.store(false, Ordering::SeqCst);
        }
        Ok(())
    }

    /// `clearPreparedCompaction`.
    pub(super) async fn clear_compaction(&self) {
        let bridge = &self.compaction;
        if !self.gone.load(Ordering::SeqCst)
            && !bridge.compacting.load(Ordering::SeqCst)
            && bridge.installed.load(Ordering::SeqCst)
        {
            let _ = self.hand_compaction(None).await;
        }
    }

    /// `syncBackgroundCompaction`, before every turn. Without it Pi compacts as before.
    pub(super) async fn sync_compaction(&self, providers: &Providers, continuation: bool) {
        let bridge = &self.compaction;
        let ask = |message: String| {
            self.request(
                json!({"type": "prompt", "message": message}),
                REQUEST_TIMEOUT,
            )
        };
        if enabled(providers) {
            // Every turn: the setting can be turned on, or the extension reloaded, mid-session.
            if !continuation && ask(format!("/{POINT_COMMAND}")).await.is_ok() {
                bridge.reporting.store(true, Ordering::SeqCst);
            }
            return;
        }
        self.clear_compaction().await;
        if bridge.reporting.load(Ordering::SeqCst)
            && ask(format!("/{POINT_COMMAND} off")).await.is_ok()
        {
            bridge.reporting.store(false, Ordering::SeqCst);
        }
    }

    /// `prepareCompaction`; ends early when `dropped` resolves or the session closes.
    pub(super) async fn prepare_compaction(
        &self,
        providers: &Providers,
        file: &str,
        mut dropped: oneshot::Receiver<()>,
    ) -> Result<(), Failure> {
        let mut handed = false;
        let mut ended = self.ended.subscribe();
        let prepared = tokio::select! {
            result = self.compact_copy(providers, file, &mut handed) => result.map_err(Failure::Failed),
            _ = &mut dropped => Err(Failure::Dropped),
            _ = ended.wait_for(|ended| *ended) => Err(Failure::Dropped),
        };
        // A summary the live Pi may hold must not outlive a prepare that did not return it.
        if prepared.is_err() && handed {
            self.clear_compaction().await;
        }
        prepared
    }

    async fn compact_copy(
        &self,
        providers: &Providers,
        file: &str,
        handed: &mut bool,
    ) -> Result<(), String> {
        if !self.holds(file) {
            return Err("Pi is not running this session, so it cannot compact a copy of it".into());
        }
        let bridge = &self.compaction;
        let open = |state: &Value| {
            str_field(state, "sessionFile").map(|open| resolve(&self.cwd, open))
                == Some(file.into())
        };
        let live = self
            .request(json!({"type": "get_state"}), REQUEST_TIMEOUT)
            .await?;
        if !open(&live) {
            return Err("Pi moved to another session file".into());
        }
        let (provider, model_id) = model_key(&live).ok_or("Pi has no model to compact with")?;
        let model = format!("{provider}/{model_id}");
        if lock(&bridge.unsupported).contains(&model) {
            return Err(format!("Pi cannot load {model} without extensions"));
        }
        let compactions_at_copy = bridge.compactions.load(Ordering::SeqCst);
        let unreadable =
            |error: std::io::Error| format!("Pi could not compact a copy of the session: {error}");
        let dir = tempfile::Builder::new()
            .prefix("t3-pi-compaction-")
            .tempdir()
            .map_err(unreadable)?;
        let snapshot = dir.path().join("snapshot.jsonl");
        let leaf_id = cut_snapshot(file, &snapshot).await.map_err(unreadable)?;
        let leaf_id = leaf_id.ok_or("Pi's session has nothing to compact")?;
        let copy = super::pi_history::short_lived(
            providers,
            &self.instance_id,
            &self.cwd,
            &[
                "--session-dir",
                &dir.path().display().to_string(),
                "--fork",
                &snapshot.display().to_string(),
            ],
        )?;
        let compacted = async {
            copy.request(
                json!({"type": "set_model", "provider": provider, "modelId": model_id}),
                REQUEST_TIMEOUT,
            )
            .await
            .inspect_err(|_| {
                lock(&bridge.unsupported).insert(model.clone());
            })?;
            if let Some(level) = str_field(&live, "thinkingLevel") {
                copy.request(
                    json!({"type": "set_thinking_level", "level": level}),
                    REQUEST_TIMEOUT,
                )
                .await?;
            }
            copy.request(json!({"type": "compact"}), COMPACT_TIMEOUT)
                .await
        };
        // Dropping the client on the way out kills the copy's process group.
        let compacted = compacted.await;
        copy.terminate().await;
        let compacted = compacted?;
        let tokens = |key: &str| compacted[key].as_i64().filter(|count| *count >= 0);
        let (Some(summary), Some(first_kept), Some(before), Some(after)) = (
            str_field(&compacted, "summary"),
            str_field(&compacted, "firstKeptEntryId"),
            tokens("tokensBefore"),
            tokens("estimatedTokensAfter"),
        ) else {
            return Err("Pi did not compact the copy".into());
        };
        if !enabled(providers) {
            return Err("Background compaction turned off".into());
        }
        // The copy took minutes; a summary for another file or model must not reach Pi.
        let now = self
            .request(json!({"type": "get_state"}), REQUEST_TIMEOUT)
            .await?;
        if !open(&now) || model_key(&now) != Some((provider.clone(), model_id.clone())) {
            return Err("Pi changed session or model while the copy compacted".into());
        }
        let mut payload = json!({
            // The extension compares against Pi's own, possibly cwd-relative, session path.
            "sessionFile": str_field(&now, "sessionFile").unwrap_or(file),
            "model": model,
            "leafId": leaf_id,
            "summary": summary,
            "firstKeptEntryId": first_kept,
            "tokensBefore": before,
            "estimatedTokensAfter": after,
        });
        for key in ["usage", "details"] {
            if let Some(value) = compacted.get(key) {
                payload[key] = value.clone();
            }
        }
        *handed = true;
        self.hand_compaction(Some((&payload, compactions_at_copy)))
            .await
    }
}

/// Copies the complete lines of a session, since Pi repairs a torn last line by appending to the
/// file it reads. Returns the id of the last entry.
async fn cut_snapshot(file: &str, snapshot: &Path) -> std::io::Result<Option<String>> {
    let mut bytes = tokio::fs::read(file).await?;
    let Some(end) = bytes.iter().rposition(|byte| *byte == b'\n') else {
        return Ok(None);
    };
    let from = bytes[..end]
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |at| at + 1);
    let leaf = serde_json::from_slice::<Value>(&bytes[from..end])
        .ok()
        .and_then(|line| super::pi_history::entry_id(&line));
    if leaf.is_some() {
        bytes.truncate(end + 1);
        tokio::fs::write(snapshot, bytes).await?;
    }
    Ok(leaf)
}
