//! What Codex writes into a reply for its own app (`codexMarkdownDirectives.ts`): files it cites,
//! follow-ups it offers and artifact templates. They read as links, words and cards.

use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::Range;

use gpui_kit::component::text::{MarkdownExtensions, MarkdownNode};
use gpui_kit::{
    AnyElement, App, EventEmitter, FontWeight, IntoElement as _, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, div,
};
use markdown::mdast::Node;

use crate::i18n::t;
use crate::prefs::dp;
use crate::session::{Session, SessionHandle};
use crate::settings::widgets::{outline_button, shadow_xs};
use crate::theme::{Theme, radius, radius_xl};
use crate::ui::{icon, theme};

const CITATION: &str = "codex-file-citation";
const FOLLOW_UP: &str = "codex-followup";
const TEMPLATE: &str = "artifact-template";
const LINK: &str = "t3-artifact-template:";

/// Kind, what it is called, its glyph and the prompt that uses it around the skill's name.
const KINDS: [(&str, &str, &str, &str, &str); 10] = [
    (
        "document",
        "Document template",
        "file-text",
        "Create a document using this ",
        " about…",
    ),
    (
        "presentation",
        "Presentation template",
        "presentation",
        "Create a presentation using the ",
        " template about…",
    ),
    (
        "spreadsheet",
        "Spreadsheet template",
        "file-spreadsheet",
        "Create a spreadsheet using this ",
        " about…",
    ),
    (
        "site",
        "Site template",
        "globe",
        "Create a Site using this ",
        " about…",
    ),
    (
        "google-docs",
        "Google Doc template",
        "file-text",
        "Create a Google Doc using this ",
        " about…",
    ),
    (
        "google-slides",
        "Google Slides template",
        "presentation",
        "Create a Google Slides presentation using this ",
        " about…",
    ),
    (
        "google-sheets",
        "Google Sheet template",
        "file-spreadsheet",
        "Create a Google Sheet using this ",
        " about…",
    ),
    (
        "image",
        "Image template",
        "image",
        "Create an image using this ",
        " of…",
    ),
    (
        "email",
        "Email template",
        "mail",
        "Draft an email using this ",
        " about…",
    ),
    (
        "slack",
        "Slack template",
        "message-square",
        "Draft a Slack message using this ",
        " about…",
    ),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Template {
    /// Its place in `KINDS`.
    kind: usize,
    name: String,
    skill: String,
}

/// "Use template": goes to the end of what is written, once.
pub struct UseTemplate(pub String);

impl EventEmitter<UseTemplate> for Session {}

type Attributes = HashMap<String, String>;

impl Template {
    /// `resolveCodexArtifactTemplate`.
    fn of(attributes: &Attributes) -> Option<Self> {
        let get = |name: &str| attributes.get(name).map(String::as_str);
        let kind = get("artifact_kind")?;
        let kind = KINDS.iter().position(|known| known.0 == kind)?;
        let name = get("display_name")?.trim();
        let folder = get("skill_directory")?;
        let drive = |path: &str| {
            let bytes = path.as_bytes();
            bytes.len() > 2
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && matches!(bytes[2], b'\\' | b'/')
        };
        let absolute = folder.starts_with('/') || folder.starts_with("\\\\") || drive(folder);
        let gallery = get("gallery_kind")
            .is_none_or(|gallery| matches!(gallery, "imagegen" | "product-design"));
        let skill = get("skill_name")?;
        (absolute && gallery && !name.is_empty() && skill.starts_with("artifact-template-")).then(
            || Self {
                kind,
                name: name.to_owned(),
                skill: skill.to_owned(),
            },
        )
    }

    pub fn parse(href: &str) -> Option<Self> {
        let mut parts = href.strip_prefix(LINK)?.split('/');
        let kind = parts.next()?;
        let mut text = || Some(crate::chips::percent_decode(parts.next()?));
        Some(Self {
            kind: KINDS.iter().position(|known| known.0 == kind)?,
            name: text()?,
            skill: text()?,
        })
    }

    fn link(&self) -> String {
        let label: String = self.plain().chars().fold(String::new(), |mut label, c| {
            if c.is_ascii_punctuation() {
                label.push('\\');
            }
            label.push(c);
            label
        });
        let part = |text: &str| crate::citation::encode_part(text, "");
        let kind = KINDS[self.kind].0;
        format!(
            "[{label}]({LINK}{kind}/{}/{})",
            part(&self.name),
            part(&self.skill)
        )
    }

    /// `renderCodexDirectivesForCopy`.
    pub fn plain(&self) -> String {
        format!("{} ({})", self.name, KINDS[self.kind].1)
    }

    /// `codexArtifactTemplateUsePrompt`.
    fn prompt(&self) -> String {
        let (.., before, after) = KINDS[self.kind];
        format!("{before}${}{after}", self.skill)
    }
}

/// `appendCodexArtifactTemplateUsePrompt`: whether `draft` ends with `prompt` already.
pub fn ends_with_prompt(draft: &str, prompt: &str) -> bool {
    let rest = draft.trim_end().strip_suffix(prompt);
    rest.is_some_and(|rest| rest.chars().next_back().is_none_or(char::is_whitespace))
}

/// `{name="value" other=value flag}` at the start of `text`, and how long it is.
fn attributes(text: &str) -> Option<(Attributes, usize)> {
    let mut found = Attributes::new();
    let mut rest = text.strip_prefix('{')?;
    loop {
        rest = rest.trim_start();
        if let Some(after) = rest.strip_prefix('}') {
            return Some((found, text.len() - after.len()));
        }
        let word = |c: char| c.is_alphanumeric() || matches!(c, '_' | ':' | '.' | '-' | '#');
        let end = rest.find(|c| !word(c)).unwrap_or(rest.len());
        if end == 0 {
            return None;
        }
        let name = &rest[..end];
        rest = &rest[end..];
        let Some(value) = rest.trim_start().strip_prefix('=') else {
            found.insert(name.to_owned(), String::new());
            continue;
        };
        let value = value.trim_start();
        let quote = value.chars().next().filter(|c| matches!(c, '"' | '\''));
        let (value, after) = if let Some(quote) = quote {
            value[1..].split_once(quote)?
        } else {
            let end = value.find(|c: char| c.is_whitespace() || c == '}')?;
            value.split_at(end)
        };
        found.insert(name.to_owned(), unescape(value));
        rest = after;
    }
}

/// The character references of an attribute's value.
fn unescape(value: &str) -> String {
    let mut out = value.to_owned();
    let marks = [
        ("&quot;", "\""),
        ("&#39;", "'"),
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&#10;", "\n"),
    ];
    for (mark, with) in marks {
        out = out.replace(mark, with);
    }
    out.replace("&amp;", "&")
}

/// `[label]` at the start of `text`: its inside, and how long it is with the brackets.
fn label(text: &str) -> Option<(&str, usize)> {
    let mut depth = 0;
    let mut escaped = false;
    for (at, c) in text.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    return Some((&text[1..at], at + 1));
                }
            }
            _ if at == 0 => return None,
            _ => {}
        }
    }
    None
}

