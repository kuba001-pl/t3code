//! The sidebar's thread search (`Sidebar.tsx`, `SidebarThreadHeader.tsx`): the threads whose name
//! matches, then those whose messages do, in place of the list, and the searches made before.

use gpui_kit::component::input::Input;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Context, Entity, FontWeight, InteractiveElement, IntoElement, KeyDownEvent,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, Window, anchored, deferred,
    div, px,
};
use serde_json::json;
use t3_client::t3_protocol::common::ThreadId;
use t3_client::t3_protocol::shell::ThreadShell;

use super::Sidebar;
use super::groups::Rows;
use crate::i18n::t;
use crate::palette::{MessageHost, Messages, hint_line, look_in_messages, named_pull_request};
use crate::prefs::dp;
use crate::project_icon::{icon_size, project_icon_with};
use crate::session::Session;
use crate::settings::store::{held_value, set_client};
use crate::theme::Theme;
use crate::time;
use crate::ui::{Tipped, icon};

const HISTORY_KEY: &str = "threadSearchHistory";
const REMEMBERED: usize = 10;

fn history(cx: &App) -> Vec<String> {
    serde_json::from_value(held_value(HISTORY_KEY, cx)).unwrap_or_default()
}

fn remember(query: &str, cx: &mut App) {
    let query = query.trim();
    if query.is_empty() {
        return;
    }
    let mut queries = history(cx);
    queries.retain(|held| held != query);
    queries.insert(0, query.to_owned());
    queries.truncate(REMEMBERED);
    set_client(vec![(HISTORY_KEY.into(), json!(queries))], cx);
}

#[derive(Default)]
pub(super) struct Search {
    messages: Messages,
    /// The threads found by name, then those found by message.
    rows: Vec<ThreadId>,
    by_name: usize,
    /// What the rows answer.
    rows_for: Option<(String, u64, Vec<ThreadId>)>,
    /// The highlighted row, which follows its thread.
    highlight: Option<ThreadId>,
    history: Vec<String>,
    history_open: bool,
}

impl MessageHost for Sidebar {
    const LIMIT: usize = usize::MAX - 8;
    const LATE_ROOM: usize = 0;
    const PICKS: bool = false;

    fn session(&self) -> &Entity<Session> {
        &self.session
    }

    fn messages(&mut self) -> &mut Messages {
        &mut self.found.messages
    }

    fn interacted(&self) -> bool {
        self.found.highlight.is_some()
    }

    fn takes(&self, thread: &ThreadShell) -> bool {
        let filter = self.arrangement.projects.as_ref();
        crate::palette::searchable(thread)
            && filter.is_none_or(|projects| projects.contains(&thread.project_id))
    }
}

impl Sidebar {
    fn typed(&self, cx: &App) -> String {
        self.search.read(cx).value().to_string()
    }

    pub(super) fn is_searching(&self, cx: &App) -> bool {
        !self.search.read(cx).value().trim().is_empty()
    }

    pub(super) fn search_typed(&mut self, cx: &mut Context<Self>) {
        self.found.highlight = None;
        let typed = self.typed(cx);
        look_in_messages(self, &typed, cx);
        self.scroll.set_offset(gpui_kit::point(px(0.), px(0.)));
        cx.notify();
    }

    /// What the rows of this frame are.
    pub(super) fn refresh_search(&mut self, cx: &mut Context<Self>) {
        self.found.history = history(cx);
        if !self.is_searching(cx) {
            self.found.rows.clear();
            self.found.rows_for = None;
            return;
        }
        let session = self.session.read(cx);
        let hits = self.found.messages.shown().map(|hit| hit.thread.clone());
        let key = (self.typed(cx), session.shell_version, hits.collect());
        if self.found.rows_for.as_ref() == Some(&key) {
            return;
        }
        let threads = session.shell.threads.values();
        let threads = threads.filter(|thread| self.takes(thread));
        let threads = threads.map(|thread| thread.id.clone()).collect();
        let mut found = crate::palette::rank_names(session, threads, &key.0);
        self.found.by_name = found.len();
        for thread in &key.2 {
            if !found.contains(thread) {
                found.push(thread.clone());
            }
        }
        self.found.rows = found;
        self.found.rows_for = Some(key);
    }

    fn found_at(&self) -> usize {
        let lit = self.found.highlight.as_ref();
        lit.and_then(|id| self.found.rows.iter().position(|found| found == id))
            .unwrap_or(0)
    }

