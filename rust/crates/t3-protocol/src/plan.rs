//! A proposed plan's title and the text its card shows under it
//! (`packages/shared/src/proposedPlanText.ts`).

use std::collections::HashSet;

use markdown::{ParseOptions, mdast};

/// JavaScript's `\s`.
fn is_space(character: char) -> bool {
    character == '\u{feff}' || (character.is_whitespace() && character != '\u{85}')
}

fn trim(text: &str) -> &str {
    text.trim_matches(is_space)
}

fn normalized(markdown: &str) -> String {
    markdown
        .strip_prefix('\u{feff}')
        .unwrap_or(markdown)
        .replace("\r\n", "\n")
        .replace('\r', "\n")
}

/// The text of an ATX heading line, or none for any other line.
fn heading_text(line: &str) -> Option<&str> {
    let indent = line.len() - line.trim_start_matches(' ').len();
    let marks = line[indent..].len() - line[indent..].trim_start_matches('#').len();
    let rest = &line[indent + marks..];
    if indent > 3
        || !(1..=6).contains(&marks)
        || !(rest.is_empty() || rest.starts_with([' ', '\t']))
    {
        return None;
    }
    let content = rest.trim_end_matches([' ', '\t']);
    let bare = content.trim_end_matches('#');
    let is_closed = bare.len() < content.len() && bare.ends_with([' ', '\t']);
    Some(trim(if is_closed { bare } else { rest }))
}

/// A top-level heading, by its zero-based first and last lines.
struct Heading {
    first: usize,
    last: usize,
    text: String,
    label: String,
}

