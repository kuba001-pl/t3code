//! The projects the sidebar is narrowed to and the menu that picks them
//! (`SidebarProjectScopeMenu.tsx`, `resolveSidebarProjectScope`).

use std::collections::HashSet;

use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, InteractiveElement, IntoElement,
    KeyDownEvent, ParentElement, ScrollHandle, StatefulInteractiveElement, Styled, Subscription,
    Window, anchored, deferred, div, point, px,
};
use serde_json::json;
use t3_client::t3_protocol::common::ProjectId;
use t3_client::t3_protocol::shell::ServerKey;

use super::Sidebar;
use crate::i18n::t;
use crate::prefs::dp;
use crate::project_groups::{self, Group};
use crate::project_icon::project_icon;
use crate::session::{OpenAddProject, OpenProjectSettings, Session};
use crate::settings::store::{held_value, set_client};
use crate::theme::Theme;
use crate::ui::{Tipped, icon, pin_button};

const SCOPE_KEY: &str = "sidebarProjectScopeKeys";
const ADD: &str = "add";
const ALL: &str = "all";

fn saved(cx: &App) -> Vec<String> {
    serde_json::from_value(held_value(SCOPE_KEY, cx)).unwrap_or_default()
}

pub(super) fn save(keys: &[String], cx: &mut App) {
    set_client(vec![(SCOPE_KEY.into(), json!(keys))], cx);
}

/// The picked projects that are still there and not archived.
pub fn chosen<'a>(session: &'a Session, cx: &App) -> Vec<Group<'a>> {
    let keys = saved(cx);
    if keys.is_empty() {
        return Vec::new();
    }
    let mut groups = project_groups::listed(session, cx);
    groups.retain(|group| !group.is_archived() && keys.contains(&group.key));
    groups
}

pub fn projects(session: &Session, cx: &App) -> Option<HashSet<ProjectId>> {
    let chosen = chosen(session, cx);
    let members = chosen.iter().flat_map(|group| &group.members);
    (!chosen.is_empty()).then(|| members.map(|member| member.id.clone()).collect())
}

/// What the trigger and the empty list say about the picked projects.
#[derive(Default)]
pub(super) struct Picked {
    pub names: Vec<String>,
    icons: Vec<ProjectId>,
}

impl Picked {
    pub fn read(session: &Session, cx: &App) -> Self {
        let chosen = chosen(session, cx);
        Self {
            names: chosen.iter().map(|group| group.label.clone()).collect(),
            icons: (chosen.iter())
                .map(|group| group.representative.id.clone())
                .collect(),
        }
    }
}

struct Row {
    key: String,
    name: String,
    project: ProjectId,
    members: Vec<(ServerKey, ProjectId)>,
    pinned: bool,
    can_pin: bool,
    /// The machines other than this one that have it, and whether this one does too.
    away: Vec<(ServerKey, String)>,
    here: bool,
}

pub(super) struct ScopeMenu {
    search: Entity<InputState>,
    rows: Vec<Row>,
    /// The highlighted row's key; the first match while nothing is chosen.
    highlight: Option<String>,
    scroll: ScrollHandle,
    restore: Option<gpui_kit::FocusHandle>,
    _events: Subscription,
}

impl ScopeMenu {
    fn shown(&self, cx: &App) -> Vec<&str> {
        let query = self.search.read(cx).value().trim().to_lowercase();
        if query.is_empty() {
            let rows = self.rows.iter().map(|row| row.key.as_str());
            return [ADD, ALL].into_iter().chain(rows).collect();
        }
        (self.rows.iter())
            .filter(|row| row.name.to_lowercase().contains(&query))
            .map(|row| row.key.as_str())
            .collect()
    }

    fn lit(&self, cx: &App) -> Option<String> {
        let shown = self.shown(cx);
        let held = self.highlight.as_deref().filter(|key| shown.contains(key));
        held.or(shown.first().copied()).map(str::to_owned)
    }
}