    fn clear_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        remember(&self.typed(cx), cx);
        self.set_search("", window, cx);
    }

    fn set_search(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let text = SharedString::from(text.to_owned());
        self.search
            .update(cx, |search, cx| search.set_value(text, window, cx));
        self.search_typed(cx);
    }

    fn open_found(&mut self, id: &ThreadId, cx: &mut Context<Self>) {
        remember(&self.typed(cx), cx);
        let messages = &self.found.messages;
        let hit = messages.shown().find(|hit| hit.thread == *id);
        // A row listed for a message opens find on it, as the palette does.
        let find = hit.map(|hit| hit.find_at(messages.query()));
        let find = find.filter(|_| !self.found_by_name(id));
        self.session.update(cx, |session, cx| {
            session.select_thread(id.clone(), cx);
            if let Some(find) = find {
                cx.emit(crate::session::FindInOpenThread(find));
            }
        });
    }

    fn found_by_name(&self, id: &ThreadId) -> bool {
        self.found
            .rows
            .iter()
            .take(self.found.by_name)
            .any(|found| found == id)
    }

    pub(super) fn search_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let searching = self.is_searching(cx);
        let count = self.found.rows.len();
        match event.keystroke.key.as_str() {
            "escape" if self.found.history_open => {
                self.found.history_open = false;
                cx.notify();
            }
            "escape" if searching => self.clear_search(window, cx),
            "enter" if searching && count == 0 => {
                remember(&self.typed(cx), cx);
                cx.notify();
            }
            "up" | "down" if searching && count > 0 => {
                let step = if event.keystroke.key == "down" {
                    1
                } else {
                    count - 1
                };
                let next = (self.found_at() + step) % count;
                self.found.highlight = Some(self.found.rows[next].clone());
                self.scroll.scroll_to_item(next);
                cx.notify();
            }
            "enter" if searching => {
                let id = self.found.rows[self.found_at()].clone();
                self.open_found(&id, cx);
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    pub(super) fn search_field(
        &self,
        theme: &Theme,
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let hover = theme.sidebar_row_hover;
        let focus = gpui_kit::Focusable::focus_handle(self.search.read(cx), cx);
        let focused = focus.contains_focused(window, cx);
        let accent = theme.accent;
        let button = |id: &'static str, glyph: &'static str| {
            div()
                .id(id)
                .flex()
                .flex_none()
                .size(dp(20.))
                .items_center()
                .justify_center()
                .rounded(dp(4.))
                .cursor_pointer()
                .hover(move |style| style.bg(accent))
                .child(icon(glyph, dp(12.), theme.muted_foreground))
                .on_mouse_down(gpui_kit::MouseButton::Left, |_, window, cx| {
                    window.prevent_default();
                    cx.stop_propagation();
                })
        };
        div()
            .id("sidebar-search")
            .relative()
            .flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .gap_2()
            .h(dp(32.))
            .px_2()
            .rounded(dp(6.))
            .text_sm()
            .font_weight(FontWeight::MEDIUM)
            .hover(move |style| style.bg(hover))
            .when(focused, |row| {
                let ring = div()
                    .absolute()
                    .inset_0()
                    .rounded(dp(6.))
                    .border_1()
                    .border_color(theme.ring.opacity(0.7));
                row.bg(hover).child(ring)
            })
            .capture_key_down(cx.listener(Self::search_key))
            .child(icon("search", dp(16.), theme.sidebar_icon))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(Input::new(&self.search).appearance(false).px_0()),
            )
            .children((!self.found.history.is_empty()).then(|| {
                div()
                    .relative()
                    .flex_none()
                    .child(
                        button("recent-searches", "history")
                            .when(!self.found.history_open, |button| {
                                button.tip(t("Recent searches"))
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.found.history_open = !this.found.history_open;
                                cx.notify();
                            })),
                    )
                    .children(
                        self.found
                            .history_open
                            .then(|| self.history_menu(theme, cx)),
                    )
            }))
            .children(self.is_searching(cx).then(|| {
                button("clear-search", "x")
                    .tip(t("Clear thread search"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.clear_search(window, cx);
                        this.search
                            .update(cx, |search, cx| search.focus(window, cx));
                    }))
            }))
    }

    fn history_menu(&self, theme: &Theme, cx: &Context<Self>) -> AnyElement {
        let entity = cx.entity();
        let pick = |query: String| {
            let entity = entity.clone();
            move |_: &gpui_kit::ClickEvent, window: &mut Window, cx: &mut App| {
                entity.update(cx, |this, cx| {
                    this.found.history_open = false;
                    this.set_search(&query, window, cx);
                });
            }
        };
        let rows = self
            .found
            .history
            .iter()
            .cloned()
            .enumerate()
            .map(|(at, query)| {
                crate::menu::item(("search-query", at), query.clone(), theme)
                    .on_click(pick(query))
                    .into_any_element()
            });
        let panel = crate::menu::surface(theme)
            .min_w(dp(128.))
            .max_w(dp(320.))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.found.history_open = false;
                cx.notify();
            }))
            .children(rows)
            .child(crate::menu::separator(theme))
            .child(
                crate::menu::item("clear-history", t("Clear search history"), theme).on_click(
                    cx.listener(|this, _, window, cx| {
                        this.found.history_open = false;
                        set_client(vec![(HISTORY_KEY.into(), json!([]))], cx);
                        this.set_search("", window, cx);
                    }),
                ),
            );
        div()
            .absolute()
            .top(dp(24.))
            .right_0()
            .child(
                deferred(
                    anchored()
                        .anchor(gpui_kit::Anchor::TopRight)
                        .snap_to_window_with_margin(dp(5.))
                        .child(panel),
                )
                .with_priority(2),
            )
            .into_any_element()
    }

    pub(super) fn found_rows(&self, rows: &Rows, cx: &Context<Self>) -> Vec<AnyElement> {
        let theme = rows.theme;
        if self.found.rows.is_empty() {
            let messages = &self.found.messages;
            let note = if messages.pending() {
                t("Searching thread messages…")
            } else if messages.failed() {
                t("Couldn't search thread messages")
            } else {
                t("No threads found")
            };
            return vec![
                div()
                    .px_2()
                    .py_6()
                    .text_center()
                    .text_xs()
                    .line_height(dp(16.))
                    .text_color(theme.sidebar_muted_foreground)
                    .child(note)
                    .into_any_element(),
            ];
        }
        let lit = self.found_at();
        let threads = &rows.session.shell.threads;
        let found = self.found.rows.iter().enumerate();
        found
            .filter_map(|(at, id)| Some(self.found_row(threads.get(id)?, at == lit, rows, cx)))
            .collect()
    }

    fn found_row(
        &self,
        thread: &ThreadShell,
        lit: bool,
        rows: &Rows,
        cx: &Context<Self>,
    ) -> AnyElement {
        let (session, theme) = (rows.session, rows.theme);
        let active = super::is_open(session, thread);
        let settled = crate::thread_list::is_settled(thread);
        let hovered = self.hovered.as_ref() == Some(&thread.id);
        let projects = &session.shell.projects;
        let project = projects.iter().find(|p| p.id == thread.project_id);
        let hover = theme.sidebar_row_hover;
        let typed = self.typed(cx);
        let messages = &self.found.messages;
        let hit = messages.shown().find(|hit| hit.thread == thread.id);
        let hint = hit
            .filter(|_| !self.found_by_name(&thread.id))
            .map(|hit| hit.hint(messages.query()));
        let title = if thread.title.trim().is_empty() {
            t("New thread").to_owned()
        } else {
            thread.title.clone()
        };
        let (over, open, menu) = (thread.id.clone(), thread.id.clone(), thread.id.clone());
        let line = div()
            .flex()
            .min_w_0()
            .items_center()
            .gap(dp(10.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_weight(if settled {
                        FontWeight::NORMAL
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(if settled && !lit && !active && !hovered {
                        theme.secondary_label.opacity(0.7)
                    } else {
                        theme.foreground
                    })
                    .child(title),
            )
            .children(named_pull_request(session, thread, &typed, theme))
            .child(
                div()
                    .flex_none()
                    .min_w(dp(32.))
                    .text_right()
                    .text_xs()
                    .text_color(theme.muted_foreground.opacity(0.55))
                    .child(time::relative(
                        t3_client::store::activity_timestamp(thread),
                        rows.now,
                    )),
            );
        div()
            .id(SharedString::from(format!("found-{}", thread.id)))
            .relative()
            .children(self.row_card(thread, cx))
            .flex()
            .flex_none()
            .min_h(dp(36.))
            .mb(px(1.))
            .items_center()
            .gap(dp(10.))
            .px(dp(10.))
            .py_1()
            .rounded(dp(6.))
            .text_sm()
            .line_height(dp(20.))
            .cursor_pointer()
            .when_else(
                lit || active,
                |row| row.bg(theme.sidebar_row_active),
                |row| row.hover(move |style| style.bg(hover)),
            )
            .children(project.map(|project| {
                project_icon_with(
                    Some(project),
                    &project.title,
                    icon_size(),
                    theme,
                    settled && !active && !lit && !hovered,
                )
            }))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .flex_col()
                    .child(line)
                    .children(hint.map(|hint| hint_line(&hint, theme))),
            )
            .on_mouse_move(cx.listener({
                let over = over.clone();
                move |this, _, _, cx| {
                    if this.found.highlight.as_ref() != Some(&over) {
                        this.found.highlight = Some(over.clone());
                        cx.notify();
                    }
                }
            }))
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if *hovered || this.hovered.as_ref() == Some(&over) {
                    this.hovered = hovered.then(|| over.clone());
                    if *hovered {
                        this.rest_on_row(&over, cx);
                    } else {
                        this.hide_card();
                    }
                    cx.notify();
                }
            }))
            // The focus stays in the search field, as for Enter.
            .on_mouse_down(gpui_kit::MouseButton::Left, |_, window, _| {
                window.prevent_default();
            })
            .on_mouse_down(
                gpui_kit::MouseButton::Right,
                cx.listener(move |this, event: &gpui_kit::MouseDownEvent, window, cx| {
                    this.hide_card();
                    window.prevent_default();
                    this.open_row_menu(menu.clone(), event.position, window, cx);
                }),
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.hide_card();
                this.open_found(&open, cx);
            }))
            .into_any_element()
    }
}
