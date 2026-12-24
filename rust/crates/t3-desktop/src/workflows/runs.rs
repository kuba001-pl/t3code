//! The runs workspace (`WorkflowInbox.tsx`): the list of questions or runs, the picked question
//! with its decision, and the keys that work it.

use std::collections::{HashMap, HashSet};

use gpui_kit::component::Sizable as _;
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext, Context, Entity, FocusHandle, Focusable, FontWeight, Hsla,
    InteractiveElement, IntoElement, KeyDownEvent, ParentElement, ScrollHandle, ScrollStrategy,
    SharedString, StatefulInteractiveElement, Styled, Task, UniformListScrollHandle, Window,
    deferred, div, px, uniform_list,
};
use serde_json::{Value, json};
use t3_client::t3_protocol::common::ThreadId;
use t3_client::t3_protocol::shell::ServerKey;

use super::model::{self, Ask, Choice, Detail, InboxRow, Node, Snapshot, Subject, Tone};
use super::{WorkflowsEvent, WorkflowsView};
use crate::i18n::t;
use crate::issues::IssuesView;
use crate::pr_detail::PrDetail;
use crate::prefs::dp;
use crate::settings::widgets::{
    fade, field, field_bg, focus_ring, ghost_button, kbd, outline_button, select_trigger, shadow_xs,
};
use crate::theme::{Theme, radius};
use crate::thread_pane::ThreadPane;
use crate::time;
use crate::ui::Tipped as _;
use crate::ui::icon;

/// Past this long without a change, a run that says it is working is worth a second look.
const QUIET_MS: i64 = 15 * 60_000;
const SLOTS: usize = 8;
const ROW: f32 = 32.;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Picker {
    Workflow,
    Kind,
    Order,
}

/// `WorkflowPaneTab`: an agent's thread or one of the run's references, in the app's own view.
#[derive(Clone)]
struct Linked {
    /// A thread by its id, a reference by [`Subject::id`].
    id: String,
    /// Null for a thread opened from its step.
    reference: Option<Subject>,
    view: Option<gpui_kit::AnyView>,
    thread: Option<Entity<ThreadPane>>,
}

pub(super) struct Runs {
    pub(super) snapshot: Option<Snapshot>,
    filter: Option<Entity<InputState>>,
    workflow: Option<String>,
    kind: Option<String>,
    newest_first: bool,
    show_skipped: bool,
    picker: Option<Picker>,
    /// The row itself, not its key: one closed elsewhere stays shown where it was.
    picked: Option<InboxRow>,
    /// A run opened from another one, shown as itself whatever the list holds.
    named: Option<String>,
    /// The picked question's run shows in place of the question.
    pub(super) run_open: bool,
    /// The linked item shown over the detail.
    linked: Option<Linked>,
    answered: Vec<(InboxRow, String)>,
    pending: HashMap<String, String>,
    errors: HashMap<String, String>,
    reasons: HashMap<String, String>,
    armed: Option<(String, String)>,
    reason: Option<(String, Entity<TextareaState>)>,
    pub(super) details: HashMap<String, Result<Detail, String>>,
    asked_for: HashSet<String>,
    /// The step picked in a run, by run.
    pub(super) step: Option<(String, String)>,
    /// Agent replies shown whole.
    pub(super) expanded: HashSet<String>,
    pub(super) busy: bool,
    list_focus: FocusHandle,
    layer_focus: FocusHandle,
    list: UniformListScrollHandle,
    layer_scroll: ScrollHandle,
    detail_scroll: ScrollHandle,
    scrolled_to: Option<String>,
    /// The pause card that was brought into view (`revealOnMount`).
    revealed: std::rc::Rc<std::cell::RefCell<Option<String>>>,
    claimed: bool,
    picks: usize,
    tick: Option<(bool, Task<()>)>,
}

/// What the list shows and which row stands for the detail, worked out from the runs and picks.
struct Shown {
    nodes: Vec<Node>,
    rows: Vec<InboxRow>,
    open: HashSet<String>,
    waiting: usize,
    skipped: usize,
    workflows: Vec<String>,
    kinds: Vec<(String, usize)>,
    selected: Option<InboxRow>,
    current: Option<usize>,
    /// The key of a question closed by someone else while it was picked.
    closed: Option<String>,
}

impl Shown {
    fn node(&self, run_id: &str) -> Option<&Node> {
        self.nodes.iter().find_map(|node| node.find(run_id))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Area {
    List,
    Layer,
    Field,
    /// The composer of an agent's thread: its keys alone.
    Widget,
    Page,
}

pub(super) fn success() -> Hsla {
    gpui_kit::rgb(0x00_bc_7d).into()
}

pub(super) fn info() -> Hsla {
    gpui_kit::rgb(0x2b_7f_ff).into()
}

fn tone_dot(tone: Tone, theme: &Theme) -> Hsla {
    match tone {
        Tone::Input => theme.warning,
        Tone::Failed => theme.destructive,
        Tone::Working => info(),
        Tone::Quiet => theme.muted_foreground,
        Tone::Done => success(),
    }
}

/// `WORKFLOW_TONE_TEXT`.
fn tone_text(tone: Tone, theme: &Theme) -> Hsla {
    match tone {
        Tone::Input => theme.warning_foreground,
        Tone::Failed => theme.error_foreground,
        Tone::Working => theme.foreground,
        Tone::Quiet | Tone::Done => theme.muted_foreground,
    }
}

pub(super) fn ago(iso: &str) -> String {
    time::relative_ago(iso, time::now())
}

/// `ChatMarkdown` at `text-sm`.
pub(super) fn prose(id: String, text: &str, theme: &Theme) -> AnyElement {
    let view = crate::thread_view::chat_markdown(SharedString::from(id), text.to_owned(), theme)
        .markdown_extensions(crate::code_block::extensions())
        .table_actions(crate::table_copy::actions);
    sm(theme.foreground.opacity(0.9))
        .w_full()
        .min_w_0()
        .child(view)
        .into_any_element()
}

/// Text at `text-xs`.
pub(super) fn xs(color: Hsla) -> gpui_kit::Div {
    div().text_xs().line_height(dp(16.)).text_color(color)
}

/// Text at `text-sm`.
pub(super) fn sm(color: Hsla) -> gpui_kit::Div {
    div().text_sm().line_height(dp(20.)).text_color(color)
}

/// `Button size="compact" variant="ghost"` with an optional glyph and key.
pub(super) fn compact_ghost(
    id: impl Into<gpui_kit::ElementId>,
    glyph: Option<&'static str>,
    label: impl Into<SharedString>,
    key: Option<&'static str>,
    theme: &Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let hover = theme.accent;
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .gap(dp(6.))
        .h(dp(28.))
        .px_2()
        .rounded(dp(6.))
        .text_sm()
        .line_height(dp(20.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.foreground)
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .children(glyph.map(|glyph| icon(glyph, dp(14.), theme.muted_foreground).mx(dp(-2.))))
        .child(label.into())
        .children(key.map(|key| kbd(key, theme)))
}

/// A link to the web beside the run's linked items.
fn external_link(index: usize, label: &str, url: &str, theme: &Theme) -> AnyElement {
    let (hover, url) = (theme.foreground, url.to_owned());
    div()
        .id(("workflow-external", index))
        .flex()
        .flex_none()
        .items_center()
        .gap_1()
        .px_1()
        .rounded(dp(4.))
        .text_xs()
        .line_height(dp(16.))
        .text_color(theme.muted_foreground)
        .cursor_pointer()
        .hover(move |style| style.text_color(hover))
        .child(label.to_owned())
        .child(icon("external-link", dp(12.), theme.muted_foreground))
        .on_click(move |_, _, cx| cx.open_url(&url))
        .into_any_element()
}

/// `WorkflowRunTrack`: done steps filled, the one it is on ringed.
fn run_track(node: &Node, theme: &Theme) -> AnyElement {
    let tone = tone_dot(model::run_state(node).1, theme);
    let ended = node.run.ended_at.is_some();
    let done = node
        .run
        .progress
        .as_ref()
        .map_or(0, |progress| progress.done);
    let filled = done.min(if ended { SLOTS } else { SLOTS - 1 });
    div()
        .relative()
        .flex()
        .flex_none()
        .items_center()
        .justify_between()
        .w(dp(56.))
        .child(
            div()
                .absolute()
                .left(dp(2.))
                .right(dp(2.))
                .top_1_2()
                .h(px(1.))
                .bg(theme.border),
        )
        .children((0..SLOTS).map(|index| {
            let dot = div().relative().flex_none().rounded_full();
            if !ended && index == filled {
                // `size-2 bg-clip-content p-px ring-2`: a filled 4px core in a 1px ring, with the
                // text colour's 2px ring around it.
                dot.size(dp(8.)).child(
                    div()
                        .absolute()
                        .left(dp(-2.))
                        .top(dp(-2.))
                        .size(dp(12.))
                        .rounded_full()
                        .bg(theme.foreground)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_center()
                                .size(dp(8.))
                                .rounded_full()
                                .border_1()
                                .border_color(tone)
                                .bg(theme.background)
                                .child(div().size(dp(4.)).rounded_full().bg(tone)),
                        ),
                )
            } else if index < filled {
                let ink = if ended {
                    tone
                } else {
                    theme.foreground.opacity(0.7)
                };
                dot.size(dp(6.)).bg(ink)
            } else {
                dot.size(dp(6.))
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background)
            }
        }))
        .into_any_element()
}

/// `useWorkflowRunPhase`: what a run is doing, its tone, and since when.
fn run_phase(node: &Node, now_ms: i64) -> (String, Tone, String) {
    let run = &node.run;
    let (word, tone) = model::run_state(node);
    let step = run
        .progress
        .as_ref()
        .and_then(|progress| progress.step.as_ref());
    if let Some(ended) = &run.ended_at {
        return (word.into(), tone, ended.clone());
    }
    let working = tone == Tone::Working;
    let (text, since) = match step {
        Some(step) if working => (step.name.replace(['-', '_'], " "), step.started_at.clone()),
        _ => (word.to_owned(), run.updated_at.clone()),
    };
    let at = |iso: &str| time::parse_iso_ms(iso).unwrap_or(0);
    let changed = at(&run.updated_at).max(step.map_or(0, |step| at(&step.started_at)));
    if working && now_ms - changed > QUIET_MS {
        return (
            format!("{text} · {}", t("may be stalled")),
            Tone::Input,
            since,
        );
    }
    (text, tone, since)
}

impl Runs {
    pub(super) fn new(cx: &mut App) -> Self {
        Self {
            snapshot: None,
            filter: None,
            workflow: None,
            kind: None,
            newest_first: false,
            show_skipped: false,
            picker: None,
            picked: None,
            named: None,
            run_open: false,
            linked: None,
            answered: Vec::new(),
            pending: HashMap::new(),
            errors: HashMap::new(),
            reasons: HashMap::new(),
            armed: None,
            reason: None,
            details: HashMap::new(),
            asked_for: HashSet::new(),
            step: None,
            expanded: HashSet::new(),
            busy: false,
            list_focus: cx.focus_handle(),
            layer_focus: cx.focus_handle(),
            list: UniformListScrollHandle::new(),
            layer_scroll: ScrollHandle::new(),
            detail_scroll: ScrollHandle::new(),
            scrolled_to: None,
            revealed: Default::default(),
            claimed: false,
            picks: 0,
            tick: None,
        }
    }

