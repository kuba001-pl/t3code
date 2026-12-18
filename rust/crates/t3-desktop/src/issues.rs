//! The Issues page (`IssuesPage.tsx`, `IssueRow.tsx`, `IssueDetailPanel.tsx`,
//! `IssueCommentComposer.tsx`, `IssueThreadLinks.tsx`): the trackers' issues grouped per tracker,
//! filtered and searched on the server, and the picked issue in a panel beside the list with its
//! description, fields, linked pull requests, activity, state menu, thread link and a comment box.
//!
//! Not ported: saved views (the button shows, its menu is empty), label/assignee/project filters,
//! editing the title, body, labels and assignees, reaction picking, "Load older comments" paging,
//! comment audiences, and the panel's resize handle and tab context menu.

use std::time::Duration;

use gpui_kit::Focusable as _;
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::text::TextView;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext, ClickEvent, Context, ElementId, Entity, FocusHandle, FontWeight, Hsla,
    InteractiveElement, IntoElement, KeyDownEvent, ParentElement, Render, ScrollHandle,
    SharedString, StatefulInteractiveElement, Styled, Subscription, Task, Window, deferred, div,
    px,
};
use serde_json::{Value, json};

use crate::assets::MONO_FONT;
use crate::bridge;
use crate::session::Session;
use crate::settings::widgets::{fade, field_bg, shadow_xs};
use crate::theme::{RADIUS, RADIUS_2XL, TOPBAR_HEIGHT, Theme};
use crate::ui::{icon, popup, theme, tip};

const PAGE_SIZE: u64 = 50;
/// The list keeps this much width when the panel opens (`RightPanelTabs` clamps to it).
const LIST_MIN_WIDTH: f32 = 360.;

/// A picked issue (`IssueRef` with its host): what the panel reads.
#[derive(Clone, Debug, PartialEq)]
struct IssueRef {
    project_id: String,
    tracker: String,
    host: String,
    scope: String,
    key: String,
}

impl IssueRef {
    fn of(entry: &Value) -> Option<Self> {
        Some(Self {
            project_id: entry["projectId"].as_str()?.to_owned(),
            tracker: entry["tracker"].as_str()?.to_owned(),
            host: entry["host"].as_str().unwrap_or_default().to_owned(),
            scope: entry["scope"].as_str()?.to_owned(),
            key: entry["key"].as_str()?.to_owned(),
        })
    }

    fn input(&self) -> Value {
        let mut input = json!({
            "projectId": self.project_id,
            "tracker": self.tracker,
            "scope": self.scope,
            "key": self.key,
        });
        if !self.host.is_empty() {
            input["host"] = json!(self.host);
        }
        input
    }
}

/// What a menu row does when picked.
type Pick = Box<dyn Fn(&mut IssuesView, &mut Context<IssuesView>)>;

#[derive(Clone, Copy, PartialEq)]
enum Menu {
    Sort,
    Filters,
    Views,
    Host,
    State,
}

