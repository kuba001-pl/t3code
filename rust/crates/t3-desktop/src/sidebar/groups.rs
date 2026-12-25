//! Thread groups in the sidebar (`SidebarThreadGroup.tsx` and the row's "outline" variant): a
//! heading that folds the group and holds its menu, and its rows on a rail under it.

use std::collections::HashSet;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Anchor, AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement,
    Pixels, Point, SharedString, StatefulInteractiveElement, Styled, Window, canvas, div, point,
    px, relative,
};
use t3_client::status::{Family, ThreadIndicator, unseen_completion};
use t3_client::t3_protocol::common::ThreadId;
use t3_client::t3_protocol::shell::ThreadShell;

use super::drag::Key;
use super::status;
use super::{Pick, Section, Sidebar, draft_mark, is_open, snooze_label};
use crate::context_menu::{Item, MenuState};
use crate::i18n::t;
use crate::prefs::dp;
use crate::project_icon::{icon_size, project_icon_with};
use crate::session::Session;
use crate::theme::Theme;
use crate::thread_groups::{self, Request};
use crate::thread_list::{Group, group, is_pinned};
use crate::thread_menu::ThreadSnooze;
use crate::ui::icon;
use crate::{snooze, time};

/// What every row of one frame reads.
pub(super) struct Rows<'a> {
    pub session: &'a Session,
    pub toggled: &'a HashSet<String>,
    pub now: i64,
    pub theme: &'a Theme,
}

/// One group's block in one section.
#[derive(Clone)]
pub(super) struct Outline {
    id: SharedString,
    pub group: Group,
    section: Section,
    members: Vec<ThreadId>,
    fold_key: String,
    folded: bool,
    /// The open thread is in it.
    active: bool,
    /// `sharedWakeAt`: one wake time stands on the heading instead of on every row.
    wake: Option<String>,
}

/// Snoozed and Settled hold threads set aside, so their groups start folded and keep their own
/// fold keys; Pinned, Active and Working share the bare group id.
pub(super) fn fold_key(section: Section, group: &Group) -> (String, bool) {
    match section {
        Section::Snoozed => (format!("snoozed:{}", group.id), true),
        Section::Settled => (format!("settled:{}", group.id), true),
        _ => (group.id.clone(), false),
    }
}

/// `resolveProjectFolderDot`: what a folded group has to say.
pub(super) fn dot(
    threads: &[&ThreadShell],
    family: &Family,
    theme: &Theme,
) -> Option<gpui_kit::Hsla> {
    let indicators: Vec<_> = threads.iter().map(|t| family.indicator(t)).collect();
    let any = |test: fn(&ThreadIndicator) -> bool| indicators.iter().any(test);
    if any(|indicator| indicator.needs_attention()) {
        Some(theme.warning)
    } else if any(|indicator| *indicator == ThreadIndicator::Failed) {
        Some(theme.destructive)
    } else if threads.iter().any(|thread| unseen_completion(thread)) {
        Some(gpui_kit::rgb(0x00_bc_7d).into())
    } else if any(|i| matches!(i, ThreadIndicator::Working | ThreadIndicator::Preparing)) {
        Some(gpui_kit::rgb(0x2b_7f_ff).into())
    } else {
        None
    }
}

fn has_pull_request(thread: &ThreadShell) -> bool {
    let set = |name: &str| thread.extra.get(name).is_some_and(|link| !link.is_null());
    let linked = thread
        .extra
        .get("pullRequests")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|links| {
            links
                .iter()
                .any(|link| link["source"].as_str() != Some("stack-dismissed"))
        });
    linked || set("linkedPullRequest") || set("branchPullRequest")
}

impl Sidebar {
    /// A section's rows, each group's under its heading. The threads list a group's members
    /// together (`thread_list.rs`).
    pub(super) fn section(
        &self,
        threads: &[&ThreadShell],
        section: Section,
        rows: &Rows,
        cx: &Context<Self>,
    ) -> Vec<AnyElement> {
        let grouped = rows.session.lists_groups();
        let of = |thread: &ThreadShell| grouped.then(|| group(thread)).flatten();
        threads
            .chunk_by(|a, b| match (of(a), of(b)) {
                (Some(a), Some(b)) => a.id == b.id,
                _ => false,
            })
            .flat_map(|block| match of(block[0]) {
                Some(_) => self.group(block, section, rows, cx),
                None => vec![self.row(block[0], section, rows, cx)],
            })
            .collect()
    }

