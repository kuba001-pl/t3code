//! The Pull requests page (`PullRequestsPage.tsx`, `PullRequestListRow.tsx`): the hosts' open
//! pull requests in the inbox groups (Authored, Review requested, Others), searched on the server,
//! with "Load more pull requests" carrying on from the hosts' cursors.
//!
//! A picked row opens the detail panel (`crate::pr_detail`) beside the list.
//!
//! Not ported: the stack menu, row actions, the filter chips beyond state, saved views, and the
//! stats batch (`pullRequests.listStats`).

use std::time::Duration;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext, Context, ElementId, Entity, FocusHandle, FontWeight,
    InteractiveElement, IntoElement, KeyDownEvent, ParentElement, Render, ScrollHandle,
    SharedString, StatefulInteractiveElement, Styled, Subscription, Task, Window, deferred, div,
    px,
};
use serde_json::{Value, json};

use gpui_kit::Focusable as _;

use crate::assets::MONO_FONT;
use crate::bridge;
use crate::issues::{avatar, label_chip, page_button};
use crate::session::Session;
use crate::settings::widgets::{field_bg, shadow_xs};
use crate::theme::{RADIUS, TOPBAR_HEIGHT, Theme};
use crate::ui::{icon, popup, theme, tip};

const PAGE_SIZE: u64 = 99;

/// `PullRequestGroupKey`, in the inbox's order.
const GROUPS: [(&str, &str, &str); 3] = [
    ("authored", "Authored", "pen-line"),
    ("reviewing", "Review requested", "eye"),
    ("all", "Others", "users"),
];

#[derive(Clone, Copy, PartialEq)]
enum Menu {
    Sort,
    Filters,
    Views,
    Host,
}

pub struct PullRequestsView {
    session: Entity<Session>,
    search: Entity<InputState>,
    query: String,
    debounce: Option<Task<()>>,
    /// `state`: open, closed, merged or all.
    state: &'static str,
    order: &'static str,
    /// One listing per inbox group (`involvement`), as the web reads them.
    answers: [Option<Value>; 3],
    loading: bool,
    error: Option<String>,
    tasks: Vec<Task<()>>,
    menu: Option<Menu>,
    menu_focus: FocusHandle,
    over_trigger: bool,
    selected: Option<String>,
    /// The picked pull request's panel, kept while hidden so reopening keeps its place.
    detail: Option<Entity<crate::pr_detail::PrDetail>>,
    panel_open: bool,
    scroll: ScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl PullRequestsView {
    pub fn new(session: Entity<Session>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Search pull requests, or label:bug")
        });
        let subscriptions = vec![cx.subscribe(&search, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.debounce = Some(cx.spawn(async move |this, cx| {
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
            }
        })];
        let mut this = Self {
            session,
            search,
            query: String::new(),
            debounce: None,
            state: "open",
            order: "ready",
            answers: [None, None, None],
            loading: false,
            error: None,
            tasks: Vec::new(),
            menu: None,
            menu_focus: cx.focus_handle(),
            over_trigger: false,
            selected: None,
            detail: None,
            panel_open: false,
            scroll: ScrollHandle::new(),
            _subscriptions: subscriptions,
        };
        // The page opens with its search focused (`PullRequestSearchInput autoFocus`).
        let handle = this.search.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
        this.load(cx);
        this
    }

    fn input(&self, involvement: &str) -> Value {
        let mut input =
            json!({ "state": self.state, "involvement": involvement, "limit": PAGE_SIZE });
        if !self.query.is_empty() {
            input["query"] = json!(self.query);
        }
        input
    }

    /// `pullRequests.list` once per group.
    pub fn load(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.session.read(cx).client().cloned() else {
            return;
        };
        self.loading = true;
        self.tasks.clear();
        for (index, (involvement, _, _)) in GROUPS.iter().enumerate() {
            let input = self.input(involvement);
            let client = client.clone();
            let request =
                bridge::spawn(
                    async move { client.call::<Value>("pullRequests.list", input).await },
                );
            self.tasks.push(cx.spawn(async move |this, cx| {
                let result = request.await;
                let _ = this.update(cx, |this, cx| {
                    this.loading = false;
                    match result {
                        Some(Ok(answer)) => {
                            this.answers[index] = Some(answer);
                            this.error = None;
                        }
                        Some(Err(error)) => this.error = Some(error.to_string()),
                        None => this.error = Some("The server did not answer.".into()),
                    }
                    cx.notify();
                });
            }));
        }
        cx.notify();
    }

