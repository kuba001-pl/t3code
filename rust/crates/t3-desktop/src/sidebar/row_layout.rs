//! What a thread row shows and where (`thread-row-layout.ts`): the lines of the client's
//! `sidebarRowLayout`, the rules that fold empty ones, and the items as a row draws them.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Div, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement, Pixels,
    Styled, div, px,
};
use serde_json::{Map, Value, json};

use crate::i18n::{Word, t};
use crate::prefs::dp;
use crate::theme::Theme;
use crate::ui::{Tipped, icon};

pub const KEY: &str = "sidebarRowLayout";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Item {
    Title,
    ProjectIcon,
    ProjectName,
    Environment,
    Branch,
    Terminals,
    PullRequest,
    Issues,
    Agents,
    Subagents,
    Time,
    Spacer,
}

/// `SIDEBAR_ROW_ITEMS`: the id kept in the settings, the name and the editor's glyph.
const ITEMS: [(Item, &str, Word, &str); 12] = [
    (Item::Title, "title", Word::plain("Thread title"), "type"),
    (
        Item::ProjectIcon,
        "projectIcon",
        Word::plain("Project icon"),
        "square-dashed",
    ),
    (
        Item::ProjectName,
        "projectName",
        Word::plain("Project name"),
        "folder",
    ),
    (
        Item::Environment,
        "environment",
        Word::meaning(0x276c_164b_5898_75ce, "Environment"),
        "laptop",
    ),
    (
        Item::Branch,
        "branch",
        Word::plain("Branch and worktree"),
        "git-branch",
    ),
    (
        Item::Terminals,
        "terminals",
        Word::plain("Running terminals"),
        "terminal",
    ),
    (
        Item::PullRequest,
        "pullRequest",
        Word::plain("Pull request"),
        "git-pull-request",
    ),
    (
        Item::Issues,
        "issues",
        Word::plain("Linked issues"),
        "circle-dot",
    ),
    (
        Item::Agents,
        "agents",
        Word::meaning(0xf6ee_86df_f72e_a9ff, "Provider"),
        "cpu",
    ),
    (
        Item::Subagents,
        "subagents",
        Word::plain("Running subagents"),
        "bot",
    ),
    (Item::Time, "time", Word::plain("Time and status"), "clock"),
    (
        Item::Spacer,
        "spacer",
        Word::meaning(0x0649_5273_5a6b_1186, "Spacer"),
        "",
    ),
];

impl Item {
    fn entry(self) -> &'static (Self, &'static str, Word, &'static str) {
        ITEMS
            .iter()
            .find(|(item, ..)| *item == self)
            .unwrap_or(&ITEMS[0])
    }

    pub fn label(self) -> &'static str {
        self.entry().2.shown()
    }

    pub fn glyph(self) -> &'static str {
        self.entry().3
    }

    /// `sidebarRowItemForms`, the default first.
    pub fn forms(self) -> &'static [Form] {
        match self {
            Self::Environment | Self::Branch => &[Form::Wide, Form::Compact],
            Self::Title => &[Form::Truncate, Form::Wrap],
            _ => &[],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    Wide,
    Compact,
    Truncate,
    Wrap,
}

impl Form {
    fn id(self) -> &'static str {
        match self {
            Self::Wide => "wide",
            Self::Compact => "compact",
            Self::Truncate => "truncate",
            Self::Wrap => "wrap",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Wide => t("Icon and name"),
            Self::Compact => t("Icon only"),
            Self::Truncate => t("One line"),
            Self::Wrap => t("Wrap to two lines"),
        }
    }
}

/// An item in its place. Spacers may repeat, so each has a number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Token {
    pub item: Item,
    pub form: Option<Form>,
    pub spacer: usize,
}

impl Token {
    fn parse(stored: &str) -> Option<Self> {
        let (id, form) = stored.split_once(':').unwrap_or((stored, ""));
        let item = ITEMS.iter().find(|(_, name, ..)| *name == id)?.0;
        let forms = item.forms();
        Some(Self {
            item,
            form: (forms.iter().copied())
                .find(|known| known.id() == form)
                .or(forms.first().copied()),
            spacer: 0,
        })
    }

