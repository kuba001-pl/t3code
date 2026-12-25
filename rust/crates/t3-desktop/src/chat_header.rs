//! The open thread's breadcrumbs in the top bar (`chat/ChatHeader.tsx`): its project, which
//! starts a new thread there, the thread a subagent belongs to, and its title, which opens the
//! thread's menu and becomes a field on a double click.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;

use gpui_kit::component::input::Input;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Bounds, ClickEvent, Context, Entity, FocusHandle, FontWeight,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, ParentElement, Pixels, Point,
    Render, SharedString, StatefulInteractiveElement, Styled, Window, canvas, div, point, rgb,
};
use t3_client::t3_protocol::common::ThreadId;
use t3_client::t3_protocol::shell::ProjectShell;

use crate::context_menu::{Item, KeyOutcome, MenuState};
use crate::i18n::t;
use crate::prefs::dp;
use crate::project_icon::project_icon;
use crate::session::{OpenProjectSettings, Selection, Session};
use crate::theme::Theme;
use crate::thread_menu::Entry;
use crate::thread_rename::Rename;
use crate::ui::{Tipped as _, icon, middle_truncate, text_width, theme};

const GAP: f32 = 12.;
/// `--info`.
const INFO: u32 = 0x2b_7f_ff;

/// What the breadcrumbs show.
#[derive(PartialEq)]
struct Crumbs {
    /// Absent for a draft.
    thread: Option<ThreadId>,
    project: Option<(ProjectShell, SharedString)>,
    parent: Option<(ThreadId, SharedString)>,
    title: SharedString,
    /// The machine whose agent started the thread through a link.
    origin: Option<SharedString>,
}

impl Crumbs {
    fn of(session: &Session, cx: &App) -> Self {
        let project = |id: &str| {
            let project = session.shell.projects.iter().find(|p| p.id == id)?;
            let name = if session.is_scratch(project) {
                t("No project").to_owned()
            } else {
                crate::project_groups::shown_name(project, session, cx)
            };
            Some((project.clone(), name.into()))
        };
        let plain = |project, title: &'static str| Self {
            thread: None,
            project,
            parent: None,
            title: title.into(),
            origin: None,
        };
        let id = match &session.selection {
            Selection::None => return plain(None, t("No active thread")),
            Selection::Draft { project: id, .. } => return plain(project(id), t("New thread")),
            Selection::Thread(id) => id,
        };
        let shell = session.shell.threads.get(id);
        let detail = session.thread.read(cx).detail.as_ref();
        let detail = detail.map(|detail| &detail.thread);
        let title = shell.map(|thread| &thread.title);
        let title = title.or_else(|| detail.map(|thread| &thread.title));
        let title = title.filter(|title| !title.trim().is_empty());
        let project_id = shell.map(|thread| &thread.project_id);
        let project_id = project_id.or_else(|| detail.map(|thread| &thread.project_id));
        let lineage = shell.map(|thread| &thread.lineage);
        let parent = lineage
            .filter(|lineage| lineage.relationship_to_parent.as_deref() == Some("subagent"))
            .and_then(|lineage| lineage.parent_thread_id.clone())
            .map(|parent| {
                let known = session.shell.threads.get(&parent);
                let title = known.map_or(t("Parent thread"), |parent| parent.title.as_str());
                let title = SharedString::from(title.to_owned());
                (parent, title)
            });
        let origin = shell.and_then(|thread| {
            let label = thread.extra.get("linkOrigin")?["label"].as_str()?;
            let from = detail.and_then(|thread| thread.extra.get("delegatedFrom"));
            let machine = from
                .and_then(|from| from["environmentId"].as_str())
                .and_then(|id| session.machine_by_id(id));
            let label = machine.map_or(label, |machine| machine.environment_label());
            Some(label.to_owned().into())
        });
        Self {
            thread: Some(id.clone()),
            project: project_id.and_then(|id| project(id)),
            parent,
            title: title.map_or(t("New thread").into(), |title| title.clone().into()),
            origin,
        }
    }

    /// The width every crumb takes in full.
    fn width(&self, window: &Window) -> f32 {
        let text = |text: &str| f32::from(text_width(text, dp(14.), window));
        let slash = text("/") + 2. * GAP;
        let badge = |label: &SharedString| {
            8. + f32::from(text_width(
                &tr!("From {branch}", branch = label),
                dp(10.),
                window,
            ))
        };
        (self.project.as_ref()).map_or(0., |(_, name)| 20. + text(name) + slash)
            + (self.parent.as_ref()).map_or(0., |(_, title)| text(title) + slash)
            + text(&self.title)
            + 18.
            + self.origin.as_ref().map_or(0., badge)
    }
}

