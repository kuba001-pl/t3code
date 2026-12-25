//! What is under an opened work entry (`V2ItemInspector.tsx`, `CommandOutputPanel.tsx`,
//! `FileReadResult.tsx`, `FileSearchResults.tsx`).

use std::ops::Range;

use gpui_kit::base::input::HighlightStyleResolver as _;
use gpui_kit::base::{RangeHighlight, RenderedText, TextView, TextViewState, TextViewStyle};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Div, ElementId, FontWeight, HighlightStyle, Hsla, InteractiveElement,
    IntoElement, ParentElement, Pixels, ScrollHandle, SharedString, StatefulInteractiveElement,
    StyleRefinement, Styled, StyledText, Window, div, px,
};
use regex::{Regex, RegexBuilder};
use serde_json::{Value, json};
use t3_client::t3_protocol::thread::{ProjectedTurnItem, TurnItem, TurnItemBody};

use super::ansi::{self, Span};
use super::body::{self, Arguments, Changes, Excerpt};
use super::detail::Fetched;
use super::row::{Place, bare_code, chained, fetched_item, ring};
use super::{Action, action, answers, fields, kind, text, trimmed};
use crate::diff::OpenToolDiff;
use crate::highlight;
use crate::i18n::t;
use crate::pictures::{self, Source};
use crate::prefs::mono_font;
use crate::prefs::{code_size, dp};
use crate::settings::widgets::outline_button;
use crate::theme::Theme;
use crate::timeline::display_path;
use crate::ui::icon;

/// `--font-size-code` with `leading-relaxed`.
pub(super) fn line_height() -> Pixels {
    code_size() * 1.625
}

#[derive(Clone, Copy, PartialEq)]
enum Frame {
    /// Thoughts, as Markdown.
    Thoughts,
    Panel,
    /// An edit's.
    Compact,
    Answers,
}