pub struct IssuesView {
    session: Entity<Session>,
    search: Entity<InputState>,
    /// The search the list was read with (`useDebouncedValue(q, 300)`).
    query: String,
    debounce: Option<Task<()>>,
    /// `status`: open, closed or all.
    state: &'static str,
    /// `who`: all, assigned, authored or mentioned.
    who: &'static str,
    /// `order`: updated or created.
    order: &'static str,
    host: Option<String>,
    answer: Option<Value>,
    loading: bool,
    error: Option<String>,
    list_task: Option<Task<()>>,
    menu: Option<Menu>,
    menu_focus: FocusHandle,
    over_trigger: bool,
    selected: Option<IssueRef>,
    panel_open: bool,
    detail: Option<Value>,
    detail_loading: bool,
    detail_error: Option<String>,
    detail_task: Option<Task<()>>,
    description_open: bool,
    linked_open: bool,
    activity_open: bool,
    linked_threads: usize,
    comment: Entity<TextareaState>,
    sending: bool,
    picker: Option<Entity<InputState>>,
    list_scroll: ScrollHandle,
    detail_scroll: ScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl IssuesView {
    pub fn new(session: Entity<Session>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search issues"));
        let comment = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 9)
                .submit_on_enter(true)
                .placeholder("Leave a comment")
        });
        let subscriptions = vec![
            cx.subscribe(&search, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.debounce_query(cx);
                } else if matches!(event, InputEvent::PressEnter { .. }) {
                    this.query = this.search.read(cx).value().trim().to_owned();
                    this.load(cx);
                }
            }),
            cx.subscribe_in(
                &comment,
                window,
                |this, _, event: &InputEvent, window, cx| match event {
                    InputEvent::PressEnter { shift: false, .. } => this.send_comment(window, cx),
                    InputEvent::Change => cx.notify(),
                    _ => {}
                },
            ),
        ];
        let mut this = Self {
            session,
            search,
            query: String::new(),
            debounce: None,
            state: "open",
            who: "all",
            order: "updated",
            host: None,
            answer: None,
            loading: false,
            error: None,
            list_task: None,
            menu: None,
            menu_focus: cx.focus_handle(),
            over_trigger: false,
            selected: None,
            panel_open: false,
            detail: None,
            detail_loading: false,
            detail_error: None,
            detail_task: None,
            description_open: true,
            linked_open: true,
            activity_open: true,
            linked_threads: 0,
            comment,
            sending: false,
            picker: None,
            list_scroll: ScrollHandle::new(),
            detail_scroll: ScrollHandle::new(),
            _subscriptions: subscriptions,
        };
        this.load(cx);
        this
    }

    fn debounce_query(&mut self, cx: &mut Context<Self>) {
        self.debounce = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(300))
                .await;
            let _ = this.update(cx, |this, cx| {
                let query = this.search.read(cx).value().trim().to_owned();
                if query != this.query {
                    this.query = query;
                    this.load(cx);
                }
            });
        }));
        cx.notify();
    }

    /// `issues.list` for the current filters (`IssueListInput`).
    pub fn load(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.session.read(cx).client().cloned() else {
            return;
        };
        let mut input = json!({ "state": self.state, "involvement": self.who, "limit": PAGE_SIZE });
        if let Some(host) = &self.host {
            input["host"] = json!(host);
        }
        if !self.query.is_empty() {
            input["query"] = json!(self.query);
        }
        if self.order == "created" {
            input["sort"] = json!("created");
        }
        self.loading = true;
        let request =
            bridge::spawn(async move { client.call::<Value>("issues.list", input).await });
        self.list_task = Some(cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| {
                this.loading = false;
                match result {
                    Some(Ok(answer)) => {
                        this.answer = Some(answer);
                        this.error = None;
                    }
                    Some(Err(error)) => this.error = Some(error.to_string()),
                    None => this.error = Some("The server did not answer.".into()),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn entries(&self) -> Vec<Value> {
        self.answer
            .as_ref()
            .and_then(|answer| answer["entries"].as_array())
            .cloned()
            .unwrap_or_default()
    }

    /// Picks a row: the panel opens on it (`openIssue`).
    #[cfg_attr(not(automation), allow(dead_code))]
    pub fn select_index(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(entry) = self.entries().get(index) {
            self.select(entry.clone(), cx);
        }
    }

    fn select(&mut self, entry: Value, cx: &mut Context<Self>) {
        let Some(reference) = IssueRef::of(&entry) else {
            return;
        };
        self.panel_open = true;
        if self.selected.as_ref() == Some(&reference) {
            cx.notify();
            return;
        }
        self.selected = Some(reference);
        // The list row stands in until the detail answers (`listEntry`).
        self.detail = Some(entry);
        self.detail_error = None;
        self.linked_threads = 0;
        self.detail_scroll = ScrollHandle::new();
        self.load_detail(false, cx);
    }

    fn load_detail(&mut self, refresh: bool, cx: &mut Context<Self>) {
        let (Some(reference), Some(client)) = (
            self.selected.clone(),
            self.session.read(cx).client().cloned(),
        ) else {
            return;
        };
        let mut input = reference.input();
        if refresh {
            input["refresh"] = json!(true);
        }
        let key = json!({
            "tracker": reference.tracker,
            "host": reference.host,
            "scope": reference.scope,
            "key": reference.key,
        });
        self.detail_loading = true;
        let request = bridge::spawn(async move {
            let detail = client.call::<Value>("issues.detail", input).await;
            let threads = client.call::<Value>("issues.linkedThreads", key).await;
            (detail, threads)
        });
        self.detail_task = Some(cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| {
                this.detail_loading = false;
                match result {
                    Some((Ok(detail), threads)) => {
                        this.detail = Some(detail);
                        this.detail_error = None;
                        this.linked_threads = threads
                            .ok()
                            .and_then(|value| value["threads"].as_array().map(Vec::len))
                            .unwrap_or(0);
                    }
                    Some((Err(error), _)) => this.detail_error = Some(error.to_string()),
                    None => this.detail_error = Some("The server did not answer.".into()),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn toggle_menu(&mut self, menu: Menu, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = (self.menu != Some(menu)).then_some(menu);
        if self.menu.is_some() {
            window.focus(&self.menu_focus, cx);
        }
        cx.notify();
    }

    #[cfg_attr(not(automation), allow(dead_code))]
    pub fn automation(
        &mut self,
        verb: &str,
        rest: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match verb {
            "select" => self.select_index(rest.parse().unwrap_or(0), cx),
            "menu" => {
                let menu = match rest {
                    "sort" => Menu::Sort,
                    "filters" => Menu::Filters,
                    "views" => Menu::Views,
                    "host" => Menu::Host,
                    _ => Menu::State,
                };
                self.toggle_menu(menu, window, cx);
            }
            "search" => self.search.update(cx, |search, cx| {
                search.set_value(rest.to_owned(), window, cx);
            }),
            "state" => self.set_state(rest.to_owned(), cx),
            "filter" => {
                self.state = match rest {
                    "closed" => "closed",
                    "all" => "all",
                    _ => "open",
                };
                self.load(cx);
            }
            "comment" => {
                self.comment.update(cx, |input, cx| {
                    input.set_value(rest.to_owned(), window, cx);
                });
                cx.notify();
            }
            "send" => self.send_comment(window, cx),
            "link" => self.open_picker(window, cx),
            "link-pick" => {
                let query = self
                    .picker
                    .as_ref()
                    .map(|input| input.read(cx).value().to_string())
                    .unwrap_or_default();
                if let Some(id) =
                    thread_rows(self.session.read(cx), &query).get(rest.parse().unwrap_or(0))
                {
                    let id = id.0.clone();
                    self.link_thread(id, cx);
                }
            }
            "close" => {
                self.panel_open = false;
                cx.notify();
            }
            _ => {}
        }
    }

    /// `issues.setState` to one of the detail's `states`, then a fresh read.
    fn set_state(&mut self, state: String, cx: &mut Context<Self>) {
        self.menu = None;
        let (Some(reference), Some(client)) = (
            self.selected.clone(),
            self.session.read(cx).client().cloned(),
        ) else {
            return;
        };
        let mut input = reference.input();
        input["state"] = json!(state);
        let request =
            bridge::spawn(async move { client.call::<Value>("issues.setState", input).await });
        cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| match result {
                Some(Ok(detail)) => {
                    if detail.is_object() && detail.get("title").is_some() {
                        this.detail = Some(detail);
                    }
                    this.load_detail(true, cx);
                    this.load(cx);
                }
                Some(Err(error)) => failed("Could not change the state", error.to_string(), cx),
                None => failed("Could not change the state", String::new(), cx),
            });
        })
        .detach();
        cx.notify();
    }

    /// `issues.comment` with the composer's text (`IssueCommentComposer`).
    fn send_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let body = self.comment.read(cx).value().trim().to_owned();
        if body.is_empty() || self.sending {
            return;
        }
        let (Some(reference), Some(client)) = (
            self.selected.clone(),
            self.session.read(cx).client().cloned(),
        ) else {
            return;
        };
        let mut input = reference.input();
        input["body"] = json!(body);
        self.sending = true;
        let request =
            bridge::spawn(async move { client.call::<Value>("issues.comment", input).await });
        cx.spawn_in(window, async move |this, cx| {
            let result = request.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.sending = false;
                match result {
                    Some(Ok(_)) => {
                        this.comment
                            .update(cx, |input, cx| input.set_value("", window, cx));
                        this.load_detail(true, cx);
                    }
                    Some(Err(error)) => failed("Could not post the comment", error.to_string(), cx),
                    None => failed("Could not post the comment", String::new(), cx),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn open_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Search threads or projects..."));
        let handle = input.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
        cx.subscribe(&input, |_, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        })
        .detach();
        self.picker = Some(input);
        cx.notify();
    }

    /// `thread.issue.link` (`source: "manual"`), then the linked-thread count re-reads.
    fn link_thread(&mut self, thread_id: String, cx: &mut Context<Self>) {
        let (Some(reference), Some(detail), Some(client)) = (
            self.selected.clone(),
            self.detail.clone(),
            self.session.read(cx).client().cloned(),
        ) else {
            return;
        };
        let command = json!({
            "type": "thread.issue.link",
            "commandId": uuid_v4(),
            "threadId": thread_id,
            "tracker": reference.tracker,
            "host": reference.host,
            "scope": reference.scope,
            "key": reference.key,
            "projectId": reference.project_id,
            "url": detail["url"],
            "displayKey": detail["displayKey"],
            "title": detail["title"],
            "source": "manual",
            "createdAt": crate::time::iso_from_ms(crate::time::now_ms()),
        });
        self.picker = None;
        let request = bridge::spawn(async move {
            client
                .call::<Value>("orchestration.dispatchCommand", command)
                .await
        });
        cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| match result {
                Some(Ok(_)) => this.load_detail(false, cx),
                Some(Err(error)) => failed("Could not link the issue", error.to_string(), cx),
                None => failed("Could not link the issue", String::new(), cx),
            });
        })
        .detach();
        cx.notify();
    }

    fn panel_width(&self, window: &Window) -> gpui_kit::Pixels {
        let total = window.viewport_size().width;
        let sidebar = crate::theme::SIDEBAR_WIDTH;
        let available = total - sidebar;
        (total / 2.)
            .min(available - px(LIST_MIN_WIDTH))
            .max(px(280.))
    }
}

fn failed(title: &str, detail: String, cx: &mut Context<IssuesView>) {
    let mut toast = crate::toast::Toast::new(crate::toast::Kind::Error, title.to_owned());
    if !detail.is_empty() {
        toast = toast.description(detail);
    }
    crate::toast::show(toast, cx);
    cx.notify();
}

pub(crate) fn uuid_v4() -> String {
    uuid::Uuid::new_v4().to_string()
}

// --- presentation helpers --------------------------------------------------------------------

/// `issueStatePresentation`: open wears the open pull request's ink, closed-as-completed the
/// merged ink, closed any other way the draft's grey.
pub fn state_glyph(state: &Value, theme: &Theme) -> (&'static str, Hsla) {
    let category = state["category"].as_str().unwrap_or("open");
    let reason = state["closeReason"].as_str();
    let (_, ink) = crate::branch_toolbar::pr_state_glyph(
        match (category, reason) {
            ("open", _) => "open",
            (_, Some(reason)) if reason != "completed" => "draft",
            _ => "merged",
        },
        theme,
    );
    let glyph = match (category, reason) {
        ("open", _) => "circle-dot",
        (_, Some(reason)) if reason != "completed" => "circle-slash",
        _ => "circle-check",
    };
    (glyph, ink)
}

/// `PullRequestActorAvatar` without a loadable image: the login's first letter on `bg-muted`.
pub fn avatar(login: &str, size: f32, theme: &Theme) -> gpui_kit::Div {
    let letter = login
        .chars()
        .next()
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "?".into());
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(size))
        .rounded_full()
        .bg(theme.muted)
        .text_size(px(10.))
        .line_height(px(14.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.muted_foreground)
        .child(letter)
}

/// `PullRequestLabelChip`: the label's colour mixed into the surface and the text.
pub fn label_chip(label: &Value, large: bool, theme: &Theme) -> Option<gpui_kit::Div> {
    let name = label["name"].as_str()?.to_owned();
    let color = label["color"]
        .as_str()
        .and_then(|hex| u32::from_str_radix(hex.trim_start_matches('#'), 16).ok());
    let chip = div()
        .flex()
        .flex_none()
        .items_center()
        .rounded(px(4.))
        .border_1()
        .border_color(gpui_kit::transparent_black())
        .font_weight(FontWeight::MEDIUM)
        .whitespace_nowrap()
        .when(large, |chip| {
            chip.h(px(18.)).px(px(3.)).text_xs().line_height(px(16.))
        })
        .when(!large, |chip| {
            chip.h(px(16.))
                .px(px(3.))
                .text_size(px(10.))
                .line_height(px(10.))
        });
    let Some(rgb) = color else {
        return Some(
            chip.bg(theme.muted)
                .text_color(theme.foreground)
                .child(name),
        );
    };
    let label: Hsla = gpui_kit::rgb(rgb).into();
    let dark = theme.is_dark();
    let bg = label.opacity(if dark { 0.12 } else { 0.08 });
    let ink = mix_srgb(label, theme.foreground, if dark { 0.45 } else { 0.3 });
    Some(chip.bg(bg).text_color(ink).child(name))
}

/// `color-mix(in srgb, a p%, b)`.
pub(crate) fn mix_srgb(a: Hsla, b: Hsla, p: f32) -> Hsla {
    let a = a.to_rgb();
    let b = b.to_rgb();
    gpui_kit::Rgba {
        r: a.r * p + b.r * (1. - p),
        g: a.g * p + b.g * (1. - p),
        b: a.b * p + b.b * (1. - p),
        a: 1.,
    }
    .into()
}

/// `Button variant="outline"` at the default size: 32px, 14px medium text, a 16px icon.
pub fn page_button(
    id: impl Into<ElementId>,
    icon_name: &'static str,
    label: Option<&str>,
    theme: &Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let hover = if theme.is_dark() {
        fade(theme.input, 0.64)
    } else {
        theme.accent
    };
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .gap_2()
        .h(px(32.))
        .when(label.is_some(), |button| button.px(px(11.)))
        .when(label.is_none(), |button| button.w(px(32.)))
        .rounded(RADIUS)
        .border_1()
        .border_color(theme.input)
        .bg(field_bg(theme))
        .shadow(shadow_xs(theme))
        .text_sm()
        .line_height(px(20.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.foreground)
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .child(icon(icon_name, px(16.), theme.muted_foreground).mx(px(-2.)))
        .children(label.map(|label| SharedString::from(label.to_owned())))
}

/// A 24px ghost icon button (`size="icon-xs" variant="ghost"`).
pub(crate) fn icon_button(
    id: impl Into<ElementId>,
    icon_name: &'static str,
    label: &'static str,
    theme: &Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let hover = theme.accent;
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(24.))
        .rounded(px(6.))
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .tooltip(tip(label))
        .child(icon(icon_name, px(14.), theme.muted_foreground))
}

pub(crate) fn dot(theme: &Theme) -> gpui_kit::Div {
    div()
        .flex_none()
        .text_color(theme.muted_foreground.opacity(0.5))
        .child("·")
}

/// `PullRequestActorLabel`: avatar, then the login in medium foreground.
pub(crate) fn actor(login: &str, theme: &Theme) -> gpui_kit::Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap(px(6.))
        .child(avatar(login, 16., theme))
        .child(
            div()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child(login.to_owned()),
        )
}

