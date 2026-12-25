//! Replying to a response: the context record the next message carries (`responseContextRecord`)
//! and the card a sent reply shows for it (`ResponseReplyCard`).

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Entity, EventEmitter, FontWeight, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, div,
};
use markdown::mdast::Node;
use serde_json::{Value, json};
use t3_client::store::ThreadDetail;
use t3_client::t3_protocol::thread::{TurnItem, TurnItemBody};

use crate::i18n::t;
use crate::prefs::dp;
use crate::session::Session;
use crate::theme::{Theme, radius};

/// A footer's Reply: the composer of the session takes the record.
pub struct ReplyRequested(pub Value);

impl EventEmitter<ReplyRequested> for Session {}

/// `RESPONSE_OPENING_LENGTH`, `ASSISTANT_CITATION_CONTEXT_LENGTH` and `RESPONSE_LABEL_MAX_CHARS`,
/// in UTF-16 units.
const OPENING: usize = 300;
const CONTEXT: usize = 32;
const LABEL: usize = 64;
const MAX_SUBAGENTS: usize = 20;

/// The text a response shows, one line per block (`readAssistantText`).
pub fn rendered_text(source: &str) -> String {
    struct Out {
        text: String,
        broken: bool,
    }
    fn visit(node: &Node, out: &mut Out) {
        let text = match node {
            Node::Text(text) => &text.value,
            Node::InlineCode(code) => &code.value,
            Node::Code(code) => &code.value,
            Node::InlineMath(math) => &math.value,
            Node::Math(math) => &math.value,
            _ => {
                let block = !matches!(
                    node,
                    Node::Emphasis(_) | Node::Strong(_) | Node::Delete(_) | Node::Link(_)
                );
                out.broken |= block;
                for child in node.children().into_iter().flatten() {
                    visit(child, out);
                }
                out.broken |= block;
                return;
            }
        };
        let block = matches!(node, Node::Code(_) | Node::Math(_));
        if (out.broken || block) && !out.text.is_empty() {
            out.text.push('\n');
        }
        out.broken = block;
        out.text.push_str(text);
    }
    let mut out = Out {
        text: String::new(),
        broken: false,
    };
    if let Ok(tree) = markdown::to_mdast(source, &markdown::ParseOptions::gfm()) {
        visit(&tree, &mut out);
    }
    if out.text.trim().is_empty() {
        source.to_owned()
    } else {
        out.text
    }
}

/// The first `units` UTF-16 units of `text`, never half a character.
pub(crate) fn cut(text: &str, units: usize) -> &str {
    let mut length = 0;
    let end = text.char_indices().find_map(|(at, c)| {
        length += c.len_utf16();
        (length > units).then_some(at)
    });
    &text[..end.unwrap_or(text.len())]
}

/// `normalizeWhitespace`: every run of whitespace as one space.
pub(crate) fn collapse(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut space = false;
    for c in text.chars() {
        if c.is_whitespace() {
            if !space {
                out.push(' ');
            }
            space = true;
        } else {
            out.push(c);
            space = false;
        }
    }
    out
}

/// `assistantCitationLabel`: how the banner over the composer names the response.
pub fn preview(record: &Value) -> String {
    let text = collapse(record["citation"]["text"].as_str().unwrap_or_default());
    match cut(&text, 64) {
        whole if whole.len() == text.len() => text,
        start => format!("{start}…"),
    }
}

/// The titles of the subagents a response reported on, joined.
pub fn subagents(record: &Value) -> Option<String> {
    let titles: Vec<_> = record["subagents"]
        .as_array()?
        .iter()
        .filter_map(|subagent| subagent["title"].as_str())
        .collect();
    Some(titles.join(", "))
}

