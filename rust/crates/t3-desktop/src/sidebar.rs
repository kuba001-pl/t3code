//! The thread sidebar, matching the web app's default card list (`sidebar/SidebarChrome.tsx`,
//! `SidebarThreadHeader.tsx`, `SidebarThreadRow.tsx`): pinned and active threads, then the
//! Working, Snoozed and Settled shelves (`thread_list.rs`). Hovering a card swaps its time for
//! the Snooze and Settle controls.

mod drafts;
mod drag;
mod drop;
mod groups;
mod hover_card;

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext, Bounds, Context, Entity, FontWeight, InteractiveElement,
    IntoElement, ParentElement, Pixels, Render, SharedString, StatefulInteractiveElement, Styled,
    Subscription, Task, Window, deferred, div, px, svg,
};
use serde_json::Value;
use t3_client::store::ThreadIndicator;
use t3_client::t3_protocol::common::ThreadId;
use t3_client::t3_protocol::shell::ThreadShell;

use crate::composer::SavedDrafts;
use crate::context_menu::{KeyOutcome, MenuState};
use crate::project_icon::{ICON_SIZE, project_icon, project_icon_with};
use crate::session::{Selection, Session};
use crate::theme::{TOPBAR_HEIGHT, Theme};
use crate::thread_list::Shelves;
use crate::thread_menu::Entry;
use crate::ui::{icon, indicator_style, popup, provider_icon, theme, tip};
use crate::{ToggleSidebar, snooze, time};

/// `rounded-md`.
const ROW_RADIUS: Pixels = px(6.);

pub struct Sidebar {
    session: Entity<Session>,
    search: Entity<InputState>,
    settled_open: bool,
    working_open: bool,
    snoozed_open: bool,
    /// The listed threads by shelf, sorted; rebuilt when the shell, the settings or the search
    /// change, or a snooze wakes.
    shelves: Shelves,
    shelves_for: Option<(u64, u64, String)>,
    /// Rebuilds the shelves at the next snooze wake.
    wake_timer: Option<(i64, Task<()>)>,
    /// The thread whose snooze menu is open.
    snooze_menu: Option<ThreadId>,
    /// The open row or group menu, and what each id does.
    row_menu: Option<RowMenu>,
    /// The row whose title is being edited, with the title it had.
    renaming: Option<Rename>,
    menu_focus: gpui_kit::FocusHandle,
    /// Each group heading's menu button from its last paint, which its menu opens under.
    group_buttons: Rc<RefCell<HashMap<SharedString, Bounds<Pixels>>>>,
    /// The card under the pointer: its status slot shows the row controls. Held as state, not a
    /// hover style, because the swap changes layout.
    hovered: Option<ThreadId>,
    hover_card: hover_card::HoverCard,
    /// The session state cards show (shell, providers, selection); other changes don't redraw.
    seen: (u64, u64, Selection, crate::session::Page),
    scroll: gpui_kit::ScrollHandle,
    gesture: Option<drag::Gesture>,
    probes: drag::Probes,
    /// The header's toggle, focused when the mobile sheet opens (the sheet's first tab stop).
    pub toggle_focus: gpui_kit::FocusHandle,
    _subscriptions: Vec<Subscription>,
}

type Pick = Box<dyn FnOnce(&mut Sidebar, &mut Window, &mut Context<Sidebar>)>;

struct RowMenu {
    /// The group heading it belongs to, which stays lit.
    group: Option<SharedString>,
    menu: MenuState,
    entries: Vec<(SharedString, Pick)>,
    /// What had the focus before the menu.
    restore: Option<gpui_kit::FocusHandle>,
}

struct Rename {
    thread_id: ThreadId,
    original: String,
    input: Entity<InputState>,
    _events: Subscription,
}

