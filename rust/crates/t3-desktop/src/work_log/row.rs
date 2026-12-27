//! The work log's rows (`chat/WorkLog.tsx`, `TimelineWorkEntryRow.tsx`, `TimelineWorkGroupRows.tsx`
//! of the web app): a call, a thought or a notice on one line, groups of them under a summary, and
//! what the live run is doing.

use std::rc::Rc;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, BoxShadow, Div, ElementId, Entity, FontWeight, Hsla, InteractiveElement,
    IntoElement, ListAlignment, ListSizingBehavior, ListState, ParentElement, Pixels, SharedString,
    Stateful, StatefulInteractiveElement, StyleRefinement, Styled, Window, canvas, div, list,
    point, px,
};
use t3_client::t3_protocol::common::RunId;
use t3_client::t3_protocol::thread::{ItemStatus, TurnItem};

use super::detail::Fetched;
use super::glyph::{self, Glyph, Picture};
use super::panel::{Panel, panel};
use super::{Phase, body, fields, kind, phase, text};
use crate::i18n::t;
use crate::mcp_sign_in::Notice;
use crate::pictures::{self, Source};
use crate::prefs::{code_size, dp};
use crate::session::{Machine, Selection, Session, ThreadModel};
use crate::shine;
use crate::subagents::Intent;
use crate::subagents::card::{Card, Cards};
use crate::theme::Theme;
use crate::time;
use crate::timeline::{Group, Row, entry_key, subagents_key};
use crate::ui::icon;

/// `text-sm leading-relaxed`.
fn line_height() -> Pixels {
    dp(22.75)
}
/// `groupedWorkEntryHeight`.
const GROUPED_ROW: f32 = 28.;
/// `min(18rem, 50dvh)`, and how much more is let out before a group scrolls.
const GROUP_MAX: f32 = 288.;
const GROUP_ALLOWANCE: f32 = 2. * GROUPED_ROW;

/// What a row is drawn with.
#[derive(Clone)]
pub struct Place {
    /// The timeline row.
    pub row: usize,
    pub model: Entity<ThreadModel>,
    pub session: Entity<Session>,
    pub theme: Theme,
}

impl Place {
    fn toggle(&self, key: String) -> impl Fn(&mut App) + 'static {
        let model = self.model.clone();
        move |cx| model.update(cx, |model, cx| model.toggle(key.clone(), cx))
    }
}

/// `focus-visible:ring-2 ring-inset ring-ring/70`.
pub fn ring(theme: &Theme) -> BoxShadow {
    BoxShadow {
        color: theme.ring.opacity(0.7),
        offset: point(px(0.), px(0.)),
        blur_radius: px(0.),
        spread_radius: dp(2.),
        inset: true,
    }
}

/// `opacity-70 light:brightness-60`, on every icon of the work log.
fn muted(ink: Hsla, theme: &Theme) -> Hsla {
    let ink = if theme.is_dark() {
        ink
    } else {
        // `brightness` leaves the opacity alone.
        crate::theme::mix(gpui_kit::black(), ink.alpha(1.), 0.4).alpha(ink.a)
    };
    ink.opacity(0.7)
}

/// `text-tool-error-icon/40`.
fn failed_ink(theme: &Theme) -> Hsla {
    let ink = if theme.is_dark() {
        gpui_kit::rgb(0xfc_a5_a5).into()
    } else {
        theme.destructive
    };
    ink.opacity(0.4)
}

/// One line: a 24px slot with the icon, the label, and what follows it.
struct Line {
    glyph: Glyph,
    label: AnyElement,
    trailing: Vec<AnyElement>,
    wraps: bool,
}

impl Line {
    fn draw(self, theme: &Theme, window: &mut Window, cx: &mut App) -> Div {
        div()
            .flex()
            .min_h(dp(24.))
            .min_w_0()
            .gap(dp(6.))
            .map(|line| {
                if self.wraps {
                    line.items_start()
                } else {
                    line.items_center()
                }
            })
            .text_sm()
            .line_height(line_height())
            .child(self.glyph.draw(theme, window, cx))
            .child(div().flex().flex_1().min_w_0().child(self.label))
            .children(self.trailing)
    }
}

/// When a row's work was, while the pointer is on it.
pub fn timestamp(iso: &str, theme: &Theme) -> AnyElement {
    crate::message_footer::sent_at(iso, theme)
        .mr_1()
        .into_any_element()
}

pub fn when(item: &TurnItem) -> &str {
    let at = item.base.started_at.as_ref();
    at.unwrap_or(&item.base.updated_at)
}

/// The pointer is on the row `id`: its time then takes room beside the label, which only a new
/// layout gives it.
pub fn hovered(id: &SharedString, window: &mut Window, cx: &mut App) -> (bool, Entity<bool>) {
    let key = SharedString::from(format!("{id}/hover"));
    let state = window.use_keyed_state(key, cx, |_, _| false);
    (*state.read(cx), state)
}

