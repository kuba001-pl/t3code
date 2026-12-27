//! Context chips (`ContextChip.tsx`): the inline file, thread, model and skill references in the
//! composer (`collectComposerInlineTokens`, `composer-editor-mentions.ts`) and in sent messages
//! (`ChatMarkdown`'s file and context links). A chip is the reference's icon and its label in
//! the kind's accent, medium weight, 0.2em apart; the prompt text keeps the source.

use std::ops::Range;
use std::sync::LazyLock;

use gpui_kit::component::text::{
    InlineElement, InlineRenderContext, MarkdownNode, MarkdownParseContext, MarkdownPlugin,
    markdown_ast,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Hsla, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, rgb,
};

use crate::citation::Citation;
use crate::codex_directives::Template;
use crate::i18n::t;
use crate::prefs::dp;
use crate::session::Session;
use crate::theme::Theme;
use crate::ui::Tipped as _;
use crate::ui::{icon, theme};

/// What a chip stands for. Its token id in the composer is `kind \u{1f} value`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Chip {
    File {
        path: String,
    },
    Thread {
        thread_id: String,
    },
    Model {
        instance_id: String,
        model: String,
    },
    Skill {
        name: String,
    },
    /// A terminal excerpt (`terminal_<id>`); the composer holds its record.
    Terminal {
        context_id: String,
    },
    /// An attached image (`image_<id>`) or file (`file_<id>`).
    Attachment {
        image: bool,
        id: String,
    },
    /// A passage of a reply (`AssistantCitationChip`).
    Citation {
        href: String,
    },
}

const SEPARATOR: char = '\u{1f}';

impl Chip {
    pub fn id(&self) -> String {
        match self {
            Chip::File { path } => format!("file{SEPARATOR}{path}"),
            Chip::Thread { thread_id } => format!("thread{SEPARATOR}{thread_id}"),
            Chip::Model { instance_id, model } => {
                format!("model{SEPARATOR}{instance_id}{SEPARATOR}{model}")
            }
            Chip::Skill { name } => format!("skill{SEPARATOR}{name}"),
            Chip::Terminal { context_id } => format!("terminal{SEPARATOR}{context_id}"),
            Chip::Attachment { image: true, id } => format!("image{SEPARATOR}{id}"),
            Chip::Attachment { image: false, id } => format!("attachment{SEPARATOR}{id}"),
            Chip::Citation { href } => format!("citation{SEPARATOR}{href}"),
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        let mut parts = id.split(SEPARATOR);
        let kind = parts.next()?;
        let value = parts.next()?.to_owned();
        Some(match kind {
            "file" => Chip::File { path: value },
            "thread" => Chip::Thread { thread_id: value },
            "model" => Chip::Model {
                instance_id: value,
                model: parts.next()?.to_owned(),
            },
            "skill" => Chip::Skill { name: value },
            "terminal" => Chip::Terminal { context_id: value },
            "image" => Chip::Attachment {
                image: true,
                id: value,
            },
            "attachment" => Chip::Attachment {
                image: false,
                id: value,
            },
            "citation" => Chip::Citation { href: value },
            _ => return None,
        })
    }
}

/// `--context-chip-*`, solved per theme by `themePalette.ts` (read from the web's CSS).
fn accent(kind: &str, dark: bool) -> Hsla {
    let hex = match (kind, dark) {
        ("mention", true) => 0x0d_9a_b4,
        ("mention", false) => 0x00_6d_80,
        ("thread", true) => 0x00_9e_97,
        ("thread", false) => 0x00_6f_6b,
        ("terminal", true) => 0x08_a1_70,
        ("terminal", false) => 0x00_72_4f,
        ("doc-pdf", true) => 0xe4_65_61,
        ("doc-pdf", false) => 0xb3_37_39,
        ("doc-word", true) => 0x3e_92_da,
        ("doc-word", false) => 0x00_66_ab,
        ("doc-spreadsheet", true) => 0x47_9e_58,
        ("doc-spreadsheet", false) => 0x11_73_2f,
        ("doc-slides", true) => 0xcd_78_33,
        ("doc-slides", false) => 0x9b_4f_00,
        ("doc-epub", true) => 0x93_7c_ea,
        ("doc-epub", false) => 0x6b_51_bb,
        ("citation", true) => 0x4e_8d_ee,
        ("citation", false) => 0x23_61_be,
        ("skill", true) => 0xbf_6e_cc,
        (_, false) => 0x92_43_9f,
        _ => 0xbf_6e_cc,
    };
    rgb(hex).into()
}

/// `DOCUMENT_CHIP_KINDS`.
fn document_kind(path: &str) -> Option<&'static str> {
    Some(match crate::file_icons::file_icon(path).0 {
        "pierre-pdf" => "doc-pdf",
        "pierre-word" => "doc-word",
        "pierre-spreadsheet" => "doc-spreadsheet",
        "pierre-slides" => "doc-slides",
        "pierre-epub" => "doc-epub",
        _ => return None,
    })
}