fn session_key(session: &Session) -> (u64, u64, Selection, crate::session::Page) {
    (
        session.shell_version,
        session.config_version,
        session.selection.clone(),
        session.page,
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
            cx.observe_global::<SavedDrafts>(|_, cx| cx.notify()),
        ];
        let seen = session_key(session.read(cx));
        Self {
            toggle_focus: cx.focus_handle(),
            session,
            search,
            settled_open: false,
            // `WORKING_SHELF_EXPANDED_KEY` defaults to collapsed on the web, as Snoozed does.
            working_open: false,
            snoozed_open: false,
            shelves: Shelves::default(),
            shelves_for: None,
            wake_timer: None,
            snooze_menu: None,
            row_menu: None,
            renaming: None,
            menu_focus: cx.focus_handle(),
            group_buttons: Rc::default(),
            hovered: None,
            hover_card: hover_card::HoverCard::default(),
            seen,
            scroll: gpui_kit::ScrollHandle::new(),
            gesture: None,
            probes: drag::Probes::default(),
            _subscriptions: subscriptions,
        }
    }

    fn header(&self, theme: &Theme, mobile: bool) -> impl IntoElement {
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
                // `SidebarStageBackdrop` slices its art from the left (`xMinYMin slice`), so a
                // wider sidebar shows more of it: the art is 2000px wide and clipped here.
                header.child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .right_0()
                        .h(px(80.))
                        .overflow_hidden()
                        .child(
                            gpui_kit::img(if theme.is_dark() {
                                "images/stage-dev-dark.png"
                            } else {
                                "images/stage-dev-light.png"
                            })
                            .w(px(2000.))
                            .h(px(80.)),
                        ),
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
                    .track_focus(&self.toggle_focus)
                    .focus_visible(move |style| {
                        let mut ring = crate::dialog::focus_ring(theme);
                        // On the stage art the control is `variant="media-navigation"`: a white ring.
                        if backdrop {
                            ring.color = gpui_kit::white();
                        }
                        style.shadow(vec![ring])
                    })
                    .child(icon("panel-left-close", px(16.), control))
                    .on_click(|_, window, cx| window.dispatch_action(Box::new(ToggleSidebar), cx)),
            )
            // `SidebarBrand` is `hidden md:flex`.
            .when(!mobile, |header| {
                header.child(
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
            })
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
                    .when(!self.session.read(cx).shell.projects.is_empty(), |row| {
                        row.child(icon_button("projects", "folder"))
                    })
                    .child(
                        // `handleNewThread`: what `chat.new` does; Shift keeps the current project.
                        icon_button("new-thread", "square-pen").on_click(
                            |event: &gpui_kit::ClickEvent, window, cx| {
                                if event.modifiers().shift {
                                    window.dispatch_action(Box::new(crate::NewLocalThread), cx);
                                } else {
                                    window.dispatch_action(Box::new(crate::NewThread), cx);
                                }
                            },
                        ),
                    ),
            )
    }

    fn open_row_menu(
        &mut self,
        thread_id: ThreadId,
        position: gpui_kit::Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let session = self.session.clone();
        let Some(thread) = session.read(cx).shell.threads.get(&thread_id).cloned() else {
            return;
        };
        let (items, entries) = session.update(cx, |session, cx| {
            crate::thread_menu::sidebar_items(session, &thread, cx)
        });
        let entries = entries
            .into_iter()
            .map(|(id, entry)| {
                let thread_id = thread_id.clone();
                let pick: Pick = Box::new(move |this, window, cx| match entry {
                    Entry::Rename => this.start_rename(thread_id, window, cx),
                    Entry::Act(act) => {
                        crate::thread_menu::run(&this.session, thread_id, act, cx);
                    }
                });
                (id, pick)
            })
            .collect();
        self.show_menu(None, MenuState::new(items, position), entries, window, cx);
    }

    fn show_menu(
        &mut self,
        group: Option<SharedString>,
        menu: MenuState,
        entries: Vec<(SharedString, Pick)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.snooze_menu = None;
        self.row_menu = Some(RowMenu {
            group,
            menu,
            entries,
            restore: window.focused(cx),
        });
        window.focus(&self.menu_focus, cx);
        cx.notify();
    }

    fn close_row_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<RowMenu> {
        let menu = self.row_menu.take()?;
        if self.menu_focus.is_focused(window)
            && let Some(restore) = &menu.restore
        {
            window.focus(restore, cx);
        }
        cx.notify();
        Some(menu)
    }

    fn pick_row_menu(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = self.close_row_menu(window, cx) else {
            return;
        };
        if let Some((_, pick)) = menu.entries.into_iter().find(|(entry, _)| entry == id) {
            pick(self, window, cx);
        }
    }

    fn row_menu(&self, theme: &Theme, cx: &Context<Self>) -> Option<AnyElement> {
        let open = self.row_menu.as_ref()?;
        let (pick, hover, dismiss) = (cx.entity(), cx.entity(), cx.entity());
        Some(crate::context_menu::render(
            &open.menu,
            theme,
            move |id, window, cx| pick.update(cx, |this, cx| this.pick_row_menu(id, window, cx)),
            move |target, _, cx| {
                hover.update(cx, |this, cx| {
                    if let Some(open) = this.row_menu.as_mut()
                        && open.menu.hover(target)
                    {
                        cx.notify();
                    }
                });
            },
            move |window, cx| {
                dismiss.update(cx, |this, cx| {
                    this.close_row_menu(window, cx);
                });
            },
        ))
    }

    fn row_menu_key(
        &mut self,
        event: &gpui_kit::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(open) = self.row_menu.as_mut() else {
            return;
        };
        cx.stop_propagation();
        match open.menu.key(&event.keystroke.key) {
            KeyOutcome::Pick(id) => self.pick_row_menu(&id, window, cx),
            KeyOutcome::Dismiss => {
                self.close_row_menu(window, cx);
            }
            KeyOutcome::Moved => cx.notify(),
            KeyOutcome::Ignored => {}
        }
    }

    /// `startThreadRename`: the title becomes a field; Enter or leaving it saves, Escape doesn't.
    fn start_rename(&mut self, thread_id: ThreadId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(original) = self
            .session
            .read(cx)
            .shell
            .threads
            .get(&thread_id)
            .map(|thread| thread.title.clone())
        else {
            return;
        };
        let input = cx.new(|cx| InputState::new(window, cx).default_value(original.clone()));
        input.update(cx, |input, cx| {
            input.focus(window, cx);
            input.select_all(window, cx);
        });
        let events = cx.subscribe(&input, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                this.commit_rename(cx);
            }
        });
        self.renaming = Some(Rename {
            thread_id,
            original,
            input,
            _events: events,
        });
        cx.notify();
    }

    fn commit_rename(&mut self, cx: &mut Context<Self>) {
        use crate::toast::{Kind, Toast, show};
        let Some(rename) = self.renaming.take() else {
            return;
        };
        cx.notify();
        let title = rename.input.read(cx).value().trim().to_owned();
        if title.is_empty() {
            show(
                Toast::new(Kind::Warning, "Thread title cannot be empty"),
                cx,
            );
            return;
        }
        if title == rename.original {
            return;
        }
        self.session.update(cx, |session, cx| {
            session.thread_command(
                "thread.metadata.update",
                &rename.thread_id,
                serde_json::json!({ "title": title }),
                cx,
                |_, error, cx| {
                    if let Some(error) = error {
                        show(
                            Toast::new(Kind::Error, "Failed to rename thread").description(error),
                            cx,
                        );
                    }
                },
            );
        });
    }

    /// `ThreadRenameInput`: `rounded-sm bg-card px-1 text-sm font-medium ring-1 ring-inset`.
    fn rename_input(
        &self,
        thread: &ThreadShell,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> Option<gpui_kit::Div> {
        let rename = self
            .renaming
            .as_ref()
            .filter(|rename| rename.thread_id == thread.id)?;
        Some(
            div()
                .flex_1()
                .min_w_0()
                .h(px(20.))
                .rounded(px(4.))
                .bg(theme.card)
                .border_1()
                .border_color(theme.foreground)
                .px(px(3.))
                .flex()
                .items_center()
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .capture_key_down(cx.listener(|this, event: &gpui_kit::KeyDownEvent, _, cx| {
                    if event.keystroke.key == "escape" {
                        cx.stop_propagation();
                        this.renaming = None;
                        cx.notify();
                    }
                }))
                .child(
                    Input::new(&rename.input)
                        .appearance(false)
                        .px_0()
                        .h(px(18.)),
                ),
        )
    }

    fn card(
        &self,
        session: &Session,
        thread: &ThreadShell,
        section: Section,
        now: i64,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let look = self.look(session, thread, theme, cx);
        let status = indicator_style(ThreadIndicator::of(thread), theme);
        let label = match status {
            Some((label, icon_name, color)) => div()
                .flex()
                .items_center()
                .gap_1()
                .font_weight(FontWeight::MEDIUM)
                .text_color(color)
                .child(icon(icon_name, px(14.), color))
                .child(label)
                .into_any_element(),
            None => div()
                .text_color(theme.secondary_label)
                .child(time::relative(
                    t3_client::store::activity_timestamp(thread),
                    now,
                ))
                .into_any_element(),
        };
        let menu_open = self.snooze_menu.as_ref() == Some(&thread.id);
        let show_controls = menu_open || self.hovered.as_ref() == Some(&thread.id);
        let controls =
            show_controls.then(|| self.row_controls(thread, section, menu_open, false, theme, cx));
        let lifted = self.lifted(&thread.id);
        let badge = lifted.map(|lifted| lifted.badge(theme));
        let trailing =
            div()
                .relative()
                .flex()
                .flex_none()
                .h(px(20.))
                .items_stretch()
                .justify_end()
                .text_xs()
                .when(!show_controls, |slot| {
                    slot.child(badge.unwrap_or_else(|| {
                        div().flex().items_center().child(label).into_any_element()
                    }))
                })
                .children(controls);
        self.row_shell(thread, cx)
            .py(px(2.))
            .mb(px(1.))
            .when(lifted.is_some_and(|row| row.in_group), |row| {
                row.pl(px(20.))
            })
            .child(
                self.surface(look.active, look.draft, menu_open, lifted, theme)
                    .flex()
                    .flex_col()
                    .h(px(78.))
                    .px(px(10.))
                    .py(px(8.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .h(px(20.))
                            .children(look.draft.then(|| draft_mark(theme)))
                            .child(project_icon(
                                look.project,
                                look.project_title,
                                ICON_SIZE,
                                theme,
                            ))
                            .when(
                                lifted.map_or(section == Section::Pinned, |row| row.shows_pin),
                                |line| {
                                    line.child(icon(
                                        "pin",
                                        px(12.),
                                        theme.muted_foreground.opacity(0.65),
                                    ))
                                },
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .text_color(theme.secondary_label)
                                    .child(look.project_title.to_owned()),
                            )
                            .child(trailing),
                    )
                    .child(match self.rename_input(thread, theme, cx) {
                        Some(input) => input.mt_1().flex_none().w_full(),
                        None => div()
                            .mt_1()
                            .h(px(20.))
                            .truncate()
                            .text_sm()
                            .line_height(px(20.))
                            .font_weight(look.weight)
                            .text_color(look.color)
                            .child(look.title),
                    })
                    .child(self.meta_line(session, thread, false, theme)),
            )
            .into_any_element()
    }

    /// A row's hover, menu, rename and open handling around its surface.
    fn row_shell(
        &self,
        thread: &ThreadShell,
        cx: &Context<Self>,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        let (id, hover_id, menu_id) = (thread.id.clone(), thread.id.clone(), thread.id.clone());
        let press_id = thread.id.clone();
        div()
            .id(SharedString::from(format!("thread-{}", thread.id)))
            .relative()
            .children(self.row_card(thread, cx))
            .on_mouse_down(
                gpui_kit::MouseButton::Left,
                cx.listener(move |this, event: &gpui_kit::MouseDownEvent, _, cx| {
                    this.hide_card();
                    this.press(drag::Key::Thread(press_id.clone()), event.position, cx);
                    cx.notify();
                }),
            )
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if this.dragging().is_none()
                    && (*hovered || this.hovered.as_ref() == Some(&hover_id))
                {
                    this.hovered = hovered.then(|| hover_id.clone());
                    if *hovered {
                        this.rest_on_row(&hover_id, cx);
                    } else {
                        this.hide_card();
                    }
                    cx.notify();
                }
            }))
            .on_mouse_down(
                gpui_kit::MouseButton::Right,
                cx.listener(move |this, event: &gpui_kit::MouseDownEvent, window, cx| {
                    this.hide_card();
                    // Keeps an ancestor from taking the focus the menu asks for.
                    window.prevent_default();
                    this.open_row_menu(menu_id.clone(), event.position, window, cx);
                }),
            )
            .on_click(
                cx.listener(move |this, event: &gpui_kit::ClickEvent, window, cx| {
                    if event.click_count() == 2 {
                        this.start_rename(id.clone(), window, cx);
                        return;
                    }
                    this.session
                        .update(cx, |session, cx| session.select_thread(id.clone(), cx));
                }),
            )
    }

    /// `rowSurfaceClassName`.
    fn surface(
        &self,
        active: bool,
        draft: bool,
        menu_open: bool,
        lifted: Option<drag::Lifted>,
        theme: &Theme,
    ) -> gpui_kit::Div {
        if let Some(lifted) = lifted {
            let hover = lifted.hovered.then_some(theme.sidebar_row_hover);
            let base = theme.sidebar.blend(hover.unwrap_or_default());
            return div()
                .rounded(ROW_RADIUS)
                .bg(base.blend(theme.sidebar_row_active))
                .shadow_lg()
                .map(crate::ui::css_blur);
        }
        let (rest, hover) = if draft {
            (theme.warning.opacity(0.04), theme.warning.opacity(0.08))
        } else {
            (gpui_kit::transparent_black(), theme.sidebar_row_hover)
        };
        div().rounded(ROW_RADIUS).cursor_pointer().when_else(
            active,
            |row| {
                row.bg(theme.sidebar_row_active)
                    // An inset ring, which takes no room as a border would.
                    .when(!theme.is_dark(), |row| {
                        row.relative().child(
                            div()
                                .absolute()
                                .inset_0()
                                .rounded(ROW_RADIUS)
                                .border_1()
                                .border_color(theme.sidebar_border.opacity(0.7)),
                        )
                    })
            },
            |row| {
                row.bg(if menu_open { hover } else { rest })
                    .hover(move |style| style.bg(hover))
            },
        )
    }

    fn look<'a>(
        &self,
        session: &'a Session,
        thread: &ThreadShell,
        theme: &Theme,
        cx: &App,
    ) -> Look<'a> {
        let active = is_open(session, thread);
        // `shouldRecedeThreadListRow`: busy rows, and read rows with nothing new (an approval
        // the user has seen included), step back.
        let recede = !active
            && match ThreadIndicator::of(thread) {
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
        Look {
            active,
            draft: !active && SavedDrafts::has(&thread.id, cx),
            title: if thread.title.trim().is_empty() {
                "New thread".to_owned()
            } else {
                thread.title.clone()
            },
            weight: if recede {
                FontWeight::NORMAL
            } else {
                FontWeight::MEDIUM
            },
            // A receded title comes forward under the pointer (`group-hover:text-foreground`).
            color: if recede
                && self.hovered.as_ref() != Some(&thread.id)
                && !self.lifted(&thread.id).is_some_and(|row| row.hovered)
            {
                theme.sidebar_foreground.opacity(0.75)
            } else {
                theme.sidebar_foreground
            },
            project,
            project_title: project.map_or("", |project| project.title.as_str()),
        }
    }

    /// The row's last line: the machine, the linked pull request and issue, the provider.
    fn meta_line(
        &self,
        session: &Session,
        thread: &ThreadShell,
        outline: bool,
        theme: &Theme,
    ) -> gpui_kit::Div {
        // Answers are keyed by the project's repository; "No project" has none to match.
        let machine = session.machine(thread.server);
        let scratch = session
            .project_root(&thread.project_id)
            .zip(machine.scratch_root())
            .is_some_and(|(root, scratch)| {
                root.trim_end_matches('/') == scratch.trim_end_matches('/')
            });
        let observed_prs = (!scratch).then_some(&session.observed_prs);
        let mut badges = self.link_badges(session, thread, observed_prs, theme);
        // An outline row ends with the pull request, a card with the issue.
        if outline {
            badges.reverse();
        }
        div()
            .mt(px(2.))
            .flex()
            .items_center()
            .gap(px(6.))
            .h(px(16.))
            .text_xs()
            .text_color(theme.secondary_label)
            .child(icon(machine.icon(), px(14.), theme.icon_muted))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(machine.environment_label().to_owned()),
            )
            .children(badges)
            .child(div().opacity(0.6).child(provider_icon(
                &thread.provider_instance_id,
                machine,
                px(14.),
                theme,
            )))
    }

    /// A Snoozed or Settled row (the web's `slim` variant): the dimmed project mark, the title
    /// and the wake or settle time, which hover swaps for Wake or Un-settle.
    fn slim_row(
        &self,
        session: &Session,
        thread: &ThreadShell,
        section: Section,
        now: i64,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let active = is_open(session, thread);
        let hovered = self.hovered.as_ref() == Some(&thread.id);
        let lit = active || hovered;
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
        let settled_at = thread
            .settled_at
            .as_deref()
            .unwrap_or_else(|| t3_client::store::activity_timestamp(thread));
        let lifted = self.lifted(&thread.id);
        let trailing = if let Some(lifted) = lifted {
            lifted.badge(theme)
        } else if hovered {
            self.row_controls(thread, section, false, false, theme, cx)
        } else if section == Section::Snoozed {
            snooze_label(snooze::snoozed_until(thread).unwrap_or_default(), theme)
        } else {
            div()
                .flex()
                .items_center()
                .text_xs()
                .text_color(theme.secondary_label)
                .child(time::relative(settled_at, now))
                .into_any_element()
        };
        let draft = !active && SavedDrafts::has(&thread.id, cx);
        self.row_shell(thread, cx)
            .mb(px(1.))
            .when(lifted.is_some_and(|row| row.in_group), |row| {
                row.pl(px(20.))
            })
            .child(
                self.surface(active, draft, false, lifted, theme)
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .h(px(36.))
                    .px(px(10.))
                    .child(project_icon_with(
                        project,
                        project_title,
                        ICON_SIZE,
                        theme,
                        !hovered && (section == Section::Settled || !active),
                    ))
                    .children(draft.then(|| draft_mark(theme)))
                    .child(match self.rename_input(thread, theme, cx) {
                        Some(input) => input.mx(px(-4.)),
                        None => div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .line_height(px(20.))
                            .text_color(if lit {
                                theme.sidebar_foreground
                            } else {
                                theme.secondary_label
                            })
                            .child(title),
                    })
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .h(px(24.))
                            .min_w(px(32.))
                            .items_center()
                            .justify_end()
                            .child(trailing),
                    ),
            )
            .into_any_element()
    }

    /// The status slot's hover controls (`SidebarThreadRow.tsx`): Snooze and Settle on listed
    /// rows, Wake on snoozed rows, Un-settle on settled rows. `compact` rows show icons alone.
    fn row_controls(
        &self,
        thread: &ThreadShell,
        section: Section,
        menu_open: bool,
        compact: bool,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let muted = theme.muted_foreground;
        let foreground = theme.foreground;
        let control = |id: &'static str, glyph: &'static str, size: f32| {
            div()
                .id(id)
                .flex()
                .items_center()
                .gap_1()
                .px(px(6.))
                .rounded(ROW_RADIUS)
                .cursor_pointer()
                .text_xs()
                .text_color(muted)
                .hover(move |style| style.text_color(foreground))
                .child(icon(glyph, px(size), muted))
        };
        let thread_id = thread.id.clone();
        let session = self.session.clone();
        let buttons: Vec<AnyElement> = match section {
            Section::Snoozed => vec![
                control("wake", "alarm-clock-off", 12.)
                    .tooltip(tip("Wake thread now"))
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        session.update(cx, |session, cx| session.unsnooze(thread_id.clone(), cx));
                    })
                    .into_any_element(),
            ],
            Section::Settled => vec![
                control("unsettle", "undo-2", 14.)
                    .tooltip(tip("Un-settle thread"))
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        session.update(cx, |session, cx| session.unsettle(thread_id.clone(), cx));
                    })
                    .into_any_element(),
            ],
            _ => {
                let mut buttons = Vec::new();
                if snooze::can_snooze(thread) {
                    let menu_id = thread.id.clone();
                    buttons.push(
                        div()
                            .relative()
                            .flex()
                            .child(
                                control("snooze", "clock", 12.)
                                    .when(!menu_open, |button| button.tooltip(tip("Snooze thread")))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.snooze_menu =
                                            if this.snooze_menu.as_ref() == Some(&menu_id) {
                                                None
                                            } else {
                                                Some(menu_id.clone())
                                            };
                                        cx.notify();
                                    })),
                            )
                            .children(menu_open.then(|| self.snooze_menu(thread, theme, cx)))
                            .into_any_element(),
                    );
                }
                buttons.push(
                    control("settle", "check", if compact { 12. } else { 14. })
                        .when_else(
                            compact,
                            |button| button.px_2().mr(px(-8.)),
                            |button| button.mr(px(-4.)).child("Settle"),
                        )
                        .tooltip(tip("Settle thread"))
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            session.update(cx, |session, cx| session.settle(thread_id.clone(), cx));
                        })
                        .into_any_element(),
                );
                buttons
            }
        };
        let card = !compact && !matches!(section, Section::Snoozed | Section::Settled);
        let discard = (card && SavedDrafts::has(&thread.id, cx)).then(|| {
            let (session, thread_id) = (self.session.clone(), thread.id.clone());
            control("discard-draft", "x", 14.)
                .tooltip(tip("Discard draft"))
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    session.update(cx, |session, cx| {
                        session.discard_draft(thread_id.clone(), cx);
                    });
                })
        });
        div()
            .flex()
            .items_stretch()
            .children(discard)
            .children(buttons)
            .into_any_element()
    }

    /// `SnoozeMenuButton`'s popup: the presets with their wake times, then "Custom…", which opens
    /// the custom snooze dialog.
    fn snooze_menu(&self, thread: &ThreadShell, theme: &Theme, cx: &Context<Self>) -> AnyElement {
        let presets = {
            let session = self.session.read(cx);
            snooze::presets(session.snooze_presets.as_ref(), time::now_ms())
        };
        let hover = theme.accent;
        let has_presets = !presets.is_empty();
        let custom_thread = thread.id.clone();
        let custom = div()
            .id("snooze-custom")
            .flex()
            .items_center()
            .min_h(px(28.))
            .px_2()
            .py_1()
            .rounded(px(4.))
            .cursor_pointer()
            .text_sm()
            .line_height(px(20.))
            .text_color(theme.foreground)
            .hover(move |style| style.bg(hover))
            .child("Custom…")
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.snooze_menu = None;
                let thread_id = custom_thread.clone();
                this.session.update(cx, |_, cx| {
                    cx.emit(crate::session::RequestCustomSnooze(vec![thread_id]));
                });
            }));
        let separator = has_presets.then(|| div().mx_2().my_1().h(px(1.)).bg(theme.border));
        let rows = presets.into_iter().enumerate().map(|(index, preset)| {
            let thread_id = thread.id.clone();
            div()
                .id(("snooze-preset", index))
                .flex()
                .items_center()
                .gap_2()
                .min_h(px(28.))
                .px_2()
                .py_1()
                .rounded(px(4.))
                .cursor_pointer()
                .text_sm()
                .line_height(px(20.))
                .text_color(theme.foreground)
                .hover(move |style| style.bg(hover))
                .child(preset.label)
                .child(
                    div()
                        .ml_auto()
                        .pl_4()
                        .flex_none()
                        .text_color(theme.secondary_label)
                        .child(preset.when),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.snooze_menu = None;
                    let until = preset.until.clone();
                    this.session.update(cx, |session, cx| {
                        session.snooze(thread_id.clone(), until, cx);
                    });
                }))
        });
        // `side="bottom" align="end"`; the sidebar's left edge leaves no room for that, so the
        // web's collision avoidance opens it from the trigger's left edge instead.
        deferred(
            div().absolute().top(px(24.)).left_0().child(
                popup(theme)
                    .id("snooze-menu")
                    .min_w(px(160.))
                    .p_1()
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                        this.snooze_menu = None;
                        cx.notify();
                    }))
                    .children(rows)
                    .children(separator)
                    .child(custom),
            ),
        )
        .with_priority(1)
        .into_any_element()
    }

    fn shelf_header(&self, section: Section, theme: &Theme) -> gpui_kit::Stateful<gpui_kit::Div> {
        let shelves = &self.shelves;
        let (id, label, count, open) = match section {
            Section::Working => (
                "working-shelf",
                "Working",
                shelves.working.len(),
                self.working_open,
            ),
            Section::Snoozed => (
                "snoozed-shelf",
                "Snoozed",
                shelves.snoozed.len(),
                self.snoozed_open,
            ),
            _ => (
                "settled-shelf",
                "Settled",
                shelves.settled.len(),
                self.settled_open,
            ),
        };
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

    /// `ThreadPullRequestBadgeControl` and `ThreadLinkedIssueBadgeControl` on the row's second
    /// line: the state glyph and the number (or `+n` for several).
    fn link_badges(
        &self,
        session: &Session,
        thread: &ThreadShell,
        observed_prs: Option<&HashMap<String, crate::session::PrObservation>>,
        theme: &Theme,
    ) -> Vec<AnyElement> {
        let observed_for = |link: &Value| {
            observed_prs.and_then(|seen| link["url"].as_str().and_then(|url| seen.get(url)))
        };
        let badge = |glyph: &'static str, tone: gpui_kit::Hsla, text: String| {
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap_1()
                .text_xs()
                .text_color(tone)
                .child(icon(glyph, px(12.), tone))
                .child(text)
                .into_any_element()
        };
        let mut badges = Vec::new();
        let mut prs: Vec<&Value> = thread
            .extra
            .get("pullRequests")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|link| link["source"].as_str() != Some("stack-dismissed"))
            .collect();
        // Without links the branch's pull request shows, once an answer for it has been seen.
        if prs.is_empty() {
            prs.extend(
                thread
                    .extra
                    .get("branchPullRequest")
                    .filter(|pr| observed_for(pr).is_some()),
            );
        }
        if let Some(first) = prs.first() {
            // `summary ?? link.snapshot`: an answer seen this session wins over the snapshot.
            let snapshot = &first["snapshot"];
            let observed = observed_for(first);
            let state = observed
                .map(|seen| seen.state.as_str())
                .or_else(|| snapshot["state"].as_str());
            let is_draft = observed
                .and_then(|seen| seen.is_draft)
                .or_else(|| snapshot["isDraft"].as_bool())
                == Some(true);
            let (glyph, tone) = match state {
                Some("open") if is_draft => crate::branch_toolbar::pr_state_glyph("draft", theme),
                Some(state) => crate::branch_toolbar::pr_state_glyph(state, theme),
                None => (
                    crate::branch_toolbar::pr_state_glyph("open", theme).0,
                    theme.muted_foreground,
                ),
            };
            let text = if prs.len() == 1 {
                first["number"].as_u64().unwrap_or(0).to_string()
            } else {
                format!("+{}", prs.len())
            };
            // One pull request opens it (`handlePrClick`): in the row's right panel while a
            // thread is shown, else on the git host. Several open the Linked items list.
            match first["url"].as_str().filter(|_| prs.len() == 1) {
                Some(url) => {
                    let url = url.to_owned();
                    let thread_id = thread.id.clone();
                    let session = self.session.clone();
                    badges.push(
                        div()
                            .id(SharedString::from(format!("thread-pr-badge-{thread_id}")))
                            .cursor_pointer()
                            // `InlineButton`: underlined on hover.
                            .hover(Styled::underline)
                            .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .on_click(move |event, _, cx| {
                                cx.stop_propagation();
                                let keys = event.modifiers();
                                let external =
                                    keys.platform || keys.control || keys.shift || keys.alt;
                                let in_app = crate::settings::store::client_value(
                                    "pullRequestLinksOpenInApp",
                                    cx,
                                ) != Value::Bool(false);
                                let on_thread = {
                                    let session = session.read(cx);
                                    session.page == crate::session::Page::Chat
                                        && matches!(session.selection, Selection::Thread(_))
                                };
                                if in_app && !external && on_thread {
                                    session.update(cx, |_, cx| {
                                        cx.emit(crate::session::OpenPullRequest {
                                            thread_id: thread_id.clone(),
                                            url: url.clone(),
                                        });
                                    });
                                } else {
                                    cx.open_url(&url);
                                }
                            })
                            .child(badge(glyph, tone, text))
                            .into_any_element(),
                    );
                }
                None => badges.push(self.list_badge("pr", thread, badge(glyph, tone, text))),
            }
        }
        if let Some((glyph, tone, text)) = session.issue_badge(thread, theme) {
            badges.push(self.list_badge("issue", thread, badge(glyph, tone, text)));
        }
        badges
    }

    /// A badge that opens the thread's Linked items list (`onOpenList`).
    fn list_badge(&self, kind: &str, thread: &ThreadShell, badge: AnyElement) -> AnyElement {
        let session = self.session.clone();
        let thread_id = thread.id.clone();
        div()
            .id(SharedString::from(format!(
                "thread-{kind}-list-{thread_id}"
            )))
            .cursor_pointer()
            .hover(Styled::underline)
            .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                session.update(cx, |_, cx| {
                    cx.emit(crate::session::OpenLinkedItems(thread_id.clone()));
                });
            })
            .child(badge)
            .into_any_element()
    }

    fn footer(&self, issues: bool, theme: &Theme, cx: &Context<Self>) -> impl IntoElement {
        let hover = theme.sidebar_row_hover;
        let item = |name: &'static str, label: &'static str| {
            div()
                .id(label)
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .size(px(32.))
                .rounded(ROW_RADIUS)
                .cursor_pointer()
                .hover(move |style| style.bg(hover))
                .tooltip(tip(label))
                .child(icon(name, px(16.), theme.sidebar_icon))
        };
        let session = self.session.read(cx);
        let undo = session.undo.as_ref().map(|notice| {
            let label = match crate::keybindings::shortcut("thread.undo", "mod+z", cx) {
                Some(spec) => format!("{} to undo", crate::keybindings::label(&spec)),
                None => "Undo".to_owned(),
            };
            let session = self.session.clone();
            div()
                .flex()
                .flex_1()
                .min_w_0()
                // A summary that does not fit beside the button wraps into the clipped line.
                .flex_row_reverse()
                .flex_wrap()
                .gap_x_1()
                .h(px(24.))
                .overflow_hidden()
                .whitespace_nowrap()
                .text_size(px(10.))
                .line_height(px(24.))
                .text_color(theme.sidebar_muted_foreground)
                .child(
                    crate::ui::inline_button("undo-thread-action", label, theme).on_click(
                        move |_, _, cx| {
                            session.update(cx, |session, cx| {
                                session.undo_thread_action(cx);
                            });
                        },
                    ),
                )
                .child(notice.summary())
        });
        if session.page != crate::session::Page::Chat {
            // `isSidebarUtilityPage`: one Back button in place of the utility icons.
            let session = self.session.clone();
            return div()
                .flex()
                .flex_none()
                .items_center()
                .px(px(8.))
                .pb(px(8.))
                .pt_1()
                .child(
                    div()
                        .id("sidebar-back")
                        .flex()
                        .flex_1()
                        .items_center()
                        .gap_2()
                        .h(px(32.))
                        .px_2()
                        .rounded(ROW_RADIUS)
                        .cursor_pointer()
                        .hover(move |style| style.bg(hover))
                        .text_sm()
                        .text_color(theme.sidebar_foreground)
                        .on_click(move |_, _, cx| {
                            session.update(cx, |session, cx| {
                                session.open_page(crate::session::Page::Chat, cx);
                            });
                        })
                        .child(icon("arrow-left", px(16.), theme.sidebar_icon))
                        .child("Back"),
                );
        }
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap_1()
            .px(px(8.))
            .pb(px(8.))
            .pt_1()
            .child(item("settings", "Settings").on_click({
                let session = self.session.clone();
                move |_, _, cx| {
                    session.update(cx, |_, cx| {
                        cx.emit(crate::session::OpenSettings("/settings/general"));
                    });
                }
            }))
            .child({
                let session = self.session.clone();
                item("git-pull-request-arrow", "Pull requests").on_click(move |_, _, cx| {
                    session.update(cx, |session, cx| {
                        session.open_page(crate::session::Page::PullRequests, cx);
                    });
                })
            })
            // Issues only when the server advertises them (`useIssuesSupported`).
            .when(issues, |row| {
                let session = self.session.clone();
                row.child(item("circle-dot", "Issues").on_click(move |_, _, cx| {
                    session.update(cx, |session, cx| {
                        session.open_page(crate::session::Page::Issues, cx);
                    });
                }))
            })
            .child({
                let session = self.session.clone();
                item("chart-no-axes-column", "Usage").on_click(move |_, _, cx| {
                    session.update(cx, |_, cx| cx.emit(crate::session::OpenUsage));
                })
            })
            .children(undo)
    }

    /// The shelves for this frame, rebuilt when the shell, the search or a snooze wake changes.
    fn refresh_shelves(&mut self, query: String, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        let key = (session.shell_version, session.config_version, query);
        if self.shelves_for.as_ref() == Some(&key) {
            return;
        }
        let grouped = session.lists_groups();
        self.shelves = Shelves::of(&session.shell, &key.2, time::now_ms(), grouped);
        self.shelves_for = Some(key);
        let Some(wake) = self.shelves.next_wake_ms else {
            self.wake_timer = None;
            return;
        };
        if self.wake_timer.as_ref().is_some_and(|(at, _)| *at == wake) {
            return;
        }
        let delay = (wake - time::now_ms()).max(0) as u64;
        let task = cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(delay + 50))
                .await;
            let _ = this.update(cx, |this, cx| {
                this.shelves_for = None;
                this.wake_timer = None;
                cx.notify();
            });
        });
        self.wake_timer = Some((wake, task));
    }
}

