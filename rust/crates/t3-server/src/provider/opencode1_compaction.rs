//! OpenCode 1.x's side of background compaction (`adapter.ts`'s `prepareCompaction` and
//! `applyPreparedCompaction`): OpenCode summarizes a fork beside the busy session, and the next
//! turn moves there with what happened since as one message.

use std::sync::Mutex;
use std::time::Duration;

use reqwest::Method;
use serde_json::{Value, json};
use tokio::sync::oneshot;

use super::background_compaction::{Failure, Prepared, Source, enabled};
use super::lock;
use super::opencode1::{Session, session_path};
use super::opencode1_server::{self as server, CallError};
use super::opencode1_state as state;

/// OpenCode 1.x's own constants: session/overflow.ts `COMPACTION_BUFFER` and
/// provider/transform.ts `OUTPUT_TOKEN_MAX`.
const COMPACTION_BUFFER: i64 = 20_000;
const OUTPUT_TOKEN_MAX: i64 = 32_000;
const REQUEST: Duration = Duration::from_secs(10);
/// `OPENCODE_BACKGROUND_COMPACTION_TIMEOUT`: one still running after this is stuck.
const COMPACT_TIMEOUT: Duration = Duration::from_secs(20 * 60);

/// The catalog's `limit` of a model.
#[derive(Clone)]
pub(super) struct Limit {
    context: i64,
    input: i64,
    output: i64,
}

impl Limit {
    pub(super) fn of(entry: &Value) -> Option<Self> {
        let limit = entry.get("limit")?;
        let count = |key: &str| limit[key].as_i64().unwrap_or(0);
        Some(Self {
            context: count("context"),
            input: count("input"),
            output: count("output"),
        })
    }
}

/// `openCodeAutoCompactThreshold`: where OpenCode starts compacting on its own (its
/// session/overflow.ts), or `None` when it never does.
fn auto_compact_threshold(limit: &Limit, compaction: &Value, output_max: i64) -> Option<i64> {
    if limit.context == 0 || compaction["auto"] == false {
        return None;
    }
    let max_output = match limit.output.min(output_max) {
        0 => output_max,
        output => output,
    };
    let usable = if limit.input == 0 {
        limit.context - max_output
    } else {
        let reserved = compaction["reserved"].as_i64();
        limit.input - reserved.unwrap_or(COMPACTION_BUFFER.min(max_output))
    };
    (usable > 0).then_some(usable)
}

/// `outputTokenMax`: a server T3 did not start may run with another cap; OpenCode does not
/// report it.
pub(super) fn output_token_max(launch: &super::opencode_server::Launch, external: bool) -> i64 {
    launch
        .env_value("OPENCODE_EXPERIMENTAL_OUTPUT_TOKEN_MAX")
        .filter(|_| !external)
        .and_then(|value| {
            let digits: String = value
                .trim()
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            digits.parse().ok()
        })
        .filter(|max| *max > 0)
        .unwrap_or(OUTPUT_TOKEN_MAX)
}

/// What T3 left in a fork. It is visible to other OpenCode clients, so it is only adopted or
/// deleted while it still holds exactly that.
#[derive(Default)]
pub(super) struct Copy {
    snapshot: Mutex<Option<String>>,
    /// The source session's registration, until the switch to the copy is recorded.
    source: Mutex<Option<state::Thread>>,
}

fn is_complete(message: &Value) -> bool {
    message["info"]["role"] == "user" || !message["info"]["time"]["completed"].is_null()
}

fn parts(message: &Value) -> impl Iterator<Item = &Value> {
    message["parts"].as_array().into_iter().flatten()
}

/// `openCodeCompactionCutIndex`: the last assistant message with nothing incomplete before it.
fn cut_index(messages: &[Value]) -> Option<usize> {
    let end = messages
        .iter()
        .position(|message| !is_complete(message))
        .unwrap_or(messages.len());
    messages[..end]
        .iter()
        .rposition(|message| message["info"]["role"] == "assistant")
}

fn has_attachment(message: &Value) -> bool {
    parts(message).any(|part| {
        part["type"] == "file"
            || (part["type"] == "tool"
                && part["state"]["status"] == "completed"
                && part["state"]["attachments"]
                    .as_array()
                    .is_some_and(|files| !files.is_empty()))
    })
}

fn is_compaction(message: &Value) -> bool {
    (message["info"]["role"] == "assistant" && message["info"]["summary"] == true)
        || parts(message).any(|part| part["type"] == "compaction")
}