fn rows(session: &Session, cx: &App) -> Vec<Row> {
    let here = session.primary().key;
    (project_groups::listed(session, cx).into_iter())
        .filter(|group| !group.is_archived())
        .map(|group| {
            let mut away: Vec<(ServerKey, String)> = (group.members.iter())
                .filter(|member| member.server != here)
                .map(|member| {
                    let machine = session.machine(member.server);
                    (member.server, machine.environment_label().to_owned())
                })
                .collect();
            away.sort_by_key(|(_, label)| label.to_lowercase());
            away.dedup_by(|a, b| a.1 == b.1);
            Row {
                name: group.label.clone(),
                project: group.representative.id.clone(),
                members: (group.members.iter())
                    .map(|member| (member.server, member.id.clone()))
                    .collect(),
                pinned: group.is_pinned(),
                can_pin: group.can_pin(session),
                here: group.members.iter().any(|member| member.server == here),
                away,
                key: group.key,
            }
        })
        .collect()
}

impl Sidebar {
    pub(super) fn scope_trigger(&self, theme: &Theme, cx: &Context<Self>) -> AnyElement {
        let hover = theme.sidebar_row_hover;
        let open = self.scope_menu.is_some();
        let picked = &self.picked;
        let session = self.session.read(cx);
        let mark = |id: &ProjectId, size: f32| {
            let project = session.shell.projects.iter().find(|p| p.id == *id);
            project_icon(project, "", dp(size), theme)
        };
        let label = if picked.names.is_empty() {
            t("Projects").to_owned()
        } else {
            tr!("Projects: {projects}", projects = picked.names.join(", "))
        };
        let glyph = match picked.icons.as_slice() {
            [] => icon("folder", dp(16.), theme.sidebar_icon).into_any_element(),
            [only] => mark(only, 16.),
            [first, second, ..] => div()
                .flex()
                .flex_none()
                .child(mark(first, 14.))
                .child(
                    div()
                        .ml(dp(-4.))
                        .rounded(dp(4.))
                        .bg(theme.sidebar)
                        .border_2()
                        .border_color(theme.sidebar)
                        .m(dp(-2.))
                        .child(mark(second, 14.)),
                )
                .into_any_element(),
        };
        div()
            .relative()
            .child(
                div()
                    .id("projects")
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(dp(28.))
                    .rounded(dp(6.))
                    .cursor_pointer()
                    .when(open, |button| button.bg(hover))
                    .hover(move |style| style.bg(hover))
                    .child(glyph)
                    .when(!open, |button| button.tip(label))
                    .on_mouse_down(gpui_kit::MouseButton::Left, |_, window, cx| {
                        window.prevent_default();
                        cx.stop_propagation();
                    })
                    .on_click(cx.listener(|this, _, window, cx| {
                        if this.scope_menu.is_some() {
                            this.close_scope_menu(false, window, cx);
                        } else {
                            this.open_scope_menu(window, cx);
                        }
                    })),
            )
            .children(self.scope_popup(theme, cx))
            .into_any_element()
    }

