//! The sidebar with its threads in project folders (the "boring" sidebar,
//! `SidebarProjectFolderHeader.tsx`): active threads by the user's latest message, each under
//! its project, with the first few of an open folder.

use std::collections::HashMap;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Bounds, ClipboardItem, Context, FontWeight, InteractiveElement, IntoElement,
    ParentElement, Pixels, Point, SharedString, StatefulInteractiveElement, Styled, Window, canvas,
    deferred, div, point, px,
};
use serde_json::{Value, json};
use t3_client::t3_protocol::common::{ProjectId, ThreadId};
use t3_client::t3_protocol::shell::{ServerKey, ThreadShell};

use super::groups::{Rows, dot};
use super::{Pick, Section, Sidebar, draft_mark, status};
use crate::context_menu::{Item, MenuState};
use crate::i18n::t;
use crate::prefs::dp;
use crate::project_groups;
use crate::project_icon::project_icon;
use crate::session::{OpenProjectSettings, RequestThreadMove, Session};
use crate::settings::store::{held_value, set_client};
use crate::theme::Theme;
use crate::thread_list::Shelves;
use crate::time;
use crate::ui::{Tipped, icon};

const EXPANDED_KEY: &str = "projectExpandedById";
/// `PROJECT_FOLDER_PREVIEW_COUNT`.
const PREVIEW: usize = 6;

pub(super) struct Folder {
    pub key: String,
    label: String,
    project: ProjectId,
    root: String,
    members: Vec<(ServerKey, ProjectId)>,
    pinned: bool,
    can_pin: bool,
    collapsed: bool,
    pub threads: Vec<ThreadId>,
}

/// The rows of a folder: which it lists, which it holds back, and whether it can hold them back
/// again.
struct Shown<'a> {
    rows: Vec<&'a ThreadShell>,
    hidden: Vec<&'a ThreadShell>,
    can_show_less: bool,
}

fn expanded(cx: &App) -> HashMap<String, bool> {
    match held_value(EXPANDED_KEY, cx) {
        Value::Object(saved) => (saved.into_iter())
            .filter_map(|(key, open)| Some((key, open.as_bool()?)))
            .collect(),
        _ => HashMap::new(),
    }
}

/// `groupSidebarThreadsByProject`: a project without threads has a folder while it is pinned or
/// picked. A thread whose project is gone has none.
pub(super) fn folders(session: &Session, active: &[ThreadId], cx: &App) -> Vec<Folder> {
    let open = expanded(cx);
    let picked = super::scope::chosen(session, cx);
    let filtered = !picked.is_empty();
    let groups = if filtered {
        picked
    } else {
        project_groups::listed(session, cx)
    };
    let mut at: HashMap<&ProjectId, usize> = HashMap::new();
    for (index, group) in groups.iter().enumerate() {
        at.extend(group.members.iter().map(|member| (&member.id, index)));
    }
    let mut threads: Vec<Vec<ThreadId>> = vec![Vec::new(); groups.len()];
    for id in active {
        let project = session.shell.threads.get(id).map(|t| &t.project_id);
        if let Some(index) = project.and_then(|project| at.get(project)) {
            threads[*index].push(id.clone());
        }
    }
    (groups.iter().zip(threads))
        .filter(|(group, threads)| {
            !threads.is_empty() || filtered || (group.is_pinned() && !group.is_archived())
        })
        .map(|(group, threads)| {
            let keys = std::iter::once(&group.key).chain(group.members.iter().map(|m| &m.id));
            let saved = keys.filter_map(|key| open.get(key)).next();
            Folder {
                key: group.key.clone(),
                label: group.label.clone(),
                project: group.representative.id.clone(),
                root: group.representative.workspace_root.clone(),
                members: (group.members.iter())
                    .map(|member| (member.server, member.id.clone()))
                    .collect(),
                pinned: group.is_pinned(),
                can_pin: group.can_pin(session),
                collapsed: saved == Some(&false),
                threads,
            }
        })
        .collect()
}

/// Puts the active threads in the order the folders list them.
pub fn order_in_folders(session: &Session, shelves: &mut Shelves, cx: &App) {
    if crate::prefs::folders() {
        let folders = folders(session, &shelves.active, cx);
        shelves.active = folders.into_iter().flat_map(|f| f.threads).collect();
    }
}

