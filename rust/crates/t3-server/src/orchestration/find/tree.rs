//! A message's markdown as the elements the chat renders (`packages/shared/src/markdownPipeline.ts`
//! and `mdast-util-to-hast`). Text and tags are all Find needs, so attributes are kept only where
//! they decide what is shown.

use std::collections::HashMap;
use std::sync::LazyLock;

use markdown::mdast;
use regex::Regex;

#[derive(Default)]
pub struct Node {
    /// Empty for text, raw HTML and the root.
    pub tag: String,
    pub text: String,
    /// HTML as written: user messages show it, replies parse it.
    pub is_raw: bool,
    pub href: Option<String>,
    pub image: Option<Image>,
    /// A code span outside links, which a file chip may replace.
    pub is_inline_code: bool,
    /// Read out by screen readers only.
    pub is_hidden: bool,
    pub is_footnote: bool,
    /// Raw HTML directly in a list item.
    pub in_list_item: bool,
    pub children: Vec<Node>,
}

#[derive(Default)]
pub struct Image {
    pub src: String,
    pub dark: Option<String>,
    pub light: Option<String>,
    pub alt: String,
}

fn text(value: impl Into<String>) -> Node {
    Node {
        text: value.into(),
        ..Node::default()
    }
}

fn raw(value: impl Into<String>) -> Node {
    Node {
        text: value.into(),
        is_raw: true,
        ..Node::default()
    }
}

fn element(tag: impl Into<String>, children: Vec<Node>) -> Node {
    Node {
        tag: tag.into(),
        children,
        ..Node::default()
    }
}

/// Where a message's lines break.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Style {
    User,
    Reply {
        line_breaks: bool,
        /// Claude's insight blocks show as callouts.
        has_insights: bool,
    },
}

pub struct Document {
    pub root: Node,
    /// The destinations whose files the labels must tell apart.
    pub targets: Vec<String>,
}

pub fn parse(source: &str, style: Style) -> Document {
    let mut options = markdown::ParseOptions::gfm();
    // Users type paths like ~/a, which a single tilde would strike through.
    options.gfm_strikethrough_single_tilde = style != Style::User;
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    let rewritten = match style {
        Style::Reply {
            has_insights: true, ..
        } => super::insights::as_quotes(source, &options),
        _ => None,
    };
    let source = rewritten.as_deref().unwrap_or(source);
    // Any text is markdown; only MDX, which is off, can fail to parse.
    let mut tree = markdown::to_mdast(source, &options).ok();
    let escaped = tree
        .as_ref()
        .and_then(|tree| without_misreadings(tree, source));
    if let Some(escaped) = &escaped {
        tree = markdown::to_mdast(escaped, &options).ok();
    }
    let source = escaped.as_deref().unwrap_or(source);
    if let Some(tree) = &mut tree {
        super::blocks::arrange(tree);
    }
    let mut converter = Converter {
        source,
        line_breaks: !matches!(
            style,
            Style::Reply {
                line_breaks: false,
                ..
            }
        ),
        definitions: HashMap::new(),
        footnotes: HashMap::new(),
        calls: Vec::new(),
        targets: Vec::new(),
        in_link: false,
    };
    if let Some(tree) = &tree {
        converter.define(tree);
    }
    let children = converter.all(tree.as_ref().and_then(mdast::Node::children));
    let mut root = element("", separated(children, false));
    if let Some(section) = converter.footnote_section() {
        root.children.push(text("\n"));
        root.children.push(section);
    }
    super::html::link_bare_paths(&mut root);
    if style != Style::User {
        root = super::html::render(root);
    }
    Document {
        root,
        targets: converter.targets,
    }
}

/// The source with the characters escaped that the parser misreads, for a second parse, or none.
/// It takes a list that does not start at 1 right after a paragraph for a list once another list
/// has ended there, and `<truncated 12 bytes>` for HTML.
fn without_misreadings(tree: &mdast::Node, source: &str) -> Option<String> {
    static NOT_A_TAG: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^<([A-Za-z][A-Za-z0-9-]*)\s+[0-9]").expect("valid pattern"));
    fn find(node: &mdast::Node, source: &str, found: &mut Vec<usize>) {
        let children = node.children().map_or(&[][..], Vec::as_slice);
        for pair in children.windows(2) {
            if let [mdast::Node::Paragraph(before), mdast::Node::List(list)] = pair
                && list.start.is_some_and(|start| start != 1)
                && let (Some(before), Some(at)) = (&before.position, &list.position)
                && at.start.line == before.end.line + 1
                && let Some(digits) = source[at.start.offset..].find(['.', ')'])
            {
                found.push(at.start.offset + digits);
            }
        }
        for child in children {
            if let mdast::Node::Html(html) = child
                && let Some(at) = &html.position
                && let Some(tag) = NOT_A_TAG.captures(&html.value)
                && !super::html::starts_block(&tag[1])
            {
                found.push(at.start.offset);
            }
            find(child, source, found);
        }
    }
    let mut found = Vec::new();
    find(tree, source, &mut found);
    if found.is_empty() {
        return None;
    }
    found.sort_unstable();
    let mut escaped = source.to_owned();
    for at in found.into_iter().rev() {
        escaped.insert(at, '\\');
    }
    Some(escaped)
}