pub fn track(line: Stateful<Div>, state: Entity<bool>) -> Stateful<Div> {
    line.on_hover(move |on, _, cx| {
        state.update(cx, |state, cx| {
            *state = *on;
            cx.notify();
        });
    })
}

/// Makes `line` the button that opens and closes what is under it.
fn disclosure(
    line: Div,
    id: &SharedString,
    theme: &Theme,
    toggle: impl Fn(&mut App) + 'static,
) -> Stateful<Div> {
    let ring = ring(theme);
    line.id(ElementId::from(id.clone()))
        .rounded(dp(6.))
        .cursor_pointer()
        .tab_index(0)
        .focus_visible(move |style| style.shadow(vec![ring]))
        .on_click(move |_, _, cx| toggle(cx))
}

/// What an entry's row says and does.
struct Entry {
    id: SharedString,
    key: String,
    icon: &'static str,
    picture: Option<Picture>,
    /// The picture the call opened.
    image: Option<(Source, String)>,
    label: String,
    ink: Ink,
    failed: bool,
    answer: Option<String>,
    open: bool,
    /// Its label wraps instead of opening a panel.
    wraps: bool,
    opens: bool,
    at: Option<String>,
    link: Option<(&'static str, String)>,
    sign_in: Option<Notice>,
    /// The thread a call read: its title in the label, and its id.
    read: Option<(String, String)>,
    error: Option<Failure>,
    panel: Option<Panel>,
}

#[derive(Clone, Copy, PartialEq)]
enum Ink {
    Tool,
    Note,
    Warning,
    Severe,
}

/// A run's error, which always shows in full.
struct Failure {
    message: Option<String>,
    verify: Option<String>,
    retry: Option<RunId>,
}

fn is_warning(item: &TurnItem) -> bool {
    match kind(item) {
        "system_notice" => text(item, "level") != Some("info"),
        "error" => {
            fields(item)
                .get("failure")
                .is_some_and(|failure| failure["class"] == "usage_limit")
                && item.base.status != ItemStatus::Completed
        }
        _ => false,
    }
}

impl Entry {
    fn read(place: &Place, at: usize, lone: bool, open: bool, cx: &App) -> Option<Self> {
        let model = place.model.read(cx);
        let session = place.session.read(cx);
        let machine: &Machine = session;
        let detail = model.detail.as_ref()?;
        let row = detail.rows.get(at)?;
        let item = &row.item;
        let root = &model.workspace_root;
        let is_thought = super::is_reasoning(item);
        let mut label = if lone {
            super::lone_label(item, root)
        } else {
            super::label(item, root)
        };
        let error = (kind(item) == "error" && item.base.status == ItemStatus::Failed).then(|| {
            let failure = &fields(item)["failure"];
            let limit = failure["class"] == "usage_limit";
            if limit {
                label = match failure["resetAt"].as_str() {
                    Some(at) => tr!(
                        "Usage limit reached. Retry after {resetTime}.",
                        resetTime = format!("{} ({})", time::upcoming(at), time::zone())
                    ),
                    None => t("Usage limit reached.").into(),
                };
            }
            let of = |name: &str| super::trimmed(&failure[name]).map(str::to_owned);
            Failure {
                message: of("message").filter(|_| !limit),
                verify: of("verificationUrl"),
                retry: super::retryable(item, detail)
                    .filter(|_| super::prepares_no_workspace(item)),
            }
        });
        let failed = super::failed(item);
        let is_tool = super::tool_like(item);
        let ink = if is_warning(item) {
            Ink::Warning
        } else if error.is_some() || (failed && (kind(item) == "error" || !is_tool)) {
            Ink::Severe
        } else if is_tool {
            Ink::Tool
        } else {
            Ink::Note
        };
        let image = super::viewed_image(item)
            .filter(|_| !matches!(phase(item), Phase::Running | Phase::Failed))
            .and_then(|path| image_of(&path, model, machine));
        let repeats = image.is_none() && body::repeats_label(item, &label);
        let answer = super::answer_preview(item);
        let opens = error.is_none()
            && (answer.is_some() || image.is_some() || body::has_detail(item))
            // Whether a label that says it all is cut off only shows once it is laid out; short
            // ones never are.
            && (!repeats || open || label.chars().count() > 80);
        let open = open && opens;
        if is_thought && open {
            label = if phase(item) == Phase::Running {
                t("Thinking").into()
            } else {
                t("Thought").into()
            };
        }
        let read = super::thread_read(item).and_then(|(thread, returned)| {
            let known = session.shell.threads.get(&thread);
            let title = known.map(|thread| thread.title.trim().to_owned());
            let title = title.filter(|title| !title.is_empty()).or(returned)?;
            Some((title, thread.clone()))
        });
        if let Some((title, _)) = &read {
            label = super::thread_read_label(item, title).concat();
        }
        let source = fields(item).get("source");
        let link = match kind(item) {
            "thread_created" => {
                text(item, "targetThreadId").map(|thread| (t("Open chat"), thread.to_owned()))
            }
            "notification" => source
                .filter(|source| source["kind"] == "subagent" || source["kind"] == "delegated_task")
                .and_then(|source| source["childThreadId"].as_str())
                .map(|thread| (t("Open subagent"), thread.to_owned())),
            _ => None,
        };
        let panel =
            (open && !repeats).then(|| panel(row, model.details.get(&item.base.id), &label, root));
        Some(Self {
            id: format!("work-{}", item.base.id).into(),
            key: entry_key(item),
            icon: if matches!(ink, Ink::Warning | Ink::Severe) {
                "circle-alert"
            } else {
                super::icon(item)
            },
            picture: (!matches!(ink, Ink::Warning | Ink::Severe))
                .then(|| glyph::of(item, machine, place.theme.is_dark()))
                .flatten(),
            image: image.filter(|_| open),
            label,
            ink,
            failed,
            answer,
            open,
            wraps: error.is_some() || (open && repeats),
            opens,
            at: (kind(item) != "system_notice").then(|| when(item).to_owned()),
            link,
            read,
            sign_in: Notice::of(item).filter(|_| ink == Ink::Warning || ink == Ink::Severe),
            error,
            panel,
        })
    }