/// A thread carried by the pointer onto another project's folder.
pub(super) struct Carried {
    pub thread: ThreadId,
    pub at: Point<Pixels>,
    over: Option<(String, ProjectId)>,
}

impl Carried {
    pub fn new(thread: ThreadId, at: Point<Pixels>) -> Self {
        Self {
            thread,
            at,
            over: None,
        }
    }
}

impl Sidebar {
    fn shown<'a>(&self, folder: &Folder, session: &'a Session) -> Shown<'a> {
        let threads = folder.threads.iter();
        let threads: Vec<_> = threads
            .filter_map(|id| session.shell.threads.get(id))
            .collect();
        // A closed folder previews nothing; either way the open thread stays listed.
        let preview = if folder.collapsed { 0 } else { PREVIEW }.min(threads.len());
        let show_all = !folder.collapsed && self.whole_folders.contains(&folder.key);
        let (first, tail) = threads.split_at(preview);
        let (open, hidden): (Vec<_>, Vec<_>) =
            (tail.iter().copied()).partition(|thread| super::is_open(session, thread));
        let can_show_less = show_all && !hidden.is_empty();
        if show_all || hidden.is_empty() {
            return Shown {
                rows: threads,
                hidden: Vec::new(),
                can_show_less,
            };
        }
        Shown {
            rows: first.iter().copied().chain(open).collect(),
            hidden,
            can_show_less,
        }
    }

    pub(super) fn folder_list(&self, rows: &Rows, cx: &Context<Self>) -> Vec<AnyElement> {
        let mut list = Vec::new();
        for (at, folder) in self.folders.iter().enumerate() {
            let shown = self.shown(folder, rows.session);
            list.push(self.folder_header(at, folder, &shown.hidden, rows, cx));
            let threads = shown.rows.iter();
            list.extend(threads.map(|thread| self.folder_row(thread, rows, cx)));
            let show_more = !folder.collapsed && !shown.hidden.is_empty();
            if show_more || shown.can_show_less {
                let more = show_more.then_some(shown.hidden.len());
                list.push(self.reveal_row(at, folder, more, rows.theme, cx));
            }
        }
        list
    }

    fn reveal_row(
        &self,
        at: usize,
        folder: &Folder,
        more: Option<usize>,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let (hover, lit) = (theme.sidebar_row_hover, theme.sidebar_foreground);
        let ink = theme.sidebar_muted_foreground;
        let key = folder.key.clone();
        div()
            .id(("folder-more", at))
            .group("folder-more")
            .flex()
            .flex_none()
            .h(dp(36.))
            .mb(px(1.))
            .items_center()
            .gap(dp(10.))
            .px(dp(10.))
            .rounded(dp(6.))
            .text_sm()
            .line_height(dp(20.))
            .text_color(ink)
            .cursor_pointer()
            .hover(move |style| style.bg(hover).text_color(lit))
            .child(
                icon(
                    if more.is_some() {
                        "chevron-down"
                    } else {
                        "chevron-up"
                    },
                    dp(16.),
                    ink,
                )
                .group_hover("folder-more", move |style| style.text_color(lit)),
            )
            .child(match more {
                Some(count) => tr!("Show {count} more", count),
                None => t("Show less").to_owned(),
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                if !this.whole_folders.remove(&key) {
                    this.whole_folders.insert(key.clone());
                }
                cx.notify();
            }))
            .into_any_element()
    }

    fn folder_header(
        &self,
        at: usize,
        folder: &Folder,
        hidden: &[&ThreadShell],
        rows: &Rows,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = rows.theme;
        let group = SharedString::from(format!("folder-{at}"));
        let hover = theme.sidebar_row_hover;
        let count = (folder.collapsed && !hidden.is_empty()).then_some(hidden.len());
        let mark = (!hidden.is_empty())
            .then(|| dot(hidden, &rows.session.shell.family, theme))
            .flatten();
        let projects = &rows.session.shell.projects;
        let project = projects.iter().find(|p| p.id == folder.project);
        let over = matches!(&self.carried(), Some(Carried { over: Some((key, _)), .. }) if *key == folder.key);
        let muted = theme.sidebar_muted_foreground;
        let (toggle, bounds) = (folder.key.clone(), self.folder_places.clone());
        let place = folder.key.clone();
        let row = div()
            .id("folder-toggle")
            .relative()
            .flex()
            .w_full()
            .h(dp(32.))
            .items_center()
            .gap(dp(10.))
            .px(dp(10.))
            .rounded(dp(6.))
            .cursor_pointer()
            .when(over, |row| row.bg(hover))
            .hover(move |style| style.bg(hover))
            .child(
                canvas(
                    move |area, _, _| {
                        bounds.borrow_mut().insert(place, area);
                    },
                    |_, (), _, _| {},
                )
                .absolute()
                .inset_0(),
            )
            .when(over, |row| {
                row.child(
                    div()
                        .absolute()
                        .inset_0()
                        .rounded(dp(6.))
                        .border_1()
                        .border_color(theme.primary.opacity(0.7)),
                )
            })
            .child(project_icon(project, &folder.label, dp(16.), theme))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .line_height(dp(20.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.sidebar_foreground.opacity(0.9))
                    .child(folder.label.clone()),
            )
            .children(mark.map(|color| div().flex_none().size(dp(6.)).rounded_full().bg(color)))
            // Widens to the new-thread button while that shows.
            .child(
                div()
                    .flex()
                    .flex_none()
                    .justify_end()
                    .when(count.is_none(), |slot| slot.ml(dp(-10.)))
                    .group_hover(group.clone(), |slot| slot.min_w(dp(16.)).ml_0())
                    .children(count.map(|count| {
                        div()
                            .text_xs()
                            .text_color(muted)
                            .group_hover(group.clone(), |style| style.opacity(0.))
                            .child(count.to_string())
                    })),
            )
            .child(icon(
                if folder.collapsed {
                    "chevron-right"
                } else {
                    "chevron-down"
                },
                dp(12.),
                muted,
            ))
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_folder(&toggle, cx)))
            .on_mouse_down(
                gpui_kit::MouseButton::Right,
                cx.listener({
                    let key = folder.key.clone();
                    move |this, event: &gpui_kit::MouseDownEvent, window, cx| {
                        window.prevent_default();
                        this.open_folder_menu(&key, event.position, window, cx);
                    }
                }),
            );
        let (accent, start) = (theme.accent, folder.key.clone());
        let add = div()
            .id("folder-new-thread")
            .absolute()
            .top(dp(4.))
            .right(dp(24.))
            .flex()
            .size(dp(24.))
            .items_center()
            .justify_center()
            .rounded(dp(6.))
            .cursor_pointer()
            .opacity(0.)
            .group_hover(group.clone(), |style| style.opacity(1.))
            .hover(move |style| style.bg(accent))
            .child(icon("plus", dp(16.), theme.muted_foreground))
            .tip(tr!("New thread in {name}", name = folder.label))
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.start_in_folder(&start, cx);
            }));
        div()
            .id(("folder", at))
            .group(group)
            .relative()
            .flex_none()
            .mb(px(1.))
            .when(at > 0, |header| header.mt(dp(8.)))
            .child(row)
            .child(add)
            .into_any_element()
    }

    /// A thread under its folder: one line, or the card's machine line under it.
    fn folder_row(&self, thread: &ThreadShell, rows: &Rows, cx: &Context<Self>) -> AnyElement {
        let (session, theme) = (rows.session, rows.theme);
        let hint = self.list_row(super::Listed::Thread(thread.id.clone()), cx);
        let look = self.look(session, thread, theme, cx);
        let lines = crate::prefs::folder_lines();
        let menu_open = self.snooze_menu.as_ref() == Some(&thread.id);
        let hovered = menu_open || self.hovered.as_ref() == Some(&thread.id);
        let status = status::of(session, thread, time::now_ms(), theme);
        let woke = status.as_ref().and_then(|status| status.woke.clone());
        let label = match status {
            Some(status) => div()
                .id("status")
                .flex()
                .items_center()
                .gap_1()
                .font_weight(FontWeight::MEDIUM)
                .text_color(status.color)
                .child(icon(status.icon, dp(12.), status.color))
                .child(status.label)
                .when_some(woke.clone(), |label, woke| {
                    let id = thread.id.clone();
                    label
                        .cursor_pointer()
                        .hover(Styled::underline)
                        .tip(t("Dismiss Woke notification"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.session.update(cx, |session, cx| {
                                session.acknowledge_woke(id.clone(), woke.clone(), cx);
                            });
                        }))
                })
                .into_any_element(),
            None => div()
                .child(time::relative(
                    t3_client::store::activity_timestamp(thread),
                    rows.now,
                ))
                .into_any_element(),
        };
        let controls =
            hovered.then(|| self.row_controls(thread, Section::Active, menu_open, true, theme, cx));
        let slot = div()
            .flex()
            .flex_none()
            .h(dp(24.))
            .min_w(dp(32.))
            .items_center()
            .justify_end()
            .text_xs()
            .text_color(theme.secondary_label)
            .when(!hovered || woke.is_some(), |slot| slot.child(label))
            .children(controls);
        let slot = super::hinted(slot, hint.filter(|_| !menu_open), theme);
        let title = match self.rename_input(thread, theme, cx) {
            Some(input) => input.mx(dp(-4.)),
            None => div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_sm()
                .line_height(dp(20.))
                .font_weight(look.weight)
                .text_color(look.color)
                .child(look.title),
        };
        let strained = super::pressure::note(session.machine(thread.server), &thread.id)
            .map(|_| icon("triangle-alert", dp(12.), theme.warning_foreground));
        let line = div()
            .flex()
            .min_w_0()
            .items_center()
            .gap(dp(10.))
            .children(look.draft.then(|| draft_mark(theme)))
            .child(title)
            .children(strained)
            .when(!lines, |line| {
                let issue = session.issue_badge(thread, theme);
                line.children(issue.map(|(glyph, tone, text)| {
                    let badge = div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap_1()
                        .text_xs()
                        .text_color(tone)
                        .child(icon(glyph, dp(12.), tone))
                        .child(text);
                    self.list_badge("issue", thread, badge.into_any_element())
                }))
            })
            .child(slot);
        let surface = self
            .surface(look.active, look.draft, menu_open, None, theme)
            // Lines the titles up with the folder's name.
            .pl(dp(36.))
            .pr(dp(10.));
        self.row_shell(thread, cx)
            .flex_none()
            .mb(px(1.))
            .child(if lines {
                surface
                    .py(dp(6.))
                    .child(line.h(dp(24.)))
                    .child(self.meta_line(session, thread, false, theme))
            } else {
                surface.child(line.h(dp(36.)))
            })
            .into_any_element()
    }

    fn folder(&self, key: &str) -> Option<&Folder> {
        self.folders.iter().find(|folder| folder.key == key)
    }

    fn toggle_folder(&mut self, key: &str, cx: &mut Context<Self>) {
        let Some(folder) = self.folder(key) else {
            return;
        };
        let open = folder.collapsed;
        let keys: Vec<String> = std::iter::once(folder.key.clone())
            .chain(folder.members.iter().map(|(_, id)| id.clone()))
            .collect();
        let mut saved = expanded(cx);
        saved.extend(keys.into_iter().map(|key| (key, open)));
        set_client(vec![(EXPANDED_KEY.into(), json!(saved))], cx);
        self.shelves_for = None;
        cx.notify();
    }

    /// On the machine of the project now open when the folder has one there.
    fn start_in_folder(&mut self, key: &str, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        let current = session.current_project(cx);
        let projects = session.shell.projects.iter();
        let current = projects.filter(|p| Some(&p.id) == current.as_ref()).next();
        let target = (project_groups::groups(session, cx).iter())
            .find(|group| group.key == key)
            .map(|group| group.target(current).id.clone());
        if let Some(target) = target {
            self.session
                .update(cx, |session, cx| session.start_draft(target, cx));
        }
    }

    fn open_folder_menu(
        &mut self,
        key: &str,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(folder) = self.folder(key) else {
            return;
        };
        let mut items = vec![
            Item::new("new-thread", t("New thread")),
            Item::new("copy-path", t("Copy path")),
        ];
        let (start, root) = (folder.key.clone(), folder.root.clone());
        let mut entries: Vec<(SharedString, Pick)> = vec![
            (
                "new-thread".into(),
                Box::new(move |this, _, cx| this.start_in_folder(&start, cx)),
            ),
            (
                "copy-path".into(),
                Box::new(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(root))),
            ),
        ];
        if folder.can_pin {
            let (members, pinned) = (folder.members.clone(), folder.pinned);
            items.push(if pinned {
                Item::new("pin", t("Unpin project")).icon("pin-off")
            } else {
                Item::new("pin", t("Pin project")).icon("pin")
            });
            entries.push((
                "pin".into(),
                Box::new(move |this, _, cx| {
                    project_groups::set_pinned(&this.session, members, !pinned, cx);
                }),
            ));
        }
        items.push(Item::new("project-settings", t("Project settings")).icon("settings"));
        let project = folder.project.clone();
        entries.push((
            "project-settings".into(),
            Box::new(move |this, _, cx| {
                this.session
                    .update(cx, |_, cx| cx.emit(OpenProjectSettings(project)));
            }),
        ));
        self.show_menu(None, MenuState::new(items, position), entries, window, cx);
    }

    /// Whether the thread can be carried to another folder at all.
    pub(super) fn can_carry(&self, id: &ThreadId, cx: &App) -> bool {
        let session = self.session.read(cx);
        (session.shell.threads.get(id)).is_some_and(|thread| {
            crate::thread_move::can_move(session, thread)
                && !crate::thread_menu::busy(thread)
                && !session
                    .machine(thread.server)
                    .grants
                    .deny("orchestration:operate")
        })
    }

    /// `resolveFolderMove`: the folder under the pointer, if the thread would move there.
    pub(super) fn aim_carried(&self, thread: &ThreadId, at: Point<Pixels>, cx: &App) -> Carried {
        let session = self.session.read(cx);
        let mut carried = Carried::new(thread.clone(), at);
        let Some(shell) = session.shell.threads.get(thread) else {
            return carried;
        };
        if !self.scroll.bounds().contains(&at) {
            return carried;
        }
        let places = self.folder_places.borrow();
        let under = |folder: &&Folder| {
            let place: Option<&Bounds<Pixels>> = places.get(&folder.key);
            place.is_some_and(|place| place.contains(&at))
        };
        let Some(folder) = self.folders.iter().find(under) else {
            return carried;
        };
        let here = folder
            .members
            .iter()
            .filter(|(server, _)| *server == shell.server);
        let ids: Vec<&ProjectId> = here.map(|(_, id)| id).collect();
        if ids.contains(&&shell.project_id) {
            return carried;
        }
        let target = session.shell.projects.iter().find(|project| {
            ids.contains(&&project.id)
                && !project_groups::has_stamp(project, "archivedAt")
                && !session.is_scratch(project)
        });
        carried.over = target.map(|project| (folder.key.clone(), project.id.clone()));
        carried
    }

    pub(super) fn drop_carried(&self, carried: Carried, cx: &mut Context<Self>) {
        if let Some((_, project)) = carried.over {
            let thread = carried.thread;
            self.session.update(cx, |_, cx| {
                cx.emit(RequestThreadMove {
                    thread,
                    project: Some(project),
                });
            });
        }
    }

    /// `ThreadContextDragGhost`, while the thread is over a folder that takes it.
    pub(super) fn carried_ghost(&self, theme: &Theme, cx: &App) -> Option<AnyElement> {
        let carried = self.carried()?;
        carried.over.as_ref()?;
        let threads = &self.session.read(cx).shell.threads;
        let title = threads.get(&carried.thread)?.title.trim().to_owned();
        let title = if title.is_empty() {
            t("Thread").to_owned()
        } else {
            title
        };
        let origin = point(px(0.), px(self.probes.origin.get()));
        let at = carried.at - origin + point(dp(12.), dp(12.));
        Some(
            deferred(
                div()
                    .absolute()
                    .left(at.x)
                    .top(at.y)
                    .flex()
                    .max_w(dp(288.))
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .rounded(crate::theme::radius())
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.popover)
                    .shadow_lg()
                    .text_sm()
                    .line_height(dp(20.))
                    .text_color(theme.foreground)
                    .child(icon("messages-square", dp(16.), theme.secondary_label))
                    .child(div().min_w_0().truncate().child(title)),
            )
            .with_priority(3)
            .into_any_element(),
        )
    }
}