    /// The page came into view: its list takes the keys, as the web's does when it mounts.
    pub(super) fn opened(&mut self) {
        self.claimed = false;
        self.scrolled_to = None;
    }

    /// The question still waits here: open on the server and not answered in this session.
    fn ask_open(&self, open: &HashSet<String>, ask: Option<&Ask>) -> bool {
        ask.is_some_and(|ask| open.contains(&ask.key) && self.answer_to(&ask.key).is_none())
    }

    fn answer_to(&self, key: &str) -> Option<&str> {
        self.answered
            .iter()
            .find(|(row, _)| row.ask.as_ref().is_some_and(|ask| ask.key == key))
            .map(|(_, choice)| choice.as_str())
    }

    /// Reads a frame of `workflows.subscribe`. Runs under way are read again: their steps change
    /// without the run itself changing.
    pub(super) fn apply(&mut self, frame: Value) -> Result<(), String> {
        let snapshot: Snapshot =
            serde_json::from_value(frame).map_err(|error| error.to_string())?;
        let settled: HashSet<&str> = snapshot
            .runs
            .iter()
            .filter(|run| {
                run.ended_at.is_some()
                    && matches!(self.details.get(&run.run_id),
                        Some(Ok(detail)) if detail.run.updated_at == run.updated_at)
            })
            .map(|run| run.run_id.as_str())
            .collect();
        self.asked_for.retain(|id| settled.contains(id.as_str()));
        self.snapshot = Some(snapshot);
        Ok(())
    }

    fn shown(&self, queue: bool, cx: &App) -> Option<Shown> {
        let mut snapshot = self.snapshot.clone()?;
        // A run the list leaves out is read on its own.
        let wanted = self
            .named
            .as_ref()
            .or(self.picked.as_ref().map(|row| &row.run_id));
        if let Some(Some(Ok(detail))) = wanted.map(|id| self.details.get(id))
            && !snapshot
                .runs
                .iter()
                .any(|run| run.run_id == detail.run.run_id)
        {
            snapshot.runs.push(detail.run.clone());
            snapshot.questions.extend(detail.questions.iter().cloned());
        }
        let text = self
            .filter
            .as_ref()
            .map(|filter| filter.read(cx).value().to_string())
            .unwrap_or_default();
        let nodes = model::all_nodes(&snapshot);
        let questions = model::question_rows(&snapshot);
        let open: HashSet<String> = questions.iter().map(|row| row.key.clone()).collect();
        let closed = self
            .picked
            .as_ref()
            .filter(|row| {
                queue
                    && row.ask.as_ref().is_some_and(|ask| ask.key == row.key)
                    && !open.contains(&row.key)
                    && self.answer_to(&row.key).is_none()
            })
            .map(|row| row.key.clone());
        let skipped = snapshot
            .runs
            .iter()
            .filter(|run| run.status == "skipped" && run.parent_run_id.is_none())
            .count();
        let mut kinds: Vec<(String, usize)> = Vec::new();
        for row in &questions {
            if self.answer_to(&row.key).is_some() {
                continue;
            }
            let kind = row
                .ask
                .as_ref()
                .map_or("", |ask| ask.question.kind.as_str());
            match kinds.iter_mut().find(|(known, _)| known == kind) {
                Some((_, count)) => *count += 1,
                None => kinds.push((kind.to_owned(), 1)),
            }
        }
        let waiting = kinds.iter().map(|(_, count)| count).sum();
        let rows: Vec<InboxRow> = if queue {
            let mut rows = questions;
            let kept = self
                .answered
                .iter()
                .map(|(row, _)| row)
                .chain(self.picked.iter().filter(|_| closed.is_some()));
            for row in kept {
                if !rows.iter().any(|known| known.key == row.key) {
                    rows.push(row.clone());
                }
            }
            rows.retain(|row| {
                let kind = row.ask.as_ref().map(|ask| &ask.question.kind);
                self.kind.as_ref().is_none_or(|wanted| kind == Some(wanted)) && row.matches(&text)
            });
            let asked = |row: &InboxRow| {
                row.ask
                    .as_ref()
                    .map(|ask| ask.question.asked_at.clone())
                    .unwrap_or_default()
            };
            rows.sort_by(|a, b| {
                let order = asked(a).cmp(&asked(b));
                let order = if self.newest_first {
                    order.reverse()
                } else {
                    order
                };
                order.then_with(|| a.key.cmp(&b.key))
            });
            rows
        } else {
            nodes
                .iter()
                .filter(|node| {
                    self.workflow
                        .as_ref()
                        .is_none_or(|workflow| node.involves(workflow))
                        && (self.show_skipped
                            || node.run.status != "skipped"
                            || self
                                .picked
                                .as_ref()
                                .is_some_and(|row| row.run_id == node.run.run_id))
                })
                .map(model::run_row)
                .filter(|row| row.matches(&text))
                .collect()
        };
        let root_of = |id: &str| {
            nodes
                .iter()
                .find(|node| node.find(id).is_some())
                .map_or_else(|| id.to_owned(), |node| node.run.run_id.clone())
        };
        let stops = |row: &InboxRow| !queue || self.ask_open(&open, row.ask.as_ref());
        let by_key = |key: &str| rows.iter().find(|row| row.key == key);
        let named_row = self.named.as_ref().map(|id| {
            nodes
                .iter()
                .find_map(|node| node.find(id))
                .map(model::run_row)
        });
        let selected = match (&self.named, &self.picked) {
            (Some(named), Some(picked)) if picked.run_id == *named => {
                Some(by_key(&picked.key).unwrap_or(picked).clone())
            }
            (Some(_), _) => named_row
                .flatten()
                .map(|row| by_key(&row.key).cloned().unwrap_or(row)),
            (None, picked) => picked
                .as_ref()
                .and_then(|picked| {
                    let ask = picked.ask.as_ref().map(|ask| &ask.key);
                    by_key(&picked.key).or_else(|| {
                        rows.iter().find(|row| {
                            row.run_id == picked.run_id
                                || row.run_id == root_of(&picked.run_id)
                                || row.ask.as_ref().is_some_and(|asked| {
                                    asked.question.run_id == picked.run_id
                                        || Some(&asked.key) == ask
                                })
                        })
                    })
                })
                .or_else(|| rows.iter().find(|row| stops(row)))
                .cloned(),
        };
        let current = selected.as_ref().and_then(|selected| {
            let ask = selected.ask.as_ref().map(|ask| &ask.key);
            let find = |test: &dyn Fn(&InboxRow) -> bool| rows.iter().position(test);
            find(&|row| row.key == selected.key)
                .or_else(|| {
                    ask.and_then(|ask| {
                        find(&|row| row.ask.as_ref().is_some_and(|asked| asked.key == *ask))
                    })
                })
                .or_else(|| {
                    let root = format!("run:{}", root_of(&selected.run_id));
                    (!queue).then(|| find(&|row| row.key == root)).flatten()
                })
        });
        Some(Shown {
            workflows: model::workflow_names(&snapshot, &nodes),
            nodes,
            rows,
            open,
            waiting,
            skipped,
            kinds,
            selected,
            current,
            closed,
        })
    }