/// The ink of the chip of the file at `path`; only a PDF's name keeps the text's colour.
pub fn ink_of(path: &str, theme: &Theme) -> Hsla {
    match document_kind(path) {
        Some("doc-pdf") => theme.foreground,
        kind => accent(kind.unwrap_or("mention"), theme.is_dark()),
    }
}

/// The icon in that chip. Documents take the chip's accent (`--document-icon-stroke`).
pub fn file_glyph(path: &str, size: gpui_kit::Pixels, theme: &Theme) -> AnyElement {
    match document_kind(path) {
        Some(kind) => {
            let glyph = crate::file_icons::file_icon(path).0;
            icon(glyph, size, accent(kind, theme.is_dark())).into_any_element()
        }
        None => crate::file_icons::entry_icon(path, size, theme),
    }
}

/// The ink of a file's chip in a text.
pub fn file_ink(theme: &Theme) -> Hsla {
    accent("mention", theme.is_dark())
}

/// The ink of a quote's chip.
pub fn citation_ink(theme: &Theme) -> Hsla {
    accent("citation", theme.is_dark())
}

/// A quote's chip without its pencil.
pub fn citation(label: &str, theme: &Theme) -> gpui_kit::Div {
    let ink = citation_ink(theme);
    div()
        .flex()
        .min_w_0()
        .items_center()
        .gap(dp(2.8))
        .font_weight(gpui_kit::FontWeight::MEDIUM)
        .text_color(ink)
        .child(icon("quote", dp(14.), ink))
        .child(
            div()
                .min_w_0()
                .max_w(dp(224.))
                .truncate()
                .child(label.to_owned()),
        )
}

/// The icon of an attachment's chip (`FileChip`, `ImageChipButton`).
pub fn attachment_glyph(image: bool, name: &str) -> &'static str {
    if image {
        "image"
    } else if crate::attachments::mime_for_name(name).starts_with("video/") {
        "film"
    } else {
        "paperclip"
    }
}

/// `middleTruncateAttachmentName`: 36 characters, the last 14 kept.
pub fn short_name(name: &str) -> String {
    let characters: Vec<char> = name.chars().collect();
    if characters.len() <= 36 {
        return name.to_owned();
    }
    let head: String = characters[..21].iter().collect();
    let tail: String = characters[characters.len() - 14..].iter().collect();
    format!("{head}…{tail}")
}

/// An attachment's chip, with its upload progress after the name.
pub fn attachment_chip(
    glyph: &'static str,
    name: &str,
    suffix: Option<String>,
    ink: Hsla,
) -> gpui_kit::Div {
    div()
        .flex()
        .max_w_full()
        .items_center()
        .gap(dp(2.8))
        .font_weight(gpui_kit::FontWeight::MEDIUM)
        .text_color(ink)
        .child(icon(glyph, dp(14.), ink))
        .child(div().min_w_0().truncate().child(short_name(name)))
        .children(suffix.map(|suffix| div().ml(dp(1.8)).text_size(dp(10.)).child(suffix)))
}

