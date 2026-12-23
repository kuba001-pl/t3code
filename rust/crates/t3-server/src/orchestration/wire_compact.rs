//! The body compactions a thread subscriber opts into (`WireProjection.ts`): settled reasoning,
//! subagent and checkpoint bodies as previews (`acceptCompactItemBodies`), and live bodies left
//! out when the client already holds the record (`acceptDedupedBodies`). Clients fetch a full
//! body with `orchestration.getTurnItem`.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};
use unicode_segmentation::UnicodeSegmentation;

use super::str_field;
use super::text_deltas::Bounded;
use super::wire::{is_js_space, js_trim, utf16_len};
use crate::guest::compact::{dedupe_item, dedupe_subagent};

const REASONING_THRESHOLD: usize = 240;
const REASONING_PREVIEW: usize = 200;
const PROMPT_PREVIEW: usize = 280;
const RESULT_PREVIEW: usize = 320;

static MARKDOWN_LINK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"!?\[([^\]]+)\]\((?:\\[^\n\r\u{2028}\u{2029}]|[^\\()]|\((?:\\[^\n\r\u{2028}\u{2029}]|[^\\()])*\))*\)",
    )
    .expect("valid regex")
});
static HEADING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[\s\u{feff}--\u{85}]*(\*\*[^*\r\n]+\*\*)[ \t]*\r?\n").expect("valid regex")
});
static MARK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\p{M}").expect("valid regex"));

fn is_settled(item: &Value) -> bool {
    matches!(
        str_field(item, "status"),
        Some("completed" | "failed" | "cancelled" | "interrupted")
    )
}

/// `cutPreviewGraphemes`: whole graphemes within `limit` UTF-16 units, then an ellipsis.
fn cut_preview(text: &str, limit: usize) -> String {
    let mut boundaries = vec![0];
    let mut units = 0;
    for (index, grapheme) in text.grapheme_indices(true) {
        units += utf16_len(grapheme);
        if units > limit {
            break;
        }
        boundaries.push(index + grapheme.len());
    }
    // A dependent vowel sign can be its own grapheme; its letter goes with it.
    let mut end = boundaries.pop().unwrap_or(0);
    while end > 0 && MARK.is_match(&text[end..]) {
        end = boundaries.pop().unwrap_or(0);
    }
    let kept = text[..end].trim_end_matches(is_space);
    format!("{kept}…")
}

fn is_space(c: char) -> bool {
    u16::try_from(u32::from(c)).is_ok_and(is_js_space)
}

/// `compactSingleLinePreview`.
fn single_line_preview(value: &str, max: usize) -> String {
    let mut out = String::new();
    let mut units = 0;
    let mut pending_space = false;
    for c in value.chars() {
        if is_space(c) {
            pending_space = !out.is_empty();
            continue;
        }
        if pending_space {
            out.push(' ');
            units += 1;
            pending_space = false;
        }
        out.push(c);
        units += c.len_utf16();
        if units > max {
            return cut_preview(&out, max.saturating_sub(1));
        }
    }
    out
}

/// `compactReasoningPreview`: a leading `**Heading**` line stays on its own line.
fn reasoning_preview(value: &str, max: usize) -> String {
    let Some(captures) = HEADING.captures(value) else {
        return single_line_preview(value, max);
    };
    let heading = &captures[1];
    let length = utf16_len(heading);
    if length > max {
        return single_line_preview(value, max);
    }
    let rest = &value[captures[0].len()..];
    match (max - length).saturating_sub(1) {
        remaining @ 0..=1 => {
            if remaining == 1 && !js_trim(rest).is_empty() {
                format!("{heading}\n…")
            } else {
                heading.to_owned()
            }
        }
        remaining => match single_line_preview(rest, remaining).as_str() {
            "" => heading.to_owned(),
            body => format!("{heading}\n{body}"),
        },
    }
}