struct Menu {
    state: MenuState,
    entries: HashMap<SharedString, Entry>,
    /// What had the focus before the menu.
    restore: Option<FocusHandle>,
}

pub struct ChatHeader {
    session: Entity<Session>,
    crumbs: Crumbs,
    menu: Option<Menu>,
    menu_focus: FocusHandle,
    renaming: Option<Rename>,
    /// What had the focus before the title became a field.
    rename_restore: Option<FocusHandle>,
    /// The breadcrumbs' last laid-out width.
    room: Rc<Cell<f32>>,
    title_bounds: Rc<Cell<Bounds<Pixels>>>,
}

impl ChatHeader {
    pub fn new(session: Entity<Session>, cx: &mut Context<Self>) -> Self {
        cx.observe(&session, |this, session, cx| {
            let crumbs = Crumbs::of(session.read(cx), cx);
            if crumbs == this.crumbs {
                return;
            }
            if crumbs.thread != this.crumbs.thread {
                this.renaming = None;
                this.menu = None;
            }
            this.crumbs = crumbs;
            cx.notify();
        })
        .detach();
        Self {
            crumbs: Crumbs::of(session.read(cx), cx),
            session,
            menu: None,
            menu_focus: cx.focus_handle(),
            renaming: None,
            rename_restore: None,
            room: Rc::default(),
            title_bounds: Rc::default(),
        }
    }

    pub fn open_menu(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let session = self.session.read(cx);
        let (items, entries) = match &self.crumbs.thread {
            Some(id) => match session.shell.threads.get(id) {
                Some(thread) => crate::thread_menu::header_items(session, thread, cx),
                None => return,
            },
            None if self.crumbs.project.is_some() => {
                let item = Item::new("project-settings", t("Project settings")).icon("settings");
                (vec![item], Vec::new())
            }
            None => return,
        };
        self.menu = Some(Menu {
            state: MenuState::new(items, position),
            entries: entries.into_iter().collect(),
            restore: window.focused(cx),
        });
        window.focus(&self.menu_focus, cx);
        cx.notify();
    }

    fn close_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<Menu> {
        let menu = self.menu.take()?;
        if self.menu_focus.is_focused(window)
            && let Some(restore) = &menu.restore
        {
            window.focus(restore, cx);
        }
        cx.notify();
        Some(menu)
    }