/// One chip: 14px icon, 2.8px gap, medium label in the accent (models keep the text colour).
pub fn render(chip: &Chip, label: &str, session: &Session, theme: &Theme) -> AnyElement {
    let dark = theme.is_dark();
    let size = dp(14.);
    let (glyph, ink): (AnyElement, Hsla) = match chip {
        Chip::File { path } => (file_glyph(path, size, theme), ink_of(path, theme)),
        Chip::Thread { thread_id } => {
            let project = session.shell.threads.get(thread_id).and_then(|thread| {
                session
                    .shell
                    .projects
                    .iter()
                    .find(|p| p.id == thread.project_id)
            });
            let glyph = match project {
                Some(project) => {
                    crate::project_icon::project_icon(Some(project), &project.title, size, theme)
                }
                None => icon("messages-square", size, accent("thread", dark)).into_any_element(),
            };
            (glyph, accent("thread", dark))
        }
        Chip::Model { instance_id, .. } => (
            crate::ui::provider_icon(instance_id, session, size, theme),
            theme.foreground,
        ),
        Chip::Skill { .. } => (
            icon("zap", size, accent("skill", dark)).into_any_element(),
            accent("skill", dark),
        ),
        Chip::Terminal { .. } => (
            icon("terminal", size, accent("terminal", dark)).into_any_element(),
            accent("terminal", dark),
        ),
        Chip::Attachment { image, .. } => {
            let glyph = attachment_glyph(*image, label);
            return attachment_chip(glyph, label, None, theme.foreground).into_any_element();
        }
        Chip::Citation { .. } => return citation(label, theme).into_any_element(),
    };
    div()
        .flex()
        .max_w_full()
        .items_center()
        .gap(dp(2.8))
        .font_weight(gpui_kit::FontWeight::MEDIUM)
        .text_color(ink)
        .child(glyph)
        .child(div().min_w_0().truncate().child(label.to_owned()))
        .into_any_element()
}

static SCRIPT_PUNCT: &str =
    r"[[\x{3000}-\x{303F}\x{FF00}-\x{FFEF}\x{060C}\x{061B}\x{061F}\x{06D4}]&&[\p{P}\p{S}]]";

/// `FILE_LINK_OPEN_REGEX`: a link opening after whitespace or script punctuation and optional
/// opening marks; the label may hold escapes and the bracket entities.
static FILE_LINK_OPEN: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(&format!(
        r#"(?:^|\s|{SCRIPT_PUNCT})[(*~"'“‘«»„‚‹›]*\[((?:\\.|&#9[13];|&|[^\[\]\\&]){{0,512}})\]\(([^)\s]+)\)"#
    ))
    .expect("file link")
});
/// `FILE_LINK_TRAILING_CHARS`.
const FILE_LINK_TRAILING: &str = "*~)\"'«“‘‹.,!?;:…’”»›";
static CONTEXT_LINK: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(!?)\[([^\[\]\n]{0,512})\]\((t3-context://v1/[^\s)]{1,200})\)")
        .expect("context link")
});
static MODEL_MENTION: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r#"model:([a-zA-Z][a-zA-Z0-9_-]*)/([^\s,"']+)"#).expect("model mention")
});
static SKILL: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?:^|\s)[*~]*\$([a-zA-Z0-9][a-zA-Z0-9_-]*(?::[a-zA-Z0-9_-]+)*)")
        .expect("skill")
});

pub(crate) fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%'
            && let Some(hex) = bytes.get(at + 1..at + 3)
            && let Ok(hex) = std::str::from_utf8(hex)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            at += 3;
            continue;
        }
        out.push(bytes[at]);
        at += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_owned())
}

