//! Pierre's code view (`CodeView` from `@pierre/diffs`, styled by `StyledDiffCodeView.tsx`): file
//! headers that stick to the top, hunk separators, and the lines, stacked or split, wrapped or
//! scrolled sideways, coloured by the app's syntax palette. One virtualized list: only rows near
//! the viewport are laid out.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use gpui_kit::base::input::HighlightStyleResolver;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Hsla, InteractiveElement, IntoElement, ParentElement, ScrollEvent,
    SharedString, StatefulInteractiveElement, Styled, StyledText, WeakEntity, Window, div, list,
    px, rgb,
};

use super::patch::{Change, FileDiff, Kind, Line, Row};
use super::{DiffPanel, Entry, Reveal};
use crate::highlight::{Palette, Syntax};
use crate::i18n::t;
use crate::prefs::{code_size, dp};
use crate::prefs::{mono_font, ui_font};
use crate::theme::Theme;
use crate::ui::{Tipped, icon};

/// One row of the code view: a patch row, or the boundary that loads the next files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
    Row(Row),
    Footer(usize),
}

/// `--diffs-font-size` / `--diffs-line-height` and the header and separator heights the web
/// gives the virtualizer.
const LINE_HEIGHT: f32 = 20.;
const HEADER_HEIGHT: f32 = 32.;
const SEPARATOR_HEIGHT: f32 = 24.;
/// `1ch` of the code font.
fn ch() -> gpui_kit::Pixels {
    px(crate::prefs::advance(f32::from(code_size()) * 0.6))
}

/// Highlight names per line of each side, line-relative (`side_text` ranges cut out of `parse`).
#[derive(Default)]
pub struct FileHighlight {
    old: Vec<Vec<LineNames>>,
    new: Vec<Vec<LineNames>>,
}

impl FileHighlight {
    pub fn compute(syntax: Syntax, diff: &FileDiff) -> Self {
        let side = |new_side: bool| {
            let (text, ranges) = diff.side_text(new_side);
            let names = crate::highlight::parse(syntax, &text);
            let mut cursor = 0;
            ranges
                .into_iter()
                .map(|hunk| {
                    hunk.into_iter()
                        .map(|range| {
                            let Some(range) = range else {
                                return Vec::new();
                            };
                            while cursor < names.len() && names[cursor].0.end <= range.start {
                                cursor += 1;
                            }
                            let mut line = Vec::new();
                            let mut index = cursor;
                            while index < names.len() && names[index].0.start < range.end {
                                let (span, name) = &names[index];
                                let start = span.start.max(range.start) - range.start;
                                let end = span.end.min(range.end) - range.start;
                                if start < end {
                                    line.push((start..end, *name));
                                }
                                index += 1;
                            }
                            line
                        })
                        .collect()
                })
                .collect()
        };
        Self {
            old: side(false),
            new: side(true),
        }
    }

    fn line(&self, new_side: bool, hunk: usize, line: usize) -> &[(Range<usize>, &'static str)] {
        let side = if new_side { &self.new } else { &self.old };
        side.get(hunk)
            .and_then(|hunk| hunk.get(line))
            .map_or(&[], Vec::as_slice)
    }
}

/// The diff surface's colours, sampled from the web's Pierre view (dark and light).
#[derive(Clone, Copy)]
pub struct Colors {
    bg: Hsla,
    fg: Hsla,
    number: Hsla,
    add_line: Hsla,
    add_number_bg: Hsla,
    add_base: Hsla,
    del_line: Hsla,
    del_number_bg: Hsla,
    del_base: Hsla,
    /// The deletion bar's dashes alternate with this.
    del_dash: Hsla,
    /// `--diffs-bg-addition-emphasis` / `--diffs-bg-deletion-emphasis`: the base at 20% (15%
    /// light).
    add_emphasis: Hsla,
    del_emphasis: Hsla,
    separator: Hsla,
    separator_fg: Hsla,
    buffer: Hsla,
    hover_edge: Hsla,
    icon_added: Hsla,
    icon_deleted: Hsla,
    icon_modified: Hsla,
}

fn hex(value: u32) -> Hsla {
    rgb(value).into()
}

impl Colors {
    pub fn of(theme: &Theme) -> Self {
        let mut colors = Self::red_green(theme);
        let boost = crate::prefs::contrast_boost() / 4.;
        if boost > 0. {
            // The tints' shares of the page grow by the boost (`--diffs-bg-addition-override`).
            let (line, number, words) = if theme.is_dark() {
                (0.3, 0.4, Some(0.2))
            } else {
                (0.5, 0.65, None)
            };
            let page = colors.bg;
            for (tint, share) in [
                (&mut colors.add_line, line),
                (&mut colors.del_line, line),
                (&mut colors.add_number_bg, number),
                (&mut colors.del_number_bg, number),
            ] {
                *tint = crate::theme::mix(*tint, page, (share + boost) / share);
            }
            if let Some(share) = words {
                colors.add_emphasis = colors.add_emphasis.alpha(share + boost);
                colors.del_emphasis = colors.del_emphasis.alpha(share + boost);
            }
        }
        if !crate::prefs::blue_orange() {
            return colors;
        }
        // `--diffs-addition-color-override`, mixed into the page as the diff mixes its own.
        let (add, del) = (addition_foreground(theme), deletion_foreground(theme));
        let (dash, words) = if theme.is_dark() {
            (0.2, 0.2)
        } else {
            (0.12, 0.15)
        };
        let over = |ink: Hsla, share| crate::theme::mix(ink, theme.background, share);
        Self {
            add_line: over(add, 0.08),
            add_number_bg: over(add, 0.08),
            add_base: add,
            del_line: over(del, 0.08),
            del_number_bg: over(del, 0.08),
            del_base: del,
            del_dash: over(del, dash),
            add_emphasis: add.opacity(words),
            del_emphasis: del.opacity(words),
            icon_added: add,
            icon_deleted: del,
            icon_modified: theme.muted_foreground,
            ..colors
        }
    }