enum Found {
    /// The link to a cited file, or a follow-up's words.
    Text(String),
    Template(Template),
}

/// `codexFileCitationMarkdown`.
fn cited(attributes: &Attributes) -> Option<String> {
    let path = attributes
        .get("path")
        .filter(|path| !path.trim().is_empty())?;
    let line = attributes
        .get("line_range_start")
        .and_then(|line| line.trim().parse::<u64>().ok())
        .filter(|line| *line > 0);
    let web = path.starts_with("http://") || path.starts_with("https://");
    let url = path.starts_with("file://");
    let mut to = path.clone();
    if !web {
        if !url {
            to = to.replace('%', "%25");
        }
        to = to.replace('#', "%23").replace('?', "%3F");
        let scheme = to
            .split('/')
            .next()
            .is_some_and(|first| first.contains(':'));
        let rooted = to.starts_with(['/', '\\']) || to.contains("://") || to[1..].starts_with(':');
        if !rooted && (scheme || crate::chips::link_file(&to).is_none()) {
            to = format!("./{to}");
        } else if to.starts_with('/')
            && !to.starts_with("//")
            && crate::chips::link_file(&to).is_none()
        {
            to = format!("file://{to}");
        }
    }
    if let Some(line) = line.filter(|_| !to.contains('#')) {
        to = format!("{to}#L{line}");
    }
    for (mark, with) in [
        ('\\', "%5C"),
        ('<', "%3C"),
        ('>', "%3E"),
        ('|', "%7C"),
        ('\r', "%0D"),
        ('\n', "%0A"),
    ] {
        to = to.replace(mark, with);
    }
    let shown = if url {
        crate::chips::percent_decode(path)
    } else {
        path.clone()
    };
    let shown = shown.replace('\\', "/");
    let shown = shown.trim_end_matches('/');
    let name = shown.rsplit('/').next().filter(|name| !name.is_empty());
    let mut label = String::new();
    for c in name.unwrap_or("File").chars() {
        if "\\[]*_`~<&|$^".contains(c) {
            label.push('\\');
        }
        label.push(c);
    }
    Some(format!("[{label}](<{to}>)"))
}

