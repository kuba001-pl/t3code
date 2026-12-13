//! The composer's `@` file mentions (`composerTrigger.ts`, `useComposerMenuItems.ts`,
//! `ComposerCommandMenu.tsx`, `ComposerCommandMenuLayer.tsx`): the trigger at the caret, the
//! `projects.searchEntries` results in server order, and the drawer above the composer.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, BoxShadow, Hsla, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, Task, div, point, px,
};

use crate::file_icons::file_icon;
use crate::theme::{RADIUS, RADIUS_2XL, Theme};
use crate::ui::icon;

/// `PROJECT_PATH_SEARCH_DEBOUNCE_MS`.
pub const SEARCH_DEBOUNCE_MS: u64 = 120;
/// `COMPOSER_PATH_SEARCH_LIMIT`.
pub const SEARCH_LIMIT: u64 = 80;
/// `--chat-composer-drawer-inset`: the drawer is this much narrower than the card on each side.
const DRAWER_INSET: f32 = 22.;
/// How far the drawer tucks under the card's top edge (`1rem + 1px`).
pub const DRAWER_OVERLAP: f32 = 17.;

/// An `@` token ending at the caret: byte range of `@query` and the query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trigger {
    pub start: usize,
    pub end: usize,
    pub query: String,
}

/// `detectComposerTrigger` for the `path` kind: `@` at the start of the whitespace-delimited
/// token that ends at the caret, unless the query already names lines (`foo.ts:12-20`).
pub fn path_trigger(text: &str, cursor: usize) -> Option<Trigger> {
    let cursor = cursor.min(text.len());
    if !text.is_char_boundary(cursor) {
        return None;
    }
    let before = &text[..cursor];
    let start = before
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map_or(0, |(at, c)| at + c.len_utf8());
    let token = &before[start..];
    let query = token.strip_prefix('@')?;
    if names_lines(query) {
        return None;
    }
    Some(Trigger {
        start,
        end: cursor,
        query: query.to_owned(),
    })
}

/// `foo.ts:12` or `foo.ts:12-20`: a line reference, not a search.
fn names_lines(query: &str) -> bool {
    let Some((path, lines)) = query.rsplit_once(':') else {
        return false;
    };
    let mut parts = lines.splitn(2, '-');
    let digits = |part: Option<&str>| {
        part.is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    };
    !path.is_empty() && digits(parts.next()) && parts.next().is_none_or(|end| digits(Some(end)))
}

/// `serializeComposerFileLink`: `[basename](encodedPath)`.
pub fn file_link(path: &str) -> String {
    let base = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let mut label = String::new();
    for c in base.chars() {
        match c {
            '[' => label.push_str("&#91;"),
            ']' => label.push_str("&#93;"),
            '\\' | '*' | '_' | '~' | '&' | '`' | '<' => {
                label.push('\\');
                label.push(c);
            }
            c => label.push(c),
        }
    }
    let destination = encode_destination(path);
    let rooted = path.starts_with(['/', '\\'])
        || (path.len() > 2
            && path.as_bytes()[1] == b':'
            && matches!(path.as_bytes()[2], b'/' | b'\\'));
    let scheme = path.split_once(':').is_some_and(|(prefix, _)| {
        let mut chars = prefix.chars();
        chars.next().is_some_and(|c| c.is_ascii_alphabetic())
            && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
    });
    if !path.is_empty() && !rooted && scheme {
        format!("[{label}](./{destination})")
    } else {
        format!("[{label}]({destination})")
    }
}