    fn draw(self, inside: bool, place: &Place, window: &mut Window, cx: &mut App) -> AnyElement {
        let theme = &place.theme;
        let (is_hovered, hover) = hovered(&self.id, window, cx);
        let (icon_ink, ink) = match self.ink {
            Ink::Warning => (muted(theme.warning, theme), theme.warning),
            Ink::Severe => (muted(theme.destructive, theme), theme.destructive),
            Ink::Tool if self.failed => (muted(failed_ink(theme), theme), theme.secondary_label),
            Ink::Tool => (muted(theme.icon_muted, theme), theme.secondary_label),
            Ink::Note => (
                muted(theme.icon_muted, theme),
                theme.foreground.opacity(0.8),
            ),
        };
        let icon_ink = if self.error.is_some() { ink } else { icon_ink };
        let answer_ink = if self.open {
            theme.muted_foreground
        } else {
            theme.foreground
        };
        let label = div()
            .flex()
            .flex_1()
            .min_w_0()
            .gap(dp(6.))
            .child(
                div()
                    .min_w_0()
                    .when(
                        self.answer.is_none() && self.sign_in.is_none(),
                        Styled::flex_1,
                    )
                    .when(!self.wraps, Styled::truncate)
                    .when(matches!(self.ink, Ink::Warning | Ink::Severe), |label| {
                        label.font_weight(FontWeight::MEDIUM)
                    })
                    .text_color(ink)
                    .map(|label| match self.read {
                        None if self.wraps => label.child(self.label),
                        // Line breaks are spaces here, as in HTML.
                        None => label.child(super::one_line(&self.label)),
                        Some((title, thread)) => {
                            label.child(read_label(&self.id, &self.label, title, thread, place))
                        }
                    }),
            )
            .children(self.answer.map(|answer| {
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(answer_ink)
                    .child(answer)
            }));
        let label = match &self.sign_in {
            Some(notice) => {
                let actions =
                    crate::mcp_sign_in::actions(notice, &self.id, &place.session, theme, cx);
                label.children(actions)
            }
            None => label,
        };
        let mut trailing: Vec<AnyElement> = Vec::new();
        if let Some(at) = &self.at
            && (is_hovered || self.error.is_some())
        {
            trailing.push(timestamp(at, theme));
        }
        if let Some((label, thread)) = self.link {
            let session = place.session.clone();
            let main = label == t("Open chat");
            trailing.push(
                div()
                    .id(ElementId::from(SharedString::from(format!(
                        "{}/open",
                        self.id
                    ))))
                    .flex_none()
                    .text_sm()
                    .text_color(theme.primary)
                    .cursor_pointer()
                    .hover(Styled::underline)
                    .child(label)
                    .on_click(move |event, _, cx| {
                        cx.stop_propagation();
                        let thread = thread.clone();
                        let intent = Intent::of(event, cx);
                        session.update(cx, |session, cx| {
                            if main {
                                session.select_thread(thread, cx);
                            } else {
                                session.open_beside(thread, intent, cx);
                            }
                        });
                    })
                    .into_any_element(),
            );
        }
        if self.failed && self.picture.is_some() {
            trailing.push(failure_mark(theme));
        }
        if self.opens {
            let glyph = if self.open {
                "chevron-down"
            } else {
                "chevron-right"
            };
            trailing.push(
                div()
                    .flex()
                    .flex_none()
                    .size(dp(16.))
                    .items_center()
                    .justify_center()
                    .when(self.wraps, Styled::mt_1)
                    .when(self.open || is_hovered, |slot| {
                        slot.child(icon(glyph, dp(12.), theme.icon_muted.opacity(0.7)))
                    })
                    .into_any_element(),
            );
        }
        let line = Line {
            glyph: Glyph {
                name: self.icon,
                ink: icon_ink,
                picture: self.picture,
            },
            label: label.into_any_element(),
            trailing,
            wraps: self.wraps,
        }
        .draw(theme, window, cx);
        let header = if self.opens {
            disclosure(line, &self.id, theme, place.toggle(self.key))
        } else {
            line.id(ElementId::from(self.id.clone()))
        };
        let error = self.error.map(|error| failure(&self.id, error, place));
        let image = self.image.map(|(source, name)| {
            let id = SharedString::from(format!("{}/image", self.id));
            let shown = (source.clone(), name.clone());
            let open = move |cx: &mut App| pictures::open(vec![shown.clone()], &shown.0, cx);
            let picture = pictures::framed(id, Some(&source), &name, 256., open, theme, window, cx);
            div().ml(dp(30.)).mt_1().child(picture)
        });
        let panel = self
            .panel
            .map(|panel| panel.draw(&self.id, place, window, cx));
        div()
            .w_full()
            .min_w_0()
            .px(dp(2.))
            .when(!inside, |row| row.py(dp(2.)))
            .child(track(header, hover))
            .children(error)
            .children(image)
            .children(panel)
            .into_any_element()
    }
}

/// The picture at `path`, and its name.
fn image_of(path: &str, model: &ThreadModel, machine: &Machine) -> Option<(Source, String)> {
    let (file, name) = super::image_file(path, &model.workspace_root)?;
    let thread = model.thread_id.as_ref()?;
    Some((Source::file(machine.key, thread, &file), name))
}

/// `ThreadReadLabel`: the title in it leads to the thread.
fn read_label(
    id: &SharedString,
    label: &str,
    title: String,
    thread: String,
    place: &Place,
) -> AnyElement {
    let (before, after) = label.split_once(title.as_str()).unwrap_or((label, ""));
    let session = place.session.clone();
    div()
        .flex()
        .min_w_0()
        .child(div().flex_none().child(before.replace(' ', "\u{a0}")))
        .child(
            div()
                .id(ElementId::from(SharedString::from(format!("{id}/thread"))))
                .min_w_0()
                .truncate()
                .text_color(place.theme.foreground)
                .cursor_pointer()
                .hover(Styled::underline)
                .child(title)
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    let thread = thread.clone();
                    session.update(cx, |session, cx| session.select_thread(thread, cx));
                }),
        )
        .child(div().flex_none().child(after.to_owned()))
        .into_any_element()
}