/// The file a markdown link destination names, or `None` for URLs and protocol-relative links.
pub fn link_file(destination: &str) -> Option<String> {
    if destination.starts_with("//") {
        return None;
    }
    let path = percent_decode(destination);
    let scheme = path.split_once(':').is_some_and(|(prefix, _)| {
        let mut chars = prefix.chars();
        chars.next().is_some_and(|c| c.is_ascii_alphabetic())
            && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
    });
    let drive = path.len() > 2
        && path.as_bytes()[0].is_ascii_alphabetic()
        && path.as_bytes()[1] == b':'
        && matches!(path.as_bytes()[2], b'/' | b'\\');
    if scheme && !drive {
        return None;
    }
    // `composerFileLinkPath`: drop the `./` the serializer adds before a scheme-like name.
    let path = match path.strip_prefix("./") {
        Some(bare) if bare.contains(':') => bare.to_owned(),
        _ => path,
    };
    (!path.is_empty()).then_some(path)
}

fn unescape_label(label: &str) -> String {
    let mut out = String::new();
    let mut chars = label.chars();
    let mut rest = label;
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else if rest.starts_with("&#91;") {
            out.push('[');
            chars.nth(3);
        } else if rest.starts_with("&#93;") {
            out.push(']');
            chars.nth(3);
        } else {
            out.push(c);
        }
        rest = chars.as_str();
    }
    out
}