    fn red_green(theme: &Theme) -> Self {
        let bg = theme.background;
        let fg = theme.foreground;
        if theme.is_dark() {
            Self {
                bg,
                fg,
                number: hex(0x9b_9b_9b),
                add_line: hex(0x02_11_0b),
                add_number_bg: hex(0x04_11_0b),
                add_base: hex(0x07_c4_80),
                del_line: hex(0x17_07_05),
                del_number_bg: hex(0x17_08_06),
                del_base: hex(0xff_2e_3f),
                del_dash: hex(0x33_15_12),
                add_emphasis: hex(0x07_c4_80).opacity(0.2),
                del_emphasis: hex(0xff_2e_3f).opacity(0.2),
                separator: hex(0x07_07_07),
                separator_fg: fg.opacity(0.5),
                buffer: fg.opacity(0.1),
                hover_edge: fg.opacity(0.24),
                icon_added: hex(0x00_d2_94),
                icon_deleted: hex(0xff_2e_3f),
                icon_modified: gpui_kit::rgba(0x50_a2_ff_a6).into(),
            }
        } else {
            Self {
                bg,
                fg,
                number: hex(0x55_55_55),
                add_line: hex(0xec_f9_f4),
                add_number_bg: hex(0xee_f9_f5),
                add_base: hex(0x18_a4_6c),
                del_line: hex(0xfe_f0_f0),
                del_number_bg: hex(0xfe_f1_f0),
                del_base: hex(0xd5_2c_36),
                del_dash: hex(0xfd_e6_e2),
                add_emphasis: hex(0x18_a4_6c).opacity(0.15),
                del_emphasis: hex(0xd5_2c_36).opacity(0.15),
                separator: hex(0xf5_f5_f6),
                separator_fg: hex(0x8a_8a_8c),
                buffer: fg.opacity(0.1),
                hover_edge: fg.opacity(0.24),
                icon_added: hex(0x00_7a_55),
                icon_deleted: hex(0xc1_00_07),
                icon_modified: hex(0x42_5c_b1),
            }
        }
    }
}

/// `text-diff-addition-foreground`: emerald-700 / emerald-400, or blue-600 / blue-400.
pub fn addition_foreground(theme: &Theme) -> Hsla {
    if crate::prefs::blue_orange() {
        return hex(if theme.is_dark() {
            0x51_a2_ff
        } else {
            0x15_5d_fc
        });
    }
    if theme.is_dark() {
        hex(0x00_d4_92)
    } else {
        hex(0x00_7a_55)
    }
}

/// `text-diff-deletion-foreground`: red-700 / red-400, or orange-600 / orange-400.
pub fn deletion_foreground(theme: &Theme) -> Hsla {
    if crate::prefs::blue_orange() {
        return hex(if theme.is_dark() {
            0xff_89_04
        } else {
            0xf5_49_00
        });
    }
    if theme.is_dark() {
        hex(0xff_64_67)
    } else {
        hex(0xc1_00_07)
    }
}

/// `formatCompactDiffCount`.
pub fn compact_count(value: usize) -> String {
    let decimal = |value: f64| {
        let text = format!("{value:.1}");
        text.strip_suffix(".0").map(str::to_owned).unwrap_or(text)
    };
    let value_f = value as f64;
    if value < 1000 {
        value.to_string()
    } else if value < 999_500 {
        let k = value_f / 1000.;
        if k < 10. {
            format!("{}k", decimal((value_f / 100.).round() / 10.))
        } else {
            format!("{}k", k.round())
        }
    } else {
        let m = value_f / 1_000_000.;
        if m < 10. {
            format!("{}m", decimal((value_f / 100_000.).round() / 10.))
        } else {
            format!("{}m", m.round())
        }
    }
}

/// What the list's rows read, rebuilt each render.
struct Snapshot {
    entries: Vec<Entry>,
    items: Vec<Item>,
    collapsed: Vec<bool>,
    colors: Colors,
    split: bool,
    wrap: bool,
    lazy: bool,
    expandable: bool,
    palette: Arc<Palette>,
    hovered: Option<usize>,
    scroll_x: HashMap<String, f32>,
    panel: WeakEntity<DiffPanel>,
    theme: Theme,
}

/// The number column's width: `2ch` of padding, the digits, and `1ch` after them.
fn number_width(diff: &FileDiff) -> f32 {
    let digits = diff.max_line_number().max(1).to_string().len() as f32;
    25.2 + f32::from(ch()) * digits
}

/// `text` with its tabs as `TAB`, and where a byte of it went.
fn expand_tabs(text: &str) -> (SharedString, impl Fn(usize) -> usize + '_) {
    const TAB: &str = "  ";
    let tabs = text
        .match_indices('\t')
        .map(|(at, _)| at)
        .collect::<Vec<_>>();
    let shown = if tabs.is_empty() {
        SharedString::from(text.to_owned())
    } else {
        text.replace('\t', TAB).into()
    };
    (shown, move |at| {
        at + tabs.partition_point(|tab| *tab < at) * (TAB.len() - 1)
    })
}

/// A line's syntax runs with its changed words' background (`--diffs-bg-*-emphasis`) laid over.
pub(crate) fn highlighted(
    text: &str,
    names: &[(Range<usize>, &'static str)],
    emphasis: &[Range<usize>],
    emphasis_bg: Hsla,
    palette: &dyn HighlightStyleResolver,
) -> StyledText {
    let (shown, place) = expand_tabs(text);
    let mut points: Vec<usize> = names
        .iter()
        .flat_map(|(range, _)| [range.start, range.end])
        .chain(emphasis.iter().flat_map(|range| [range.start, range.end]))
        .filter(|point| *point <= text.len() && text.is_char_boundary(*point))
        .collect();
    points.sort_unstable();
    points.dedup();
    let mut runs = Vec::new();
    for pair in points.windows(2) {
        let (start, end) = (pair[0], pair[1]);
        let mut style = names
            .iter()
            .find(|(range, _)| range.start <= start && end <= range.end)
            .and_then(|(_, name)| palette.style(name))
            .unwrap_or_default();
        if emphasis
            .iter()
            .any(|range| range.start <= start && end <= range.end)
        {
            style.background_color = Some(emphasis_bg);
        }
        if style != gpui_kit::HighlightStyle::default() {
            runs.push((place(start)..place(end), style));
        }
    }
    StyledText::new(shown).with_highlights(runs)
}

/// One line's highlight names, line-relative.
pub type LineNames = Vec<(Range<usize>, &'static str)>;

/// Highlights a whole file version and cuts the names per line (revealed context).
pub fn line_names(syntax: Syntax, lines: &[String]) -> Vec<LineNames> {
    let mut text = String::new();
    let mut ranges = Vec::with_capacity(lines.len());
    for line in lines {
        let start = text.len();
        text.push_str(line);
        ranges.push(start..text.len());
        text.push('\n');
    }
    let names = crate::highlight::parse(syntax, &text);
    let mut cursor = 0;
    ranges
        .into_iter()
        .map(|range| {
            while cursor < names.len() && names[cursor].0.end <= range.start {
                cursor += 1;
            }
            let mut line = Vec::new();
            let mut index = cursor;
            while index < names.len() && names[index].0.start < range.end {
                let (span, name) = &names[index];
                let start = span.start.max(range.start) - range.start;
                let end = span.end.min(range.end) - range.start;
                if start < end {
                    line.push((start..end, *name));
                }
                index += 1;
            }
            line
        })
        .collect()
}

/// A cell's kind, text, number, highlight names and changed words.
type CellParts<'a> = (
    Kind,
    SharedString,
    Option<u32>,
    &'a [(Range<usize>, &'static str)],
    &'a [Range<usize>],
);

/// What one side of a code row shows.
enum Cell<'a> {
    Empty,
    Patch {
        hunk: usize,
        index: usize,
        line: &'a Line,
    },
    /// A revealed unchanged line, by its old and new numbers.
    Context {
        old: u32,
        new: u32,
    },
}