/// `openCodeCopySummary`: the copy's summary when it holds exactly the cut's messages, then one
/// finished compaction.
fn copy_summary(copy: &[Value], cut_index: usize) -> Option<&Value> {
    if copy.len() != cut_index + 3
        || !parts(&copy[cut_index + 1]).any(|part| part["type"] == "compaction")
    {
        return None;
    }
    let summary = &copy[cut_index + 2];
    let info = &summary["info"];
    (info["role"] == "assistant"
        && info["summary"] == true
        && !info["finish"].is_null()
        && info["error"].is_null()
        && !info["time"]["completed"].is_null()
        && parts(summary).any(|part| {
            part["type"] == "text"
                && part["ignored"] != true
                && part["text"]
                    .as_str()
                    .is_some_and(|text| !text.trim().is_empty())
        }))
    .then_some(info)
}

/// `renderOpenCodeCompactionTail`: the source's messages after the cut as text. OpenCode has no
/// API to copy messages between sessions, so the copy gets them as one user message.
fn render_tail(messages: &[Value]) -> String {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let mut blocks = Vec::new();
    for message in messages {
        let speaker = if message["info"]["role"] == "user" {
            "User"
        } else {
            "Assistant"
        };
        let mut lines = Vec::new();
        for part in parts(message) {
            match part["type"].as_str() {
                Some("text") => {
                    let said = part["text"].as_str().unwrap_or_default().trim();
                    if part["ignored"] != true && !said.is_empty() {
                        lines.push(format!("{speaker}: {said}"));
                    }
                }
                Some("file") => {
                    let url = part["url"].as_str().unwrap_or_default();
                    let name = part["filename"]
                        .as_str()
                        .unwrap_or(if url.starts_with("data:") {
                            "a file"
                        } else {
                            url
                        });
                    lines.push(format!(
                        "{speaker} attached {name} ({})",
                        text(&part["mime"])
                    ));
                }
                Some("subtask") => lines.push(format!(
                    "User asked the {} agent: {}",
                    text(&part["agent"]),
                    text(&part["prompt"])
                )),
                Some("tool") => {
                    let (tool, state) = (text(&part["tool"]), &part["state"]);
                    lines.push(format!("Assistant called {tool} with {}", state["input"]));
                    if state["status"] == "completed" {
                        lines.push(format!("{tool} returned: {}", text(&state["output"])));
                    } else if state["status"] == "error" {
                        lines.push(format!("{tool} failed: {}", text(&state["error"])));
                    }
                }
                _ => {}
            }
        }
        if !lines.is_empty() {
            blocks.push(lines.join("\n"));
        }
    }
    blocks.join("\n\n")
}

/// OpenCode's own estimate (util/token.ts): four characters a token.
fn token_estimate(text: &str) -> i64 {
    (text.encode_utf16().count() as i64 + 2) / 4
}

async fn within<T>(
    limit: Duration,
    request: impl Future<Output = Result<T, CallError>>,
) -> Result<T, String> {
    match tokio::time::timeout(limit, request).await {
        Ok(result) => result.map_err(|error| error.to_string()),
        Err(_) => Err("OpenCode did not answer in time".to_owned()),
    }
}

/// The message a copy gets for what happened since the cut.
struct SentTail<'a> {
    id: &'a str,
    text: &'a str,
    source: &'a Value,
}

/// A copy that still holds what T3 left there.
struct OwnedCopy {
    session: Value,
    messages: Vec<Value>,
}

impl Session {
    /// `readCompactionConfig`: OpenCode reads its config once per server.
    async fn read_compaction_config(&self) {
        if lock(&self.compaction_config).is_some() {
            return;
        }
        if let Ok(config) = within(REQUEST, self.client.get("/config")).await {
            *lock(&self.compaction_config) = Some(config["compaction"].clone());
        }
    }

    fn auto_compact_threshold(&self, model: &str) -> Option<i64> {
        let config = lock(&self.compaction_config).clone()?;
        let models = lock(&self.models);
        let limit = models.get(model.trim())?.as_ref()?.limit.as_ref()?;
        auto_compact_threshold(limit, &config, self.output_token_max)
    }

    /// Reads what [`Session::compaction_threshold`] needs, so it takes no request itself.
    pub(super) async fn note_compaction_model(&self, session_id: &str, model: &str) {
        if let Some(thread) = lock(&self.state).thread_mut(session_id) {
            thread.compaction_model = Some(model.to_owned());
        }
        let on = self
            .providers
            .upgrade()
            .is_some_and(|providers| enabled(&providers));
        if on {
            tokio::join!(self.read_model(model), self.read_compaction_config());
        }
    }