fn basename(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// `trimModelSlug`: sentence punctuation and unbalanced closing brackets end the slug.
fn trim_slug(slug: &str) -> &str {
    let mut end = slug.len();
    loop {
        let current = &slug[..end];
        let Some(last) = current.chars().next_back() else {
            break;
        };
        let unbalanced = |open: char, close: char| {
            current.matches(close).count() > current.matches(open).count()
        };
        let trim = ".;:!?".contains(last)
            || (last == ')' && unbalanced('(', ')'))
            || (last == ']' && unbalanced('[', ']'));
        if !trim {
            break;
        }
        end -= last.len_utf8();
    }
    &slug[..end]
}

/// The composer's chips: file links and context references, known models, known skills.
/// `model_label` names a model the user can pick (`None` for an unknown one), `skill_label` a
/// skill the provider offers. A file link chips only once something follows it, as the web's
/// does (`FILE_LINK_DESTINATION_REGEX`'s lookahead).
pub fn composer_chips(
    text: &str,
    model_label: impl Fn(&str, &str) -> Option<String>,
    skill_label: impl Fn(&str) -> Option<String>,
) -> Vec<(Range<usize>, Chip, String)> {
    let mut found: Vec<(Range<usize>, Chip, String)> = Vec::new();
    for link in FILE_LINK_OPEN.captures_iter(text) {
        let (Some(label), Some(destination), Some(whole)) = (link.get(1), link.get(2), link.get(0))
        else {
            continue;
        };
        let after = &text[whole.end()..];
        let trailing = after.trim_start_matches(|c| FILE_LINK_TRAILING.contains(c));
        let bounded = trailing
            .chars()
            .next()
            .is_some_and(|c| c.is_whitespace() || crate::mentions::script_punctuation(c));
        if !bounded {
            continue;
        }
        let Some(path) = link_file(destination.as_str()) else {
            continue;
        };
        let label = unescape_label(label.as_str());
        if label != basename(&path) {
            continue;
        }
        let start = label_start(text, whole.start(), whole.end());
        found.push((start..whole.end(), Chip::File { path }, label));
    }
    for link in CONTEXT_LINK.captures_iter(text) {
        let (Some(whole), Some(label), Some(href)) = (link.get(0), link.get(2), link.get(3)) else {
            continue;
        };
        let Some(chip) = context_chip(&href.as_str()["t3-context://v1/".len()..]) else {
            continue;
        };
        found.push((whole.start()..whole.end(), chip, label.as_str().to_owned()));
    }
    for (range, quote) in crate::citation::collect(text) {
        let href = quote.href();
        found.push((range, Chip::Citation { href }, quote.label()));
    }
    for mention in MODEL_MENTION.captures_iter(text) {
        let (Some(whole), Some(instance), Some(slug)) =
            (mention.get(0), mention.get(1), mention.get(2))
        else {
            continue;
        };
        let boundary = text[..whole.start()]
            .chars()
            .next_back()
            .is_none_or(|c| c.is_whitespace() || matches!(c, ',' | '(' | '[' | '"' | '\''));
        if !boundary {
            continue;
        }
        let slug = trim_slug(slug.as_str());
        let Some(label) = model_label(instance.as_str(), slug) else {
            continue;
        };
        let end = slug.as_ptr() as usize - text.as_ptr() as usize + slug.len();
        found.push((
            whole.start()..end,
            Chip::Model {
                instance_id: instance.as_str().to_owned(),
                model: slug.to_owned(),
            },
            label,
        ));
    }
    for skill in SKILL.captures_iter(text) {
        let Some(name) = skill.get(1) else {
            continue;
        };
        let start = name.start() - 1;
        // Bare `$name` at the end of the text stays text while it is being typed.
        if !text[name.end()..]
            .chars()
            .next()
            .is_some_and(char::is_whitespace)
        {
            continue;
        }
        let Some(label) = skill_label(name.as_str()) else {
            continue;
        };
        found.push((
            start..name.end(),
            Chip::Skill {
                name: name.as_str().to_owned(),
            },
            label,
        ));
    }
    found.sort_by(|a, b| a.0.start.cmp(&b.0.start).then(b.0.end.cmp(&a.0.end)));
    let mut resolved = Vec::new();
    let mut cursor = 0;
    for chip in found {
        if chip.0.start < cursor {
            continue;
        }
        cursor = chip.0.end;
        resolved.push(chip);
    }
    resolved
}

/// `stripInlineContextReferences`.
pub fn without_references(text: &str) -> String {
    CONTEXT_LINK.replace_all(text, "").into_owned()
}

/// `replaceComposerContextReferences`: each reference as its label, each quote as its words.
pub fn with_labels(text: &str) -> String {
    let text = crate::citation::plain(text);
    CONTEXT_LINK.replace_all(&text, "$2").into_owned()
}

/// `text` without the references to one context record.
pub fn without_reference(text: &str, context_id: &str) -> String {
    CONTEXT_LINK
        .replace_all(text, |link: &regex::Captures<'_>| {
            if link[3].ends_with(&format!("/{context_id}")) {
                String::new()
            } else {
                link[0].to_owned()
            }
        })
        .into_owned()
}

/// `text` with its context references as their labels and its file links as their names.
pub fn plain_text(text: &str, images: bool) -> String {
    let text = crate::citation::plain(text);
    let prose = CONTEXT_LINK.replace_all(&text, |link: &regex::Captures<'_>| {
        if !images && (&link[1] == "!" || link[3].starts_with("t3-context://v1/image/")) {
            String::new()
        } else {
            link[2].to_owned()
        }
    });
    let spaced = format!("{prose} ");
    let mut plain = String::new();
    let mut cursor = 0;
    for (range, chip, _) in composer_chips(&spaced, |_, _| None, |_| None) {
        if let Chip::File { path } = chip
            && range.end <= prose.len()
        {
            plain.push_str(&prose[cursor..range.start]);
            plain.push_str(basename(&path));
            cursor = range.end;
        }
    }
    plain.push_str(&prose[cursor..]);
    plain
}