    fn open_scope_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let restore = window.focused(cx);
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(t("Search projects...")));
        search.update(cx, |search, cx| search.focus(window, cx));
        let events = cx.subscribe(&search, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change)
                && let Some(menu) = &mut this.scope_menu
            {
                menu.highlight = None;
                menu.scroll.set_offset(point(px(0.), px(0.)));
            }
            cx.notify();
        });
        self.scope_menu = Some(ScopeMenu {
            rows: rows(self.session.read(cx), cx),
            search,
            highlight: saved(cx).into_iter().next().or(Some(ALL.into())),
            scroll: ScrollHandle::new(),
            restore,
            _events: events,
        });
        cx.notify();
    }

    fn close_scope_menu(&mut self, by_key: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(menu) = self.scope_menu.take()
            && by_key
            && let Some(restore) = &menu.restore
        {
            window.focus(restore, cx);
        }
        cx.notify();
    }

    fn set_scope(&mut self, keys: &[String], cx: &mut Context<Self>) {
        save(keys, cx);
        self.scroll.set_offset(point(px(0.), px(0.)));
        self.shelves_for = None;
        cx.notify();
    }

    pub(super) fn show_all_projects(&mut self, cx: &mut Context<Self>) {
        self.set_scope(&[], cx);
    }

    /// Opening a thread of a project left out takes that project in.
    pub(super) fn widen_scope(&mut self, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        let crate::session::Selection::Thread(id) = &session.selection else {
            return;
        };
        let Some(project) = session.shell.threads.get(id).map(|t| t.project_id.clone()) else {
            return;
        };
        let own = (project_groups::groups(session, cx).iter())
            .find(|group| group.contains(&project))
            .map(|group| group.key.clone());
        let mut keys = saved(cx);
        if keys.is_empty() {
            return;
        }
        if let Some(own) = own.filter(|own| !keys.contains(own)) {
            keys.push(own);
            save(&keys, cx);
            self.shelves_for = None;
        }
    }

    fn toggle_scope(&mut self, key: &str, cx: &mut Context<Self>) {
        let mut keys = saved(cx);
        match keys.iter().position(|held| held == key) {
            Some(at) => {
                keys.remove(at);
            }
            None => keys.push(key.to_owned()),
        }
        self.set_scope(&keys, cx);
    }

    fn pick_scope(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        match key {
            ADD => self.session.update(cx, |_, cx| cx.emit(OpenAddProject)),
            ALL => self.show_all_projects(cx),
            key => self.set_scope(&[key.to_owned()], cx),
        }
        self.close_scope_menu(false, window, cx);
    }

    fn scope_row(&self, key: &str) -> Option<&Row> {
        self.scope_menu.as_ref()?.rows.iter().find(|r| r.key == key)
    }

    fn toggle_scope_pin(&mut self, key: &str, cx: &mut Context<Self>) {
        let session = self.session.clone();
        let Some(menu) = &mut self.scope_menu else {
            return;
        };
        let row = menu.rows.iter_mut().find(|row| row.key == key);
        if let Some(row) = row.filter(|row| row.can_pin) {
            // The rows keep their places while the menu is open.
            row.pinned = !row.pinned;
            project_groups::set_pinned(&session, row.members.clone(), row.pinned, cx);
            cx.notify();
        }
    }

    fn open_scope_settings(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(project) = self.scope_row(key).map(|row| row.project.clone()) else {
            return;
        };
        self.close_scope_menu(false, window, cx);
        self.session
            .update(cx, |_, cx| cx.emit(OpenProjectSettings(project)));
    }

    fn scope_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = &self.scope_menu else {
            return;
        };
        let lit = menu.lit(cx);
        let shown: Vec<String> = menu.shown(cx).into_iter().map(str::to_owned).collect();
        let keys = &event.keystroke;
        if keys.modifiers.control || keys.modifiers.alt || keys.modifiers.platform {
            return;
        }
        let project = lit.clone().filter(|key| self.scope_row(key).is_some());
        match keys.key.as_str() {
            "escape" => self.close_scope_menu(true, window, cx),
            "enter" if keys.modifiers.shift => {
                if let Some(key) = project {
                    self.toggle_scope(&key, cx);
                }
            }
            "enter" => {
                if let Some(key) = lit {
                    self.pick_scope(&key, window, cx);
                }
            }
            "menu" | "f10" if keys.key == "menu" || keys.modifiers.shift => {
                if let Some(key) = project {
                    self.open_scope_settings(&key, window, cx);
                }
            }
            "up" | "down" if !shown.is_empty() => {
                let at = lit.and_then(|lit| shown.iter().position(|key| *key == lit));
                let at = at.unwrap_or(0);
                let next = if keys.key == "down" {
                    (at + 1) % shown.len()
                } else {
                    (at + shown.len() - 1) % shown.len()
                };
                if let Some(menu) = &mut self.scope_menu {
                    menu.highlight = Some(shown[next].clone());
                    menu.scroll.scroll_to_item(next);
                }
                cx.notify();
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    fn scope_popup(&self, theme: &Theme, cx: &Context<Self>) -> Option<AnyElement> {
        let menu = self.scope_menu.as_ref()?;
        let shown = menu.shown(cx);
        let lit = menu.lit(cx);
        let keys = &self.scope_keys;
        let session = self.session.read(cx);
        let fill = theme.foreground.opacity(0.09);
        let several = session.has_several_machines();
        let list = shown.iter().enumerate().map(|(at, &key)| {
            let row = menu.rows.iter().find(|row| row.key == key);
            let active = lit.as_deref() == Some(key);
            let picked = match key {
                ADD => false,
                ALL => keys.is_empty(),
                key => keys.iter().any(|held| held == key),
            };
            let glyph = match (row, key) {
                (Some(row), _) => {
                    let project = session.shell.projects.iter().find(|p| p.id == row.project);
                    project_icon(project, &row.name, dp(16.), theme)
                }
                (None, ADD) => {
                    icon("folder-plus", dp(16.), theme.muted_foreground).into_any_element()
                }
                _ => icon("folder", dp(16.), theme.muted_foreground).into_any_element(),
            };
            let badge = picked.then(|| {
                div()
                    .absolute()
                    .right(dp(-6.))
                    .bottom(dp(-6.))
                    .flex()
                    .size(dp(16.))
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .border_2()
                    .border_color(theme.popover)
                    .bg(theme.primary)
                    .child(icon("check", dp(8.), theme.primary_foreground))
            });
            let name = match (row, key) {
                (Some(row), _) => row.name.clone(),
                (None, ADD) => t("Add project").to_owned(),
                _ => t("All projects").to_owned(),
            };
            let away = row
                .filter(|row| several && !row.away.is_empty())
                .map(|row| {
                    let labels: Vec<&str> = row.away.iter().map(|(_, l)| l.as_str()).collect();
                    let labels = labels.join(", ");
                    let machine = session.machine(row.away[0].0);
                    div()
                        .id(("scope-machine", at))
                        .flex_none()
                        .child(icon(machine.icon(), dp(14.), theme.muted_foreground))
                        .tip(if row.here {
                            tr!("Also on {labels}", labels = labels)
                        } else {
                            tr!("On {labels}", labels = labels)
                        })
                });
            let actions = div()
                .ml_auto()
                .flex()
                .flex_none()
                .items_center()
                .children(row.map(|row| {
                    let (gear, name) = (row.key.clone(), row.name.clone());
                    let accent = theme.accent;
                    div()
                        .id(("scope-settings", at))
                        .flex()
                        .size(dp(24.))
                        .items_center()
                        .justify_center()
                        .rounded(crate::theme::radius())
                        .hover(move |style| style.bg(accent))
                        .child(icon("settings", dp(14.), theme.muted_foreground))
                        .when(!active, Styled::invisible)
                        .tip(tr!("Project settings for {project}", project = name))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.open_scope_settings(&gear, window, cx);
                        }))
                }))
                .child(match row.filter(|row| row.can_pin) {
                    Some(row) => {
                        let pin = row.key.clone();
                        pin_button(
                            ("scope-pin", at),
                            "scope-row",
                            &row.name,
                            row.pinned,
                            active,
                            theme,
                            cx,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.toggle_scope_pin(&pin, cx);
                        }))
                        .into_any_element()
                    }
                    None => div().size(dp(24.)).into_any_element(),
                });
            let (over, pick, menu_key) = (key.to_owned(), key.to_owned(), key.to_owned());
            div()
                .id(("scope", at))
                .group("scope-row")
                .flex()
                .flex_none()
                .min_h(dp(28.))
                .items_center()
                .gap_2()
                .px_2()
                .py_1()
                .rounded(dp(4.))
                .text_sm()
                .line_height(dp(20.))
                .text_color(theme.foreground)
                .cursor_pointer()
                .when(active, |row| row.bg(fill))
                .hover(move |style| style.bg(fill))
                .on_mouse_move(cx.listener(move |this, _, _, cx| {
                    if let Some(menu) = &mut this.scope_menu
                        && menu.highlight.as_ref() != Some(&over)
                    {
                        menu.highlight = Some(over.clone());
                        cx.notify();
                    }
                }))
                .child(
                    div()
                        .relative()
                        .flex()
                        .flex_none()
                        .child(glyph)
                        .children(badge),
                )
                .child(div().min_w_0().truncate().child(name))
                .children(away)
                .child(actions)
                .on_mouse_down(
                    gpui_kit::MouseButton::Right,
                    cx.listener(move |this, _, window, cx| {
                        window.prevent_default();
                        this.open_scope_settings(&menu_key, window, cx);
                    }),
                )
                .on_click(
                    cx.listener(move |this, event: &gpui_kit::ClickEvent, window, cx| {
                        if event.modifiers().shift && this.scope_row(&pick).is_some() {
                            this.toggle_scope(&pick, cx);
                        } else {
                            this.pick_scope(&pick, window, cx);
                        }
                    }),
                )
        });
        let popup = crate::ui::popup(theme)
            .id("scope-menu")
            .occlude()
            .flex()
            .flex_col()
            .w(dp(288.))
            .max_h(dp(368.))
            .overflow_hidden()
            .capture_key_down(cx.listener(Self::scope_key))
            // The thread pin shortcut pins the highlighted project here.
            .on_action(cx.listener(|this, _: &crate::PinThread, _, cx| {
                let lit = this.scope_menu.as_ref().and_then(|menu| menu.lit(cx));
                if let Some(key) = lit {
                    this.toggle_scope_pin(&key, cx);
                }
            }))
            .on_mouse_down_out(cx.listener(|this, _, window, cx| {
                this.close_scope_menu(false, window, cx);
            }))
            .child(scope_search(&menu.search, theme))
            .map(|popup| {
                if shown.is_empty() {
                    return popup.child(
                        div()
                            .p_2()
                            .text_center()
                            .text_sm()
                            .line_height(dp(20.))
                            .text_color(theme.muted_foreground)
                            .child(t("No matching projects.")),
                    );
                }
                popup.child(
                    div()
                        .id("scope-list")
                        .flex()
                        .flex_col()
                        .min_h_0()
                        .p_1()
                        .overflow_y_scroll()
                        .track_scroll(&menu.scroll)
                        .children(list),
                )
            });
        Some(
            div()
                .absolute()
                .top(dp(32.))
                .left_0()
                .child(
                    deferred(anchored().snap_to_window_with_margin(dp(5.)).child(popup))
                        .with_priority(2),
                )
                .into_any_element(),
        )
    }

    pub(super) fn read_scope(&mut self, cx: &mut Context<Self>) {
        self.scope_keys = saved(cx);
        self.picked = Picked::read(self.session.read(cx), cx);
    }
}

/// `ComboboxSearchInput`.
fn scope_search(input: &Entity<InputState>, theme: &Theme) -> impl IntoElement {
    div().flex_none().px_3().pt(dp(10.)).child(
        div()
            .relative()
            .top(px(-1.))
            .pb(dp(6.))
            .border_b_1()
            .border_color(theme.ring)
            .child(div().absolute().top(dp(6.)).left_0().child(icon(
                "search",
                dp(16.),
                theme.muted_foreground.opacity(0.55),
            )))
            .child(
                div().h(dp(26.)).flex().items_center().child(
                    gpui_kit::component::input::Input::new(input)
                        .appearance(false)
                        .pl(dp(20.))
                        .pr_0()
                        .text_sm(),
                ),
            ),
    )
}