/// The change icon (`data-change-icon`).
fn change_icon(change: Change, colors: &Colors) -> AnyElement {
    let (name, color) = match change {
        Change::Added => ("pierre-diffs-symbol-added", colors.icon_added),
        Change::Deleted => ("pierre-diffs-symbol-deleted", colors.icon_deleted),
        Change::Renamed => ("pierre-diffs-symbol-moved", colors.icon_modified),
        Change::Modified => ("pierre-diffs-symbol-modified", colors.icon_modified),
    };
    icon(name, dp(16.), color).into_any_element()
}

impl Snapshot {
    fn patch_line(&self, file: usize, hunk: usize, index: Option<usize>) -> Option<&Line> {
        let diff = self.entries.get(file)?.diff.as_ref()?;
        diff.hunks.get(hunk)?.lines.get(index?)
    }

    fn header(&self, file: usize, sticky: bool) -> AnyElement {
        let Some(entry) = self.entries.get(file) else {
            return div().into_any_element();
        };
        let colors = self.colors;
        let theme = &self.theme;
        let collapsed = self.collapsed.get(file).copied().unwrap_or(true);
        let hovered = self.hovered == Some(file);
        let panel = self.panel.clone();
        let (additions, deletions) = entry
            .diff
            .as_ref()
            .map_or((0, 0), |diff| (diff.additions, diff.deletions));
        // A lazy preview's counts (`DiffStatLabel`): both, in fixed 4ch cells.
        let metadata: AnyElement = match (self.lazy, entry.stat) {
            (true, Some((add, del))) => div()
                .flex()
                .flex_none()
                .gap_2()
                .font_family(mono_font())
                .text_size(dp(12.))
                .child(
                    div()
                        .w(dp(28.8))
                        .text_right()
                        .text_color(addition_foreground(theme))
                        .child(format!("+{}", compact_count(add))),
                )
                .child(
                    div()
                        .w(dp(28.8))
                        .text_right()
                        .text_color(deletion_foreground(theme))
                        .child(format!("-{}", compact_count(del))),
                )
                .into_any_element(),
            (true, None) => div().into_any_element(),
            (false, _) => div()
                .flex()
                .flex_none()
                .gap(dp(6.6))
                .font_family(mono_font())
                .text_size(dp(11.))
                .when(deletions > 0, |row| {
                    row.child(
                        div()
                            .text_color(colors.del_base)
                            .child(format!("-{deletions}")),
                    )
                })
                .when(additions > 0, |row| {
                    row.child(
                        div()
                            .text_color(colors.add_base)
                            .child(format!("+{additions}")),
                    )
                })
                .into_any_element(),
        };
        let path = entry.path.clone();
        let status: Option<AnyElement> = (entry.error || entry.truncated).then(|| {
            let error = entry.error;
            let panel = panel.clone();
            let path = path.clone();
            div()
                .id(("file-status", file))
                .flex()
                .items_center()
                .justify_center()
                .size(dp(20.))
                .rounded(dp(4.))
                .cursor_pointer()
                .hover(|style| style.bg(theme.accent))
                .child(icon(
                    if error { "rotate-cw" } else { "info" },
                    dp(12.),
                    theme.muted_foreground,
                ))
                .tip(if error {
                    t("Retry loading diff")
                } else {
                    t("This file is too large to show in full. Counts include all changes.")
                })
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    if error {
                        let path = path.clone();
                        let _ = panel.update(cx, |panel, cx| panel.request_paths(&[path], cx));
                    }
                })
                .into_any_element()
        });
        let copy_path = path.clone();
        let copy = div()
            .id(("copy-path", file))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(dp(20.))
            .rounded(dp(4.))
            .cursor_pointer()
            .when(!hovered, Styled::invisible)
            .hover(|style| style.bg(theme.accent))
            .child(icon("copy", dp(12.), theme.muted_foreground))
            .tip(t("Copy path"))
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(copy_path.clone()));
            });
        let title = div()
            .flex()
            .min_w_0()
            .items_center()
            .gap_2()
            .when_some(entry.prev_path.clone(), |row, prev| {
                row.child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis_start()
                        .opacity(0.7)
                        .line_height(dp(16.))
                        .child(prev),
                )
                .child(icon("pierre-diffs-arrow-right-short", dp(16.), colors.fg))
            })
            .child(
                // `[data-title] { direction: rtl }`: a long path keeps its file name.
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis_start()
                    .line_height(dp(16.))
                    .child(entry.path.clone()),
            );
        let toggle_panel = panel.clone();
        let hover_panel = panel.clone();
        // The header's own hover: a 3px inset edge (`[data-diffs-header]:hover`).
        let group: SharedString = format!("diff-header-{file}-{sticky}").into();
        div()
            .id(("file-header", file))
            .group(group.clone())
            .relative()
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .h(px(HEADER_HEIGHT))
            .pl_2()
            .pr_3()
            .bg(colors.bg)
            .font_family(ui_font())
            .text_size(dp(12.))
            .text_color(colors.fg)
            .cursor_pointer()
            .when(sticky, InteractiveElement::occlude)
            .on_hover(move |hovering, _, cx| {
                if *hovering {
                    let _ = hover_panel.update(cx, |panel, cx| {
                        if panel.hovered_file != Some(file) {
                            panel.hovered_file = Some(file);
                            cx.notify();
                        }
                    });
                }
            })
            .on_click(move |_, _, cx| {
                let _ = toggle_panel.update(cx, |panel, cx| panel.toggle_file(file, cx));
            })
            .child(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left_0()
                    .w(dp(3.))
                    .invisible()
                    .group_hover(group.clone(), Styled::visible)
                    .bg(colors.hover_edge),
            )
            .child(
                div()
                    .flex()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .id(("file-toggle", file))
                            .flex()
                            .flex_none()
                            .items_center()
                            .justify_center()
                            .size(dp(20.))
                            .ml(dp(-2.))
                            .rounded(dp(4.))
                            .hover(|style| style.bg(theme.accent))
                            .child(icon(
                                if collapsed {
                                    "chevron-right"
                                } else {
                                    "chevron-down"
                                },
                                dp(16.),
                                theme.muted_foreground.opacity(0.8),
                            ))
                            .tip(if collapsed {
                                t("Expand diff")
                            } else {
                                t("Collapse diff")
                            })
                            .on_click({
                                let panel = panel.clone();
                                move |_, _, cx| {
                                    cx.stop_propagation();
                                    let _ =
                                        panel.update(cx, |panel, cx| panel.toggle_file(file, cx));
                                }
                            }),
                    )
                    .child(change_icon(entry.change, &colors))
                    .child(title)
                    .child(copy)
                    .children(status),
            )
            .child(metadata)
            .into_any_element()
    }

    /// A hunk separator (`createSeparator`): the hidden count, and in Git scopes the buttons that
    /// reveal it, one or (over 100 lines between hunks) two stacked.
    fn separator(&self, file: usize, gap: usize, hidden: Option<u32>) -> AnyElement {
        let colors = self.colors;
        let theme = &self.theme;
        let text: SharedString = match hidden {
            Some(1) => "1 unmodified line".into(),
            Some(count) => format!("{count} unmodified lines").into(),
            None => "More unchanged context may be available".into(),
        };
        let Some(diff) = self.entries.get(file).and_then(|entry| entry.diff.clone()) else {
            return div().into_any_element();
        };
        let last = gap == diff.hunks.len();
        let first = gap == 0;
        let chunked = hidden.is_none_or(|hidden| hidden > super::EXPANSION_LINES);
        let mut buttons: Vec<(Reveal, bool)> = Vec::new();
        if self.expandable {
            if !chunked {
                buttons.push(match (first, last) {
                    (false, false) => (Reveal::Both, false),
                    (true, _) => (Reveal::Bottom, true),
                    (false, true) => (Reveal::Top, false),
                });
            } else {
                if !first {
                    buttons.push((Reveal::Top, false));
                }
                if !last {
                    buttons.push((Reveal::Bottom, true));
                }
            }
        }
        let hover_bg = colors.fg.opacity(0.08);
        let fg = colors.fg;
        let multi = buttons.len() > 1;
        let button_count = buttons.len();
        let column = div()
            .flex()
            .flex_col()
            .flex_none()
            .w(dp(32.))
            .h_full()
            .mr(dp(2.))
            .gap(dp(if multi { 2. } else { 0. }))
            .children(
                buttons
                    .into_iter()
                    .enumerate()
                    .map(|(index, (reveal, flipped))| {
                        let panel = self.panel.clone();
                        let glyph = match reveal {
                            Reveal::Both => "pierre-diffs-expand-all",
                            _ => "pierre-diffs-expand",
                        };
                        let (top_round, bottom_round) = match (multi, index) {
                            (false, _) => (true, true),
                            (true, 0) => (true, false),
                            _ => (false, true),
                        };
                        div()
                            .id(("reveal", file * 1000 + gap * 4 + index))
                            .flex()
                            .flex_1()
                            .items_center()
                            .justify_center()
                            .bg(colors.separator)
                            .when(top_round, |button| button.rounded_tl(dp(6.)))
                            .when(bottom_round, |button| button.rounded_bl(dp(6.)))
                            .text_color(colors.separator_fg)
                            .cursor_pointer()
                            .hover(move |style| style.bg(hover_bg).text_color(fg))
                            .child(
                                gpui_kit::svg()
                                    .path(SharedString::from(format!("icons/{glyph}.svg")))
                                    .size(dp(if multi { 10. } else { 16. }))
                                    .flex_none()
                                    .text_color(colors.separator_fg)
                                    .when(flipped, |icon| {
                                        icon.with_transformation(gpui_kit::Transformation::scale(
                                            gpui_kit::size(1., -1.),
                                        ))
                                    }),
                            )
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                let _ = panel.update(cx, |panel, cx| {
                                    panel.reveal_lines(file, gap, reveal, cx);
                                });
                            })
                    }),
            );
        let expandable = button_count > 0;
        let content_panel = self.panel.clone();
        let content = div()
            .id(("separator", file * 1000 + gap))
            .flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .items_center()
            .px_2()
            .bg(colors.separator)
            .map(|content| {
                if expandable {
                    content.rounded_r(dp(6.))
                } else {
                    content.rounded(dp(6.))
                }
            })
            .font_family(ui_font())
            .text_size(dp(11.))
            .text_color(colors.separator_fg)
            .when(expandable, |content| {
                content
                    .cursor_pointer()
                    .hover(move |style| style.bg(hover_bg).text_color(fg))
                    .on_click(move |_, _, cx| {
                        let _ = content_panel.update(cx, |panel, cx| {
                            panel.reveal_lines(file, gap, Reveal::Both, cx);
                        });
                    })
            })
            .child(div().truncate().child(text));
        let _ = theme;
        let left = div()
            .flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .px_2()
            .when(expandable, |side| side.child(column))
            .child(content);
        let row = div().flex().w_full().h(px(SEPARATOR_HEIGHT)).bg(colors.bg);
        let split_file = matches!(diff.change, Change::Modified | Change::Renamed);
        if self.split && split_file {
            // The additions column repeats the separator's band without its controls.
            row.child(left)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .pr_2()
                        .child(div().size_full().rounded_r(dp(6.)).bg(colors.separator)),
                )
                .into_any_element()
        } else {
            row.child(left).into_any_element()
        }
    }

    /// One side of a code row: the number cell with its change bar, then the code.
    fn cell(
        &self,
        entry: &Entry,
        diff: &FileDiff,
        cell: Cell<'_>,
        new_side: bool,
        unified: bool,
    ) -> AnyElement {
        let colors = self.colors;
        let number_w = number_width(diff);
        let (kind, text, number, names, emphasis): CellParts<'_> = match cell {
            Cell::Empty => {
                // A split row's empty side (`--diffs-bg-buffer`).
                return div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .self_stretch()
                    .child(div().flex_none().w(px(number_w)).bg(colors.bg))
                    .child(div().flex_1().min_w_0().self_stretch().bg(colors.buffer))
                    .into_any_element();
            }
            Cell::Patch { hunk, index, line } => {
                let Line {
                    kind,
                    text,
                    old,
                    new,
                    emphasis,
                } = line;
                let number = match kind {
                    Kind::Deletion => *old,
                    Kind::Addition => *new,
                    Kind::Context if unified || new_side => *new,
                    Kind::Context => *old,
                };
                let names = match &entry.highlight {
                    Some(highlight) => {
                        let side = !matches!(kind, Kind::Deletion) && (unified || new_side);
                        highlight.line(side, hunk, index)
                    }
                    None => &[],
                };
                (
                    *kind,
                    text.clone().into(),
                    number,
                    names,
                    emphasis.as_slice(),
                )
            }
            Cell::Context { old, new } => {
                let text = entry
                    .contents
                    .as_ref()
                    .and_then(|contents| contents.new.get(new as usize - 1))
                    .cloned()
                    .unwrap_or_default();
                let names = entry
                    .contents_highlight
                    .as_ref()
                    .and_then(|lines| lines.get(new as usize - 1))
                    .map_or(&[][..], Vec::as_slice);
                let number = if unified || new_side { new } else { old };
                (Kind::Context, text.into(), Some(number), names, &[][..])
            }
        };
        let (line_bg, number_bg, number_fg, emphasis_bg) = match kind {
            Kind::Addition => (
                colors.add_line,
                colors.add_number_bg,
                colors.add_base,
                colors.add_emphasis,
            ),
            Kind::Deletion => (
                colors.del_line,
                colors.del_number_bg,
                colors.del_base,
                colors.del_emphasis,
            ),
            Kind::Context => (colors.bg, colors.bg, colors.number, colors.bg),
        };
        let content = highlighted(&text, names, emphasis, emphasis_bg, self.palette.as_ref());
        let offset = if self.wrap {
            0.
        } else {
            self.scroll_x.get(&entry.key).copied().unwrap_or(0.)
        };
        let bar: Option<AnyElement> = match kind {
            Kind::Addition => Some(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left_0()
                    .w(dp(4.))
                    .bg(colors.add_base)
                    .into_any_element(),
            ),
            Kind::Deletion => Some(dashed_bar(colors.del_base, colors.del_dash)),
            Kind::Context => None,
        };
        div()
            .flex()
            .flex_1()
            .min_w_0()
            .child(
                div()
                    .relative()
                    .flex_none()
                    .w(px(number_w))
                    .bg(number_bg)
                    .pr(ch())
                    .text_right()
                    .text_color(number_fg)
                    .children(bar)
                    .child(number.map(|n| n.to_string()).unwrap_or_default()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .bg(line_bg)
                    .pl(ch())
                    .pr(ch())
                    .text_color(colors.fg)
                    .when(!self.wrap, |cell| {
                        cell.overflow_hidden().whitespace_nowrap()
                    })
                    .child(
                        div()
                            .when(!self.wrap, |text| text.ml(px(-offset)).whitespace_nowrap())
                            .child(content),
                    ),
            )
            .into_any_element()
    }

    fn line_row(&self, file: usize, id: usize, cells: (Cell<'_>, Option<Cell<'_>>)) -> AnyElement {
        let Some(entry) = self.entries.get(file) else {
            return div().into_any_element();
        };
        let Some(diff) = entry.diff.clone() else {
            return div().into_any_element();
        };
        let key = entry.key.clone();
        let panel = self.panel.clone();
        let wrap = self.wrap;
        let widest = diff.widest_line() as f32 * f32::from(ch());
        let row = div()
            .id(("line", id))
            .flex()
            .w_full()
            .min_h(px(LINE_HEIGHT))
            .font_family(mono_font())
            .text_size(code_size())
            .line_height(px(LINE_HEIGHT))
            .when(!wrap, |row| {
                row.on_scroll(move |event: &ScrollEvent, window, cx| {
                    let delta = event.delta.pixel_delta(window.line_height());
                    let dx = if event.modifiers.shift && delta.x == px(0.) {
                        delta.y
                    } else {
                        delta.x
                    };
                    if dx == px(0.) {
                        return;
                    }
                    cx.stop_propagation();
                    let key = key.clone();
                    let _ = panel.update(cx, |panel, cx| {
                        let current = panel.scroll_x.get(&key).copied().unwrap_or(0.);
                        let next = (current - f32::from(dx)).clamp(0., widest);
                        if (next - current).abs() > 0.1 {
                            panel.scroll_x.insert(key, next);
                            cx.notify();
                        }
                    });
                })
            });
        let row = match cells {
            (left, Some(right)) => row
                .child(self.cell(entry, &diff, left, false, false))
                .child(self.cell(entry, &diff, right, true, false)),
            (only, None) => row.child(self.cell(entry, &diff, only, true, true)),
        };
        let hover_panel = self.panel.clone();
        row.on_hover(move |hovering, _, cx| {
            if *hovering {
                let _ = hover_panel.update(cx, |panel, cx| {
                    if panel.hovered_file != Some(file) {
                        panel.hovered_file = Some(file);
                        cx.notify();
                    }
                });
            }
        })
        .into_any_element()
    }

    fn footer(&self, count: usize) -> AnyElement {
        let panel = self.panel.clone();
        let theme = &self.theme;
        div()
            .flex()
            .flex_col()
            .w_full()
            .children((0..count.min(4)).map(|_| {
                div()
                    .border_b_1()
                    .border_color(theme.border.opacity(0.4))
                    .child(header_skeleton(160., theme))
            }))
            // Showing the boundary asks for the next batch (`DiffFileLoadingBoundary`).
            .child(
                gpui_kit::canvas(
                    move |_, _, cx| {
                        let panel = panel.clone();
                        cx.defer(move |cx| {
                            let _ = panel.update(cx, DiffPanel::load_next_files);
                        });
                    },
                    |_, _, _, _| {},
                )
                .size_0(),
            )
            .into_any_element()
    }

    fn item(&self, index: usize) -> AnyElement {
        match self.items.get(index) {
            Some(Item::Row(Row::Header { file })) => {
                // A pending file opened by hand loads once it's near (`needsLoad`).
                let entry = &self.entries[*file];
                let collapsed_by_hand = self.collapsed.get(*file).copied().unwrap_or(true);
                if entry.pending() && !entry.requested && !collapsed_by_hand {
                    let panel = self.panel.clone();
                    let path = entry.path.clone();
                    return div()
                        .child(self.header(*file, false))
                        .child(
                            gpui_kit::canvas(
                                move |_, _, cx| {
                                    let panel = panel.clone();
                                    let path = path.clone();
                                    cx.defer(move |cx| {
                                        let _ = panel.update(cx, |panel, cx| {
                                            panel.request_paths(&[path], cx);
                                        });
                                    });
                                },
                                |_, _, _, _| {},
                            )
                            .size_0(),
                        )
                        .into_any_element();
                }
                self.header(*file, false)
            }
            Some(Item::Row(Row::Separator { file, hunk, hidden })) => {
                self.separator(*file, *hunk, *hidden)
            }
            Some(Item::Row(Row::Line { file, hunk, line })) => {
                let Some(patch_line) = self.patch_line(*file, *hunk, Some(*line)) else {
                    return div().into_any_element();
                };
                self.line_row(
                    *file,
                    index,
                    (
                        Cell::Patch {
                            hunk: *hunk,
                            index: *line,
                            line: patch_line,
                        },
                        None,
                    ),
                )
            }
            Some(Item::Row(Row::Pair {
                file,
                hunk,
                left,
                right,
            })) => {
                let side =
                    |index: Option<usize>| match (index, self.patch_line(*file, *hunk, index)) {
                        (Some(index), Some(line)) => Cell::Patch {
                            hunk: *hunk,
                            index,
                            line,
                        },
                        _ => Cell::Empty,
                    };
                self.line_row(*file, index, (side(*left), Some(side(*right))))
            }
            Some(Item::Row(Row::Context { file, old, new })) => {
                let split = self.split
                    && self
                        .entries
                        .get(*file)
                        .and_then(|e| e.diff.as_ref())
                        .is_some_and(|diff| {
                            matches!(diff.change, Change::Modified | Change::Renamed)
                        });
                let cell = || Cell::Context {
                    old: *old,
                    new: *new,
                };
                self.line_row(*file, index, (cell(), split.then(cell)))
            }
            Some(Item::Row(Row::Gap { .. })) => div().w_full().h(dp(8.)).into_any_element(),
            Some(Item::Footer(count)) => self.footer(*count),
            None => div().into_any_element(),
        }
    }
}