/// `deriveThreadTitleSeed`: context references as their labels, file links as their names, model
/// mentions as slugs, whitespace collapsed, cut to 50 characters plus `...`. A message with no
/// words is named after its images or its first file.
pub fn title_seed(text: &str, attachments: &[crate::attachments::Attachment]) -> String {
    let plain = plain_text(text, false);
    let slugs = MODEL_MENTION.replace_all(&plain, |mention: &regex::Captures<'_>| {
        let at = mention.get(0).map_or(0, |m| m.start());
        let boundary = plain[..at]
            .chars()
            .next_back()
            .is_none_or(|c| c.is_whitespace() || matches!(c, ',' | '(' | '[' | '"' | '\''));
        if !boundary {
            return mention[0].to_owned();
        }
        let slug = trim_slug(&mention[2]);
        format!("{slug}{}", &mention[2][slug.len()..])
    });
    let mut normalized = slugs.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        match attachments.iter().filter(|file| file.image).count() {
            0 => match attachments.first() {
                Some(file) => normalized = tr!("File: {name}", name = file.name),
                None => return t("New thread").into(),
            },
            1 => return t("Attached image").into(),
            _ => return t("Attached images").into(),
        }
    }
    let chars: Vec<char> = normalized.chars().collect();
    if chars.len() <= 50 {
        return normalized;
    }
    let cut: String = chars[..50].iter().collect();
    format!("{}...", cut.trim_end())
}

/// Where a matched file link's `[` is (the match also holds its leading boundary and marks).
/// A `t3-context://v1/<kind>/<kind>_<id>` reference the chips draw.
fn context_chip(path: &str) -> Option<Chip> {
    let mut parts = path.split('/');
    let (Some(kind), Some(id), None) = (parts.next(), parts.next(), parts.next()) else {
        return None;
    };
    match kind {
        "thread" => Some(Chip::Thread {
            thread_id: id.strip_prefix("thread_")?.to_owned(),
        }),
        "terminal" => Some(Chip::Terminal {
            context_id: id.strip_prefix("terminal_")?.to_owned(),
        }),
        "image" => Some(Chip::Attachment {
            image: true,
            id: id.strip_prefix("image_")?.to_owned(),
        }),
        "file" => Some(Chip::Attachment {
            image: false,
            id: id.strip_prefix("file_")?.to_owned(),
        }),
        _ => None,
    }
}

fn label_start(text: &str, start: usize, end: usize) -> usize {
    text[start..end].find('[').map_or(start, |at| start + at)
}

const NODE: &str = "t3-chip-link";
/// The link scheme [`message_markdown`] gives a model mention or skill so the markdown parser
/// hands it to [`ChipLinks`] whole.
const CHIP_SCHEME: &str = "t3-chip:";

/// A sent message as `ChatMarkdown` reads it (`lineBreaks`, `SkillInlineText`): every newline
/// outside fenced code is a hard break, and known model mentions and skills become chip links.
pub fn message_markdown(text: &str, session: &Session) -> String {
    let text = &crate::citation::in_blocks(text);
    let rewrite = text.contains("model:") || text.contains('$');
    let mut source = text.to_owned();
    if rewrite {
        let model_label = |instance: &str, slug: &str| {
            session
                .usable_providers()
                .find(|provider| provider.instance_id == instance)?
                .models
                .iter()
                .find(|model| model.slug == slug)
                .map(|model| model.name.clone())
        };
        let skill_label = |name: &str| {
            session
                .providers
                .iter()
                .flat_map(|provider| &provider.skills)
                .any(|skill| skill["name"].as_str() == Some(name))
                .then(|| name.to_owned())
        };
        let padded = format!("{text} ");
        let mut chips: Vec<_> = composer_chips(&padded, model_label, skill_label)
            .into_iter()
            .filter(|(range, chip, _)| {
                matches!(chip, Chip::Model { .. } | Chip::Skill { .. })
                    && range.end <= text.len()
                    && !in_code(text, range.start)
            })
            .collect();
        chips.sort_by_key(|(range, ..)| std::cmp::Reverse(range.start));
        for (range, chip, label) in chips {
            let label = label.replace('[', "\\[").replace(']', "\\]");
            let destination = crate::mentions::encode_destination(&chip.id());
            source.replace_range(range, &format!("[{label}]({CHIP_SCHEME}{destination})"));
        }
    }
    let mut out = String::with_capacity(source.len() + 16);
    let mut fenced = false;
    let mut lines = source.split('\n').peekable();
    while let Some(line) = lines.next() {
        let fence = line.trim_start().starts_with("```") || line.trim_start().starts_with("~~~");
        if fence {
            fenced = !fenced;
        }
        out.push_str(line);
        if let Some(next) = lines.peek() {
            if !fenced && !fence && !line.trim().is_empty() && !next.trim().is_empty() {
                out.push_str("  ");
            }
            out.push('\n');
        }
    }
    out
}