    /// `compactionThreshold`.
    pub(super) fn compaction_threshold(&self, session_id: &str) -> Option<i64> {
        let model = lock(&self.state)
            .thread(session_id)?
            .compaction_model
            .clone()?;
        self.auto_compact_threshold(&model)
    }

    /// `reportRunningUsage`: background compaction starts from usage a running turn reports after
    /// each step.
    pub(super) fn report_running_usage(&self, turn: u64) {
        let Some(model) = lock(&self.state).reportable_model(turn) else {
            return;
        };
        if self
            .providers
            .upgrade()
            .is_some_and(|providers| enabled(&providers))
        {
            let window = lock(&self.models)
                .get(model.trim())
                .and_then(|model| model.as_ref()?.window);
            lock(&self.state).report_usage(turn, window);
        }
    }

    async fn native_session(&self, session_id: &str) -> Result<Value, CallError> {
        self.client.get(&session_path(session_id, "")).await
    }

    /// `readOwnedCopy`: the copy, unless another client touched it.
    async fn owned_copy(
        &self,
        prepared: &Prepared,
        tail: Option<&SentTail<'_>>,
    ) -> Result<Option<OwnedCopy>, CallError> {
        let copy = &prepared.opencode;
        let Some(known) = lock(&copy.snapshot).clone() else {
            return Ok(None);
        };
        let id = prepared.native_id.as_str();
        let children = session_path(id, "/children");
        // OpenCode deletes children recursively. A client can create one without touching the
        // parent.
        let (session, messages, children) = tokio::try_join!(
            self.native_session(id),
            self.messages(id),
            self.client.get(&children),
        )?;
        if !session["revert"].is_null()
            || children
                .as_array()
                .is_none_or(|children| !children.is_empty())
        {
            return Ok(None);
        }
        let mut before = messages.as_slice();
        if let Some(tail) = tail {
            // OpenCode runs mutable chat.message hooks even for noReply prompts.
            let Some((last, rest)) = messages.split_last() else {
                return Ok(None);
            };
            before = rest;
            let part = &last["parts"][0];
            if last["info"]["id"] != tail.id
                || last["info"]["role"] != "user"
                || last["parts"].as_array().map(Vec::len) != Some(1)
                || part["type"] != "text"
                || part["synthetic"] != true
                || part["ignored"] == true
                || part["text"] != tail.text
                || part["metadata"][state::COMPACTED_FROM].to_string() != tail.source.to_string()
            {
                return Ok(None);
            }
        }
        if state::snapshot(before) != known {
            return Ok(None);
        }
        if tail.is_some() {
            *lock(&copy.snapshot) = Some(state::snapshot(&messages));
        }
        Ok(Some(OwnedCopy { session, messages }))
    }

    /// `discardPreparedCompaction`.
    pub(super) async fn discard_compaction(&self, prepared: &Prepared) {
        if prepared.native_id == prepared.source_native_id {
            return;
        }
        if let Some(source) = lock(&prepared.opencode.source).take() {
            lock(&self.state).replace_thread(&prepared.native_id, source);
        }
        let removed = within(REQUEST, async {
            if self.owned_copy(prepared, None).await?.is_some() {
                lock(&prepared.opencode.snapshot).take();
                let path = session_path(&prepared.native_id, "");
                self.client.call(Method::DELETE, &path, None).await?;
            }
            Ok(())
        })
        .await;
        if let Err(error) = removed {
            eprintln!("opencode: could not delete a background compaction copy: {error}");
        }
    }

    /// `prepareCompaction`: forks the session at its latest completed step and summarizes the
    /// fork. Ends early when `dropped` resolves.
    pub(super) async fn prepare_compaction(
        &self,
        source: &Source,
        dropped: oneshot::Receiver<()>,
    ) -> Result<Prepared, Failure> {
        let mut made = None;
        let result = tokio::select! {
            result = self.compact_copy(source, &mut made) => result.map_err(Failure::Failed),
            _ = dropped => Err(Failure::Dropped),
        };
        match (result, made) {
            (Ok(()), Some(prepared)) => Ok(prepared),
            (result, made) => {
                if let Some(prepared) = made {
                    self.discard_compaction(&prepared).await;
                }
                Err(result.err().unwrap_or(Failure::Dropped))
            }
        }
    }