    /// An ungrouped row.
    pub(super) fn row(
        &self,
        thread: &ThreadShell,
        section: Section,
        rows: &Rows,
        cx: &Context<Self>,
    ) -> AnyElement {
        if matches!(section, Section::Snoozed | Section::Settled) {
            self.slim_row(rows.session, thread, section, rows.now, rows.theme, cx)
        } else {
            self.card(rows.session, thread, section, rows.now, rows.theme, cx)
        }
    }

    pub(super) fn outline(
        &self,
        members: &[&ThreadShell],
        section: Section,
        rows: &Rows,
    ) -> Option<Outline> {
        let group = group(members.first()?)?;
        let (fold_key, starts_folded) = fold_key(section, &group);
        let wake = (section == Section::Snoozed)
            .then(|| snooze::snoozed_until(members[0]))
            .flatten()
            .filter(|wake| {
                members
                    .iter()
                    .all(|thread| snooze::snoozed_until(thread) == Some(wake))
            });
        Some(Outline {
            id: format!("group-{}-{}", section as u8, group.id).into(),
            section,
            members: members.iter().map(|thread| thread.id.clone()).collect(),
            folded: rows.toggled.contains(&fold_key) != starts_folded,
            fold_key,
            active: members.iter().any(|thread| is_open(rows.session, thread)),
            wake: wake.map(str::to_owned),
            group,
        })
    }

    fn group(
        &self,
        members: &[&ThreadShell],
        section: Section,
        rows: &Rows,
        cx: &Context<Self>,
    ) -> Vec<AnyElement> {
        let Some(outline) = self.outline(members, section, rows) else {
            return Vec::new();
        };
        let mut list = vec![self.heading(&outline, members, rows, cx)];
        list.extend(
            members
                .iter()
                .filter(|thread| !outline.folded || is_open(rows.session, thread))
                .map(|thread| self.outline_row(thread, &outline, rows, cx)),
        );
        list
    }