    fn kind_label(&self, kind: &str) -> String {
        self.snapshot
            .iter()
            .flat_map(|snapshot| &snapshot.workflows)
            .flat_map(|workflow| &workflow.asks)
            .find(|ask| ask.kind == kind)
            .map_or_else(|| t("Other").into(), |ask| ask.label.clone())
    }

    fn area(&self, window: &Window, cx: &App) -> Area {
        let filter = self.filter.as_ref().map(|filter| filter.focus_handle(cx));
        let reason = self
            .reason
            .as_ref()
            .map(|(_, input)| input.focus_handle(cx));
        if [filter, reason]
            .into_iter()
            .flatten()
            .any(|handle| handle.is_focused(window))
        {
            Area::Field
        } else if self
            .linked
            .as_ref()
            .and_then(|linked| linked.thread.as_ref())
            .is_some_and(|pane| pane.read(cx).is_typing(window, cx))
        {
            Area::Widget
        } else if self.layer_focus.contains_focused(window, cx) {
            Area::Layer
        } else if self.list_focus.contains_focused(window, cx) {
            Area::List
        } else {
            Area::Page
        }
    }
}

impl WorkflowsView {
    /// Keeps what shows as picked, so the list reordering under it never moves the detail, and
    /// reads the runs the detail is made of.
    pub(super) fn runs_changed(&mut self, cx: &mut Context<Self>) {
        let Some(shown) = self.runs.shown(self.queue, cx) else {
            return;
        };
        let row = shown.current.and_then(|at| shown.rows.get(at));
        if let Some(row) = row.or(shown.selected.as_ref())
            && (self.runs.picked.is_none()
                || self.runs.named.is_some()
                    && self.runs.picked.as_ref().map(|row| &row.key) != Some(&row.key))
        {
            self.runs.picked = Some(row.clone());
        }
        let mut wanted: Vec<String> = Vec::new();
        wanted.extend(self.runs.named.clone());
        if let Some(selected) = &shown.selected {
            wanted.push(selected.run_id.clone());
            wanted.extend(selected.ask.as_ref().map(|ask| ask.question.run_id.clone()));
            let parent = shown
                .node(&selected.run_id)
                .and_then(|node| node.run.parent_run_id.clone());
            wanted.extend(parent);
        }
        for run_id in wanted {
            if !self.runs.asked_for.insert(run_id.clone()) {
                continue;
            }
            let id = run_id.clone();
            self.rpc(
                "workflows.get",
                json!({"runId": run_id}),
                cx,
                move |this, result, cx| {
                    let detail = result.and_then(|value| {
                        serde_json::from_value::<Detail>(value).map_err(|error| error.to_string())
                    });
                    this.runs.details.insert(id, detail);
                    this.runs_changed(cx);
                },
            );
        }
        cx.notify();
    }

    fn stop_reading_layer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.runs.layer_focus.contains_focused(window, cx) {
            window.focus(&self.runs.list_focus.clone(), cx);
        }
    }

    fn pick(&mut self, key: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(shown) = self.runs.shown(self.queue, cx) else {
            return;
        };
        let row = shown
            .rows
            .into_iter()
            .find(|row| Some(&row.key) == key.as_ref());
        let moved = row.as_ref().map(|row| &row.key) != self.runs.picked.as_ref().map(|r| &r.key);
        if moved {
            self.runs.linked = None;
            self.runs.revealed.take();
            let reads_run = self.runs.run_open || row.as_ref().is_some_and(|row| row.ask.is_none());
            if !reads_run {
                self.stop_reading_layer(window, cx);
            }
            self.runs.layer_scroll.set_offset(Default::default());
            self.runs.detail_scroll.set_offset(Default::default());
        }
        self.runs.picked = row;
        self.runs.named = None;
        self.runs.armed = None;
        self.runs.picks += 1;
        self.runs_changed(cx);
    }

    /// Shows another run, such as the one a run was started by.
    pub fn open_run_on(&mut self, server: ServerKey, run_id: String, cx: &mut Context<Self>) {
        self.asked = Some(server);
        self.follow_machines(cx);
        self.open_run(run_id, cx);
        self.asked = Some(server);
    }

    pub(super) fn open_run(&mut self, run_id: String, cx: &mut Context<Self>) {
        self.asked = self.server;
        self.runs.named = Some(run_id);
        self.runs.revealed.take();
        self.runs.linked = None;
        self.runs.run_open = false;
        self.runs.layer_scroll.set_offset(Default::default());
        self.runs_changed(cx);
    }

    pub(super) fn open_linked(
        &mut self,
        reference: Subject,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_linked(&reference) {
            self.close_linked(window, cx);
            return;
        }
        if let Some(thread) = reference.thread_id() {
            let thread = thread.to_owned();
            self.show_thread(thread, Some(reference), window, cx);
            return;
        }
        let session = self.session.clone();
        let view = if reference.is_issue() {
            let entry = reference.issue_entry();
            let issue = cx.new(|cx| IssuesView::single(session, entry, window, cx));
            Some(issue.into())
        } else {
            reference.pull_request().map(|pull_request| {
                let panel = cx.new(|cx| {
                    let mut panel = PrDetail::new(session, pull_request, None, None, window, cx);
                    panel.embedded = true;
                    panel
                });
                panel.into()
            })
        };
        self.runs.linked = Some(Linked {
            id: reference.id(),
            reference: Some(reference),
            view,
            thread: None,
        });
        window.focus(&self.runs.layer_focus.clone(), cx);
        cx.notify();
    }

    /// An agent's thread beside its run; asking for the shown one closes it.
    pub(super) fn open_agent(
        &mut self,
        thread: ThreadId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.shows_agent(&thread) {
            self.close_linked(window, cx);
        } else {
            self.show_thread(thread, None, window, cx);
        }
    }

    fn show_thread(
        &mut self,
        thread: ThreadId,
        reference: Option<Subject>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let session = self.session.clone();
        let pane = cx.new(|cx| ThreadPane::new(session, thread.clone(), window, cx));
        self.runs.linked = Some(Linked {
            id: thread,
            reference,
            view: Some(pane.clone().into()),
            thread: Some(pane),
        });
        window.focus(&self.runs.layer_focus.clone(), cx);
        cx.notify();
    }

    pub(super) fn is_linked(&self, reference: &Subject) -> bool {
        self.runs.linked.as_ref().is_some_and(|open| {
            open.id == reference.id() || reference.thread_id() == Some(open.id.as_str())
        })
    }

    pub(super) fn shows_agent(&self, thread: &ThreadId) -> bool {
        self.runs
            .linked
            .as_ref()
            .is_some_and(|open| open.id == *thread)
    }

    fn close_linked(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.runs.linked = None;
        self.stop_reading_layer(window, cx);
        cx.notify();
    }

    /// Scrolls the run so that what is drawn under this is in view when the run opens
    /// (`scrollIntoView({ block: "nearest" })`).
    pub(super) fn reveal(&self, card: String, cx: &Context<Self>) -> impl IntoElement + use<> {
        let scroll = self.runs.layer_scroll.clone();
        let revealed = self.runs.revealed.clone();
        let view = cx.entity().downgrade();
        gpui_kit::canvas(
            move |bounds, _, cx| {
                let port = scroll.bounds();
                if port.size.height <= px(0.) || revealed.borrow().as_ref() == Some(&card) {
                    return;
                }
                *revealed.borrow_mut() = Some(card);
                let above = bounds.top() - port.top();
                let below = bounds.bottom() - port.bottom();
                let taller = bounds.size.height > port.size.height;
                let by = match (above < px(0.), below > px(0.)) {
                    (true, false) if taller => below,
                    (true, false) => above,
                    (false, true) if taller => above,
                    (false, true) => below,
                    _ => return,
                };
                let offset = scroll.offset();
                scroll.set_offset(gpui_kit::point(offset.x, offset.y - by));
                cx.defer(move |cx| {
                    let _ = view.update(cx, |_, cx| cx.notify());
                });
            },
            |_, (), _, _| {},
        )
        .absolute()
        .size_full()
    }

    fn toggle_run(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let asks = self
            .runs
            .shown(self.queue, cx)
            .and_then(|shown| shown.selected)
            .is_some_and(|row| row.ask.is_some());
        if self.runs.run_open && asks {
            self.runs.run_open = false;
            self.stop_reading_layer(window, cx);
        } else {
            self.runs.run_open = asks;
            self.runs.layer_scroll.set_offset(Default::default());
            window.focus(&self.runs.layer_focus.clone(), cx);
        }
        cx.notify();
    }

    fn arm(&mut self, ask: &Ask, choice: &Choice, window: &mut Window, cx: &mut Context<Self>) {
        self.runs.armed = Some((ask.key.clone(), choice.value.clone()));
        let written = self
            .runs
            .reasons
            .get(&ask.key)
            .is_some_and(|reason| !reason.trim().is_empty());
        if choice.require_reason && !written {
            self.focus_reason(window, cx);
        }
        cx.notify();
    }

    fn focus_reason(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((_, input)) = &self.runs.reason {
            let handle = input.focus_handle(cx);
            window.focus(&handle, cx);
        }
    }