/// A picture cannot turn red, so a failed call gets a mark.
fn failure_mark(theme: &Theme) -> AnyElement {
    icon("x", dp(12.), failed_ink(theme)).into_any_element()
}

/// `ViewedImagesTimelineRow`.
fn viewed(
    images: &[(usize, bool)],
    place: &Place,
    window: &mut Window,
    cx: &mut App,
) -> Option<AnyElement> {
    let shown: Vec<(Source, String, bool)> = {
        let model = place.model.read(cx);
        let machine: &Machine = place.session.read(cx);
        let detail = model.detail.as_ref()?;
        let read = images.iter().filter_map(|&(at, pending)| {
            let path = super::viewed_image(&detail.rows.get(at)?.item)?;
            let (source, name) = image_of(&path, model, machine)?;
            Some((source, name, pending))
        });
        read.collect()
    };
    let ready = shown.iter().filter(|(.., pending)| !pending);
    let gallery: Rc<Vec<(Source, String)>> = Rc::new(
        ready
            .map(|(of, name, _)| (of.clone(), name.clone()))
            .collect(),
    );
    let mut strip = div().flex().flex_wrap().items_start().gap_2().px(dp(2.));
    for (nth, (source, name, pending)) in shown.iter().enumerate() {
        let id = SharedString::from(format!("viewed-{}-{nth}", place.row));
        let (gallery, own) = (gallery.clone(), source.clone());
        let open = move |cx: &mut App| pictures::open(gallery.to_vec(), &own, cx);
        let source = (!pending).then_some(source);
        strip = strip.child(pictures::framed(
            id,
            source,
            name,
            160.,
            open,
            &place.theme,
            window,
            cx,
        ));
    }
    Some(strip.into_any_element())
}

/// `McpAppFrame`: an app is a web page, which nothing here can show.
fn app(server: &str, theme: &Theme) -> AnyElement {
    div()
        .rounded(crate::theme::radius())
        .border_1()
        .border_color(theme.border)
        .px_3()
        .py_2()
        .text_xs()
        .text_color(theme.muted_foreground)
        .child(tr!("Unable to load the {} app", _ = server))
        .into_any_element()
}

