//! The text a message shows, split where a match cannot continue
//! (`packages/shared/src/threadFindText.ts`). Inline markup never splits a phrase.

use std::sync::LazyLock;

use fancy_regex::Regex;

use super::matches::is_space;
use super::tree::{self, Document, Node, Style};
use super::{codex, insights, legacy, links};
use crate::orchestration::composer_context::{parse_citation, parse_context_href};

const BLOCKS: &[&str] = &[
    "address",
    "article",
    "aside",
    "blockquote",
    "br",
    "dd",
    "details",
    "div",
    "dl",
    "dt",
    "figcaption",
    "figure",
    "footer",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "hr",
    "li",
    "main",
    "nav",
    "ol",
    "p",
    "pre",
    "section",
    "summary",
    "table",
    "tbody",
    "td",
    "th",
    "thead",
    "tr",
    "ul",
];
const ATTACHMENTS_ONLY: &str = "[User attached one or more files without additional text. Respond using the conversation context and the attached files.]";

/// `SKILL_MENTION_PATTERN` (`composerInlineTokens.ts`).
static SKILL: LazyLock<Regex> = LazyLock::new(|| {
    let mark =
        r"(?=[\x{3000}-\x{303F}\x{FF00}-\x{FFEF}\x{060C}\x{061B}\x{061F}\x{06D4}])[\p{P}\p{S}]";
    let amount = r"[0-9][0-9_]*(?:[kK]|[mMbBtT]n?|[eE][0-9]+)?";
    let end = format!(r"\s|\z|{mark}");
    Regex::new(&format!(
        r#"((?:\A|\s|{mark})[*~]*)\p{{Sc}}(?!{amount}(?:-{amount})?(?![a-zA-Z0-9_-]|:[a-zA-Z0-9_-]))(?=[a-zA-Z0-9:_-]*[a-zA-Z])([a-zA-Z0-9][a-zA-Z0-9_-]*(?::[a-zA-Z0-9_-]+)*)(?={end}|[*~.,;:!?…)\]}}"'’”»`]+(?={end}))"#
    ))
    .expect("valid pattern")
});

/// A skill's name and the label its chip shows.
pub struct Skill {
    pub name: String,
    pub label: String,
}

/// What the rendered text depends on besides the message.
pub struct Context {
    pub cwd: Option<String>,
    pub is_dark: Option<bool>,
    pub skills: Vec<Skill>,
}

/// `searchablePlanSegments`: plans show `$skill` as written.
pub fn of_plan(markdown: &str, context: &Context) -> Vec<String> {
    let title = t3_protocol::plan::title(markdown).unwrap_or_else(|| "Proposed plan".into());
    let mut segments = vec![title];
    let style = Style::Reply {
        line_breaks: false,
        has_insights: false,
    };
    segments.extend(segments_of(
        &t3_protocol::plan::displayed(markdown),
        style,
        context,
        &[],
    ));
    segments
}

pub fn of_user_message(text: &str, has_context: bool, context: &Context) -> Vec<String> {
    let prompt = match text.get(..11) {
        Some(prefix) if prefix.eq_ignore_ascii_case("ultrathink:") => {
            text[11..].trim_start_matches(is_space)
        }
        _ => text,
    };
    // Clients hide this prompt, so nobody could see the match.
    if prompt == ATTACHMENTS_ONLY {
        return Vec::new();
    }
    let upgraded = (!has_context).then(|| legacy::upgrade(text)).flatten();
    let text = upgraded.as_deref().unwrap_or(text);
    segments_of(text, Style::User, context, &context.skills)
}

pub fn of_reply(text: &str, is_streaming: bool, context: &Context) -> Vec<String> {
    let shown = if !is_streaming && text.trim_matches(is_space).is_empty() {
        "(empty response)"
    } else {
        text
    };
    let style = Style::Reply {
        line_breaks: insights::breaks_lines(text),
        has_insights: true,
    };
    segments_of(shown, style, context, &context.skills)
}

