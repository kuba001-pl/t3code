//! HTML in replies, parsed into the message's elements and sanitized as the chat does
//! (`rehype-raw`, `CHAT_MARKDOWN_SANITIZE_SCHEMA`), and full paths in prose made links.

use std::collections::{HashMap, HashSet};

use super::links;
use super::tree::{Image, Node};

/// GitHub's allowed tags; any other tag is dropped and its content kept.
const ALLOWED: &[&str] = &[
    "a",
    "b",
    "blockquote",
    "br",
    "code",
    "dd",
    "del",
    "details",
    "div",
    "dl",
    "dt",
    "em",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "hr",
    "i",
    "img",
    "input",
    "ins",
    "kbd",
    "li",
    "ol",
    "p",
    "picture",
    "pre",
    "q",
    "rp",
    "rt",
    "ruby",
    "s",
    "samp",
    "section",
    "source",
    "span",
    "strike",
    "strong",
    "sub",
    "summary",
    "sup",
    "table",
    "tbody",
    "td",
    "tfoot",
    "th",
    "thead",
    "tr",
    "tt",
    "ul",
    "var",
];
const VOID: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source",
    "track", "wbr",
];
/// Start tags an HTML parser closes an open paragraph for.
const CLOSES_PARAGRAPH: &[&str] = &[
    "address",
    "article",
    "aside",
    "blockquote",
    "center",
    "details",
    "dialog",
    "dir",
    "div",
    "dl",
    "fieldset",
    "figcaption",
    "figure",
    "footer",
    "form",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "hgroup",
    "hr",
    "li",
    "main",
    "menu",
    "nav",
    "ol",
    "p",
    "pre",
    "search",
    "section",
    "summary",
    "table",
    "ul",
    "dd",
    "dt",
];
const RAW_TEXT: &[&str] = &[
    "script", "style", "textarea", "title", "xmp", "iframe", "noembed", "noframes",
];
const LINK_SCHEMES: &[&str] = &[
    "http",
    "https",
    "irc",
    "ircs",
    "mailto",
    "xmpp",
    "file",
    "sandbox",
    "t3-citation",
    "t3-context",
];

/// Raw `<a>` tags are siblings of the text they hold, so they are followed the way a browser will.
#[derive(Default)]
struct Anchors {
    /// Bare `<a>` tags that never close, which stay text.
    bare: HashSet<usize>,
    /// The anchor each piece of text is in: none for one with attributes.
    around: HashMap<usize, Option<usize>>,
    open: Vec<Option<usize>>,
    seen: usize,
}

impl Anchors {
    fn of(root: &Node) -> Self {
        let mut anchors = Self::default();
        anchors.visit(root);
        let open = std::mem::take(&mut anchors.open);
        anchors.bare.extend(open.into_iter().flatten());
        anchors
    }

    /// One anchor with attributes closes another; bare ones inside it stay text.
    fn close_attributed(&mut self) {
        if let Some(outer) = self.open.iter().rposition(Option::is_none) {
            let closed: Vec<usize> = self.open.drain(outer..).flatten().collect();
            self.bare.extend(closed);
        }
    }

    fn visit(&mut self, node: &Node) {
        let index = self.seen;
        self.seen += 1;
        if node.is_raw {
            for token in tokens(&node.text) {
                match token {
                    Token::Open(tag) if tag.name == "a" => {
                        let is_bare = tag.attributes.is_empty() && tag.is_whole(&node.text);
                        if !is_bare {
                            self.close_attributed();
                        }
                        self.open.push(is_bare.then_some(index));
                    }
                    Token::Close(name) if name == "a" => {
                        self.open.pop();
                    }
                    _ => {}
                }
            }
        } else if let Some(anchor) = self.open.last()
            && node.tag.is_empty()
        {
            let is_attributed = self.open.contains(&None);
            self.around.insert(index, anchor.filter(|_| !is_attributed));
        }
        // Markdown links close raw ones, including any opened in their label.
        if node.tag == "a" {
            self.close_attributed();
        }
        for child in &node.children {
            self.visit(child);
        }
        if node.tag == "a" {
            self.close_attributed();
        }
    }

    fn holds(&self, index: usize) -> bool {
        self.around
            .get(&index)
            .is_some_and(|anchor| anchor.is_none_or(|bare| !self.bare.contains(&bare)))
    }
}