    fn stored(self) -> String {
        let id = self.item.entry().1;
        self.form
            .map_or_else(|| id.to_owned(), |form| format!("{id}:{}", form.id()))
    }

    pub fn same(self, other: Self) -> bool {
        self.item == other.item && self.spacer == other.spacer
    }
}

pub const TOP: usize = 0;
pub const MIDDLE: usize = 1;
pub const BOTTOM: usize = 2;
pub const HIDDEN: usize = 3;
const LINES: [&str; 4] = ["top", "middle", "bottom", "hidden"];
const DEFAULTS: [&[&str]; 4] = [
    &["projectIcon", "projectName", "spacer", "time"],
    &["title"],
    &[
        "environment:wide",
        "spacer",
        "terminals",
        "subagents",
        "pullRequest",
        "issues",
        "agents",
    ],
    &["branch:wide"],
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    /// The top, middle and bottom line, then the hidden items.
    pub lines: [Vec<Token>; 4],
    /// Every card keeps all its lines, so all have the same height.
    pub keep: bool,
}

impl Default for Layout {
    fn default() -> Self {
        Self::resolve(&Value::Null)
    }
}

impl Layout {
    pub fn of(cx: &App) -> Self {
        Self::resolve(&crate::settings::store::held_value(KEY, cx))
    }

    /// `resolveSidebarRowLayout`.
    fn resolve(stored: &Value) -> Self {
        let saved = |line: &str| -> Vec<&str> {
            let tokens = stored[line].as_array().into_iter().flatten();
            tokens.filter_map(Value::as_str).collect()
        };
        let custom = LINES.iter().any(|line| !saved(line).is_empty());
        let mut layout = Self {
            lines: Default::default(),
            keep: custom
                && saved("keep")
                    .iter()
                    .any(|line| ["middle", "bottom"].contains(line)),
        };
        let mut spacers = 0;
        for (line, name) in LINES.iter().enumerate() {
            let tokens = if custom {
                saved(name)
            } else {
                DEFAULTS[line].to_vec()
            };
            for token in tokens.into_iter().filter_map(Token::parse) {
                layout.place(line, token, &mut spacers);
            }
        }
        // Items a saved layout never mentions take their default line.
        for (line, tokens) in DEFAULTS.iter().enumerate() {
            for token in tokens.iter().copied().filter_map(Token::parse) {
                if token.item != Item::Spacer {
                    layout.place(line, token, &mut spacers);
                }
            }
        }
        layout
    }

    fn place(&mut self, line: usize, token: Token, spacers: &mut usize) {
        if token.item == Item::Spacer {
            if line != HIDDEN {
                self.lines[line].push(Token {
                    spacer: *spacers,
                    ..token
                });
                *spacers += 1;
            }
            return;
        }
        if self.line_of(token.item).is_some() {
            return;
        }
        let hidden_title = token.item == Item::Title && line == HIDDEN;
        self.lines[if hidden_title { MIDDLE } else { line }].push(token);
    }

    pub fn line_of(&self, item: Item) -> Option<usize> {
        let holds = |line: &Vec<Token>| line.iter().any(|token| token.item == item);
        self.lines.iter().position(holds)
    }

    fn shows(&self, item: Item) -> bool {
        self.line_of(item) != Some(HIDDEN)
    }

    pub fn is_default(&self) -> bool {
        self.stored_lines() == Self::default().stored_lines()
    }

    fn stored_lines(&self) -> Value {
        let mut lines: Map<String, Value> = LINES
            .iter()
            .zip(&self.lines)
            .map(|(name, tokens)| {
                let tokens: Vec<_> = tokens.iter().map(|token| token.stored()).collect();
                ((*name).to_owned(), json!(tokens))
            })
            .collect();
        let keep: &[&str] = if self.keep {
            &["middle", "bottom"]
        } else {
            &[]
        };
        lines.insert("keep".into(), json!(keep));
        lines.into()
    }

    /// `storedSidebarRowLayout`: the default is kept as `{}`, so later defaults reach it.
    fn stored(&self) -> Value {
        if self.is_default() {
            json!({})
        } else {
            self.stored_lines()
        }
    }

    pub fn save(&self, cx: &mut App) {
        crate::settings::store::set_client(vec![(KEY.into(), self.stored())], cx);
    }

