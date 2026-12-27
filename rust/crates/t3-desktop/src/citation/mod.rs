//! Passages quoted from an agent's reply (`assistantCitations.ts`): the link a prompt carries for
//! one, how a sent message shows it, and what is offered over a selection (`toolbar`).

mod toolbar;

use std::ops::Range;
use std::sync::LazyLock;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, HighlightStyle, InteractiveElement as _, IntoElement as _, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, StyledText, div,
};

use crate::prefs::dp;
use crate::reply::{collapse, cut};
use crate::theme::{Theme, radius};
pub use toolbar::{Quotes, Source};

pub const MAX_TEXT: usize = 8_000;
pub const MAX_COMMENT: usize = 8_000;
const MAX_ID: usize = 4_096;
const CONTEXT: usize = 32;
const LABEL: usize = 64;
const PREFIX: &str = "t3-citation://v1/";

static LINK: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"\[Assistant quote\]\((t3-citation://v1/[^\s)]+)\)").expect("citation")
});

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Citation {
    pub environment: String,
    pub thread: String,
    pub message: String,
    pub text: String,
    /// In UTF-16 units of the reply's text with its whitespace collapsed.
    start: usize,
    end: usize,
    prefix: String,
    suffix: String,
    pub comment: Option<String>,
}

fn units(text: &str) -> usize {
    text.encode_utf16().count()
}

/// The last `count` UTF-16 units of `text`, never half a character.
fn tail(text: &str, count: usize) -> &str {
    let mut length = 0;
    let start = text.char_indices().rev().find_map(|(at, c)| {
        length += c.len_utf16();
        (length > count).then_some(at + c.len_utf8())
    });
    &text[start.unwrap_or(0)..]
}