    async fn compact_copy(
        &self,
        source: &Source,
        made: &mut Option<Prepared>,
    ) -> Result<(), String> {
        let unable =
            |error: String| format!("OpenCode could not compact a copy of the session: {error}");
        let source_id = source.native_id.as_str();
        let slug = source.selection["model"].as_str().unwrap_or_default();
        let Some((provider, model)) = server::parse_model(slug) else {
            return Err(format!(
                "OpenCode model '{slug}' must use provider/model format"
            ));
        };
        let native = within(REQUEST, self.native_session(source_id)).await;
        if !native.map_err(unable)?["revert"].is_null() {
            return Err("OpenCode's session has a pending revert".into());
        }
        let messages = within(REQUEST, self.messages(source_id))
            .await
            .map_err(unable)?;
        let cut = cut_index(&messages)
            .ok_or("OpenCode's session has no completed step to compact up to")?;
        let prefix = &messages[..=cut];
        let body = messages.get(cut + 1).map_or_else(
            || json!({}),
            |next| json!({"messageID": next["info"]["id"]}),
        );
        let path = session_path(source_id, "/fork");
        let fork = within(REQUEST, self.client.post(&path, &body))
            .await
            .map_err(unable)?;
        let copy_id = fork["id"]
            .as_str()
            .ok_or("OpenCode session.fork returned no response payload.")?;
        let prepared = made.insert(Prepared {
            native_id: copy_id.to_owned(),
            source_native_id: source_id.to_owned(),
            cut_point: state::snapshot(prefix),
            ..Prepared::default()
        });
        let compacted = async {
            // Without a following message the fork copies all; a step that began since overshoots.
            let read = async |id: &str| {
                let messages = self.messages(id).await;
                messages.map_err(|error| unable(error.to_string()))
            };
            let fork = read(copy_id).await?;
            if copy_id == source_id
                || fork.len() != prefix.len()
                || state::fork_content(&fork) != state::fork_content(prefix)
            {
                return Err("OpenCode's copy does not match the cut".to_owned());
            }
            *lock(&prepared.opencode.snapshot) = Some(state::snapshot(&fork));
            let body = json!({"providerID": provider, "modelID": model, "auto": false});
            self.client
                .post(&session_path(copy_id, "/summarize"), &body)
                .await
                .map_err(|error| unable(error.to_string()))?;
            let compacted = read(copy_id).await?;
            if copy_summary(&compacted, cut).is_none() || compacted[..fork.len()] != fork[..] {
                return Err("OpenCode did not compact the copy".to_owned());
            }
            *lock(&prepared.opencode.snapshot) = Some(state::snapshot(&compacted));
            Ok(())
        };
        tokio::time::timeout(COMPACT_TIMEOUT, compacted)
            .await
            .unwrap_or_else(|_| Err(unable("it took too long".into())))
    }

    /// `applyPreparedCompaction`: `None` when the session has work left or moved past the copy.
    pub(super) async fn apply_compaction(
        &self,
        thread: &Value,
        prepared: &Prepared,
        selection: &Value,
    ) -> Result<Option<Value>, String> {
        within(REQUEST, self.move_to_copy(thread, prepared, selection)).await
    }

