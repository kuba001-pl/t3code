//! The thread sidebar, matching the web app's default card list (`sidebar/SidebarChrome.tsx`,
//! `SidebarThreadHeader.tsx`, `SidebarThreadRow.tsx`): active threads by return time, then a
//! Working shelf, then the collapsed Settled shelf.

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, Render, SharedString, StatefulInteractiveElement, Styled, Subscription, Window,
    div, px, svg,
};
use serde_json::Value;
use t3_client::store::{ShellState, ThreadIndicator};
use t3_client::t3_protocol::common::ThreadId;
use t3_client::t3_protocol::shell::{ThreadShell, ThreadStatus};

use crate::project_icon::{ICON_SIZE, project_icon};
use crate::session::{Selection, Session};
use crate::theme::{SIDEBAR_WIDTH, TOPBAR_HEIGHT, Theme};
use crate::ui::{icon, indicator_style, provider_icon, theme};
use crate::{ToggleSidebar, time};

/// `rounded-md`.
const ROW_RADIUS: gpui_kit::Pixels = px(6.);

pub struct Sidebar {
    session: Entity<Session>,
    search: Entity<InputState>,
    settled_open: bool,
    working_open: bool,
    /// The listed threads by shelf, sorted; rebuilt only when the shell or the search changes.
    shelves: Shelves,
    shelves_for: Option<(u64, String)>,
    /// The session state cards show (shell, providers, selection); other changes don't redraw.
    seen: (u64, u64, Selection),
    _subscriptions: Vec<Subscription>,
}

/// Thread ids, most recently returned first.
#[derive(Default)]
struct Shelves {
    active: Vec<ThreadId>,
    working: Vec<ThreadId>,
    settled: Vec<ThreadId>,
}

impl Shelves {
    fn of(shell: &ShellState, query: &str) -> Self {
        let mut visible: Vec<&ThreadShell> = shell
            .threads
            .values()
            .filter(|thread| {
                thread.is_listed() && thread.archived_at.is_none() && thread.deleted_at.is_none()
            })
            .filter(|thread| query.is_empty() || thread.title.to_lowercase().contains(query))
            .collect();
        visible.sort_by_cached_key(|thread| std::cmp::Reverse(returned_at(thread)));
        let mut shelves = Self::default();
        for thread in visible {
            let shelf = if is_settled(thread) {
                &mut shelves.settled
            } else if is_working(thread) {
                &mut shelves.working
            } else {
                &mut shelves.active
            };
            shelf.push(thread.id.clone());
        }
        shelves
    }
}

fn session_key(session: &Session) -> (u64, u64, Selection) {
    (
        session.shell_version,
        session.config_version,
        session.selection.clone(),
    )
}