/// How a row shows its thread's title and project.
struct Look<'a> {
    active: bool,
    draft: bool,
    title: String,
    weight: FontWeight,
    color: gpui_kit::Hsla,
    project: Option<&'a t3_client::t3_protocol::shell::ProjectShell>,
    project_title: &'a str,
}

/// When a snoozed thread wakes.
/// `draftIndicator`: the thread has text its composer has not sent.
fn draft_mark(theme: &Theme) -> impl IntoElement {
    div()
        .id("draft-mark")
        .flex_none()
        .tooltip(tip("Unsent draft"))
        .child(icon("square-pen", px(12.), theme.warning_foreground))
}

fn snooze_label(until: &str, theme: &Theme) -> AnyElement {
    div()
        .flex()
        .items_center()
        .gap_1()
        .text_xs()
        .text_color(theme.info_foreground)
        .child(icon("alarm-clock", px(12.), theme.info_foreground))
        .child(snooze::wake_label(until, time::now_ms()))
        .into_any_element()
}

/// Only the chat route marks its thread (the PR and issues pages select none).
fn is_open(session: &Session, thread: &ThreadShell) -> bool {
    session.page == crate::session::Page::Chat
        && matches!(&session.selection, Selection::Thread(id) if *id == thread.id)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Section {
    Pinned,
    Active,
    Working,
    Snoozed,
    Settled,
}

impl Render for Sidebar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.session.update(cx, Session::fetch_issue_states);
        let theme = theme(cx).clone();
        let query = self.search.read(cx).value().trim().to_lowercase();
        self.refresh_shelves(query.clone(), cx);
        let toggled = crate::thread_groups::toggled(cx);
        let session = self.session.read(cx);
        let issues = (session.machines.iter()).any(|machine| machine.supports("issues"));
        let now = time::now();
        let searching = !query.is_empty();
        let threads = |ids: &[ThreadId]| -> Vec<&ThreadShell> {
            ids.iter()
                .filter_map(|id| session.shell.threads.get(id))
                .collect()
        };
        let shelves = &self.shelves;
        let (pinned, active, working, snoozed, settled) = (
            threads(&shelves.pinned),
            threads(&shelves.active),
            threads(&shelves.working),
            threads(&shelves.snoozed),
            threads(&shelves.settled),
        );
        let listed = pinned.len() + active.len() + working.len() + snoozed.len() + settled.len();

        // `SidebarGroup`: no top inset, 8px under the last row.
        let mut list = div()
            .id("sidebar-threads")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .px(px(8.))
            .pb(px(8.));
        let drafts = if searching {
            Vec::new()
        } else {
            self.draft_block(session, &theme, cx)
        };
        if listed == 0 && drafts.is_empty() && !searching {
            list = list.child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_6()
                    .text_xs()
                    .line_height(px(16.))
                    .text_color(theme.muted_foreground.opacity(0.6))
                    .child(if session.shell.projects.is_empty() {
                        "No projects yet"
                    } else {
                        "No threads yet"
                    })
                    .when(session.shell.projects.is_empty(), |empty| {
                        let hover = theme.sidebar_row_hover;
                        let lit = theme.sidebar_foreground;
                        empty.child(
                            div()
                                .id("sidebar-add-project")
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .px(px(10.))
                                .py_1()
                                .rounded(px(6.))
                                .border_1()
                                .border_color(theme.sidebar_border)
                                .text_size(px(11.))
                                .line_height(px(16.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.sidebar_muted_foreground)
                                .cursor_pointer()
                                .hover(move |style| style.bg(hover).text_color(lit))
                                .child(div().mx(px(-2.)).child(icon(
                                    "plus",
                                    px(12.),
                                    theme.sidebar_muted_foreground,
                                )))
                                .child("Add project")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.session.update(cx, |_, cx| {
                                        cx.emit(crate::session::OpenAddProject);
                                    });
                                })),
                        )
                    }),
            );
        }
        let rows = groups::Rows {
            session,
            toggled: &toggled,
            now,
            theme: &theme,
        };
        let probed = |end, cell| drag::probe(cx.entity(), Some(self.scroll.clone()), end, cell);
        list = list.children(drafts).child(
            div()
                .relative()
                .flex_none()
                .child(probed(false, |probes| &probes.start)),
        );
        if let Some(drag) = self.dragging() {
            list = list.children(self.drag_list(drag, &rows, cx));
        } else {
            list = list
                .children(self.section(&pinned, Section::Pinned, &rows, cx))
                .children(self.section(&active, Section::Active, &rows, cx))
                .child(
                    div()
                        .relative()
                        .flex_1()
                        .child(probed(true, |probes| &probes.shelf)),
                );
        }
        for (section, threads, open) in [
            (Section::Working, &working, self.working_open),
            (Section::Snoozed, &snoozed, self.snoozed_open),
            (Section::Settled, &settled, self.settled_open),
        ] {
            // A drag draws the shelves itself.
            if self.dragging().is_some() {
                continue;
            }
            // The Settled header shows even when empty (`settled-header` is always listed).
            if threads.is_empty() && (section != Section::Settled || listed == 0) {
                continue;
            }
            list = list.child(self.shelf_header(section, &theme).on_click(cx.listener(
                move |this, _, _, cx| {
                    let open = match section {
                        Section::Working => &mut this.working_open,
                        Section::Snoozed => &mut this.snoozed_open,
                        _ => &mut this.settled_open,
                    };
                    *open = !*open;
                    cx.notify();
                },
            )));
            list = if open {
                list.children(self.section(threads, section, &rows, cx))
            } else {
                // A closed shelf still shows the open thread's row.
                let open = threads.iter().find(|thread| is_open(session, thread));
                list.children(open.map(|thread| self.row(thread, section, &rows, cx)))
            };
        }
        let background = if crate::theme::is_mobile(window) {
            crate::theme::sidebar_sheet_surface(&theme)
        } else {
            theme.sidebar
        };
        div()
            .flex()
            .flex_col()
            .w(crate::theme::sidebar_width(window))
            .h_full()
            .bg(background)
            .text_color(theme.sidebar_foreground)
            .border_r_1()
            .border_color(theme.sidebar_border)
            .child(self.header(&theme, crate::theme::is_mobile(window)))
            .child(self.search_row(&theme, cx))
            .child(div().h(px(8.)).flex_none())
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .child(list)
                    .child(crate::ui::scroll_fades(&self.scroll, 12., background)),
            )
            .child(self.footer(issues, &theme, cx))
            .child(div().absolute().top_0().child(drag::probe(
                cx.entity(),
                None,
                false,
                |probes| &probes.origin,
            )))
            .children(self.drag_layer(&rows, cx))
            .children(self.drag_listener(cx))
            .child(
                div()
                    .absolute()
                    .track_focus(&self.menu_focus)
                    .on_key_down(cx.listener(Self::row_menu_key))
                    .children(self.row_menu(&theme, cx)),
            )
    }
}