/// Pierre's deletion bar: 1px dashes of the deletion colour over the line's tint.
fn dashed_bar(base: Hsla, dash: Hsla) -> AnyElement {
    gpui_kit::canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let mut y = bounds.origin.y;
            let bottom = bounds.origin.y + bounds.size.height;
            let mut on = true;
            while y < bottom {
                let height = px(1.).min(bottom - y);
                window.paint_quad(gpui_kit::fill(
                    gpui_kit::Bounds {
                        origin: gpui_kit::point(bounds.origin.x, y),
                        size: gpui_kit::size(dp(4.), height),
                    },
                    if on { base } else { dash },
                ));
                on = !on;
                y += px(1.);
            }
        },
    )
    .absolute()
    .top_0()
    .bottom_0()
    .left_0()
    .w(dp(4.))
    .into_any_element()
}

/// `DiffFileHeaderSkeleton`.
fn header_skeleton(title_width: f32, theme: &Theme) -> AnyElement {
    let bone = theme
        .foreground
        .opacity(if theme.is_dark() { 0.08 } else { 0.06 });
    div()
        .flex()
        .items_center()
        .gap_2()
        .h(dp(32.))
        .pl_2()
        .pr_3()
        .child(
            div()
                .flex()
                .size(dp(20.))
                .items_center()
                .justify_center()
                .child(div().size(dp(10.)).rounded(dp(4.)).bg(bone)),
        )
        .child(div().size(dp(20.)).rounded(dp(6.)).bg(bone))
        .child(div().h(dp(12.)).w(px(title_width)).rounded_full().bg(bone))
        .child(
            div()
                .ml_auto()
                .flex()
                .gap_2()
                .child(div().h(dp(12.)).w(dp(20.)).rounded_full().bg(bone))
                .child(div().h(dp(12.)).w(dp(20.)).rounded_full().bg(bone)),
        )
        .into_any_element()
}