/// `AttemptFoldTimelineRow`.
fn attempt(key: &str, expanded: bool, place: &Place) -> AnyElement {
    let theme = &place.theme;
    let chevron = if expanded {
        "chevron-down"
    } else {
        "chevron-right"
    };
    let (ring, over) = (ring(theme), theme.muted.opacity(0.35));
    let toggle = place.toggle(key.to_owned());
    div()
        .id(ElementId::from(SharedString::from(key.to_owned())))
        .flex()
        .w_full()
        .items_center()
        .gap_2()
        .rounded(dp(6.))
        .border_1()
        .border_color(theme.border.opacity(0.6))
        .bg(theme.muted.opacity(0.2))
        .px(dp(10.))
        .py_2()
        .cursor_pointer()
        .hover(move |style| style.bg(over))
        .tab_index(0)
        .focus_visible(move |style| style.shadow(vec![ring]))
        .child(icon(chevron, dp(14.), theme.muted_foreground))
        .child(
            div()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground.opacity(0.8))
                .child(t("Superseded attempt")),
        )
        .child(
            div()
                .text_size(dp(11.))
                .text_color(theme.muted_foreground)
                .child(t("Cut off by a steer")),
        )
        .on_click(move |_, _, cx| toggle(cx))
        .into_any_element()
}

/// What a run failed with, under its row.
fn failure(id: &SharedString, error: Failure, place: &Place) -> Div {
    let theme = &place.theme;
    div()
        .ml(dp(30.))
        .children(error.message.map(|message| {
            div()
                .py_1()
                .text_sm()
                .line_height(line_height())
                .text_color(theme.foreground.opacity(0.8))
                .child(message)
        }))
        .children(error.verify.map(|url| {
            let id = SharedString::from(format!("{id}/verify"));
            div().flex().pb_1().child(
                crate::settings::widgets::outline_button_with(
                    ElementId::from(id),
                    None,
                    t("Verify Google account"),
                    true,
                    theme,
                )
                .child(
                    icon("external-link", dp(14.), theme.foreground)
                        .mx(dp(crate::settings::widgets::ICON_INSET)),
                )
                .on_click(move |_, _, cx| cx.open_url(&url)),
            )
        }))
        .children(error.retry.map(|run| {
            let button = retry_button(run, &place.session, theme);
            div().flex().pb_1().child(button)
        }))
}

/// Prepares the workspace of a run again.
pub fn retry_button(run: RunId, session: &Entity<Session>, theme: &Theme) -> AnyElement {
    let session = session.clone();
    crate::settings::widgets::outline_button(
        ElementId::from(SharedString::from(format!("retry-{run}"))),
        Some("rotate-ccw"),
        t("Retry"),
        true,
        theme,
    )
    .on_click(move |_, _, cx| {
        let run = run.clone();
        session.update(cx, |session, cx| {
            let Selection::Thread(thread) = session.selection.clone() else {
                return;
            };
            let fields = serde_json::json!({ "runId": run });
            session.thread_command("prepared-run.retry", &thread, fields, cx, |_, _, _| {});
        });
    })
    .into_any_element()
}