/// Code and links, which hold no directives.
fn closed(source: &str) -> Vec<Range<usize>> {
    fn visit(node: &Node, out: &mut Vec<Range<usize>>) {
        let shut = matches!(
            node,
            Node::Code(_)
                | Node::InlineCode(_)
                | Node::Math(_)
                | Node::InlineMath(_)
                | Node::Link(_)
                | Node::LinkReference(_)
                | Node::Html(_)
        );
        match node.position().filter(|_| shut) {
            Some(position) => out.push(position.start.offset..position.end.offset),
            None => (node.children().into_iter().flatten()).for_each(|child| visit(child, out)),
        }
    }
    let mut out = Vec::new();
    if let Ok(tree) = markdown::to_mdast(source, &markdown::ParseOptions::gfm()) {
        visit(&tree, &mut out);
    }
    out
}

fn find(source: &str) -> Vec<(Range<usize>, Found)> {
    let names = [CITATION, FOLLOW_UP, TEMPLATE];
    if !names
        .iter()
        .any(|name| source.contains(&format!(":{name}")))
    {
        return Vec::new();
    }
    let closed = closed(source);
    let mut found: Vec<(Range<usize>, Found)> = Vec::new();
    for (at, _) in source.match_indices(':') {
        if found.last().is_some_and(|(range, _)| range.end > at)
            || closed.iter().any(|range| range.contains(&at))
        {
            continue;
        }
        let before = &source[..at];
        let rest = &source[at + 1..];
        let block = rest.starts_with(':');
        let name = names.iter().find(|name| {
            let after = rest.trim_start_matches(':').strip_prefix(**name);
            let ends = |c: char| !c.is_alphanumeric() && !matches!(c, '-' | '_');
            after.is_some_and(|after| after.chars().next().is_none_or(ends))
        });
        let Some(name) = name.filter(|name| (**name == TEMPLATE) == block) else {
            continue;
        };
        if before.ends_with([':', '\\']) {
            continue;
        }
        let start = at + 1 + usize::from(block) + name.len();
        let (words, words_end) = label(&source[start..]).unwrap_or(("", 0));
        let after = start + words_end;
        let (values, length) = attributes(&source[after..]).unwrap_or_default();
        let end = after + length;
        let what = match *name {
            CITATION => cited(&values).map(Found::Text),
            FOLLOW_UP => {
                let asks = values
                    .get("prompt")
                    .is_some_and(|prompt| !prompt.trim().is_empty());
                (asks && !words.trim().is_empty()).then(|| Found::Text(words.to_owned()))
            }
            // Alone on its line, perhaps in a list or a quote.
            _ => {
                let line = before.rfind('\n').map_or(0, |line| line + 1);
                let lead =
                    |c: char| c.is_whitespace() || c.is_ascii_digit() || ">-*+.)".contains(c);
                let rest = source[end..].split('\n').next().unwrap_or_default();
                (before[line..].chars().all(lead) && rest.trim().is_empty())
                    .then(|| Template::of(&values).map(Found::Template))
                    .flatten()
            }
        };
        if let Some(what) = what {
            found.push((at..end, what));
        }
    }
    found
}

fn replaced<'s>(source: &'s str, with: impl Fn(&Template, &str) -> String) -> Cow<'s, str> {
    let found = find(source);
    if found.is_empty() {
        return Cow::Borrowed(source);
    }
    let mut out = String::with_capacity(source.len() + 64);
    let mut from = 0;
    for (range, what) in found {
        out.push_str(&source[from..range.start]);
        match what {
            Found::Text(text) => out.push_str(&text),
            Found::Template(template) => {
                let line = out.rfind('\n').map_or(0, |line| line + 1);
                let lead = out[line..].to_owned();
                out.push_str(&with(&template, &lead));
            }
        }
        from = range.end;
    }
    out.push_str(&source[from..]);
    Cow::Owned(out)
}

/// `source` as the chat's markdown view reads it: directives as links, then formulas.
pub fn prepare(source: &str) -> Cow<'_, str> {
    // A card is a paragraph of its own.
    let shown = replaced(source, |template, lead| {
        if lead.trim().is_empty() {
            format!("\n{lead}{}\n", template.link())
        } else {
            template.link()
        }
    });
    match shown {
        Cow::Borrowed(source) => crate::math::prepare(source),
        Cow::Owned(source) => Cow::Owned(crate::math::prepare(&source).into_owned()),
    }
}