impl Sidebar {
    pub fn new(session: Entity<Session>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search"));
        let subscriptions = vec![
            cx.observe(&session, |this: &mut Self, session, cx| {
                let seen = session_key(session.read(cx));
                if seen != this.seen {
                    this.seen = seen;
                    cx.notify();
                }
            }),
            cx.subscribe(&search, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }),
        ];
        let seen = session_key(session.read(cx));
        Self {
            session,
            search,
            settled_open: false,
            // `WORKING_SHELF_EXPANDED_KEY` defaults to collapsed on the web.
            working_open: false,
            shelves: Shelves::default(),
            shelves_for: None,
            seen,
            _subscriptions: subscriptions,
        }
    }

    fn header(&self, theme: &Theme) -> impl IntoElement {
        // Debug builds wear the web app's "Dev" stage art (`SidebarStageBackdrop.tsx`), as the
        // web app's dev builds do; release builds draw the plain header.
        let backdrop = cfg!(debug_assertions);
        let hover = theme.accent;
        let (brand, brand_muted, control) = if backdrop {
            let white: gpui_kit::Hsla = gpui_kit::white();
            (white, white.opacity(0.7), white)
        } else {
            (
                theme.foreground,
                theme.muted_foreground,
                theme.sidebar_foreground,
            )
        };
        div()
            .relative()
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .h(TOPBAR_HEIGHT)
            .pr_3()
            .when(backdrop, |header| {
                header.child(
                    gpui_kit::img(if theme.is_dark() {
                        "images/stage-dev-dark.png"
                    } else {
                        "images/stage-dev-light.png"
                    })
                    .absolute()
                    .top_0()
                    .left_0()
                    .w(px(255.33))
                    .h(px(80.)),
                )
            })
            .child(
                div()
                    .id("toggle-sidebar")
                    .ml(px(10.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(28.))
                    .rounded(ROW_RADIUS)
                    .cursor_pointer()
                    .hover(move |style| style.bg(hover))
                    .child(icon("panel-left-close", px(16.), control))
                    .on_click(|_, window, cx| window.dispatch_action(Box::new(ToggleSidebar), cx)),
            )
            .child(
                div()
                    .ml(px(4.))
                    .flex()
                    .items_center()
                    .gap_1()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .child(
                        svg()
                            .path("icons/t3-wordmark.svg")
                            .w(px(16.6))
                            .h(px(10.))
                            .text_color(brand),
                    )
                    .child(div().text_color(brand_muted).child("Code")),
            )
    }

    fn search_row(&self, theme: &Theme, cx: &Context<Self>) -> impl IntoElement {
        let hover = theme.sidebar_row_hover;
        let icon_button = |id: &'static str, name: &'static str| {
            div()
                .id(id)
                .flex()
                .items_center()
                .justify_center()
                .size(px(28.))
                .rounded(ROW_RADIUS)
                .cursor_pointer()
                .hover(move |style| style.bg(hover))
                .child(icon(name, px(16.), theme.sidebar_icon))
        };
        div()
            .flex()
            .flex_none()
            .items_center()
            .h(px(32.))
            .mx(px(8.))
            .mt(px(8.))
            .gap(px(12.))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .h(px(32.))
                    .px_2()
                    .rounded(ROW_RADIUS)
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .child(icon("search", px(16.), theme.sidebar_icon))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.search).appearance(false).px_0()),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .child(icon_button("projects", "folder"))
                    .child(
                        icon_button("new-thread", "square-pen").on_click(cx.listener(
                            |this, _, _, cx| {
                                this.session.update(cx, |session, cx| {
                                    if let Some(project) = session.current_project(cx) {
                                        session.start_draft(project, cx);
                                    }
                                });
                            },
                        )),
                    ),
            )
    }

    fn card(
        &self,
        session: &Session,
        thread: &ThreadShell,
        now: i64,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let active = session.selection == Selection::Thread(thread.id.clone());
        let indicator = ThreadIndicator::of(thread);
        let status = indicator_style(indicator, theme);
        // `shouldRecedeThreadListRow`: busy rows, and read rows with nothing new (an approval
        // the user has seen included), step back.
        let recede = !active
            && match indicator {
                ThreadIndicator::Idle | ThreadIndicator::Working | ThreadIndicator::Preparing => {
                    true
                }
                ThreadIndicator::Approval => !t3_client::store::unseen_completion(thread),
                _ => false,
            };
        let project = session
            .shell
            .projects
            .iter()
            .find(|project| project.id == thread.project_id);
        let project_title = project.map_or("", |project| project.title.as_str());
        let title = if thread.title.trim().is_empty() {
            "New thread".to_owned()
        } else {
            thread.title.clone()
        };
        let trailing = match status {
            Some((label, icon_name, color)) => div()
                .flex()
                .flex_none()
                .items_center()
                .gap_1()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(color)
                .child(icon(icon_name, px(14.), color))
                .child(label)
                .into_any_element(),
            None => div()
                .flex_none()
                .text_xs()
                .text_color(theme.secondary_label)
                .child(time::relative(
                    t3_client::store::activity_timestamp(thread),
                    now,
                ))
                .into_any_element(),
        };
        let id = thread.id.clone();
        let hover = theme.sidebar_row_hover;
        let title_color = if recede {
            theme.sidebar_foreground.opacity(0.75)
        } else {
            theme.sidebar_foreground
        };
        div()
            .id(SharedString::from(format!("thread-{}", thread.id)))
            .py(px(2.))
            .mb(px(1.))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .h(px(78.))
                    .px(px(10.))
                    .py(px(8.))
                    .rounded(ROW_RADIUS)
                    .cursor_pointer()
                    .when_else(
                        active,
                        |row| {
                            row.bg(theme.sidebar_row_active)
                                .when(!theme.is_dark(), |row| {
                                    row.border_1()
                                        .border_color(theme.sidebar_border.opacity(0.7))
                                })
                        },
                        |row| row.hover(move |style| style.bg(hover)),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .h(px(20.))
                            .child(project_icon(project, project_title, ICON_SIZE, theme))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .text_color(theme.secondary_label)
                                    .child(project_title.to_owned()),
                            )
                            .child(trailing),
                    )
                    .child(
                        div()
                            .mt_1()
                            .h(px(20.))
                            .truncate()
                            .text_sm()
                            .line_height(px(20.))
                            .font_weight(if recede {
                                FontWeight::NORMAL
                            } else {
                                FontWeight::MEDIUM
                            })
                            .text_color(title_color)
                            .child(title),
                    )
                    .child(
                        div()
                            .mt(px(2.))
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .h(px(16.))
                            .text_xs()
                            .text_color(theme.secondary_label)
                            .child(icon("monitor", px(14.), theme.icon_muted))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .child(session.environment_label.clone().unwrap_or_default()),
                            )
                            .child(div().opacity(0.6).child(provider_icon(
                                &thread.provider_instance_id,
                                session,
                                px(14.),
                                theme,
                            ))),
                    ),
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.session
                    .update(cx, |session, cx| session.select_thread(id.clone(), cx));
            }))
            .into_any_element()
    }

    fn shelf_header(
        &self,
        id: &'static str,
        label: &'static str,
        count: usize,
        open: bool,
        theme: &Theme,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        let hover = theme.sidebar_row_hover;
        div()
            .id(id)
            .flex()
            .flex_none()
            .items_center()
            .h(px(32.))
            .mx(px(2.))
            .px(px(8.))
            .rounded(ROW_RADIUS)
            .cursor_pointer()
            .hover(move |style| style.bg(hover))
            .text_xs()
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.sidebar_muted_foreground)
            .child(div().flex_1().child(label))
            .child(div().mr(px(8.)).child(count.to_string()))
            .child(icon(
                if open {
                    "chevron-down"
                } else {
                    "chevron-right"
                },
                px(12.),
                theme.sidebar_muted_foreground,
            ))
    }

    fn footer(&self, issues: bool, theme: &Theme) -> impl IntoElement {
        let item = |name: &'static str| {
            div()
                .flex()
                .items_center()
                .justify_center()
                .size(px(32.))
                .child(icon(name, px(16.), theme.sidebar_icon))
        };
        div()
            .flex()
            .flex_none()
            .gap_1()
            .px(px(8.))
            .pb(px(8.))
            .pt_1()
            .child(item("settings"))
            .child(item("git-pull-request-arrow"))
            // Issues only when the server advertises them (`useIssuesSupported`).
            .when(issues, |row| row.child(item("circle-dot")))
            .child(item("chart-no-axes-column"))
    }
}