    fn pick(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut menu) = self.close_menu(window, cx) else {
            return;
        };
        let Some(thread) = self.crumbs.thread.clone() else {
            if let Some((project, _)) = &self.crumbs.project {
                let id = project.id.clone();
                self.session
                    .update(cx, |_, cx| cx.emit(OpenProjectSettings(id)));
            }
            return;
        };
        match menu.entries.remove(id) {
            Some(Entry::Rename) => self.start_rename(window, cx),
            Some(Entry::Act(act)) => {
                crate::thread_menu::run(&self.session, thread, act, cx);
            }
            None => {}
        }
    }

    fn menu_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = self.menu.as_mut() else {
            return;
        };
        cx.stop_propagation();
        match menu.state.key(&event.keystroke.key) {
            KeyOutcome::Pick(id) => self.pick(&id, window, cx),
            KeyOutcome::Dismiss => {
                self.close_menu(window, cx);
            }
            KeyOutcome::Moved => cx.notify(),
            KeyOutcome::Ignored => {}
        }
    }

    fn start_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.crumbs.thread.clone() else {
            return;
        };
        let machine = self.session.read(cx).machine_of_thread(&id);
        if machine.grants.deny("orchestration:operate") {
            return;
        }
        self.rename_restore = window.focused(cx);
        self.renaming = Rename::start(&self.session, id, Self::save_rename, window, cx);
        cx.notify();
    }

    fn end_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<Rename> {
        let rename = self.renaming.take()?;
        if rename.is_focused(window, cx)
            && let Some(restore) = self.rename_restore.take()
        {
            window.focus(&restore, cx);
        }
        cx.notify();
        Some(rename)
    }

    fn save_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(rename) = self.end_rename(window, cx) {
            rename.save(&self.session, cx);
        }
    }

    fn title(&self, theme: &Theme, cx: &Context<Self>) -> AnyElement {
        let title = self.crumbs.title.clone();
        let text = |title: SharedString| {
            div()
                .min_w_0()
                .truncate()
                .text_color(theme.foreground)
                .child(title)
        };
        if let Some(rename) = &self.renaming {
            // `rounded-sm bg-transparent ring-1 ring-inset focus:ring-ring`.
            return div()
                .flex_1()
                .min_w_0()
                .h(dp(20.))
                .rounded(dp(4.))
                .border_1()
                .border_color(theme.ring)
                .flex()
                .items_center()
                .text_color(theme.foreground)
                .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" {
                        cx.stop_propagation();
                        this.end_rename(window, cx);
                    }
                }))
                .child(
                    Input::new(&rename.input)
                        .appearance(false)
                        .px_0()
                        .h(dp(18.)),
                )
                .into_any_element();
        }
        if self.crumbs.thread.is_none() {
            return text(title.clone())
                .id("thread-title")
                .tip(title)
                .into_any_element();
        }
        let bounds = self.title_bounds.clone();
        div()
            .id("thread-title")
            .group("thread-title")
            .relative()
            .flex()
            .min_w_0()
            .max_w_full()
            .items_center()
            .gap_1()
            .cursor_pointer()
            .child(
                canvas(move |at, _, _| bounds.set(at), |_, _, _, _| {})
                    .absolute()
                    .size_full(),
            )
            .child(text(title.clone()))
            .child(
                div()
                    .flex_none()
                    .opacity(0.)
                    .group_hover("thread-title", |chevron| chevron.opacity(1.))
                    .child(icon("chevron-down", dp(14.), theme.muted_foreground)),
            )
            .tip(title)
            .on_click(cx.listener(|this, event: &ClickEvent, window, cx| {
                let modifiers = event.modifiers();
                if event.click_count() > 1 {
                    if !(modifiers.platform || modifiers.modified()) {
                        this.close_menu(window, cx);
                        this.start_rename(window, cx);
                    }
                    return;
                }
                let bounds = this.title_bounds.get();
                let below = point(bounds.left(), bounds.bottom() + dp(4.));
                this.open_menu(below, window, cx);
            }))
            .into_any_element()
    }

    fn menu(&self, theme: &Theme, cx: &Context<Self>) -> Option<AnyElement> {
        let menu = self.menu.as_ref()?;
        let (pick, hover, dismiss) = (cx.entity(), cx.entity(), cx.entity());
        Some(crate::context_menu::render(
            &menu.state,
            theme,
            move |id, window, cx| pick.update(cx, |this, cx| this.pick(id, window, cx)),
            move |target, _, cx| {
                hover.update(cx, |this, cx| {
                    if let Some(menu) = this.menu.as_mut()
                        && menu.state.hover(target)
                    {
                        cx.notify();
                    }
                });
            },
            move |window, cx| {
                dismiss.update(cx, |this, cx| {
                    this.close_menu(window, cx);
                });
            },
        ))
    }
}