/// `encodeURIComponent`, and what it leaves that Markdown would read.
pub fn encode_part(text: &str, keeps: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || keeps.as_bytes().contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// A value of `URLSearchParams`.
fn encode_value(text: &str) -> String {
    encode_part(text, "*-._ ").replace(' ', "+")
}

impl Citation {
    /// The `quote` of `text`, a reply as it is drawn (`createAssistantTextSelector`).
    pub fn new(
        environment: &str,
        thread: &str,
        message: &str,
        text: &str,
        quote: Range<usize>,
    ) -> Option<Self> {
        let quoted = text.get(quote.clone())?;
        if quoted.trim().is_empty() {
            return None;
        }
        let before = collapse(&text[..quote.start]);
        let joins = before.ends_with(' ') && quoted.starts_with(char::is_whitespace);
        let start = &before[..before.len() - usize::from(joins)];
        let until = collapse(&text[..quote.end]);
        let whole = collapse(text);
        Some(Self {
            environment: environment.to_owned(),
            thread: thread.to_owned(),
            message: message.to_owned(),
            text: quoted.to_owned(),
            start: units(start),
            end: units(&until),
            prefix: tail(start, CONTEXT).to_owned(),
            suffix: cut(&whole[until.len()..], CONTEXT).to_owned(),
            comment: None,
        })
    }

    pub fn parse(href: &str) -> Option<Self> {
        let (path, query) = href.strip_prefix(PREFIX)?.split_once('?')?;
        let mut parts = path.split('/').map(crate::chips::percent_decode);
        let (environment, thread, message) = (parts.next()?, parts.next()?, parts.next()?);
        if parts.next().is_some() || query.contains('#') {
            return None;
        }
        let mut values: [Option<String>; 6] = Default::default();
        for pair in query.split('&') {
            let (key, value) = pair.split_once('=')?;
            let at = ["text", "start", "end", "prefix", "suffix", "comment"];
            let at = at.iter().position(|known| *known == key)?;
            let value = crate::chips::percent_decode(&value.replace('+', " "));
            if values[at].replace(value).is_some() {
                return None;
            }
        }
        let [text, start, end, prefix, suffix, comment] = values;
        let number = |value: Option<String>| {
            let value = value.filter(|value| value.bytes().all(|byte| byte.is_ascii_digit()))?;
            value.parse::<usize>().ok()
        };
        let known = Self {
            environment,
            thread,
            message,
            text: text?,
            start: number(start)?,
            end: number(end)?,
            prefix: prefix?,
            suffix: suffix?,
            comment,
        };
        let ids = [&known.environment, &known.thread, &known.message];
        let is_fine = ids.iter().all(|id| (1..=MAX_ID).contains(&units(id)))
            && !known.text.trim().is_empty()
            && units(&known.text) <= MAX_TEXT
            && known.end > known.start
            && units(&known.prefix) <= CONTEXT
            && units(&known.suffix) <= CONTEXT
            && (known.comment.as_ref())
                .is_none_or(|comment| (1..=MAX_COMMENT).contains(&units(comment)));
        is_fine.then_some(known)
    }

    pub fn href(&self) -> String {
        let id = |id: &str| encode_part(id, "-_.~");
        let mut href = format!(
            "{PREFIX}{}/{}/{}?text={}&start={}&end={}&prefix={}&suffix={}",
            id(&self.environment),
            id(&self.thread),
            id(&self.message),
            encode_value(&self.text),
            self.start,
            self.end,
            encode_value(&self.prefix),
            encode_value(&self.suffix),
        );
        if let Some(comment) = &self.comment {
            href.push_str("&comment=");
            href.push_str(&encode_value(comment));
        }
        href
    }

    /// `serializeAssistantCitation`.
    pub fn markdown(&self) -> String {
        format!("[Assistant quote]({})", self.href())
    }

    pub fn with_comment(&self, comment: &str) -> Self {
        let comment = comment.trim();
        Self {
            comment: (!comment.is_empty()).then(|| comment.to_owned()),
            ..self.clone()
        }
    }

    pub fn is_too_long(&self) -> bool {
        units(&self.text) > MAX_TEXT
    }

    /// `assistantCitationLabel`.
    pub fn label(&self) -> String {
        let comment = self.comment.as_deref().map(str::trim);
        let preview = collapse(
            comment
                .filter(|text| !text.is_empty())
                .unwrap_or(&self.text),
        );
        match cut(&preview, LABEL) {
            whole if whole.len() == preview.len() => preview,
            start => format!("{start}…"),
        }
    }

    /// Where the quote is in `text` now (`findAssistantCitationText`), if only one place fits.
    pub fn find(&self, text: &str) -> Option<Range<usize>> {
        let quote = collapse(&self.text);
        let (prefix, suffix) = (collapse(&self.prefix), collapse(&self.suffix));
        // Every byte of the collapsed text, by its place in `text`.
        let mut places = Vec::with_capacity(text.len() + 1);
        let mut whole = String::with_capacity(text.len());
        for (at, c) in text.char_indices() {
            if c.is_whitespace() {
                if whole.ends_with(' ') {
                    continue;
                }
                whole.push(' ');
                places.push(at);
            } else {
                whole.push(c);
                places.extend(std::iter::repeat_n(at, c.len_utf8()));
            }
        }
        places.push(text.len());
        let found: Vec<usize> = whole
            .char_indices()
            .map(|(at, _)| at)
            .filter(|at| whole[*at..].starts_with(&quote))
            .collect();
        let fits = |at: &&usize| {
            whole[..**at].ends_with(&prefix) && whole[**at + quote.len()..].starts_with(&suffix)
        };
        let mut fitting = found.iter().filter(fits);
        let at = match (fitting.next(), fitting.next()) {
            (Some(at), None) => *at,
            (None, _) if found.len() == 1 => found[0],
            _ => return None,
        };
        Some(places[at]..places[at + quote.len()])
    }
}

/// The quotes in a prompt, and where each link is.
pub fn collect(text: &str) -> Vec<(Range<usize>, Citation)> {
    let links = LINK.captures_iter(text);
    let quotes = links.filter_map(|link| {
        let quote = Citation::parse(link.get(1)?.as_str())?;
        Some((link.get(0)?.range(), quote))
    });
    quotes.collect()
}

fn replaced(text: &str, with: impl Fn(&Citation, &str) -> String) -> String {
    let mut out = String::with_capacity(text.len());
    let mut from = 0;
    for (range, quote) in collect(text) {
        out.push_str(&text[from..range.start]);
        out.push_str(&with(&quote, &text[..range.start]));
        from = range.end;
    }
    out.push_str(&text[from..]);
    out
}

/// `assistantCitationsToPlainText`.
pub fn plain(text: &str) -> String {
    replaced(text, |quote, _| match &quote.comment {
        Some(comment) => format!("{}\nComment: {comment}", quote.text),
        None => quote.text.clone(),
    })
}

/// A message whose quotes are paragraphs of their own, as their cards are.
pub fn in_blocks(text: &str) -> String {
    if !text.contains(PREFIX) {
        return text.to_owned();
    }
    let spread = replaced(text, |quote, before| {
        let line = &before[before.rfind('\n').map_or(0, |at| at + 1)..];
        let marker = line.trim_start();
        let digits = marker.trim_start_matches(|c: char| c.is_ascii_digit());
        let mark = if ["- ", "* ", "+ "]
            .iter()
            .any(|mark| marker.starts_with(mark))
        {
            2
        } else if digits.len() < marker.len()
            && (digits.starts_with(". ") || digits.starts_with(") "))
        {
            marker.len() - digits.len() + 2
        } else {
            0
        };
        let indent = " ".repeat(line.len() - marker.len() + mark);
        let leads = marker.get(mark..).is_none_or(|rest| rest.trim().is_empty());
        let start = if leads {
            String::new()
        } else {
            format!("\n\n{indent}")
        };
        format!("{start}{}\n\n{indent}", quote.markdown())
    });
    spread.trim_end().to_owned()
}

/// `AssistantCitationEmbed`: the passage between what surrounds it, and the comment on it.
pub fn embed(quote: &Citation, theme: &Theme) -> AnyElement {
    let (rest, hover) = if theme.is_dark() {
        (0.35, 0.5)
    } else {
        (0.1, 0.14)
    };
    let mut text = String::new();
    let whole = quote.prefix.is_empty() && quote.suffix.is_empty();
    if !quote.prefix.is_empty() {
        text = format!("…{}", collapse(&quote.prefix));
    }
    let start = text.len();
    text.push_str(&collapse(&quote.text));
    let marked = start..text.len();
    if !quote.suffix.is_empty() {
        text.push_str(&collapse(&quote.suffix));
        text.push('…');
    }
    let mark = HighlightStyle {
        color: Some(theme.foreground),
        background_color: Some(theme.foreground.opacity(0.12)),
        ..HighlightStyle::default()
    };
    let target = quote.clone();
    let id = SharedString::from(format!("quote:{}", quote.href()));
    let card = div()
        .id(id)
        .w_full()
        .min_w_0()
        .rounded(radius())
        .px(dp(10.))
        .py(dp(6.))
        .text_sm()
        .line_height(dp(20.))
        .bg(gpui_kit::black().opacity(rest))
        .text_color(theme.muted_foreground)
        .cursor_pointer()
        .hover(move |style| style.bg(gpui_kit::black().opacity(hover)))
        .child(div().line_clamp(2).text_ellipsis().child(
            StyledText::new(text).when(!whole, |text| text.with_highlights([(marked, mark)])),
        ))
        .on_click(move |_, _, cx| show(&target, cx));
    div()
        .w_full()
        .min_w_0()
        .child(card)
        .children((quote.comment.clone()).map(|comment| div().mt(dp(6.)).child(comment)))
        .into_any_element()
}

/// Goes to the reply a quote is from (`openAssistantCitation`).
pub fn show(quote: &Citation, cx: &mut App) {
    let session = cx.global::<crate::session::SessionHandle>().0.clone();
    let quote = quote.clone();
    session.update(cx, |session, cx| {
        session.show_message(quote.thread.clone(), quote.message.clone(), cx);
        cx.emit(toolbar::Shown(quote));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPLY: &str = "The build fails.\nRun  `vp i` (again) – it's 100% safe.\n";

    fn quote(words: &str) -> Citation {
        let at = REPLY.find(words).unwrap();
        Citation::new(
            "local",
            "thread:1",
            "message/ä",
            REPLY,
            at..at + words.len(),
        )
        .unwrap()
    }

    /// The web's link for the same selection, so either client reads the other's.
    #[test]
    fn writes_the_web_s_link_and_reads_it() {
        let quote = quote("(again) – it's").with_comment(" why? ");
        assert_eq!(
            quote.markdown(),
            "[Assistant quote](t3-citation://v1/local/thread%3A1/message%2F%C3%A4?text=%28again%29+%E2%80%93+it%27s&start=28&end=42&prefix=The+build+fails.+Run+%60vp+i%60+&suffix=+100%25+safe.+&comment=why%3F)"
        );
        let text = format!("see {} ok", quote.markdown());
        let found = collect(&text);
        assert_eq!(found, [(4..text.len() - 3, quote)]);
        assert_eq!(plain(&text), "see (again) – it's\nComment: why? ok");
        assert!(Citation::parse("t3-citation://v1/a/b/c?text=x&start=0").is_none());
    }

    #[test]
    fn finds_its_place_again_only_when_it_is_certain() {
        let known = quote("Run  `vp i`");
        let moved = format!("New first line.\n\n{REPLY}");
        assert_eq!(&moved[known.find(&moved).unwrap()], "Run  `vp i`");
        assert_eq!(known.find(&format!("{REPLY}{REPLY}")), None);
        assert_eq!(known.find("nothing of it"), None);
    }

    #[test]
    fn quotes_stand_in_paragraphs_of_their_own() {
        let link = quote("build").markdown();
        assert_eq!(
            in_blocks(&format!("{link} why?")),
            format!("{link}\n\n why?")
        );
        assert_eq!(
            in_blocks(&format!("1. see {link}")),
            format!("1. see \n\n   {link}")
        );
    }
}