/// `readResponseSubagents`: the children whose notices the response answers.
fn answered_subagents(detail: &ThreadDetail, item: &TurnItem, session: &Session) -> Vec<Value> {
    let Some(at) = detail
        .rows
        .iter()
        .position(|row| row.source_item_id == item.base.id)
    else {
        return Vec::new();
    };
    let is_input =
        |item: &TurnItem| matches!(item.body.type_name(), "user_message" | "notification");
    let mut found: Vec<Value> = Vec::new();
    let mut add = |child: Option<(&str, Option<&str>)>| {
        let Some((thread, title)) = child else { return };
        if found.iter().any(|held| held["threadId"] == thread) || found.len() == MAX_SUBAGENTS {
            return;
        }
        let title = title
            .filter(|title| !title.trim().is_empty())
            .or_else(|| {
                let shell = session.shell.threads.get(thread)?;
                Some(shell.title.as_str()).filter(|title| !title.trim().is_empty())
            })
            .unwrap_or(t("Agent"));
        found.push(json!({
            "threadId": thread,
            "title": crate::mentions::context_label(title, "response"),
        }));
    };
    let child = |matches: &dyn Fn(&Value) -> bool| {
        let task = detail.subagents.iter().find(|task| matches(task))?;
        Some((task["childThreadId"].as_str()?, task["title"].as_str()))
    };
    let mut inputs = detail.rows[..at]
        .iter()
        .rev()
        .map(|row| &row.item)
        .skip_while(|item| !is_input(item))
        .take_while(|item| is_input(item));
    for input in &mut inputs {
        match &input.body {
            TurnItemBody::Other(fields) => {
                let source = &fields.get("source").cloned().unwrap_or_default();
                if let Some(thread) = source["childThreadId"].as_str() {
                    add(child(&|task| task["childThreadId"] == thread).or(Some((thread, None))));
                }
                for id in source["taskIds"].as_array().into_iter().flatten() {
                    add(child(&|task| task["id"] == *id));
                }
            }
            TurnItemBody::UserMessage { extra, .. } => {
                if let Some(sender) = extra.get("senderThreadId") {
                    add(child(&|task| task["childThreadId"] == *sender));
                }
            }
            _ => {}
        }
    }
    found
}

/// The record a reply to `item` carries.
pub fn record(item: &TurnItem, session: &Session, cx: &App) -> Option<Value> {
    let TurnItemBody::AssistantMessage {
        message_id, text, ..
    } = &item.body
    else {
        return None;
    };
    let environment = session.environment_id()?;
    let selector = opening(&rendered_text(text))?;
    let label = crate::mentions::context_label(
        cut(selector["text"].as_str().unwrap_or_default(), LABEL),
        "response",
    );
    let mut citation = json!({
        "version": 1,
        "environmentId": environment,
        "threadId": item.base.thread_id,
        "messageId": message_id,
    });
    if let (Some(citation), Value::Object(selector)) = (citation.as_object_mut(), selector) {
        citation.extend(selector);
    }
    let mut record = json!({
        "version": 1,
        "kind": "response",
        "contextId": context_id(&format!("response_{message_id}")),
        "label": label,
        "citation": citation,
        "itemId": item.base.id,
    });
    let detail = session.thread.read(cx).detail.as_ref()?;
    let subagents = answered_subagents(detail, item, session);
    if !subagents.is_empty() {
        record["subagents"] = subagents.into();
    }
    Some(record)
}

/// `toComposerContextId`: ids other clients would not read as one become a slug and a digest.
fn context_id(producer: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    if (1..=128).contains(&producer.len()) && producer.chars().all(plain) {
        return producer.to_owned();
    }
    let mut slug = String::new();
    let mut replaced = false;
    for c in producer.chars() {
        if plain(c) {
            slug.push(c);
        } else if !replaced {
            slug.push('-');
        }
        replaced = !plain(c);
    }
    let slug: String = slug.trim_matches('-').chars().take(48).collect();
    let units: Vec<u16> = producer.encode_utf16().collect();
    let digest = |seed: u32, units: &mut dyn Iterator<Item = &u16>| {
        units.fold(seed, |hash, unit| {
            (hash ^ u32::from(*unit)).wrapping_mul(0x0100_0193)
        })
    };
    format!(
        "{}-{:08x}{:08x}",
        if slug.is_empty() { "ctx" } else { &slug },
        digest(0x811c_9dc5, &mut units.iter()),
        digest(0x9dc5_811c, &mut units.iter().rev()),
    )
}

/// `captureAssistantMessageOpening`: the start of a response, with offsets in the text with its
/// whitespace collapsed.
fn opening(text: &str) -> Option<Value> {
    let lead = text.len() - text.trim_start().len();
    let quote = cut(text.trim(), OPENING);
    if quote.is_empty() {
        return None;
    }
    let units = |text: &str| text.encode_utf16().count();
    let before = collapse(&text[..lead + quote.len()]);
    let normalized = collapse(text);
    Some(json!({
        "text": quote,
        "start": usize::from(lead > 0),
        "end": units(&before),
        "prefix": if lead > 0 { " " } else { "" },
        "suffix": cut(&normalized[before.len()..], CONTEXT),
    }))
}

