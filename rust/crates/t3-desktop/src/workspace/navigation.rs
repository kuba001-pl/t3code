//! Moving between places by key: back and forward (`navigationHistory.ts`), the previous, next and
//! numbered rows of the sidebar, and the other commands that act on what is open.

use gpui_kit::{App, Context, Global, Window};

use super::Workspace;
use crate::session::{DraftHome, Page, Selection};
use crate::sidebar::Listed;
use crate::thread_menu::{self, ThreadAct};

/// One of [`COMMANDS`].
#[derive(Clone, PartialEq, gpui_kit::Action)]
#[action(namespace = t3, no_json)]
pub struct Go(pub String);

pub const COMMANDS: [&str; 17] = [
    "navigation.back",
    "navigation.forward",
    "thread.previous",
    "thread.next",
    "thread.jump.1",
    "thread.jump.2",
    "thread.jump.3",
    "thread.jump.4",
    "thread.jump.5",
    "thread.jump.6",
    "thread.jump.7",
    "thread.jump.8",
    "thread.jump.9",
    "thread.regenerateTitle",
    "theme.select",
    "themeEditor.toggle",
    "pullRequest.copyNumber",
];

/// What a route names on the web: the page with its thread or draft, and the modal over it.
#[derive(Clone, PartialEq)]
struct Place {
    page: Page,
    selection: Selection,
    draft: Option<DraftHome>,
    settings: Option<crate::settings::Page>,
    usage: bool,
}

impl Place {
    /// The same place under another name: a sent draft is its thread, and the empty start gives
    /// way to what opens first.
    fn becomes(&self, next: &Self) -> bool {
        let renamed = match (&self.selection, &next.selection) {
            (Selection::None, _) => self.page == Page::Chat,
            (Selection::Draft { id: draft, .. }, Selection::Thread(thread)) => draft == thread,
            (Selection::Draft { id: old, .. }, Selection::Draft { id: new, .. }) => old == new,
            _ => false,
        };
        renamed
            && self.page == next.page
            && self.settings == next.settings
            && self.usage == next.usage
    }
}

#[derive(Default)]
pub struct History {
    places: Vec<Place>,
    at: usize,
}

impl Global for History {}

impl History {
    pub fn can_go(back: bool, cx: &App) -> bool {
        cx.try_global::<Self>().is_some_and(|history| {
            if back {
                history.at > 0
            } else {
                history.at + 1 < history.places.len()
            }
        })
    }

    fn visit(&mut self, place: Place) {
        match self.places.get_mut(self.at) {
            Some(here) if here.becomes(&place) => *here = place,
            _ => {
                self.places.truncate(self.at + 1);
                self.places.push(place);
                self.at = self.places.len() - 1;
            }
        }
    }
}

impl Workspace {
    fn place(&self, cx: &App) -> Place {
        let session = self.session.read(cx);
        let chat = session.page == Page::Chat;
        Place {
            page: session.page,
            selection: if chat {
                session.selection.clone()
            } else {
                Selection::None
            },
            draft: (session.open_draft_home())
                .filter(|_| chat)
                .map(|(_, home)| home),
            settings: (self.settings.as_ref()).map(|settings| settings.read(cx).page),
            usage: self.usage.is_some(),
        }
    }

    /// Notes where the app is now, once it is somewhere else than before.
    pub(super) fn note_place(&self, cx: &mut App) {
        let place = self.place(cx);
        let known = cx
            .try_global::<History>()
            .is_some_and(|history| history.places.get(history.at) == Some(&place));
        if !known {
            cx.default_global::<History>().visit(place);
        }
    }

    fn step_place(&mut self, back: bool, window: &mut Window, cx: &mut Context<Self>) {
        let history = cx.default_global::<History>();
        let (places, at) = (history.places.clone(), history.at);
        let session = self.session.read(cx);
        // A thread deleted since then has no page to go back to.
        let exists = |place: &Place| match &place.selection {
            Selection::Thread(id) => session.shell.threads.contains_key(id),
            Selection::Draft { project, id } => {
                let sent = session.shell.threads.contains_key(id);
                !sent && (session.shell.projects.iter()).any(|known| known.id == *project)
            }
            Selection::None => true,
        };
        let next = if back {
            (0..at).rev().find(|at| exists(&places[*at]))
        } else {
            (at + 1..places.len()).find(|at| exists(&places[*at]))
        };
        let Some(next) = next else { return };
        cx.default_global::<History>().at = next;
        self.show_place(places[next].clone(), window, cx);
        cx.notify();
    }