/// `PullRequestMarkdown` renders through the chat's `ChatMarkdown`: the same code cards, file
/// chips and quotes.
pub(crate) fn markdown(id: impl Into<ElementId>, text: &str, theme: &Theme) -> AnyElement {
    div()
        .w_full()
        .min_w_0()
        .text_sm()
        .line_height(px(23.))
        .text_color(theme.foreground.opacity(0.9))
        .child(
            TextView::markdown(id.into(), text.to_owned())
                .style(crate::thread_view::chat_markdown_style(theme))
                .inline_code_style(crate::thread_view::inline_code_style(theme))
                .blockquote_style(crate::thread_view::blockquote_style(theme))
                .markdown_extensions(crate::code_block::extensions())
                .table_actions(crate::table_copy::actions),
        )
        .into_any_element()
}

/// `pullRequestReactionEmoji`.
pub(crate) fn reaction_emoji(content: &str) -> &'static str {
    match content {
        "thumbs-up" => "👍",
        "thumbs-down" => "👎",
        "laugh" => "😄",
        "hooray" => "🎉",
        "confused" => "😕",
        "heart" => "❤️",
        "rocket" => "🚀",
        "eyes" => "👀",
        _ => "•",
    }
}

/// `ReactionBar`: the pills, then the add-reaction pill.
pub(crate) fn reactions(id: &str, list: &Value, theme: &Theme) -> gpui_kit::Div {
    let pill = |key: String| {
        div()
            .id(ElementId::Name(key.into()))
            .flex()
            .flex_none()
            .items_center()
            .gap_1()
            .h(px(24.))
            .px_2()
            .rounded_full()
            .border_1()
            .text_xs()
            .line_height(px(16.))
    };
    let pills = list.as_array().into_iter().flatten().map(|reaction| {
        let reacted = reaction["viewerHasReacted"].as_bool() == Some(true);
        let content = reaction["content"].as_str().unwrap_or_default();
        pill(format!("{id}-{content}"))
            .when(reacted, |pill| {
                pill.border_color(theme.primary.opacity(0.6))
                    .bg(theme.primary.opacity(0.1))
                    .text_color(theme.foreground)
            })
            .when(!reacted, |pill| {
                pill.border_color(theme.border.opacity(0.7))
                    .bg(theme.muted.opacity(0.4))
                    .text_color(theme.muted_foreground)
            })
            .child(reaction_emoji(content))
            .child(reaction["count"].as_u64().unwrap_or(0).to_string())
    });
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_1()
        .children(pills)
        .child(
            pill(format!("{id}-add"))
                .px(px(6.))
                .border_color(theme.border.opacity(0.7))
                .text_color(theme.muted_foreground)
                .cursor_pointer()
                .child(icon("smile-plus", px(14.), theme.muted_foreground)),
        )
}

// --- rendering ---------------------------------------------------------------------------------