fn segments_of(source: &str, style: Style, context: &Context, skills: &[Skill]) -> Vec<String> {
    let Document { root, targets } = tree::parse(source, style);
    let paths: Vec<String> = targets
        .iter()
        .filter_map(|target| links::resolve(target, context.cwd.as_deref()))
        .map(|file| file.path)
        .collect();
    let mut reader = Reader {
        is_user: style == Style::User,
        context,
        skills,
        suffixes: links::Suffixes::new(&paths),
        segments: Vec::new(),
        text: String::new(),
        trim_floor: 0,
    };
    reader.visit(&root, Place::default());
    reader.flush();
    reader.segments
}

/// How raw HTML in a user message breaks its lines.
#[derive(Clone, Copy, PartialEq)]
enum RawBreak {
    Paragraph,
    ListItem,
}

/// What surrounds a node.
#[derive(Clone, Copy, Default)]
struct Place {
    in_pre: bool,
    in_link: bool,
    shows_skills: bool,
    raw_break: Option<RawBreak>,
}

struct Reader<'a> {
    is_user: bool,
    context: &'a Context,
    skills: &'a [Skill],
    suffixes: links::Suffixes,
    segments: Vec<String>,
    text: String,
    /// Whitespace before this is an element's own and is kept.
    trim_floor: usize,
}

fn label_text(node: &Node, label: &mut String) {
    label.push_str(&node.text);
    for child in &node.children {
        label_text(child, label);
    }
}

fn is_block(node: &Node) -> bool {
    BLOCKS.contains(&node.tag.as_str())
}