/// `DiffPanelLoadingState`.
pub fn loading_state(label: &'static str, theme: &Theme) -> AnyElement {
    let bone = theme
        .foreground
        .opacity(if theme.is_dark() { 0.08 } else { 0.06 });
    let line = |width: f32| {
        div()
            .flex()
            .items_center()
            .gap_3()
            .child(div().h(dp(10.)).w(dp(20.)).rounded_full().bg(bone))
            .child(
                div()
                    .h(dp(10.))
                    .w(gpui_kit::relative(width))
                    .rounded_full()
                    .bg(bone),
            )
    };
    div()
        .id("diff-loading")
        .flex_1()
        .min_h_0()
        .overflow_hidden()
        .bg(theme.background)
        .child(header_skeleton(200., theme))
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .h(dp(24.))
                .pl_2()
                .pr_3()
                .child(div().h(px(1.)).flex_1().bg(theme.border.opacity(0.4)))
                .child(div().h(dp(10.)).w(dp(96.)).rounded_full().bg(bone))
                .child(div().h(px(1.)).flex_1().bg(theme.border.opacity(0.4))),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .px_3()
                .py_2()
                .child(line(0.66))
                .child(line(0.8))
                .child(line(0.6)),
        )
        .child(header_skeleton(160., theme))
        .child(header_skeleton(240., theme))
        .tip(label)
        .into_any_element()
}