/// `remarkLinkAbsoluteFilePaths`.
pub fn link_bare_paths(root: &mut Node) {
    let anchors = Anchors::of(root);
    link_within(root, &anchors, &mut 0, false);
}

fn link_within(node: &mut Node, anchors: &Anchors, seen: &mut usize, is_literal: bool) {
    *seen += 1;
    let is_literal = is_literal || matches!(node.tag.as_str(), "a" | "code");
    let mut linked = Vec::with_capacity(node.children.len());
    for mut child in std::mem::take(&mut node.children) {
        let index = *seen;
        link_within(&mut child, anchors, seen, is_literal);
        let is_prose = child.tag.is_empty() && !child.is_raw && !is_literal;
        if !is_prose || anchors.holds(index) {
            linked.push(child);
            continue;
        }
        let mut done = 0;
        for (at, path) in links::bare_paths(&child.text) {
            let plain = |text: &str| Node {
                text: text.to_owned(),
                ..Node::default()
            };
            if at > done {
                linked.push(plain(&child.text[done..at]));
            }
            linked.push(Node {
                tag: "a".into(),
                href: Some(path.to_owned()),
                children: vec![plain(path)],
                ..Node::default()
            });
            done = at + path.len();
        }
        if done == 0 {
            linked.push(child);
        } else if done < child.text.len() {
            child.text.drain(..done);
            linked.push(child);
        }
    }
    node.children = linked;
}

/// Whether a tag with this name starts an HTML block whatever its attributes.
pub fn starts_block(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    CLOSES_PARAGRAPH.contains(&name.as_str()) || RAW_TEXT.contains(&name.as_str())
}

/// The tree with its HTML parsed and only what the chat allows left.
pub fn render(mut root: Node) -> Node {
    if has_raw(&root) {
        let anchors = Anchors::of(&root);
        let mut parser = Parser {
            stack: vec![Node::default()],
            anchors,
            seen: 1,
            in_script: false,
        };
        for child in root.children {
            parser.add(child);
        }
        while parser.stack.len() > 1 {
            parser.pop();
        }
        root = parser.stack.remove(0);
    }
    root.children = sanitized(root.children);
    root
}

fn has_raw(node: &Node) -> bool {
    node.is_raw || node.children.iter().any(has_raw)
}

struct Parser {
    /// The open elements, the root first.
    stack: Vec<Node>,
    anchors: Anchors,
    seen: usize,
    in_script: bool,
}

impl Parser {
    fn pop(&mut self) {
        if let Some(done) = self.stack.pop()
            && let Some(parent) = self.stack.last_mut()
        {
            parent.children.push(done);
        }
    }

    fn append(&mut self, node: Node) {
        if let Some(open) = self.stack.last_mut() {
            open.children.push(node);
        }
    }

    fn open(&mut self, element: Node) {
        let tag = element.tag.as_str();
        if matches!(tag, "tr" | "td" | "th" | "thead" | "tbody" | "tfoot")
            && !self.stack.iter().any(|open| open.tag == "table")
        {
            return;
        }
        if CLOSES_PARAGRAPH.contains(&tag) {
            self.close("p");
        }
        if matches!(tag, "a" | "li" | "td" | "th" | "tr") {
            self.close(tag);
        }
        if VOID.contains(&tag) {
            self.append(element);
        } else {
            self.stack.push(element);
        }
    }

    fn close(&mut self, tag: &str) {
        let Some(at) = self.stack.iter().rposition(|open| open.tag == tag) else {
            return;
        };
        // A paragraph, link or item inside a nested block is not the one around the block.
        let is_barrier = |open: &Node| {
            matches!(open.tag.as_str(), "table" | "td" | "th" | "ul" | "ol")
                && open.tag != tag
                && matches!(tag, "p" | "a" | "li" | "td" | "th" | "tr")
        };
        if at == 0 || self.stack[at + 1..].iter().any(is_barrier) {
            return;
        }
        while self.stack.len() > at {
            self.pop();
        }
    }