/// `withReplyReference`: the prompt a reply goes out with.
pub fn with_reference(text: &str, record: &Value) -> String {
    let (Some(id), Some(label)) = (record["contextId"].as_str(), record["label"].as_str()) else {
        return text.to_owned();
    };
    let destination = format!("(t3-context://v1/response/{id})");
    if text.contains(&destination) {
        return text.to_owned();
    }
    format!("[{label}]{destination} {text}")
}

/// The response a sent message replies to, and its text without the reference.
pub fn split<'a>(text: &str, context: Option<&'a Value>) -> Option<(&'a Value, String)> {
    let record = context?["records"]
        .as_array()?
        .iter()
        .find(|record| record["kind"] == "response")?;
    let rest = crate::chips::without_reference(text, record["contextId"].as_str()?);
    (rest.len() < text.len()).then(|| (record, rest.trim_start().to_owned()))
}

/// Goes to the response a record names.
pub fn show(record: &Value, session: &Entity<Session>, cx: &mut App) {
    let citation = &record["citation"];
    if let (Some(thread), Some(message)) = (
        citation["threadId"].as_str().map(str::to_owned),
        citation["messageId"].as_str().map(str::to_owned),
    ) {
        session.update(cx, |session, cx| session.show_message(thread, message, cx));
    }
}

pub fn card(
    id: SharedString,
    record: &Value,
    last: bool,
    session: &Entity<Session>,
    theme: &Theme,
) -> AnyElement {
    let (rest, hover) = if theme.is_dark() {
        (0.35, 0.5)
    } else {
        (0.1, 0.14)
    };
    let text = collapse(record["citation"]["text"].as_str().unwrap_or_default());
    let (session, target) = (session.clone(), record.clone());
    div()
        .id(id)
        .min_w_0()
        .when(!last, |card| card.mb(dp(10.4)))
        .rounded(radius())
        .px(dp(10.))
        .py(dp(6.))
        .text_sm()
        .line_height(dp(20.))
        .bg(gpui_kit::black().opacity(rest))
        .text_color(theme.muted_foreground)
        .cursor_pointer()
        .hover(move |style| style.bg(gpui_kit::black().opacity(hover)))
        .children(subagents(record).map(|titles| {
            div()
                .truncate()
                .text_xs()
                .line_height(dp(16.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground.opacity(0.8))
                .child(titles)
        }))
        .child(div().line_clamp(2).text_ellipsis().child(text))
        .on_click(move |_, _, cx| show(&target, &session, cx))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The web's id for the same response, so either client reads the other's replies.
    #[test]
    fn names_a_response_as_the_web_does() {
        let message = "message:provider:acpRegistry:native-item:provider-instance%3AdevReplay%3A11388174-7f1f-40d2-81bd-7b925fb1d7bf%3Aturn%3A1%3Aassistant%3A0";
        assert_eq!(
            context_id(&format!("response_{message}")),
            "response_message-provider-acpRegistry-native-ite-d44be36999f2bb32"
        );
        assert_eq!(context_id("response_m1"), "response_m1");
    }

    #[test]
    fn quotes_the_rendered_opening() {
        let text = rendered_text(
            "\n## Tour\n\nSee **src/a.ts** and `b`.\n\n- one\n- two\n\n```sh\nls\n```\n",
        );
        assert_eq!(text, "Tour\nSee src/a.ts and b.\none\ntwo\nls");
        let long = format!("{}\n\n{}", "a ".repeat(200), "end");
        let quote = opening(&long).unwrap();
        assert_eq!(quote["text"].as_str().unwrap().len(), 300);
        assert_eq!(quote["end"], 300);
        assert_eq!(quote["suffix"], "a ".repeat(16));
        assert!(opening(" \n ").is_none());
    }

    #[test]
    fn a_reply_leaves_and_returns_its_reference() {
        let record = json!({"kind": "response", "contextId": "response_m1", "label": "Tour"});
        let sent = with_reference("why?", &record);
        assert_eq!(sent, "[Tour](t3-context://v1/response/response_m1) why?");
        assert_eq!(with_reference(&sent, &record), sent);
        let context = json!({"records": [record]});
        let (_, rest) = split(&sent, Some(&context)).unwrap();
        assert_eq!(rest, "why?");
        assert!(split("why?", Some(&context)).is_none());
    }
}