/// A row of the work log, or `None` for the timeline's other rows.
pub fn render(row: &Row, place: &Place, window: &mut Window, cx: &mut App) -> Option<AnyElement> {
    Some(match row {
        Row::Entry { item, lone, open } => {
            let notice = {
                let detail = place.model.read(cx).detail.as_ref()?;
                let item = &detail.rows.get(*item)?.item;
                fields(item).contains_key("mcpSignIn").then(|| item.clone())
            };
            let card = notice.and_then(|item| {
                crate::mcp_sign_in::card(&item, &place.session, &place.theme, window, cx)
            });
            if card.is_some() {
                return card;
            }
            Entry::read(place, *item, *lone, *open, cx)?.draw(false, place, window, cx)
        }
        Row::Group {
            group,
            summary,
            icon,
        } => {
            let theme = &place.theme;
            let id = SharedString::from(group.key.clone());
            let (is_hovered, hover) = hovered(&id, window, cx);
            let (at, picture) = {
                let detail = place.model.read(cx).detail.as_ref()?;
                let rows = group.entries.iter().filter_map(|&at| detail.rows.get(at));
                let items: Vec<&TurnItem> = rows.map(|row| &row.item).collect();
                let machine: &Machine = place.session.read(cx);
                (
                    items.first().map(|item| when(item).to_owned()),
                    glyph::of_group(&items, machine, theme.is_dark()),
                )
            };
            let line = Line {
                glyph: Glyph {
                    name: icon,
                    ink: muted(theme.icon_muted, theme),
                    picture,
                },
                label: div()
                    .flex_1()
                    .truncate()
                    .text_color(theme.secondary_label)
                    .child(summary.clone())
                    .into_any_element(),
                trailing: at
                    .filter(|_| is_hovered)
                    .map(|at| timestamp(&at, theme))
                    .into_iter()
                    .collect(),
                wraps: false,
            }
            .draw(theme, window, cx)
            .px(dp(2.))
            .py(dp(2.));
            let header = disclosure(line, &id, theme, place.toggle(group.key.clone()));
            div()
                .child(track(header, hover))
                .children(entries(group, place, window, cx))
                .into_any_element()
        }
        Row::Live {
            group,
            shown,
            thought,
            active,
        } => live(group, *shown, *thought, *active, place, window, cx)?,
        Row::Thinking { label, group } => {
            let theme = &place.theme;
            // Nothing thinks while an approval waits.
            let waits = place.model.read(cx).detail.as_ref().is_some_and(|detail| {
                let mut cards = detail.pending_cards();
                cards.any(|(request, _)| !request.is_question())
            });
            let label = label.clone().unwrap_or_else(|| t("Thinking").into());
            let base = muted(theme.icon_muted, theme);
            let (label, ink) = if waits {
                (gpui_kit::StyledText::new(label), base)
            } else {
                let (label, light) = shine::label(
                    label,
                    (shine::Kind::Line, 30.),
                    theme.secondary_label,
                    theme.foreground,
                    window,
                    cx,
                );
                let over = light.map(|light| light.ink(f32::from(dp(12.)), base, theme.foreground));
                (label, over.unwrap_or(base))
            };
            let line = Line {
                glyph: ("brain", ink).into(),
                label: div()
                    .flex_1()
                    .truncate()
                    .text_color(theme.secondary_label)
                    .child(label)
                    .into_any_element(),
                trailing: Vec::new(),
                wraps: false,
            }
            .draw(theme, window, cx)
            .px(dp(2.))
            .py(dp(2.));
            match group {
                None => line.into_any_element(),
                Some(group) => {
                    let id = SharedString::from(group.key.clone());
                    div()
                        .child(disclosure(
                            line,
                            &id,
                            theme,
                            place.toggle(group.key.clone()),
                        ))
                        .children(entries(group, place, window, cx))
                        .into_any_element()
                }
            }
        }
        Row::Images(images) => viewed(images, place, window, cx)?,
        Row::App(at) => {
            let detail = place.model.read(cx).detail.as_ref()?;
            app(
                &super::app_server(&detail.rows.get(*at)?.item)?,
                &place.theme,
            )
        }
        Row::Attempt { key, expanded, .. } => attempt(key, *expanded, place),
        Row::Subagents { items, open } => {
            let cards: Vec<_> = items
                .iter()
                .filter_map(|&item| subagent(item, place, cx))
                .collect();
            if let [_] = items.as_slice() {
                let card = cards.into_iter().next()?;
                card.draw(&place.session, &place.theme)
            } else {
                let key = {
                    let detail = place.model.read(cx).detail.as_ref()?;
                    subagents_key(&detail.rows.get(*items.first()?)?.item)
                };
                let group = Cards {
                    id: key.clone().into(),
                    cards,
                    open: *open,
                };
                group.draw(&place.session, &place.theme, place.toggle(key))
            }
        }
        _ => return None,
    })
}

/// `LiveWorkEntryTimelineRow`.
fn live(
    group: &Group,
    shown: usize,
    thought: Option<usize>,
    active: bool,
    place: &Place,
    window: &mut Window,
    cx: &mut App,
) -> Option<AnyElement> {
    let theme = &place.theme;
    let (label, glyph, thought, failed) = {
        let model = place.model.read(cx);
        let machine: &Machine = place.session.read(cx);
        let detail = model.detail.as_ref()?;
        let item = &detail.rows.get(shown)?.item;
        let thought_line = thought
            .filter(|_| !group.open)
            .and_then(|at| match &detail.rows.get(at)?.item.body {
                t3_client::t3_protocol::thread::TurnItemBody::Reasoning { text, .. } => {
                    Some(super::live_thought(text))
                }
                _ => None,
            })
            .filter(|line| !line.is_empty());
        let label = if thought_line.is_some() && thought == Some(shown) {
            if active { t("Thinking") } else { t("Thought") }.to_owned()
        } else {
            super::live_label(item, &model.workspace_root, active)
        };
        let failed = super::failed(item);
        let icon_ink = if failed {
            failed_ink(theme)
        } else {
            theme.icon_muted
        };
        let glyph = Glyph {
            name: super::icon(item),
            ink: muted(icon_ink, theme),
            picture: glyph::of(item, machine, theme.is_dark()),
        };
        (label, glyph, thought_line, failed)
    };
    let label = if active && !failed {
        let inks = (theme.secondary_label, theme.foreground);
        shine::label(label, (shine::Kind::Tool, 0.), inks.0, inks.1, window, cx).0
    } else {
        gpui_kit::StyledText::new(label)
    };
    let line = Line {
        trailing: (failed && glyph.picture.is_some())
            .then(|| failure_mark(theme))
            .into_iter()
            .collect(),
        glyph,
        label: div()
            .min_w_0()
            .truncate()
            .text_color(theme.secondary_label)
            .child(label)
            .into_any_element(),
        wraps: false,
    };
    let thought = thought.map(|thought| {
        Line {
            glyph: ("brain", muted(theme.icon_muted, theme)).into(),
            label: div()
                .min_w_0()
                .line_clamp(4)
                .text_ellipsis()
                .text_color(theme.secondary_label)
                .child(thought)
                .into_any_element(),
            trailing: Vec::new(),
            wraps: true,
        }
        .draw(theme, window, cx)
        .px(dp(2.))
        .py(dp(2.))
    });
    let id = SharedString::from(group.key.clone());
    let button = div()
        .flex()
        .flex_col()
        .children(thought)
        .child(line.draw(theme, window, cx).px(dp(2.)).py(dp(2.)));
    Some(
        div()
            .child(disclosure(
                button,
                &id,
                theme,
                place.toggle(group.key.clone()),
            ))
            .children(entries(group, place, window, cx))
            .into_any_element(),
    )
}