    fn add(&mut self, mut node: Node) {
        let index = self.seen;
        self.seen += 1;
        if self.in_script {
            // Inline, a script's content and end tag are nodes of their own.
            self.in_script = !(node.is_raw && node.text.to_ascii_lowercase().contains("</script"));
            for child in node.children {
                self.add(child);
            }
            return;
        }
        if node.is_raw {
            if self.anchors.bare.contains(&index) {
                node.is_raw = false;
                self.append(node);
            } else {
                self.add_html(&node.text);
            }
            return;
        }
        if node.tag.is_empty() {
            self.append(node);
            return;
        }
        let children = std::mem::take(&mut node.children);
        let tag = node.tag.clone();
        self.open(node);
        for child in children {
            self.add(child);
        }
        if !VOID.contains(&tag.as_str()) {
            self.close(&tag);
        }
    }

    fn add_html(&mut self, html: &str) {
        let lower = html.to_ascii_lowercase();
        self.in_script = lower.starts_with("<script") && !lower.contains("</script");
        for token in tokens(html) {
            match token {
                Token::Text(text) => self.append(Node {
                    text: unescaped(text),
                    ..Node::default()
                }),
                Token::Close(name) => self.close(&name),
                Token::Open(tag) => self.open(tag.into_node()),
            }
        }
    }
}

struct Tag {
    name: String,
    attributes: Vec<(String, String)>,
    length: usize,
}

impl Tag {
    fn is_whole(&self, html: &str) -> bool {
        self.length == html.len()
    }

    fn take(&mut self, name: &str) -> Option<String> {
        let at = self.attributes.iter().position(|(key, _)| key == name)?;
        Some(self.attributes.swap_remove(at).1)
    }

    fn into_node(mut self) -> Node {
        let image = match self.name.as_str() {
            "img" => self.take("src").map(|src| Image {
                src,
                alt: self.take("alt").unwrap_or_default(),
                ..Image::default()
            }),
            // Held until the picture it belongs to is complete.
            "source" => self.take("srcset").map(|sources| {
                let url = sources.split_ascii_whitespace().next().unwrap_or_default();
                Image {
                    src: url.trim_end_matches(',').to_owned(),
                    alt: self.take("media").unwrap_or_default(),
                    ..Image::default()
                }
            }),
            _ => None,
        };
        Node {
            href: self.take("href"),
            is_hidden: self
                .take("class")
                .is_some_and(|class| class.split_whitespace().any(|name| name == "sr-only"))
                && self.name == "h2",
            image,
            tag: self.name,
            ..Node::default()
        }
    }
}

enum Token<'a> {
    Text(&'a str),
    Open(Tag),
    Close(String),
}

/// Splits HTML into its tags and the text between them; comments are dropped.
fn tokens(html: &str) -> Vec<Token<'_>> {
    let mut tokens = Vec::new();
    let (mut at, mut text_from) = (0, 0);
    while let Some(found) = html[at..].find('<') {
        let start = at + found;
        let rest = &html[start..];
        let is_name = |text: &str| text.starts_with(|c: char| c.is_ascii_alphabetic());
        let (token, length) = if rest.starts_with("<!--") {
            (None, rest.find("-->").map_or(rest.len(), |end| end + 3))
        } else if rest.starts_with("<!") || rest.starts_with("<?") {
            (None, rest.find('>').map_or(rest.len(), |end| end + 1))
        } else if rest.strip_prefix("</").is_some_and(is_name) {
            let length = rest.find('>').map_or(rest.len(), |end| end + 1);
            let name = rest[2..length].trim_end_matches('>');
            let name = name
                .split(|c: char| c.is_ascii_whitespace() || c == '/')
                .next()
                .unwrap_or_default();
            (Some(Token::Close(name.to_ascii_lowercase())), length)
        } else if is_name(&rest[1..]) {
            let tag = start_tag(rest);
            let length = tag.as_ref().map_or(rest.len(), |tag| tag.length);
            (tag.map(Token::Open), length)
        } else {
            at = start + 1;
            continue;
        };
        if start > text_from {
            tokens.push(Token::Text(&html[text_from..start]));
        }
        at = start + length;
        text_from = at;
        if let Some(Token::Open(tag)) = &token
            && RAW_TEXT.contains(&tag.name.as_str())
        {
            let end = html[at..]
                .to_ascii_lowercase()
                .find(&format!("</{}", tag.name))
                .map_or(html.len(), |end| at + end);
            if tag.name != "script" && end > at {
                tokens.push(Token::Text(&html[at..end]));
            }
            at = end;
            text_from = end;
            continue;
        }
        tokens.extend(token);
    }
    if text_from < html.len() {
        tokens.push(Token::Text(&html[text_from..]));
    }
    tokens
}

