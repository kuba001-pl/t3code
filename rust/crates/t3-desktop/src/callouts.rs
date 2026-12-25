//! GitHub alerts (`> [!note]`) and the "Insight" blocks Claude writes in its explaining styles
//! (`GITHUB_ALERT_PRESENTATIONS`, `insightSource`).

use std::borrow::Cow;

use gpui_kit::component::text::MarkdownExtensions;
use gpui_kit::{FontWeight, Hsla, ParentElement, Styled, div, px, rgb};

use crate::i18n::t;
use crate::prefs::dp;
use crate::ui::{icon, theme};

const INSIGHT: &str = "t3-insight";
const OPENING: &str = "★ Insight";

struct Kind {
    name: &'static str,
    icon: &'static str,
    /// The rule's colour at 70 %, and the title's in light and dark. An insight takes `--info`.
    inks: Option<(u32, u32, u32)>,
}

const KINDS: [Kind; 6] = [
    Kind {
        name: INSIGHT,
        icon: "star",
        inks: None,
    },
    Kind {
        name: "note",
        icon: "info",
        inks: Some((0x2b_7f_ff, 0x15_5d_fc, 0x51_a2_ff)),
    },
    Kind {
        name: "tip",
        icon: "lightbulb",
        inks: Some((0x00_bc_7d, 0x00_99_66, 0x00_d4_92)),
    },
    Kind {
        name: "important",
        icon: "message-square-warning",
        inks: Some((0xad_46_ff, 0x98_10_fa, 0xc2_7a_ff)),
    },
    Kind {
        name: "warning",
        icon: "triangle-alert",
        inks: Some((0xfe_9a_00, 0xe1_71_00, 0xfe_9a_00)),
    },
    Kind {
        name: "caution",
        icon: "octagon-alert",
        inks: Some((0xfb_2c_36, 0xe7_00_0b, 0xff_64_67)),
    },
];

fn label(name: &str) -> &'static str {
    match name {
        "note" => t("Note"),
        "tip" => t("Tip"),
        "important" => t("Important"),
        "warning" => t("Warning"),
        "caution" => t("Caution"),
        _ => t("Insight"),
    }
}

pub fn extend(extensions: MarkdownExtensions) -> MarkdownExtensions {
    KINDS.iter().fold(extensions, |extensions, kind| {
        extensions.block_surface(kind.name, move |_, cx| {
            let theme = theme(cx);
            let (rule, ink): (Hsla, Hsla) = match kind.inks {
                None => (
                    rgb(crate::theme::INFO).into(),
                    rgb(crate::theme::INFO).into(),
                ),
                Some((rule, light, dark)) => (
                    Hsla::from(rgb(rule)).opacity(0.7),
                    rgb(if theme.is_dark() { dark } else { light }).into(),
                ),
            };
            div()
                .flex()
                .flex_col()
                .border_l(px(2.))
                .border_color(rule)
                .pl(dp(12.))
                .child(
                    div()
                        .mb(dp(crate::thread_view::PARAGRAPH_GAP))
                        .flex()
                        .items_center()
                        .gap(dp(6.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(ink)
                        .child(icon(kind.icon, dp(14.), ink))
                        .child(label(kind.name)),
                )
        })
    })
}

/// Tracks the fenced code blocks of a text read line by line.
#[derive(Default)]
pub struct Fences(Option<(char, usize)>);

impl Fences {
    /// Whether `line` belongs to a fenced block, its fences included.
    pub fn holds(&mut self, line: &str) -> bool {
        let trimmed = line.trim_start();
        let mark = trimmed
            .chars()
            .next()
            .filter(|mark| matches!(mark, '`' | '~'));
        let length = mark.map_or(0, |mark| trimmed.chars().take_while(|c| *c == mark).count());
        match (self.0, mark) {
            (Some((open, least)), Some(mark))
                if mark == open && length >= least && trimmed[length..].trim().is_empty() =>
            {
                self.0 = None;
                true
            }
            (Some(_), _) => true,
            // Backticks after the opening ones make it a code span.
            (None, Some(mark))
                if length >= 3 && (mark == '~' || !trimmed[length..].contains('`')) =>
            {
                self.0 = Some((mark, length));
                true
            }
            _ => false,
        }
    }
}

/// Whether an insight starts or ends with this line.
pub fn bounds(line: &str) -> bool {
    ruled(line, OPENING).is_some() || ruled(line, "").is_some()
}

/// The indent of a line that is only `body` and a rule of at least three `─`, maybe in backticks.
fn ruled<'l>(line: &'l str, body: &str) -> Option<&'l str> {
    let line = line.trim_end();
    let bare = line.trim_start_matches(' ');
    let indent = &line[..line.len() - bare.len()];
    let bare = match bare.strip_prefix('`') {
        Some(ticked) => ticked.strip_suffix('`')?,
        None => bare,
    };
    let rest = bare.strip_prefix(body)?;
    let rule = rest.trim_start_matches([' ', '\t']);
    let spaced = body.is_empty() == (rule.len() == rest.len());
    let drawn = rule.chars().count() >= 3 && rule.chars().all(|letter| letter == '─');
    (indent.len() <= 3 && spaced && drawn).then_some(indent)
}

/// An agent's text with its insights written as callouts, and every line break kept in a text
/// that has one (`shouldPreserveAssistantLineBreaks`).
pub fn insights(text: &str) -> Cow<'_, str> {
    let opens = |line: &str| {
        line.strip_prefix(OPENING)
            .is_some_and(|rest| rest.starts_with(|c: char| c.is_whitespace() || c == '─'))
            || (line.starts_with('`') && ruled(line, OPENING).is_some())
    };
    if !text.contains(OPENING) {
        return Cow::Borrowed(text);
    }
    let breaks = text.trim_start_matches('\u{feff}').lines().any(opens);
    let mut out = String::with_capacity(text.len() + 64);
    let mut fences = Fences::default();
    let mut open: Option<&str> = None;
    let mut lines = text.trim_start_matches('\u{feff}').lines().peekable();
    while let Some(line) = lines.next() {
        let code = fences.holds(line);
        match open {
            None => {
                if let Some(indent) = ruled(line, OPENING).filter(|_| !code) {
                    open = Some(indent);
                    out.push_str("> [!");
                    out.push_str(INSIGHT);
                    out.push_str("]\n");
                    continue;
                }
            }
            Some(indent) => {
                if !code && ruled(line, "") == Some(indent) {
                    open = None;
                    out.push('\n');
                    continue;
                }
                out.push_str("> ");
            }
        }
        out.push_str(line);
        let follows = lines.peek().is_some_and(|next| !next.trim().is_empty());
        if breaks && !code && follows && !line.trim().is_empty() {
            out.push_str("  ");
        }
        out.push('\n');
    }
    Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::insights;

    #[test]
    fn an_insight_becomes_a_callout_outside_code_only() {
        let text = "Before\n\n`★ Insight ─────`\n- one\n```\n─────\n```\nlast\n`─────`\nAfter";
        assert_eq!(
            insights(text),
            "Before\n\n> [!t3-insight]\n> - one  \n> ```\n> ─────\n> ```\n> last  \n\nAfter\n"
        );
        let code = "```\n★ Insight ─────\n```\n";
        assert_eq!(insights(code), code);
        assert_eq!(insights("the ★ Insight mark"), "the ★ Insight mark\n");
    }
}