enum Part {
    Thought(String),
    Command(String),
    Arguments(Vec<body::Argument>),
    /// Text in a box of its own that scrolls.
    Text {
        text: String,
        ink: Ink,
        language: Option<&'static str>,
    },
    /// A line or more that never scroll.
    Plain(String, Ink),
    Output {
        text: SharedString,
        truncated: bool,
    },
    Status(&'static str),
    Failed(String),
    Exit(i64),
    Read(Excerpt),
    Edit(Option<(u64, u64)>, OpenToolDiff),
    Found(Found),
    Links(Vec<(String, Option<String>, Option<String>)>),
    Answer(String, String),
    /// Files that came with an answer: their names, and the source of a picture.
    Attached(Vec<(String, bool, Value)>),
    /// Pictures a tool gave back, as asset resources.
    Pictures(Vec<Value>),
}

#[derive(Clone, Copy, PartialEq)]
enum Ink {
    Muted,
    /// `text-foreground/85`.
    Bright,
    Full,
    Failed,
}

/// A search's matches by file.
struct Found {
    files: Vec<(String, Vec<Match>)>,
    pattern: Option<Regex>,
}

struct Match {
    line: Option<u64>,
    text: String,
}

pub struct Panel {
    frame: Frame,
    parts: Vec<Part>,
    /// The end stays in view while more comes in.
    follows: bool,
}

impl Panel {
    /// Thoughts opened together.
    pub fn and(mut self, other: Self) -> Self {
        self.parts.extend(other.parts);
        self.follows |= other.follows;
        self
    }
}

/// What the server's answer says when there is no item to show.
fn status(fetched: Option<&Fetched>) -> Option<Part> {
    Some(match fetched? {
        Fetched::Loading => Part::Status(t("Loading output…")),
        Fetched::Gone => Part::Failed(tr!(
            "Couldn't load output: {}",
            _ = t("Output is no longer available.")
        )),
        Fetched::Failed(error) => Part::Failed(tr!("Couldn't load output: {}", _ = error)),
        Fetched::Item(_) | Fetched::Output(_) => return None,
    })
}

pub fn panel(row: &ProjectedTurnItem, fetched: Option<&Fetched>, label: &str, root: &str) -> Panel {
    let item = &row.item;
    let full = fetched_item(item, fetched);
    let mut parts = Vec::new();
    let mut frame = Frame::Panel;
    let push_text = |parts: &mut Vec<Part>, text: String| {
        if !text.is_empty() {
            parts.push(Part::Text {
                text,
                ink: Ink::Muted,
                language: None,
            });
        }
    };
    // The output, or why it is not there yet.
    let push_output = |parts: &mut Vec<Part>| {
        if let Some(text) = body::output(full) {
            let language = body::is_json(&text).then_some("json");
            parts.push(Part::Text {
                text,
                ink: Ink::Muted,
                language,
            });
        } else if let Some(status) = status(fetched) {
            parts.push(status);
        } else if matches!(fetched, Some(Fetched::Item(_))) {
            parts.push(Part::Status(t("No output.")));
        }
    };
    match &full.body {
        TurnItemBody::Reasoning { text, .. } => {
            frame = Frame::Thoughts;
            if !text.trim().is_empty() {
                parts.push(Part::Thought(text.clone()));
            }
            match fetched {
                Some(Fetched::Gone) => {
                    parts.push(Part::Status(t("Output is no longer available.")));
                }
                fetched => parts.extend(status(fetched)),
            }
        }
        TurnItemBody::CommandExecution { input, extra } => {
            let command = super::command::visible(input.trim());
            if !command.is_empty() {
                parts.push(Part::Command(command));
            }
            match fetched {
                Some(Fetched::Output(output)) if !output.text.is_empty() => {
                    parts.push(Part::Output {
                        text: output.text.clone(),
                        truncated: output.truncated,
                    });
                }
                Some(Fetched::Output(output)) if output.running => {}
                Some(Fetched::Output(_)) => parts.push(Part::Status(t("No output."))),
                _ => match body::output(full) {
                    Some(text) => parts.push(Part::Output {
                        text: text.into(),
                        truncated: false,
                    }),
                    None => push_output(&mut parts),
                },
            }
            if let Some(code) = extra.get("exitCode").and_then(Value::as_i64)
                && code != 0
            {
                parts.push(Part::Exit(code));
            }
        }
        TurnItemBody::UserInputRequest { .. } if fields(full).contains_key("questionAnswer") => {
            frame = Frame::Answers;
            for (id, question, answer) in answers(full) {
                parts.push(Part::Answer(question, answer));
                let files = attached(full, &id);
                if !files.is_empty() {
                    parts.push(Part::Attached(files));
                }
            }
        }
        TurnItemBody::UserInputRequest { .. } => push_text(&mut parts, body::questions(full)),
        TurnItemBody::ApprovalRequest { .. } => {
            push_text(&mut parts, text(full, "prompt").unwrap_or("").to_owned());
        }
        _ => match kind(full) {
            "file_change" => {
                frame = Frame::Compact;
                {
                    let call = OpenToolDiff {
                        thread: row.source_thread_id.clone(),
                        item: row.source_item_id.clone(),
                    };
                    edit(full, label, root, call, &mut parts);
                }
            }
            "file_search" => {
                if body::shows_pattern(full) {
                    let pattern = text(full, "pattern").unwrap_or("").to_owned();
                    parts.push(Part::Plain(pattern, Ink::Bright));
                }
                if let Some(text) = body::search_failure(full) {
                    parts.push(Part::Text {
                        text,
                        ink: Ink::Failed,
                        language: None,
                    });
                } else {
                    parts.extend(found(full, root).map(Part::Found));
                }
            }
            "web_search" => {
                let patterns = body::patterns(full);
                if !patterns.is_empty() {
                    parts.push(Part::Plain(patterns, Ink::Bright));
                }
                let results = fields(full).get("results").and_then(Value::as_array);
                if let Some(results) = results.filter(|results| !results.is_empty()) {
                    parts.push(Part::Links(results.iter().map(link).collect()));
                }
            }
            "dynamic_tool" => match body::plain_text(full) {
                Some(plain) => {
                    let is_read = action(full) == Action::Read;
                    let missing = is_read
                        .then(|| body::not_found(full, &body::output(full)?, root))
                        .flatten();
                    if let Some(excerpt) = is_read.then(|| body::excerpt(full)).flatten() {
                        parts.push(Part::Read(excerpt));
                    } else if let Some(missing) = missing {
                        parts.push(Part::Plain(missing, Ink::Failed));
                    } else {
                        if !plain.is_empty() {
                            parts.push(Part::Text {
                                text: plain,
                                ink: Ink::Muted,
                                language: None,
                            });
                        }
                        push_output(&mut parts);
                    }
                }
                None => {
                    match body::arguments(full) {
                        Arguments::None => {}
                        Arguments::Named(arguments) => parts.push(Part::Arguments(arguments)),
                        Arguments::Text(text) => {
                            let language = body::is_json(&text).then_some("json");
                            parts.push(Part::Text {
                                text,
                                ink: Ink::Muted,
                                language,
                            });
                        }
                    }
                    push_output(&mut parts);
                }
            },
            "notification" => {
                if matches!(fetched, Some(Fetched::Item(_))) && body::output(full).is_none() {
                    push_text(&mut parts, text(full, "summary").unwrap_or("").to_owned());
                } else {
                    push_output(&mut parts);
                }
            }
            "system_notice" => push_text(&mut parts, text(full, "message").unwrap_or("").into()),
            "error" => {
                let message = fields(full)
                    .get("failure")
                    .and_then(|failure| trimmed(&failure["message"]));
                push_text(&mut parts, message.unwrap_or("").to_owned());
            }
            "todo_list" => push_text(&mut parts, body::steps(full)),
            _ => {}
        },
    }
    let pictures = output_pictures(full);
    if !pictures.is_empty() {
        parts.push(Part::Pictures(pictures));
    }
    Panel {
        frame,
        parts,
        follows: body::revision(item) == "live",
    }
}

/// The files that came with the answer to question `id`.
fn attached(item: &TurnItem, id: &str) -> Vec<(String, bool, Value)> {
    let files = fields(item)
        .get("questionAnswer")
        .and_then(|answer| answer["attachmentsByQuestionId"][id].as_array());
    let read = |file: &Value| {
        let resource = json!({"_tag": "attachment", "attachmentId": file["id"].as_str()?});
        let name = file["name"].as_str().unwrap_or_default().to_owned();
        Some((name, file["type"] == "image", resource))
    };
    files.into_iter().flatten().filter_map(read).collect()
}

/// `turnItemOutputImages`: the pictures in a tool's result, which the server serves by index.
fn output_pictures(item: &TurnItem) -> Vec<Value> {
    if kind(item) != "dynamic_tool" || super::viewed_image(item).is_some() {
        return Vec::new();
    }
    let output = fields(item).get("output");
    let blocks = match output {
        Some(Value::Array(blocks)) => blocks.as_slice(),
        Some(Value::Object(record)) => match record.get("content") {
            Some(Value::Array(blocks)) => blocks.as_slice(),
            _ => output.map_or(&[][..], std::slice::from_ref),
        },
        _ => return Vec::new(),
    };
    let is_picture = |block: &&Value| {
        let source = &block["source"];
        let mime = if source.is_null() {
            &block["mimeType"]
        } else {
            &source["media_type"]
        };
        let known = ["image/png", "image/jpeg", "image/gif", "image/webp"];
        block["type"] == "image"
            && (source.is_null() || source["type"] == "base64")
            && mime
                .as_str()
                .is_some_and(|mime| known.iter().any(|of| of.eq_ignore_ascii_case(mime)))
    };
    let count = blocks.iter().filter(is_picture).take(8).count();
    (0..count)
        .map(|index| {
            json!({
                "_tag": "tool-output-image",
                "threadId": item.base.thread_id,
                "itemId": item.base.id,
                "index": index,
            })
        })
        .collect()
}

fn edit(item: &TurnItem, label: &str, root: &str, call: OpenToolDiff, parts: &mut Vec<Part>) {
    let count = |name: &str| fields(item).get(name).and_then(Value::as_u64);
    let counts = (count("additions"), count("deletions"));
    let has_counts = counts.0.is_some() || counts.1.is_some();
    match body::changes(item, root) {
        Changes::Lines(lines) => parts.push(Part::Plain(lines.join("\n"), Ink::Full)),
        // The row's label names the file already.
        Changes::File(path) if path == label || path.ends_with(&format!("/{label}")) => {}
        Changes::File(path) => parts.push(Part::Plain(path, Ink::Full)),
    }
    let counts = has_counts.then(|| (counts.0.unwrap_or(0), counts.1.unwrap_or(0)));
    parts.push(Part::Edit(counts, call));
    if super::phase(item) == super::Phase::Failed
        && let Some(diff) = text(item, "diffStr")
    {
        parts.push(Part::Text {
            text: diff.to_owned(),
            ink: Ink::Muted,
            language: None,
        });
    }
}

fn link(result: &Value) -> (String, Option<String>, Option<String>) {
    let url = result["url"].as_str();
    let title = trimmed(&result["title"])
        .or(url)
        .unwrap_or(t("Search result"));
    let opens = url.filter(|url| url.starts_with("https://") || url.starts_with("http://"));
    (
        title.to_owned(),
        opens.map(str::to_owned),
        trimmed(&result["snippet"]).map(str::to_owned),
    )
}

/// Every provider's search is close to ripgrep's; one this app can't read is not marked.
fn matcher(pattern: Option<&str>, lines: &[&str]) -> Option<Regex> {
    let build = |ignores_case: bool| {
        RegexBuilder::new(pattern?)
            .case_insensitive(ignores_case)
            .size_limit(1 << 20)
            .build()
            .ok()
    };
    let (exact, loose) = (build(false)?, build(true)?);
    // A line only the loose form finds says the search ignored case.
    let is_loose = lines
        .iter()
        .any(|line| !exact.is_match(line) && loose.is_match(line));
    Some(if is_loose { loose } else { exact })
}

fn found(item: &TurnItem, root: &str) -> Option<Found> {
    let results = fields(item).get("results")?.as_array()?;
    let mut files: Vec<(String, Vec<Match>)> = Vec::new();
    for result in results {
        let path = display_path(result["fileName"].as_str().unwrap_or_default(), root);
        let line = result["line"].as_u64();
        let preview = result["preview"].as_str().unwrap_or_default();
        let hit = Match {
            line,
            text: if line.is_some() {
                preview.trim().to_owned()
            } else {
                preview.trim_end().to_owned()
            },
        };
        let hit = (line.is_some() || !hit.text.trim().is_empty()).then_some(hit);
        match files.iter_mut().find(|(known, _)| *known == path) {
            Some((_, hits)) => hits.extend(hit),
            None => files.push((path, hit.into_iter().collect())),
        }
    }
    if files.is_empty() {
        return None;
    }
    let lines: Vec<&str> = files
        .iter()
        .flat_map(|(_, hits)| hits)
        .filter(|hit| hit.line.is_some())
        .map(|hit| hit.text.as_str())
        .collect();
    let pattern = matcher(text(item, "pattern"), &lines);
    Some(Found { files, pattern })
}

/// Text that can be selected, in the code font.
fn mono(
    id: &str,
    text: &str,
    language: Option<&str>,
    ink: Hsla,
    spans: &[Span],
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    selectable(id, (text, language), ink, bare_code(ink), spans, window, cx)
}

/// Text that can be selected, drawn exactly as it is.
pub fn selectable(
    id: &str,
    (text, language): (&str, Option<&str>),
    ink: Hsla,
    style: StyleRefinement,
    spans: &[Span],
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let ticks = text
        .split(|c| c != '`')
        .map(str::len)
        .max()
        .unwrap_or_default();
    let fence = "`".repeat(ticks.max(2) + 1);
    let source = format!("{fence}{}\n{text}\n{fence}", language.unwrap_or(""));
    let state = window.use_keyed_state(SharedString::from(format!("{id}/text")), cx, |_, cx| {
        TextViewState::markdown(&source, cx)
    });
    state.update(cx, |state, cx| state.set_text(&source, cx));
    if !spans.is_empty() {
        let painted =
            window.use_keyed_state(SharedString::from(format!("{id}/spans")), cx, |_, _| {
                None::<RenderedText>
            });
        let drawn = state.read(cx).rendered_text();
        if painted.read(cx).as_ref() != Some(&drawn) {
            let length = drawn.len();
            let marks = spans
                .iter()
                .filter(|span| span.range.end <= length)
                .map(|span| {
                    let background = span.background.unwrap_or(gpui_kit::transparent_black());
                    RangeHighlight::new(span.range.clone(), background).ink(span.ink.unwrap_or(ink))
                });
            state.update(cx, |state, cx| {
                // The ranges are the text's own, so they are never refused.
                let _ = state.set_range_highlights(marks, cx);
            });
            painted.update(cx, |painted, _| *painted = Some(drawn));
        }
    }
    TextView::new(&state)
        .style(TextViewStyle::default().with_code_block(style))
        // An (empty) action slot keeps the block from drawing its own language label.
        .code_block_actions(|_, _, _| div())
        .text_color(ink)
        .into_any_element()
}

/// Where a box inside the timeline is scrolled to.
struct Scroll {
    handle: ScrollHandle,
    follows: bool,
}

/// A box that scrolls on its own past `most`. `follows`: it starts at its end and stays there
/// until it is scrolled up.
fn scroller(
    id: &str,
    most: f32,
    follows: Option<f32>,
    place: &Place,
    window: &mut Window,
    cx: &mut App,
) -> gpui_kit::Stateful<Div> {
    let key = SharedString::from(format!("{id}/scroll"));
    let scroll = window.use_keyed_state(key.clone(), cx, |_, _| Scroll {
        handle: ScrollHandle::new(),
        follows: true,
    });
    if let Some(slack) = follows {
        scroll.update(cx, |scroll, _| {
            let (at, end) = (-scroll.handle.offset().y, scroll.handle.max_offset().y);
            // Not laid out yet, it has no end.
            scroll.follows = end <= px(0.) || end - at <= px(slack);
            if scroll.follows {
                scroll.handle.scroll_to_bottom();
            }
        });
    }
    let handle = scroll.read(cx).handle.clone();
    let edges = {
        let handle = handle.clone();
        move || (-handle.offset().y, handle.max_offset().y)
    };
    let list = place.model.read(cx).list.clone();
    chained(
        div()
            .id(ElementId::from(key))
            .max_h(px(most))
            .overflow_y_scroll()
            .track_scroll(&handle),
        edges,
        list,
    )
}

/// The path with its folder dimmed, cut at the front of the folder.
fn path(path: &str, theme: &Theme) -> Div {
    let (folder, name) = path
        .rfind('/')
        .map_or(("", path), |at| path.split_at(at + 1));
    div()
        .flex()
        .min_w_0()
        .overflow_hidden()
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_color(theme.muted_foreground.opacity(0.7))
                .child(folder.to_owned()),
        )
        .child(
            div()
                .flex_none()
                .max_w_full()
                .truncate()
                .text_color(theme.foreground.opacity(0.9))
                .child(name.to_owned()),
        )
}