/// The tag `html` starts with, or none when it never ends.
fn start_tag(html: &str) -> Option<Tag> {
    let bytes = html.as_bytes();
    let is_end = |byte: u8| byte.is_ascii_whitespace() || matches!(byte, b'/' | b'>');
    let skip = |mut at: usize, stop: &dyn Fn(u8) -> bool| {
        while at < bytes.len() && !stop(bytes[at]) {
            at += 1;
        }
        at
    };
    let mut at = skip(1, &is_end);
    let name = html[1..at].to_ascii_lowercase();
    let mut attributes = Vec::new();
    loop {
        at = skip(at, &|byte| !byte.is_ascii_whitespace() && byte != b'/');
        if *bytes.get(at)? == b'>' {
            return Some(Tag {
                name,
                attributes,
                length: at + 1,
            });
        }
        let from = at;
        at = skip(at + 1, &|byte| is_end(byte) || byte == b'=');
        let key = html[from..at].to_ascii_lowercase();
        let equals = skip(at, &|byte| !byte.is_ascii_whitespace());
        let mut value = "";
        if bytes.get(equals) == Some(&b'=') {
            at = skip(equals + 1, &|byte| !byte.is_ascii_whitespace());
            match *bytes.get(at)? {
                quote @ (b'"' | b'\'') => {
                    let end = skip(at + 1, &|byte| byte == quote);
                    value = &html[at + 1..end];
                    at = end + 1;
                }
                _ => {
                    let end = skip(at, &|byte| byte.is_ascii_whitespace() || byte == b'>');
                    value = &html[at..end];
                    at = end;
                }
            }
        }
        attributes.push((key, unescaped(value)));
    }
}

/// Decodes character references, by reading the text as the markdown it would be.
fn unescaped(text: &str) -> String {
    if !text.contains('&') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let end = rest.find(';').filter(|end| *end <= 32);
        let decoded = end.and_then(|end| {
            let reference = &rest[..=end];
            let tree = markdown::to_mdast(reference, &markdown::ParseOptions::default()).ok()?;
            let shown = tree.to_string();
            (shown != reference).then_some((shown, end + 1))
        });
        let (shown, length) = decoded.unwrap_or_else(|| ("&".to_owned(), 1));
        out.push_str(&shown);
        rest = &rest[length..];
    }
    out.push_str(rest);
    out
}

/// Whether a link may keep its address: a relative one, or one of the allowed schemes.
fn is_allowed_address(address: &str) -> bool {
    match address.find([':', '/', '?', '#']) {
        Some(at) if address[at..].starts_with(':') => {
            LINK_SCHEMES.contains(&address[..at].to_ascii_lowercase().as_str())
        }
        _ => true,
    }
}

fn sanitized(nodes: Vec<Node>) -> Vec<Node> {
    let mut kept = Vec::with_capacity(nodes.len());
    for mut node in nodes {
        node.children = sanitized(std::mem::take(&mut node.children));
        if node.tag.is_empty() {
            kept.push(node);
            continue;
        }
        if !ALLOWED.contains(&node.tag.as_str()) {
            kept.append(&mut node.children);
            continue;
        }
        node.href = node.href.filter(|href| is_allowed_address(href));
        if node.tag == "picture" {
            move_sources_to_image(&mut node);
        }
        kept.push(node);
    }
    kept
}

/// `moveColorSchemeSourcesToImage`: a picture's variants per theme, on the image shown.
fn move_sources_to_image(picture: &mut Node) {
    let (sources, mut rest): (Vec<Node>, Vec<Node>) = std::mem::take(&mut picture.children)
        .into_iter()
        .partition(|child| child.tag == "source");
    if let Some(image) = rest.iter_mut().find_map(|child| child.image.as_mut()) {
        for source in sources.into_iter().filter_map(|source| source.image) {
            let media: String = source
                .alt
                .chars()
                .filter(|c| !c.is_ascii_whitespace())
                .collect();
            let variant = match media.to_ascii_lowercase().as_str() {
                "(prefers-color-scheme:dark)" => &mut image.dark,
                "(prefers-color-scheme:light)" => &mut image.light,
                _ => continue,
            };
            if variant.is_none() && !source.src.is_empty() {
                *variant = Some(source.src);
            }
        }
    }
    picture.children = rest;
}
