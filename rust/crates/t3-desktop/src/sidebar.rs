//! The thread sidebar, matching the web app's default card list (`sidebar/SidebarChrome.tsx`,
//! `SidebarThreadHeader.tsx`, `SidebarThreadRow.tsx`): pinned and active threads, then the
//! Working, Snoozed and Settled shelves (`thread_list.rs`). Hovering a card swaps its time for
//! the Snooze and Settle controls.

mod drafts;
mod drag;
mod drop;
mod folders;
mod groups;
mod hover_card;
mod pressure;
pub mod row_layout;
mod scope;
mod search;
pub mod status;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::Duration;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext, Bounds, Context, Entity, FontWeight, InteractiveElement,
    IntoElement, ParentElement, Pixels, Render, SharedString, StatefulInteractiveElement, Styled,
    Subscription, Task, Window, deferred, div, px, svg,
};
use serde_json::Value;
use t3_client::status::{ThreadIndicator, unseen_completion};
use t3_client::t3_protocol::common::{ProjectId, ThreadId};
use t3_client::t3_protocol::shell::{ProjectShell, ThreadShell};

use crate::composer::SavedDrafts;
use crate::context_menu::{KeyOutcome, MenuState};
use crate::i18n::t;
use crate::prefs::dp;
use crate::project_groups::Grouping;
use crate::project_icon::{icon_size, project_icon, project_icon_with};
use crate::session::{Selection, Session};
use crate::theme::{TOPBAR_HEIGHT, Theme};
use crate::thread_list::{Arrangement, Shelves};
use crate::thread_menu::Entry;
use crate::thread_rename::Rename;
use crate::ui::{Badge, Tipped, account_icon, icon, theme};
use crate::workspace::navigation::{Go, History};
use crate::{ToggleSidebar, snooze, time};

pub use folders::order_in_folders;
pub use scope::projects as scoped_projects;

type ShelvesFor = (u64, u64, (Grouping, Value), Option<String>, Arrangement);

pub struct Sidebar {
    session: Entity<Session>,
    search: Entity<InputState>,
    settled_open: bool,
    working_open: bool,
    snoozed_open: bool,
    /// The listed threads by shelf, sorted; rebuilt when the shell, the settings or the search
    /// change, or a snooze wakes.
    shelves: Shelves,
    shelves_for: Option<ShelvesFor>,
    arrangement: Arrangement,
    /// The project folders, while the setting asks for them.
    folders: Vec<folders::Folder>,
    /// The folders that list every thread.
    whole_folders: HashSet<String>,
    /// Where the last paint put each folder's header.
    folder_places: Rc<RefCell<HashMap<String, Bounds<Pixels>>>>,
    /// The projects the list is narrowed to, and the menu that picks them.
    scope_keys: Vec<String>,
    picked: scope::Picked,
    scope_menu: Option<scope::ScopeMenu>,
    found: search::Search,
    /// What the rows show, and where (`sidebarRowLayout`).
    layout: row_layout::Layout,
    /// `project_groups::shared_names`, rebuilt with the shelves.
    project_names: HashMap<ProjectId, String>,
    /// Rebuilds the shelves at the next snooze wake.
    wake_timer: Option<(i64, Task<()>)>,
    /// The wait for the next change of a drawn duration.
    tick: Option<Task<()>>,
    next_tick: std::cell::Cell<Option<i64>>,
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
    /// The details of the notice about a strained machine.
    pressure_open: bool,
    pressure_focus: gpui_kit::FocusHandle,
    /// The pointer is over the notice itself, which toggles its details.
    over_pressure: bool,
    /// Draws the notice again on the minute, while there is one.
    pressure_clock: Option<Task<()>>,
    /// The rows as drawn last, for the keys that open them.
    drawn: RefCell<Vec<Listed>>,
    /// The first rows show their keys, while the modifiers of those have been held a moment.
    hints: bool,
    hold: Option<Task<()>>,
    /// The session state cards show (shell, providers, selection); other changes don't redraw.
    seen: (u64, u64, Selection, crate::session::Page),
    scroll: gpui_kit::ScrollHandle,
    /// The open thread, and whether the list still has to scroll to it (`useActiveRowReveal`).
    shown: Option<(ThreadId, bool)>,
    reveal: Rc<std::cell::Cell<bool>>,
    gesture: Option<drag::Gesture>,
    probes: drag::Probes,
    /// The header's toggle, focused when the mobile sheet opens (the sheet's first tab stop).
    pub toggle_focus: gpui_kit::FocusHandle,
    updates: Entity<crate::update_everything::UpdatePill>,
    _subscriptions: Vec<Subscription>,
}

/// A row of the list that opens something.
#[derive(Clone)]
pub enum Listed {
    Thread(ThreadId),
    Draft(ThreadId, crate::session::DraftHome),
}

impl Listed {
    pub fn id(&self) -> &ThreadId {
        match self {
            Self::Thread(id) | Self::Draft(id, _) => id,
        }
    }
}

/// `THREAD_JUMP_KEYBINDING_COMMANDS`, with their default keys.
const JUMPS: [(&str, &str); 9] = [
    ("thread.jump.1", "mod+1"),
    ("thread.jump.2", "mod+2"),
    ("thread.jump.3", "mod+3"),
    ("thread.jump.4", "mod+4"),
    ("thread.jump.5", "mod+5"),
    ("thread.jump.6", "mod+6"),
    ("thread.jump.7", "mod+7"),
    ("thread.jump.8", "mod+8"),
    ("thread.jump.9", "mod+9"),
];
/// `THREAD_JUMP_HINT_SHOW_DELAY_MS`.
const HINT_DELAY: Duration = Duration::from_millis(200);