    fn submit(
        &mut self,
        row: &InboxRow,
        choice: &Choice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ask) = row.ask.clone() else {
            return;
        };
        let Some(shown) = self.runs.shown(self.queue, cx) else {
            return;
        };
        if !self.runs.ask_open(&shown.open, Some(&ask)) || self.runs.pending.contains_key(&ask.key)
        {
            return;
        }
        let reason = self
            .runs
            .reasons
            .get(&ask.key)
            .map(|reason| reason.trim().to_owned())
            .unwrap_or_default();
        if choice.require_reason && reason.is_empty() {
            self.arm(&ask, choice, window, cx);
            return;
        }
        self.runs.armed = None;
        self.runs.errors.remove(&ask.key);
        self.runs
            .pending
            .insert(ask.key.clone(), choice.value.clone());
        let mut payload = json!({
            "runId": ask.question.run_id,
            "name": ask.question.name,
            "choice": choice.value,
        });
        if !reason.is_empty() {
            payload["reason"] = json!(reason);
        }
        // Kept as "Needs you" lists it, whichever scope it was answered in.
        let listed = InboxRow {
            key: ask.key.clone(),
            run_id: ask.question.run_id.clone(),
            run: shown
                .node(&ask.question.run_id)
                .map(|node| node.run.clone())
                .or_else(|| row.run.clone()),
            ask: Some(ask.clone()),
        };
        let (choice, picks) = (choice.value.clone(), self.runs.picks);
        self.rpc("workflows.answer", payload, cx, move |this, result, cx| {
            this.runs.pending.remove(&ask.key);
            if let Err(error) = result {
                this.runs.errors.insert(ask.key.clone(), error);
                return;
            }
            this.runs.answered.push((listed, choice));
            this.runs.reasons.remove(&ask.key);
            this.runs.reason = None;
            // "Needs you" is worked through, so it moves on; "All runs" stays on the run.
            if this.queue
                && this.runs.picks == picks
                && let Some(shown) = this.runs.shown(true, cx)
            {
                let next = model::next_open(&shown.rows, &ask.key, |row| {
                    this.runs.ask_open(&shown.open, row.ask.as_ref())
                });
                this.runs.picked = shown
                    .rows
                    .into_iter()
                    .find(|row| Some(&row.key) == next.as_ref());
                this.runs.named = None;
                this.runs.linked = None;
            }
            this.runs_changed(cx);
        });
        cx.notify();
    }

    fn runs_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let keys = &event.keystroke;
        let area = self.runs.area(window, cx);
        let Some(shown) = self.runs.shown(self.queue, cx) else {
            return;
        };
        let ask = shown.selected.as_ref().and_then(|row| row.ask.clone());
        let deciding = self.runs.ask_open(&shown.open, ask.as_ref());
        let armed = ask.as_ref().and_then(|ask| {
            let (key, choice) = self.runs.armed.as_ref()?;
            (*key == ask.key)
                .then(|| {
                    ask.view
                        .choices
                        .iter()
                        .find(|option| option.value == *choice)
                })
                .flatten()
                .cloned()
        });
        if keys.modifiers.modified() && !keys.modifiers.shift {
            if keys.key == "enter"
                && keys.modifiers.secondary(cx)
                && area == Area::Field
                && let (Some(row), Some(choice)) = (&shown.selected, &armed)
            {
                cx.stop_propagation();
                self.submit(row, choice, window, cx);
            }
            return;
        }
        let list = self.runs.list_focus.clone();
        if area == Area::Widget {
            return;
        }
        if area == Area::Field {
            let filtering = self
                .runs
                .filter
                .as_ref()
                .is_some_and(|filter| filter.focus_handle(cx).is_focused(window));
            if keys.key == "escape" || (filtering && matches!(keys.key.as_str(), "enter" | "down"))
            {
                cx.stop_propagation();
                window.focus(&list, cx);
                cx.notify();
            }
            return;
        }
        if self.runs.picker.is_some() && keys.key == "escape" {
            self.runs.picker = None;
            cx.stop_propagation();
            cx.notify();
            return;
        }
        let from = shown.current.map(|at| shown.rows[at].key.clone());
        let step = |forward: bool| {
            model::step_open(&shown.rows, from.as_deref(), forward, |row| {
                !self.queue || self.runs.ask_open(&shown.open, row.ask.as_ref())
            })
        };
        let asks_nothing = ask.is_none();
        let handled = match keys.key.as_str() {
            "j" => {
                let next = step(true);
                self.pick(next, window, cx);
                true
            }
            "k" => {
                let next = step(false);
                self.pick(next, window, cx);
                true
            }
            "down" | "up" if area == Area::List => {
                let next = step(keys.key == "down");
                self.pick(next, window, cx);
                true
            }
            "down" | "up" | "pagedown" | "pageup" | "home" | "end" | "space"
                if matches!(area, Area::Layer | Area::List) =>
            {
                let handle = if self.runs.run_open || asks_nothing {
                    &self.runs.layer_scroll
                } else {
                    &self.runs.detail_scroll
                };
                scroll_by_key(handle, &keys.key, keys.modifiers.shift);
                cx.notify();
                true
            }
            "l" => {
                let reference = shown
                    .selected
                    .as_ref()
                    .and_then(|row| self.links(row).0.into_iter().next());
                match (self.runs.linked.is_some(), reference) {
                    (true, _) => self.close_linked(window, cx),
                    (false, Some(reference)) => self.open_linked(reference, window, cx),
                    (false, None) => return,
                }
                true
            }
            "escape" => {
                if self.runs.armed.is_some() && area != Area::Layer {
                    self.runs.armed = None;
                } else if self.runs.linked.is_some() {
                    self.close_linked(window, cx);
                } else if self.runs.run_open {
                    self.toggle_run(window, cx);
                } else if area == Area::Layer {
                    window.focus(&list, cx);
                } else {
                    return;
                }
                cx.notify();
                true
            }
            "/" if area == Area::List => {
                if let Some(filter) = &self.runs.filter {
                    let handle = filter.focus_handle(cx);
                    window.focus(&handle, cx);
                }
                cx.notify();
                true
            }
            "r" if area == Area::List && deciding => {
                self.focus_reason(window, cx);
                cx.notify();
                true
            }
            "o" if area == Area::List && shown.selected.is_some() => {
                self.toggle_run(window, cx);
                true
            }
            "enter" => match (&shown.selected, &armed) {
                (Some(row), Some(choice)) => {
                    self.submit(row, choice, window, cx);
                    true
                }
                _ => false,
            },
            digit => {
                let choice = digit
                    .parse::<usize>()
                    .ok()
                    .filter(|_| deciding)
                    .and_then(|digit| digit.checked_sub(1))
                    .zip(ask.as_ref())
                    .and_then(|(at, ask)| Some((ask, ask.view.choices.get(at)?)))
                    .filter(|(ask, _)| !self.runs.pending.contains_key(&ask.key));
                match choice {
                    Some((ask, choice)) => {
                        if area == Area::Page {
                            window.focus(&list, cx);
                        }
                        self.arm(ask, choice, window, cx);
                        true
                    }
                    None => false,
                }
            }
        };
        if handled {
            cx.stop_propagation();
        }
    }

    /// What the picked row links to: what the app opens, and what only opens on the web.
    fn links(&self, row: &InboxRow) -> (Vec<Subject>, Vec<(String, String)>) {
        let asked = row.ask.as_ref().map(|ask| ask.question.run_id.as_str());
        let mut references = Vec::new();
        for id in asked.into_iter().chain([row.run_id.as_str()]) {
            if let Some(Ok(detail)) = self.runs.details.get(id) {
                references.extend(detail.references.iter().cloned());
            }
        }
        row.links(&references)
    }

    /// Ages turn each minute, and a run under way counts each second while it is read.
    fn arm_tick(&mut self, live: bool, cx: &mut Context<Self>) {
        if self.runs.tick.as_ref().is_some_and(|(was, _)| *was == live) {
            return;
        }
        let every = if live { 1_000 } else { 60_000 };
        let task = cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(time::until_next(every))
                .await;
            let _ = this.update(cx, |this, cx| {
                this.runs.tick = None;
                cx.notify();
            });
        });
        self.runs.tick = Some((live, task));
    }

    /// The filter field and the open question's reason, made on first show.
    fn prepare_fields(&mut self, ask: Option<&Ask>, window: &mut Window, cx: &mut Context<Self>) {
        if self.runs.filter.is_none() {
            let filter = cx.new(|cx| InputState::new(window, cx).placeholder(t("Filter")));
            cx.subscribe(&filter, |this, _, event: &InputEvent, cx| match event {
                InputEvent::Change => this.runs_changed(cx),
                InputEvent::Focus | InputEvent::Blur => cx.notify(),
                InputEvent::PressEnter { .. } => {}
            })
            .detach();
            self.runs.filter = Some(filter);
        }
        let Some(ask) = ask else {
            self.runs.reason = None;
            return;
        };
        if self
            .runs
            .reason
            .as_ref()
            .is_some_and(|(key, _)| *key == ask.key)
        {
            return;
        }
        let written = self.runs.reasons.get(&ask.key).cloned().unwrap_or_default();
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(2, 12)
                .default_value(written)
        });
        let key = ask.key.clone();
        cx.subscribe(&input, move |this, input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                let reason = input.read(cx).value().to_string();
                this.runs.reasons.insert(key.clone(), reason);
            }
            cx.notify();
        })
        .detach();
        self.runs.reason = Some((ask.key.clone(), input));
    }

    pub(super) fn runs_page(
        &mut self,
        notice: Option<AnyElement>,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(shown) = self.runs.shown(self.queue, cx) else {
            return super::loading(t("Loading workflow runs…"), theme);
        };
        let ask = shown.selected.as_ref().and_then(|row| row.ask.clone());
        self.prepare_fields(ask.as_ref(), window, cx);
        if !std::mem::replace(&mut self.runs.claimed, true) {
            let list = self.runs.list_focus.clone();
            window.defer(cx, move |window, cx| window.focus(&list, cx));
        }
        let current = shown.current.map(|at| shown.rows[at].key.clone());
        if current != self.runs.scrolled_to {
            if let Some(at) = shown.current {
                self.runs.list.scroll_to_item(at, ScrollStrategy::Nearest);
            }
            self.runs.scrolled_to = current;
        }
        let run_shown = self.runs.run_open || ask.is_none();
        let live = run_shown
            && shown
                .selected
                .as_ref()
                .and_then(|row| row.run.as_ref())
                .is_some_and(|run| run.ended_at.is_none());
        self.arm_tick(live, cx);
        let sidebar = crate::theme::sidebar_room(window);
        let page = window.viewport_size().width - sidebar;
        let list_width = (page * 0.42).clamp(dp(340.), dp(620.));
        let missing = self
            .runs
            .named
            .as_ref()
            .filter(|id| shown.node(id).is_none())
            .cloned();
        let detail = match (&shown.selected, missing) {
            (_, Some(id)) => self.missing_run(&id, theme, cx),
            (None, None) if self.queue => self.queue_clear(&shown, theme, cx),
            (None, None) => div().flex_1().into_any_element(),
            (Some(row), None) => self.row_detail(row, &shown, page - list_width, theme, window, cx),
        };
        let area = self.runs.area(window, cx);
        let deciding = self.runs.ask_open(&shown.open, ask.as_ref());
        let has_links = shown
            .selected
            .as_ref()
            .is_some_and(|row| !self.links(row).0.is_empty());
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .on_key_down(cx.listener(Self::runs_key))
            .children(notice)
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(self.run_list(&shown, list_width, theme, window, cx))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .child(detail),
                    ),
            )
            .child(self.legend(area, deciding, has_links, ask.is_some(), theme))
            .into_any_element()
    }

    fn missing_run(&self, id: &str, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let Some(result) = self.runs.details.get(id) else {
            return div()
                .p_4()
                .child(xs(theme.muted_foreground).child(t("Loading the run…")))
                .into_any_element();
        };
        let [reason, back, _] = match result {
            Err(error) if !error.contains("not") => [
                error.clone(),
                t("Back to the list").to_owned(),
                String::new(),
            ],
            _ => crate::i18n::around(tr_pieces!(
                "This environment has no run with that link. Back to the runs"
            )),
        };
        let description = div()
            .flex()
            .flex_wrap()
            .justify_center()
            .gap_1()
            .child(reason.trim_end().to_owned())
            .child(
                div()
                    .id("workflow-leave-run")
                    .underline()
                    .cursor_pointer()
                    .child(back)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.runs.named = None;
                        this.runs_changed(cx);
                    })),
            )
            .into_any_element();
        super::empty(t("This run is not here"), description, theme)
    }

    fn queue_clear(&self, shown: &Shown, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let answered = self.runs.answered.len();
        let hidden = shown.waiting;
        let mut line = String::new();
        if answered > 0 {
            line.push_str(&tr!("{count} answered in this session. ", count = answered));
        }
        if hidden > 0 {
            line.push_str(&tr!(
                "{count} more wait outside this filter.",
                count = hidden
            ));
        }
        div()
            .flex()
            .flex_col()
            .flex_1()
            .items_center()
            .justify_center()
            .gap_2()
            .p_6()
            .child(icon("check", dp(24.), success()))
            .child(
                sm(theme.foreground)
                    .font_weight(FontWeight::MEDIUM)
                    .child(if answered == 0 {
                        t("Nothing here waits on you.")
                    } else {
                        t("Queue clear.")
                    }),
            )
            .child(xs(theme.muted_foreground).child(line))
            .when(hidden > 0, |page| {
                page.child(
                    outline_button("workflow-show-all", None, t("Show all"), false, theme)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.runs.kind = None;
                            if let Some(filter) = &this.runs.filter {
                                filter.update(cx, |filter, cx| filter.set_value("", window, cx));
                            }
                            this.runs_changed(cx);
                        })),
                )
            })
            .into_any_element()
    }

    /// `Select size="sm"` of the filter bar, its popup opened over the trigger.
    #[allow(clippy::too_many_arguments)]
    fn picker(
        &self,
        which: Picker,
        label: String,
        faded: bool,
        options: Vec<(Option<AnyElement>, String, Option<usize>, bool)>,
        pick: impl Fn(&mut Self, usize) + Clone + 'static,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = match which {
            Picker::Workflow => "workflow-filter-workflow",
            Picker::Kind => "workflow-filter-kind",
            Picker::Order => "workflow-filter-order",
        };
        let open = self.runs.picker == Some(which);
        let at = options.iter().position(|option| option.3).unwrap_or(0);
        let trigger = select_trigger(id, None, label, 144., theme)
            .when(faded, |trigger| trigger.text_color(theme.muted_foreground))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.runs.picker = (this.runs.picker != Some(which)).then_some(which);
                cx.notify();
            }));
        let hover = theme.accent;
        let popup = open.then(|| {
            deferred(
                crate::menu::surface(theme)
                    .absolute()
                    .left(dp(-3.))
                    .top(dp(-5. - 28. * at as f32))
                    .min_w(dp(174.))
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                        this.runs.picker = None;
                        cx.notify();
                    }))
                    .children(options.into_iter().enumerate().map(
                        |(index, (lead, label, count, on))| {
                            let pick = pick.clone();
                            div()
                                .id((id, index))
                                .flex()
                                .items_center()
                                .gap_2()
                                .min_h(dp(28.))
                                .px_2()
                                .rounded(dp(4.))
                                .whitespace_nowrap()
                                .cursor_pointer()
                                .when(on, |row| row.bg(theme.foreground.opacity(0.08)))
                                .hover(move |style| style.bg(hover))
                                .children(lead)
                                .child(div().flex_1().child(label))
                                .children(count.map(|count| {
                                    div()
                                        .text_color(theme.muted_foreground)
                                        .child(count.to_string())
                                }))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.runs.picker = None;
                                    pick(this, index);
                                    window.focus(&this.runs.list_focus.clone(), cx);
                                    this.runs_changed(cx);
                                }))
                        },
                    )),
            )
            .with_priority(1)
        });
        div()
            .relative()
            .flex_none()
            .child(trigger)
            .children(popup)
            .into_any_element()
    }

    fn filter_bar(
        &self,
        shown: &Shown,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let filter = self.runs.filter.as_ref().map(|filter| {
            let state = filter.read(cx);
            let focused = state.focus_handle(cx).is_focused(window);
            let empty = state.value().is_empty();
            field(theme, None)
                .flex_1()
                .min_w(dp(144.))
                .pr(dp(5.))
                .when(focused, |field| focus_ring(field, theme))
                .child(
                    div().flex_1().min_w_0().child(
                        Input::new(filter)
                            .appearance(false)
                            .px_0()
                            .h(dp(26.))
                            .text_sm(),
                    ),
                )
                .when(empty, |field| field.child(kbd("/", theme)))
        });
        let bar = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(dp(6.))
            .border_b_1()
            .border_color(theme.border)
            .px_2()
            .py(dp(6.))
            .children(filter);
        if self.queue {
            let mut kinds = vec![(
                None,
                t("All kinds").to_owned(),
                None,
                self.runs.kind.is_none(),
            )];
            let mut values = vec![None];
            for (kind, count) in &shown.kinds {
                kinds.push((
                    None,
                    self.runs.kind_label(kind),
                    Some(*count),
                    self.runs.kind.as_ref() == Some(kind),
                ));
                values.push(Some(kind.clone()));
            }
            let kind = self
                .runs
                .kind
                .as_ref()
                .map_or_else(|| t("All kinds").into(), |kind| self.runs.kind_label(kind));
            let newest = self.runs.newest_first;
            let order = if newest {
                t("Newest first")
            } else {
                t("Oldest first")
            };
            return bar
                .child(self.picker(
                    Picker::Kind,
                    kind,
                    false,
                    kinds,
                    move |this, at| this.runs.kind = values.get(at).cloned().flatten(),
                    theme,
                    cx,
                ))
                .child(self.picker(
                    Picker::Order,
                    order.into(),
                    false,
                    vec![
                        (None, t("Oldest first").into(), None, !newest),
                        (None, t("Newest first").into(), None, newest),
                    ],
                    |this, at| this.runs.newest_first = at == 1,
                    theme,
                    cx,
                ))
                .into_any_element();
        }
        if shown.workflows.len() < 2 {
            return bar.into_any_element();
        }
        let picked = &self.runs.workflow;
        let mut names = vec![(None, t("All workflows").to_owned(), None, picked.is_none())];
        names.extend(shown.workflows.iter().map(|name| {
            (
                Some(super::feed::workflow_chip(name, theme)),
                name.clone(),
                None,
                picked.as_ref() == Some(name),
            )
        }));
        let values = shown.workflows.clone();
        bar.child(self.picker(
            Picker::Workflow,
            picked.clone().unwrap_or_else(|| t("All workflows").into()),
            picked.is_none(),
            names,
            move |this, at| {
                this.runs.workflow = at.checked_sub(1).and_then(|at| values.get(at).cloned());
            },
            theme,
            cx,
        ))
        .into_any_element()
    }

    fn run_list(
        &self,
        shown: &Shown,
        width: gpui_kit::Pixels,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let empty = shown.rows.is_empty().then_some({
            if !self.queue {
                t("No run matches the filter.")
            } else if shown.open.is_empty() {
                t("Nothing waits on you.")
            } else {
                t("No question matches the filter.")
            }
        });
        let body = match empty {
            Some(text) => div()
                .flex_1()
                .px_3()
                .py_8()
                .text_center()
                .child(xs(theme.muted_foreground).child(text))
                .into_any_element(),
            None => {
                let now_ms = time::now_ms();
                let ring =
                    self.runs.list_focus.is_focused(window) && window.last_input_was_keyboard();
                let rows: Vec<_> = shown
                    .rows
                    .iter()
                    .enumerate()
                    .map(|(index, row)| {
                        let current = shown.current == Some(index);
                        (row.clone(), shown.node(&row.run_id).cloned(), current)
                    })
                    .collect();
                let (view, theme) = (cx.entity(), theme.clone());
                let states: Vec<RowState> = shown
                    .rows
                    .iter()
                    .map(|row| self.row_state(row, shown))
                    .collect();
                uniform_list("workflow-runs", rows.len(), move |range, _, _| {
                    range
                        .map(|index| {
                            let (row, node, current) = &rows[index];
                            let key = row.key.clone();
                            let view = view.clone();
                            row_item(
                                index,
                                row,
                                node.as_ref(),
                                &states[index],
                                (*current, *current && ring),
                                now_ms,
                                &theme,
                            )
                            .on_click(move |_, window, cx| {
                                view.update(cx, |this, cx| {
                                    window.focus(&this.runs.list_focus.clone(), cx);
                                    this.pick(Some(key.clone()), window, cx);
                                });
                            })
                        })
                        .collect::<Vec<_>>()
                })
                .track_scroll(&self.runs.list)
                .flex_1()
                .min_h_0()
                .py_1()
                .into_any_element()
            }
        };
        let answered = self.runs.answered.len();
        let mut count = if self.queue {
            let waiting = shown
                .rows
                .iter()
                .filter(|row| self.runs.ask_open(&shown.open, row.ask.as_ref()))
                .count();
            tr!("{count} waiting", count = waiting)
        } else {
            format!(
                "{} · {}",
                crate::i18n::counted(shown.rows.len(), "{n} run", "{n} runs"),
                tr!("{count} waiting on you", count = shown.waiting)
            )
        };
        if answered > 0 {
            count.push_str(" · ");
            count.push_str(&tr!("{count} answered", count = answered));
        }
        let skipped = (!self.queue && shown.skipped > 0).then(|| {
            let label = if self.runs.show_skipped {
                t("Hide skipped").to_owned()
            } else {
                tr!("Show {count} skipped", count = shown.skipped)
            };
            ghost_button("workflow-skipped", None, Some(label.into()), 24., theme).on_click(
                cx.listener(|this, _, _, cx| {
                    this.runs.show_skipped = !this.runs.show_skipped;
                    this.runs_changed(cx);
                }),
            )
        });
        div()
            .flex()
            .flex_none()
            .flex_col()
            .w(width)
            .min_h_0()
            .border_r_1()
            .border_color(theme.border)
            .child(self.filter_bar(shown, theme, window, cx))
            .child(
                div()
                    .id("workflow-run-list")
                    .track_focus(&self.runs.list_focus)
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .child(body),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_3()
                    .border_t_1()
                    .border_color(theme.border)
                    .px_3()
                    .py(dp(6.))
                    .child(
                        xs(theme.muted_foreground)
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(count),
                    )
                    .children(skipped),
            )
            .into_any_element()
    }

    fn row_state(&self, row: &InboxRow, shown: &Shown) -> RowState {
        let key = row.ask.as_ref().map_or("", |ask| ask.key.as_str());
        RowState {
            answered: self.runs.answer_to(key).map(str::to_owned).or_else(|| {
                (shown.closed.as_ref() == Some(&row.key)).then(|| t("Closed elsewhere").into())
            }),
            pending: self.runs.pending.get(key).cloned(),
            failed: self.runs.errors.contains_key(key),
            asks: self.runs.ask_open(&shown.open, row.ask.as_ref()),
            kind: self.runs.kind_label(
                row.ask
                    .as_ref()
                    .map_or("", |ask| ask.question.kind.as_str()),
            ),
        }
    }

    /// The picked row's detail: its question with the decision, or its run.
    fn row_detail(
        &mut self,
        row: &InboxRow,
        shown: &Shown,
        width: gpui_kit::Pixels,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (in_app, external) = self.links(row);
        let actions: Vec<AnyElement> = (!in_app.is_empty())
            .then(|| kbd("L", theme).into_any_element())
            .into_iter()
            .chain(
                external
                    .iter()
                    .enumerate()
                    .map(|(index, (label, url))| external_link(index, label, url, theme)),
            )
            .collect();
        let viewer = self
            .runs
            .linked
            .clone()
            .map(|linked| self.linked_viewer(linked, row, theme, cx));
        let node = shown.node(&row.run_id);
        let run_shown = row.ask.is_none() || self.runs.run_open;
        let feed = run_shown.then(|| match node {
            None => div()
                .p_4()
                .child(xs(theme.muted_foreground).child(t("Loading the run…")))
                .into_any_element(),
            Some(node) => {
                let context = row
                    .ask
                    .as_ref()
                    .map(|ask| self.run_context(ask, node, theme, cx));
                let parent = node.run.parent_run_id.as_ref().and_then(|id| {
                    shown.node(id).map(|parent| parent.run.clone()).or_else(|| {
                        match self.runs.details.get(id) {
                            Some(Ok(detail)) => Some(detail.run.clone()),
                            _ => None,
                        }
                    })
                });
                self.run_feed(node, parent, context, actions, width, theme, cx)
            }
        });
        let layer = feed.map(|feed| {
            div()
                .id("workflow-run")
                .track_focus(&self.runs.layer_focus)
                .absolute()
                .inset_0()
                .bg(theme.background)
                .overflow_y_scroll()
                .track_scroll(&self.runs.layer_scroll)
                .child(feed)
        });
        let Some(ask) = &row.ask else {
            return div()
                .relative()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .children(layer)
                .children(viewer)
                .into_any_element();
        };
        let steps = match self.runs.details.get(&ask.question.run_id) {
            Some(Ok(detail)) => detail.steps.as_slice(),
            _ => &[],
        };
        let question = div()
            .id("workflow-question")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.runs.detail_scroll)
            .child(
                div()
                    // `max-w-[72ch]` of the 16px body font.
                    .max_w(dp(733.))
                    .px_4()
                    .py_3()
                    .child(
                        sm(theme.foreground)
                            .font_weight(FontWeight::MEDIUM)
                            .child(ask.view.title.clone()),
                    )
                    .children(ask.view.body.as_ref().map(|body| {
                        div().mt(dp(6.)).child(prose(
                            format!("workflow-body-{}", ask.key),
                            body,
                            theme,
                        ))
                    }))
                    .children(evidence(steps, theme)),
            );
        let header = (!self.runs.run_open)
            .then(|| self.question_header(row, ask, &in_app, &external, theme, cx));
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .children(header)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(question)
                    .children(layer)
                    .children(viewer),
            )
            .child(self.decision(row, ask, shown, width, theme, window, cx))
            .into_any_element()
    }

    fn question_header(
        &self,
        row: &InboxRow,
        ask: &Ask,
        in_app: &[Subject],
        external: &[(String, String)],
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let muted = theme.muted_foreground;
        let links = (!in_app.is_empty() || !external.is_empty()).then(|| {
            div()
                .mt(dp(6.))
                .flex()
                .flex_wrap()
                .items_center()
                .gap(dp(6.))
                .children(in_app.iter().enumerate().map(|(index, reference)| {
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(self.reference_chip(reference, false, theme, cx))
                        .when(index == 0, |chip| chip.child(kbd("L", theme)))
                }))
                .children(
                    external
                        .iter()
                        .enumerate()
                        .map(|(index, (label, url))| external_link(index, label, url, theme)),
                )
        });
        div()
            .flex()
            .flex_none()
            .items_start()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .px_4()
            .py(dp(10.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        sm(theme.foreground)
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(row.title()),
                    )
                    .child(
                        div()
                            .mt(dp(2.))
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_x_2()
                            .child(
                                xs(theme.foreground.opacity(0.8))
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(self.runs.kind_label(&ask.question.kind)),
                            )
                            .children(
                                row.run
                                    .as_ref()
                                    .map(|run| xs(muted).child(run.workflow.clone())),
                            )
                            .child(
                                xs(muted).child(tr!("asked {}", _ = ago(&ask.question.asked_at))),
                            ),
                    )
                    .children(links),
            )
            .child(
                compact_ghost(
                    "workflow-open-run",
                    Some("panels-top-left"),
                    t("Open run"),
                    Some("O"),
                    theme,
                )
                .on_click(cx.listener(|this, _, window, cx| this.toggle_run(window, cx))),
            )
            .into_any_element()
    }

    /// `RunContext`: the way back to the decision, and the question above its run.
    fn run_context(
        &self,
        ask: &Ask,
        node: &Node,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let muted = theme.muted_foreground;
        let asks = (ask.view.title.trim() != node.run.title.trim()).then(|| ask.view.title.clone());
        div()
            .mb(dp(8.))
            .flex()
            .flex_col()
            .gap(dp(2.))
            .child(
                div().ml(dp(-10.)).flex().child(
                    compact_ghost(
                        "workflow-back",
                        Some("arrow-left"),
                        t("Back to decision"),
                        Some("Esc"),
                        theme,
                    )
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_run(window, cx))),
                ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_x(dp(6.))
                    .child(
                        xs(theme.warning_foreground)
                            .font_weight(FontWeight::MEDIUM)
                            .child(self.runs.kind_label(&ask.question.kind)),
                    )
                    .children(asks.map(|asks| xs(theme.foreground.opacity(0.8)).child(asks)))
                    .child(xs(muted).child("·"))
                    .child(xs(muted).child(tr!("asked {}", _ = ago(&ask.question.asked_at)))),
            )
            .into_any_element()
    }

    /// `LinkedViewer`: a linked item over what it belongs to, with the way back above it.
    fn linked_viewer(
        &self,
        linked: Linked,
        row: &InboxRow,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let back = if self.runs.run_open || row.ask.is_none() {
            t("Back to run")
        } else {
            t("Back to question")
        };
        let page = linked.reference.clone().filter(Subject::has_page);
        let url = linked
            .reference
            .as_ref()
            .and_then(|reference| reference.url.clone());
        let body = match (linked.view, &linked.reference) {
            (Some(view), _) => view.into_any_element(),
            (None, Some(reference)) => super::feed::reference_card(reference, theme),
            (None, None) => div().into_any_element(),
        };
        div()
            .id("workflow-linked")
            .track_focus(&self.runs.layer_focus)
            .absolute()
            .inset_0()
            .occlude()
            .flex()
            .flex_col()
            .bg(theme.background)
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_1()
                    .h(dp(36.))
                    .border_b_1()
                    .border_color(theme.border)
                    .px_2()
                    .child(
                        compact_ghost(
                            "workflow-linked-back",
                            Some("arrow-left"),
                            back,
                            Some("Esc"),
                            theme,
                        )
                        .on_click(cx.listener(|this, _, window, cx| this.close_linked(window, cx))),
                    )
                    .child(div().flex_1())
                    .children(page.map(|reference| {
                        ghost_button("workflow-linked-page", Some("maximize-2"), None, 24., theme)
                            .tip(t("Open on its own page"))
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(WorkflowsEvent::OpenPage(reference.clone()));
                            }))
                    }))
                    .children(url.map(|url| {
                        ghost_button(
                            "workflow-linked-web",
                            Some("external-link"),
                            None,
                            24.,
                            theme,
                        )
                        .on_click(move |_, _, cx| cx.open_url(&url))
                    })),
            )
            .child(div().flex().flex_col().flex_1().min_h_0().child(body))
            .into_any_element()
    }

    /// The choices, the reason and the line that says what a key does next.
    #[allow(clippy::too_many_arguments)]
    fn decision(
        &self,
        row: &InboxRow,
        ask: &Ask,
        shown: &Shown,
        width: gpui_kit::Pixels,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let muted = theme.muted_foreground;
        let panel = div()
            .flex_none()
            .border_t_1()
            .border_color(theme.border)
            .bg(theme.card)
            .px_4()
            .py_3();
        if let Some(answer) = self.runs.answer_to(&ask.key) {
            return panel
                .child(
                    sm(theme.foreground)
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(icon("check", dp(16.), success()))
                        .child(tr!("Answered {}. The run goes on without you.", _ = answer)),
                )
                .into_any_element();
        }
        if !shown.open.contains(&ask.key) {
            return panel
                .child(sm(muted).child(
                    t("This question was closed somewhere else, so nothing here can answer it. Press J for the next one."),
                ))
                .into_any_element();
        }
        let pending = self.runs.pending.get(&ask.key);
        let armed = self
            .runs
            .armed
            .as_ref()
            .filter(|(key, _)| *key == ask.key)
            .and_then(|(_, value)| {
                ask.view
                    .choices
                    .iter()
                    .find(|choice| choice.value == *value)
            });
        // `repeat(auto-fit, minmax(11rem, 1fr))` with 8px gaps in the padded pane.
        let inner = f32::from(width) - 33.;
        let fit = (((inner + 8.) / 184.).floor() as usize).max(1);
        let columns = fit.min(ask.view.choices.len().max(1)) as u16;
        let choices = ask.view.choices.iter().enumerate().map(|(index, choice)| {
            let on = armed.is_some_and(|armed| armed.value == choice.value);
            let (hover_border, hover_bg) =
                (theme.foreground.opacity(0.25), fade(theme.accent, 0.5));
            let (row, option) = (row.clone(), choice.clone());
            div()
                .id(("workflow-choice", index))
                .flex()
                .flex_col()
                .items_start()
                .gap(dp(2.))
                .rounded(radius())
                .border_1()
                .px(dp(10.))
                .py_2()
                .map(|button| {
                    if on {
                        button
                            .border_color(theme.primary)
                            .bg(theme.primary.opacity(0.08))
                            .child(
                                div()
                                    .absolute()
                                    .inset(dp(-2.))
                                    .rounded(dp(9.))
                                    .border_1()
                                    .border_color(theme.primary),
                            )
                            .relative()
                    } else {
                        button.border_color(theme.border)
                    }
                })
                .when(pending.is_some(), |button| button.opacity(0.6))
                .when(pending.is_none(), |button| {
                    button
                        .cursor_pointer()
                        .when(!on, |button| {
                            button.hover(move |style| style.border_color(hover_border).bg(hover_bg))
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.submit(&row, &option, window, cx);
                        }))
                })
                .child(
                    div()
                        .flex()
                        .w_full()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex()
                                .flex_none()
                                .items_center()
                                .justify_center()
                                .h(dp(20.))
                                .min_w(dp(20.))
                                .px(dp(5.))
                                .rounded(dp(4.))
                                .border_1()
                                .border_b_2()
                                .border_color(theme.foreground.opacity(0.15))
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(muted)
                                .child((index + 1).to_string()),
                        )
                        .child(
                            sm(theme.foreground)
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .font_weight(FontWeight::MEDIUM)
                                .child(choice.value.clone()),
                        )
                        .when(pending == Some(&choice.value), |line| {
                            line.child(icon("loader-circle", dp(14.), muted))
                        }),
                )
                .children(
                    choice
                        .description
                        .as_ref()
                        .map(|text| xs(muted).line_clamp(2).text_ellipsis().child(text.clone())),
                )
        });
        let reason = self.runs.reason.as_ref().map(|(_, input)| {
            let focused = input.focus_handle(cx).is_focused(window);
            let input = input.clone();
            div()
                .mt_2()
                .rounded(radius())
                .border_1()
                .border_color(theme.input)
                .bg(field_bg(theme))
                .shadow(shadow_xs(theme))
                .text_sm()
                .line_height(dp(20.))
                .when(pending.is_some(), |field| field.opacity(0.64))
                .when(focused, |field| focus_ring(field, theme))
                .relative()
                .when(input.read(cx).value().is_empty(), |field| {
                    field.child(crate::ui::textarea_hint(
                        t("Reason (r). Goes with whichever answer you pick."),
                        9.,
                        3.,
                        theme,
                    ))
                })
                .child(crate::ui::resizable(
                    "workflow-reason-resize",
                    (46., 254.),
                    move |height| {
                        Textarea::new(&input)
                            .appearance(false)
                            .small()
                            .px(px(1.))
                            .py(px(1.))
                            .when_some(height, Textarea::h)
                            .into_any_element()
                    },
                ))
        });
        let typing = self
            .runs
            .reason
            .as_ref()
            .is_some_and(|(_, input)| input.focus_handle(cx).is_focused(window));
        let hint = div().mt_2().flex().min_h(dp(20.)).items_center().gap_2();
        let hint = if let Some(choice) = pending {
            hint.child(xs(muted).child(tr!("Sending {}…", _ = choice)))
        } else if let Some(error) = self.runs.errors.get(&ask.key) {
            hint.child(xs(theme.error_foreground).child(tr!(
                "Not answered: {}. Nothing changed; try again.",
                _ = error
            )))
        } else if let Some(choice) = armed {
            let written = self
                .runs
                .reasons
                .get(&ask.key)
                .is_some_and(|reason| !reason.trim().is_empty());
            let needs = choice.require_reason && !written;
            hint.child(xs(theme.foreground).child(if needs {
                tr!("{} needs a reason. Write it, then press", _ = choice.value)
            } else {
                tr!("Answer {}? Press", _ = choice.value)
            }))
            .child(kbd(
                match (needs || typing, cfg!(target_os = "macos")) {
                    (false, _) => "Enter",
                    (true, true) => "⌘ Enter",
                    (true, false) => "Ctrl Enter",
                },
                theme,
            ))
            .child(
                ghost_button(
                    "workflow-disarm",
                    None,
                    Some(t("Cancel").into()),
                    24.,
                    theme,
                )
                .gap(dp(6.))
                .child(kbd("Esc", theme))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.runs.armed = None;
                    cx.notify();
                })),
            )
        } else if self.runs.area(window, cx) == Area::Field {
            hint.child(xs(muted).child(t("Click a choice, or press Esc and pick with a number.")))
        } else {
            hint.child(xs(muted).child(t(
                "Pick with a number, then confirm with Enter, or click a choice.",
            )))
        };
        panel
            .child(div().grid().grid_cols(columns).gap_2().children(choices))
            .children(reason)
            .child(hint)
            .into_any_element()
    }

    /// `ShortcutLegend`: the keys that work where focus is now, and only those.
    fn legend(
        &self,
        area: Area,
        deciding: bool,
        has_links: bool,
        asks: bool,
        theme: &Theme,
    ) -> AnyElement {
        let mut hints: Vec<(&[&'static str], &'static str)> = Vec::new();
        match area {
            Area::Layer => {
                let back = if self.runs.linked.is_some() && (self.runs.run_open || !asks) {
                    t("back to the run")
                } else if self.runs.run_open && asks {
                    t("back to the decision")
                } else {
                    t("back to the list")
                };
                hints.extend([
                    (&["↑", "↓"][..], "scroll"),
                    (&["J", "K"][..], "move"),
                    (&["Esc"][..], back),
                ]);
            }
            Area::Field => hints.push((&["Esc"], t("back to the list"))),
            Area::Widget => {}
            Area::Page => hints.push((&["J", "K"], "move")),
            Area::List => {
                hints.push((&["J", "K"], "move"));
                if deciding {
                    hints.extend([
                        (&["1–9"][..], t("pick a choice")),
                        (&["Enter"][..], "confirm"),
                        (&["Esc"][..], "cancel"),
                    ]);
                }
                if has_links {
                    hints.push((&["L"], t("open linked item")));
                }
                if deciding {
                    hints.push((&["R"], "reason"));
                }
                hints.push((
                    &["O"],
                    if deciding {
                        t("open run")
                    } else {
                        t("read the run")
                    },
                ));
                hints.push((&["/"], "filter"));
            }
        }
        div()
            .flex()
            .flex_none()
            .flex_wrap()
            .items_center()
            .gap_x_4()
            .gap_y_1()
            .border_t_1()
            .border_color(theme.border)
            .px_3()
            .py(dp(6.))
            // One row of `Kbd`s, kept while no key applies so the page above does not jump.
            .min_h(dp(33.))
            .children(hints.into_iter().map(|(keys, label)| {
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .children(keys.iter().map(|key| kbd(*key, theme)))
                    .child(xs(theme.muted_foreground).child(label))
            }))
            .into_any_element()
    }

    pub(super) fn stop_run(&mut self, run_id: &str, title: &str, cx: &mut Context<Self>) {
        let (title, description) = crate::i18n::question(&tr!(
            "Cancel {title}? Its agents stop and the run cannot be resumed.",
            title
        ));
        cx.emit(WorkflowsEvent::Confirm {
            title: title.into(),
            description: description.into(),
            action: super::Pending::Cancel(run_id.to_owned()),
        });
    }

    /// Resumes or cancels a run; a refusal is told in a toast.
    pub(super) fn act_on_run(
        &mut self,
        method: &'static str,
        run_id: String,
        failure: &'static str,
        cx: &mut Context<Self>,
    ) {
        if std::mem::replace(&mut self.runs.busy, true) {
            return;
        }
        self.rpc(
            method,
            json!({"runId": run_id}),
            cx,
            move |this, result, cx| {
                this.runs.busy = false;
                if let Err(error) = result {
                    use crate::toast::{Kind, Toast};
                    crate::toast::show(Toast::new(Kind::Error, failure).description(error), cx);
                }
            },
        );
        cx.notify();
    }
}