    /// "Load more pull requests": every group carries on from its hosts' cursors.
    fn load_more(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.session.read(cx).client().cloned() else {
            return;
        };
        for (index, (involvement, _, _)) in GROUPS.iter().enumerate() {
            let Some(cursors) = self.answers[index]
                .as_ref()
                .map(|answer| answer["nextCursors"].clone())
                .filter(|cursors| cursors.as_object().is_some_and(|c| !c.is_empty()))
            else {
                continue;
            };
            let mut input = self.input(involvement);
            input["cursors"] = cursors;
            let client = client.clone();
            let request =
                bridge::spawn(
                    async move { client.call::<Value>("pullRequests.list", input).await },
                );
            self.tasks.push(cx.spawn(async move |this, cx| {
                let result = request.await;
                let _ = this.update(cx, |this, cx| {
                    if let (Some(Ok(page)), Some(answer)) = (result, this.answers[index].as_mut()) {
                        let mut entries = answer["entries"].as_array().cloned().unwrap_or_default();
                        let known: std::collections::HashSet<String> =
                            entries.iter().map(entry_key).collect();
                        entries.extend(
                            page["entries"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .filter(|entry| !known.contains(&entry_key(entry)))
                                .cloned(),
                        );
                        answer["entries"] = json!(entries);
                        answer["nextCursors"] = page["nextCursors"].clone();
                        answer["truncated"] = page["truncated"].clone();
                    }
                    cx.notify();
                });
            }));
        }
    }

    /// `groupPullRequestsByInvolvement` over the partitions: each entry in its first group.
    fn groups(&self) -> Vec<(usize, Vec<Value>)> {
        let mut seen = std::collections::HashSet::new();
        let mut groups = Vec::new();
        for (index, answer) in self.answers.iter().enumerate() {
            let rows: Vec<Value> = answer
                .as_ref()
                .and_then(|answer| answer["entries"].as_array())
                .into_iter()
                .flatten()
                .filter(|entry| self.state == "all" || entry["state"].as_str() == Some(self.state))
                .filter(|entry| seen.insert(entry_key(entry)))
                .cloned()
                .collect();
            if !rows.is_empty() {
                groups.push((index, self.rank(index, rows)));
            }
        }
        groups
    }

    /// `sortPullRequestGroups`: merge readiness (the default), blocked on me, or recency.
    fn rank(&self, group: usize, mut rows: Vec<Value>) -> Vec<Value> {
        let recency = |a: &Value, b: &Value| {
            b["updatedAt"]
                .as_str()
                .unwrap_or("")
                .cmp(a["updatedAt"].as_str().unwrap_or(""))
        };
        let open = |e: &Value| e["state"].as_str() == Some("open");
        let draft = |e: &Value| e["isDraft"].as_bool() == Some(true);
        fn field<'a>(e: &'a Value, key: &str) -> &'a str {
            e[key].as_str().unwrap_or("")
        }
        let checks = |e: &Value| field(e, "checksState").to_owned();
        let review = |e: &Value| field(e, "reviewDecision").to_owned();
        let conflicting = |e: &Value| e["mergeability"].as_str() == Some("conflicting");
        let size =
            |e: &Value| e["additions"].as_u64().unwrap_or(0) + e["deletions"].as_u64().unwrap_or(0);
        match self.order {
            "ready" if self.query.is_empty() => {
                let tier = |e: &Value| {
                    if conflicting(e) {
                        4
                    } else if !open(e) {
                        3
                    } else if draft(e) {
                        2
                    } else if checks(e) == "passing" && review(e) == "approved" {
                        0
                    } else if checks(e) == "passing" {
                        1
                    } else {
                        2
                    }
                };
                rows.sort_by(|a, b| {
                    tier(a)
                        .cmp(&tier(b))
                        .then_with(|| (size(b) > 0).cmp(&(size(a) > 0)))
                        .then_with(|| size(a).cmp(&size(b)))
                        .then_with(|| recency(a, b))
                });
            }
            "blocked" if self.query.is_empty() && group < 2 => {
                let tier = |e: &Value| {
                    if group == 1 {
                        return u8::from(!open(e));
                    }
                    if !open(e) {
                        6
                    } else if conflicting(e) {
                        0
                    } else if review(e) == "changes-requested" {
                        1
                    } else if checks(e) == "failing" {
                        2
                    } else if draft(e) {
                        3
                    } else if checks(e) == "passing" && review(e) == "approved" {
                        5
                    } else {
                        4
                    }
                };
                rows.sort_by(|a, b| tier(a).cmp(&tier(b)).then_with(|| recency(a, b)));
            }
            "updated" => rows.sort_by(recency),
            _ => {}
        }
        rows
    }

    fn more(&self) -> bool {
        self.answers.iter().flatten().any(|answer| {
            answer["truncated"].as_bool() == Some(true)
                && answer["nextCursors"]
                    .as_object()
                    .is_some_and(|cursors| !cursors.is_empty())
        })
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
            "select" => {
                if let Some(entry) = self
                    .groups()
                    .into_iter()
                    .flat_map(|(_, rows)| rows)
                    .nth(rest.parse().unwrap_or(0))
                {
                    self.open(entry, window, cx);
                }
            }
            // `detail <verb> <arg>`: drives the open panel (`PrDetail::automation`).
            "detail" => {
                if let Some(detail) = self.detail.clone() {
                    let (verb, arg) = rest.split_once(' ').unwrap_or((rest, ""));
                    detail.update(cx, |detail, cx| detail.automation(verb, arg, window, cx));
                }
            }
            "menu" => {
                let menu = match rest {
                    "sort" => Menu::Sort,
                    "views" => Menu::Views,
                    "host" => Menu::Host,
                    _ => Menu::Filters,
                };
                self.toggle_menu(menu, window, cx);
            }
            "search" => self.search.update(cx, |search, cx| {
                search.set_value(rest.to_owned(), window, cx);
            }),
            "more" => self.load_more(cx),
            _ => {}
        }
    }

    /// Opens the row's pull request in the panel (`PullRequestDetailPanel`).
    fn open(&mut self, entry: Value, window: &mut Window, cx: &mut Context<Self>) {
        let key = entry_key(&entry);
        self.selected = Some(key.clone());
        self.panel_open = true;
        let current = self
            .detail
            .as_ref()
            .is_some_and(|detail| detail.read(cx).reference.key() == key);
        if !current && let Some(reference) = crate::pr_detail::PrRef::of(&entry) {
            let session = self.session.clone();
            let detail = cx.new(|cx| {
                crate::pr_detail::PrDetail::new(session, reference, Some(entry), None, window, cx)
            });
            cx.subscribe(&detail, |this, detail, event, cx| match event {
                crate::pr_detail::PrDetailEvent::Close => {
                    this.panel_open = false;
                    cx.notify();
                }
                crate::pr_detail::PrDetailEvent::ToggleMaximized => {
                    detail.update(cx, |detail, cx| {
                        detail.maximized = !detail.maximized;
                        cx.notify();
                    });
                    cx.notify();
                }
            })
            .detach();
            self.detail = Some(detail);
        }
        cx.notify();
    }

    fn panel_width(&self, window: &Window) -> gpui_kit::Pixels {
        let total = window.viewport_size().width;
        let available = total - crate::theme::SIDEBAR_WIDTH;
        (total / 2.).min(available - px(360.)).max(px(280.))
    }

    fn toggle_menu(&mut self, menu: Menu, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = (self.menu != Some(menu)).then_some(menu);
        if self.menu.is_some() {
            window.focus(&self.menu_focus, cx);
        }
        cx.notify();
    }

    fn menu_popup(&self, menu: Menu, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let item = |id: &'static str,
                    icon_name: &'static str,
                    label: &'static str,
                    checked: bool,
                    cx: &mut Context<Self>,
                    pick: fn(&mut Self)| {
            let hover = theme.accent;
            div()
                .id(id)
                .relative()
                .flex()
                .items_center()
                .gap_2()
                .h(px(32.))
                .pl_2()
                .pr(px(32.))
                .rounded(px(4.))
                .cursor_pointer()
                .text_sm()
                .text_color(theme.foreground)
                .hover(move |style| style.bg(hover))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.menu = None;
                    pick(this);
                    this.load(cx);
                }))
                .child(icon(icon_name, px(16.), theme.muted_foreground))
                .child(div().whitespace_nowrap().child(label))
                .when(checked, |row| {
                    row.child(div().absolute().right(px(8.)).child(icon(
                        "check",
                        px(16.),
                        theme.foreground,
                    )))
                })
                .into_any_element()
        };
        let group = |label: &'static str| {
            div()
                .px_2()
                .py(px(6.))
                .text_xs()
                .line_height(px(16.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.muted_foreground)
                .child(label)
                .into_any_element()
        };
        let rows = match menu {
            Menu::Sort => vec![
                item(
                    "pr-sort-ready",
                    "list-checks",
                    "Merge readiness",
                    self.order == "ready",
                    cx,
                    |this| this.order = "ready",
                ),
                item(
                    "pr-sort-blocked",
                    "lock",
                    "Blocked on me",
                    self.order == "blocked",
                    cx,
                    |this| this.order = "blocked",
                ),
                item(
                    "pr-sort-updated",
                    "clock",
                    "Recently updated",
                    self.order == "updated",
                    cx,
                    |this| this.order = "updated",
                ),
            ],
            Menu::Filters => vec![
                group("State"),
                item(
                    "pr-state-open",
                    "git-pull-request-arrow",
                    "Open",
                    self.state == "open",
                    cx,
                    |this| this.state = "open",
                ),
                item(
                    "pr-state-closed",
                    "git-pull-request-closed",
                    "Closed",
                    self.state == "closed",
                    cx,
                    |this| this.state = "closed",
                ),
                item(
                    "pr-state-merged",
                    "git-merge",
                    "Merged",
                    self.state == "merged",
                    cx,
                    |this| this.state = "merged",
                ),
                item(
                    "pr-state-all",
                    "layers",
                    "All",
                    self.state == "all",
                    cx,
                    |this| this.state = "all",
                ),
            ],
            Menu::Views => vec![
                div()
                    .px_2()
                    .py_2()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("No saved views")
                    .into_any_element(),
            ],
            Menu::Host => vec![item("pr-host-all", "plug-2", "All", true, cx, |_| {})],
        };
        popup(theme)
            .id("pr-menu")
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
            .children(rows)
            .into_any_element()
    }

    fn toolbar(&self, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let menu_button = |menu: Menu,
                           id: &'static str,
                           icon_name: &'static str,
                           label: &'static str,
                           chevron: bool,
                           cx: &mut Context<Self>| {
            let open = self.menu == Some(menu);
            div()
                .relative()
                .flex_none()
                .child(
                    page_button(id, icon_name, Some(label), theme)
                        .when(open, |button| button.bg(theme.accent))
                        .when(chevron, |button| {
                            button.child(
                                icon("chevron-down", px(14.), theme.muted_foreground).mx(px(-2.)),
                            )
                        })
                        .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                            this.over_trigger = *hovered;
                            cx.notify();
                        }))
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
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w(px(192.))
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
                    ),
            )
            .child(menu_button(
                Menu::Sort,
                "pr-sort",
                "arrow-down-up",
                "Sort",
                false,
                cx,
            ))
            .child(menu_button(
                Menu::Filters,
                "pr-filters",
                "list-filter",
                "Filters",
                false,
                cx,
            ))
            .child(menu_button(
                Menu::Views,
                "pr-views",
                "bookmark",
                "Views",
                true,
                cx,
            ))
            .child(menu_button(
                Menu::Host,
                "pr-host",
                "plug-2",
                "All",
                false,
                cx,
            ))
            .child(
                page_button("pr-refresh", "refresh-cw", None, theme)
                    .tooltip(tip("Refresh pull requests"))
                    .on_click(cx.listener(|this, _, _, cx| this.load(cx))),
            )
    }

    /// `PullRequestRow`: state glyph, number and title with check and review signals, the
    /// diff size, then author, repository and age.
    fn row(&self, entry: &Value, theme: &Theme, now: i64, cx: &mut Context<Self>) -> AnyElement {
        let key = entry_key(entry);
        let selected = self.selected.as_deref() == Some(key.as_str());
        let draft = entry["isDraft"].as_bool() == Some(true);
        let state = entry["state"].as_str().unwrap_or("open");
        let (glyph, ink) = crate::branch_toolbar::pr_state_glyph(
            if draft && state == "open" {
                "draft"
            } else {
                state
            },
            theme,
        );
        let checks = match entry["checksState"].as_str() {
            Some("passing") => Some((
                "circle-check",
                crate::branch_toolbar::pr_state_glyph("open", theme).1,
            )),
            Some("failing") => Some(("circle-x", theme.error_foreground)),
            Some("pending") => Some(("circle-dashed", theme.warning_foreground)),
            _ => None,
        };
        let awaiting = entry["reviewDecision"].as_str() == Some("review-required");
        let additions = entry["additions"].as_u64();
        let deletions = entry["deletions"].as_u64();
        let author = entry["author"]["login"]
            .as_str()
            .unwrap_or("ghost")
            .to_owned();
        let updated = entry["updatedAt"]
            .as_str()
            .map(|at| crate::time::relative_ago(at, now))
            .unwrap_or_default();
        let labels = entry["labels"].as_array().cloned().unwrap_or_default();
        let hover = theme.accent.opacity(0.6);
        let addition = crate::diff::view::addition_foreground(theme);
        let deletion: gpui_kit::Hsla = if theme.is_dark() {
            gpui_kit::rgb(0xfb2c36).into()
        } else {
            gpui_kit::rgb(0xe7000b).into()
        };
        div()
            .id(ElementId::Name(format!("pr-{key}").into()))
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .py(px(10.))
            .rounded(px(6.))
            .cursor_pointer()
            .when(selected, |row| row.bg(theme.accent))
            .when(!selected, |row| row.hover(move |style| style.bg(hover)))
            .on_click({
                let entry = entry.clone();
                cx.listener(move |this, _, window, cx| this.open(entry.clone(), window, cx))
            })
            .child(
                div()
                    .flex()
                    .flex_none()
                    .w(px(16.))
                    .self_start()
                    .mt(px(3.))
                    .child(icon(glyph, px(16.), ink)),
            )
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
                                    .child(format!("#{}", entry["number"].as_u64().unwrap_or(0))),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_sm()
                                    .text_color(theme.foreground)
                                    .child(entry["title"].as_str().unwrap_or_default().to_owned()),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_none()
                                    .items_center()
                                    .gap_1()
                                    .children(
                                        checks.map(|(glyph, tone)| icon(glyph, px(14.), tone)),
                                    )
                                    .when(awaiting, |signals| {
                                        signals.child(icon(
                                            "user-round",
                                            px(14.),
                                            theme.muted_foreground.opacity(0.6),
                                        ))
                                    }),
                            )
                            .when_some(additions.zip(deletions), |line, (add, del)| {
                                line.child(
                                    div()
                                        .ml_auto()
                                        .flex()
                                        .flex_none()
                                        .gap_1()
                                        .font_family(MONO_FONT)
                                        .text_size(px(11.))
                                        .line_height(px(16.))
                                        .child(div().text_color(addition).child(format!("+{add}")))
                                        .child(div().text_color(deletion).child(format!("-{del}"))),
                                )
                            }),
                    )
                    .child(
                        div()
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
                            .child(
                                div().truncate().child(
                                    entry["repository"].as_str().unwrap_or_default().to_owned(),
                                ),
                            )
                            .children(
                                labels
                                    .iter()
                                    .take(3)
                                    .filter_map(|label| label_chip(label, false, theme)),
                            )
                            .child(
                                div()
                                    .ml_auto()
                                    .flex_none()
                                    .whitespace_nowrap()
                                    .child(updated),
                            ),
                    ),
            )
            .into_any_element()
    }
}