impl IssuesView {
    fn header(&self, list_only: bool, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let available = self.selected.is_some();
        let open = self.panel_open;
        let hover = theme.accent;
        div()
            .flex()
            .flex_none()
            .items_center()
            .h(TOPBAR_HEIGHT)
            .px(px(20.))
            .bg(theme.background)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.foreground)
                    .child("Issues"),
            )
            .when(list_only || open, |header| {
                header.child(
                    div()
                        .id("issues-panel-toggle")
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(28.))
                        .rounded(RADIUS)
                        .when(open, |button| button.bg(theme.accent))
                        .when(available, |button| {
                            button
                                .cursor_pointer()
                                .hover(move |style| style.bg(hover))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.panel_open = !this.panel_open;
                                    cx.notify();
                                }))
                        })
                        .tooltip(tip(if available {
                            "Toggle right panel"
                        } else {
                            "Select an issue first"
                        }))
                        .child(icon(
                            "panel-right",
                            px(16.),
                            if available {
                                theme.muted_foreground
                            } else {
                                theme.muted_foreground.opacity(0.5)
                            },
                        )),
                )
            })
    }

    fn toolbar(&self, narrow: bool, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let track = |this: &mut Self, hovered: &bool, cx: &mut Context<Self>| {
            this.over_trigger = *hovered;
            cx.notify();
        };
        let menu_button = |menu: Menu,
                           id: &'static str,
                           icon_name: &'static str,
                           label: String,
                           chevron: bool,
                           cx: &mut Context<Self>| {
            let open = self.menu == Some(menu);
            div()
                .relative()
                .flex_none()
                .child(
                    page_button(id, icon_name, Some(&label), theme)
                        .when(open, |button| button.bg(theme.accent))
                        .when(chevron, |button| {
                            button.child(
                                icon("chevron-down", px(14.), theme.muted_foreground).mx(px(-2.)),
                            )
                        })
                        .on_hover(cx.listener(move |this, hovered, _, cx| track(this, hovered, cx)))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.toggle_menu(menu, window, cx);
                        })),
                )
                .children(open.then(|| {
                    deferred(
                        div()
                            .absolute()
                            .top(px(36.))
                            .left_0()
                            .child(self.menu_popup(menu, theme, cx)),
                    )
                    .with_priority(1)
                }))
        };
        let host_label = self.host.clone().unwrap_or_else(|| "All".into());
        let refresh = page_button("issues-refresh", "refresh-cw", None, theme)
            .tooltip(tip("Refresh issues"))
            .on_click(cx.listener(|this, _, _, cx| this.load(cx)));
        let search = div()
            .flex()
            .items_center()
            .h(px(34.))
            .pl(px(12.))
            .rounded(RADIUS)
            .border_1()
            .border_color(theme.input)
            .bg(field_bg(theme))
            .shadow(shadow_xs(theme))
            .text_sm()
            .child(icon("search", px(16.), theme.muted_foreground))
            .child(
                div().flex_1().min_w_0().child(
                    Input::new(&self.search)
                        .appearance(false)
                        .h(px(32.))
                        .pl(px(4.))
                        .pr(px(11.)),
                ),
            )
            .map(|search| {
                if narrow {
                    search.w_full()
                } else {
                    search.flex_1().min_w(px(192.))
                }
            });
        let mut row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(search);
        row = row
            .child(menu_button(
                Menu::Sort,
                "issues-sort",
                "arrow-down-up",
                "Sort".into(),
                false,
                cx,
            ))
            .child(menu_button(
                Menu::Filters,
                "issues-filters",
                "list-filter",
                "Filters".into(),
                false,
                cx,
            ))
            .child(menu_button(
                Menu::Views,
                "issues-views",
                "bookmark",
                "Views".into(),
                true,
                cx,
            ))
            .child(menu_button(
                Menu::Host,
                "issues-host",
                "plug-2",
                host_label,
                false,
                cx,
            ))
            .child(refresh);
        row
    }

    /// The toolbar's menus (`PullRequestCompactFilterMenu`, `IssueFiltersMenu`, `FilterMenu`).
    fn menu_popup(&self, menu: Menu, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let group = |label: &'static str| {
            div()
                .px_2()
                .py(px(6.))
                .text_xs()
                .line_height(px(16.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.muted_foreground)
                .child(label)
        };
        let item = |id: String,
                    icon_name: &'static str,
                    label: String,
                    checked: bool,
                    cx: &mut Context<Self>,
                    on_pick: Pick| {
            let hover = theme.accent;
            div()
                .id(ElementId::Name(id.into()))
                .flex()
                .items_center()
                .gap_2()
                .h(px(32.))
                .pl_2()
                .pr(px(32.))
                .relative()
                .rounded(px(4.))
                .cursor_pointer()
                .text_sm()
                .text_color(theme.foreground)
                .hover(move |style| style.bg(hover))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.menu = None;
                    on_pick(this, cx);
                    cx.notify();
                }))
                .child(icon(icon_name, px(16.), theme.muted_foreground))
                .child(div().flex_1().whitespace_nowrap().child(label))
                .when(checked, |row| {
                    row.child(div().absolute().right(px(8.)).child(icon(
                        "check",
                        px(16.),
                        theme.foreground,
                    )))
                })
        };
        let body: Vec<AnyElement> = match menu {
            Menu::Sort => vec![
                item(
                    "sort-updated".into(),
                    "clock",
                    "Recently updated".into(),
                    self.order == "updated",
                    cx,
                    Box::new(|this, cx| {
                        this.order = "updated";
                        this.load(cx);
                    }),
                )
                .into_any_element(),
                item(
                    "sort-created".into(),
                    "calendar-arrow-down",
                    "Newest".into(),
                    self.order == "created",
                    cx,
                    Box::new(|this, cx| {
                        this.order = "created";
                        this.load(cx);
                    }),
                )
                .into_any_element(),
            ],
            Menu::Filters => {
                let mut rows = vec![group("State").into_any_element()];
                for (value, label, icon_name) in [
                    ("open", "Open", "circle-dot"),
                    ("closed", "Closed", "circle-check"),
                    ("all", "All", "layers"),
                ] {
                    rows.push(
                        item(
                            format!("state-{value}"),
                            icon_name,
                            label.into(),
                            self.state == value,
                            cx,
                            Box::new(move |this, cx| {
                                this.state = value;
                                this.load(cx);
                            }),
                        )
                        .into_any_element(),
                    );
                }
                rows.push(group("Involvement").into_any_element());
                for (value, label, icon_name) in [
                    ("all", "Everyone", "users"),
                    ("assigned", "Assigned to me", "user-check"),
                    ("authored", "Opened by me", "pen-line"),
                    ("mentioned", "Mentioning me", "at-sign"),
                ] {
                    rows.push(
                        item(
                            format!("who-{value}"),
                            icon_name,
                            label.into(),
                            self.who == value,
                            cx,
                            Box::new(move |this, cx| {
                                this.who = value;
                                this.load(cx);
                            }),
                        )
                        .into_any_element(),
                    );
                }
                rows
            }
            Menu::Views => vec![
                div()
                    .px_2()
                    .py_2()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("No saved views")
                    .into_any_element(),
            ],
            Menu::Host => {
                let mut rows = vec![
                    item(
                        "host-all".into(),
                        "plug-2",
                        "All".into(),
                        self.host.is_none(),
                        cx,
                        Box::new(|this, cx| {
                            this.host = None;
                            this.load(cx);
                        }),
                    )
                    .into_any_element(),
                ];
                let trackers = self
                    .answer
                    .as_ref()
                    .and_then(|answer| answer["trackers"].as_array())
                    .cloned()
                    .unwrap_or_default();
                for tracker in trackers {
                    let host = tracker["host"].as_str().unwrap_or_default().to_owned();
                    let name = tracker_name(tracker["tracker"].as_str().unwrap_or_default());
                    let label = if name.eq_ignore_ascii_case(&host) {
                        host.clone()
                    } else {
                        format!("{name} ({host})")
                    };
                    let checked = self.host.as_deref() == Some(host.as_str());
                    rows.push(
                        item(
                            format!("host-{host}"),
                            tracker_icon(tracker["tracker"].as_str().unwrap_or_default()),
                            label,
                            checked,
                            cx,
                            Box::new(move |this, cx| {
                                this.host = Some(host.clone());
                                this.load(cx);
                            }),
                        )
                        .into_any_element(),
                    );
                }
                rows
            }
            Menu::State => {
                let current = self
                    .detail
                    .as_ref()
                    .and_then(|detail| detail["state"]["name"].as_str())
                    .unwrap_or_default()
                    .to_owned();
                let states = self
                    .detail
                    .as_ref()
                    .and_then(|detail| detail["states"].as_array())
                    .cloned()
                    .unwrap_or_default();
                states
                    .into_iter()
                    .filter(|state| state["name"].as_str() != Some(current.as_str()))
                    .map(|state| {
                        let name = state["name"].as_str().unwrap_or_default().to_owned();
                        let (glyph, ink) = state_glyph(&state, theme);
                        let hover = theme.accent;
                        let pick = name.clone();
                        div()
                            .id(ElementId::Name(format!("state-{name}").into()))
                            .flex()
                            .items_center()
                            .gap_2()
                            .h(px(32.))
                            .px_2()
                            .rounded(px(4.))
                            .cursor_pointer()
                            .text_sm()
                            .text_color(theme.foreground)
                            .hover(move |style| style.bg(hover))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.set_state(pick.clone(), cx);
                            }))
                            .child(icon(glyph, px(14.), ink))
                            .child(name)
                            .into_any_element()
                    })
                    .collect()
            }
        };
        popup(theme)
            .id("issues-menu")
            .track_focus(&self.menu_focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    this.menu = None;
                    cx.notify();
                }
            }))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                if !this.over_trigger {
                    this.menu = None;
                    cx.notify();
                }
            }))
            .p_1()
            .min_w(px(160.))
            .children(body)
            .into_any_element()
    }

    fn list_body(&self, theme: &Theme, now: i64, cx: &mut Context<Self>) -> AnyElement {
        let Some(answer) = &self.answer else {
            return div()
                .px_3()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(if self.error.is_some() {
                    "Issues unavailable"
                } else {
                    "Loading…"
                })
                .into_any_element();
        };
        let trackers = answer["trackers"].as_array().cloned().unwrap_or_default();
        let entries = self.entries();
        if trackers.is_empty() {
            return div()
                .flex()
                .flex_col()
                .items_center()
                .gap_2()
                .py_16()
                .child(icon("circle-dot", px(16.), theme.foreground))
                .child(
                    div()
                        .text_base()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("No trackers to read"),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child("Add a project whose remote is on a supported tracker."),
                )
                .into_any_element();
        }
        let show_tracker = trackers.len() > 1;
        let selected = self.selected.clone();
        let groups = trackers.iter().map(|tracker| {
            let kind = tracker["tracker"].as_str().unwrap_or_default();
            let host = tracker["host"].as_str().unwrap_or_default();
            let name = tracker_name(kind);
            let count = tracker["projectCount"].as_u64().unwrap_or(0);
            let rows: Vec<&Value> = entries
                .iter()
                .filter(|entry| {
                    entry["tracker"] == tracker["tracker"] && entry["host"] == tracker["host"]
                })
                .collect();
            let scopes: std::collections::HashSet<String> = rows
                .iter()
                .filter_map(|row| row["scope"].as_str().map(str::to_lowercase))
                .collect();
            let show_scope = scopes.len() > 1;
            let header = div()
                .flex()
                .min_w_0()
                .items_center()
                .gap(px(6.))
                .px_3()
                .whitespace_nowrap()
                .text_xs()
                .line_height(px(16.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.muted_foreground)
                .child(icon(tracker_icon(kind), px(14.), theme.muted_foreground))
                .child(div().flex_none().child(name.clone()))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_weight(FontWeight::NORMAL)
                        .child(format!(
                            "{}· {}",
                            if name.to_lowercase() != host {
                                format!("· {host} ")
                            } else {
                                String::new()
                            },
                            if count == 1 {
                                "1 project".to_owned()
                            } else {
                                format!("{count} projects")
                            }
                        )),
                );
            let configured = tracker["configured"].as_bool() != Some(false);
            let empty = configured && rows.is_empty();
            let row_elements: Vec<AnyElement> = rows
                .iter()
                .map(|row| {
                    let selected = selected.as_ref().is_some_and(|picked| {
                        IssueRef::of(row).as_ref() == Some(picked) && self.panel_open
                    });
                    self.row(row, selected, show_scope, show_tracker, theme, now, cx)
                })
                .collect();
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(header)
                .when(!configured, |group| {
                    group.child(
                        div()
                            .px_3()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child("This tracker cannot be read right now."),
                    )
                })
                .when(empty, |group| {
                    group.child(
                        div()
                            .px_3()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(if self.query.is_empty() {
                                "No issues under these filters."
                            } else {
                                "Nothing matches that."
                            }),
                    )
                })
                .children(row_elements)
        });
        div()
            .flex()
            .flex_col()
            .gap_6()
            .children(self.error.clone().map(|error| {
                div()
                    .px_3()
                    .py_2()
                    .rounded(RADIUS)
                    .border_1()
                    .border_color(theme.warning.opacity(0.3))
                    .text_xs()
                    .child(format!("{error} Showing the issues that loaded."))
            }))
            .children(groups)
            .into_any_element()
    }

    /// `IssueRow`: glyph, key and title over author, labels and age.
    #[allow(clippy::too_many_arguments)]
    fn row(
        &self,
        entry: &Value,
        selected: bool,
        show_scope: bool,
        show_tracker: bool,
        theme: &Theme,
        now: i64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (glyph, ink) = state_glyph(&entry["state"], theme);
        let key = entry["displayKey"].as_str().unwrap_or_default().to_owned();
        let title = entry["title"].as_str().unwrap_or_default().to_owned();
        let author = entry["author"]["login"]
            .as_str()
            .unwrap_or("ghost")
            .to_owned();
        let assignees: Vec<String> = entry["assignees"]
            .as_array()
            .into_iter()
            .flatten()
            .take(3)
            .filter_map(|a| a["login"].as_str().map(str::to_owned))
            .collect();
        let comments = entry["commentCount"].as_u64().unwrap_or(0);
        let labels = entry["labels"].as_array().cloned().unwrap_or_default();
        let updated = entry["updatedAt"]
            .as_str()
            .map(|at| crate::time::relative_ago(at, now))
            .unwrap_or_default();
        let hover = theme.accent.opacity(0.6);
        let id = format!(
            "issue-{}-{}",
            entry["scope"].as_str().unwrap_or_default(),
            key
        );
        let pick = entry.clone();
        let wide = !self.panel_open;
        let status = div()
            .ml_auto()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(6.))
            .text_size(px(11.))
            .line_height(px(16.))
            .when(!assignees.is_empty(), |status| {
                status.child(
                    div()
                        .flex()
                        .children(assignees.iter().map(|login| avatar(login, 16., theme))),
                )
            })
            .when(comments > 0, |status| {
                status.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(2.))
                        .child(icon("message-square", px(12.), theme.foreground))
                        .child(comments.to_string()),
                )
            });
        let meta = div()
            .flex()
            .min_w_0()
            .items_center()
            .gap(px(6.))
            .overflow_hidden()
            .text_size(px(11.))
            .line_height(px(16.))
            .text_color(theme.muted_foreground)
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_1()
                    .child(avatar(&author, 14., theme))
                    .child(author),
            )
            .when(show_tracker, |meta| {
                meta.child(icon(
                    tracker_icon(entry["tracker"].as_str().unwrap_or_default()),
                    px(12.),
                    theme.muted_foreground,
                ))
            })
            .when(show_scope, |meta| {
                meta.child(
                    div()
                        .truncate()
                        .child(entry["scope"].as_str().unwrap_or_default().to_owned()),
                )
            })
            // `@xl/issue-row-meta:flex`: labels only while the row is wide.
            .when(wide && !labels.is_empty(), |meta| {
                let more = labels.len().saturating_sub(3);
                meta.child(
                    div().flex().min_w_0().items_center().gap_1().children(
                        labels
                            .iter()
                            .take(3)
                            .enumerate()
                            .filter_map(|(index, label)| {
                                label_chip(label, false, theme).map(|chip| {
                                    chip.when(index == 2 && more > 0, |chip| {
                                        chip.child(format!(" +{more}"))
                                    })
                                })
                            }),
                    ),
                )
            })
            .child(
                div()
                    .ml_auto()
                    .flex_none()
                    .whitespace_nowrap()
                    .child(updated),
            );
        div()
            .id(ElementId::Name(id.into()))
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .py(px(10.))
            .rounded(px(6.))
            .cursor_pointer()
            .when(selected, |row| row.bg(theme.accent))
            .when(!selected, |row| row.hover(move |style| style.bg(hover)))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.select(pick.clone(), cx)))
            .child(icon(glyph, px(16.), ink))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .min_w_0()
                            .items_center()
                            .gap(px(6.))
                            .h(px(20.))
                            .child(
                                div()
                                    .flex_none()
                                    .font_family(MONO_FONT)
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(key),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_sm()
                                    .text_color(theme.foreground)
                                    .child(title),
                            )
                            .child(status),
                    )
                    .child(meta),
            )
            .into_any_element()
    }

    /// `RightPanelTabs` with one issue tab, then `IssueDetailPanel`.
    fn panel(
        &self,
        width: gpui_kit::Pixels,
        theme: &Theme,
        now: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let detail = self.detail.clone().unwrap_or(Value::Null);
        let (glyph, ink) = state_glyph(&detail["state"], theme);
        let key = detail["displayKey"].as_str().unwrap_or_default().to_owned();
        let tab = div()
            .flex()
            .items_center()
            .gap_1()
            .h(px(24.))
            .px(px(6.))
            .rounded(px(6.))
            .bg(theme.accent)
            .text_xs()
            .line_height(px(16.))
            .text_color(theme.foreground)
            .child(div().p(px(2.)).child(icon(glyph, px(12.), ink)))
            .child(key.clone());
        let tabs = div()
            .flex()
            .flex_none()
            .items_center()
            .h(TOPBAR_HEIGHT)
            .px_2()
            .child(tab);
        div()
            .relative()
            .flex()
            .flex_col()
            .flex_none()
            .w(width)
            .h_full()
            .border_l_1()
            .border_color(theme.border)
            .bg(theme.background)
            .child(tabs)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .id("issue-detail-scroll")
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.detail_scroll)
                            .pb(px(128.))
                            .child(self.detail_body(&detail, theme, now, cx)),
                    )
                    .child(self.comment_box(&detail, theme, window, cx)),
            )
            .into_any_element()
    }

    fn section(
        &self,
        id: &'static str,
        title: String,
        open: bool,
        theme: &Theme,
        toggle: fn(&mut Self),
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .id(id)
            .flex()
            .items_center()
            .gap(px(6.))
            .h(px(40.))
            .px_4()
            .cursor_pointer()
            .bg(theme.background)
            .text_xs()
            .line_height(px(16.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.muted_foreground)
            .on_click(cx.listener(move |this, _, _, cx| {
                toggle(this);
                cx.notify();
            }))
            .child(title)
            .child(icon(
                if open {
                    "chevron-down"
                } else {
                    "chevron-right"
                },
                px(14.),
                theme.muted_foreground.opacity(0.6),
            ))
    }

    fn detail_body(
        &self,
        detail: &Value,
        theme: &Theme,
        now: i64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if detail.is_null() {
            return div().into_any_element();
        }
        let (glyph, ink) = state_glyph(&detail["state"], theme);
        let scope = detail["scope"].as_str().unwrap_or_default().to_owned();
        let key = detail["displayKey"].as_str().unwrap_or_default().to_owned();
        let url = detail["url"].as_str().unwrap_or_default().to_owned();
        let state_name = detail["state"]["name"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let can_set_state = detail["viewerPermissions"]["setState"].as_bool() == Some(true)
            && detail["writable"].as_bool() != Some(false)
            && detail["states"]
                .as_array()
                .is_some_and(|states| states.len() > 1);
        let author = detail["author"]["login"]
            .as_str()
            .unwrap_or("ghost")
            .to_owned();
        let opened = detail["createdAt"]
            .as_str()
            .map(|at| crate::time::relative_ago(at, now))
            .unwrap_or_default();
        let hover = theme.accent;
        let state_open = self.menu == Some(Menu::State);
        let state_button = div()
            .relative()
            .flex_none()
            .child(
                div()
                    .id("issue-state")
                    .flex()
                    .items_center()
                    .gap_1()
                    .h(px(24.))
                    .px(px(7.))
                    .rounded(RADIUS)
                    .border_1()
                    .border_color(theme.input)
                    .bg(field_bg(theme))
                    .shadow(shadow_xs(theme))
                    .text_xs()
                    .line_height(px(16.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.foreground)
                    .when(state_open, |button| button.bg(theme.accent))
                    .when(can_set_state, |button| {
                        button
                            .cursor_pointer()
                            .hover(move |style| style.bg(hover))
                            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                                this.over_trigger = *hovered;
                                cx.notify();
                            }))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_menu(Menu::State, window, cx);
                            }))
                    })
                    .child(icon(glyph, px(14.), ink).mx(px(-2.)))
                    .child(state_name)
                    .when(can_set_state, |button| {
                        button.child(
                            icon("chevron-down", px(12.), theme.muted_foreground).mx(px(-2.)),
                        )
                    }),
            )
            .children(state_open.then(|| {
                deferred(
                    div()
                        .absolute()
                        .top(px(28.))
                        .right_0()
                        .child(self.menu_popup(Menu::State, theme, cx)),
                )
                .with_priority(1)
            }));
        let open_url = url.clone();
        let head = div()
            .px_4()
            .pb_1()
            .child(
                div()
                    .flex()
                    .min_w_0()
                    .items_center()
                    .gap_1()
                    .h(px(28.))
                    .text_xs()
                    .line_height(px(16.))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.muted_foreground)
                            .child(scope),
                    )
                    .child(
                        div()
                            .id("issue-link")
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap(px(2.))
                            .cursor_pointer()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(ink)
                            .hover(Styled::underline)
                            .on_click(move |_, _, cx| cx.open_url(&open_url))
                            .child(key)
                            .child(icon("external-link", px(10.), ink)),
                    )
                    .child(div().flex_1())
                    .child(state_button)
                    .when(self.linked_threads > 0, |row| {
                        row.child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .h(px(24.))
                                .px_2()
                                .text_xs()
                                .text_color(theme.foreground)
                                .child(icon("message-square", px(14.), theme.muted_foreground))
                                .child(self.linked_threads.to_string()),
                        )
                    })
                    .child(
                        icon_button("issue-link-thread", "link-2", "Link to thread", theme)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.open_picker(window, cx)),
                            ),
                    )
                    .child(
                        icon_button("issue-refresh", "refresh-cw", "Refresh", theme)
                            .on_click(cx.listener(|this, _, _, cx| this.load_detail(true, cx))),
                    ),
            )
            .child(
                div()
                    .mt_1()
                    .flex()
                    .items_center()
                    .min_h(px(24.))
                    .text_base()
                    .line_height(px(22.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.foreground)
                    .child(detail["title"].as_str().unwrap_or_default().to_owned()),
            )
            .child(
                div()
                    .mt_2()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .h(px(20.))
                    .text_xs()
                    .line_height(px(16.))
                    .text_color(theme.muted_foreground)
                    .child(actor(&author, theme))
                    .child(dot(theme))
                    .child(format!("opened {opened}")),
            );
        let body = detail["body"].as_str().unwrap_or_default().to_owned();
        let description = div()
            .child(self.section(
                "issue-description",
                "Description".into(),
                self.description_open,
                theme,
                |this| this.description_open = !this.description_open,
                cx,
            ))
            .when(self.description_open, |section| {
                section.child(
                    div()
                        .px_4()
                        .pb_4()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(if body.trim().is_empty() {
                            div()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child("No description provided.")
                                .into_any_element()
                        } else {
                            markdown("issue-body", &body, theme)
                        })
                        .child(reactions("issue", &detail["reactions"], theme)),
                )
            });
        let field = |icon_name: &'static str, label: &'static str, value: AnyElement| {
            div()
                .flex()
                .items_center()
                .min_h(px(24.))
                .text_xs()
                .line_height(px(16.))
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .w(px(96.))
                        .items_center()
                        .gap(px(6.))
                        .text_color(theme.muted_foreground)
                        .child(icon(icon_name, px(14.), theme.muted_foreground))
                        .child(label),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .ml_2()
                        .text_color(theme.foreground)
                        .child(value),
                )
        };
        let labels = detail["labels"].as_array().cloned().unwrap_or_default();
        let assignees: Vec<String> = detail["assignees"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|a| a["login"].as_str().map(str::to_owned))
            .collect();
        let fields = div()
            .px_4()
            .pb_3()
            .flex()
            .flex_col()
            .gap_2()
            .child(field(
                "tag",
                "Labels",
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1()
                    .children(
                        labels
                            .iter()
                            .filter_map(|label| label_chip(label, true, theme)),
                    )
                    .child(icon_button("issue-labels", "tag", "Change labels", theme))
                    .into_any_element(),
            ))
            .child(field(
                "users",
                "Assignees",
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(6.))
                    .children(assignees.iter().map(|login| actor(login, theme)))
                    .child(icon_button(
                        "issue-assignees",
                        "user-plus",
                        "Change assignees",
                        theme,
                    ))
                    .into_any_element(),
            ));
        let linked = detail["linkedPullRequests"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let linked_section = (!linked.is_empty()).then(|| {
            div()
                .child(self.section(
                    "issue-linked",
                    "Linked pull requests".into(),
                    self.linked_open,
                    theme,
                    |this| this.linked_open = !this.linked_open,
                    cx,
                ))
                .when(self.linked_open, |section| {
                    section.child(div().px_4().pb_4().flex().flex_col().gap_1().children(
                        linked.iter().enumerate().map(|(index, pr)| {
                            let state = if pr["isDraft"].as_bool() == Some(true) {
                                "draft"
                            } else {
                                pr["state"].as_str().unwrap_or("open")
                            };
                            let (glyph, ink) = crate::branch_toolbar::pr_state_glyph(state, theme);
                            let url = pr["url"].as_str().unwrap_or_default().to_owned();
                            let hover = theme.accent;
                            div()
                                .id(("issue-pr", index))
                                .flex()
                                .items_center()
                                .gap_2()
                                .h(px(32.))
                                .px_2()
                                .rounded(px(6.))
                                .cursor_pointer()
                                .hover(move |style| style.bg(hover))
                                .on_click(move |_, _, cx| cx.open_url(&url))
                                .child(icon(glyph, px(16.), ink))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_sm()
                                        .text_color(theme.foreground)
                                        .child(pr["title"].as_str().unwrap_or_default().to_owned()),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_none()
                                        .items_center()
                                        .gap(px(6.))
                                        .text_xs()
                                        .line_height(px(16.))
                                        .text_color(theme.muted_foreground)
                                        .when(pr["closesIssue"].as_bool() == Some(true), |row| {
                                            row.child("Closes this issue").child(dot(theme))
                                        })
                                        .child(format!("#{}", pr["number"].as_u64().unwrap_or(0))),
                                )
                        }),
                    ))
                })
        });
        let comments = detail["comments"].as_array().cloned().unwrap_or_default();
        let events = detail["events"].as_array().cloned().unwrap_or_default();
        let count = detail["commentCount"]
            .as_u64()
            .unwrap_or(comments.len() as u64);
        let mut activity: Vec<(String, AnyElement)> = Vec::new();
        for (index, event) in events.iter().enumerate() {
            let at = event["createdAt"].as_str().unwrap_or_default().to_owned();
            let login = event["actor"]["login"]
                .as_str()
                .unwrap_or("ghost")
                .to_owned();
            let sentence = event_sentence(event);
            let reference = event["reference"]
                .is_object()
                .then(|| event["detail"].as_str().unwrap_or_default().to_owned());
            let line = div()
                .id(("issue-event", index))
                .flex()
                .min_w_0()
                .items_center()
                .gap(px(6.))
                .px_1()
                .text_xs()
                .line_height(px(16.))
                .text_color(theme.muted_foreground)
                .child(actor(&login, theme))
                .child(dot(theme))
                .child(div().flex_none().child(sentence))
                .when_some(reference, |line, reference| {
                    line.child(
                        div()
                            .flex_none()
                            .font_weight(FontWeight::MEDIUM)
                            .child(reference),
                    )
                })
                .child(dot(theme))
                .child(crate::time::relative_ago(&at, now))
                .into_any_element();
            activity.push((at, line));
        }
        for (index, comment) in comments.iter().enumerate() {
            let at = comment["createdAt"].as_str().unwrap_or_default().to_owned();
            let login = comment["author"]["login"]
                .as_str()
                .unwrap_or("ghost")
                .to_owned();
            let card = div()
                .flex()
                .flex_col()
                .gap_2()
                .p_3()
                .rounded(RADIUS)
                .border_1()
                .border_color(theme.border.opacity(0.6))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .text_xs()
                        .line_height(px(16.))
                        .text_color(theme.muted_foreground)
                        .child(actor(&login, theme))
                        .child(dot(theme))
                        .child(
                            div()
                                .font_weight(FontWeight::MEDIUM)
                                .child(crate::time::relative_ago(&at, now)),
                        ),
                )
                .child(markdown(
                    ElementId::Name(format!("issue-comment-{index}").into()),
                    comment["body"].as_str().unwrap_or_default(),
                    theme,
                ))
                .child(reactions(
                    &format!("comment-{index}"),
                    &comment["reactions"],
                    theme,
                ))
                .into_any_element();
            activity.push((at, card));
        }
        activity.sort_by(|a, b| a.0.cmp(&b.0));
        let older = detail["commentsCursor"].is_string();
        let activity_section = div()
            .child(self.section(
                "issue-activity",
                format!("Activity ({count})"),
                self.activity_open,
                theme,
                |this| this.activity_open = !this.activity_open,
                cx,
            ))
            .when(self.activity_open, |section| {
                section.child(
                    div()
                        .px_4()
                        .pb_4()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .when(older, |list| {
                            list.child(div().flex().child(
                                crate::settings::widgets::outline_button(
                                    "issue-older",
                                    None,
                                    "Load older comments",
                                    false,
                                    theme,
                                ),
                            ))
                        })
                        .children(activity.into_iter().map(|(_, element)| element)),
                )
            });
        div()
            .flex()
            .flex_col()
            .child(head)
            .child(description)
            .child(fields)
            .children(linked_section)
            .child(activity_section)
            .when_some(self.detail_error.clone(), |body, error| {
                body.child(
                    div()
                        .px_4()
                        .text_xs()
                        .text_color(theme.error_foreground)
                        .child(error),
                )
            })
            .into_any_element()
    }

    /// `IssueCommentComposer`: the chat composer's surface pinned to the panel's bottom.
    fn comment_box(
        &self,
        detail: &Value,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let can_comment = detail["viewerPermissions"]["comment"].as_bool() == Some(true)
            && detail["writable"].as_bool() != Some(false);
        if !can_comment {
            return div().into_any_element();
        }
        let empty = self.comment.read(cx).value().trim().is_empty();
        let _ = window;
        let send_enabled = !empty && !self.sending;
        let send = div()
            .id("issue-comment-send")
            .flex()
            .items_center()
            .justify_center()
            .size(px(32.))
            .rounded_full()
            .map(|send| {
                if send_enabled {
                    send.bg(theme.primary)
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, window, cx| this.send_comment(window, cx)))
                } else {
                    send.bg(theme.foreground.opacity(0.12))
                }
            })
            .child(icon(
                "arrow-up",
                px(16.),
                if send_enabled {
                    theme.primary_foreground
                } else {
                    theme.muted_foreground
                },
            ));
        div()
            .absolute()
            .left_0()
            .right_0()
            .bottom_0()
            .px_3()
            .pb_5()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .rounded(RADIUS_2XL)
                    .border_1()
                    .border_color(if theme.is_dark() {
                        theme.foreground.opacity(0.05)
                    } else {
                        theme.foreground.opacity(0.08)
                    })
                    .bg(crate::composer::mix(theme.card, theme.background, 0.8))
                    .when(theme.shadow, Styled::shadow_sm)
                    .child(
                        div()
                            .px(px(10.))
                            .pt_3()
                            .pb_1()
                            .text_sm()
                            .line_height(px(24.))
                            .child(Textarea::new(&self.comment).appearance(false)),
                    )
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .px(px(10.))
                            .pb(px(10.))
                            .child(send),
                    ),
            )
            .into_any_element()
    }
}