    pub(super) fn heading(
        &self,
        outline: &Outline,
        members: &[&ThreadShell],
        rows: &Rows,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = rows.theme;
        let id = outline.id.clone();
        let menu_open = self
            .row_menu
            .as_ref()
            .is_some_and(|menu| menu.group.as_ref() == Some(&id));
        let pull_requests = members.iter().filter(|t| has_pull_request(t)).count();
        let (hover, lit) = (theme.sidebar_row_hover, theme.sidebar_foreground);
        let accent = theme.accent;
        let count = div()
            .min_w(dp(12.))
            .text_center()
            .text_xs()
            .font_weight(FontWeight::NORMAL)
            .text_color(theme.secondary_label)
            .when(menu_open, |count| count.opacity(0.))
            .group_hover(id.clone(), |count| count.opacity(0.))
            .child(members.len().to_string());
        let button = div()
            .id("group-fold")
            .flex()
            .h_full()
            .flex_1()
            .min_w_0()
            .items_center()
            .gap_2()
            .pl(dp(6.))
            .pr(dp(10.))
            .rounded(dp(6.))
            .cursor_pointer()
            .text_sm()
            .line_height(dp(20.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(if outline.active {
                lit
            } else {
                lit.opacity(0.75)
            })
            .hover(move |style| style.bg(hover).text_color(lit))
            .child(icon(
                if outline.folded {
                    "chevron-right"
                } else {
                    "chevron-down"
                },
                dp(12.),
                theme.icon_muted,
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(outline.group.name.clone()),
            )
            .children(
                outline
                    .folded
                    .then(|| dot(members, &self.session.read(cx).shell.family, theme))
                    .flatten()
                    .map(|color| div().flex_none().size(dp(6.)).rounded_full().bg(color)),
            )
            .children(outline.wake.as_deref().map(|wake| {
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_1()
                    .text_xs()
                    .font_weight(FontWeight::NORMAL)
                    .text_color(theme.info_foreground)
                    .child(icon("clock", dp(12.), theme.info_foreground))
                    .child(snooze::wake_label(wake, time::now_ms()))
            }))
            .when(pull_requests > 0, |row| {
                row.child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(dp(2.))
                        .text_xs()
                        .font_weight(FontWeight::NORMAL)
                        .text_color(theme.secondary_label)
                        .child(icon("git-pull-request", dp(12.), theme.secondary_label))
                        .child(pull_requests.to_string()),
                )
            })
            .child(count)
            .on_click(cx.listener({
                let key = outline.fold_key.clone();
                move |_, _, _, cx| {
                    thread_groups::toggle(key.clone(), cx);
                    cx.notify();
                }
            }));
        let bounds = self.group_buttons.clone();
        let pressed = outline.clone();
        let actions = div()
            .absolute()
            .top_1()
            .right_1()
            .bottom_0()
            .flex()
            .items_center()
            .when(!menu_open, |slot| slot.opacity(0.))
            .group_hover(id.clone(), |slot| slot.opacity(1.))
            .child(
                div()
                    .id("group-actions")
                    .flex()
                    .size(dp(24.))
                    .items_center()
                    .justify_center()
                    .rounded(dp(6.))
                    .cursor_pointer()
                    .when(menu_open, |button| button.bg(accent))
                    .hover(move |style| style.bg(accent))
                    .child(icon("ellipsis", dp(14.), theme.muted_foreground))
                    .child(
                        canvas(
                            {
                                let id = id.clone();
                                move |button, _, _| {
                                    bounds.borrow_mut().insert(id, button);
                                }
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .size_full(),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        // `side="bottom" align="end"`, 4px under the button.
                        let button = this.group_buttons.borrow().get(&pressed.id).copied();
                        if let Some(button) = button {
                            let at = point(button.right(), button.bottom() + dp(4.));
                            this.open_group_menu(&pressed, at, Anchor::TopRight, window, cx);
                        }
                    })),
            );
        let pressed = outline.clone();
        div()
            .id(id.clone())
            .group(id)
            .relative()
            .flex()
            .flex_none()
            .items_center()
            .h(dp(36.))
            .pt_1()
            .mb(px(1.))
            .child(button)
            .child(actions)
            .on_mouse_down(gpui_kit::MouseButton::Left, {
                let key = Key::Group(outline.group.id.clone(), outline.section);
                cx.listener(move |this, event: &gpui_kit::MouseDownEvent, _, cx| {
                    this.press(key.clone(), event.position, cx);
                })
            })
            .on_mouse_down(
                gpui_kit::MouseButton::Right,
                cx.listener(move |this, event: &gpui_kit::MouseDownEvent, window, cx| {
                    // Keeps an ancestor from taking the focus the menu asks for.
                    window.prevent_default();
                    this.open_group_menu(&pressed, event.position, Anchor::TopLeft, window, cx);
                }),
            )
            .into_any_element()
    }

    /// A row under a heading: the title line, then the machine with the pull request and the
    /// provider at the end.
    pub(super) fn outline_row(
        &self,
        thread: &ThreadShell,
        outline: &Outline,
        rows: &Rows,
        cx: &Context<Self>,
    ) -> AnyElement {
        let last = outline.folded || outline.members.last() == Some(&thread.id);
        let lifted = self.lifted(&thread.id);
        let in_group = lifted.is_none_or(|lifted| lifted.in_group);
        let (session, theme, section) = (rows.session, rows.theme, outline.section);
        let look = self.look(session, thread, theme, cx);
        let settled = section == Section::Settled;
        let menu_open = self.snooze_menu.as_ref() == Some(&thread.id);
        let hovered = self.hovered.as_ref() == Some(&thread.id);
        let trailing = if let Some(lifted) = lifted {
            Some(lifted.badge(theme))
        } else if hovered || menu_open {
            Some(self.row_controls(thread, section, menu_open, true, theme, cx))
        } else if section == Section::Snoozed {
            snooze::snoozed_until(thread)
                .filter(|_| outline.wake.is_none())
                .map(|until| snooze_label(until, theme))
        } else {
            status::of(session, thread, time::now_ms(), theme)
                .map(|status| icon(status.icon, dp(12.), status.color).into_any_element())
        };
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
                .child(look.title.clone()),
        };
        let mut items = self.row_items(session, thread, &look, theme);
        let (beside, under) =
            super::row_layout::under_heading(&mut items, &self.layout, true, theme);
        // The rail and its elbow share pixels, so they are drawn in one opaque mix.
        let line = theme
            .sidebar
            .blend(
                theme
                    .sidebar_foreground
                    .opacity(if outline.active { 0.4 } else { 0.2 }),
            );
        let rail = div()
            .absolute()
            .left(dp(12.))
            .top(px(-1.))
            .bottom_0()
            .w(dp(8.))
            .when(!last, |rail| {
                rail.child(
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left_0()
                        .w(px(1.))
                        .bg(line),
                )
            })
            .child(
                div()
                    .absolute()
                    .left_0()
                    .top_0()
                    .h(dp(19.))
                    .w_full()
                    .rounded_bl(dp(4.))
                    .border_l_1()
                    .border_b_1()
                    .border_color(line),
            );
        self.row_shell(thread, cx)
            .relative()
            .mb(px(1.))
            .when(in_group, |row| row.pl(dp(20.)).child(rail))
            .child(
                self.surface(look.active, look.draft, menu_open, lifted, theme)
                    .when(look.faded, |card| card.opacity(0.7))
                    .flex()
                    .flex_col()
                    .pl(dp(12.))
                    .pr(dp(10.))
                    .py(dp(6.))
                    .child(
                        div()
                            .flex()
                            .h(dp(24.))
                            .items_center()
                            .gap(dp(10.))
                            .child(project_icon_with(
                                look.project,
                                look.project_title,
                                icon_size(),
                                theme,
                                settled && !hovered,
                            ))
                            .children(look.draft.then(|| draft_mark(theme)))
                            .child(title)
                            .when(!beside.is_empty(), |line| {
                                line.child(
                                    div()
                                        .flex()
                                        .min_w_0()
                                        .max_w(relative(0.4))
                                        .items_center()
                                        .gap(dp(6.))
                                        .children(beside),
                                )
                            })
                            .when(
                                is_pinned(thread) && lifted.is_none_or(|row| row.shows_pin),
                                |line| {
                                    line.child(self.pin_mark(thread, lifted.is_some(), theme, cx))
                                },
                            )
                            // An empty slot still takes the line's gap.
                            .child(
                                div()
                                    .flex()
                                    .flex_none()
                                    .h_full()
                                    .items_center()
                                    .children(trailing),
                            ),
                    )
                    .children(under),
            )
            .into_any_element()
    }

    fn open_group_menu(
        &mut self,
        outline: &Outline,
        position: Point<Pixels>,
        corner: Anchor,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let session = self.session.read(cx);
        let members: Vec<&ThreadShell> = outline
            .members
            .iter()
            .filter_map(|id| session.shell.threads.get(id))
            .collect();
        // Every listed member's project, wherever that member lists.
        let mut projects: Vec<(String, String)> = Vec::new();
        let mut pinned = Vec::new();
        for thread in session.shell.threads.values() {
            if thread.archived_at.is_some()
                || group(thread).is_none_or(|group| group.id != outline.group.id)
            {
                continue;
            }
            // Any pinned member would bring the group back to Pinned.
            if is_pinned(thread) {
                pinned.push(thread.id.clone());
            }
            if projects.iter().all(|(id, _)| *id != thread.project_id)
                && let Some(project) = session
                    .shell
                    .projects
                    .iter()
                    .find(|project| project.id == thread.project_id)
                && project
                    .extra
                    .get("archivedAt")
                    .is_none_or(serde_json::Value::is_null)
            {
                projects.push((project.id.clone(), project.title.clone()));
            }
        }
        projects.sort_by(|a, b| a.1.cmp(&b.1));

        let mut entries: Vec<(SharedString, Pick)> = Vec::new();
        let mut act = |id: SharedString, pick: Pick| {
            entries.push((id.clone(), pick));
            id
        };
        let new_thread = |project: &str| -> Pick {
            let (project, group) = (project.to_owned(), outline.group.clone());
            Box::new(move |this, _, cx| {
                this.session.update(cx, |session, cx| {
                    session.start_draft_in_group(project, group, cx);
                });
            })
        };
        let mut items = vec![
            match projects.as_slice() {
                [(project, _)] => Item::new(
                    act("new-thread".into(), new_thread(project)),
                    t("New thread in group"),
                ),
                projects => Item::new("new-thread", t("New thread in group"))
                    .disabled(projects.is_empty())
                    .submenu(
                        projects
                            .iter()
                            .map(|(project, title)| {
                                let id = format!("new-thread:{project}").into();
                                Item::new(act(id, new_thread(project)), title.clone())
                            })
                            .collect(),
                    ),
            }
            .icon("square-pen"),
        ];
        let threads = outline.members.clone();
        match outline.section {
            Section::Pinned => {
                let name = outline.group.name.clone();
                items.push(
                    Item::new(
                        act(
                            "unpin".into(),
                            Box::new(move |this, _, cx| {
                                this.session.update(cx, |_, cx| {
                                    cx.emit(crate::session::RequestThreadExit {
                                        exit: crate::session::ThreadExit::Unpin,
                                        group: Some(name),
                                        threads: pinned,
                                    });
                                });
                            }),
                        ),
                        t("Unpin group"),
                    )
                    .icon("pin-off"),
                );
            }
            Section::Active | Section::Working => {
                let threads = threads.clone();
                items.push(
                    Item::new(
                        act(
                            "pin".into(),
                            Box::new(move |this, _, cx| {
                                this.session.update(cx, |session, cx| {
                                    // Each pin goes to the top of Pinned, so the last goes first.
                                    for thread in threads.into_iter().rev() {
                                        session.pin(thread, cx);
                                    }
                                });
                            }),
                        ),
                        t("Pin group"),
                    )
                    .icon("pin"),
                );
            }
            Section::Snoozed | Section::Settled => {}
        }
        let settled = outline.section == Section::Settled;
        let settling = threads.clone();
        items.push(
            Item::new(
                act(
                    "settle".into(),
                    Box::new(move |this, _, cx| {
                        this.session.update(cx, |session, cx| {
                            if settled {
                                for thread in settling {
                                    session.unsettle(thread, cx);
                                }
                            } else {
                                session.settle_all(settling, cx);
                            }
                        });
                    }),
                ),
                if settled {
                    t("Reopen group")
                } else {
                    t("Settle group")
                },
            )
            .icon(if settled { "undo-2" } else { "circle-check" }),
        );
        if outline.section == Section::Snoozed {
            items.push(
                Item::new(
                    act(
                        "wake".into(),
                        Box::new(move |this, _, cx| {
                            this.session.update(cx, |session, cx| {
                                for thread in threads {
                                    session.unsnooze(thread, cx);
                                }
                            });
                        }),
                    ),
                    t("Wake group"),
                )
                .icon("alarm-clock-off"),
            );
        } else {
            let presets = crate::thread_menu::snooze_items(session, |id, snooze| {
                let threads = threads.clone();
                act(
                    id,
                    Box::new(move |this, _, cx| {
                        this.session.update(cx, |session, cx| match snooze {
                            ThreadSnooze::Until(until) => session.snooze_all(threads, &until, cx),
                            ThreadSnooze::Custom => {
                                cx.emit(crate::session::RequestCustomSnooze(threads));
                            }
                        });
                    }),
                );
            });
            items.push(
                Item::new("snooze", t("Snooze group"))
                    .icon("clock")
                    .disabled(!members.iter().all(|thread| snooze::can_snooze(thread)))
                    .submenu(presets),
            );
        }
        items[1].separator_before = true;
        let mut edit = |id: &'static str, request: Request| {
            act(
                id.into(),
                Box::new(move |this, _, cx| {
                    this.session.update(cx, |_, cx| {
                        cx.emit(crate::session::RequestThreadGroup(request));
                    });
                }),
            )
        };
        items.push(
            Item::new(
                edit("rename", Request::Rename(outline.group.clone())),
                t("Rename group"),
            )
            .icon("pencil")
            .separated(),
        );
        items.push(
            Item::new(
                edit("dissolve", Request::Dissolve(outline.group.clone())),
                t("Ungroup threads"),
            )
            .icon("ungroup"),
        );
        let read_only = members.iter().any(|thread| {
            let machine = session.machine(thread.server);
            machine.grants.deny("orchestration:operate")
        });
        if read_only {
            for item in &mut items[1..] {
                item.disabled = true;
            }
        }
        let mut menu = MenuState::new(items, position);
        menu.corner = corner;
        menu.app_menu = true;
        self.show_menu(Some(outline.id.clone()), menu, entries, window, cx);
    }
}