/// `compactSettledSubagentBodies`, for subagent records and their turn items.
fn compact_subagent(value: &mut Value) {
    if !is_settled(value) {
        return;
    }
    let filled = |key: &str| str_field(value, key).is_some_and(|text| !js_trim(text).is_empty());
    let shown_without_prompt = filled("title") && (filled("result") || filled("progress"));
    let prompt = str_field(value, "prompt").unwrap_or_default();
    let prompt = if shown_without_prompt {
        (!prompt.is_empty()).then(String::new)
    } else {
        (utf16_len(prompt) > PROMPT_PREVIEW).then(|| single_line_preview(prompt, PROMPT_PREVIEW))
    };
    // A failed subagent's result is its error, and its record has no way to fetch the rest.
    let result = str_field(value, "result")
        .filter(|result| value["status"] != "failed" && utf16_len(result) > RESULT_PREVIEW)
        .map(|result| {
            single_line_preview(&MARKDOWN_LINK.replace_all(result, "$1"), RESULT_PREVIEW)
        });
    for (key, omitted, text) in [
        ("prompt", "promptOmitted", prompt),
        ("result", "resultOmitted", result),
    ] {
        if let Some(text) = text {
            value[key] = json!(text);
            value[omitted] = json!(true);
        }
    }
}

/// `compactTurnItemBodyForWire`.
fn compact_item(item: &mut Value) {
    match str_field(item, "type") {
        Some("reasoning") => {
            let text = str_field(item, "text").unwrap_or_default();
            if item["streaming"] == true
                || !is_settled(item)
                || utf16_len(text) <= REASONING_THRESHOLD
            {
                return;
            }
            let preview = reasoning_preview(text, REASONING_PREVIEW);
            let omitted = !preview.is_empty();
            item["text"] = json!(preview);
            if omitted {
                item["textOmitted"] = json!(true);
            }
        }
        Some("subagent") => compact_subagent(item),
        Some("checkpoint") => {
            let Some(files) = item["files"].as_array().filter(|files| !files.is_empty()) else {
                return;
            };
            if item.get("filesTotal").is_none() {
                item["filesTotal"] = super::wire::checkpoint_files_total(files);
            }
            item["files"] = json!([]);
            item["filesOmitted"] = json!(true);
        }
        _ => {}
    }
}

fn rows<'a>(value: &'a mut Value, key: &str) -> impl Iterator<Item = &'a mut Value> {
    value
        .get_mut(key)
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
}

/// `compactProjectionItemBodiesForWire`.
pub fn compact_projection(projection: &mut Value) {
    rows(projection, "subagents").for_each(compact_subagent);
    rows(projection, "turnItems").for_each(compact_item);
    rows(projection, "visibleTurnItems").for_each(|row| compact_item(&mut row["item"]));
}

/// `compactHistoryPageForWire`.
pub fn compact_history_page(page: &mut Value) {
    rows(page, "subagents").for_each(compact_subagent);
    rows(page, "items").for_each(|row| compact_item(&mut row["item"]));
}

/// `compactThreadStreamItemForWire`.
pub fn compact_stream_item(item: &mut Value) {
    if item["kind"] != "event" {
        return;
    }
    let event = &mut item["event"];
    match str_field(event, "type") {
        Some("turn-item.updated") => compact_item(&mut event["payload"]),
        Some("subagent.updated") => compact_subagent(&mut event["payload"]),
        _ => {}
    }
}

/// `makeLiveBodyDeduper`: what one subscriber was last sent, so a turn item repeating a body it
/// holds goes out blank and marked. A forgotten record only costs bytes.
#[derive(Default)]
pub struct BodyDeduper {
    messages: Bounded,
    checkpoints: Bounded,
    subagents: Bounded,
}

impl BodyDeduper {
    fn remember(&mut self, list: &str, record: &Value) {
        let (memory, keys): (_, &[&str]) = match list {
            "messages" => (&mut self.messages, &["text"]),
            "checkpoints" => (&mut self.checkpoints, &["files"]),
            _ => (&mut self.subagents, &["prompt", "result"]),
        };
        let bodies = keys
            .iter()
            .map(|key| ((*key).to_owned(), record[*key].clone()))
            .collect();
        memory.remember(
            str_field(record, "id").unwrap_or_default(),
            Value::Object(bodies),
        );
    }