/// `encodeURI`, then `( ) & # ? \` percent-encoded too (`encodeMarkdownLinkDestination`).
fn encode_destination(path: &str) -> String {
    let mut out = String::new();
    for byte in path.bytes() {
        let keep = byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b';' | b','
                    | b'/'
                    | b':'
                    | b'@'
                    | b'='
                    | b'+'
                    | b'$'
                    | b'-'
                    | b'_'
                    | b'.'
                    | b'!'
                    | b'~'
                    | b'*'
                    | b'\''
            );
        if keep {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// A `projects.searchEntries` row.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub path: String,
    pub directory: bool,
}

impl Entry {
    fn label(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }

    fn parent(&self) -> &str {
        self.path.rsplit_once('/').map_or("", |(parent, _)| parent)
    }
}

/// The open menu: its trigger, results and highlight.
#[derive(Default)]
pub struct Mentions {
    pub trigger: Option<Trigger>,
    /// Escape closed the trigger starting here; typing on in it keeps it closed.
    pub dismissed_at: Option<usize>,
    pub entries: Vec<Entry>,
    /// The query the entries answer, so a newer search keeps the old rows until it lands.
    pub answered: Option<String>,
    pub loading: bool,
    pub highlight: usize,
    pub search: Option<Task<()>>,
}

impl Mentions {
    pub fn open(&self) -> bool {
        self.trigger.is_some()
    }

    /// Follows the text: returns the query to search when it changed.
    pub fn follow(&mut self, text: &str, cursor: usize) -> Option<String> {
        let trigger = path_trigger(text, cursor);
        if let (Some(dismissed), Some(trigger)) = (self.dismissed_at, &trigger)
            && trigger.start == dismissed
        {
            self.trigger = None;
            return None;
        }
        self.dismissed_at = None;
        let changed = trigger.as_ref().map(|t| &t.query) != self.trigger.as_ref().map(|t| &t.query);
        let reopened = trigger.is_some() && self.trigger.is_none();
        self.trigger = trigger;
        if self.trigger.is_none() {
            self.search = None;
            self.loading = false;
            return None;
        }
        if changed || reopened {
            self.highlight = 0;
            return self.trigger.as_ref().map(|t| t.query.clone());
        }
        None
    }

    pub fn dismiss(&mut self) {
        self.dismissed_at = self.trigger.as_ref().map(|t| t.start);
        self.trigger = None;
        self.search = None;
        self.loading = false;
    }

    pub fn close(&mut self) {
        self.trigger = None;
        self.dismissed_at = None;
        self.search = None;
        self.loading = false;
    }

    pub fn move_highlight(&mut self, down: bool) {
        let count = self.entries.len();
        if count > 0 {
            self.highlight = if down {
                (self.highlight + 1) % count
            } else {
                (self.highlight + count - 1) % count
            };
        }
    }

    pub fn highlighted(&self) -> Option<&Entry> {
        self.entries
            .get(self.highlight)
            .or_else(|| self.entries.first())
    }
}

/// `ComposerBanner.Surface` (attached): the glass behind the list, opaque here since GPUI has no
/// backdrop blur, so it is the 80% surface over the canvas.
fn surface(theme: &Theme) -> (Hsla, Hsla, BoxShadow) {
    let over = |top: Hsla, under: Hsla| {
        let top = top.to_rgb();
        let under = under.to_rgb();
        let mix = |a: f32, b: f32| a * 0.8 + b * 0.2;
        Hsla::from(gpui_kit::Rgba {
            r: mix(top.r, under.r),
            g: mix(top.g, under.g),
            b: mix(top.b, under.b),
            a: 1.,
        })
    };
    if theme.is_dark() {
        (
            over(theme.card, theme.background),
            gpui_kit::white().opacity(0.05),
            BoxShadow {
                color: gpui_kit::black().opacity(0.75),
                offset: point(px(0.), px(14.)),
                blur_radius: px(32.),
                spread_radius: px(-18.),
                inset: false,
            },
        )
    } else {
        (
            over(theme.card, theme.background),
            theme.foreground.opacity(0.08),
            BoxShadow {
                color: gpui_kit::black().opacity(0.05),
                offset: point(px(0.), px(1.)),
                blur_radius: px(2.),
                spread_radius: px(0.),
                inset: false,
            },
        )
    }
}

/// The drawer, positioned with its bottom edge [`DRAWER_OVERLAP`] below the anchor it sits in
/// (a zero-height box at the card's top edge). Rows report clicks and hovers by index.
pub fn drawer(
    mentions: &Mentions,
    theme: &Theme,
    on_pick: impl Fn(usize, &mut gpui_kit::Window, &mut gpui_kit::App) + Clone + 'static,
    on_hover: impl Fn(usize, &mut gpui_kit::Window, &mut gpui_kit::App) + Clone + 'static,
) -> AnyElement {
    let (bg, border, shadow) = surface(theme);
    let secondary = theme.muted_foreground;
    let rows = mentions.entries.iter().enumerate().map(|(index, entry)| {
        let active = index == mentions.highlight;
        let (icon_name, color) = if entry.directory {
            ("folder", theme.icon_muted)
        } else {
            let (name, light, dark) = file_icon(&entry.path);
            let rgb = if theme.is_dark() { dark } else { light };
            (name, gpui_kit::rgb(rgb).into())
        };
        let pick = on_pick.clone();
        let hover = on_hover.clone();
        div()
            .id(("mention", index))
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            // `min-h-7 py-1.5` around 16px of content.
            .h(px(28.))
            .px_2()
            .rounded(RADIUS)
            .cursor_pointer()
            .text_sm()
            .text_color(theme.foreground)
            .when(active, |row| row.bg(theme.accent))
            .on_hover(move |hovered, window, cx| {
                if *hovered {
                    hover(index, window, cx);
                }
            })
            .on_mouse_down(gpui_kit::MouseButton::Left, |_, window, _| {
                // The editor keeps focus (`preventDefault` on mousedown).
                window.prevent_default();
            })
            .on_click(move |_, window, cx| pick(index, window, cx))
            .child(icon(icon_name, px(16.), color))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_none()
                            .max_w(gpui_kit::relative(0.45))
                            .truncate()
                            .text_xs()
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .child(entry.label().to_owned()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(secondary)
                            .child(entry.parent().to_owned()),
                    ),
            )
    });
    let status = if mentions.entries.is_empty() {
        Some(if mentions.loading || mentions.answered.is_none() {
            "Searching workspace files..."
        } else {
            "No matching files or folders."
        })
    } else {
        None
    };
    div()
        .absolute()
        .left(px(DRAWER_INSET))
        .right(px(DRAWER_INSET))
        .bottom(px(-DRAWER_OVERLAP))
        .child(
            div()
                .flex()
                .flex_col()
                .pb(px(DRAWER_OVERLAP))
                .rounded_t(RADIUS_2XL)
                .border_1()
                .border_b_0()
                .border_color(border)
                .bg(bg)
                .shadow(vec![shadow])
                .when_some(status, |drawer, status| {
                    drawer.child(
                        div()
                            .px_5()
                            .pt(px(14.))
                            .pb_7()
                            .text_xs()
                            .text_color(secondary)
                            .child(status),
                    )
                })
                .when(status.is_none(), |drawer| {
                    drawer.child(
                        div()
                            .id("mention-list")
                            .max_h(px(288.))
                            .overflow_y_scroll()
                            .p_2()
                            .flex()
                            .flex_col()
                            .children(rows),
                    )
                }),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn triggers_follow_the_caret_token() {
        assert_eq!(
            path_trigger("see @src/ap", 11),
            Some(Trigger {
                start: 4,
                end: 11,
                query: "src/ap".into()
            })
        );
        assert_eq!(path_trigger("@", 1).map(|t| t.query), Some(String::new()));
        assert_eq!(path_trigger("mail a@b", 8), None);
        assert_eq!(path_trigger("@foo.ts:12-20", 13), None);
        assert_eq!(path_trigger("@foo bar", 8), None);
    }

    #[test]
    fn links_match_the_web_serializer() {
        assert_eq!(file_link("src/index.ts"), "[index.ts](src/index.ts)");
        assert_eq!(
            file_link("docs/my notes.md"),
            "[my notes.md](docs/my%20notes.md)"
        );
        assert_eq!(
            file_link("a/b_[1].md"),
            "[b\\_&#91;1&#93;.md](a/b_%5B1%5D.md)"
        );
        assert_eq!(file_link("c:file"), "[c:file](./c:file)");
    }
}
