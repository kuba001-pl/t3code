//! Jira's rich text (Atlassian Document Format) to and from markdown (`issue-tracker-jira/src/server/adf.ts`).
//! Writing parses GFM to mdast (markdown-rs here, remark there) and keeps only nodes Jira accepts.

use serde_json::{Map, Value, json};

const ATTACHMENT: &str = "_(attachment, open in Jira to view)_";

fn is_node(value: &Value) -> bool {
    value["type"].is_string()
}

fn children(node: &Value) -> Vec<&Value> {
    node["content"]
        .as_array()
        .map(|items| items.iter().filter(|n| is_node(n)).collect())
        .unwrap_or_default()
}

fn attr<'a>(node: &'a Value, key: &str) -> Option<&'a str> {
    node["attrs"][key].as_str().filter(|s| !s.is_empty())
}

/// JS `Number(value)` for the attribute shapes ADF uses.
fn number(value: &Value) -> f64 {
    match value {
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) if s.trim().is_empty() => 0.0,
        Value::String(s) => s.trim().parse().unwrap_or(f64::NAN),
        Value::Bool(b) => f64::from(u8::from(*b)),
        Value::Null => 0.0,
        _ => f64::NAN,
    }
}

/// `Number(x) || 1`.
fn number_or_one(value: &Value) -> f64 {
    let n = number(value);
    if n.is_nan() || n == 0.0 { 1.0 } else { n }
}

fn js_number_text(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e21 {
        format!("{n:.0}")
    } else {
        n.to_string()
    }
}

fn is_word_char(c: Option<char>) -> bool {
    c.is_some_and(char::is_alphanumeric)
}