    fn dedupe(&self, item: &Value) -> Value {
        dedupe_item(item, &|list, id| match list {
            "messages" => self.messages.get(id),
            "checkpoints" => self.checkpoints.get(id),
            _ => self.subagents.get(id),
        })
    }

    pub fn apply(&mut self, item: &mut Value) {
        match str_field(item, "kind") {
            Some("snapshot") => {
                for list in ["messages", "checkpoints", "subagents"] {
                    for record in item["projection"][list].as_array().into_iter().flatten() {
                        self.remember(list, record);
                    }
                }
            }
            Some("text-delta") if item["target"] == "message" => {
                let id = str_field(item, "id").unwrap_or_default();
                let previous = self
                    .messages
                    .get(id)
                    .and_then(|message| str_field(message, "text"))
                    .filter(|text| item["offset"] == json!(utf16_len(text)));
                match previous {
                    Some(text) => {
                        let text =
                            format!("{text}{}", str_field(item, "chunk").unwrap_or_default());
                        self.messages.remember(id, json!({"text": text}));
                    }
                    None => self.messages.forget(id),
                }
            }
            Some("event") => {
                let event = &mut item["event"];
                match str_field(event, "type") {
                    Some("message.updated") => self.remember("messages", &event["payload"]),
                    Some("checkpoint.captured") => self.remember("checkpoints", &event["payload"]),
                    Some("subagent.updated") => {
                        let mut payload = event["payload"].clone();
                        let id = str_field(&payload, "id").unwrap_or_default().to_owned();
                        if let Some(previous) = self.subagents.get(&id) {
                            dedupe_subagent(&mut payload, previous);
                        }
                        self.remember("subagents", &event["payload"]);
                        event["payload"] = payload;
                    }
                    Some("turn-item.updated") => event["payload"] = self.dedupe(&event["payload"]),
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previews_cut_whole_graphemes_and_keep_a_heading_line() {
        assert_eq!(single_line_preview("  a\n\n b  ", 10), "a b");
        assert_eq!(single_line_preview("ab👨‍👩‍👧cd", 6), "ab…");
        assert_eq!(
            reasoning_preview(&format!("**Plan**\n\n{}", "x ".repeat(200)), 20),
            "**Plan**\nx x x x x…"
        );
        assert_eq!(reasoning_preview("**Plan**\n \n", 20), "**Plan**");
    }

    #[test]
    fn a_settled_subagent_keeps_its_result_and_drops_link_targets_from_the_preview() {
        let result = format!("See [the file](/a/(b)/c) {}", "word ".repeat(100));
        let mut item = json!({"type": "subagent", "status": "completed", "title": "T",
            "prompt": "do it", "result": result});
        compact_item(&mut item);
        assert_eq!(
            (&item["prompt"], &item["promptOmitted"]),
            (&json!(""), &json!(true))
        );
        assert!(
            str_field(&item, "result")
                .unwrap()
                .starts_with("See the file word")
        );
        let mut failed = json!({"type": "subagent", "status": "failed", "title": null,
            "prompt": "do it", "result": result});
        let before = failed.clone();
        compact_item(&mut failed);
        assert_eq!(failed, before);
    }

    #[test]
    fn an_item_repeating_a_streamed_message_goes_out_blank() {
        let mut deduper = BodyDeduper::default();
        let event = |kind: &str, payload: Value| json!({"kind": "event", "event": {"type": kind, "payload": payload}});
        deduper.apply(&mut event(
            "message.updated",
            json!({"id": "m", "text": "Hé"}),
        ));
        deduper.apply(&mut json!({"kind": "text-delta", "target": "message", "id": "m", "offset": 2, "chunk": "!"}));
        let mut item = event(
            "turn-item.updated",
            json!({"type": "assistant_message", "messageId": "m", "text": "Hé!"}),
        );
        deduper.apply(&mut item);
        assert_eq!(item["event"]["payload"]["text"], "");
        assert_eq!(item["event"]["payload"]["textOmitted"], true);
    }
}