fn framed(theme: &Theme) -> Div {
    div()
        .rounded(dp(6.))
        .border_1()
        .border_color(theme.border.opacity(0.7))
        .bg(theme.muted.opacity(0.45))
}

/// Digits the last line number of a column takes.
fn number_width(last: u64, window: &Window) -> Pixels {
    crate::ui::mono_width(&"0".repeat(last.to_string().len()), code_size(), window)
}

fn read(
    id: &str,
    excerpt: &Excerpt,
    root: &str,
    place: &Place,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let theme = &place.theme;
    let last = excerpt
        .first
        .map(|first| first + excerpt.lines.len().max(1) - 1);
    let range = excerpt.first.zip(last).map(|(first, last)| {
        if first == last {
            format!("L{first}")
        } else {
            format!("L{first}-{last}")
        }
    });
    let colours = {
        let key = SharedString::from(format!("{id}/colours"));
        let (path, lines) = (&excerpt.path, &excerpt.lines);
        let state = window.use_keyed_state(key, cx, |_, _| {
            let code = lines.join("\n");
            let names = highlight::syntax_for_path(path)
                .map(|syntax| highlight::parse(syntax, &code))
                .unwrap_or_default();
            let mut ends = Vec::with_capacity(lines.len());
            let mut end = 0;
            for line in lines {
                ends.push(end..end + line.len());
                end += line.len() + 1;
            }
            ends.iter()
                .map(|line| {
                    let from = names.partition_point(|(range, _)| range.end <= line.start);
                    names[from..]
                        .iter()
                        .take_while(|(range, _)| range.start < line.end)
                        .map(|(range, name)| {
                            let range = range.start.max(line.start) - line.start
                                ..range.end.min(line.end) - line.start;
                            (range, *name)
                        })
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>()
        });
        state.read(cx).clone()
    };
    let palette = highlight::palette();
    let width = last.map(|last| number_width(last as u64, window));
    let numbered = excerpt.first;
    let number_ink = theme.muted_foreground.opacity(0.8);
    let rows = excerpt
        .lines
        .iter()
        .zip(&colours)
        .enumerate()
        .map(move |(at, (line, names))| {
            let styles = names
                .iter()
                .filter_map(|(range, name)| {
                    let mut style = palette.style(name)?;
                    // Shiki's themes don't make a heading bold.
                    style.font_weight = None;
                    Some((range.clone(), style))
                })
                .collect::<Vec<_>>();
            div()
                .flex()
                .gap_3()
                .children(numbered.zip(width).map(|(first, width)| {
                    div()
                        .flex()
                        .flex_none()
                        .justify_end()
                        .w(width)
                        .text_color(number_ink)
                        .child((first + at).to_string())
                }))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .min_h(line_height())
                        .child(StyledText::new(line.clone()).with_highlights(styles)),
                )
        });
    let rows: Vec<Div> = rows.collect();
    let body = scroller(id, 256., None, place, window, cx)
        .px(dp(10.))
        .py(dp(6.))
        .text_color(theme.foreground.opacity(0.9))
        .children(rows);
    framed(theme)
        .font_family(mono_font())
        .text_size(code_size())
        .line_height(line_height())
        .child(
            div()
                .flex()
                .min_w_0()
                .items_center()
                .justify_between()
                .gap_2()
                .border_b_1()
                .border_color(theme.border.opacity(0.6))
                .px(dp(10.))
                .py(dp(6.))
                .child(path(&display_path(&excerpt.path, root), theme))
                .children(range.map(|range| {
                    div()
                        .flex_none()
                        .text_color(theme.muted_foreground)
                        .child(range)
                })),
        )
        .child(body)
        .children(excerpt.note.clone().map(|note| {
            div()
                .border_t_1()
                .border_color(theme.border.opacity(0.6))
                .px(dp(10.))
                .py(dp(6.))
                .text_color(theme.muted_foreground)
                .child(note)
        }))
        .into_any_element()
}

/// The matches in a line, at most twenty.
fn marks(
    line: &str,
    pattern: Option<&Regex>,
    ink: Hsla,
    mark: Hsla,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let Some(pattern) = pattern.filter(|_| line.len() <= 1_000) else {
        return Vec::new();
    };
    let style = HighlightStyle {
        color: Some(ink),
        background_color: Some(mark),
        ..Default::default()
    };
    pattern
        .find_iter(line)
        .filter(|hit| !hit.is_empty())
        .take(20)
        .map(|hit| (hit.range(), style))
        .collect()
}

fn matches(
    id: &str,
    found: &Found,
    place: &Place,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let theme = &place.theme;
    let text = |element: gpui_kit::Stateful<Div>| {
        element
            .font_family(mono_font())
            .text_size(code_size())
            .line_height(line_height())
    };
    let list = text(scroller(id, 384., None, place, window, cx));
    if found.files.iter().all(|(_, hits)| hits.is_empty()) {
        return list
            .children(found.files.iter().map(|(file, _)| path(file, theme)))
            .into_any_element();
    }
    let (ink, mark) = (theme.foreground, theme.warning.opacity(0.2));
    let file = |(at, (file, hits)): (usize, &(String, Vec<Match>))| {
        let lines: Vec<&Match> = hits.iter().filter(|hit| hit.line.is_some()).collect();
        let notes: Vec<&str> = hits
            .iter()
            .filter(|hit| hit.line.is_none())
            .map(|hit| hit.text.as_str())
            .collect();
        let inline = match notes[..] {
            [note] if lines.is_empty() && !note.contains('\n') => Some(note.to_owned()),
            _ => None,
        };
        let last = lines.iter().filter_map(|hit| hit.line).max().unwrap_or(0);
        let width = number_width(last, window);
        div()
            .min_w_0()
            .px(dp(10.))
            .py(dp(6.))
            .when(at > 0, |file| {
                file.border_t_1().border_color(theme.border.opacity(0.6))
            })
            .child(
                div()
                    .flex()
                    .min_w_0()
                    .gap_2()
                    .child(path(file, theme))
                    .when(lines.len() > 1, |head| {
                        head.child(
                            div()
                                .flex_none()
                                .text_color(theme.muted_foreground.opacity(0.6))
                                .child(tr!("{count} matches", count = lines.len())),
                        )
                    })
                    .children(inline.clone().map(|note| {
                        div()
                            .flex_none()
                            .text_color(theme.muted_foreground.opacity(0.7))
                            .child(note)
                    })),
            )
            .when(!lines.is_empty(), |file| {
                file.child(div().mt(dp(2.)).children(lines.iter().map(|hit| {
                    let styles = marks(&hit.text, found.pattern.as_ref(), ink, mark);
                    div()
                        .flex()
                        .gap_3()
                        .child(
                            div()
                                .flex()
                                .flex_none()
                                .justify_end()
                                .w(width)
                                .text_color(theme.muted_foreground.opacity(0.45))
                                .child(hit.line.unwrap_or(0).to_string()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .line_clamp(3)
                                .text_ellipsis()
                                .text_color(theme.muted_foreground)
                                .child(StyledText::new(hit.text.clone()).with_highlights(styles)),
                        )
                })))
            })
            .when(inline.is_none() && !notes.is_empty(), |file| {
                file.child(
                    div()
                        .mt(dp(2.))
                        .text_color(theme.muted_foreground)
                        .child(notes.join("\n")),
                )
            })
    };
    let files: Vec<Div> = found.files.iter().enumerate().map(file).collect();
    framed(theme)
        .overflow_hidden()
        .child(list.children(files))
        .into_any_element()
}

impl Panel {
    pub fn draw(self, id: &str, place: &Place, window: &mut Window, cx: &mut App) -> AnyElement {
        let root = place.model.read(cx).workspace_root.clone();
        let mut parts: Vec<AnyElement> = Vec::new();
        let count = self.parts.len();
        for (at, part) in self.parts.into_iter().enumerate() {
            let id = format!("{id}/{at}");
            parts.push(part.draw(&id, &root, place, window, cx));
        }
        match self.frame {
            Frame::Thoughts => {
                let follows = self.follows.then_some(4.);
                div()
                    .ml(dp(28.))
                    .child(
                        scroller(id, 384., follows, place, window, cx)
                            .px(dp(2.))
                            .py_1()
                            .text_sm()
                            .line_height(dp(22.75))
                            .child(div().flex().flex_col().gap_3().children(parts)),
                    )
                    .into_any_element()
            }
            Frame::Answers => div()
                .flex()
                .flex_col()
                .gap_2()
                .ml(dp(30.))
                .mt_2()
                .children(parts)
                .into_any_element(),
            frame => div()
                .flex()
                .flex_col()
                .gap(dp(if frame == Frame::Compact { 4. } else { 6. }))
                .ml(dp(30.))
                .map(|panel| match frame {
                    Frame::Compact => panel.my(dp(2.)),
                    _ => panel.mt(dp(2.)).mb(dp(6.)).pb_2(),
                })
                .when(count == 0, Styled::hidden)
                .font_family(mono_font())
                .text_size(code_size())
                .line_height(line_height())
                .children(parts)
                .into_any_element(),
        }
    }
}

impl Part {
    fn draw(
        self,
        id: &str,
        root: &str,
        place: &Place,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let theme = &place.theme;
        let ink_of = |ink: Ink| match ink {
            Ink::Muted => theme.muted_foreground,
            Ink::Bright => theme.foreground.opacity(0.85),
            Ink::Full => theme.foreground,
            Ink::Failed => theme.destructive,
        };
        match self {
            Self::Thought(text) => {
                let id = SharedString::from(id.to_owned());
                crate::thread_view::chat_markdown(id, text, theme)
                    .markdown_extensions(crate::code_block::extensions())
                    .into_any_element()
            }
            Self::Command(command) => mono(
                id,
                &command,
                Some("bash"),
                ink_of(Ink::Bright),
                &[],
                window,
                cx,
            ),
            Self::Text {
                text,
                ink,
                language,
            } => {
                let text = mono(id, &text, language, ink_of(ink), &[], window, cx);
                scroller(id, 320., None, place, window, cx)
                    .child(text)
                    .into_any_element()
            }
            Self::Plain(text, ink) => mono(id, &text, None, ink_of(ink), &[], window, cx),
            Self::Output { text, truncated } => {
                let ink = theme.muted_foreground;
                let (plain, spans) = ansi::spans(&text, theme.is_dark(), ink);
                let text = mono(
                    id,
                    plain.trim_end_matches('\n'),
                    None,
                    ink,
                    &spans,
                    window,
                    cx,
                );
                scroller(id, 320., Some(8.), place, window, cx)
                    .when(truncated, |output| {
                        output.child(
                            div()
                                .italic()
                                .text_color(ink)
                                .child(t("Earlier output not shown")),
                        )
                    })
                    .child(text)
                    .into_any_element()
            }
            Self::Arguments(arguments) => {
                let mut column = div().flex().flex_col();
                for argument in arguments {
                    let id = format!("{id}/{}", argument.key);
                    let key = div()
                        .flex_none()
                        .text_color(theme.muted_foreground)
                        .child(format!("{} ", argument.key));
                    let is_block = argument.language.is_some() && !argument.inline;
                    let ink = if argument.inline {
                        highlight::palette().style("number").and_then(|s| s.color)
                    } else {
                        None
                    };
                    column = column.child(if is_block {
                        let value = mono(
                            &id,
                            &argument.text,
                            argument.language,
                            theme.muted_foreground,
                            &[],
                            window,
                            cx,
                        );
                        div()
                            .child(key)
                            .child(scroller(&id, 320., None, place, window, cx).child(value))
                    } else {
                        let ink = ink.unwrap_or(ink_of(Ink::Bright));
                        named(&argument.key, &argument.text, ink, theme)
                    });
                }
                column.into_any_element()
            }
            Self::Status(text) => div()
                .italic()
                .text_color(theme.muted_foreground)
                .child(text)
                .into_any_element(),
            Self::Failed(text) => div()
                .text_color(theme.destructive)
                .child(text)
                .into_any_element(),
            Self::Exit(code) => div()
                .text_color(theme.destructive)
                .child(tr!("exit {}", _ = code))
                .into_any_element(),
            Self::Read(excerpt) => read(id, &excerpt, root, place, window, cx),
            Self::Edit(counts, call) => {
                let session = place.session.clone();
                let ring = ring(theme);
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .children(counts.map(|(added, removed)| {
                        div()
                            .flex()
                            .font_family(crate::prefs::ui_font())
                            .text_xs()
                            .child(div().text_color(success()).child(format!("+{added} ")))
                            .child(
                                div()
                                    .text_color(theme.destructive)
                                    .child(format!("-{removed}")),
                            )
                    }))
                    .child(
                        outline_button(
                            SharedString::from(format!("{id}/diff")),
                            None,
                            t("Open diff"),
                            true,
                            theme,
                        )
                        .font_family(crate::prefs::ui_font())
                        .tab_index(0)
                        .focus_visible(move |style| style.shadow(vec![ring]))
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            session.update(cx, |_, cx| cx.emit(call.clone()));
                        }),
                    )
                    .into_any_element()
            }
            Self::Found(found) => matches(id, &found, place, window, cx),
            Self::Links(links) => links_of(id, links, theme),
            Self::Answer(question, answer) => div()
                .flex()
                .flex_col()
                .gap_1()
                .text_sm()
                .line_height(dp(20.))
                .text_color(theme.muted_foreground)
                .child(question)
                .when(!answer.is_empty(), |pair| {
                    pair.child(div().ml_3().child(answer))
                })
                .into_any_element(),
            Self::Attached(files) => {
                let theme = theme.clone();
                let server = place.session.read(cx).key;
                let mut row = div().flex().flex_wrap().gap_2();
                for (nth, (name, is_image, resource)) in files.into_iter().enumerate() {
                    let id = SharedString::from(format!("{id}/file-{nth}"));
                    let source = Source::asset(server, &resource);
                    let (shown, label) = (source.clone(), name.clone());
                    let open = move |cx: &mut App| {
                        pictures::open(vec![(shown.clone(), label.clone())], &shown, cx);
                    };
                    row = row.child(if is_image {
                        pictures::framed(id, Some(&source), &name, 80., open, &theme, window, cx)
                    } else {
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(name)
                            .into_any_element()
                    });
                }
                row.into_any_element()
            }
            Self::Pictures(pictures) => {
                let theme = theme.clone();
                let server = place.session.read(cx).key;
                let sources: Vec<(Source, String)> = pictures
                    .iter()
                    .map(|of| (Source::asset(server, of), t("Tool output image").to_owned()))
                    .collect();
                let mut column = div().flex().flex_col().items_start().gap(dp(6.));
                for (nth, (source, name)) in sources.iter().enumerate() {
                    let id = SharedString::from(format!("{id}/picture-{nth}"));
                    let (all, own) = (sources.clone(), source.clone());
                    let open = move |cx: &mut App| pictures::open(all.clone(), &own, cx);
                    let shown =
                        pictures::framed(id, Some(source), name, 256., open, &theme, window, cx);
                    column = column.child(shown);
                }
                column.into_any_element()
            }
        }
    }
}