/// The first two headings with text.
fn headings(source: &str) -> Vec<Heading> {
    let lines: Vec<&str> = source.split('\n').collect();
    let tree = markdown::to_mdast(source, &ParseOptions::default()).ok();
    let nodes = tree.as_ref().and_then(mdast::Node::children);
    nodes
        .into_iter()
        .flatten()
        .filter_map(|node| {
            let mdast::Node::Heading(heading) = node else {
                return None;
            };
            let at = heading.position.as_ref()?;
            let (first, last) = (at.start.line - 1, at.end.line - 1);
            let text = if last > first {
                let written = lines[first..last].iter().map(|line| trim(line));
                written
                    .filter(|line| !line.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ")
            } else {
                heading_text(lines.get(first)?)?.to_owned()
            };
            let mut label = String::new();
            for child in &heading.children {
                decode(child, source, &mut label);
            }
            (!text.is_empty()).then_some(Heading {
                first,
                last,
                text,
                label,
            })
        })
        .take(2)
        .collect()
}

/// The source of `node` with its escapes and character references decoded.
fn decode(node: &mdast::Node, source: &str, out: &mut String) {
    if let mdast::Node::Text(text) = node {
        out.push_str(&text.value);
        return;
    }
    let Some(at) = node.position() else { return };
    let mut done = at.start.offset;
    for child in node.children().into_iter().flatten() {
        if let Some(inner) = child.position() {
            out.push_str(&source[done..inner.start.offset]);
            decode(child, source, out);
            done = inner.end.offset;
        }
    }
    out.push_str(&source[done..at.end.offset]);
}

/// `proposedPlanTitle`.
pub fn title(markdown: &str) -> Option<String> {
    let source = normalized(markdown);
    let first = headings(&source).into_iter().next()?;
    let lines: Vec<&str> = first.label.split('\n').collect();
    let joined = lines
        .iter()
        .enumerate()
        .map(|(index, line)| {
            let line = if index > 0 {
                line.trim_start_matches(is_space)
            } else {
                line
            };
            if index + 1 < lines.len() {
                line.trim_end_matches(is_space)
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    let title = trim(&joined);
    (!title.is_empty()).then(|| title.to_owned())
}

/// `displayedPlanMarkdown`: the plan without its title and a "Summary" heading under it.
pub fn displayed(markdown: &str) -> String {
    displayed_parts(markdown).0
}

/// [`displayed`], and the line that only keeps two lists apart.
fn displayed_parts(markdown: &str) -> (String, Option<usize>) {
    let source = normalized(markdown);
    let mut found = headings(&source).into_iter();
    let (title, next) = (found.next(), found.next());
    let lines: Vec<&str> = source.trim_end_matches(is_space).split('\n').collect();
    let mut start = 0;
    let mut comment: Option<usize> = None;
    // Comments before the title that are not alone, as line ranges.
    let mut preamble: Vec<(usize, usize)> = Vec::new();
    for line in &lines {
        let unindented = line.trim_start_matches(' ');
        if comment.is_none() && line.len() - unindented.len() <= 3 && unindented.starts_with("<!--")
        {
            comment = Some(start);
        }
        match comment {
            None if !trim(line).is_empty() && heading_text(line) != Some("") => break,
            None => {}
            Some(opened) => {
                if let Some(end) = line.find("-->") {
                    if !preamble.is_empty() || !trim(&line[end + 3..]).is_empty() {
                        preamble.push((opened, start + 1));
                    }
                    comment = None;
                }
            }
        }
        start += 1;
    }
    let first_block = preamble.first().map(|(from, _)| *from);
    if title.is_none()
        && let Some(from) = first_block
    {
        return (lines[from..].join("\n"), None);
    }
    let content_start = start;
    if let Some(title) = &title {
        start = title.last + 1;
    }
    let skip_blank = |mut at: usize| {
        while lines.get(at).is_some_and(|line| trim(line).is_empty()) {
            at += 1;
        }
        at
    };
    start = skip_blank(start);
    let is_summary = |text: &str| text.to_lowercase() == "summary";
    if lines
        .get(start)
        .and_then(|line| heading_text(line))
        .is_some_and(is_summary)
    {
        start += 1;
    } else if let Some(next) = next.filter(|next| next.first == start && is_summary(&next.text)) {
        start = next.last + 1;
    }
    start = skip_blank(start);
    let body = lines.get(start..).unwrap_or_default().join("\n");
    if let Some(title) = title.filter(|title| title.first > content_start) {
        let before = lines[first_block.unwrap_or(content_start)..title.first].join("\n");
        let before = before.trim_end_matches(is_space);
        if body.is_empty() {
            return (before.to_owned(), None);
        }
        // An unused definition keeps lists on both sides separate.
        let used: HashSet<&str> = before
            .split(|c: char| !c.is_ascii_digit())
            .chain(body.split(|c: char| !c.is_ascii_digit()))
            .collect();
        let label = (0..)
            .find(|label: &usize| !used.contains(label.to_string().as_str()))
            .unwrap_or_default();
        let separator = before.split('\n').count() + 1;
        return (
            format!("{before}\n\n[{label}]: <>\n\n{body}"),
            Some(separator),
        );
    }
    if preamble.is_empty() {
        return (body, None);
    }
    let preamble = preamble
        .iter()
        .map(|(from, to)| lines[*from..*to].join("\n"))
        .collect::<Vec<_>>()
        .join("\n");
    let markdown = if body.is_empty() {
        preamble
    } else {
        format!("{preamble}\n\n{body}")
    };
    (markdown, None)
}

/// `buildCollapsedProposedPlanPreviewMarkdown`: the first `most` lines with text, any open code
/// fence closed, and "..." when more follows.
pub fn preview(markdown: &str, most: usize) -> String {
    let (shown, separator) = displayed_parts(markdown);
    let mut lines: Vec<String> = Vec::new();
    let (mut visible, mut more) = (0, false);
    let mut fence: Option<(char, usize, &str)> = None;
    for (index, line) in shown.split('\n').enumerate() {
        let has_text = Some(index) != separator && !trim(line).is_empty();
        if has_text && visible >= most {
            more = true;
            break;
        }
        lines.push(line.to_owned());
        visible += usize::from(has_text);
        let bare = line.trim_start_matches(' ');
        let (indent, mark) = (line.len() - bare.len(), bare.chars().next());
        let Some(mark @ ('`' | '~')) = mark.filter(|_| indent <= 3) else {
            continue;
        };
        let length = bare.len() - bare.trim_start_matches(mark).len();
        if length < 3 || (mark == '`' && bare[length..].contains('`')) {
            continue;
        }
        match fence {
            None => fence = Some((mark, length, &line[..indent])),
            Some((open, least, _)) => {
                if mark == open && length >= least && trim(line).len() == length {
                    fence = None;
                }
            }
        }
    }
    while lines.last().is_some_and(|line| trim(line).is_empty()) {
        lines.pop();
    }
    if lines.is_empty() {
        let title = headings(&normalized(markdown)).into_iter().next();
        return title.map_or_else(|| "Plan preview unavailable.".into(), |title| title.text);
    }
    if let Some((mark, length, indent)) = fence {
        lines.push(format!("{indent}{}", mark.to_string().repeat(length)));
    }
    if more {
        lines.extend([String::new(), "...".into()]);
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::preview;

    #[test]
    fn a_cut_preview_closes_its_code() {
        let plan = "# Plan\n\n## Summary\n\nOne\n\n```ts\nlet a = 1;\nlet b = 2;\n```\n";
        assert_eq!(preview(plan, 3), "One\n\n```ts\nlet a = 1;\n```\n\n...");
        assert_eq!(
            preview(plan, 9),
            "One\n\n```ts\nlet a = 1;\nlet b = 2;\n```"
        );
        assert_eq!(preview("# Only a title", 9), "Only a title");
    }
}