/// `renderCodexDirectivesForCopy`.
pub fn for_copy(source: &str) -> Cow<'_, str> {
    replaced(source, |template, _| template.plain())
}

const CARD: &str = "t3-artifact-template";

/// A template alone in its paragraph is a card as wide as the text; anywhere else the link's
/// plugin draws it.
pub fn extend(base: MarkdownExtensions) -> MarkdownExtensions {
    base.block_parser(|node, _| {
        let Node::Paragraph(paragraph) = node else {
            return None;
        };
        let [Node::Link(link)] = &paragraph.children[..] else {
            return None;
        };
        let template = Template::parse(&link.url)?;
        let says = template.plain();
        Some(MarkdownNode::new(CARD, template).text(says))
    })
    .block_renderer(CARD, |node, _, cx| {
        let template = node.data::<Template>();
        div().children(template.map(|template| card(template, theme(cx), cx)))
    })
}

/// `CodexArtifactTemplateCard`.
pub fn card(template: &Template, theme: &Theme, cx: &App) -> AnyElement {
    let (_, label, glyph, ..) = KINDS[template.kind];
    let line = theme.border.opacity(0.7);
    let prompt = template.prompt();
    let session = cx.global::<SessionHandle>().0.clone();
    let id = SharedString::from(format!("template:{}", template.skill));
    div()
        .flex()
        .items_center()
        .w_full()
        .min_w_0()
        .gap_3()
        .px_3()
        .py(dp(10.))
        .rounded(radius_xl())
        .border_1()
        .border_color(line)
        .bg(theme.card.opacity(0.6))
        .shadow(shadow_xs(theme))
        .text_color(theme.foreground)
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .size(dp(36.))
                .rounded(radius())
                .border_1()
                .border_color(line)
                .bg(theme.background)
                .shadow(shadow_xs(theme))
                .child(icon(glyph, dp(20.), theme.muted_foreground)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .truncate()
                        .text_sm()
                        .line_height(dp(20.))
                        .font_weight(FontWeight::MEDIUM)
                        .child(template.name.clone()),
                )
                .child(
                    div()
                        .text_xs()
                        .line_height(dp(16.))
                        .text_color(theme.muted_foreground)
                        .child(t(label)),
                ),
        )
        .child(
            outline_button(id, None, t("Use template"), false, theme)
                .flex_none()
                .on_click(move |_, _, cx| {
                    let prompt = prompt.clone();
                    session.update(cx, |_, cx| cx.emit(UseTemplate(prompt)));
                }),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cited_files_and_follow_ups_read_as_links_and_words() {
        let reply = "See :codex-file-citation{path=\"src/a b.rs\" line_range_start=\"7\"} and \
                     :codex-followup[run it]{prompt=\"Run it\"}.";
        assert_eq!(for_copy(reply), "See [a b.rs](<src/a b.rs#L7>) and run it.");
        for as_written in [
            "`:codex-file-citation{path=\"a.rs\"}`",
            "```\n:codex-file-citation{path=\"a.rs\"}\n```",
            ":codex-file-citation{path=\"\"}",
            ":codex-followup[run it]{prompt=\" \"}",
            ":codex-file-citations{path=\"a.rs\"}",
        ] {
            assert_eq!(for_copy(as_written), as_written);
        }
    }

    #[test]
    fn templates_are_cards_of_their_own() {
        let reply = "Here:\n::artifact-template{artifact_kind=\"google-docs\" display_name=\"Q3 (draft)\" \
                     skill_directory=\"/s\" skill_name=\"artifact-template-q3\"}\nDone.";
        assert_eq!(
            for_copy(reply),
            "Here:\nQ3 (draft) (Google Doc template)\nDone."
        );
        let (_, Found::Template(template)) = &find(reply)[0] else {
            panic!("no template");
        };
        let shown = replaced(reply, |template, _| format!("\n{}\n", template.link()));
        let href = shown
            .split("](")
            .nth(1)
            .and_then(|rest| rest.split_once(')'));
        assert_eq!(
            href.and_then(|(href, _)| Template::parse(href)).as_ref(),
            Some(template)
        );
        let prompt = template.prompt();
        assert_eq!(
            prompt,
            "Create a Google Doc using this $artifact-template-q3 about…"
        );
        assert!(ends_with_prompt(&format!("Please {prompt} \n"), &prompt));
        assert!(!ends_with_prompt(&format!("Please{prompt}"), &prompt));
        let relative = reply.replace("\"/s\"", "\"s\"");
        assert_eq!(for_copy(&relative), relative);
    }
}