/// An open group's entries (`ExpandedWorkGroupEntries`).
fn entries(group: &Group, place: &Place, window: &mut Window, cx: &mut App) -> Option<AnyElement> {
    if !group.open {
        return None;
    }
    let thoughts = {
        let model = place.model.read(cx);
        let detail = model.detail.as_ref()?;
        let items = || group.entries.iter().filter_map(|&at| detail.rows.get(at));
        items()
            .all(|row| super::is_reasoning(&row.item))
            .then(|| {
                let mut panels =
                    items().map(|row| panel(row, model.details.get(&row.item.base.id), "", ""));
                let first = panels.next()?;
                Some(panels.fold(first, Panel::and))
            })
            .flatten()
    };
    if let Some(thoughts) = thoughts {
        let id = SharedString::from(format!("{}/thoughts", group.key));
        return Some(thoughts.draw(&id, place, window, cx));
    }
    let most = GROUP_MAX.min(f32::from(window.viewport_size().height) / 2.);
    let count = group.entries.len();
    let rows = count as f32 * GROUPED_ROW;
    if rows <= most + GROUP_ALLOWANCE {
        let mut column = div().flex().flex_col().pl_4();
        for &at in &group.entries {
            let open = group.opened.contains(&at);
            let entry = Entry::read(place, at, false, open, cx);
            column = column.child(
                div()
                    .min_h(dp(GROUPED_ROW))
                    .children(entry.map(|entry| entry.draw(true, place, window, cx))),
            );
        }
        return Some(column.into_any_element());
    }
    Some(scrolling(group, most, place, window, cx))
}

/// The rows of a long group, laid out as they scroll into view.
struct Scrolled {
    state: ListState,
    entries: Vec<usize>,
    opened: Vec<usize>,
}

fn scrolling(
    group: &Group,
    most: f32,
    place: &Place,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let key = SharedString::from(format!("{}/list", group.key));
    let count = group.entries.len();
    let scrolled = window.use_keyed_state(key.clone(), cx, |_, _| Scrolled {
        state: ListState::new(count, ListAlignment::Top, dp(240.)),
        entries: group.entries.clone(),
        opened: group.opened.clone(),
    });
    let state = scrolled.update(cx, |scrolled, _| {
        let same = scrolled
            .entries
            .iter()
            .zip(&group.entries)
            .take_while(|(a, b)| a == b)
            .count();
        // New work goes on at the end, which stays in view when it was.
        if same < scrolled.entries.len() || count > scrolled.entries.len() {
            let at_end = scrolled.state.is_scrolled_to_end() == Some(true);
            let follows = at_end && same == scrolled.entries.len();
            scrolled
                .state
                .splice(same..scrolled.entries.len(), count - same);
            if follows {
                scrolled.state.scroll_to_end();
            }
            scrolled.entries.clone_from(&group.entries);
        }
        let changed = |at: &usize| scrolled.opened.contains(at) != group.opened.contains(at);
        for (ix, at) in group.entries.iter().enumerate() {
            if changed(at) || group.opened.contains(at) {
                scrolled.state.remeasure_items(ix..ix + 1);
            }
        }
        scrolled.opened.clone_from(&group.opened);
        scrolled.state.clone()
    });
    let extra: f32 = {
        let model = place.model.read(cx);
        let detail = model.detail.as_ref();
        let height = |at: &usize| {
            let item = &detail?.rows.get(*at)?.item;
            model.details.heights.get(&item.base.id)
        };
        let over = |height: &f32| (height - GROUPED_ROW).max(0.);
        group.opened.iter().filter_map(height).map(over).sum()
    };
    let rows = {
        let (place, group) = (place.clone(), Rc::new(group.clone()));
        list(state.clone(), move |ix, window, cx| {
            let Some(&at) = group.entries.get(ix) else {
                return div().into_any_element();
            };
            let open = group.opened.contains(&at);
            let entry = Entry::read(&place, at, false, open, cx);
            div()
                .relative()
                .pb(px(0.))
                .min_h(dp(GROUPED_ROW))
                .children(entry.map(|entry| entry.draw(true, &place, window, cx)))
                .when(open, |row| row.child(measure(at, &place)))
                .into_any_element()
        })
        .with_sizing_behavior(ListSizingBehavior::Infer)
        .w_full()
        .max_h(px(most + extra))
    };
    let background = place.theme.background;
    let timeline = place.model.read(cx).list.clone();
    let edges = {
        let state = state.clone();
        move || {
            let end = state.max_offset_for_scrollbar().y;
            (-state.scroll_px_offset_for_scrollbar().y, end)
        }
    };
    div()
        .pl_4()
        .child(
            chained(
                div().id(ElementId::from(key)).relative().w_full(),
                edges.clone(),
                timeline,
            )
            .child(rows)
            .child(crate::ui::edge_fades(edges, 24., background)),
        )
        .into_any_element()
}