/// Whether `at` sits inside an inline code span on its line (an odd number of backticks before it).
fn in_code(text: &str, at: usize) -> bool {
    let line_start = text[..at].rfind('\n').map_or(0, |newline| newline + 1);
    text[line_start..at].matches('`').count() % 2 == 1
}

/// A link in a message that names a file or a thread renders as its chip (`ChatMarkdown`'s
/// `MarkdownFileLink` and context references).
pub struct ChipLinks;

struct LinkChip {
    chip: Chip,
    label: SharedString,
}

impl MarkdownPlugin for ChipLinks {
    fn name(&self) -> &str {
        NODE
    }

    fn parse(
        &self,
        node: &markdown_ast::Node,
        _: &MarkdownParseContext<'_>,
    ) -> Option<MarkdownNode> {
        let markdown_ast::Node::Link(link) = node else {
            return None;
        };
        let label: String = link
            .children
            .iter()
            .map(|child| match child {
                markdown_ast::Node::Text(text) => text.value.clone(),
                markdown_ast::Node::InlineCode(code) => code.value.clone(),
                _ => String::new(),
            })
            .collect();
        let chip = if let Some(id) = link.url.strip_prefix(CHIP_SCHEME) {
            Chip::from_id(&percent_decode(id))?
        } else if let Some(rest) = link.url.strip_prefix("t3-context://v1/") {
            context_chip(rest)?
        } else if let Some(template) = Template::parse(&link.url) {
            let says = template.plain();
            return Some(MarkdownNode::new(NODE, template).text(says));
        } else if let Some(quote) = Citation::parse(&link.url) {
            let says = quote.comment.clone().unwrap_or_default();
            return Some(MarkdownNode::new(NODE, quote).text(says));
        } else {
            let path = link_file(&link.url)?;
            if basename(&path) != label {
                return None;
            }
            Chip::File { path }
        };
        let label: SharedString = label.into();
        Some(
            MarkdownNode::new(
                NODE,
                LinkChip {
                    chip,
                    label: label.clone(),
                },
            )
            .text(label),
        )
    }

    fn render(&self, node: &MarkdownNode, _: &mut Window, cx: &mut App) -> impl IntoElement {
        if let Some(quote) = node.data::<Citation>() {
            return crate::citation::embed(quote, theme(cx));
        }
        if let Some(template) = node.data::<Template>() {
            return crate::codex_directives::card(template, theme(cx), cx);
        }
        let Some(link) = node.data::<LinkChip>() else {
            return div().child(node.as_text().to_owned()).into_any_element();
        };
        let reference = match &link.chip {
            Chip::Attachment { image, id } => {
                Some(format!("{}_{id}", if *image { "image" } else { "file" }))
            }
            _ => None,
        };
        // Only a paste's own file name is worth looking its record up for.
        let pasted = link.label.starts_with("pasted-text")
            && reference
                .as_ref()
                .is_some_and(|id| crate::sent_attachments::is_pasted_text(id, cx));
        let label = if pasted {
            t("Pasted text").into()
        } else {
            link.label.clone()
        };
        let tip = match &link.chip {
            Chip::File { path } => path.clone(),
            _ => label.to_string(),
        };
        let file = match &link.chip {
            Chip::File { path } => Some(path.clone()),
            _ => None,
        };
        let session = cx.global::<crate::session::SessionHandle>().0.read(cx);
        let theme = theme(cx);
        div()
            .id(SharedString::from(format!("chip-{}", link.chip.id())))
            .max_w_full()
            .child(render(&link.chip, &label, session, theme))
            .tip(tip)
            .when_some(file, |chip, path| {
                let pressed = path.clone();
                chip.cursor_pointer()
                    .on_click(move |event, _, cx| {
                        crate::file_link::pressed(&pressed, event, cx);
                    })
                    .on_mouse_down(gpui_kit::MouseButton::Right, move |event, _, cx| {
                        cx.stop_propagation();
                        let target = crate::link_menu::Target::File(path.clone());
                        crate::file_link::menu(target, event.position, cx);
                    })
            })
            .when_some(reference, |chip, reference| {
                chip.cursor_pointer().on_click(move |_, _, cx| {
                    crate::sent_attachments::open_reference(&reference, cx);
                })
            })
            .into_any_element()
    }

