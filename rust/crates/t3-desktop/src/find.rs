//! Find in the open thread (`ThreadFindBar.tsx`, `useThreadFind.ts`). The server counts the
//! matches in the text the chat renders; each row finds the same ones in what it draws, paints
//! them, and tells where the selected one is.

mod paint;
mod query;

use std::rc::Rc;
use std::time::Duration;

use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext as _, Context, Entity, InteractiveElement, IntoElement, ListOffset,
    ParentElement, Render, StatefulInteractiveElement, Styled, Subscription, Task, Window, div, px,
};
use serde_json::{Value, json};
use t3_client::t3_protocol::common::ThreadId;
use t3_client::t3_protocol::plan;
use t3_client::t3_protocol::thread::{ProjectedTurnItem, TurnItem, TurnItemBody};

use paint::Spot;
pub use paint::{Painting, Within, card_text, is_selected, message_text, tint};
use query::Query;

use crate::i18n::t;
use crate::palette::FindAt;
use crate::prefs::dp;
use crate::session::{Session, ThreadModel};
use crate::timeline::Row;
use crate::ui::{Tipped as _, theme};

/// `useDebouncedValue(normalizedQuery, 100)`.
const DEBOUNCE: Duration = Duration::from_millis(100);
/// How long after a change of the thread its matches are counted again.
const REFRESH: Duration = Duration::from_millis(300);
/// `FIND_MATCH_VIEW_MARGIN`.
const MARGIN: f32 = 96.;
/// Frames a selected match may take to be laid out before it is given up on.
const REVEAL_FRAMES: u8 = 30;
/// `maxLength`.
const LONGEST: usize = 200;
/// `THREAD_FIND_BAR_RESERVED_HEIGHT`: the bar and the gap below it.
pub const RESERVED: f32 = 36. + 12.;

#[derive(Clone, Debug, PartialEq)]
struct Match {
    entry: String,
    occurrence: usize,
}

/// One entry's stretch of the matches, as `navigation` lists them around the selected one.
struct Stretch {
    entry: String,
    first: usize,
    count: usize,
}

struct Found {
    total: usize,
    index: usize,
    selected: Option<Match>,
    navigation: Vec<Stretch>,
}

impl Found {
    fn read(answer: &Value) -> Self {
        let number = |value: &Value| value.as_u64().unwrap_or(0) as usize;
        let entry = |value: &Value| value["entryId"].as_str().unwrap_or_default().to_owned();
        let selected = &answer["match"];
        Self {
            total: number(&answer["totalMatches"]),
            index: number(&answer["activeIndex"]),
            selected: selected.is_object().then(|| Match {
                entry: entry(selected),
                occurrence: number(&selected["occurrence"]),
            }),
            navigation: answer["navigation"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|stretch| Stretch {
                    entry: entry(stretch),
                    first: number(&stretch["startIndex"]),
                    count: number(&stretch["count"]),
                })
                .collect(),
        }
    }

    /// `stepThreadFindIndex` over the listed stretches; `None` when the next match is not there.
    fn step(&mut self, delta: i64) -> bool {
        let total = i64::try_from(self.total).unwrap_or(i64::MAX);
        let next = (i64::try_from(self.index).unwrap_or(0) + delta).rem_euclid(total);
        let next = usize::try_from(next).unwrap_or(0);
        let Some(stretch) = self
            .navigation
            .iter()
            .find(|stretch| (stretch.first..stretch.first + stretch.count).contains(&next))
        else {
            return false;
        };
        self.selected = Some(Match {
            entry: stretch.entry.clone(),
            occurrence: next - stretch.first,
        });
        self.index = next;
        true
    }
}

pub struct ThreadFind {
    session: Entity<Session>,
    model: Entity<ThreadModel>,
    /// The thread find is open in.
    thread: Option<ThreadId>,
    input: Option<(Entity<InputState>, Subscription)>,
    query: String,
    /// Where the running search starts, and how many matches it steps from there.
    start: Option<Match>,
    /// The text around the match to start at, which tells it from the same words earlier on.
    near: Option<Value>,
    /// The search waits for the thread it was opened with to load.
    waits: bool,
    offset: i64,
    found: Option<Found>,
    failed: bool,
    pending: bool,
    asked: Task<()>,
    refresh: Option<Task<()>>,
    /// The state of the thread the last search saw.
    cursor: u64,
    dark: bool,
    /// What the rows paint, while find is open.
    painting: Option<Rc<Painting>>,
    /// Frames left to bring the selected match into view.
    revealing: u8,
}