    pub fn find(&self, token: Token) -> Option<(usize, usize)> {
        self.lines.iter().enumerate().find_map(|(line, tokens)| {
            let at = tokens.iter().position(|held| held.same(token))?;
            Some((line, at))
        })
    }

    /// `moveSidebarRowToken`: a spacer moved to hidden goes away; the title cannot be hidden.
    pub fn moved(&self, token: Token, line: usize, at: usize) -> Self {
        let mut next = self.clone();
        let Some((from, index)) = self.find(token) else {
            return next;
        };
        if token.item == Item::Title && line == HIDDEN {
            return next;
        }
        let token = next.lines[from].remove(index);
        if token.item != Item::Spacer || line != HIDDEN {
            let at = at.min(next.lines[line].len());
            next.lines[line].insert(at, token);
        }
        next
    }

    pub fn with_form(&self, token: Token, form: Form) -> Self {
        let mut next = self.clone();
        if let Some((line, at)) = self.find(token) {
            next.lines[line][at].form = Some(form);
        }
        next
    }

    pub fn with_spacer(&self) -> Self {
        let mut next = self.clone();
        let taken = next.lines.iter().flatten();
        let last = taken.map(|token| token.spacer + 1).max().unwrap_or(0);
        next.lines[BOTTOM].push(Token {
            item: Item::Spacer,
            form: None,
            spacer: last,
        });
        // Numbered again by place, as a saved layout is.
        Self::resolve(&next.stored_lines())
    }

    /// The same places with the spacers numbered as they are once saved.
    pub fn renumbered(&self) -> Self {
        Self::resolve(&self.stored_lines())
    }

    fn title_line(&self) -> usize {
        self.line_of(Item::Title).unwrap_or(MIDDLE)
    }

    fn title_wraps(&self) -> bool {
        self.lines[..HIDDEN]
            .iter()
            .flatten()
            .any(|token| token.form == Some(Form::Wrap))
    }

    /// `resolveSidebarRowLines`: the lines of one row; an empty one folds away and its provider
    /// joins the title.
    fn folded(
        lines: [Vec<Token>; 3],
        title: usize,
        keep: [bool; 3],
        items: &Items,
    ) -> [Option<Vec<Token>>; 3] {
        let mut out = lines.map(Some);
        let mut agents = Vec::new();
        for line in [MIDDLE, BOTTOM] {
            let tokens = out[line].as_deref().unwrap_or_default();
            let kept = keep[line] && !tokens.is_empty();
            let filled = tokens.iter().any(|token| {
                !matches!(token.item, Item::Agents | Item::Spacer) && items.has(token.item)
            });
            if line != title && !kept && !filled {
                let tokens = out[line].take().unwrap_or_default();
                agents.extend(
                    tokens
                        .into_iter()
                        .filter(|token| token.item == Item::Agents),
                );
            }
        }
        if let Some(line) = &mut out[title] {
            line.extend(agents);
        }
        out
    }
}

/// A row's title, or the field that renames it.
pub struct Title {
    pub text: String,
    pub weight: FontWeight,
    pub color: Hsla,
    pub input: Option<Div>,
}

/// What one thread has for each item of its row.
pub struct Items {
    pub title: Title,
    pub project_icon: Option<AnyElement>,
    pub project_name: String,
    pub machine: (&'static str, String),
    pub branch: Option<String>,
    /// The folder of the thread's worktree.
    pub worktree: Option<String>,
    pub terminals: Option<AnyElement>,
    pub subagents: usize,
    pub pull_request: Option<AnyElement>,
    pub issues: Option<AnyElement>,
    pub provider: Option<AnyElement>,
    /// The status or, without one, the time; for a line that is not the status slot's.
    pub time: Option<AnyElement>,
}

impl Items {
    pub fn has(&self, item: Item) -> bool {
        match item {
            Item::ProjectIcon => self.project_icon.is_some(),
            Item::ProjectName => !self.project_name.is_empty(),
            Item::Branch => self.branch.is_some(),
            Item::Terminals => self.terminals.is_some(),
            Item::Subagents => self.subagents > 0,
            Item::PullRequest => self.pull_request.is_some(),
            Item::Issues => self.issues.is_some(),
            _ => true,
        }
    }

