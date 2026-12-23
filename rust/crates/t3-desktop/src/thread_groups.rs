//! Thread groups outside the sidebar's rows: which groups are folded
//! (`SidebarThreadGroup.tsx` `useSidebarOutlines`) and the dialog that makes, joins, renames and
//! dissolves them (`ThreadGroupDialog.tsx`).

use std::collections::HashSet;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, InteractiveElement,
    IntoElement, ParentElement, Render, StatefulInteractiveElement, Styled, Subscription, Window,
    div,
};
use serde_json::json;
use t3_client::t3_protocol::common::ThreadId;

use crate::dialog::{self, Dismissed};
use crate::i18n::t;
use crate::prefs::dp;
use crate::session::Session;
use crate::settings::widgets::{field, focus_ring};
use crate::thread_list::{Group, group, groups};
use crate::ui::{icon, theme};

const COLLAPSED_KEY: &str = "sidebarCollapsedGroups";
const MAX_COLLAPSED: usize = 200;
const MAX_NAME: usize = 80;

/// The fold keys of groups toggled away from how their section starts: a bare group id for
/// Pinned, Active and Working, which start open, and `section:id` for the parked shelves, which
/// start folded.
pub fn toggled(cx: &mut App) -> HashSet<String> {
    saved(cx).into_iter().collect()
}

fn saved(cx: &mut App) -> Vec<String> {
    serde_json::from_value(crate::settings::store::client_value(COLLAPSED_KEY, cx))
        .unwrap_or_default()
}

pub fn toggle(key: String, cx: &mut App) {
    let mut keys = saved(cx);
    match keys.iter().position(|saved| *saved == key) {
        Some(at) => {
            keys.remove(at);
        }
        None => {
            keys.push(key);
            keys.drain(..keys.len().saturating_sub(MAX_COLLAPSED));
        }
    }
    crate::settings::store::set_client(vec![(COLLAPSED_KEY.into(), json!(keys))], cx);
}

#[derive(Clone)]
pub enum Request {
    Add(ThreadId),
    Rename(Group),
    Dissolve(Group),
}

pub struct GroupDialog {
    session: Entity<Session>,
    request: Request,
    name: Entity<InputState>,
    /// Cancel and the primary button.
    stops: [FocusHandle; 2],
    _events: Subscription,
}

impl EventEmitter<Dismissed> for GroupDialog {}

impl GroupDialog {
    pub fn new(
        session: Entity<Session>,
        request: Request,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial = match &request {
            Request::Rename(group) => group.name.clone(),
            _ => String::new(),
        };
        let name = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t("Group name"))
                .default_value(initial)
                .validate(|text, _| text.chars().count() <= MAX_NAME)
        });
        let stops = [cx.focus_handle(), cx.focus_handle()];
        if matches!(request, Request::Dissolve(_)) {
            window.focus(&stops[0], cx);
        } else {
            name.update(cx, |name, cx| name.focus(window, cx));
        }
        let events = cx.subscribe(&name, |this, _, event: &InputEvent, cx| match event {
            InputEvent::Change => cx.notify(),
            InputEvent::PressEnter { .. } => this.submit(cx),
            _ => {}
        });
        Self {
            session,
            request,
            name,
            stops,
            _events: events,
        }
    }

    fn typed(&self, cx: &App) -> String {
        self.name.read(cx).value().trim().to_owned()
    }

    /// Typing an existing name joins that group: two with one name are hard to tell apart.
    fn named(&self, cx: &App) -> Option<Group> {
        let name = self.typed(cx).to_lowercase();
        groups(&self.session.read(cx).shell)
            .into_iter()
            .find(|group| group.name.to_lowercase() == name)
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        let name = self.typed(cx);
        let target = match &self.request {
            Request::Dissolve(_) => None,
            _ if name.is_empty() => return,
            Request::Rename(group) => Some(Group {
                id: group.id.clone(),
                name,
            }),
            Request::Add(_) => Some(self.named(cx).unwrap_or_else(|| Group::new(name))),
        };
        self.apply(target, cx);
    }

    fn apply(&mut self, target: Option<Group>, cx: &mut Context<Self>) {
        // A rename or ungroup covers every member, including threads the archive hides.
        let threads = match &self.request {
            Request::Add(thread) => vec![thread.clone()],
            Request::Rename(edited) | Request::Dissolve(edited) => self
                .session
                .read(cx)
                .shell
                .threads
                .values()
                .filter(|thread| group(thread).is_some_and(|group| group.id == edited.id))
                .map(|thread| thread.id.clone())
                .collect(),
        };
        self.session
            .update(cx, |session, cx| session.set_group(threads, target, cx));
        cx.emit(Dismissed);
    }
}