/// `ThreadLinkPicker`'s rows: the active threads matching the search, newest first.
pub(crate) fn thread_rows(session: &Session, query: &str) -> Vec<(String, String, String)> {
    let query = query.trim().to_lowercase();
    let mut threads: Vec<_> = session
        .shell
        .threads
        .values()
        .filter(|thread| thread.extra.get("archivedAt").is_none_or(Value::is_null))
        .map(|thread| {
            let project = session
                .shell
                .projects
                .iter()
                .find(|project| project.id == thread.project_id)
                .map(|project| project.title.clone())
                .unwrap_or_default();
            (
                thread.id.clone(),
                thread.title.clone(),
                project,
                thread.updated_at.clone(),
            )
        })
        .filter(|(_, title, project, _)| {
            query.is_empty()
                || title.to_lowercase().contains(&query)
                || project.to_lowercase().contains(&query)
        })
        .collect();
    threads.sort_by(|a, b| b.3.cmp(&a.3));
    threads
        .into_iter()
        .map(|(id, title, project, _)| (id, title, project))
        .collect()
}

/// `ThreadLinkPicker` in a dialog: search, then the active threads.
pub(crate) fn link_picker<T: 'static>(
    session: &Entity<Session>,
    input: &Entity<InputState>,
    theme: &Theme,
    window: &Window,
    cx: &mut Context<T>,
    on_pick: fn(&mut T, String, &mut Context<T>),
    on_close: fn(&mut T, &mut Context<T>),
) -> AnyElement {
    let threads = thread_rows(session.read(cx), &input.read(cx).value());
    let rows: Vec<AnyElement> = threads
        .iter()
        .enumerate()
        .map(|(index, (id, title, project))| {
            let id = id.clone();
            let hover = theme.accent;
            div()
                .id(("link-thread", index))
                .flex()
                .items_center()
                .gap_2()
                .h(px(32.))
                .px_2()
                .rounded(px(6.))
                .cursor_pointer()
                .hover(move |style| style.bg(hover))
                .on_click(cx.listener(move |this, _, _, cx| on_pick(this, id.clone(), cx)))
                .child(icon("message-square", px(16.), theme.muted_foreground))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_sm()
                        .text_color(theme.foreground)
                        .child(title.clone()),
                )
                .child(
                    div()
                        .flex_none()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(project.clone()),
                )
                .into_any_element()
        })
        .collect();
    let empty = rows.is_empty();
    let viewport = window.viewport_size();
    // The dialog covers the window, sidebar included (`DialogPopup` renders at the root).
    let overlay = div()
        .id("issue-link-backdrop")
        .w(viewport.width)
        .h(viewport.height)
        .flex()
        .items_center()
        .justify_center()
        .bg(crate::ui::backdrop(theme))
        .on_mouse_down(
            gpui_kit::MouseButton::Left,
            cx.listener(move |this, _, _, cx| {
                on_close(this, cx);
                cx.notify();
            }),
        )
        .child(
            popup(theme)
                .id("issue-link-picker")
                .w(px(448.))
                .rounded(RADIUS_2XL)
                .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                    if event.keystroke.key == "escape" {
                        on_close(this, cx);
                        cx.notify();
                    }
                }))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .px(px(18.))
                        .h(px(48.))
                        .text_sm()
                        .child(icon("search", px(16.), theme.muted_foreground))
                        .child(
                            div()
                                .flex_1()
                                .child(Input::new(&input).appearance(false).px_0()),
                        ),
                )
                .child(
                    div()
                        .px_2()
                        .pb_2()
                        .max_h(px(320.))
                        .flex()
                        .flex_col()
                        .when(empty, |list| {
                            list.child(
                                div()
                                    .py_6()
                                    .text_center()
                                    .text_sm()
                                    .text_color(theme.foreground)
                                    .child("No active threads found."),
                            )
                        })
                        .children(rows),
                ),
        );
    deferred(
        gpui_kit::anchored()
            .position(gpui_kit::point(px(0.), px(0.)))
            .child(overlay),
    )
    .with_priority(2)
    .into_any_element()
}