pub struct FindChanged;

impl gpui_kit::EventEmitter<FindChanged> for ThreadFind {}

/// Where `query` is in `text`, as find matches it.
pub fn hits(query: &str, text: &str) -> Vec<std::ops::Range<usize>> {
    Query::new(query).hits(text)
}

/// What the server calls a message (`messageId ?? id`).
pub fn entry_id(item: &TurnItem) -> &str {
    match &item.body {
        TurnItemBody::UserMessage { message_id, .. }
        | TurnItemBody::AssistantMessage { message_id, .. } => message_id,
        _ => &item.base.id,
    }
}

impl ThreadFind {
    pub fn new(
        session: Entity<Session>,
        model: Entity<ThreadModel>,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&model, |this, _, cx| this.thread_changed(cx))
            .detach();
        Self {
            session,
            model,
            thread: None,
            input: None,
            query: String::new(),
            start: None,
            near: None,
            waits: false,
            offset: 0,
            found: None,
            failed: false,
            pending: false,
            asked: Task::ready(()),
            refresh: None,
            cursor: 0,
            dark: false,
            painting: None,
            revealing: 0,
        }
    }

    pub fn is_open(&self) -> bool {
        self.thread.is_some()
    }

    /// The matches the rows paint.
    pub fn painting(&self) -> Option<Rc<Painting>> {
        self.painting.clone()
    }

    /// `openThreadFind`: opens find in the shown thread, or refocuses it and searches again from
    /// what is in view.
    pub fn open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(thread) = self.model.read(cx).thread_id.clone() else {
            return;
        };
        if !self.session.read(cx).finds_in_threads() {
            return;
        }
        if self.thread.as_ref() != Some(&thread) {
            self.close(cx);
            self.thread = Some(thread);
            let input = cx.new(|cx| InputState::new(window, cx).placeholder(t("Find in thread")));
            let typed = cx.subscribe(&input, |this, input, event: &InputEvent, cx| match event {
                InputEvent::Change => {
                    let query = input.read(cx).value().to_string();
                    this.type_query(&query, cx);
                }
                InputEvent::PressEnter { shift, .. } => this.step(if *shift { -1 } else { 1 }, cx),
                _ => {}
            });
            self.input = Some((input, typed));
            self.painting = Some(Rc::new(Painting::blank()));
            // Opening find is manual navigation: it releases live follow.
            self.model.update(cx, |model, _| {
                let list = &model.list;
                if list.is_following_tail() {
                    let top = list.logical_scroll_top();
                    list.set_follow_mode(gpui_kit::FollowMode::Normal);
                    list.scroll_to(top);
                }
            });
        } else if !self.query.is_empty() {
            self.start = self.in_view(&self.query, cx);
            self.near = None;
            self.offset = 0;
            self.ask(Duration::ZERO, true, cx);
        }
        if let Some((input, _)) = &self.input {
            input.update(cx, |input, cx| {
                input.focus(window, cx);
                input.select_all(window, cx);
            });
        }
        cx.emit(FindChanged);
        cx.notify();
    }

    /// `findForMessageMatch`: opens find on the words a message was found by.
    pub fn open_at(&mut self, at: &FindAt, window: &mut Window, cx: &mut Context<Self>) {
        self.close(cx);
        self.open(window, cx);
        let Some((input, _)) = &self.input else {
            return;
        };
        input.update(cx, |input, cx| {
            input.set_value(at.query.clone(), window, cx);
            input.select_all(window, cx);
        });
        self.query = at.query.trim().chars().take(LONGEST).collect();
        self.start = at.message.clone().map(|entry| Match {
            entry,
            occurrence: 0,
        });
        self.near.clone_from(&at.near);
        self.waits = self.model.read(cx).detail.is_none();
        if self.waits {
            self.pending = true;
            cx.notify();
        } else {
            self.ask(Duration::ZERO, true, cx);
        }
    }

    pub fn close(&mut self, cx: &mut Context<Self>) {
        if self.thread.take().is_none() {
            return;
        }
        self.input = None;
        self.query.clear();
        self.start = None;
        self.near = None;
        self.waits = false;
        self.offset = 0;
        self.found = None;
        self.failed = false;
        self.pending = false;
        self.asked = Task::ready(());
        self.refresh = None;
        self.painting = None;
        self.revealing = 0;
        cx.emit(FindChanged);
        cx.notify();
    }

    fn type_query(&mut self, typed: &str, cx: &mut Context<Self>) {
        let query: String = typed.trim().chars().take(LONGEST).collect();
        if query == self.query {
            return;
        }
        self.start = self.in_view(&query, cx);
        self.near = None;
        self.waits = false;
        self.query = query;
        self.offset = 0;
        self.found = None;
        self.unpaint();
        if self.query.is_empty() {
            self.pending = false;
            self.failed = false;
            self.asked = Task::ready(());
            cx.notify();
        } else {
            self.ask(DEBOUNCE, true, cx);
        }
    }

    /// Asks the server; `reveal` brings the match it answers with into view.
    fn ask(&mut self, delay: Duration, reveal: bool, cx: &mut Context<Self>) {
        let Some(thread) = self.thread.clone().filter(|_| !self.query.is_empty()) else {
            return;
        };
        self.pending = true;
        self.failed = false;
        self.refresh = None;
        self.cursor = self.content(cx);
        self.dark = theme(cx).is_dark();
        let mut input = json!({
            "threadId": thread,
            "query": self.query,
            "theme": if self.dark { "dark" } else { "light" },
        });
        if let Some(start) = &self.start {
            input["start"] = json!({"entryId": start.entry, "occurrence": start.occurrence});
            if let Some(near) = &self.near {
                input["start"]["near"] = near.clone();
            }
        }
        if self.offset != 0 {
            input["offset"] = json!(self.offset);
        }
        self.asked = cx.spawn(async move |this, cx| {
            if !delay.is_zero() {
                cx.background_executor().timer(delay).await;
            }
            let Ok(answer) = this.update(cx, |this, cx| {
                let session = this.session.read(cx);
                session.send_request(session.current, "orchestration.searchThread", input)
            }) else {
                return;
            };
            let answer = answer.await;
            let _ = this.update(cx, |this, cx| {
                this.pending = false;
                match answer {
                    Ok(answer) => {
                        let found = Found::read(&answer);
                        this.start.clone_from(&found.selected);
                        this.near = None;
                        this.offset = 0;
                        this.found = Some(found);
                        this.show(reveal, cx);
                    }
                    Err(_) => {
                        this.found = None;
                        this.unpaint();
                        this.failed = true;
                        cx.notify();
                    }
                }
                if this.content(cx) != this.cursor {
                    this.refresh_soon(cx);
                }
            });
        });
        cx.notify();
    }

    fn content(&self, cx: &gpui_kit::App) -> u64 {
        let detail = &self.model.read(cx).detail;
        detail.as_ref().map_or(0, |detail| detail.cursor)
    }

    fn thread_changed(&mut self, cx: &mut Context<Self>) {
        let Some(thread) = &self.thread else {
            return;
        };
        if self.model.read(cx).thread_id.as_ref() != Some(thread) {
            self.close(cx);
        } else if self.waits {
            if self.model.read(cx).detail.is_some() {
                self.waits = false;
                self.ask(Duration::ZERO, true, cx);
            }
        } else if !self.pending && !self.query.is_empty() && self.content(cx) != self.cursor {
            self.refresh_soon(cx);
        }
    }

    /// Counts again after the thread changed, keeping the selected match.
    fn refresh_soon(&mut self, cx: &mut Context<Self>) {
        if self.refresh.is_some() {
            return;
        }
        self.refresh = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(REFRESH).await;
            let _ = this.update(cx, |this, cx| {
                // `ask` drops this task, which has nothing left to do.
                if let Some(running) = this.refresh.take() {
                    running.detach();
                }
                if !this.pending {
                    this.ask(Duration::ZERO, false, cx);
                }
            });
        }));
    }

    fn step(&mut self, delta: i64, cx: &mut Context<Self>) {
        let Some(found) = self.found.as_mut().filter(|found| found.total > 0) else {
            return;
        };
        if !self.pending && self.refresh.is_none() && found.step(delta) {
            self.start.clone_from(&found.selected);
            self.show(true, cx);
            return;
        }
        self.offset += delta;
        self.ask(Duration::ZERO, true, cx);
    }

    /// Hands the rows what to paint now.
    fn show(&mut self, reveal: bool, cx: &mut Context<Self>) {
        let selected = self
            .found
            .as_ref()
            .and_then(|found| found.selected.as_ref());
        self.painting = self.painting.take().map(|painting| {
            Rc::new(match selected {
                Some(at) => painting.with(Query::new(&self.query), at.entry.clone(), at.occurrence),
                None => painting.cleared(),
            })
        });
        let selected = selected.cloned();
        if reveal && let Some(at) = selected {
            self.revealing = REVEAL_FRAMES;
            self.unfold(&at, cx);
        }
        cx.notify();
    }

    fn unpaint(&mut self) {
        self.painting = self
            .painting
            .take()
            .map(|painting| Rc::new(painting.cleared()));
    }

    /// The row an entry shows in.
    fn row_of(&self, entry: &str, cx: &gpui_kit::App) -> Option<usize> {
        let model = self.model.read(cx);
        let detail = model.detail.as_ref()?;
        model.rows().iter().position(|row| match row {
            Row::User(item) | Row::Assistant(item) | Row::Plan { item, .. } => {
                entry_id(&detail.rows[*item].item) == entry
            }
            _ => false,
        })
    }

    /// Opens what hides the selected match: its turn's fold, and the plan it is in.
    fn unfold(&self, at: &Match, cx: &mut Context<Self>) {
        let entry = at.entry.as_str();
        let is_shown = self.row_of(entry, cx).is_some();
        let title = self.painting.as_ref();
        self.model.update(cx, |model, cx| {
            if let Some(key) = title.and_then(|title| closed_plan(model, at, title)) {
                model.toggle(key, cx);
            }
            if is_shown {
                let rows = model.detail.as_ref().map(|detail| &detail.rows);
                let sent =
                    rows.and_then(|rows| rows.iter().find(|row| entry_id(&row.item) == entry));
                let closed = sent.and_then(|row| crate::sent_message::closed(model, &row.item));
                if let Some(key) = closed {
                    model.toggle(key, cx);
                }
                return;
            }
            let place = model.detail.as_ref().and_then(|detail| {
                let is_entry = |row: &ProjectedTurnItem| entry_id(&row.item) == entry;
                detail.rows.iter().position(is_entry)
            });
            let fold = place.and_then(|item| model.timeline.fold_over(item));
            if let Some(fold) = fold.map(str::to_owned) {
                model.toggle(fold, cx);
            }
        });
    }

    /// `readThreadFindPosition`: the first match in or below what is in view.
    fn in_view(&self, query: &str, cx: &Context<Self>) -> Option<Match> {
        let model = self.model.read(cx);
        let detail = model.detail.as_ref()?;
        let first = model.list.logical_scroll_top();
        let (entry, own) = model.rows()[first.item_ix.min(model.rows().len())..]
            .iter()
            .enumerate()
            .find_map(|(at, row)| match row {
                Row::User(item) | Row::Assistant(item) | Row::Plan { item, .. } => {
                    Some((entry_id(&detail.rows[*item].item).to_owned(), at == 0))
                }
                Row::Fold {
                    hides,
                    expanded: false,
                    ..
                }
                | Row::Attempt {
                    hides,
                    expanded: false,
                    ..
                } => detail.rows[hides.clone()]
                    .iter()
                    .find(|row| matches!(row.item.body, TurnItemBody::AssistantMessage { .. }))
                    .map(|row| (entry_id(&row.item).to_owned(), false)),
                _ => None,
            })?;
        let top = model.list.viewport_bounds().origin;
        let occurrence = match &self.painting {
            Some(painting) if own && first.offset_in_item > px(0.) => {
                painting.above(&Query::new(query), &entry, top, cx)
            }
            _ => 0,
        };
        Some(Match { entry, occurrence })
    }

    /// Scrolls the selected match into view once its row is laid out.
    fn reveal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.revealing == 0 {
            return;
        }
        self.revealing -= 1;
        let Some(painting) = self.painting.clone() else {
            self.revealing = 0;
            return;
        };
        let list = self.model.read(cx).list.clone();
        let view = list.viewport_bounds();
        let row = self.row_of(painting.entry(), cx);
        let bounds = row.and_then(|row| list.bounds_for_item(row));
        match (row, bounds, painting.place(cx)) {
            (Some(_), Some(bounds), Some(Spot { line, sideways }))
                if bounds.bottom() > view.top() && bounds.top() < view.bottom() =>
            {
                let height = f32::from(line.size.height);
                let margin = MARGIN.min(((f32::from(view.size.height) - height) / 2.).max(0.));
                let above = f32::from(line.top() - view.top()) - margin;
                let below = f32::from(line.bottom() - view.bottom()) + margin;
                let delta = if above < 0. {
                    above
                } else if below > 0. {
                    below.min(above)
                } else {
                    0.
                };
                if delta.abs() >= 1. {
                    list.scroll_by(px(delta));
                }
                if let Some(sideways) = sideways {
                    let area = sideways.bounds();
                    let mut offset = sideways.offset();
                    if line.left() < area.left() {
                        offset.x -= line.left() - area.left() - dp(16.);
                    } else if line.right() > area.right() {
                        offset.x -= line.right() - area.right() + dp(16.);
                    }
                    sideways.set_offset(offset);
                }
                self.revealing = 0;
                self.model.update(cx, |_, cx| cx.notify());
                return;
            }
            // Rows far away are only laid out once scrolled to.
            (Some(row), ..) if self.revealing + 1 == REVEAL_FRAMES => {
                let shown = bounds.is_some_and(|bounds| {
                    bounds.bottom() > view.top() && bounds.top() < view.bottom()
                });
                if !shown {
                    list.scroll_to(ListOffset {
                        item_ix: row,
                        offset_in_item: px(0.),
                    });
                    list.scroll_by(dp(-MARGIN));
                }
            }
            _ => {}
        }
        self.model.update(cx, |_, cx| cx.notify());
        cx.on_next_frame(window, Self::reveal);
    }

    fn label(&self) -> &'static str {
        if self.failed {
            t("Search failed")
        } else if self.pending && self.found.is_none() {
            t("Searching…")
        } else {
            ""
        }
    }

    fn bar(&self, input: &Entity<InputState>, cx: &Context<Self>) -> AnyElement {
        let theme = theme(cx);
        let total = self.found.as_ref().map_or(0, |found| found.total);
        let status = self.label();
        let label = match &self.found {
            _ if self.query.is_empty() => String::new(),
            _ if !status.is_empty() => status.to_owned(),
            Some(found) if found.total > 0 => format!("{}/{}", found.index + 1, found.total),
            _ => "0/0".to_owned(),
        };
        let none = !self.query.is_empty() && status.is_empty() && total == 0;
        crate::preview::find_field(input, theme)
            .occlude()
            .child(
                div()
                    .flex()
                    .flex_none()
                    .justify_center()
                    .min_w(dp(40.))
                    .text_xs()
                    .text_color(if none {
                        theme.destructive
                    } else {
                        theme.muted_foreground
                    })
                    .child(label),
            )
            .when(self.failed, |field| {
                field.child(
                    crate::settings::widgets::ghost_button(
                        "thread-find-retry",
                        None,
                        Some(t("Retry").into()),
                        24.,
                        theme,
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.ask(Duration::ZERO, false, cx))),
                )
            })
            .child(
                crate::preview::find_button("thread-find-previous", "chevron-up", total > 0, theme)
                    .tip(t("Previous match"))
                    .on_click(cx.listener(|this, _, _, cx| this.step(-1, cx))),
            )
            .child(
                crate::preview::find_button("thread-find-next", "chevron-down", total > 0, theme)
                    .tip(t("Next match"))
                    .on_click(cx.listener(|this, _, _, cx| this.step(1, cx))),
            )
            .child(
                crate::preview::find_button("thread-find-close", "x", true, theme)
                    .tip(t("Close find"))
                    .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
            )
            .into_any_element()
    }
}

/// The key that opens the plan `at` is in, when its text is cut short.
fn closed_plan(model: &ThreadModel, at: &Match, painting: &Painting) -> Option<String> {
    let detail = model.detail.as_ref()?;
    let row = detail
        .rows
        .iter()
        .find(|row| entry_id(&row.item) == at.entry)?;
    let key = crate::timeline::plan_key(&row.item);
    if crate::work_log::kind(&row.item) != "proposed_plan" || model.expanded.contains(&key) {
        return None;
    }
    let title = plan::title(crate::plan_card::markdown(&row.item)).unwrap_or_default();
    (at.occurrence >= painting.in_line(&at.entry, &title).1).then_some(key)
}

impl Render for ThreadFind {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.revealing == REVEAL_FRAMES {
            cx.on_next_frame(window, Self::reveal);
        }
        if self.is_open() && !self.pending && self.dark != theme(cx).is_dark() {
            // The colours belong to the theme, and themed pictures can change what is counted.
            self.dark = theme(cx).is_dark();
            self.show(false, cx);
            self.refresh_soon(cx);
        }
        match &self.input {
            Some((input, _)) => self.bar(&input.clone(), cx),
            None => div().into_any_element(),
        }
    }
}