/// `JUMP_HINT_SLOT_CLASS_NAME`: the key over a slot's hidden contents, which keep their width.
fn hinted(slot: gpui_kit::Div, hint: Option<String>, theme: &Theme) -> gpui_kit::Div {
    let Some(hint) = hint else {
        return slot;
    };
    let cell = || {
        let cell = div().col_start(1).row_start(1);
        cell.flex().items_center().justify_end()
    };
    div()
        .grid()
        .flex_none()
        .child(cell().invisible().child(slot))
        .child(cell().child(crate::settings::widgets::kbd(hint, theme)))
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

fn session_key(session: &Session) -> (u64, u64, Selection, crate::session::Page) {
    (
        session.shell_version,
        session.config_version,
        session.selection.clone(),
        session.page,
    )
}

/// `SidebarTrigger`; `backdrop` is the stage art behind it.
fn toggle(
    open: bool,
    backdrop: bool,
    focus: &gpui_kit::FocusHandle,
    theme: &Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let hover = theme.accent;
    let mut ring = crate::dialog::focus_ring(theme);
    // On the stage art the control is `variant="media-navigation"`: a white ring.
    let ink = if backdrop {
        ring.color = gpui_kit::white();
        gpui_kit::white()
    } else if open {
        theme.sidebar_foreground
    } else {
        theme.muted_foreground
    };
    let glyph = if open {
        "panel-left-close"
    } else {
        "panel-left"
    };
    div()
        .id("toggle-sidebar")
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(dp(28.))
        .rounded(dp(6.))
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .track_focus(focus)
        .focus_visible(move |style| style.shadow(vec![ring]))
        .child(icon(glyph, dp(16.), ink))
        .on_click(|_, window, cx| window.dispatch_action(Box::new(ToggleSidebar), cx))
}

/// `HistoryNavigationButton`; `backdrop` is the stage art behind it.
fn history_button(
    back: bool,
    backdrop: bool,
    theme: &Theme,
    cx: &App,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let (id, glyph, label, command, default) = if back {
        let label = t("Go back");
        ("go-back", "arrow-left", label, "navigation.back", "mod+[")
    } else {
        let label = t("Go forward");
        (
            "go-forward",
            "arrow-right",
            label,
            "navigation.forward",
            "mod+]",
        )
    };
    let shortcut = crate::keybindings::shortcut(command, default, cx);
    let label = shortcut.map_or_else(
        || label.to_owned(),
        |spec| format!("{label} ({})", crate::keybindings::label(&spec)),
    );
    let enabled = History::can_go(back, cx);
    let hover = theme.accent;
    let mut ring = crate::dialog::focus_ring(theme);
    let ink = if backdrop {
        ring.color = gpui_kit::white();
        gpui_kit::white()
    } else {
        theme.foreground
    };
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(dp(28.))
        .rounded(dp(6.))
        .child(icon(glyph, dp(14.), ink))
        .tip(label)
        .when(!enabled, |button| button.opacity(0.64))
        .when(enabled, |button| {
            button
                .tab_index(0)
                .focus_visible(move |style| style.shadow(vec![ring]))
                .cursor_pointer()
                .hover(move |style| style.bg(hover))
                .on_click(move |_, window, cx| {
                    window.dispatch_action(Box::new(Go(command.to_owned())), cx);
                })
        })
}

impl Sidebar {
    /// `SidebarControl`: the toggle over the window's corner, whatever page is open.
    pub fn control(&self, open: bool, cx: &mut App) -> impl IntoElement {
        let theme = theme(cx).clone();
        let channel = crate::stage::channel(self.session.read(cx));
        let mark = crate::stage::mark(channel, theme.appearance, cx);
        let label = t("Toggle main sidebar");
        let label = match crate::keybindings::shortcut("sidebar.toggle", "mod+b", cx) {
            Some(spec) => tr!(
                "Toggle main sidebar ({shortcut})",
                shortcut = crate::keybindings::label(&spec)
            ),
            None => label.to_owned(),
        };
        div()
            .absolute()
            .top_0()
            .left(dp(10.))
            .h(TOPBAR_HEIGHT)
            .flex()
            .items_center()
            .child(
                toggle(
                    open,
                    open && mark.artwork().is_some(),
                    &self.toggle_focus,
                    &theme,
                )
                .tip(label),
            )
    }

    pub fn new(session: Entity<Session>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(t("Search")));
        let subscriptions = vec![
            cx.observe(&session, |this: &mut Self, session, cx| {
                let seen = session_key(session.read(cx));
                if seen != this.seen {
                    if seen.2 != this.seen.2 {
                        this.widen_scope(cx);
                    }
                    this.seen = seen;
                    cx.notify();
                }
            }),
            cx.subscribe(&search, |this, _, event: &InputEvent, cx| match event {
                InputEvent::Change => this.search_typed(cx),
                InputEvent::Focus | InputEvent::Blur => cx.notify(),
                _ => {}
            }),
            cx.observe_global::<crate::settings::store::ClientSettings>(|_, cx| cx.notify()),
            cx.observe_global::<SavedDrafts>(|_, cx| cx.notify()),
            cx.observe_global::<History>(|_, cx| cx.notify()),
        ];
        let seen = session_key(session.read(cx));
        let updates = {
            let session = session.clone();
            cx.new(|cx| crate::update_everything::UpdatePill::new(session, cx))
        };
        Self {
            toggle_focus: cx.focus_handle(),
            updates,
            session,
            search,
            settled_open: false,
            // `WORKING_SHELF_EXPANDED_KEY` defaults to collapsed on the web, as Snoozed does.
            working_open: false,
            snoozed_open: false,
            shelves: Shelves::default(),
            shelves_for: None,
            arrangement: Arrangement::default(),
            folders: Vec::new(),
            whole_folders: HashSet::new(),
            folder_places: Rc::default(),
            scope_keys: Vec::new(),
            picked: scope::Picked::default(),
            scope_menu: None,
            found: search::Search::default(),
            layout: row_layout::Layout::default(),
            project_names: HashMap::new(),
            wake_timer: None,
            tick: None,
            next_tick: std::cell::Cell::new(None),
            snooze_menu: None,
            row_menu: None,
            renaming: None,
            menu_focus: cx.focus_handle(),
            group_buttons: Rc::default(),
            hovered: None,
            hover_card: hover_card::HoverCard::default(),
            pressure_open: false,
            pressure_focus: cx.focus_handle(),
            over_pressure: false,
            pressure_clock: None,
            drawn: RefCell::default(),
            hints: false,
            hold: None,
            seen,
            scroll: gpui_kit::ScrollHandle::new(),
            shown: None,
            reveal: Rc::default(),
            gesture: None,
            probes: drag::Probes::default(),
            _subscriptions: subscriptions,
        }
    }

    /// The list's rows from the top, drafts first.
    pub fn listed(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Vec<Listed> {
        // Drawing lists them; a closed sidebar was not drawn since they last changed.
        drop(self.render(window, cx).into_any_element());
        self.drawn.take()
    }

    /// Notes a drawn row, and gives the key it shows for now.
    fn list_row(&self, row: Listed, cx: &App) -> Option<String> {
        let mut drawn = self.drawn.borrow_mut();
        drawn.push(row);
        let (command, default) = JUMPS.get(drawn.len() - 1).filter(|_| self.hints)?;
        let spec = crate::keybindings::shortcut(command, default, cx)?;
        Some(crate::keybindings::label(&spec))
    }

    /// `useThreadJumpHintsVisible`; `taken` where the keys mean something else.
    pub fn modifiers_held(
        &mut self,
        held: gpui_kit::Modifiers,
        taken: bool,
        cx: &mut Context<Self>,
    ) {
        let jumps = !taken
            && JUMPS.iter().any(|(command, default)| {
                crate::keybindings::shortcut(command, default, cx)
                    .is_some_and(|spec| crate::keybindings::holds_modifiers(&spec, held))
            });
        if std::mem::take(&mut self.hints) {
            cx.notify();
        }
        self.hold = jumps.then(|| {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(HINT_DELAY).await;
                let _ = this.update(cx, |this, cx| {
                    this.hints = true;
                    cx.notify();
                });
            })
        });
    }

    fn header(&self, theme: &Theme, mobile: bool, cx: &mut Context<Self>) -> gpui_kit::Div {
        let channel = crate::stage::channel(self.session.read(cx));
        let mark = crate::stage::mark(channel, theme.appearance, cx);
        let art = (mark.artwork()).map(|art| crate::stage::header(art, theme.appearance, cx));
        let backdrop = art.is_some();
        let (brand, brand_muted) = if backdrop {
            let white: gpui_kit::Hsla = gpui_kit::white();
            (white, white.opacity(0.7))
        } else {
            (theme.foreground, theme.muted_foreground)
        };
        div()
            .relative()
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .h(TOPBAR_HEIGHT)
            .pr_3()
            // The art is wider than any sidebar and shows from its left edge.
            .children(art.map(|art| {
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .h(dp(80.))
                    .overflow_hidden()
                    .child(art)
            }))
            // Beside the page the toggle belongs to the window, which keeps it while the sidebar
            // is closed; a sheet covers that one.
            .child(if mobile {
                toggle(true, backdrop, &self.toggle_focus, theme).ml(dp(10.))
            } else {
                div().id("toggle-sidebar-room").ml(dp(10.)).size(dp(28.))
            })
            // `SidebarBrand` is `hidden md:flex`.
            .when(!mobile, |header| {
                header.child(
                    div()
                        .ml(dp(4.))
                        .flex()
                        .items_center()
                        .gap_1()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .child(
                            svg()
                                .path("icons/t3-wordmark.svg")
                                .w(dp(16.6))
                                .h(dp(10.))
                                .text_color(brand),
                        )
                        .child(
                            div()
                                .font_features(crate::prefs::tight())
                                .text_color(brand_muted)
                                .child("Code"),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .child(history_button(true, backdrop, theme, cx))
                                .child(history_button(false, backdrop, theme, cx)),
                        ),
                )
            })
            .when_some(
                match mark {
                    crate::stage::Mark::Pill(channel) => Some(channel.name()),
                    _ => None,
                },
                |header, name| {
                    header.child(
                        div()
                            .ml_1()
                            .flex()
                            .items_center()
                            .justify_center()
                            .h(dp(16.))
                            .px(dp(3.))
                            .rounded(dp(4.))
                            .bg(theme.muted)
                            .text_size(dp(10.))
                            .line_height(dp(10.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.foreground)
                            .child(name),
                    )
                },
            )
    }

    fn search_row(
        &self,
        theme: &Theme,
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let hover = theme.sidebar_row_hover;
        let has_projects = !self.session.read(cx).shell.projects.is_empty();
        let shortcut = |command, default| {
            let spec = crate::keybindings::shortcut(command, default, cx)?;
            Some(crate::keybindings::label(&spec))
        };
        let label = match shortcut("chat.new", "mod+shift+o") {
            Some(shortcut) => tr!("New thread ({shortcut})", shortcut),
            None => t("New thread").to_owned(),
        };
        div()
            .flex()
            .flex_none()
            .items_center()
            .h(dp(32.))
            .mx(dp(8.))
            .mt(dp(8.))
            .gap_1()
            .child(self.search_field(theme, window, cx))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .when(has_projects, |row| row.child(self.scope_trigger(theme, cx)))
                    .child(
                        // `handleNewThread`: what `chat.new` does; Shift keeps the current project.
                        div()
                            .id("new-thread")
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(dp(28.))
                            .rounded(dp(6.))
                            .child(icon("square-pen", dp(16.), theme.sidebar_icon))
                            .tip(label)
                            .when(!has_projects, |button| button.opacity(0.5))
                            .when(has_projects, |button| {
                                button
                                    .cursor_pointer()
                                    .hover(move |style| style.bg(hover))
                                    .on_click(cx.listener(Self::press_new_thread))
                            }),
                    ),
            )
    }

    /// A list narrowed to one project already says where the next thread belongs.
    fn press_new_thread(
        &mut self,
        event: &gpui_kit::ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.modifiers().shift {
            window.dispatch_action(Box::new(crate::NewLocalThread), cx);
            return;
        }
        let target = (!crate::prefs::folders() && self.scope_keys.len() == 1)
            .then(|| {
                let session = self.session.read(cx);
                let current = session.current_project(cx);
                let chosen = scope::chosen(session, cx);
                let only = chosen.first()?;
                let current = current.filter(|id| only.contains(id));
                Some(current.unwrap_or_else(|| only.representative.id.clone()))
            })
            .flatten();
        match target {
            Some(project) => self
                .session
                .update(cx, |session, cx| session.start_draft(project, cx)),
            None => window.dispatch_action(Box::new(crate::NewThread), cx),
        }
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

    fn start_rename(&mut self, thread_id: ThreadId, window: &mut Window, cx: &mut Context<Self>) {
        let machine = self.session.read(cx).machine_of_thread(&thread_id);
        if machine.grants.deny("orchestration:operate") {
            return;
        }
        let save = |this: &mut Self, _: &mut Window, cx: &mut Context<Self>| {
            if let Some(rename) = this.renaming.take() {
                rename.save(&this.session, cx);
                cx.notify();
            }
        };
        self.renaming = Rename::start(&self.session, thread_id, save, window, cx);
        cx.notify();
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
                .h(dp(20.))
                .rounded(dp(4.))
                .bg(theme.card)
                .border_1()
                .border_color(theme.foreground)
                .px(dp(3.))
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
                        .h(dp(18.)),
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
        let hint = self.list_row(Listed::Thread(thread.id.clone()), cx);
        let look = self.look(session, thread, theme, cx);
        let place = row_layout::slot(&self.layout);
        let status = status::of(session, thread, time::now_ms(), theme);
        let woke = place.status && status.as_ref().is_some_and(|status| status.woke.is_some());
        let label = match status.filter(|_| place.status) {
            Some(status) => Some(self.status_label(thread, status, 16., cx)),
            None => place.time.then(|| activity_time(thread, now, theme)),
        };
        let menu_open = self.snooze_menu.as_ref() == Some(&thread.id);
        let show_controls = menu_open || self.hovered.as_ref() == Some(&thread.id);
        let controls =
            show_controls.then(|| self.row_controls(thread, section, menu_open, false, theme, cx));
        let lifted = self.lifted(&thread.id);
        let badge = lifted.map(|lifted| lifted.badge(theme));
        let trailing = div()
            .relative()
            .flex()
            .flex_none()
            .h(dp(20.))
            .items_stretch()
            .justify_end()
            .text_xs()
            .when(!show_controls || woke, |slot| {
                slot.children(badge.or_else(|| {
                    let label = label?;
                    Some(div().flex().items_center().child(label).into_any_element())
                }))
            })
            .children(controls);
        let marks = row_layout::Marks {
            draft: look.draft.then(|| draft_mark(theme).into_any_element()),
            pin: lifted
                .map_or(section == Section::Pinned, |row| row.shows_pin)
                .then(|| self.pin_mark(thread, lifted.is_some(), theme, cx)),
            pressure: pressure_mark(session, thread, theme),
            slot: hinted(trailing, hint.filter(|_| !menu_open), theme),
        };
        let mut items = self.row_items(session, thread, &look, theme);
        items.title.input = self.rename_input(thread, theme, cx);
        if !place.time {
            let status = status::of(session, thread, time::now_ms(), theme);
            items.time = Some(match status {
                Some(status) => self.status_label(thread, status, 14., cx),
                None => activity_time(thread, now, theme),
            });
        }
        self.row_shell(thread, cx)
            .py(row_layout::pad())
            .mb(px(1.))
            .when(lifted.is_some_and(|row| row.in_group), |row| {
                row.pl(dp(20.))
            })
            .child(row_layout::card(
                self.surface(look.active, look.draft, menu_open, lifted, theme)
                    .when(look.faded, |card| card.opacity(0.7)),
                items,
                marks,
                &self.layout,
                theme,
            ))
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
            .when(
                self.reveal.get()
                    && (self.shown.as_ref()).is_some_and(|(shown, _)| *shown == thread.id),
                |row| {
                    let card = div().absolute().left_0().right_0();
                    let card = card.top(row_layout::pad()).bottom(row_layout::pad());
                    row.child(card.child(crate::ui::reveal(&self.scroll, self.reveal.clone())))
                },
            )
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
                .rounded(dp(6.))
                .bg(base.blend(theme.sidebar_row_active))
                .shadow_lg()
                .map(crate::ui::css_blur);
        }
        row_surface(active, draft, menu_open, theme)
    }

    fn project_name<'a>(&'a self, project: &'a ProjectShell) -> &'a str {
        let shared = self.project_names.get(&project.id);
        shared.unwrap_or(&project.title)
    }

    fn look<'a>(
        &'a self,
        session: &'a Session,
        thread: &ThreadShell,
        theme: &Theme,
        cx: &App,
    ) -> Look<'a> {
        let active = is_open(session, thread);
        let recede = !active && recedes(session, thread);
        let forward = self.hovered.as_ref() == Some(&thread.id)
            || self.lifted(&thread.id).is_some_and(|row| row.hovered);
        let project = session
            .shell
            .projects
            .iter()
            .find(|project| project.id == thread.project_id);
        Look {
            active,
            draft: !active && SavedDrafts::has(&thread.id, cx),
            title: if thread.title.trim().is_empty() {
                t("New thread").to_owned()
            } else {
                thread.title.clone()
            },
            weight: if recede {
                FontWeight::NORMAL
            } else {
                FontWeight::MEDIUM
            },
            // A receded title comes forward under the pointer (`group-hover:text-foreground`).
            color: if recede && !forward {
                theme.sidebar_foreground.opacity(0.75)
            } else {
                theme.sidebar_foreground
            },
            receded: recede && !forward,
            faded: recede && !forward && works(session, thread),
            project,
            project_title: project.map_or("", |project| self.project_name(project)),
        }
    }

    /// A row's status in its colour, with how long it has been; a wake is dismissed by a click.
    fn status_label(
        &self,
        thread: &ThreadShell,
        status: status::Status,
        size: f32,
        cx: &Context<Self>,
    ) -> AnyElement {
        let label = status::face(&status, size)
            .children((status.since).map(|since| self.row_duration(since, time::now_ms())));
        let Some(woke) = status.woke else {
            return label.into_any_element();
        };
        let id = thread.id.clone();
        label
            .cursor_pointer()
            .hover(Styled::underline)
            .tip(t("Dismiss Woke notification"))
            .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.session.update(cx, |session, cx| {
                    session.acknowledge_woke(id.clone(), woke.clone(), cx);
                });
            }))
            .into_any_element()
    }

    /// What the thread has for each item a row can show, but for the time.
    fn row_items(
        &self,
        session: &Session,
        thread: &ThreadShell,
        look: &Look,
        theme: &Theme,
    ) -> row_layout::Items {
        // Answers are keyed by the project's repository; "No project" has none to match.
        let machine = session.machine(thread.server);
        let scratch = session
            .project_root(&thread.project_id)
            .zip(machine.scratch_root())
            .is_some_and(|(root, scratch)| {
                root.trim_end_matches('/') == scratch.trim_end_matches('/')
            });
        let mark = project_icon(
            look.project,
            look.project.map_or("", |project| &project.title),
            icon_size(),
            theme,
        );
        let mut items = sample_items(session, thread, mark, look.receded, theme);
        items.title.text.clone_from(&look.title);
        items.title.weight = look.weight;
        items.title.color = look.color;
        look.project_title.clone_into(&mut items.project_name);
        items.terminals = self.terminals_badge(session, thread, theme);
        items.pull_request = self.pull_request_badge(session, thread, !scratch, theme);
        items.issues = self.issues_badge(session, thread, theme);
        items
    }

    /// `ThreadTerminalStatusButton`: a program runs in one of the thread's terminals.
    fn terminals_badge(
        &self,
        session: &Session,
        thread: &ThreadShell,
        theme: &Theme,
    ) -> Option<AnyElement> {
        let running = session.running_terminals().get(&thread.id)?;
        let terminal = running.first()?.clone();
        let (session, thread) = (self.session.clone(), thread.id.clone());
        let label = tr!(
            "{count} terminal processes running. Open terminal",
            count = running.len()
        );
        Some(
            div()
                .id(SharedString::from(format!("thread-terminals-{thread}")))
                .flex_none()
                .cursor_pointer()
                .hover(|badge| badge.opacity(0.8))
                .child(icon("terminal", dp(14.), running_ink(theme)))
                .tip(label)
                .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    session.update(cx, |_, cx| {
                        cx.emit(crate::session::OpenTerminal {
                            thread: thread.clone(),
                            terminal: terminal.clone(),
                        });
                    });
                })
                .into_any_element(),
        )
    }

    /// The badges a one-line row keeps at its end.
    fn line_badges(
        &self,
        session: &Session,
        thread: &ThreadShell,
        theme: &Theme,
    ) -> Vec<AnyElement> {
        use row_layout::Item;
        let shows = |item| row_layout::shows(&self.layout, item);
        let terminals = shows(Item::Terminals)
            .then(|| self.terminals_badge(session, thread, theme))
            .flatten();
        let issues = shows(Item::Issues)
            .then(|| self.issues_badge(session, thread, theme))
            .flatten();
        terminals.into_iter().chain(issues).collect()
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
        let hint = self.list_row(Listed::Thread(thread.id.clone()), cx);
        let active = is_open(session, thread);
        let hovered = self.hovered.as_ref() == Some(&thread.id);
        let lit = active || hovered;
        let project = session
            .shell
            .projects
            .iter()
            .find(|project| project.id == thread.project_id);
        let title = if thread.title.trim().is_empty() {
            t("New thread").to_owned()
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
            crate::prefs::tabular(div())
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
                row.pl(dp(20.))
            })
            .child(
                self.surface(active, draft, false, lifted, theme)
                    .flex()
                    .items_center()
                    .gap(dp(10.))
                    .h(dp(36.))
                    .px(dp(10.))
                    .child(project_icon_with(
                        project,
                        project.map_or("", |project| &project.title),
                        icon_size(),
                        theme,
                        !hovered && (section == Section::Settled || !active),
                    ))
                    .children(draft.then(|| draft_mark(theme)))
                    .child(match self.rename_input(thread, theme, cx) {
                        Some(input) => input.mx(dp(-4.)),
                        None => div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .line_height(dp(20.))
                            .text_color(if lit {
                                theme.sidebar_foreground
                            } else {
                                theme.secondary_label
                            })
                            .child(title),
                    })
                    .children(self.line_badges(session, thread, theme))
                    .child(hinted(
                        div()
                            .flex()
                            .flex_none()
                            .h(dp(24.))
                            .min_w(dp(32.))
                            .items_center()
                            .justify_end()
                            .child(trailing),
                        hint,
                        theme,
                    )),
            )
            .into_any_element()
    }

    /// The status slot's hover controls (`SidebarThreadRow.tsx`): Snooze and Settle on listed
    /// rows, Wake on snoozed rows, Un-settle on settled rows. `compact` rows show icons alone.
    /// The pin of a pinned row, which unpins it.
    fn pin_mark(
        &self,
        thread: &ThreadShell,
        lifted: bool,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let ink = theme.muted_foreground.opacity(0.65);
        let machine = self.session.read(cx).machine(thread.server);
        if lifted || machine.grants.deny("orchestration:operate") {
            return icon("pin", dp(12.), ink).into_any_element();
        }
        let (session, id) = (self.session.clone(), thread.id.clone());
        let ring = crate::work_log::row::ring(theme);
        let foreground = theme.foreground;
        div()
            .id("unpin")
            .group("unpin")
            .relative()
            .flex_none()
            .size(dp(12.))
            .rounded(dp(4.))
            .cursor_pointer()
            .tab_index(0)
            .focus_visible(move |style| style.shadow(vec![ring]))
            .child(icon("pin", dp(12.), ink).group_hover("unpin", |pin| pin.opacity(0.)))
            .child(
                icon("pin-off", dp(12.), foreground)
                    .absolute()
                    .inset_0()
                    .opacity(0.)
                    .group_hover("unpin", |pin| pin.opacity(1.)),
            )
            .tip(t("Unpin thread"))
            .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                let unpin = crate::thread_menu::ThreadAct::Pin(false);
                crate::thread_menu::run(&session, id.clone(), unpin, cx);
            })
            .into_any_element()
    }

    fn row_controls(
        &self,
        thread: &ThreadShell,
        section: Section,
        menu_open: bool,
        compact: bool,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let control = |id, glyph, size| row_control(id, glyph, size, theme);
        let thread_id = thread.id.clone();
        let session = self.session.clone();
        let machine = session.read(cx).machine(thread.server);
        let read_only = machine.grants.deny("orchestration:operate");
        let buttons: Vec<AnyElement> = match section {
            Section::Snoozed => vec![
                control("wake", "alarm-clock-off", 12.)
                    .tip(t("Wake thread now"))
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        session.update(cx, |session, cx| session.unsnooze(thread_id.clone(), cx));
                    })
                    .into_any_element(),
            ],
            Section::Settled => vec![
                control("unsettle", "undo-2", 14.)
                    .tip(t("Un-settle thread"))
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        session.update(cx, |session, cx| session.unsettle(thread_id.clone(), cx));
                    })
                    .into_any_element(),
            ],
            _ => {
                let mut buttons = Vec::new();
                if snooze::can_snooze(thread) && !read_only {
                    let menu_id = thread.id.clone();
                    buttons.push(
                        div()
                            .relative()
                            .flex()
                            .child(
                                control("snooze", "clock", 12.)
                                    .when(!menu_open, |button| button.tip(t("Snooze thread")))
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
                            |button| button.px_2().mr(dp(-8.)),
                            |button| button.mr(dp(-4.)).child(t("Settle")),
                        )
                        .tip(t("Settle thread"))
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
                .tip(t("Discard draft"))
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
        let has_presets = !presets.is_empty();
        let custom_thread = thread.id.clone();
        let custom = crate::menu::item("snooze-custom", t("Custom…"), theme).on_click(cx.listener(
            move |this, _, _, cx| {
                cx.stop_propagation();
                this.snooze_menu = None;
                let thread_id = custom_thread.clone();
                this.session.update(cx, |_, cx| {
                    cx.emit(crate::session::RequestCustomSnooze(vec![thread_id]));
                });
            },
        ));
        let separator = has_presets.then(|| div().mx_2().my_1().h(px(1.)).bg(theme.border));
        let rows = presets.into_iter().enumerate().map(|(index, preset)| {
            let thread_id = thread.id.clone();
            crate::menu::row(("snooze-preset", index), theme)
                .child(crate::menu::Name(preset.label.into()))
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
            div().absolute().top(dp(24.)).left_0().child(
                crate::menu::surface(theme)
                    .id("snooze-menu")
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
                crate::i18n::meaning(0xabfc_a572_4188_e907, "Working"),
                shelves.working.len(),
                self.working_open,
            ),
            Section::Snoozed => (
                "snoozed-shelf",
                crate::i18n::meaning(0x738a_c747_9292_dfc6, "Snoozed"),
                shelves.snoozed.len(),
                self.snoozed_open,
            ),
            _ => (
                "settled-shelf",
                crate::i18n::meaning(0x663f_4b25_5cfd_45d7, "Settled"),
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
            .h(dp(32.))
            .mx(dp(2.))
            .px(dp(8.))
            .rounded(dp(6.))
            .cursor_pointer()
            .hover(move |style| style.bg(hover))
            .text_xs()
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.sidebar_muted_foreground)
            .child(div().flex_1().child(label))
            .child(div().mr(dp(8.)).child(count.to_string()))
            .child(icon(
                if open {
                    "chevron-down"
                } else {
                    "chevron-right"
                },
                dp(12.),
                theme.sidebar_muted_foreground,
            ))
    }

    /// `ThreadPullRequestBadgeControl` and `ThreadLinkedIssueBadgeControl` on the row's second
    /// line: the state glyph and the number (or `+n` for several).
    fn pull_request_badge(
        &self,
        session: &Session,
        thread: &ThreadShell,
        live: bool,
        theme: &Theme,
    ) -> Option<AnyElement> {
        let crate::session::PrBadge {
            glyph,
            tone,
            text,
            url,
        } = session.pr_badge(thread, live, theme)?;
        // One pull request opens it (`handlePrClick`): in the row's right panel while a
        // thread is shown, else on the git host. Several open the Linked items list.
        let Some(url) = url else {
            return Some(self.list_badge("pr", thread, link_badge(glyph, tone, text)));
        };
        let thread_id = thread.id.clone();
        let session = self.session.clone();
        Some(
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
                    let external = keys.platform || keys.control || keys.shift || keys.alt;
                    let in_app =
                        crate::settings::store::client_value("pullRequestLinksOpenInApp", cx)
                            != Value::Bool(false);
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
                .child(link_badge(glyph, tone, text))
                .into_any_element(),
        )
    }

    fn issues_badge(
        &self,
        session: &Session,
        thread: &ThreadShell,
        theme: &Theme,
    ) -> Option<AnyElement> {
        let (glyph, tone, text) = session.issue_badge(thread, theme)?;
        Some(self.list_badge("issue", thread, link_badge(glyph, tone, text)))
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
        let lit = theme.sidebar_foreground;
        let item = |name: &'static str, label: &'static str| {
            div()
                .id(label)
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .size(dp(32.))
                .rounded(dp(6.))
                .cursor_pointer()
                .group(label)
                .hover(move |style| style.bg(hover))
                .tip(label)
                .child(crate::ui::nav_icon(name, label, false, theme))
        };
        let session = self.session.read(cx);
        let undo = session.undo.as_ref().map(|notice| {
            let label = crate::session::UndoNotice::undo_label(cx);
            let session = self.session.clone();
            div()
                .flex()
                .flex_1()
                .min_w_0()
                // A summary that does not fit beside the button wraps into the clipped line.
                .flex_row_reverse()
                .flex_wrap()
                .gap_x_1()
                .h(dp(24.))
                .overflow_hidden()
                .whitespace_nowrap()
                .text_size(dp(11.))
                .line_height(dp(24.))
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
        let hidden = crate::settings::store::client_read("hiddenNavigationEntries", cx);
        let hides = |entry: &str| {
            let entries = hidden.as_array();
            entries.is_some_and(|entries| entries.iter().any(|hidden| hidden == entry))
        };
        if session.page != crate::session::Page::Chat {
            // `isSidebarUtilityPage`: one Back button in place of the utility icons.
            let session = self.session.clone();
            return div()
                .flex()
                .flex_none()
                .items_center()
                .px(dp(8.))
                .pb(dp(8.))
                .pt_1()
                .child(
                    div()
                        .id("sidebar-back")
                        .group("back")
                        .flex()
                        .flex_1()
                        .items_center()
                        .gap_2()
                        .h(dp(32.))
                        .px(dp(10.))
                        .rounded(dp(6.))
                        .cursor_pointer()
                        .hover(move |style| style.bg(hover).text_color(lit))
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.sidebar_muted_foreground.opacity(0.8))
                        .on_click(move |_, _, cx| {
                            session.update(cx, |session, cx| {
                                session.open_page(crate::session::Page::Chat, cx);
                            });
                        })
                        .child(crate::ui::nav_icon("arrow-left", "back", false, theme))
                        .child(t("Back")),
                );
        }
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap_1()
            .px(dp(8.))
            .pb(dp(8.))
            .pt_1()
            .child(item("settings", t("Settings")).on_click({
                let session = self.session.clone();
                move |_, _, cx| {
                    session.update(cx, |_, cx| {
                        cx.emit(crate::session::OpenSettings("/settings/general"));
                    });
                }
            }))
            .when(!hides("pullRequests"), |row| {
                let session = self.session.clone();
                row.child(item("git-pull-request-arrow", t("Pull requests")).on_click(
                    move |_, _, cx| {
                        session.update(cx, |session, cx| {
                            session.open_page(crate::session::Page::PullRequests, cx);
                        });
                    },
                ))
            })
            // Issues only when the server advertises them (`useIssuesSupported`).
            .when(issues && !hides("issues"), |row| {
                let session = self.session.clone();
                row.child(
                    item(
                        "circle-dot",
                        crate::i18n::meaning(0xb1b6_544a_2908_aef6, "Issues"),
                    )
                    .on_click(move |_, _, cx| {
                        session.update(cx, |session, cx| {
                            session.open_page(crate::session::Page::Issues, cx);
                        });
                    }),
                )
            })
            .when(!hides("usage"), |row| {
                let session = self.session.clone();
                row.child(
                    item("chart-no-axes-column", t("Usage")).on_click(move |_, _, cx| {
                        session.update(cx, |_, cx| cx.emit(crate::session::OpenUsage));
                    }),
                )
            })
            .children(undo)
            .child(self.updates.clone())
    }

    /// The shelves for this frame, rebuilt when the shell, the search or a snooze wake changes.
    fn refresh_shelves(&mut self, cx: &mut Context<Self>) {
        self.read_scope(cx);
        let session = self.session.read(cx);
        let order = crate::settings::store::held_value("sidebarProjectSortOrder", cx);
        let arrangement = Arrangement::current(session, cx);
        let key = (
            session.shell_version,
            session.config_version,
            (
                Grouping::current(cx),
                crate::settings::store::client_read(crate::project_groups::RULES, cx),
            ),
            order.as_str().map(str::to_owned),
            arrangement.clone(),
        );
        if self.shelves_for.as_ref() == Some(&key) {
            return;
        }
        self.shelves = Shelves::of(&session.shell, time::now_ms(), &arrangement);
        self.folders = if arrangement.folders {
            folders::folders(session, &self.shelves.active, cx)
        } else {
            Vec::new()
        };
        self.project_names = crate::project_groups::shared_names(session, cx);
        self.arrangement = arrangement;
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
                .timer(Duration::from_millis(delay + 50))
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

/// One of the buttons a row shows under the pointer.
pub fn row_control(
    id: &'static str,
    glyph: &'static str,
    size: f32,
    theme: &Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let (muted, foreground) = (theme.muted_foreground, theme.foreground);
    div()
        .id(id)
        .flex()
        .items_center()
        .gap_1()
        .px(dp(6.))
        .rounded(dp(6.))
        .cursor_pointer()
        .text_xs()
        .text_color(muted)
        .hover(move |style| style.text_color(foreground))
        .child(icon(glyph, dp(size), muted))
}

/// A row's fill at rest, open and under the pointer.
pub fn row_surface(active: bool, draft: bool, menu_open: bool, theme: &Theme) -> gpui_kit::Div {
    let (rest, hover) = if draft {
        (theme.warning.opacity(0.04), theme.warning.opacity(0.08))
    } else {
        (gpui_kit::transparent_black(), theme.sidebar_row_hover)
    };
    div().rounded(dp(6.)).cursor_pointer().when_else(
        active,
        |row| {
            row.bg(theme.sidebar_row_active)
                // An inset ring, which takes no room as a border would.
                .when(!theme.is_dark(), |row| {
                    row.relative().child(
                        div()
                            .absolute()
                            .inset_0()
                            .rounded(dp(6.))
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

/// How a row shows its thread's title and project.
struct Look<'a> {
    active: bool,
    draft: bool,
    title: String,
    weight: FontWeight,
    color: gpui_kit::Hsla,
    /// A row with nothing new steps back until the pointer is on it, one at work further.
    receded: bool,
    faded: bool,
    project: Option<&'a ProjectShell>,
    project_title: &'a str,
}

/// `shouldRecedeThreadListRow`: busy rows, and read rows with nothing new (an approval the user
/// has seen included), step back.
pub fn recedes(session: &Session, thread: &ThreadShell) -> bool {
    let quiet = match session.shell.family.indicator(thread) {
        ThreadIndicator::Idle
        | ThreadIndicator::Working
        | ThreadIndicator::Waiting
        | ThreadIndicator::Preparing => true,
        ThreadIndicator::Approval => !unseen_completion(thread),
        _ => false,
    };
    quiet && snooze::woke_at(thread, time::now_ms()).is_none()
}

pub fn works(session: &Session, thread: &ThreadShell) -> bool {
    let indicator = session.shell.family.indicator(thread);
    matches!(
        indicator,
        ThreadIndicator::Working | ThreadIndicator::Preparing
    )
}

/// `draftIndicator`: the thread has text its composer has not sent.
fn draft_mark(theme: &Theme) -> impl IntoElement {
    div()
        .id("draft-mark")
        .flex_none()
        .tip(t("Unsent draft"))
        .child(icon("square-pen", dp(12.), theme.warning_foreground))
}

/// `text-teal-600 dark:text-teal-300/90`.
fn running_ink(theme: &Theme) -> gpui_kit::Hsla {
    if theme.is_dark() {
        gpui_kit::Hsla::from(gpui_kit::rgb(0x0046_ecd5)).opacity(0.9)
    } else {
        gpui_kit::rgb(0x0000_9689).into()
    }
}

pub fn activity_time(thread: &ThreadShell, now: i64, theme: &Theme) -> AnyElement {
    crate::prefs::tabular(div())
        .text_color(theme.secondary_label)
        .child(time::relative(
            t3_client::store::activity_timestamp(thread),
            now,
        ))
        .into_any_element()
}

fn pressure_mark(session: &Session, thread: &ThreadShell, theme: &Theme) -> Option<AnyElement> {
    pressure::note(session.machine(thread.server), &thread.id)?;
    Some(icon("triangle-alert", dp(12.), theme.warning_foreground).into_any_element())
}

fn link_badge(glyph: &'static str, tone: gpui_kit::Hsla, text: String) -> AnyElement {
    crate::prefs::tabular(div())
        .flex()
        .flex_none()
        .items_center()
        .gap(dp(2.))
        .text_xs()
        .text_color(tone)
        .child(icon(glyph, dp(12.), tone))
        .child(text)
        .into_any_element()
}

/// A thread's items without anything to click, as the layout editor's samples show them.
pub fn sample_items(
    session: &Session,
    thread: &ThreadShell,
    project_icon: AnyElement,
    receded: bool,
    theme: &Theme,
) -> row_layout::Items {
    let machine = session.machine(thread.server);
    let tasks = thread.extra.get("pendingBackgroundTasks");
    let tasks = tasks.and_then(Value::as_array).into_iter().flatten();
    let badge = session.pr_badge(thread, false, theme);
    row_layout::Items {
        title: row_layout::Title {
            text: thread.title.clone(),
            weight: FontWeight::MEDIUM,
            color: theme.sidebar_foreground,
            input: None,
        },
        project_icon: Some(project_icon),
        project_name: String::new(),
        machine: (machine.icon(), machine.environment_label().to_owned()),
        branch: thread.branch.clone(),
        // `formatWorktreePathForDisplay`: the folder's name.
        worktree: thread.worktree_path.as_deref().map(|path| {
            let name = path.trim_end_matches('/').rsplit('/').next();
            name.unwrap_or(path).to_owned()
        }),
        terminals: None,
        subagents: tasks.filter(|task| task["kind"] == "subagent").count(),
        pull_request: badge.map(|badge| link_badge(badge.glyph, badge.tone, badge.text)),
        issues: (session.issue_badge(thread, theme))
            .map(|(glyph, tone, text)| link_badge(glyph, tone, text)),
        provider: Some(
            crate::ui::provider_stack(
                past_providers(thread),
                account_icon(
                    &thread.provider_instance_id,
                    machine,
                    dp(14.),
                    0.6,
                    Badge {
                        reach: 3.,
                        height: 12.,
                        edge: theme.card,
                    },
                    theme,
                ),
                machine,
                theme,
            )
            .when(receded, |mark| {
                mark.text_color(theme.sidebar_muted_foreground.opacity(0.75))
            })
            .into_any_element(),
        ),
        time: None,
    }
}

/// `resolveThreadProviderStack` without the current one: the last two it ran on before.
fn past_providers(thread: &ThreadShell) -> Vec<String> {
    let history = thread.extra.get("providerInstanceHistory");
    let past = (history.and_then(Value::as_array).into_iter().flatten())
        .filter_map(Value::as_str)
        .filter(|id| *id != thread.provider_instance_id);
    let mut last: Vec<String> = past.rev().take(2).map(str::to_owned).collect();
    last.reverse();
    last
}

/// When a snoozed thread wakes.
fn snooze_label(until: &str, theme: &Theme) -> AnyElement {
    crate::prefs::tabular(div())
        .flex()
        .items_center()
        .gap_1()
        .text_xs()
        .text_color(theme.info_foreground)
        .child(icon("alarm-clock", dp(12.), theme.info_foreground))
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
        self.drawn.borrow_mut().clear();
        self.session.update(cx, Session::fetch_issue_states);
        let theme = theme(cx).clone();
        self.refresh_shelves(cx);
        self.refresh_search(cx);
        self.layout = row_layout::Layout::of(cx);
        let session = self.session.read(cx);
        let at = match &session.selection {
            _ if session.page != crate::session::Page::Chat => None,
            Selection::Thread(id) => Some((id.clone(), false)),
            Selection::Draft { id, .. } => Some((id.clone(), true)),
            Selection::None => self.shown.clone(),
        };
        if self.shown != at {
            // A row under the pointer was just clicked, so it is in view. A draft's first send
            // makes its thread in place, and nobody looks for that one.
            self.reveal.set(at.as_ref().is_some_and(|(id, draft)| {
                let in_place = self.shown.as_ref().is_some_and(|(shown, _)| shown == id);
                !draft && !in_place && self.hovered.as_ref() != Some(id)
            }));
            self.shown = at;
        }
        let toggled = crate::thread_groups::toggled(cx);
        let pressure = self.pressure_notice(&theme, cx);
        let header = self.header(&theme, crate::theme::is_mobile(window), cx);
        let session = self.session.read(cx);
        let issues = (session.machines.iter()).any(|machine| machine.supports("issues"));
        let now = time::now();
        let searching = self.is_searching(cx);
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
            .px(dp(8.))
            .pb(dp(8.));
        let drafts = if searching {
            Vec::new()
        } else {
            self.draft_block(session, &theme, cx)
        };
        let nothing = if self.scope_keys.is_empty() {
            listed == 0
        } else {
            listed == settled.len()
        };
        if nothing && self.folders.is_empty() && drafts.is_empty() && !searching {
            list = list.child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_6()
                    .text_xs()
                    .line_height(dp(16.))
                    .text_color(theme.muted_foreground.opacity(0.6))
                    .child(match self.picked.names.as_slice() {
                        _ if session.shell.projects.is_empty() => t("No projects yet").to_owned(),
                        [] => t("No threads yet").to_owned(),
                        [only] if settled.is_empty() => {
                            tr!("No threads in {project} yet", project = only)
                        }
                        [only] => tr!("No active threads in {project}", project = only),
                        _ if settled.is_empty() => t("No threads in these projects yet").to_owned(),
                        _ => t("No active threads in these projects").to_owned(),
                    })
                    .when(!self.picked.names.is_empty(), |empty| {
                        let hover = theme.sidebar_row_hover;
                        let lit = theme.sidebar_foreground;
                        empty.child(
                            div()
                                .id("sidebar-all-projects")
                                .px(dp(10.))
                                .py_1()
                                .rounded(dp(6.))
                                .border_1()
                                .border_color(theme.sidebar_border)
                                .text_size(dp(11.))
                                .line_height(dp(16.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.sidebar_muted_foreground)
                                .cursor_pointer()
                                .hover(move |style| style.bg(hover).text_color(lit))
                                .child(t("Show all projects"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.show_all_projects(cx);
                                })),
                        )
                    })
                    .when(session.shell.projects.is_empty(), |empty| {
                        let hover = theme.sidebar_row_hover;
                        let lit = theme.sidebar_foreground;
                        empty.child(
                            div()
                                .id("sidebar-add-project")
                                .flex()
                                .items_center()
                                .gap(dp(6.))
                                .px(dp(10.))
                                .py_1()
                                .rounded(dp(6.))
                                .border_1()
                                .border_color(theme.sidebar_border)
                                .text_size(dp(11.))
                                .line_height(dp(16.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.sidebar_muted_foreground)
                                .cursor_pointer()
                                .hover(move |style| style.bg(hover).text_color(lit))
                                .child(div().mx(dp(-2.)).child(icon(
                                    "plus",
                                    dp(12.),
                                    theme.sidebar_muted_foreground,
                                )))
                                .child(t("Add project"))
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
        if searching {
            list = list.children(self.found_rows(&rows, cx));
        } else if let Some(drag) = self.dragging() {
            list = list.children(self.drag_list(drag, &rows, cx));
        } else {
            list = list
                .children(self.section(&pinned, Section::Pinned, &rows, cx))
                .children(if self.arrangement.folders {
                    self.folder_list(&rows, cx)
                } else {
                    self.section(&active, Section::Active, &rows, cx)
                })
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
            // A drag draws the shelves itself, and a search looks through them.
            if searching || self.dragging().is_some() {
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
        self.schedule_tick(cx);
        let background = if crate::theme::is_mobile(window) {
            // The sheet is portaled out of the app shell, so it takes the root `--sidebar`.
            theme.settings_nav
        } else {
            theme.sidebar
        };
        div()
            .flex()
            .flex_col()
            .w(crate::theme::sidebar_width(window))
            .h_full()
            .relative()
            .bg(background)
            .text_color(theme.sidebar_foreground)
            .border_r_1()
            .border_color(theme.sidebar_border)
            .child(crate::grain::grain())
            .child(header)
            .child(self.search_row(&theme, window, cx))
            .child(div().h(dp(8.)).flex_none())
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .child(list)
                    .child(crate::ui::scroll_fades(
                        &self.scroll,
                        12.,
                        crate::grain::over(background),
                    )),
            )
            .children(pressure)
            .child(self.footer(issues, &theme, cx))
            .child(div().absolute().top_0().child(drag::probe(
                cx.entity(),
                None,
                false,
                |probes| &probes.origin,
            )))
            .children(self.drag_layer(&rows, cx))
            .children(self.carried_ghost(&theme, cx))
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