/// When a thread last came back to the user (`threadInbox.ts` `inboxThreadSortKey`).
fn returned_at(thread: &ThreadShell) -> String {
    let field = |name: &str| {
        thread
            .extra
            .get(name)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    [
        thread.created_at.clone(),
        field("unsettledAt"),
        field("latestRunRequestedAt"),
        field("latestRunCompletedAt"),
    ]
    .into_iter()
    .max()
    .unwrap_or_default()
}

fn is_settled(thread: &ThreadShell) -> bool {
    thread.settled_override.as_deref() == Some("settled")
}

fn is_working(thread: &ThreadShell) -> bool {
    thread.pending_runtime_request.is_none()
        && matches!(
            thread.status,
            ThreadStatus::Preparing
                | ThreadStatus::Queued
                | ThreadStatus::Starting
                | ThreadStatus::Running
                | ThreadStatus::Waiting
        )
}

impl Render for Sidebar {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let query = self.search.read(cx).value().trim().to_lowercase();
        let session = self.session.read(cx);
        let issues = session
            .capabilities
            .as_ref()
            .and_then(|capabilities| capabilities.extra.get("issues"))
            .and_then(Value::as_bool)
            == Some(true);
        let now = time::now();
        let searching = !query.is_empty();
        let key = (session.shell_version, query);
        if self.shelves_for.as_ref() != Some(&key) {
            self.shelves = Shelves::of(&session.shell, &key.1);
            self.shelves_for = Some(key);
        }
        let threads = |ids: &[ThreadId]| -> Vec<&ThreadShell> {
            ids.iter()
                .filter_map(|id| session.shell.threads.get(id))
                .collect()
        };
        let (active, working, settled) = (
            threads(&self.shelves.active),
            threads(&self.shelves.working),
            threads(&self.shelves.settled),
        );

        let mut list = div()
            .id("sidebar-threads")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px(px(8.))
            .pt(px(2.));
        if active.is_empty() && working.is_empty() && settled.is_empty() && !searching {
            list = list.child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_6()
                    .text_xs()
                    .text_color(theme.muted_foreground.opacity(0.6))
                    .child(if session.shell.projects.is_empty() {
                        "No projects yet"
                    } else {
                        "No threads yet"
                    }),
            );
        }
        for thread in &active {
            list = list.child(self.card(session, thread, now, &theme, cx));
        }
        list = list.child(div().flex_1().min_h(px(8.)));
        if !working.is_empty() {
            list = list.child(
                self.shelf_header(
                    "working-shelf",
                    "Working",
                    working.len(),
                    self.working_open,
                    &theme,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.working_open = !this.working_open;
                    cx.notify();
                })),
            );
            if self.working_open {
                for thread in &working {
                    list = list.child(self.card(session, thread, now, &theme, cx));
                }
            }
        }
        // The Settled shelf header shows even when empty (`settled-header` is always listed).
        if !(active.is_empty() && working.is_empty() && settled.is_empty()) {
            list = list.child(
                self.shelf_header(
                    "settled-shelf",
                    "Settled",
                    settled.len(),
                    self.settled_open,
                    &theme,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.settled_open = !this.settled_open;
                    cx.notify();
                })),
            );
            if self.settled_open {
                for thread in &settled {
                    list = list.child(self.card(session, thread, now, &theme, cx));
                }
            }
        }
        div()
            .flex()
            .flex_col()
            .w(SIDEBAR_WIDTH)
            .h_full()
            .bg(theme.sidebar)
            .text_color(theme.sidebar_foreground)
            .border_r_1()
            .border_color(theme.sidebar_border)
            .child(self.header(&theme))
            .child(self.search_row(&theme, cx))
            .child(div().h(px(8.)).flex_none())
            .child(list)
            .child(self.footer(issues, &theme))
    }
}