/// `issueEventSentence`; a reference names its source after the sentence.
fn event_sentence(event: &Value) -> String {
    let detail = event["detail"].as_str().filter(|d| !d.is_empty());
    match (event["kind"].as_str().unwrap_or_default(), detail) {
        ("closed", Some(reason)) => format!("closed this as {}", reason.replace('-', " ")),
        ("closed", None) => "closed this".into(),
        ("reopened", _) => "reopened this".into(),
        ("labeled", Some(label)) => format!("added the {label} label"),
        ("labeled", None) => "added a label".into(),
        ("unlabeled", Some(label)) => format!("removed the {label} label"),
        ("unlabeled", None) => "removed a label".into(),
        ("assigned", Some(person)) => format!("assigned {person}"),
        ("assigned", None) => "assigned someone".into(),
        ("unassigned", Some(person)) => format!("unassigned {person}"),
        ("unassigned", None) => "unassigned someone".into(),
        ("renamed", Some(title)) => format!("renamed this to “{title}”"),
        ("renamed", None) => "renamed this".into(),
        ("referenced", Some(_)) if event["reference"].is_object() => "referenced this from".into(),
        ("referenced", Some(source)) => format!("referenced this from {source}"),
        ("referenced", None) => "referenced this".into(),
        ("state-changed", Some(state)) => format!("moved this to {state}"),
        _ => "changed the state".into(),
    }
}