/// Jira's literal characters markdown would read as syntax; `_` inside a word is inert.
fn escape(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    for (i, &c) in chars.iter().enumerate() {
        let escaped = match c {
            '\\' | '`' | '*' | '~' | '[' | ']' | '<' | '&' => true,
            '_' => {
                let before = i.checked_sub(1).map(|j| chars[j]);
                let after = chars.get(i + 1).copied();
                !is_word_char(before) || !is_word_char(after)
            }
            _ => false,
        };
        if escaped {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn line_starts() -> &'static (regex::Regex, regex::Regex) {
    static PATTERNS: std::sync::OnceLock<(regex::Regex, regex::Regex)> = std::sync::OnceLock::new();
    PATTERNS.get_or_init(|| {
        (
            regex::Regex::new(r"(?m)^([ \t]*)([#>+=-])").expect("pattern"),
            regex::Regex::new(r"(?m)^([ \t]*\d+)([.)])").expect("pattern"),
        )
    })
}

/// Line openers that would make a paragraph a heading, quote, list or setext underline.
fn escape_line_starts(text: &str) -> String {
    let (marks, numbers) = line_starts();
    let first = marks.replace_all(text, "$1\\$2");
    numbers.replace_all(&first, "$1\\$2").into_owned()
}

/// A backtick run longer than any inside `code`.
fn fence(code: &str, least: usize) -> String {
    let mut longest = 0;
    let mut run = 0;
    for c in code.chars() {
        if c == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    let width = if longest == 0 {
        least
    } else {
        least.max(longest + 1)
    };
    "`".repeat(width)
}

fn code_span(code: &str) -> String {
    let chars: Vec<char> = code.chars().collect();
    let padded_inside = chars.len() >= 3
        && chars[0] == ' '
        && chars[chars.len() - 1] == ' '
        && chars[1..chars.len() - 1].iter().any(|c| *c != ' ');
    let pad = if code.starts_with('`') || code.ends_with('`') || padded_inside {
        " "
    } else {
        ""
    };
    let ticks = fence(code, 1);
    format!("{ticks}{pad}{code}{pad}{ticks}")
}

fn linked(text: &str, marks: &[Value]) -> String {
    let Some(href) = marks
        .iter()
        .find(|m| m["type"] == "link")
        .and_then(|m| m["attrs"]["href"].as_str())
    else {
        return text.to_owned();
    };
    let has_space = href.chars().any(char::is_whitespace);
    let destination = if has_space {
        let mut escaped = String::new();
        for c in href.chars() {
            if matches!(c, '\\' | '<' | '>') {
                escaped.push('\\');
            }
            escaped.push(c);
        }
        format!("<{escaped}>")
    } else {
        let mut escaped = String::new();
        for c in href.chars() {
            if matches!(c, '\\' | '(' | ')') {
                escaped.push('\\');
            }
            escaped.push(c);
        }
        escaped
    };
    format!("[{text}]({destination})")
}

fn inline(node: &Value) -> String {
    match node["type"].as_str().unwrap_or_default() {
        "text" => {
            let marks = node["marks"].as_array().cloned().unwrap_or_default();
            let raw = node["text"].as_str().unwrap_or_default();
            if marks.iter().any(|m| m["type"] == "code") {
                return linked(&code_span(raw), &marks);
            }
            let core_start = raw.len() - raw.trim_start().len();
            let core = raw.trim();
            if core.is_empty() {
                return raw.to_owned();
            }
            let before = &raw[..core_start];
            let after = &raw[core_start + core.len()..];
            let mut text = escape(core);
            for mark in &marks {
                match mark["type"].as_str() {
                    Some("strong") => text = format!("**{text}**"),
                    Some("em") => text = format!("*{text}*"),
                    Some("strike") => text = format!("~~{text}~~"),
                    _ => {}
                }
            }
            format!("{before}{}{after}", linked(&text, &marks))
        }
        "hardBreak" => "\\\n".into(),
        "mention" => attr(node, "text").unwrap_or("@someone").into(),
        "emoji" => attr(node, "text")
            .or_else(|| attr(node, "shortName"))
            .unwrap_or_default()
            .into(),
        "inlineCard" => attr(node, "url").unwrap_or_default().into(),
        "status" => attr(node, "text").unwrap_or_default().into(),
        "date" => {
            let at = number(&node["attrs"]["timestamp"]);
            if !at.is_finite() || at.abs() > 8.64e15 {
                return String::new();
            }
            crate::time::format_iso(at as i64)[..10].to_owned()
        }
        "mediaInline" => ATTACHMENT.into(),
        _ => children(node).into_iter().map(inline).collect(),
    }
}

fn inlines(node: &Value) -> String {
    children(node).into_iter().map(inline).collect()
}

fn indent(text: &str, prefix: &str) -> String {
    text.split('\n')
        .map(|line| {
            if line.is_empty() {
                prefix.trim_end().to_owned()
            } else {
                format!("{prefix}{line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn list(node: &Value, marker: impl Fn(usize) -> String) -> String {
    children(node)
        .into_iter()
        .enumerate()
        .map(|(index, item)| {
            let lead = marker(index);
            let parts = children(item);
            let body: String = parts
                .iter()
                .enumerate()
                .map(|(at, child)| {
                    let text = block(child);
                    let Some(next) = parts.get(at + 1) else {
                        return text;
                    };
                    let loose = next["type"] == "paragraph"
                        || (next["type"] == "orderedList"
                            && number_or_one(&next["attrs"]["order"]) != 1.0);
                    format!("{text}{}", if loose { "\n\n" } else { "\n" })
                })
                .collect();
            let indented = indent(&body, &" ".repeat(lead.chars().count()));
            let rest: String = indented.chars().skip(lead.chars().count()).collect();
            format!("{lead}{rest}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn table(node: &Value) -> String {
    let rows: Vec<Vec<String>> = children(node)
        .into_iter()
        .map(|row| {
            children(row)
                .into_iter()
                .map(|cell| {
                    blocks(&children(cell), " ")
                        .replace("\\\n", " ")
                        .replace('\n', " ")
                        .replace('|', "\\|")
                })
                .collect()
        })
        .collect();
    let width = rows.iter().map(Vec::len).max().unwrap_or(0);
    let Some(head) = rows.first() else {
        return String::new();
    };
    if width == 0 {
        return String::new();
    }
    let line = |cells: &[String]| {
        let mut all = cells.to_vec();
        all.resize(width, String::new());
        format!("| {} |", all.join(" | "))
    };
    let mut lines = vec![line(head), line(&vec!["---".to_owned(); width])];
    lines.extend(rows[1..].iter().map(|r| line(r)));
    lines.join("\n")
}

fn block(node: &Value) -> String {
    match node["type"].as_str().unwrap_or_default() {
        "paragraph" => escape_line_starts(&inlines(node)),
        "heading" => {
            let level = number_or_one(&node["attrs"]["level"]).clamp(1.0, 6.0) as usize;
            let text = inlines(node);
            let trimmed = text.trim_end_matches('#');
            let text = if trimmed.len() < text.len() {
                format!("{trimmed}\\{}", &text[trimmed.len()..])
            } else {
                text
            };
            format!("{} {text}", "#".repeat(level))
        }
        "bulletList" => list(node, |_| "- ".into()),
        "orderedList" => {
            let start = number_or_one(&node["attrs"]["order"]);
            list(node, |index| {
                format!("{}. ", js_number_text(start + index as f64))
            })
        }
        "taskList" => children(node)
            .into_iter()
            .map(|item| {
                let done = item["attrs"]["state"] == "DONE";
                format!("- [{}] {}", if done { "x" } else { " " }, inlines(item))
            })
            .collect::<Vec<_>>()
            .join("\n"),
        "codeBlock" => {
            let code: String = children(node)
                .into_iter()
                .map(|c| c["text"].as_str().unwrap_or_default())
                .collect();
            let ticks = fence(&code, 3);
            format!(
                "{ticks}{}\n{code}\n{ticks}",
                attr(node, "language").unwrap_or_default()
            )
        }
        "blockquote" | "panel" => indent(&blocks(&children(node), "\n\n"), "> "),
        "rule" => "---".into(),
        "expand" | "nestedExpand" => {
            let mut parts = Vec::new();
            if let Some(title) = attr(node, "title") {
                parts.push(format!("**{title}**"));
            }
            parts.push(blocks(&children(node), "\n\n"));
            parts.join("\n\n")
        }
        "table" => table(node),
        "mediaSingle" | "mediaGroup" => ATTACHMENT.into(),
        "blockCard" | "embedCard" => attr(node, "url").unwrap_or_default().into(),
        _ => {
            if node.get("content").is_none() {
                inline(node)
            } else {
                blocks(&children(node), "\n\n")
            }
        }
    }
}

fn blocks(nodes: &[&Value], separator: &str) -> String {
    nodes
        .iter()
        .map(|n| block(n))
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join(separator)
}

/// Markdown for a description or comment body; empty for none.
pub fn adf_to_markdown(document: &Value) -> String {
    if let Some(text) = document.as_str() {
        return text.to_owned();
    }
    if is_node(document) {
        blocks(&children(document), "\n\n")
    } else {
        String::new()
    }
}

const UNWRITABLE: [&str; 19] = [
    "media",
    "mediaSingle",
    "mediaGroup",
    "mediaInline",
    "extension",
    "bodiedExtension",
    "inlineExtension",
    "layoutSection",
    "decisionList",
    "mention",
    "emoji",
    "status",
    "date",
    "expand",
    "nestedExpand",
    "panel",
    "inlineCard",
    "blockCard",
    "embedCard",
];

fn merged(node: &Value) -> bool {
    let span = |key: &str| {
        let value = &node["attrs"][key];
        if value.is_null() { 1.0 } else { number(value) }
    };
    span("colspan") > 1.0 || span("rowspan") > 1.0
}

/// What `markdown_to_adf` cannot write back, so rewriting the text would drop it.
pub fn has_unwritable_content(document: &Value) -> bool {
    if !is_node(document) {
        return false;
    }
    let kind = document["type"].as_str().unwrap_or_default();
    let kids = children(document);
    UNWRITABLE.contains(&kind)
        || merged(document)
        || (matches!(kind, "tableCell" | "tableHeader")
            && (kids.len() > 1
                || kids.iter().any(|c| c["type"] != "paragraph")
                || kids
                    .iter()
                    .any(|c| children(c).iter().any(|leaf| leaf["type"] == "hardBreak"))))
        || (kind == "taskList" && kids.iter().any(|c| c["type"] == "taskList"))
        || document["marks"].as_array().into_iter().flatten().any(|m| {
            !matches!(
                m["type"].as_str(),
                Some("link" | "code" | "strong" | "em" | "strike")
            )
        })
        || kids.into_iter().any(has_unwritable_content)
}

// ----- markdown to ADF -----

/// The mdast fields this writer reads.
#[derive(Debug, Clone, Default)]
struct Md {
    kind: &'static str,
    value: Option<String>,
    depth: Option<u8>,
    ordered: bool,
    start: Option<u32>,
    checked: Option<bool>,
    offset: usize,
    lang: Option<String>,
    url: Option<String>,
    alt: Option<String>,
    identifier: Option<String>,
    children: Option<Vec<Md>>,
}

fn from_mdast(node: &markdown::mdast::Node) -> Md {
    use markdown::mdast::Node;
    let mut md = Md {
        offset: node.position().map_or(0, |p| p.start.offset),
        children: node.children().map(|c| c.iter().map(from_mdast).collect()),
        ..Md::default()
    };
    md.kind = match node {
        Node::Root(_) => "root",
        Node::Paragraph(_) => "paragraph",
        Node::Heading(h) => {
            md.depth = Some(h.depth);
            "heading"
        }
        Node::Code(c) => {
            md.value = Some(c.value.clone());
            md.lang = c.lang.clone();
            "code"
        }
        Node::ThematicBreak(_) => "thematicBreak",
        Node::Blockquote(_) => "blockquote",
        Node::List(l) => {
            md.ordered = l.ordered;
            md.start = l.start;
            "list"
        }
        Node::ListItem(i) => {
            md.checked = i.checked;
            "listItem"
        }
        Node::Table(_) => "table",
        Node::TableRow(_) => "tableRow",
        Node::TableCell(_) => "tableCell",
        Node::Html(h) => {
            md.value = Some(h.value.clone());
            "html"
        }
        Node::Text(t) => {
            md.value = Some(t.value.clone());
            "text"
        }
        Node::InlineCode(c) => {
            md.value = Some(c.value.clone());
            "inlineCode"
        }
        Node::Strong(_) => "strong",
        Node::Emphasis(_) => "emphasis",
        Node::Delete(_) => "delete",
        Node::Link(l) => {
            md.url = Some(l.url.clone());
            "link"
        }
        Node::Image(i) => {
            md.url = Some(i.url.clone());
            md.alt = Some(i.alt.clone());
            "image"
        }
        Node::Break(_) => "break",
        Node::Definition(d) => {
            md.identifier = Some(d.identifier.clone());
            md.url = Some(d.url.clone());
            "definition"
        }
        Node::LinkReference(r) => {
            md.identifier = Some(r.identifier.clone());
            "linkReference"
        }
        Node::ImageReference(r) => {
            md.identifier = Some(r.identifier.clone());
            md.alt = Some(r.alt.clone());
            "imageReference"
        }
        Node::FootnoteDefinition(d) => {
            md.identifier = Some(d.identifier.clone());
            "footnoteDefinition"
        }
        Node::FootnoteReference(r) => {
            md.identifier = Some(r.identifier.clone());
            "footnoteReference"
        }
        _ => "unknown",
    };
    md
}

fn mark(kind: &str) -> Value {
    json!({"type": kind})
}

/// Jira takes one mark of each type, and code beside nothing but a link; the outer mark wins.
fn text(value: &str, marks: &[Value]) -> Vec<Value> {
    if value.is_empty() {
        return Vec::new();
    }
    let code = marks.iter().any(|m| m["type"] == "code");
    let kept: Vec<Value> = marks
        .iter()
        .enumerate()
        .filter(|(index, m)| {
            marks.iter().position(|o| o["type"] == m["type"]) == Some(*index)
                && (!code || m["type"] == "code" || m["type"] == "link")
        })
        .map(|(_, m)| m.clone())
        .collect();
    let mut node = json!({"type": "text", "text": value});
    if !kept.is_empty() {
        node["marks"] = Value::Array(kept);
    }
    vec![node]
}

fn kids(node: &Md) -> &[Md] {
    node.children.as_deref().unwrap_or_default()
}

fn to_inline(node: &Md, marks: &[Value]) -> Vec<Value> {
    let within = |m: Value| -> Vec<Value> {
        let mut inner = marks.to_vec();
        inner.push(m);
        kids(node)
            .iter()
            .flat_map(|c| to_inline(c, &inner))
            .collect()
    };
    match node.kind {
        "text" | "html" => text(node.value.as_deref().unwrap_or_default(), marks),
        "inlineCode" => {
            let mut inner = marks.to_vec();
            inner.push(mark("code"));
            text(node.value.as_deref().unwrap_or_default(), &inner)
        }
        "strong" => within(mark("strong")),
        "emphasis" => within(mark("em")),
        "delete" => within(mark("strike")),
        "link" => within(
            json!({"type": "link", "attrs": {"href": node.url.as_deref().unwrap_or_default()}}),
        ),
        "image" => {
            let alt = node.alt.as_deref().filter(|a| !a.is_empty());
            let label = alt
                .or(node.url.as_deref().filter(|u| !u.is_empty()))
                .unwrap_or_default();
            let mut inner = marks.to_vec();
            inner.push(
                json!({"type": "link", "attrs": {"href": node.url.as_deref().unwrap_or_default()}}),
            );
            text(label, &inner)
        }
        "break" => vec![json!({"type": "hardBreak"})],
        _ => kids(node)
            .iter()
            .flat_map(|c| to_inline(c, marks))
            .collect(),
    }
}

fn paragraph(node: &Md, lead: &str) -> Value {
    let mut content = text(lead, &[]);
    content.extend(kids(node).iter().flat_map(|c| to_inline(c, &[])));
    json!({"type": "paragraph", "content": content})
}

fn local_id(node: &Md) -> String {
    format!("task-{}", node.offset)
}

fn is_checklist(node: &Md) -> bool {
    let items = kids(node);
    !node.ordered
        && !items.is_empty()
        && items.iter().all(|item| {
            item.checked.is_some() && kids(item).len() == 1 && kids(item)[0].kind == "paragraph"
        })
}

fn to_blocks(node: &Md, nested: bool) -> Vec<Value> {
    match node.kind {
        "paragraph" => vec![paragraph(node, "")],
        "heading" => {
            let p = paragraph(node, "");
            if nested {
                return vec![p];
            }
            vec![
                json!({"type": "heading", "content": p["content"], "attrs": {"level": node.depth.unwrap_or(1)}}),
            ]
        }
        "code" => {
            let mut code = json!({"type": "codeBlock"});
            if let Some(lang) = node.lang.as_deref().filter(|l| !l.is_empty()) {
                code["attrs"] = json!({"language": lang});
            }
            code["content"] = Value::Array(text(node.value.as_deref().unwrap_or_default(), &[]));
            vec![code]
        }
        "thematicBreak" => {
            if nested {
                Vec::new()
            } else {
                vec![json!({"type": "rule"})]
            }
        }
        "blockquote" => {
            let content: Vec<Value> = kids(node).iter().flat_map(|c| to_blocks(c, true)).collect();
            if nested {
                content
            } else {
                vec![json!({"type": "blockquote", "content": content})]
            }
        }
        "list" => {
            if !nested && is_checklist(node) {
                let items: Vec<Value> = kids(node)
                    .iter()
                    .map(|item| {
                        json!({
                            "type": "taskItem",
                            "attrs": {"localId": local_id(item), "state": if item.checked == Some(true) { "DONE" } else { "TODO" }},
                            "content": paragraph(&kids(item)[0], "")["content"],
                        })
                    })
                    .collect();
                return vec![
                    json!({"type": "taskList", "attrs": {"localId": local_id(node)}, "content": items}),
                ];
            }
            let mut list = json!({"type": if node.ordered { "orderedList" } else { "bulletList" }});
            if node.ordered
                && let Some(start) = node.start.filter(|s| *s != 1)
            {
                list["attrs"] = json!({"order": start});
            }
            let items: Vec<Value> = kids(node)
                .iter()
                .map(|item| {
                    let lead = match item.checked {
                        None => "",
                        Some(true) => "[x] ",
                        Some(false) => "[ ] ",
                    };
                    let parts = kids(item);
                    let body: Vec<Value> = match parts.first() {
                        Some(first) if first.kind == "paragraph" => {
                            let mut body = vec![paragraph(first, lead)];
                            body.extend(parts[1..].iter().flat_map(|c| to_blocks(c, true)));
                            body
                        }
                        _ => {
                            let mut body =
                                vec![json!({"type": "paragraph", "content": text(lead, &[])})];
                            body.extend(parts.iter().flat_map(|c| to_blocks(c, true)));
                            body
                        }
                    };
                    json!({"type": "listItem", "content": body})
                })
                .collect();
            list["content"] = Value::Array(items);
            vec![list]
        }
        "table" => {
            let rows: Vec<Value> = kids(node)
                .iter()
                .enumerate()
                .map(|(index, row)| {
                    let cells: Vec<Value> = kids(row)
                        .iter()
                        .map(|cell| {
                            json!({
                                "type": if index == 0 { "tableHeader" } else { "tableCell" },
                                "content": [paragraph(cell, "")],
                            })
                        })
                        .collect();
                    json!({"type": "tableRow", "content": cells})
                })
                .collect();
            if nested {
                rows.iter()
                    .flat_map(|row| row["content"].as_array().cloned().unwrap_or_default())
                    .flat_map(|cell| cell["content"].as_array().cloned().unwrap_or_default())
                    .collect()
            } else {
                vec![json!({"type": "table", "content": rows})]
            }
        }
        "html" => vec![
            json!({"type": "paragraph", "content": text(node.value.as_deref().unwrap_or_default(), &[])}),
        ],
        _ => kids(node)
            .iter()
            .flat_map(|c| to_blocks(c, nested))
            .collect(),
    }
}

/// ADF has no link definitions, so a reference becomes the link it names; the first one wins.
fn inline_references(root: Md) -> Md {
    fn collect(node: &Md, urls: &mut Map<String, Value>) {
        if node.kind == "definition"
            && let Some(id) = &node.identifier
            && !urls.contains_key(id)
        {
            urls.insert(id.clone(), json!(node.url.clone().unwrap_or_default()));
        }
        for child in kids(node) {
            collect(child, urls);
        }
    }
    fn resolve(mut node: Md, urls: &Map<String, Value>) -> Md {
        let url = node
            .identifier
            .as_ref()
            .and_then(|id| urls.get(id))
            .and_then(Value::as_str);
        let kind = match node.kind {
            "linkReference" => Some("link"),
            "imageReference" => Some("image"),
            _ => None,
        };
        if let (Some(kind), Some(url)) = (kind, url) {
            node.kind = kind;
            node.url = Some(url.to_owned());
        }
        node.children = node
            .children
            .map(|c| c.into_iter().map(|child| resolve(child, urls)).collect());
        node
    }
    let mut urls = Map::new();
    collect(&root, &mut urls);
    resolve(root, &urls)
}

pub fn markdown_to_adf(text: &str) -> Value {
    let root = markdown::to_mdast(text, &markdown::ParseOptions::gfm())
        .map(|node| from_mdast(&node))
        .unwrap_or_default();
    let root = inline_references(root);
    let content: Vec<Value> = kids(&root)
        .iter()
        .flat_map(|c| to_blocks(c, false))
        .collect();
    json!({"version": 1, "type": "doc", "content": content})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_common_markdown() {
        let doc = markdown_to_adf("# Title\n\nSome **bold** and `code`.\n\n- [ ] one\n- [x] two\n");
        assert_eq!(doc["content"][0]["type"], "heading");
        assert_eq!(doc["content"][2]["type"], "taskList");
        assert_eq!(
            adf_to_markdown(&doc),
            "# Title\n\nSome **bold** and `code`.\n\n- [ ] one\n- [x] two"
        );
        assert_eq!(escape("a_b _c d_"), "a_b \\_c d\\_");
        assert_eq!(escape_line_starts("# x\n1. y"), "\\# x\n1\\. y");
    }
}