    fn show_place(&mut self, place: Place, window: &mut Window, cx: &mut Context<Self>) {
        let here = self.place(cx);
        if self.palette.is_some() {
            self.close_palette(false, window, cx);
        }
        if (here.page, &here.selection) != (place.page, &place.selection) {
            self.session
                .update(cx, |session, cx| match place.selection {
                    _ if place.page != Page::Chat => session.open_page(place.page, cx),
                    Selection::Thread(id) => session.select_thread(id, cx),
                    Selection::Draft { id, .. } => {
                        if let Some(home) = place.draft {
                            session.open_draft(id, home, cx);
                        }
                    }
                    Selection::None => session.open_page(Page::Chat, cx),
                });
        }
        match place.settings {
            Some(page) => self.open_settings(page.path(), window, cx),
            None if self.settings.is_some() => self.close_settings(window, cx),
            None => {}
        }
        if place.usage {
            self.open_usage(window, cx);
        } else if let Some(usage) = self.usage.clone() {
            usage.update(cx, |_, cx| cx.emit(crate::usage::UsageEvent::Close));
        }
    }

    pub(super) fn go(&mut self, command: &str, window: &mut Window, cx: &mut Context<Self>) {
        match command {
            "navigation.back" => self.step_place(true, window, cx),
            "navigation.forward" => self.step_place(false, window, cx),
            "themeEditor.toggle" => {
                if self.palette.is_some() {
                    self.close_palette(false, window, cx);
                }
                self.toggle_theme_editor(window, cx);
            }
            "theme.select" => {
                if self.palette.is_none() {
                    self.toggle_palette(window, cx);
                }
                if let Some(palette) = self.palette.clone() {
                    palette.update(cx, |palette, cx| palette.show_themes(window, cx));
                }
            }
            "pullRequest.copyNumber" => {
                let page = match self.session.read(cx).page {
                    Page::PullRequests => (self.pull_requests.as_ref())
                        .and_then(|page| page.read(cx).shown_detail().cloned()),
                    _ => self.right_panel.read(cx).shown_pull_request(cx),
                };
                if let Some(detail) = page {
                    detail.update(cx, crate::pr_detail::PrDetail::copy_number);
                }
            }
            "thread.regenerateTitle" => {
                let session = self.session.read(cx);
                let open = match &session.selection {
                    Selection::Thread(id) => session.shell.threads.get(id),
                    _ => None,
                };
                if let Some(thread) = open.filter(|thread| !thread_menu::regenerating(thread)) {
                    let (id, act) = (thread.id.clone(), ThreadAct::RegenerateTitle);
                    thread_menu::run(&self.session, id, act, cx);
                }
            }
            _ => self.go_to_row(command, window, cx),
        }
    }

    /// `thread.jump.N`, `thread.previous` and `thread.next`, over the sidebar's rows as listed.
    fn go_to_row(&mut self, command: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_covered() {
            return;
        }
        let rows = self
            .sidebar_entity
            .update(cx, |sidebar, cx| sidebar.listed(window, cx));
        let session = self.session.read(cx);
        let open = match &session.selection {
            _ if session.page != Page::Chat => None,
            Selection::Thread(id) | Selection::Draft { id, .. } => Some(id),
            Selection::None => None,
        };
        // `resolveAdjacentThreadId`: an open thread that is not listed has no neighbours.
        let at = open.map(|open| rows.iter().position(|row| row.id() == open));
        let last = rows.len().checked_sub(1);
        let target = match (command, at) {
            ("thread.previous", None) => last,
            ("thread.next", None) => Some(0),
            ("thread.previous", Some(at)) => at.and_then(|at| at.checked_sub(1)),
            ("thread.next", Some(at)) => at.map(|at| at + 1),
            _ => (command.strip_prefix("thread.jump."))
                .and_then(|number| number.parse::<usize>().ok()?.checked_sub(1)),
        };
        let Some(row) = target.and_then(|at| rows.get(at)).cloned() else {
            return;
        };
        self.session.update(cx, |session, cx| match row {
            Listed::Thread(id) => session.select_thread(id, cx),
            Listed::Draft(id, home) => session.open_draft(id, home, cx),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{History, Place};
    use crate::session::{Page, Selection};

    fn at(selection: Selection) -> Place {
        Place {
            page: Page::Chat,
            selection,
            draft: None,
            settings: None,
            usage: false,
        }
    }

    #[test]
    fn a_sent_draft_replaces_its_place_and_a_new_place_drops_the_way_forward() {
        let thread = |id: &str| at(Selection::Thread(id.into()));
        let mut history = History::default();
        history.visit(at(Selection::None));
        history.visit(thread("a"));
        history.visit(at(Selection::Draft {
            project: "p".into(),
            id: "b".into(),
        }));
        history.visit(thread("b"));
        history.visit(thread("c"));
        assert_eq!((history.places.len(), history.at), (3, 2));
        history.at = 0;
        history.visit(thread("d"));
        assert!(history.places == [thread("a"), thread("d")]);
    }
}