/// `issueTrackerPresentation(kind).providerName`.
fn tracker_name(kind: &str) -> String {
    match kind {
        "github" => "GitHub",
        "gitlab" => "GitLab",
        "linear" => "Linear",
        "jira" => "Jira",
        "forgejo" => "Forgejo",
        "azure" | "azure-devops" => "Azure DevOps",
        "bitbucket" => "Bitbucket",
        other => return other.to_owned(),
    }
    .into()
}

fn tracker_icon(kind: &str) -> &'static str {
    match kind {
        "github" => "github",
        _ => "ticket",
    }
}

impl Render for IssuesView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let now = crate::time::now();
        let panel = self.panel_open && self.selected.is_some();
        let width = self.panel_width(window);
        let list_width = window.viewport_size().width
            - crate::theme::SIDEBAR_WIDTH
            - if panel { width } else { px(0.) };
        // `@lg/issue-list`: the search takes its own row below 32rem.
        let narrow = list_width < px(512. + 60.);
        let list = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(theme.background)
            .child(self.header(true, &theme, cx))
            .child(
                div()
                    .id("issues-list-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.list_scroll)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_4()
                            .px(px(30.))
                            .pt(px(24.))
                            .pb_8()
                            .child(self.toolbar(narrow, &theme, cx))
                            .child(self.list_body(&theme, now, cx)),
                    ),
            );
        div()
            .relative()
            .flex()
            .size_full()
            .font_family(crate::assets::UI_FONT)
            .child(list)
            .when(panel, |page| {
                page.child(self.panel(width, &theme, now, window, cx))
            })
            .children(self.picker.clone().map(|input| {
                link_picker(
                    &self.session,
                    &input,
                    &theme,
                    window,
                    cx,
                    |this, id, cx| this.link_thread(id, cx),
                    |this, _| this.picker = None,
                )
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_sentences_follow_the_web() {
        let event = |kind: &str, detail: &str| json!({ "kind": kind, "detail": detail });
        assert_eq!(
            event_sentence(&event("labeled", "bug")),
            "added the bug label"
        );
        assert_eq!(
            event_sentence(&event("renamed", "Widget spins")),
            "renamed this to “Widget spins”"
        );
        assert_eq!(event_sentence(&event("assigned", "me")), "assigned me");
        assert_eq!(tracker_name("github"), "GitHub");
    }
}