/// The code view: the list of rows, the sticky header of the file at the top, and its scrollbar.
pub fn code_view(
    panel: &mut DiffPanel,
    shown: &[Entry],
    theme: &Theme,
    _window: &mut Window,
    cx: &mut Context<DiffPanel>,
) -> AnyElement {
    let scope = panel.fold_scope(cx);
    let default = panel.files_collapsed_default(cx);
    let collapsed: Vec<bool> = shown
        .iter()
        .map(|entry| panel.collapsed(entry, &scope, default))
        .collect();
    let snapshot = Arc::new(Snapshot {
        entries: shown.to_vec(),
        items: panel.rows.clone(),
        collapsed,
        colors: Colors::of(theme),
        split: panel.split(cx),
        wrap: panel.word_wrap(cx),
        lazy: panel.is_lazy(),
        expandable: panel.expandable(),
        palette: crate::highlight::palette(),
        hovered: panel.hovered_file,
        scroll_x: panel.scroll_x.clone(),
        panel: cx.entity().downgrade(),
        theme: theme.clone(),
    });
    let rows = snapshot.clone();
    let state = panel.list.clone();
    // The file whose body crosses the top gets its header pinned there, pushed up by the next.
    let top = state.logical_scroll_top();
    let sticky = match snapshot.items.get(top.item_ix) {
        Some(Item::Row(Row::Header { .. })) if top.offset_in_item <= px(0.) => None,
        Some(Item::Row(row)) => Some(row.file()),
        _ => None,
    };
    let sticky_offset = sticky.map_or(px(0.), |file| {
        let next = snapshot.items[top.item_ix + 1..]
            .iter()
            .position(|item| !matches!(item, Item::Row(row) if row.file() == file))
            .map(|offset| top.item_ix + 1 + offset);
        next.and_then(|next| {
            let viewport = state.viewport_bounds();
            let bounds = state.bounds_for_item(next)?;
            let gap = bounds.top() - viewport.top();
            Some((gap - px(HEADER_HEIGHT)).min(px(0.)))
        })
        .unwrap_or(px(0.))
    });
    let leave_panel = cx.entity().downgrade();
    div()
        .id("diff-code")
        .group("diff-code")
        .relative()
        .flex_1()
        .min_w_0()
        .h_full()
        .overflow_hidden()
        .on_hover(move |hovering, _, cx| {
            if !*hovering {
                let _ = leave_panel.update(cx, |panel, cx| {
                    if panel.hovered_file.take().is_some() {
                        cx.notify();
                    }
                });
            }
        })
        .child(list(state.clone(), move |index, _, _| rows.item(index)).size_full())
        .children(sticky.map(|file| {
            div()
                .absolute()
                .top(sticky_offset)
                .left_0()
                .right_0()
                .child(snapshot.header(file, true))
        }))
        .child(list_scrollbar(&state, theme))
        .into_any_element()
}