fn entry_key(entry: &Value) -> String {
    format!(
        "{}:{}#{}",
        entry["host"].as_str().unwrap_or_default(),
        entry["repository"].as_str().unwrap_or_default(),
        entry["number"].as_u64().unwrap_or(0)
    )
}

impl Render for PullRequestsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let panel = self.detail.clone().filter(|_| self.panel_open);
        let maximized = panel
            .as_ref()
            .is_some_and(|detail| detail.read(cx).maximized);
        let panel_width = self.panel_width(window);
        let now = crate::time::now();
        let groups = self.groups();
        let loaded = self.answers.iter().any(Option::is_some);
        let sections: Vec<AnyElement> = groups
            .iter()
            .map(|(index, rows)| {
                let (_, label, icon_name) = GROUPS[*index];
                let tone = theme.muted_foreground.opacity(0.7);
                let rows: Vec<AnyElement> = rows
                    .iter()
                    .map(|row| self.row(row, &theme, now, cx))
                    .collect();
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_3()
                            .pb_1()
                            .h(px(20.))
                            .text_xs()
                            .line_height(px(16.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(tone)
                            .child(icon(icon_name, px(14.), tone))
                            .child(label)
                            .child(
                                div()
                                    .text_color(theme.muted_foreground.opacity(0.5))
                                    .child(rows.len().to_string()),
                            )
                            .child(div().flex_1().h(px(1.)).bg(theme.border)),
                    )
                    .children(rows)
                    .into_any_element()
            })
            .collect();
        let empty = loaded && sections.is_empty();
        let more = self.more();
        let list = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(theme.background)
            .font_family(crate::assets::UI_FONT)
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .h(TOPBAR_HEIGHT)
                    .px(px(20.))
                    .child(
                        div()
                            .flex_1()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.foreground)
                            .child("Pull requests"),
                    )
                    .when(panel.is_none(), |header| {
                        let available = self.detail.is_some();
                        let hover = theme.accent;
                        header.child(
                            div()
                                .id("prs-panel-toggle")
                                .flex()
                                .items_center()
                                .justify_center()
                                .size(px(28.))
                                .rounded(RADIUS)
                                .when(available, |button| {
                                    button
                                        .cursor_pointer()
                                        .hover(move |style| style.bg(hover))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.panel_open = true;
                                            cx.notify();
                                        }))
                                })
                                .tooltip(tip(if available {
                                    "Toggle right panel"
                                } else {
                                    "Select a pull request first"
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
                    }),
            )
            .child(
                div()
                    .id("pr-list-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_4()
                            .px(px(30.))
                            .pt(px(24.))
                            .pb_8()
                            .child(self.toolbar(&theme, cx))
                            .child(div().flex().flex_col().gap_3().children(sections))
                            .when(!loaded, |list| {
                                list.child(
                                    div()
                                        .px_3()
                                        .text_sm()
                                        .text_color(theme.muted_foreground)
                                        .child(if self.error.is_some() {
                                            "Pull requests unavailable"
                                        } else {
                                            "Loading…"
                                        }),
                                )
                            })
                            .when(empty, |list| {
                                list.child(
                                    div()
                                        .px_3()
                                        .text_sm()
                                        .text_color(theme.muted_foreground)
                                        .child("No pull requests under these filters."),
                                )
                            })
                            .when(more, |list| {
                                list.child(
                                    div().mt_3().flex().justify_center().child(
                                        crate::settings::widgets::outline_button(
                                            "pr-more",
                                            None,
                                            SharedString::from("Load more pull requests"),
                                            false,
                                            &theme,
                                        )
                                        .on_click(cx.listener(|this, _, _, cx| this.load_more(cx))),
                                    ),
                                )
                            }),
                    ),
            );
        div()
            .flex()
            .size_full()
            .bg(theme.background)
            .when(!maximized, |page| page.child(list))
            .when_some(panel, |page, panel| {
                page.child(
                    div()
                        .flex_none()
                        .h_full()
                        .when(maximized, |slot| slot.flex_1())
                        .when(!maximized, |slot| slot.w(panel_width))
                        .border_l_1()
                        .border_color(theme.border)
                        .child(panel),
                )
            })
    }
}
