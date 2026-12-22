//! What the chat rearranges in a parsed message before rendering it: GitHub's alerts
//! (`markdownGithubAlerts.ts`) and images on lines of their own (`markdownPipeline.ts`).

use markdown::mdast::{Break, Node, Text};

const ALERTS: [&str; 5] = [
    "[!NOTE]",
    "[!TIP]",
    "[!IMPORTANT]",
    "[!WARNING]",
    "[!CAUTION]",
];

pub fn arrange(node: &mut Node) {
    if let Node::Paragraph(paragraph) = node {
        break_around_images(&mut paragraph.children);
        return;
    }
    for child in node.children_mut().into_iter().flatten() {
        arrange(child);
    }
    if let Node::Blockquote(quote) = node {
        drop_alert_marker(&mut quote.children);
    }
}

/// `readGithubAlert`: the marker shows as the callout's icon.
fn drop_alert_marker(quote: &mut Vec<Node>) {
    let Some(Node::Paragraph(paragraph)) = quote.first_mut() else {
        return;
    };
    let is_alone = paragraph.children.len() == 1;
    let Some(Node::Text(text)) = paragraph.children.first_mut() else {
        return;
    };
    let is_marker = |marker: &&&str| {
        text.value
            .get(..marker.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(marker))
    };
    let Some(marker) = ALERTS.iter().find(is_marker) else {
        return;
    };
    let rest = &text.value[marker.len()..];
    let after = rest
        .strip_prefix("\r\n")
        .or(rest.strip_prefix(['\r', '\n']));
    let kept = match after {
        Some(after) => after.to_owned(),
        None if rest.is_empty() && is_alone => String::new(),
        None => return,
    };
    if !kept.is_empty() {
        text.value = kept;
        return;
    }
    paragraph.children.remove(0);
    if paragraph.children.is_empty() {
        quote.remove(0);
    }
}

fn is_blank(character: char) -> bool {
    matches!(character, ' ' | '\t')
}

fn is_image(node: &Node) -> bool {
    match node {
        Node::Image(_) | Node::ImageReference(_) => true,
        Node::Link(link) => matches!(&link.children[..], [only] if is_image(only)),
        Node::LinkReference(link) => matches!(&link.children[..], [only] if is_image(only)),
        _ => false,
    }
}

fn ends_line(node: Option<&Node>) -> bool {
    match node {
        None | Some(Node::Break(_)) => true,
        Some(Node::Text(text)) => text
            .value
            .trim_end_matches(is_blank)
            .ends_with(['\r', '\n']),
        _ => false,
    }
}

fn starts_line(node: Option<&Node>) -> bool {
    match node {
        None | Some(Node::Break(_)) => true,
        Some(Node::Text(text)) => text
            .value
            .trim_start_matches(is_blank)
            .starts_with(['\r', '\n']),
        _ => false,
    }
}

fn is_blank_text(node: &Node) -> bool {
    matches!(node, Node::Text(text) if text.value.trim().is_empty())
}

/// `trailingImagesStart`: where the images a caption line ends in begin.
fn trailing_images(children: &[Node]) -> Option<usize> {
    let mut start = None;
    for (index, child) in children.iter().enumerate().rev() {
        if is_image(child) {
            start = Some(index);
        } else if !matches!(child, Node::Break(_)) && !is_blank_text(child) {
            return start;
        }
    }
    None
}

fn line_break() -> Node {
    Node::Break(Break { position: None })
}

fn without_line_start(value: &str) -> &str {
    let rest = value.trim_start_matches(is_blank);
    rest.strip_prefix("\r\n")
        .or(rest.strip_prefix(['\r', '\n']))
        .unwrap_or(value)
}

fn without_line_end(value: &str) -> &str {
    let rest = value.trim_end_matches(is_blank);
    let line = rest
        .strip_suffix("\r\n")
        .or(rest.strip_suffix(['\r', '\n']))
        .unwrap_or(rest);
    line.trim_end_matches(is_blank)
}

/// `breakLinesAroundImages`.
fn break_around_images(children: &mut Vec<Node>) {
    if !children.iter().any(is_image) {
        return;
    }
    let owns_line: Vec<bool> = (0..children.len())
        .map(|index| {
            is_image(&children[index])
                && ends_line(index.checked_sub(1).map(|before| &children[before]))
                && starts_line(children.get(index + 1))
        })
        .collect();
    let trailing = trailing_images(children);
    let before_trailing: Vec<bool> = (0..children.len())
        .map(|index| {
            trailing == Some(index + 1)
                && !(is_blank_text(&children[index])
                    && ends_line(index.checked_sub(1).map(|before| &children[before])))
        })
        .collect();
    let mut arranged = Vec::with_capacity(children.len() + 2);
    for (index, child) in std::mem::take(children).into_iter().enumerate() {
        let before_trailing = before_trailing[index];
        let Node::Text(text) = child else {
            let breaks = before_trailing && !matches!(child, Node::Break(_));
            arranged.push(child);
            if breaks {
                arranged.push(line_break());
            }
            continue;
        };
        let after_image = index > 0 && owns_line[index - 1];
        let before_image = owns_line.get(index + 1) == Some(&true);
        let mut value = text.value.as_str();
        if after_image {
            value = without_line_start(value);
            arranged.push(line_break());
        }
        let ends = value.trim_end_matches(is_blank).ends_with(['\r', '\n']);
        let breaks = (before_image && ends) || before_trailing;
        if breaks {
            value = without_line_end(value);
        }
        if !value.is_empty() {
            arranged.push(Node::Text(Text {
                value: value.to_owned(),
                position: text.position.clone(),
            }));
        }
        if breaks {
            arranged.push(line_break());
        }
    }
    *children = arranged;
}