/// The web's overlay scrollbar for the list (see [`crate::ui::scrollbar`]).
fn list_scrollbar(state: &gpui_kit::ListState, theme: &Theme) -> AnyElement {
    let thumb: Hsla = if theme.is_dark() {
        gpui_kit::white().opacity(0.36)
    } else {
        rgb(0xd9_d9_d9).into()
    };
    let state = state.clone();
    div()
        .absolute()
        .top(dp(4.))
        .bottom(dp(4.))
        .right(px(1.))
        .w(dp(6.))
        .opacity(0.)
        .group_hover("diff-code", |style| style.opacity(1.))
        .child(
            gpui_kit::canvas(
                |_, _, _| (),
                move |bounds, (), window, _| {
                    let viewport = state.viewport_bounds().size.height;
                    let max = state.max_offset_for_scrollbar().y;
                    if max <= px(0.) || viewport <= px(0.) {
                        return;
                    }
                    let track = bounds.size.height;
                    let length = (track * (viewport / (viewport + max)))
                        .max(dp(24.))
                        .min(track);
                    let scrolled = (-state.scroll_px_offset_for_scrollbar().y).clamp(px(0.), max);
                    let top = (track - length) * (scrolled / max);
                    window.paint_quad(
                        gpui_kit::fill(
                            gpui_kit::Bounds {
                                origin: gpui_kit::point(bounds.origin.x, bounds.origin.y + top),
                                size: gpui_kit::size(bounds.size.width, length),
                            },
                            thumb,
                        )
                        .corner_radii(dp(3.)),
                    );
                },
            )
            .size_full(),
        )
        .into_any_element()
}
