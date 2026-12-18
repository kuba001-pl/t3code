//! The Pull requests page (`PullRequestsPage.tsx`, `PullRequestListRow.tsx`): the hosts' open
//! pull requests in the inbox groups (Authored, Review requested, Others), searched on the server,
//! with "Load more pull requests" carrying on from the hosts' cursors.
//!
//! A picked row opens the detail panel (`crate::pr_detail`) beside the list.
//!
//! Not ported: the stack menu, row actions, the Server and Host filters (one environment), the
//! seven-way sort, and the stats batch (`pullRequests.listStats`).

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
use crate::menu;
use crate::saved_views::SavedViewsHost as _;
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
    /// all, reviewing or authored.
    involvement: &'static str,
    draft: Option<&'static str>,
    review: Option<&'static str>,
    checks: Option<&'static str>,
    author: Option<String>,
    labels: Vec<String>,
    project: Option<String>,
    submenus: menu::Submenus,
    saved: crate::saved_views::SavedViews,
    /// The Author and Labels pickers' search, and the host's answer for it.
    facet_query: Entity<InputState>,
    hosted: Option<Result<Value, ()>>,
    hosted_pending: bool,
    hosted_task: Option<Task<()>>,
    facet_debounce: Option<Task<()>>,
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
        let facet_query = cx.new(|cx| InputState::new(window, cx).placeholder("Search"));
        let mut subscriptions = vec![cx.subscribe(&search, |this, _, event: &InputEvent, cx| {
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
        subscriptions.push(
            cx.subscribe(&facet_query, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                    this.facet_debounce = Some(cx.spawn(async move |this, cx| {
                        cx.background_executor()
                            .timer(Duration::from_millis(250))
                            .await;
                        let _ = this.update(cx, |this, cx| this.search_hosted(cx));
                    }));
                }
            }),
        );
        let mut this = Self {
            session,
            search,
            query: String::new(),
            debounce: None,
            state: "open",
            involvement: "all",
            draft: None,
            review: None,
            checks: None,
            author: None,
            labels: Vec::new(),
            project: None,
            submenus: menu::Submenus::default(),
            saved: crate::saved_views::SavedViews::new(
                &crate::saved_views::PULL_REQUESTS,
                window,
                cx,
            ),
            facet_query,
            hosted: None,
            hosted_pending: false,
            hosted_task: None,
            facet_debounce: None,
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
        if let Some(filters) = self.list_filters() {
            input["filters"] = filters;
        }
        if let Some(project) = &self.project {
            input["projectId"] = json!(project);
        }
        input
    }

    /// The listings to read: the inbox partitions, or only the picked involvement.
    fn wanted(&self, involvement: &str) -> bool {
        self.involvement == "all" || self.involvement == involvement
    }

    /// `pullRequests.list` once per group.
    pub fn load(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.session.read(cx).client().cloned() else {
            return;
        };
        self.loading = true;
        self.tasks.clear();
        for (index, (involvement, _, _)) in GROUPS.iter().enumerate() {
            if !self.wanted(involvement) {
                self.answers[index] = None;
                continue;
            }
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
            if !self.wanted(involvement) {
                continue;
            }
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
            // `submenu <key>`: opens a Filters submenu as a hover would.
            "submenu" => {
                let key: &'static str = match rest {
                    "state" => "state",
                    "involvement" => "involvement",
                    "author" => "author",
                    "labels" => "labels",
                    "draft" => "draft",
                    "review" => "review",
                    "checks" => "checks",
                    _ => "project",
                };
                self.submenus.open = Some(key.into());
                menu::HasSubmenus::submenu_opened(self, key, window, cx);
                cx.notify();
            }
            // `view-save <name>`: "Save current view…", then the name; `view-save` alone opens
            // the dialog with the suggested name.
            "view-save" => {
                crate::saved_views::open_editor(self, None, rest.to_owned(), window, cx);
            }
            "view-confirm" => crate::saved_views::save(self, cx),
            "facet" => self.facet_query.update(cx, |input, cx| {
                input.set_value(rest.to_owned(), window, cx);
            }),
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
        self.submenus.close();
        if self.menu.is_some() {
            window.focus(&self.menu_focus, cx);
        }
        cx.notify();
    }

    fn menu_popup(
        &self,
        menu: Menu,
        theme: &Theme,
        facet_focused: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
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
            Menu::Filters => self.filters_menu(theme, facet_focused, cx),
            Menu::Views => crate::saved_views::menu_rows(self, theme, cx),
            Menu::Host => vec![item("pr-host-all", "plug-2", "All", true, cx, |_| {})],
        };
        popup(theme)
            .id("pr-menu")
            .track_focus(&self.menu_focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    this.close_menu();
                    cx.notify();
                }
            }))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                if !this.over_trigger && !this.submenus.pointer_inside() {
                    this.close_menu();
                    cx.notify();
                }
            }))
            .p_1()
            .min_w(px(160.))
            .children(rows)
            .into_any_element()
    }

    fn toolbar(
        &self,
        theme: &Theme,
        narrow: bool,
        facet_focused: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let filter_count = self.filter_count();
        let (views_name, modified) = self.saved.trigger(&self.view_preferences());
        let views_label: SharedString = if modified {
            format!("{views_name} *").into()
        } else {
            views_name
        };
        let menu_button = |menu: Menu,
                           id: &'static str,
                           icon_name: &'static str,
                           label: SharedString,
                           chevron: bool,
                           cx: &mut Context<Self>| {
            let open = self.menu == Some(menu);
            div()
                .relative()
                .flex_none()
                .child(
                    page_button(id, icon_name, Some(&label), theme)
                        .when(open, |button| button.bg(theme.accent))
                        .when(menu == Menu::Filters && filter_count > 0, |button| {
                            button.child(
                                div()
                                    .px(px(6.))
                                    .rounded_full()
                                    .bg(theme.muted)
                                    .text_xs()
                                    .line_height(px(16.))
                                    .font_weight(FontWeight::NORMAL)
                                    .text_color(theme.muted_foreground)
                                    .child(filter_count.to_string()),
                            )
                        })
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
                            // `align="end"` for Filters.
                            .when(menu == Menu::Filters, |slot| slot.right_0())
                            .when(menu != Menu::Filters, |slot| slot.left_0())
                            .child(self.menu_popup(menu, theme, facet_focused, cx)),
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
                    .when(narrow, |search| search.w_full())
                    .when(!narrow, |search| {
                        search.flex_1().flex_basis(px(0.)).min_w_0()
                    })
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
                "Sort".into(),
                false,
                cx,
            ))
            .child(menu_button(
                Menu::Filters,
                "pr-filters",
                "list-filter",
                "Filters".into(),
                false,
                cx,
            ))
            .child(menu_button(
                Menu::Views,
                "pr-views",
                "bookmark",
                views_label,
                true,
                cx,
            ))
            .child(menu_button(
                Menu::Host,
                "pr-host",
                "plug-2",
                "All".into(),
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
        // `@lg/pr-list`: the search takes its own row while the column is under 32rem.
        let narrow = window.viewport_size().width
            - crate::theme::SIDEBAR_WIDTH
            - if panel.is_some() { panel_width } else { px(0.) }
            < px(512.);
        let now = crate::time::now();
        let preferences = self.view_preferences();
        self.saved.sync(&preferences);
        let saved_dialog = crate::saved_views::dialog(self, &theme, window, cx);
        let facet_focused = self
            .facet_query
            .read(cx)
            .focus_handle(cx)
            .is_focused(window);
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
                            .child(self.toolbar(&theme, narrow, facet_focused, cx))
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
            .children(saved_dialog)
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

/// `PullRequestFilterOption`: value, label, glyph.
type FilterOption = (&'static str, &'static str, &'static str);

/// `STATE_TABS`.
const STATE_OPTIONS: [FilterOption; 4] = [
    ("all", "All", "layers"),
    ("open", "Open", "git-pull-request-arrow"),
    ("closed", "Closed", "git-pull-request-closed"),
    ("merged", "Merged", "git-merge"),
];
/// `INVOLVEMENT_TABS`.
const INVOLVEMENT_OPTIONS: [FilterOption; 3] = [
    ("all", "All", "layers"),
    ("reviewing", "Reviewing", "eye"),
    ("authored", "Authored", "pen-line"),
];
const DRAFT_OPTIONS: [FilterOption; 3] = [
    ("all", "All", "layers"),
    ("only", "Drafts only", "git-pull-request-draft"),
    ("hide", "Hide drafts", "eye-off"),
];
const REVIEW_OPTIONS: [FilterOption; 5] = [
    ("all", "All", "layers"),
    ("approved", "Approved", "circle-check"),
    ("changes-requested", "Changes requested", "circle-x"),
    ("review-required", "Review required", "circle-dashed"),
    ("none", "No reviews", "circle-slash"),
];
const CHECKS_OPTIONS: [FilterOption; 3] = [
    ("all", "All", "layers"),
    ("passing", "Passing", "circle-check"),
    ("failing", "Failing", "circle-x"),
];

/// How many loaded matches come before the host's answers (`HOSTED_CHOICE_ROOM`).
const HOSTED_CHOICE_ROOM: usize = 15;

impl crate::saved_views::SavedViewsHost for PullRequestsView {
    fn saved_views(&mut self) -> &mut crate::saved_views::SavedViews {
        &mut self.saved
    }

    fn saved_views_ref(&self) -> &crate::saved_views::SavedViews {
        &self.saved
    }

    /// `PullRequestListPreferences`: what a view keeps.
    fn view_preferences(&self) -> Value {
        json!({
            "state": self.state,
            "involvement": self.involvement,
            "sort": self.order,
            "query": self.query,
            "draft": self.draft,
            "review": self.review,
            "checks": self.checks,
            "author": self.author,
            "labels": self.labels,
            "projectId": self.project,
        })
    }

    fn apply_view(&mut self, preferences: Value, window: &mut Window, cx: &mut Context<Self>) {
        let pick = |options: &[FilterOption], key: &str| {
            options
                .iter()
                .map(|option| option.0)
                .find(|value| preferences[key].as_str() == Some(*value))
        };
        self.state = pick(&STATE_OPTIONS, "state").unwrap_or("open");
        self.involvement = pick(&INVOLVEMENT_OPTIONS, "involvement").unwrap_or("all");
        self.order = ["ready", "blocked", "updated"]
            .into_iter()
            .find(|value| preferences["sort"].as_str() == Some(*value))
            .unwrap_or("ready");
        self.draft = pick(&DRAFT_OPTIONS, "draft");
        self.review = pick(&REVIEW_OPTIONS, "review");
        self.checks = pick(&CHECKS_OPTIONS, "checks");
        self.author = preferences["author"].as_str().map(str::to_owned);
        self.labels = preferences["labels"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|label| label.as_str().map(str::to_owned))
            .collect();
        self.project = preferences["projectId"].as_str().map(str::to_owned);
        let query = preferences["query"].as_str().unwrap_or_default().to_owned();
        self.query = query.clone();
        self.search
            .update(cx, |search, cx| search.set_value(query, window, cx));
        self.load(cx);
    }

    fn close_views_menu(&mut self) {
        self.close_menu();
    }
}

impl menu::HasSubmenus for PullRequestsView {
    fn submenus(&mut self) -> &mut menu::Submenus {
        &mut self.submenus
    }

    fn submenu_opened(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(key, "author" | "labels") {
            self.facet_query.update(cx, |input, cx| {
                input.set_value(String::new(), window, cx);
                input.set_placeholder(
                    if key == "author" {
                        "Search authors"
                    } else {
                        "Search labels"
                    },
                    window,
                    cx,
                );
            });
            let handle = self.facet_query.read(cx).focus_handle(cx);
            window.focus(&handle, cx);
            self.search_hosted(cx);
        }
    }
}

impl PullRequestsView {
    /// `PullRequestListFilters` as `pullRequests.list` takes them, `None` when nothing is set.
    fn list_filters(&self) -> Option<Value> {
        let mut filters = serde_json::Map::new();
        for (key, value) in [
            ("draft", self.draft),
            ("review", self.review),
            ("checks", self.checks),
        ] {
            if let Some(value) = value {
                filters.insert(key.into(), json!(value));
            }
        }
        if let Some(author) = &self.author {
            filters.insert("author".into(), json!(author));
        }
        if !self.labels.is_empty() {
            let groups: Vec<Value> = self.labels.iter().take(10).map(|l| json!([l])).collect();
            filters.insert("labels".into(), json!(groups));
        }
        (!filters.is_empty()).then(|| Value::Object(filters))
    }

    /// The Filters button's count.
    fn filter_count(&self) -> usize {
        [
            self.state != "open",
            self.involvement != "all",
            self.project.is_some(),
            self.draft.is_some(),
            self.review.is_some(),
            self.checks.is_some(),
            self.author.is_some(),
        ]
        .into_iter()
        .filter(|set| *set)
        .count()
            + self.labels.len()
    }

    /// `collectPullRequestListFacets` over every loaded row.
    fn facets(&self) -> (Vec<(Value, usize, usize)>, Vec<(Value, usize)>) {
        let mut authors: Vec<(Value, usize, usize)> = Vec::new();
        let mut labels: Vec<(Value, usize)> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let entries = self
            .answers
            .iter()
            .flatten()
            .filter_map(|answer| answer["entries"].as_array())
            .flatten()
            .filter(|entry| seen.insert(entry_key(entry)));
        for entry in entries {
            let state = entry["state"].as_str().unwrap_or("open");
            let in_state = self.state == "all" || state == self.state;
            if let Some(login) = entry["author"]["login"].as_str() {
                let key = login.to_lowercase();
                match authors.iter_mut().find(|(actor, _, _)| {
                    actor["login"].as_str().map(str::to_lowercase) == Some(key.clone())
                }) {
                    Some(held) => {
                        held.1 += usize::from(in_state);
                        held.2 += usize::from(state == "merged");
                    }
                    None => authors.push((
                        entry["author"].clone(),
                        usize::from(in_state),
                        usize::from(state == "merged"),
                    )),
                }
            }
            if !in_state {
                continue;
            }
            for label in entry["labels"].as_array().into_iter().flatten() {
                let Some(name) = label["name"].as_str() else {
                    continue;
                };
                let key = name.to_lowercase();
                match labels.iter_mut().find(|(held, _)| {
                    held["name"].as_str().map(str::to_lowercase) == Some(key.clone())
                }) {
                    Some(held) => held.1 += 1,
                    None => labels.push((label.clone(), 1)),
                }
            }
        }
        let login = |actor: &Value| actor["login"].as_str().unwrap_or_default().to_owned();
        authors.retain(|(_, count, _)| *count > 0);
        authors.sort_by(|a, b| {
            b.2.cmp(&a.2)
                .then(b.1.cmp(&a.1))
                .then_with(|| login(&a.0).cmp(&login(&b.0)))
        });
        let name = |label: &Value| label["name"].as_str().unwrap_or_default().to_owned();
        labels.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| name(&a.0).cmp(&name(&b.0))));
        (authors, labels)
    }

    /// `pullRequests.filterOptions` for the open picker and its typed text.
    fn search_hosted(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.session.read(cx).client().cloned() else {
            return;
        };
        let kind = match self.submenus.open.as_deref() {
            Some("author") => "authors",
            Some("labels") => "labels",
            _ => return,
        };
        let query: String = self
            .facet_query
            .read(cx)
            .value()
            .trim()
            .chars()
            .take(100)
            .collect();
        let mut input = json!({ "kind": kind });
        if !query.is_empty() {
            input["query"] = json!(query);
        }
        if let Some(project) = &self.project {
            input["projectId"] = json!(project);
        }
        self.hosted = None;
        self.hosted_pending = true;
        let request = bridge::spawn(async move {
            client
                .call::<Value>("pullRequests.filterOptions", input)
                .await
        });
        self.hosted_task = Some(cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| {
                this.hosted_pending = false;
                this.hosted = Some(match result {
                    Some(Ok(answer)) => Ok(answer),
                    _ => Err(()),
                });
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn close_menu(&mut self) {
        self.menu = None;
        self.submenus.close();
    }

    /// `PullRequestFilterRadioSubmenu`.
    #[allow(clippy::too_many_arguments)]
    fn radio_submenu(
        &self,
        key: &'static str,
        label: &'static str,
        options: &'static [FilterOption],
        value: &str,
        theme: &Theme,
        cx: &mut Context<Self>,
        pick: fn(&mut Self, &'static str),
    ) -> AnyElement {
        let current = options
            .iter()
            .find(|option| option.0 == value)
            .unwrap_or(&options[0]);
        let lead = menu::glyph(current.2, theme.muted_foreground.opacity(0.8));
        let value = current.0;
        menu::sub(
            key,
            &self.submenus,
            lead,
            label,
            Some(menu::value(current.1, theme)),
            theme,
            cx,
            |cx| {
                let mut rows = vec![menu::group_label(label, theme).into_any_element()];
                for &(option, text, glyph) in options {
                    rows.push(
                        menu::radio(
                            SharedString::from(format!("pr-filter-{key}-{option}")),
                            Some(menu::glyph(glyph, theme.foreground)),
                            text,
                            option == value,
                            theme,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if option != value {
                                pick(this, option);
                                this.load(cx);
                            }
                            cx.notify();
                        }))
                        .into_any_element(),
                    );
                }
                rows
            },
        )
    }

    /// `MenuSearchInput`: the rule under it takes the ring color while it has focus.
    fn facet_search(&self, theme: &Theme, focused: bool) -> AnyElement {
        div()
            .px_2()
            .pt(px(6.))
            .pb_1()
            .child(
                div()
                    .relative()
                    .pb(px(6.))
                    .border_b_1()
                    .border_color(if focused {
                        theme.ring
                    } else {
                        theme.border.opacity(0.7)
                    })
                    .child(div().absolute().top(px(5.)).left_0().child(icon(
                        "search",
                        px(16.),
                        theme.muted_foreground.opacity(0.55),
                    )))
                    .child(
                        Input::new(&self.facet_query)
                            .appearance(false)
                            .h(px(26.))
                            .pl(px(20.))
                            .pr_0()
                            .text_sm(),
                    ),
            )
            .into_any_element()
    }

    fn hosted_list(&self, key: &str) -> Vec<Value> {
        match &self.hosted {
            Some(Ok(answer)) => answer[key].as_array().cloned().unwrap_or_default(),
            _ => Vec::new(),
        }
    }

    fn hosted_failed(&self) -> bool {
        matches!(self.hosted, Some(Err(())))
    }

    /// `PullRequestAuthorFilter`.
    fn author_submenu(&self, theme: &Theme, focused: bool, cx: &mut Context<Self>) -> AnyElement {
        let trailing = menu::value(
            self.author.clone().unwrap_or_else(|| "Anyone".into()),
            theme,
        );
        menu::sub(
            "author",
            &self.submenus,
            menu::glyph("user-round", theme.muted_foreground.opacity(0.8)),
            "Author",
            Some(trailing),
            theme,
            cx,
            |cx| {
                let query = self.facet_query.read(cx).value().trim().to_lowercase();
                let (facets, _) = self.facets();
                let matches = |actor: &Value| {
                    [actor["login"].as_str(), actor["name"].as_str()]
                        .into_iter()
                        .flatten()
                        .any(|text| text.to_lowercase().contains(&query))
                };
                let loaded: Vec<(Value, usize)> = facets
                    .iter()
                    .filter(|(actor, _, _)| matches(actor))
                    .map(|(actor, _, merged)| (actor.clone(), *merged))
                    .collect();
                let key =
                    |actor: &Value| actor["login"].as_str().unwrap_or_default().to_lowercase();
                let mut seen: std::collections::HashSet<String> =
                    loaded.iter().map(|(actor, _)| key(actor)).collect();
                let added: Vec<(Value, usize)> = self
                    .hosted_list("authors")
                    .into_iter()
                    .filter(|actor| seen.insert(key(actor)))
                    .map(|actor| (actor, 0))
                    .collect();
                let selected = self.author.as_deref().map(str::to_lowercase);
                let mut visible: Vec<(Value, usize)> = Vec::new();
                if let Some(login) = &self.author {
                    visible.push((json!({ "login": login }), 0));
                }
                visible.extend(
                    loaded
                        .iter()
                        .take(HOSTED_CHOICE_ROOM)
                        .cloned()
                        .chain(added)
                        .chain(loaded.iter().skip(HOSTED_CHOICE_ROOM).cloned())
                        .filter(|(actor, _)| Some(key(actor)) != selected),
                );
                visible.truncate(30);
                let mut rows = vec![self.facet_search(theme, focused)];
                rows.push(
                    menu::radio(
                        "pr-author-anyone",
                        Some(menu::glyph("layers", theme.foreground)),
                        "Anyone",
                        self.author.is_none(),
                        theme,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        if this.author.take().is_some() {
                            this.load(cx);
                        }
                        cx.notify();
                    }))
                    .into_any_element(),
                );
                for (actor, merged) in &visible {
                    let login = actor["login"].as_str().unwrap_or_default().to_owned();
                    let checked = Some(login.to_lowercase()) == selected;
                    let pick = login.clone();
                    rows.push(
                        menu::row(SharedString::from(format!("pr-author-{login}")), theme)
                            .when(checked, |row| row.bg(theme.foreground.opacity(0.08)))
                            .child(avatar(&login, 16., theme))
                            .child(div().flex_1().min_w_0().truncate().child(login.clone()))
                            .when(*merged > 0, |row| {
                                row.child(
                                    div()
                                        .flex_none()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(if *merged == 1 {
                                            "1 merge loaded".to_owned()
                                        } else {
                                            format!("{merged} merges loaded")
                                        }),
                                )
                            })
                            .when(checked, |row| {
                                row.child(icon("check", px(14.), theme.foreground))
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if this.author.as_deref().map(str::to_lowercase)
                                    != Some(pick.to_lowercase())
                                {
                                    this.author = Some(pick.clone());
                                    this.load(cx);
                                }
                                cx.notify();
                            }))
                            .into_any_element(),
                    );
                }
                if visible.is_empty() && !self.hosted_pending {
                    rows.push(disabled_row(
                        if self.hosted_failed() {
                            "Couldn't search authors on the host"
                        } else {
                            "No authors found"
                        },
                        theme,
                    ));
                }
                rows
            },
        )
    }

    /// `PullRequestLabelFilter`.
    fn labels_submenu(&self, theme: &Theme, focused: bool, cx: &mut Context<Self>) -> AnyElement {
        let trailing = if self.labels.is_empty() {
            "Any".to_owned()
        } else {
            format!("{} selected", self.labels.len())
        };
        menu::sub(
            "labels",
            &self.submenus,
            menu::glyph("tag", theme.muted_foreground.opacity(0.8)),
            "Labels",
            Some(menu::value(trailing, theme)),
            theme,
            cx,
            |cx| {
                let query = self.facet_query.read(cx).value().trim().to_lowercase();
                let (_, facets) = self.facets();
                let name = |label: &Value| label["name"].as_str().unwrap_or_default().to_owned();
                let loaded: Vec<(Value, usize)> = facets
                    .into_iter()
                    .filter(|(label, _)| name(label).to_lowercase().contains(&query))
                    .collect();
                let mut seen: std::collections::HashSet<String> = loaded
                    .iter()
                    .map(|(label, _)| name(label).to_lowercase())
                    .collect();
                let mut choices = loaded;
                choices.extend(
                    self.hosted_list("labels")
                        .into_iter()
                        .filter(|label| seen.insert(name(label).to_lowercase()))
                        .map(|label| (label, 0)),
                );
                // Picked labels no loaded row or answer carries stay listed first.
                let mut visible: Vec<(Value, usize)> = self
                    .labels
                    .iter()
                    .filter(|picked| {
                        !choices
                            .iter()
                            .any(|(label, _)| name(label).eq_ignore_ascii_case(picked))
                    })
                    .map(|picked| (json!({ "name": picked }), 0))
                    .collect();
                visible.extend(choices);
                let mut rows = vec![self.facet_search(theme, focused)];
                if visible.is_empty() && !self.hosted_pending {
                    rows.push(disabled_row(
                        if self.hosted_failed() {
                            "Couldn't search labels on the host"
                        } else {
                            "No labels found"
                        },
                        theme,
                    ));
                }
                for (label, count) in visible {
                    let text = name(&label);
                    let checked = self.labels.iter().any(|l| l.eq_ignore_ascii_case(&text));
                    let dot = label["color"]
                        .as_str()
                        .and_then(label_color)
                        .unwrap_or(theme.muted_foreground);
                    let content = div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .min_w_0()
                        .child(div().flex_none().size(px(10.)).rounded_full().bg(dot))
                        .child(div().flex_1().min_w_0().truncate().child(text.clone()))
                        .when(count > 0, |row| {
                            row.child(
                                div()
                                    .flex_none()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(count.to_string()),
                            )
                        });
                    rows.push(
                        menu::checkbox(
                            SharedString::from(format!("pr-label-{text}")),
                            checked,
                            content,
                            theme,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if checked {
                                this.labels.retain(|l| !l.eq_ignore_ascii_case(&text));
                            } else {
                                this.labels.push(text.clone());
                            }
                            this.load(cx);
                            cx.notify();
                        }))
                        .into_any_element(),
                    );
                }
                rows
            },
        )
    }

    /// The Project submenu: every project of this environment, then "All projects".
    fn project_submenu(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let projects: Vec<(String, String)> = self
            .session
            .read(cx)
            .shell
            .projects
            .iter()
            .map(|project| (project.id.to_string(), project.title.clone()))
            .collect();
        let current = self
            .project
            .as_ref()
            .and_then(|id| projects.iter().find(|(pid, _)| pid == id));
        let lead = match current {
            Some((id, title)) => {
                let session = self.session.read(cx);
                let shell = session
                    .shell
                    .projects
                    .iter()
                    .find(|p| p.id.to_string() == *id);
                crate::project_icon::project_icon(shell, title, px(14.), theme)
            }
            None => menu::glyph("layers", theme.muted_foreground.opacity(0.8)),
        };
        let trailing = current
            .map(|(_, title)| title.clone())
            .unwrap_or_else(|| "All projects".into());
        menu::sub(
            "project",
            &self.submenus,
            lead,
            "Project",
            Some(menu::value(trailing, theme)),
            theme,
            cx,
            |cx| {
                let mut rows = vec![
                    menu::group_label("Project", theme).into_any_element(),
                    menu::radio(
                        "pr-project-all",
                        Some(menu::glyph("layers", theme.foreground)),
                        "All projects",
                        self.project.is_none(),
                        theme,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        if this.project.take().is_some() {
                            this.load(cx);
                        }
                        cx.notify();
                    }))
                    .into_any_element(),
                ];
                for (id, title) in projects {
                    let checked = self.project.as_deref() == Some(id.as_str());
                    let glyph = {
                        let session = self.session.read(cx);
                        let shell = session
                            .shell
                            .projects
                            .iter()
                            .find(|p| p.id.to_string() == id);
                        crate::project_icon::project_icon(shell, &title, px(14.), theme)
                    };
                    rows.push(
                        menu::radio(
                            SharedString::from(format!("pr-project-{id}")),
                            Some(glyph),
                            title,
                            checked,
                            theme,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.project.as_deref() != Some(id.as_str()) {
                                this.project = Some(id.clone());
                                this.load(cx);
                            }
                            cx.notify();
                        }))
                        .into_any_element(),
                    );
                }
                rows
            },
        )
    }

    /// `PullRequestFiltersMenu`.
    fn filters_menu(
        &self,
        theme: &Theme,
        focused: bool,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let state = self.state;
        let involvement = self.involvement;
        vec![
            self.radio_submenu(
                "state",
                "State",
                &STATE_OPTIONS,
                state,
                theme,
                cx,
                |this, v| {
                    this.state = v;
                },
            ),
            self.radio_submenu(
                "involvement",
                "Involvement",
                &INVOLVEMENT_OPTIONS,
                involvement,
                theme,
                cx,
                |this, v| this.involvement = v,
            ),
            menu::separator(theme).into_any_element(),
            self.author_submenu(theme, focused, cx),
            self.labels_submenu(theme, focused, cx),
            self.radio_submenu(
                "draft",
                "Draft",
                &DRAFT_OPTIONS,
                self.draft.unwrap_or("all"),
                theme,
                cx,
                |this, v| this.draft = (v != "all").then_some(v),
            ),
            self.radio_submenu(
                "review",
                "Review",
                &REVIEW_OPTIONS,
                self.review.unwrap_or("all"),
                theme,
                cx,
                |this, v| this.review = (v != "all").then_some(v),
            ),
            self.radio_submenu(
                "checks",
                "Checks",
                &CHECKS_OPTIONS,
                self.checks.unwrap_or("all"),
                theme,
                cx,
                |this, v| this.checks = (v != "all").then_some(v),
            ),
            menu::separator(theme).into_any_element(),
            self.project_submenu(theme, cx),
        ]
    }
}

/// A disabled `MenuItem` (`opacity-64`).
fn disabled_row(text: &'static str, theme: &Theme) -> AnyElement {
    div()
        .flex()
        .items_center()
        .min_h(px(28.))
        .px_2()
        .py_1()
        .opacity(0.64)
        .text_color(theme.foreground)
        .child(text)
        .into_any_element()
}

/// `pullRequestLabelColor`: a host's `rrggbb`.
fn label_color(color: &str) -> Option<gpui_kit::Hsla> {
    let hex = color.trim().trim_start_matches('#');
    (hex.len() == 6)
        .then(|| u32::from_str_radix(hex, 16).ok())
        .flatten()
        .map(|rgb| gpui_kit::rgb(rgb).into())
}