    /// The items of a line, side by side. `stretch` lets the title take the free room.
    fn draw(
        &mut self,
        tokens: &[Token],
        stretch: bool,
        wrap: bool,
        theme: &Theme,
    ) -> Vec<AnyElement> {
        let tokens = tokens.iter();
        tokens
            .filter_map(|token| self.item(*token, stretch, wrap, theme))
            .collect()
    }

    fn item(
        &mut self,
        token: Token,
        stretch: bool,
        wrap: bool,
        theme: &Theme,
    ) -> Option<AnyElement> {
        if !self.has(token.item) {
            return None;
        }
        let quiet = |text: String| {
            div()
                .min_w_0()
                .truncate()
                .text_xs()
                .text_color(theme.secondary_label)
                .child(text)
        };
        let named = |mark: Option<AnyElement>, text: String| {
            div()
                .flex()
                .min_w_0()
                .items_center()
                .gap(dp(6.))
                .children(mark)
                .child(quiet(text))
                .into_any_element()
        };
        let compact = token.form == Some(Form::Compact);
        Some(match token.item {
            Item::Title => {
                let title = &mut self.title;
                if let Some(input) = title.input.take() {
                    return Some(input.flex_1().min_w_0().into_any_element());
                }
                div()
                    .min_w(dp(48.))
                    .when(stretch, Styled::flex_1)
                    .text_sm()
                    .line_height(dp(20.))
                    .font_weight(title.weight)
                    .text_color(title.color)
                    .map(|line| {
                        if wrap {
                            line.line_clamp(2).text_ellipsis()
                        } else {
                            line.truncate()
                        }
                    })
                    .child(std::mem::take(&mut title.text))
                    .into_any_element()
            }
            Item::ProjectIcon => self.project_icon.take()?,
            Item::ProjectName => quiet(self.project_name.clone()).into_any_element(),
            Item::Environment => {
                let (glyph, label) = self.machine.clone();
                let mark = icon(glyph, dp(14.), theme.icon_muted);
                if compact {
                    div()
                        .id("machine")
                        .flex_none()
                        .child(mark)
                        .tip(label)
                        .into_any_element()
                } else {
                    named(Some(mark.into_any_element()), label)
                }
            }
            Item::Branch => {
                let branch = self.branch.clone()?;
                let worktree = self.worktree.as_ref().map(|path| {
                    div()
                        .id("worktree")
                        .flex_none()
                        .child(icon("folder-git-2", dp(14.), theme.icon_muted))
                        .tip(crate::tr!("Worktree: {path} ({branch})", path, branch))
                        .into_any_element()
                });
                match (compact, worktree) {
                    (true, Some(worktree)) => worktree,
                    (true, None) => div()
                        .id("branch")
                        .flex_none()
                        .child(icon("git-branch", dp(12.), theme.icon_muted))
                        .tip(branch)
                        .into_any_element(),
                    (false, worktree) => named(worktree, branch),
                }
            }
            Item::Terminals => self.terminals.take()?,
            Item::Subagents => div()
                .id("subagents")
                .flex()
                .flex_none()
                .items_center()
                .gap_1()
                .text_xs()
                .text_color(theme.secondary_label)
                .child(icon("bot", dp(14.), theme.icon_muted))
                .child(self.subagents.to_string())
                .tip(crate::tr!(
                    "{count} subagents running",
                    count = self.subagents
                ))
                .into_any_element(),
            Item::PullRequest => self.pull_request.take()?,
            Item::Issues => self.issues.take()?,
            Item::Agents => self.provider.take()?,
            Item::Time => div()
                .min_w_0()
                .truncate()
                .text_xs()
                .text_color(theme.secondary_label)
                .children(self.time.take())
                .into_any_element(),
            // An empty spacer still takes the line's gap, which would cut a long title short.
            Item::Spacer => div().flex_1().min_w_0().ml(dp(-6.)).into_any_element(),
        })
    }
}

/// The marks and the slot of a card's top line, which no layout moves.
pub struct Marks {
    pub draft: Option<AnyElement>,
    pub pin: Option<AnyElement>,
    pub pressure: Option<AnyElement>,
    /// The right end: the status or time, a drag's badge, or the controls under the pointer.
    pub slot: Div,
}

/// Where a card's status stands.
pub struct Slot {
    /// The top line ends with the time, so the slot holds it.
    pub time: bool,
    /// The slot holds the status, also while the time is hidden.
    pub status: bool,
}

pub fn slot(layout: &Layout) -> Slot {
    let time = layout.lines[TOP].last().map(|token| token.item) == Some(Item::Time);
    Slot {
        time,
        status: time || !layout.shows(Item::Time),
    }
}

/// The space over and under a card in the list.
pub fn pad() -> Pixels {
    dp(2.).round()
}

/// A card's height in whole pixels, such that its row (with [`pad`] and the pixel under it) is as
/// high as the web's: rounded one by one, the parts would shorten every row of a long list.
pub fn card_height(height: f32) -> Pixels {
    (dp(height) + dp(4.) + px(1.)).round() - px(1.) - pad() * 2.
}

/// The lines of a card on its surface (`variant="card"`).
pub fn card(surface: Div, mut items: Items, marks: Marks, layout: &Layout, theme: &Theme) -> Div {
    let title = layout.title_line();
    let wraps = layout.title_wraps();
    let grows = wraps && title != TOP && !layout.keep;
    let on_title_line = |line: &Vec<Token>| {
        let holds = |item: Item| line.iter().any(|token| token.item == item);
        holds(Item::Title) && holds(Item::Spacer)
    };
    let stretch = !layout.lines[..HIDDEN].iter().any(on_title_line);
    let mut lines: [Vec<Token>; 3] = [TOP, MIDDLE, BOTTOM].map(|line| layout.lines[line].clone());
    if slot(layout).time {
        lines[TOP].pop();
    }
    let [top, middle, bottom] =
        Layout::folded(lines, title, [false, layout.keep, layout.keep], &items);
    let top = top.unwrap_or_default();
    let reserves = wraps && !grows;
    let height = 36.
        + if middle.is_some() { 24. } else { 0. }
        + match (&bottom, title) {
            (None, _) => 0.,
            (_, BOTTOM) => 22.,
            _ => 18.,
        }
        + if reserves { 20. } else { 0. };
    // The marks follow a leading project icon.
    let lead = usize::from(top.first().map(|token| token.item) == Some(Item::ProjectIcon));
    let leading = items.draw(&top[..lead], stretch, wraps, theme);
    let rest = items.draw(&top[lead..], stretch, wraps, theme);
    let tall = |line: Div, holds_title: bool| {
        line.map(|line| match (holds_title && wraps, grows) {
            (false, _) => line.h(dp(20.)).items_center(),
            (true, true) => line.min_h(dp(20.)).items_start(),
            (true, false) => line.h(dp(40.)).items_start(),
        })
    };
    let middle = middle.map(|tokens| {
        let line = div()
            .mt_1()
            .flex()
            .flex_none()
            .min_w_0()
            .gap(dp(6.))
            .overflow_hidden();
        tall(line, title == MIDDLE).children(items.draw(&tokens, stretch, wraps, theme))
    });
    let bottom = bottom.map(|tokens| {
        let line = div()
            .mt(dp(2.))
            .flex()
            .flex_none()
            .min_w_0()
            .gap(dp(6.))
            .text_xs()
            .text_color(theme.secondary_label);
        let line = if title == BOTTOM {
            tall(line, true)
        } else {
            line.h(dp(16.)).items_center()
        };
        line.children(items.draw(&tokens, stretch, wraps, theme))
    });
    surface
        .flex()
        .flex_col()
        .map(|card| {
            if grows {
                card.min_h(dp(height))
            } else {
                card.h(card_height(height))
            }
        })
        .px(dp(10.))
        .py(dp(8.))
        .child(
            div()
                .flex()
                .flex_none()
                .min_w_0()
                .gap(dp(6.))
                .map(|line| {
                    if wraps && title == TOP {
                        line.h(dp(40.)).items_start()
                    } else {
                        line.h(dp(20.)).items_center()
                    }
                })
                .child(
                    div()
                        .flex()
                        .flex_1()
                        .min_w_0()
                        .items_center()
                        .gap(dp(6.))
                        .children(marks.draft)
                        .children(leading)
                        .children(marks.pin)
                        .children(marks.pressure)
                        .children(rest),
                )
                .child(marks.slot),
        )
        .children(middle)
        .children(bottom)
}

/// The lines of a row that sits under a heading and draws the title itself: what stays beside
/// the title, and the one line under it that holds the rest.
pub fn under_heading(
    items: &mut Items,
    layout: &Layout,
    outline: bool,
    theme: &Theme,
) -> (Vec<AnyElement>, Option<Div>) {
    let title = layout.title_line();
    // An outline row ends its second line with the pull request and the provider.
    let ends = |item: Item| outline && matches!(item, Item::PullRequest | Item::Agents);
    let kept = |line: &Vec<Token>| -> Vec<Token> {
        let tokens = line.iter().copied();
        let own = |item: Item| {
            matches!(
                item,
                Item::ProjectIcon | Item::ProjectName | Item::Title | Item::Time
            )
        };
        tokens
            .filter(|token| !own(token.item) && !ends(token.item))
            .collect()
    };
    let shown = &layout.lines[..HIDDEN];
    let mut merged: Vec<Token> = (shown.iter().enumerate())
        .filter(|(line, _)| *line != title)
        .flat_map(|(_, tokens)| kept(tokens))
        .collect();
    for item in [Item::PullRequest, Item::Agents] {
        let tokens = shown.iter().flatten().copied();
        merged.extend(tokens.filter(|token| ends(token.item) && token.item == item));
    }
    let merged = without_stray_spacers(&merged);
    let lines = [Vec::new(), kept(&shown[title]), merged];
    let keep = [false, false, layout.keep || outline];
    let [_, beside, under] = Layout::folded(lines, MIDDLE, keep, items);
    let beside = items.draw(&beside.unwrap_or_default(), true, false, theme);
    let under = under.map(|tokens| {
        div()
            .mt(dp(2.))
            .flex()
            .flex_none()
            .min_w_0()
            .items_center()
            .gap(dp(6.))
            .h(dp(16.))
            .text_xs()
            .text_color(theme.secondary_label)
            .children(items.draw(&tokens, true, false, theme))
    });
    (beside, under)
}

/// Lines joined into one keep a spacer only where it separates two items.
fn without_stray_spacers(tokens: &[Token]) -> Vec<Token> {
    let spacer = |token: &Token| token.item == Item::Spacer;
    (tokens.iter().enumerate())
        .filter(|(at, token)| {
            !spacer(token)
                || (*at > 0
                    && !spacer(&tokens[at - 1])
                    && tokens[at + 1..].iter().any(|next| !spacer(next)))
        })
        .map(|(_, token)| *token)
        .collect()
}

/// Whether a one-line row still shows the item at its end.
pub fn shows(layout: &Layout, item: Item) -> bool {
    layout.shows(item)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(layout: &Layout, line: usize) -> Vec<String> {
        layout.lines[line]
            .iter()
            .map(|token| token.stored())
            .collect()
    }

    #[test]
    fn a_saved_layout_keeps_every_item_once() {
        let saved = json!({
            "top": ["time", "spacer", "bogus", "title:wrap", "time"],
            "hidden": ["title", "spacer", "agents"],
            "keep": ["bottom"],
        });
        let layout = Layout::resolve(&saved);
        // Items it never mentions join their default lines.
        assert_eq!(
            names(&layout, TOP),
            ["time", "spacer", "title:wrap", "projectIcon", "projectName"]
        );
        assert_eq!(names(&layout, HIDDEN), ["agents", "branch:wide"]);
        assert!(layout.keep && !layout.is_default());
        assert_eq!(Layout::resolve(&layout.stored()), layout);
    }

    #[test]
    fn moves_follow_the_web() {
        let layout = Layout::default();
        assert_eq!(layout.stored(), json!({}));
        let title = layout.lines[MIDDLE][0];
        assert_eq!(layout.moved(title, HIDDEN, 0), layout);
        let spacer = layout.lines[TOP][2];
        let bare = layout.moved(spacer, HIDDEN, 0);
        assert_eq!(names(&bare, TOP), ["projectIcon", "projectName", "time"]);
        assert_eq!(names(&bare, HIDDEN), ["branch:wide"]);
        let first = layout.moved(title, TOP, 0);
        assert_eq!(first.find(title), Some((TOP, 0)));
        assert_eq!(first.moved(title, MIDDLE, 0), layout);
    }
}