/// `state.wrap`: block children on lines of their own.
fn separated(nodes: Vec<Node>, is_loose: bool) -> Vec<Node> {
    let mut wrapped = Vec::with_capacity(nodes.len() * 2 + 1);
    let has_nodes = !nodes.is_empty();
    if is_loose {
        wrapped.push(text("\n"));
    }
    for (index, node) in nodes.into_iter().enumerate() {
        if index > 0 {
            wrapped.push(text("\n"));
        }
        wrapped.push(node);
    }
    if is_loose && has_nodes {
        wrapped.push(text("\n"));
    }
    wrapped
}

/// `normalizeUri` (micromark): percent-encodes what a URL cannot hold as written.
fn encode_url(url: &str) -> String {
    let bytes = url.as_bytes();
    let mut out = String::with_capacity(url.len());
    for (at, byte) in bytes.iter().enumerate() {
        let is_escape = *byte == b'%'
            && bytes.len() > at + 2
            && bytes[at + 1].is_ascii_alphanumeric()
            && bytes[at + 2].is_ascii_alphanumeric();
        if is_escape || byte.is_ascii_alphanumeric() || b"!#$&'()*+,-./:;=?@_~".contains(byte) {
            out.push(char::from(*byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// A link's address, with a Windows path made the file URL a sanitizer keeps.
fn link_address(url: &str) -> String {
    let path = url.replace("%5C", "\\").replace("%5c", "\\");
    let bytes = path.as_bytes();
    if bytes.len() > 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\')
    {
        return encode_url(&format!("file:///{}", path.replace('\\', "/")));
    }
    encode_url(url)
}

struct Converter<'a> {
    source: &'a str,
    line_breaks: bool,
    definitions: HashMap<&'a str, &'a mdast::Definition>,
    footnotes: HashMap<&'a str, &'a mdast::FootnoteDefinition>,
    /// Footnotes in calling order, with how often each was called.
    calls: Vec<(&'a str, usize)>,
    targets: Vec<String>,
    in_link: bool,
}

impl<'a> Converter<'a> {
    fn define(&mut self, node: &'a mdast::Node) {
        match node {
            mdast::Node::Definition(definition) => {
                self.definitions
                    .entry(&definition.identifier)
                    .or_insert(definition);
            }
            mdast::Node::FootnoteDefinition(note) => {
                self.footnotes.entry(&note.identifier).or_insert(note);
            }
            _ => {}
        }
        for child in node.children().into_iter().flatten() {
            self.define(child);
        }
    }

    fn all(&mut self, nodes: Option<&'a Vec<mdast::Node>>) -> Vec<Node> {
        let mut converted = Vec::new();
        for node in nodes.into_iter().flatten() {
            self.convert(node, &mut converted);
        }
        converted
    }

    fn convert(&mut self, node: &'a mdast::Node, out: &mut Vec<Node>) {
        let tag = match node {
            mdast::Node::Text(prose) => return self.prose(&prose.value, out),
            mdast::Node::Paragraph(_) => "p",
            mdast::Node::Heading(heading) => {
                let children = self.all(Some(&heading.children));
                out.push(element(format!("h{}", heading.depth), children));
                return;
            }
            mdast::Node::Emphasis(_) => "em",
            mdast::Node::Strong(_) => "strong",
            mdast::Node::Delete(_) => "del",
            mdast::Node::ThematicBreak(_) => "hr",
            mdast::Node::Break(_) => {
                out.push(element("br", Vec::new()));
                out.push(text("\n"));
                return;
            }
            mdast::Node::Blockquote(quote) => {
                let children = self.all(Some(&quote.children));
                out.push(element("blockquote", separated(children, true)));
                return;
            }
            mdast::Node::List(list) => return out.push(self.list(list)),
            mdast::Node::Code(code) => {
                let value = if code.value.is_empty() {
                    String::new()
                } else {
                    format!("{}\n", code.value)
                };
                out.push(element("pre", vec![element("code", vec![text(value)])]));
                return;
            }
            mdast::Node::InlineCode(code) => {
                self.targets
                    .extend(super::links::code_candidate(&code.value));
                let mut shown = element("code", vec![text(code.value.replace('\n', " "))]);
                shown.is_inline_code = !self.in_link;
                out.push(shown);
                return;
            }
            mdast::Node::Html(html) => return out.push(raw(&html.value)),
            mdast::Node::Link(link) => {
                let is_written = link
                    .position
                    .as_ref()
                    .is_some_and(|at| self.source[at.start.offset..].starts_with('['));
                if is_written {
                    self.targets.push(link.url.clone());
                }
                return out.push(self.link(&link.url, &link.children));
            }
            mdast::Node::LinkReference(link) => {
                if let Some(definition) = self.definitions.get(link.identifier.as_str()).copied() {
                    out.push(self.link(&definition.url, &link.children));
                }
                return;
            }
            mdast::Node::Image(image) => {
                self.targets.push(image.url.clone());
                return out.push(picture(&image.url, &image.alt));
            }
            mdast::Node::ImageReference(image) => {
                if let Some(definition) = self.definitions.get(image.identifier.as_str()) {
                    out.push(picture(&definition.url, &image.alt));
                }
                return;
            }
            mdast::Node::FootnoteReference(call) => {
                if self.footnotes.contains_key(call.identifier.as_str()) {
                    out.push(self.footnote_call(&call.identifier));
                }
                return;
            }
            mdast::Node::Table(table) => return out.push(self.table(table)),
            _ => return,
        };
        let children = self.all(node.children());
        out.push(element(tag, children));
    }

    fn link(&mut self, url: &str, label: &'a Vec<mdast::Node>) -> Node {
        let outer = std::mem::replace(&mut self.in_link, true);
        let mut link = element("a", self.all(Some(label)));
        self.in_link = outer;
        link.href = Some(link_address(url));
        link
    }

    fn list(&mut self, list: &'a mdast::List) -> Node {
        let is_loose = |item: &mdast::Node| match item {
            mdast::Node::ListItem(item) => item.spread,
            _ => false,
        };
        let is_loose = list.spread || list.children.iter().any(is_loose);
        let items = list
            .children
            .iter()
            .filter_map(|item| match item {
                mdast::Node::ListItem(item) => Some(self.list_item(item, is_loose)),
                _ => None,
            })
            .collect();
        element(
            if list.ordered { "ol" } else { "ul" },
            separated(items, true),
        )
    }

    fn list_item(&mut self, item: &'a mdast::ListItem, is_loose: bool) -> Node {
        let mut content = self.all(Some(&item.children));
        for child in &mut content {
            child.in_list_item = child.is_raw;
        }
        if item.checked.is_some() {
            if content.first().is_none_or(|first| first.tag != "p") {
                content.insert(0, element("p", Vec::new()));
            }
            let head = &mut content[0].children;
            if !head.is_empty() {
                head.insert(0, text(" "));
            }
            head.insert(0, element("input", Vec::new()));
        }
        let ends_loose = content
            .last()
            .is_some_and(|last| is_loose || last.tag != "p");
        let mut children = Vec::new();
        for (index, child) in content.into_iter().enumerate() {
            if is_loose || index > 0 || child.tag != "p" {
                children.push(text("\n"));
            }
            if child.tag == "p" && !is_loose {
                children.extend(child.children);
            } else {
                children.push(child);
            }
        }
        if ends_loose {
            children.push(text("\n"));
        }
        element("li", children)
    }

    fn table(&mut self, table: &'a mdast::Table) -> Node {
        let mut rows = Vec::new();
        for row in &table.children {
            let tag = if rows.is_empty() { "th" } else { "td" };
            let mut cells: Vec<Node> = row
                .children()
                .into_iter()
                .flatten()
                .take(table.align.len())
                .map(|cell| element(tag, self.all(cell.children())))
                .collect();
            cells.resize_with(table.align.len(), || element(tag, Vec::new()));
            rows.push(element("tr", separated(cells, true)));
        }
        let body = rows.split_off(rows.len().min(1));
        let mut parts = vec![element("thead", separated(rows, true))];
        if !body.is_empty() {
            parts.push(element("tbody", separated(body, true)));
        }
        element("table", separated(parts, true))
    }

    fn footnote_call(&mut self, identifier: &'a str) -> Node {
        let number = match self.calls.iter().position(|(id, _)| *id == identifier) {
            Some(index) => {
                self.calls[index].1 += 1;
                index + 1
            }
            None => {
                self.calls.push((identifier, 1));
                self.calls.len()
            }
        };
        let mut link = element("a", vec![text(number.to_string())]);
        link.href = Some("#user-content-fn".into());
        element("sup", vec![link])
    }

    /// The notes at the end, each followed by a way back to where it was called.
    fn footnote_section(&mut self) -> Option<Node> {
        let mut items = Vec::new();
        // A note may call further notes, which are then listed too.
        while let Some((identifier, _)) = self.calls.get(items.len()).copied() {
            let note = self.footnotes.get(identifier).copied()?;
            let mut content = self.all(Some(&note.children));
            let calls = self.calls[items.len()].1;
            let mut back = Vec::new();
            for call in 1..=calls {
                if call > 1 {
                    back.push(text(" "));
                }
                let mut label = vec![text("↩")];
                if call > 1 {
                    label.push(element("sup", vec![text(call.to_string())]));
                }
                let mut link = element("a", label);
                link.href = Some("#user-content-fnref".into());
                back.push(link);
            }
            match content.last_mut().filter(|last| last.tag == "p") {
                Some(last) => {
                    last.children.push(text(" "));
                    last.children.append(&mut back);
                }
                None => content.append(&mut back),
            }
            let mut item = element("li", separated(content, true));
            item.is_footnote = true;
            items.push(item);
        }
        if items.is_empty() {
            return None;
        }
        let mut heading = element("h2", vec![text("Footnotes")]);
        heading.is_hidden = true;
        Some(element(
            "section",
            vec![
                heading,
                text("\n"),
                element("ol", separated(items, true)),
                text("\n"),
            ],
        ))
    }

    /// Prose, with Codex's inline directives rendered and, where lines render as lines, broken.
    fn prose(&mut self, value: &str, out: &mut Vec<Node>) {
        static DIRECTIVE: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r#":codex-(file-citation|followup)(?:\[([^\]\n]*)\])?\{((?:[^"'}]|"[^"]*"|'[^']*')*)\}"#)
                .expect("valid pattern")
        });
        let mut done = 0;
        if value.contains(":codex-") {
            for directive in DIRECTIVE.captures_iter(value) {
                let whole = directive.get(0).expect("the whole match");
                let part = |group: usize| directive.get(group).map_or("", |part| part.as_str());
                let label = part(2).trim();
                let shown = if part(1) == "followup" {
                    let is_follow_up = !label.is_empty()
                        && super::codex::attribute(part(3), "prompt")
                            .is_some_and(|prompt| !prompt.trim().is_empty());
                    is_follow_up.then(|| element("span", vec![text(part(2))]))
                } else {
                    super::codex::file_citation(part(3))
                        .filter(|_| !self.in_link)
                        .map(|citation| {
                            self.targets.push(citation.href.clone());
                            let mut link = element("a", vec![text(citation.label)]);
                            link.href = Some(link_address(&citation.href));
                            link
                        })
                };
                if let Some(shown) = shown {
                    self.lines(&value[done..whole.start()], out);
                    out.push(shown);
                    done = whole.end();
                }
            }
        }
        self.lines(&value[done..], out);
    }

    fn lines(&self, value: &str, out: &mut Vec<Node>) {
        let mut lines = value.split('\n').peekable();
        let mut joined = String::new();
        let mut is_first = true;
        while let Some(line) = lines.next() {
            let mut line = line.strip_suffix('\r').unwrap_or(line);
            if !is_first {
                line = line.trim_start_matches([' ', '\t']);
            }
            if lines.peek().is_some() {
                line = line.trim_end_matches([' ', '\t']);
            }
            joined.push_str(line);
            is_first = false;
            if lines.peek().is_none() {
                break;
            }
            if self.line_breaks {
                if !joined.is_empty() {
                    out.push(text(std::mem::take(&mut joined)));
                }
                out.push(element("br", Vec::new()));
            }
            joined.push('\n');
        }
        if !joined.is_empty() {
            out.push(text(joined));
        }
    }
}

fn picture(url: &str, alt: &str) -> Node {
    let mut image = element("img", Vec::new());
    image.image = Some(Image {
        src: encode_url(url),
        alt: alt.to_owned(),
        ..Image::default()
    });
    image
}