impl Render for GroupDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let typed = self.typed(cx);
        let title = match self.request {
            Request::Add(_) => t("Add to group"),
            Request::Rename(_) => t("Rename group"),
            Request::Dissolve(_) => t("Ungroup threads"),
        };
        let dissolve = matches!(self.request, Request::Dissolve(_));
        let listed = match &self.request {
            Request::Add(thread) => {
                let shell = &self.session.read(cx).shell;
                let own = shell.threads.get(thread).and_then(group);
                let query = typed.to_lowercase();
                groups(shell)
                    .into_iter()
                    .filter(|group| {
                        own.as_ref().is_none_or(|own| own.id != group.id)
                            && group.name.to_lowercase().contains(&query)
                    })
                    .collect()
            }
            _ => Vec::new(),
        };
        let name_focus = gpui_kit::Focusable::focus_handle(self.name.read(cx), cx);
        let input = (!dissolve).then(|| {
            field(&theme, None)
                .h(dp(32.))
                .px(dp(11.))
                .w_full()
                .when(name_focus.is_focused(window), |frame| {
                    focus_ring(frame, &theme)
                })
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(Input::new(&self.name).appearance(false).px_0().h(dp(30.))),
                )
        });
        let hover = theme.accent;
        let rows = listed.into_iter().enumerate().map(|(index, group)| {
            div()
                .id(("group-row", index))
                .flex()
                .h(dp(36.))
                .items_center()
                .gap_2()
                .px_2()
                .rounded(dp(6.))
                .cursor_pointer()
                .text_sm()
                .text_color(theme.foreground)
                .hover(move |style| style.bg(hover))
                .child(icon("list-tree", dp(16.), theme.muted_foreground))
                .child(div().min_w_0().truncate().child(group.name.clone()))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.apply(Some(group.clone()), cx);
                }))
        });
        let rows: Vec<_> = rows.collect();
        let body = div().children(input).when(!rows.is_empty(), |body| {
            body.child(div().mt_4().flex().flex_col().children(rows))
        });
        let submit = match &self.request {
            Request::Dissolve(_) => title,
            Request::Rename(_) => t("Save"),
            Request::Add(_) if self.named(cx).is_some() => t("Add to group"),
            Request::Add(_) => t("Create group"),
        };
        let empty = !dissolve && typed.is_empty();
        let [cancel, confirm] = &self.stops;
        let footer = dialog::footer(&theme)
            .child(
                dialog::cancel_button(false, cancel, &theme)
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(Dismissed))),
            )
            .child(
                dialog::submit_button(false, submit, empty, confirm, &theme)
                    .on_click(cx.listener(|this, _, _, cx| this.submit(cx))),
            );
        let mut stops = Vec::new();
        if !dissolve {
            stops.push(name_focus);
        }
        stops.push(cancel.clone());
        if !empty {
            stops.push(confirm.clone());
        }
        let close = cx.weak_entity();
        dialog::Frame {
            id: "thread-group-dialog",
            width: 448.,
            icon: Some("list-tree"),
            title: title.into(),
            description: dissolve.then(|| t("Threads stay in their current lists.").into()),
            stops,
            ..Default::default()
        }
        .render(body, footer, &theme, move |_, cx| {
            let _ = close.update(cx, |_, cx| cx.emit(Dismissed));
        })
    }
}
