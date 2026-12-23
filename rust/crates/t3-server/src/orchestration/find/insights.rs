//! Claude's `★ Insight ───` blocks, which the chat renders as callouts
//! (`remarkAssistantInsights`, `assistantInsights.ts`).

use std::sync::LazyLock;

use markdown::{ParseOptions, mdast};
use regex::Regex;

static OPENING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^( {0,3})(?:★ Insight[ \t]+─{3,}|`★ Insight[ \t]+─{3,}`)[ \t]*$")
        .expect("valid pattern")
});
static CLOSING: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^( {0,3})(?:─{3,}|`─{3,}`)[ \t]*$").expect("valid pattern"));
static BREAKS_LINES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?mR)^★ Insight(?:\s|─)|^`★ Insight[ \t]+─{3,}`[ \t]*$").expect("valid pattern")
});

/// `shouldPreserveAssistantLineBreaks`.
pub fn breaks_lines(text: &str) -> bool {
    text.contains("★ Insight") && BREAKS_LINES.is_match(text)
}

/// A range that a callout's marker lines must not be read from.
struct Protected {
    start: usize,
    end: usize,
    is_code: bool,
}

fn protect(node: &mdast::Node, ranges: &mut Vec<Protected>) {
    if let Some(at) = node.position() {
        let is_code = match node {
            mdast::Node::Code(_) | mdast::Node::Html(_) => true,
            mdast::Node::InlineCode(_) => at.start.line != at.end.line,
            _ => false,
        };
        if is_code || matches!(node, mdast::Node::List(_) | mdast::Node::Blockquote(_)) {
            ranges.push(Protected {
                start: at.start.offset,
                end: at.end.offset,
                is_code,
            });
        }
    }
    for child in node.children().into_iter().flatten() {
        protect(child, ranges);
    }
}

/// The source with each callout written as a quote, or none when it has no callout.
pub fn as_quotes(source: &str, options: &ParseOptions) -> Option<String> {
    if !source.contains("★ Insight") {
        return None;
    }
    let tree = markdown::to_mdast(source, options).ok()?;
    let mut ranges = Vec::new();
    protect(&tree, &mut ranges);
    let mut rewritten = String::with_capacity(source.len() + 64);
    let mut indent: Option<&str> = None;
    let (mut offset, mut found) = (0, false);
    for line in source.split_inclusive('\n') {
        let value = line.trim_end_matches(['\r', '\n']);
        let blocked = ranges.iter().any(|range| {
            (range.start..range.end).contains(&offset) && (indent.is_none() || range.is_code)
        });
        offset += line.len();
        let pattern = if indent.is_none() { &OPENING } else { &CLOSING };
        let marker = pattern
            .captures(value)
            .filter(|_| !blocked)
            .and_then(|marker| Some(marker.get(1)?.as_str()));
        match (indent, marker) {
            (None, Some(opened)) => {
                indent = Some(opened);
                found = true;
                rewritten.push('>');
                rewritten.push_str(&line[value.len()..]);
            }
            (Some(opened), Some(closed)) if opened == closed => {
                indent = None;
                rewritten.push_str(&line[value.len()..]);
            }
            (Some(_), _) => {
                rewritten.push_str("> ");
                rewritten.push_str(line);
            }
            (None, None) => rewritten.push_str(line),
        }
    }
    found.then_some(rewritten)
}