    fn render_inline(
        &self,
        node: &MarkdownNode,
        _: &InlineRenderContext,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<InlineElement> {
        Some(InlineElement::new(self.render(node, window, cx)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chips(text: &str) -> Vec<(Range<usize>, Chip, String)> {
        composer_chips(
            text,
            |instance, model| {
                (instance == "devReplay" && model == "showcase").then(|| "Showcase".into())
            },
            |_| None,
        )
    }

    #[test]
    fn finds_the_prompt_chips() {
        let text = "Compare [Run the tests](t3-context://v1/thread/thread_abc) with [colors.ts](src/colors.ts) using model:devReplay/showcase. and $review @src/a.ts now";
        let found = chips(text);
        assert_eq!(found.len(), 3, "{found:?}");
        assert_eq!(
            &text[found[0].0.clone()],
            "[Run the tests](t3-context://v1/thread/thread_abc)"
        );
        assert_eq!(
            found[1].1,
            Chip::File {
                path: "src/colors.ts".into()
            }
        );
        assert_eq!(&text[found[1].0.clone()], "[colors.ts](src/colors.ts)");
        assert_eq!(&text[found[2].0.clone()], "model:devReplay/showcase");
        // A link waits for what follows it; a label that is not the file name stays a link.
        assert!(chips("see [colors.ts](src/colors.ts)").is_empty());
        assert!(chips("see [colors](src/colors.ts) ").is_empty());
        assert!(chips("see [a.md](https://x.dev/a.md) ").is_empty());
        assert_eq!(chips("[b\\_&#91;1&#93;.md](a/b_%5B1%5D.md) ").len(), 1);
    }

    #[test]
    fn title_seeds_match_the_web() {
        assert_eq!(
            title_seed(
                "Compare [Run the heavy benchmark turn](t3-context://v1/thread/thread_c38c) with [colors.ts](src/colors.ts) using model:devReplay/showcase and $review @src/lib/math.ts now",
                &[]
            ),
            "Compare Run the heavy benchmark turn with colors.t..."
        );
        assert_eq!(
            title_seed(
                "Look at [colors.ts](src/colors.ts) like [Give me a quick tour of this project](t3-context://v1/thread/thread_94ae)",
                &[]
            ),
            "Look at colors.ts like Give me a quick tour of thi..."
        );
        assert_eq!(
            title_seed("use model:devReplay/showcase now", &[]),
            "use showcase now"
        );
        assert_eq!(title_seed("  ", &[]), "New thread");
    }

    #[test]
    fn chip_ids_round_trip() {
        for chip in [
            Chip::File {
                path: "src/a.ts".into(),
            },
            Chip::Thread {
                thread_id: "t".into(),
            },
            Chip::Model {
                instance_id: "i".into(),
                model: "a/b".into(),
            },
            Chip::Skill {
                name: "review".into(),
            },
        ] {
            assert_eq!(Chip::from_id(&chip.id()), Some(chip));
        }
    }
}