    async fn move_to_copy(
        &self,
        thread: &Value,
        prepared: &Prepared,
        selection: &Value,
    ) -> Result<Option<Value>, CallError> {
        let source_id = prepared.source_native_id.as_str();
        let slug = selection["model"].as_str().unwrap_or_default();
        let Some((provider, model)) = server::parse_model(slug) else {
            return Ok(None);
        };
        // Work landing in the source after the switch would be lost, so this runs again right
        // before it.
        if thread["nativeThreadRef"]["nativeId"] != source_id
            || lock(&self.state).thread(source_id).is_none()
            || lock(&self.state).is_busy(source_id)
            || !self.native_session(source_id).await?["revert"].is_null()
        {
            return Ok(None);
        }
        let messages = self.messages(source_id).await?;
        let Some(copy) = self.owned_copy(prepared, None).await? else {
            return Ok(None);
        };
        // The fork contains the original prefix, the compaction request, and its summary.
        let Some(cut) = copy.messages.len().checked_sub(3) else {
            return Ok(None);
        };
        let prefix = &messages[..messages.len().min(cut + 1)];
        if state::snapshot(prefix) != prepared.cut_point {
            return Ok(None);
        }
        let Some(summary) = copy_summary(&copy.messages, cut) else {
            return Ok(None);
        };
        let tail = messages.get(cut + 1..).unwrap_or_default();
        let foreign = |message: &Value| {
            let used = &message["info"]["model"];
            message["info"]["role"] == "user"
                && (used["providerID"] != provider || used["modelID"] != model)
        };
        if tail.iter().any(|message| {
            !is_complete(message)
                || is_compaction(message)
                || has_attachment(message)
                || foreign(message)
        }) {
            return Ok(None);
        }
        // OpenCode keeps the turns from the compaction's tail_start_id on verbatim.
        let kept_from = parts(&copy.messages[cut + 1])
            .filter(|part| part["type"] == "compaction")
            .find_map(|part| part["tail_start_id"].as_str());
        let kept = match kept_from {
            None => &[][..],
            Some(id) => {
                let found = copy
                    .messages
                    .iter()
                    .position(|message| message["info"]["id"] == id);
                match found.filter(|index| *index <= cut) {
                    Some(index) => &copy.messages[index..=cut],
                    None => return Ok(None),
                }
            }
        };
        // The text estimate cannot account for media OpenCode keeps verbatim.
        if kept.iter().any(has_attachment) {
            return Ok(None);
        }
        let since = render_tail(tail);
        let text = if since.is_empty() {
            "The conversation continued after the summary above with nothing new.".to_owned()
        } else {
            format!(
                "The conversation continued after the summary above. What happened since, in order:\n\n{since}"
            )
        };
        tokio::join!(self.read_model(slug), self.read_compaction_config());
        let size = summary["tokens"]["output"].as_i64().unwrap_or(0)
            + token_estimate(&render_tail(kept))
            + token_estimate(&text);
        // The tail is never cut short; one that does not fit, or an unknown compaction point,
        // leaves compaction to OpenCode.
        if self
            .auto_compact_threshold(slug)
            .is_none_or(|threshold| size >= threshold)
        {
            return Ok(None);
        }
        // Sent even with no tail: its metadata names the source, which rollback and fork need.
        let message_id = self.message_id();
        let snapshot = state::snapshot(&messages);
        let link = json!({"id": source_id, "count": messages.len(), "snapshot": snapshot});
        let mut body = json!({
            "messageID": message_id,
            "model": {"providerID": provider, "modelID": model},
        });
        let agent = messages
            .iter()
            .rfind(|message| message["info"]["role"] == "user")
            .and_then(|message| message["info"]["agent"].as_str());
        if let Some(agent) = agent {
            body["agent"] = json!(agent);
        }
        body["noReply"] = json!(true);
        body["parts"] = json!([{"type": "text", "synthetic": true, "text": text,
            "metadata": {state::COMPACTED_FROM: link}}]);
        self.client
            .post(&session_path(&prepared.native_id, "/message"), &body)
            .await?;
        let sent = SentTail {
            id: &message_id,
            text: &text,
            source: &link,
        };
        let Some(copy) = self.owned_copy(prepared, Some(&sent)).await? else {
            return Ok(None);
        };
        // Anything the source gained, changed or rewound since it was read would be lost or
        // undone by the switch.
        let (session, now) =
            tokio::try_join!(self.native_session(source_id), self.messages(source_id))?;
        if !session["revert"].is_null() || state::snapshot(&now) != snapshot {
            return Ok(None);
        }
        let mut moved = thread.clone();
        moved["nativeThreadRef"]["nativeId"] = json!(prepared.native_id);
        let mut state = lock(&self.state);
        if state.is_busy(source_id) || state.thread(source_id).is_none() {
            return Ok(None);
        }
        *lock(&prepared.opencode.source) =
            state.move_thread(source_id, &copy.session, moved.clone(), &message_id, slug);
        Ok(Some(moved))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opencode_compacts_where_its_overflow_check_says() {
        let limit = |context, input, output| Limit {
            context,
            input,
            output,
        };
        let point = |limit: &Limit, config: Value| auto_compact_threshold(limit, &config, 32_000);
        assert_eq!(
            point(&limit(200_000, 0, 64_000), Value::Null),
            Some(168_000)
        );
        assert_eq!(
            point(&limit(400_000, 272_000, 128_000), Value::Null),
            Some(252_000)
        );
        assert_eq!(
            point(
                &limit(400_000, 272_000, 128_000),
                json!({"reserved": 1_000})
            ),
            Some(271_000)
        );
        assert_eq!(point(&limit(200_000, 0, 0), json!({"auto": false})), None);
        assert_eq!(point(&limit(0, 0, 0), Value::Null), None);
        assert_eq!(token_estimate("123456"), 2);
        assert_eq!(token_estimate("12345"), 1);
    }
}