impl Reader<'_> {
    fn flush(&mut self) {
        if self.text.trim_matches(is_space).is_empty() {
            self.text.clear();
        } else {
            self.segments.push(std::mem::take(&mut self.text));
        }
        self.trim_floor = 0;
    }

    fn break_line(&mut self, next: &str) {
        let kept = self.text[self.trim_floor..].trim_end_matches([' ', '\t']);
        self.text.truncate(self.trim_floor + kept.len());
        self.flush();
        self.text.push(' ');
        self.text.push_str(next);
    }

    /// The path a link, image or code span stands for when it may show as a file chip.
    fn file_candidate(&self, node: &Node, place: Place) -> Option<String> {
        match node.tag.as_str() {
            "a" => node.href.clone(),
            "img" => {
                let image = node.image.as_ref()?;
                let themed = match self.context.is_dark {
                    Some(true) => image.dark.as_ref(),
                    Some(false) => image.light.as_ref(),
                    None => None,
                };
                let source = links::destination(themed.unwrap_or(&image.src));
                links::image_is_file(source, self.context.cwd.as_deref()).then(|| source.to_owned())
            }
            "code" if !place.in_pre && !place.in_link && (!self.is_user || node.is_inline_code) => {
                let mut label = String::new();
                label_text(node, &mut label);
                links::code_candidate(&label)
            }
            _ => None,
        }
    }

    fn visit(&mut self, node: &Node, place: Place) {
        let address = node
            .href
            .as_deref()
            .or(node.image.as_ref().map(|image| image.src.as_str()));
        if self.is_user && address.is_some_and(|href| parse_context_href(href).is_some()) {
            return self.flush();
        }
        if node.tag == "a"
            && let Some(citation) = node.href.as_deref().and_then(parse_citation)
        {
            // The quote card is not searched, and it splits the text before it from its comment.
            self.flush();
            let comment = citation["comment"].as_str().unwrap_or_default();
            self.text
                .push_str(&comment.replace("\r\n", " ").replace('\n', " "));
            return;
        }
        if let Some(candidate) = self.file_candidate(node, place)
            && let Some(file) = links::resolve(&candidate, self.context.cwd.as_deref())
        {
            let mut label = String::new();
            label_text(node, &mut label);
            // A descriptive link label is the link itself; path, empty and image labels are chips.
            if node.tag == "a" && !links::is_path_label(&label, &candidate) {
                for child in &node.children {
                    let place = Place {
                        in_link: true,
                        shows_skills: false,
                        ..place
                    };
                    self.visit(child, place);
                }
                return;
            }
            let alt = node.image.as_ref().map_or("", |image| image.alt.as_str());
            if place.in_link && node.tag == "img" {
                // A chip inside a link would nest links, so the alt text shows instead.
                let shown = if alt.is_empty() {
                    links::basename(&file.path)
                } else {
                    alt
                };
                self.text.push_str(shown);
            } else {
                self.text.push_str(&self.suffixes.label(&file));
            }
            return;
        }
        if node.is_hidden {
            return;
        }
        if node.tag == "p" && node.children.len() == 1 {
            let only = &node.children[0];
            if only.tag.is_empty()
                && let Some(template) = codex::artifact_template(&only.text)
            {
                self.flush();
                self.segments.extend(template);
                return;
            }
        }
        let is_block = is_block(node);
        if is_block {
            self.flush();
        }
        if node.tag.is_empty() && (self.is_user || !node.is_raw) {
            self.push_text(node, place);
        }
        self.visit_children(node, place, is_block);
        if is_block {
            self.flush();
        }
    }

    fn push_text(&mut self, node: &Node, place: Place) {
        let shown = if place.shows_skills {
            self.with_skill_labels(&node.text)
        } else {
            None
        };
        let value = shown.as_deref().unwrap_or(&node.text);
        if let Some(raw_break) = place.raw_break.filter(|_| node.is_raw) {
            let normalized = value.replace("\r\n", "\n").replace('\r', "\n");
            let mut lines = normalized.split('\n');
            self.text.push_str(lines.next().unwrap_or_default());
            for line in lines {
                self.break_line(match raw_break {
                    RawBreak::Paragraph => line.trim_start_matches([' ', '\t']),
                    RawBreak::ListItem => line,
                });
            }
        } else if place.in_pre {
            self.text.push_str(value);
        } else {
            self.text
                .push_str(&value.replace("\r\n", " ").replace(['\r', '\n'], " "));
        }
    }

    fn with_skill_labels(&self, text: &str) -> Option<String> {
        if self.skills.is_empty() {
            return None;
        }
        let mut shown = String::new();
        let mut done = 0;
        for mention in SKILL.captures_iter(text).flatten() {
            let (Some(whole), Some(before), Some(name)) =
                (mention.get(0), mention.get(1), mention.get(2))
            else {
                continue;
            };
            if let Some(skill) = self.skills.iter().find(|skill| skill.name == name.as_str()) {
                shown.push_str(&text[done..before.end()]);
                shown.push_str(&skill.label);
                done = whole.end();
            }
        }
        (done > 0).then(|| shown + &text[done..])
    }

    fn visit_children(&mut self, node: &Node, place: Place, is_block: bool) {
        let tag = node.tag.as_str();
        let is_item = self.is_user && tag == "li" && !node.is_footnote;
        let breaks_raw = (self.is_user && matches!(tag, "p" | "h1" | "h2"))
            || (place.raw_break.is_some() && !is_block);
        let mut inner = Place {
            in_pre: place.in_pre || tag == "pre",
            in_link: place.in_link || tag == "a",
            shows_skills: !matches!(tag, "code" | "a")
                && (place.shows_skills || matches!(tag, "p" | "li" | "th" | "td")),
            raw_break: breaks_raw.then_some(RawBreak::Paragraph),
        };
        for (index, child) in node.children.iter().enumerate() {
            if is_item && child.tag.is_empty() && !child.is_raw && child.text == "\n" {
                let beside = [
                    index.checked_sub(1).and_then(|at| node.children.get(at)),
                    node.children.get(index + 1),
                ];
                if beside
                    .iter()
                    .all(|node| node.is_some_and(|node| !self::is_block(node)))
                    && beside.iter().flatten().any(|node| node.in_list_item)
                {
                    self.break_line("");
                    continue;
                }
            }
            if is_item {
                inner.raw_break = Some(if child.in_list_item {
                    RawBreak::ListItem
                } else {
                    RawBreak::Paragraph
                });
            }
            self.visit(child, inner);
            if !child.tag.is_empty() {
                self.trim_floor = self.text.len();
            }
        }
    }
}