/// The keys a page scrolls by, applied to the detail.
fn scroll_by_key(handle: &ScrollHandle, key: &str, shift: bool) {
    let page = handle.bounds().size.height * 0.9;
    let max = handle.max_offset().y;
    let mut offset = handle.offset();
    let by = match key {
        "down" => dp(40.),
        "up" => dp(-40.),
        "pageup" => -page,
        "space" if shift => -page,
        "home" => -max,
        "end" => max,
        _ => page,
    };
    offset.y = (offset.y - by).clamp(-max, px(0.));
    handle.set_offset(offset);
}

struct RowState {
    answered: Option<String>,
    pending: Option<String>,
    failed: bool,
    asks: bool,
    kind: String,
}

/// `InboxRowItem`: what it is, its title, its run's progress, where it stands and since when.
fn row_item(
    index: usize,
    row: &InboxRow,
    node: Option<&Node>,
    state: &RowState,
    (current, ring): (bool, bool),
    now_ms: i64,
    theme: &Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let muted = theme.muted_foreground;
    let hover = fade(theme.accent, 0.5);
    let done = state.answered.is_some();
    let mark = if done {
        icon("check", dp(14.), success())
    } else if state.pending.is_some() {
        icon("loader-circle", dp(14.), muted)
    } else {
        icon(row.glyph(), dp(14.), muted)
    };
    let (phase, ink, since) = match node {
        Some(node) if !done && state.pending.is_none() && !state.asks => {
            let (text, tone, since) = run_phase(node, now_ms);
            (text, tone_text(tone, theme), since)
        }
        _ => {
            let since = row
                .ask
                .as_ref()
                .map(|ask| ask.question.asked_at.clone())
                .or_else(|| row.run.as_ref().map(|run| run.updated_at.clone()))
                .unwrap_or_default();
            let ink = if state.failed {
                theme.error_foreground
            } else if state.asks && state.pending.is_none() {
                theme.warning_foreground
            } else {
                muted
            };
            let text = state
                .answered
                .clone()
                .or_else(|| state.pending.clone())
                .unwrap_or_else(|| state.kind.clone());
            (text, ink, since)
        }
    };
    div()
        .id(("workflow-row", index))
        .relative()
        .flex()
        .w_full()
        .h(dp(ROW))
        .items_center()
        .gap_2()
        .border_l_2()
        .pl(dp(10.))
        .pr_3()
        .cursor_pointer()
        .map(|item| {
            if current {
                item.border_color(theme.primary).bg(theme.accent)
            } else {
                item.border_color(gpui_kit::transparent_black())
                    .hover(move |style| style.bg(hover))
            }
        })
        .when(ring, |item| {
            item.child(
                div()
                    .absolute()
                    .inset_0()
                    .border_1()
                    .border_color(theme.ring),
            )
        })
        .child(mark)
        .child(
            sm(if done { muted } else { theme.foreground })
                .flex_1()
                .min_w_0()
                .truncate()
                .when(done, Styled::line_through)
                .child(row.title()),
        )
        .children(node.map(|node| run_track(node, theme)))
        .child(xs(ink).w(dp(112.)).flex_none().truncate().child(phase))
        .child(
            xs(muted)
                .w(dp(64.))
                .flex_none()
                .text_right()
                .whitespace_nowrap()
                .child(ago(&since)),
        )
}