/// Notes how tall an open entry is, which its scrolling group grows by.
fn measure(at: usize, place: &Place) -> impl IntoElement {
    let (model, row) = (place.model.downgrade(), place.row);
    canvas(
        move |bounds, window, cx| {
            let height = f32::from(bounds.size.height);
            let model = model.clone();
            window.defer(cx, move |_, cx| {
                let _ = model.update(cx, |model, cx| {
                    let Some(item) = model
                        .detail
                        .as_ref()
                        .and_then(|detail| detail.rows.get(at))
                        .map(|row| row.item.base.id.clone())
                    else {
                        return;
                    };
                    let known = model.details.heights.get(&item).copied().unwrap_or(0.);
                    if (known - height).abs() > 0.5 {
                        model.details.heights.insert(item, height);
                        model.list.remeasure_items(row..row + 1);
                        cx.notify();
                    }
                });
            });
        },
        |_, (), _, _| {},
    )
    .absolute()
    .inset_0()
}

/// Keeps the wheel in a scroller inside the timeline until it is at its edge, like the browser's
/// scroll chaining. `edges` tells how far it is scrolled, and how far it can be.
pub fn chained(
    scroller: Stateful<Div>,
    edges: impl Fn() -> (Pixels, Pixels) + 'static,
    timeline: ListState,
) -> Stateful<Div> {
    scroller.occlude().on_scroll(move |event, window, _| {
        let delta = event.delta.pixel_delta(window.line_height()).y;
        let (scrolled, end) = edges();
        let is_at_edge = if delta > px(0.) {
            scrolled <= px(0.5)
        } else {
            scrolled >= end - px(0.5)
        };
        if is_at_edge {
            timeline.scroll_by(-delta);
            window.refresh();
        }
    })
}

/// `SubagentTimelineLink`.
fn subagent(at: usize, place: &Place, cx: &mut App) -> Option<Card> {
    let card = {
        let model = place.model.read(cx);
        let detail = model.detail.as_ref()?;
        let row = &detail.rows.get(at)?;
        let of = fields(&row.item);
        let id = of.get("subagentId").and_then(|id| id.as_str());
        let agent = detail
            .subagents
            .iter()
            .find(|agent| agent["id"].as_str() == id);
        let session = place.session.read(cx);
        Card::new(&row.item, agent, session).reach(session)
    };
    if card.is_live() {
        place.model.read(cx).working_drawn.set(true);
    }
    Some(card)
}

/// The state of what an open entry shows, for the panel.
pub(super) fn fetched_item<'a>(item: &'a TurnItem, fetched: Option<&'a Fetched>) -> &'a TurnItem {
    match fetched {
        Some(Fetched::Item(full)) if kind(full) == kind(item) => full,
        _ => item,
    }
}

/// A block of code or output that wraps, without a card around it.
pub(super) fn bare_code(ink: Hsla) -> StyleRefinement {
    let mut style = StyleRefinement::default()
        .bg(gpui_kit::transparent_black())
        .p_0()
        .text_size(code_size())
        .line_height(super::panel::line_height())
        .text_color(ink)
        .font_family(crate::prefs::mono_font());
    style.border_widths.top = Some(px(0.).into());
    style.border_widths.bottom = Some(px(0.).into());
    style.border_widths.left = Some(px(0.).into());
    style.border_widths.right = Some(px(0.).into());
    style
}