impl Render for ChatHeader {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &theme(cx).clone();
        let ink = theme.foreground;
        let slash = || {
            div()
                .flex_none()
                .text_color(theme.icon_muted)
                .font_weight(FontWeight::NORMAL)
                .child("/")
        };
        let project = self.crumbs.project.as_ref().map(|(project, name)| {
            div()
                .id("header-project")
                .flex()
                .min_w_0()
                .items_center()
                .gap_1p5()
                .cursor_pointer()
                .text_color(theme.muted_foreground)
                .hover(move |crumb| crumb.text_color(ink))
                .child(project_icon(Some(project), &project.title, dp(14.), theme))
                .child(middle_truncate(name.clone()))
                .tip(tr!("New thread in {project}", project = name))
                .on_click(|_, window, cx| {
                    window.dispatch_action(Box::new(crate::NewLocalThread), cx);
                })
        });
        let full = self.crumbs.width(window);
        let room = self.room.clone();
        let view = cx.entity().downgrade();
        let probe = canvas(
            move |bounds, window, cx| {
                let width = f32::from(bounds.size.width);
                let before = room.replace(width);
                if (before < full) != (width < full) {
                    let view = view.clone();
                    window.defer(cx, move |_, cx| {
                        let _ = view.update(cx, |_, cx| cx.notify());
                    });
                }
            },
            |_, _, _, _| {},
        );
        let collapsed = self.room.get() < full;
        let parent = self.crumbs.parent.as_ref().map(|(parent, title)| {
            let (session, parent) = (self.session.clone(), parent.clone());
            div()
                .id("header-parent")
                .flex_none()
                .cursor_pointer()
                .text_color(theme.muted_foreground)
                .hover(move |crumb| crumb.text_color(ink))
                .child(if collapsed {
                    "...".into()
                } else {
                    title.clone()
                })
                .tip(title.clone())
                .on_click(move |_, _, cx| {
                    let parent = parent.clone();
                    session.update(cx, |session, cx| session.select_thread(parent, cx));
                })
        });
        let origin = self.crumbs.origin.as_ref().map(|origin| {
            // `Badge variant="info" size="sm"`.
            div()
                .id("link-origin")
                .flex_none()
                .flex()
                .items_center()
                .h(dp(16.))
                .px(dp(4.))
                .rounded(dp(4.))
                .bg(gpui_kit::Hsla::from(rgb(INFO)).opacity(if theme.is_dark() {
                    0.16
                } else {
                    0.08
                }))
                .text_size(dp(10.))
                .line_height(dp(10.))
                .text_color(theme.info_foreground)
                .child(tr!("From {branch}", branch = origin))
                .tip(tr!(
                    "Started by an agent on {} through a linked environment.",
                    _ = origin
                ))
        });
        div()
            .relative()
            .flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .items_center()
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, event: &gpui_kit::MouseDownEvent, window, cx| {
                    if this.renaming.is_none() {
                        this.open_menu(event.position, window, cx);
                    }
                }),
            )
            .child(probe.absolute().size_full())
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap(dp(GAP))
                    .when(self.crumbs.project.is_some(), |row| {
                        row.children(project).child(slash())
                    })
                    .when(self.crumbs.parent.is_some(), |row| {
                        row.children(parent).child(slash())
                    })
                    .child(
                        div()
                            .flex()
                            .flex_1()
                            .min_w(dp(40.))
                            .items_center()
                            .child(self.title(theme, cx))
                            .when(self.renaming.is_none(), |row| row.children(origin)),
                    ),
            )
            .child(
                div()
                    .track_focus(&self.menu_focus)
                    .on_key_down(cx.listener(Self::menu_key))
                    .children(self.menu(theme, cx)),
            )
    }
}