/// `Evidence`: what the run did before it asked, one line per step.
fn evidence(steps: &[model::Step], theme: &Theme) -> Option<AnyElement> {
    let steps: Vec<_> = steps.iter().filter(|step| step.kind != "ask").collect();
    if steps.is_empty() {
        return None;
    }
    let muted = theme.muted_foreground;
    Some(
        div()
            .mt_4()
            .border_t_1()
            .border_color(theme.border)
            .pt_3()
            .child(
                xs(muted)
                    .font_weight(FontWeight::MEDIUM)
                    .child(t("What the run did")),
            )
            .child(
                div()
                    .mt(dp(6.))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(steps.into_iter().map(|step| {
                        let said = step.said.clone().unwrap_or_else(|| {
                            let lines: Vec<_> = model::result_lines(&step.result)
                                .iter()
                                .map(model::ResultLine::text)
                                .collect();
                            lines.join(", ")
                        });
                        let said = if said.is_empty() {
                            step.status.clone()
                        } else {
                            said
                        };
                        let ink = if step.status == "failed" {
                            theme.error_foreground
                        } else {
                            theme.foreground
                        };
                        div()
                            .flex()
                            .min_w_0()
                            .gap_2()
                            .child(
                                xs(ink)
                                    .w(dp(96.))
                                    .flex_none()
                                    .truncate()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(step.name.clone()),
                            )
                            .child(xs(muted).flex_1().min_w_0().truncate().child(said))
                    })),
            )
            .into_any_element(),
    )
}