/// `--success`.
fn success() -> Hsla {
    gpui_kit::rgb(0x00_bc_7d).into()
}

/// `key value` in one paragraph, so a long value wraps under its key.
fn named(key: &str, value: &str, ink: Hsla, theme: &Theme) -> Div {
    let line = format!("{key} {value}");
    let dim = HighlightStyle {
        color: Some(theme.muted_foreground),
        ..Default::default()
    };
    div()
        .text_color(ink)
        .child(StyledText::new(line).with_highlights([(0..key.len(), dim)]))
}

fn links_of(
    id: &str,
    links: Vec<(String, Option<String>, Option<String>)>,
    theme: &Theme,
) -> AnyElement {
    let one = |(at, (title, url, snippet)): (usize, (String, Option<String>, Option<String>))| {
        let title = div()
            .id(ElementId::from(SharedString::from(format!("{id}/{at}"))))
            .flex()
            .items_center()
            .gap_1()
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.foreground)
            .child(title)
            .when_some(url, |title, url| {
                title
                    .cursor_pointer()
                    .hover(Styled::underline)
                    .child(icon("external-link", dp(12.), theme.foreground))
                    .on_click(move |_, _, cx| cx.open_url(&url))
            });
        div().child(div().flex().child(title)).children(
            snippet.map(|snippet| div().text_color(theme.muted_foreground).child(snippet)),
        )
    };
    div()
        .flex()
        .flex_col()
        .gap(dp(6.))
        .font_family(crate::prefs::ui_font())
        .text_xs()
        .line_height(dp(16.))
        .children(links.into_iter().enumerate().map(one))
        .into_any_element()
}
