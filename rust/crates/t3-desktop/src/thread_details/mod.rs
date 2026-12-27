//! The thread details card (`ThreadDetailsPanel.tsx`, `ThreadDetailsCard.tsx`): where the open
//! thread or draft runs, its scripts, its branch and pull request, and the git actions. It
//! floats beside the chat lane while the canvas has room and otherwise opens as a popover under
//! the header's button.

pub mod commit;
pub mod default_branch;
mod feeds;
pub mod gauges;
pub mod git;
pub mod git_logic;
pub mod items;
pub mod limits;
mod lineage;
pub mod publish;
pub mod pull_requests;
mod repositories;
pub mod rows;
pub mod script_editor;
pub mod scripts;
mod tasks;

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Bounds, Context, Entity, EventEmitter, FocusHandle, InteractiveElement,
    IntoElement, KeyDownEvent, MouseButton, ParentElement, Pixels, Point, Render, ScrollHandle,
    StatefulInteractiveElement, Styled, Task, Window, canvas, div, px,
};
use serde_json::{Value, json};
use t3_client::t3_protocol::common::ThreadId;

use crate::branch_toolbar::BranchToolbar;
use crate::device_float::CardSpan;
use crate::i18n::t;
use crate::menu;
use crate::pr_detail::PrRef;
use crate::prefs::{dp, scaled};
use crate::session::{Page, Selection, Session};
use crate::settings::store::ClientSettings;
use crate::subagents::Intent;
use crate::theme::{Theme, radius_2xl};
use crate::ui::{Tipped, icon, popup, theme};

use git::Runner;
use items::Block;

/// `--thread-details-panel-width`.
pub const WIDTH: f32 = 280.;
/// `THREAD_DETAILS_CARD_GAP`.
const GAP: f32 = 12.;
/// `DETAILS_CARD_CLEARANCE`, between the chat lane and the card.
pub const CLEARANCE: f32 = 32.;
const LANE_PADDING: f32 = 48.;
const MIN_CHAT: f32 = 640.;
/// Threads whose card was closed while it had room beside the chat (`inlineOpen: false`).
const STATE_KEY: &str = "threadDetailsClosed";

/// Where the card sits, or would sit, beside the chat, and whether it shows there.
pub struct Placed(pub Option<(CardSpan, bool)>);

/// What a row opens elsewhere in the workspace.
pub enum Request {
    /// In this folder.
    Commit(String),
    DefaultBranch(git::Pending),
    Publish(String),
    /// The Changes row.
    Diff,
    /// A script to edit, or `None` for a new one.
    Script(Option<Value>),
    RunScript(Value),
    Merge(pull_requests::Merge),
    OpenPr(PrRef),
    Issue(Value),
    /// A related thread, in its place or beside the open one.
    OpenThread(ThreadId, Intent),
    /// The panel's list of subagents.
    Subagents,
    /// The scheduled tasks page, with this task's editor open.
    Automations(Option<Value>),
    Usage,
    /// "Set up" of an agent's limits, which need its sign-in read.
    UsageAccess(crate::usage::access::Prompt),
}

impl EventEmitter<Placed> for ThreadDetails {}
impl EventEmitter<Request> for ThreadDetails {}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Menu {
    /// "Show in thread details", where the card was right-clicked.
    Items(Point<Pixels>),
    /// "Copy full path", where the run context row was right-clicked.
    Path(Point<Pixels>),
    Context,
    Editors,
    Scripts,
    Git,
    /// The git menu of the unfolded repository.
    RepositoryGit,
    /// "Other repositories...".
    Repositories,
    /// The checks of the pull request row at this index.
    Checks(usize),
    Lineage,
}

/// `resolveThreadDetailsCardDensity`: rows leave when the card would not fit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Density {
    Full,
    Compact,
    Essential,
}

pub struct ThreadDetails {
    session: Entity<Session>,
    toolbar: Entity<BranchToolbar>,
    /// Open popovers, by thread; closed for a thread first shown.
    popovers: HashSet<Selection>,
    /// The canvas under the top bar.
    container: Rc<Cell<Bounds<Pixels>>>,
    /// A device floating over the canvas: its left edge, right edge and top.
    obstacle: Option<(f32, f32, f32)>,
    /// The room the find bar takes above the card.
    above: f32,
    placed: Option<(CardSpan, bool)>,
    menu: Option<Menu>,
    submenus: menu::Submenus,
    menu_focus: FocusHandle,
    /// The pointer is over a menu's trigger, so its click (not the outside press) closes it.
    over_trigger: bool,
    scroll: ScrollHandle,
    /// The content's height at each density, for the items it was measured with.
    heights: Rc<Cell<[f32; 2]>>,
    measured_for: String,
    /// The pointer is over the header's button.
    pub over_toggle: Rc<Cell<bool>>,
    runner: Runner,
    repositories: repositories::Repositories,
    /// `review.diffPreview` of the branch, which the Changes row counts, and what it was read for.
    preview: Option<(String, Value)>,
    preview_for: String,
    /// `t3.json`'s scripts by folder, read when a script menu opens.
    file_scripts: HashMap<String, Vec<Value>>,
    pulls: pull_requests::Pulls,
    /// Threads whose extra pull requests or issues are unfolded.
    expanded: HashSet<(Selection, &'static str)>,
    /// The block being dragged by its grip.
    dragging: Option<Block>,
    shown_for: Option<Selection>,
    facts: u64,
    load: Option<gauges::Load>,
    usage_tick: Option<Task<()>>,
    relations: Option<lineage::Relations>,
    servers: Option<feeds::Feed>,
    servers_shown: usize,
    automations: Option<feeds::Feed>,
    automations_scroll: ScrollHandle,
    /// The row whose change the server has not answered yet.
    busy_row: Option<(String, Task<()>)>,
    tasks_expanded: bool,
    tasks_scroll: ScrollHandle,
}

impl menu::HasSubmenus for ThreadDetails {
    fn submenus(&mut self) -> &mut menu::Submenus {
        &mut self.submenus
    }
}

impl ThreadDetails {
    pub fn new(
        session: Entity<Session>,
        toolbar: Entity<BranchToolbar>,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&session, |this, _, cx| this.sync(cx)).detach();
        cx.observe_global::<ClientSettings>(|_, cx| cx.notify())
            .detach();
        let thread = session.read(cx).thread.clone();
        // Streamed text notifies the thread on every token; only its facts matter here.
        cx.observe(&thread, |this, thread, cx| {
            let facts = thread.read(cx).facts;
            if std::mem::replace(&mut this.facts, facts) != facts {
                cx.notify();
            }
        })
        .detach();
        cx.observe(&toolbar, |this, _, cx| {
            this.load_preview(cx);
            this.load_pulls(false, cx);
            cx.notify();
        })
        .detach();
        Self {
            session,
            toolbar,
            popovers: HashSet::new(),
            container: Rc::new(Cell::new(Bounds::default())),
            obstacle: None,
            above: 0.,
            placed: None,
            menu: None,
            submenus: menu::Submenus::default(),
            menu_focus: cx.focus_handle(),
            over_trigger: false,
            scroll: ScrollHandle::new(),
            heights: Rc::new(Cell::new([0.; 2])),
            measured_for: String::new(),
            over_toggle: Rc::default(),
            runner: Runner::default(),
            repositories: repositories::Repositories::default(),
            preview: None,
            preview_for: String::new(),
            file_scripts: HashMap::new(),
            pulls: pull_requests::Pulls::default(),
            expanded: HashSet::new(),
            dragging: None,
            shown_for: None,
            facts: 0,
            load: None,
            usage_tick: None,
            relations: None,
            servers: None,
            servers_shown: 0,
            automations: None,
            automations_scroll: ScrollHandle::new(),
            busy_row: None,
            tasks_expanded: false,
            tasks_scroll: ScrollHandle::new(),
        }
    }

    fn selection(&self, cx: &App) -> Option<Selection> {
        let session = self.session.read(cx);
        (session.page == Page::Chat && session.selection != Selection::None)
            .then(|| session.selection.clone())
    }

    /// Follows the open thread; another one closes the menus and drops the git row's result.
    fn sync(&mut self, cx: &mut Context<Self>) {
        let selection = self.selection(cx);
        if self.shown_for != selection {
            self.shown_for = selection;
            self.menu = None;
            self.scroll.set_offset(Point::default());
            self.runner.clear_result();
            self.preview = None;
            self.preview_for.clear();
            self.servers_shown = 0;
            self.repositories.fold();
            self.tasks_expanded = false;
            self.automations_scroll.set_offset(Point::default());
            self.tasks_scroll.set_offset(Point::default());
            self.load_preview(cx);
            self.load_pulls(false, cx);
        }
        self.place(cx);
        cx.notify();
    }

    /// The canvas has room for the card next to the narrowest chat.
    fn beside_chat(&self) -> bool {
        let width = f32::from(self.container.get().size.width);
        width - GAP - CLEARANCE >= scaled(WIDTH + LANE_PADDING + MIN_CHAT)
    }

    /// `resolveThreadDetailsCardLayout`: the card's height beside the chat, if it fits there.
    fn inline_height(&self) -> Option<f32> {
        if !self.beside_chat() {
            return None;
        }
        let size = self.container.get().size;
        let (width, height) = (f32::from(size.width), f32::from(size.height));
        let (card, gap) = (scaled(WIDTH), GAP);
        let left = width - card - gap;
        let bottom = match self.obstacle {
            Some((start, end, top)) if end > left - gap && start < left + card + gap => {
                height.min(top)
            }
            _ => height,
        };
        let room = bottom - gap * 2. - self.above;
        (room >= 160.).then_some(room)
    }

    fn inline_closed(selection: &Selection, cx: &mut App) -> bool {
        let closed = crate::settings::store::client_value(STATE_KEY, cx);
        closed
            .as_array()
            .is_some_and(|ids| ids.iter().any(|id| *id == state_id(selection)))
    }

    pub fn is_open(&self, cx: &mut App) -> bool {
        let Some(selection) = self.selection(cx) else {
            return false;
        };
        if self.inline_height().is_some() {
            !Self::inline_closed(&selection, cx)
        } else {
            self.popovers.contains(&selection)
        }
    }

    fn set_open(&mut self, open: bool, cx: &mut Context<Self>) {
        let Some(selection) = self.selection(cx) else {
            return;
        };
        self.menu = None;
        if self.inline_height().is_some() {
            let id = state_id(&selection);
            let mut closed = crate::settings::store::client_value(STATE_KEY, cx)
                .as_array()
                .cloned()
                .unwrap_or_default();
            closed.retain(|other| *other != id);
            if !open {
                closed.push(id);
            }
            crate::settings::store::set_client(vec![(STATE_KEY.into(), json!(closed))], cx);
        } else if open {
            self.popovers.insert(selection);
        } else {
            self.popovers.remove(&selection);
        }
        self.place(cx);
        cx.notify();
    }

    pub fn toggle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let open = !self.is_open(cx);
        self.set_open(open, cx);
        if open {
            self.menu_focus.focus(window, cx);
        }
    }

    /// Tells the canvas how much room the card leaves the chat.
    fn place(&mut self, cx: &mut Context<Self>) {
        // A popover that turns out to fit beside the chat moves there.
        if self.inline_height().is_some()
            && let Some(selection) = self.selection(cx)
            && self.popovers.remove(&selection)
            && Self::inline_closed(&selection, cx)
        {
            self.set_open(true, cx);
            return;
        }
        let size = self.container.get().size;
        let (card, gap) = (scaled(WIDTH), GAP);
        let left = f32::from(size.width) - card - gap;
        let span = CardSpan {
            left,
            right: left + card,
            bottom: gap
                + self.above
                + self.heights.get()[0].min(f32::from(size.height) - gap * 2. - self.above),
        };
        let placed = (self.beside_chat() && self.selection(cx).is_some())
            .then(|| (span, self.inline_height().is_some() && self.is_open(cx)));
        if self.placed != placed {
            self.placed = placed;
            cx.emit(Placed(placed));
        }
    }

    pub fn set_above(&mut self, above: f32, cx: &mut Context<Self>) {
        if self.above != above {
            self.above = above;
            self.place(cx);
            cx.notify();
        }
    }

    pub fn set_obstacle(&mut self, obstacle: Option<(f32, f32, f32)>, cx: &mut Context<Self>) {
        if self.obstacle != obstacle {
            self.obstacle = obstacle;
            self.place(cx);
            cx.notify();
        }
    }

    fn close_menu(&mut self, cx: &mut Context<Self>) {
        let toolbar = self.toolbar.clone();
        toolbar.update(cx, BranchToolbar::close_popups);
        self.submenus.close();
        if self.menu.take().is_some() {
            cx.notify();
        }
    }

    fn toggle_menu(&mut self, menu: Menu, window: &mut Window, cx: &mut Context<Self>) {
        let open = self.menu != Some(menu);
        self.close_menu(cx);
        if open {
            self.menu = Some(menu);
            self.menu_focus.focus(window, cx);
            match menu {
                Menu::Git => self.git_menu_opened(self.git_folder(cx), cx),
                Menu::RepositoryGit => self.git_menu_opened(self.repositories.unfolded(), cx),
                Menu::Repositories => self.load_folders(cx),
                Menu::Scripts => self.load_file_scripts(cx),
                _ => {}
            }
        }
        cx.notify();
    }

    fn on_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        if event.keystroke.key != "escape" {
            return;
        }
        if self.menu.is_some() {
            self.close_menu(cx);
        } else if self.inline_height().is_none() {
            self.set_open(false, cx);
        } else {
            return;
        }
        cx.stop_propagation();
    }

    fn density(&self, room: f32) -> Density {
        let [full, compact] = self.heights.get();
        if full <= room {
            Density::Full
        } else if compact <= room {
            Density::Compact
        } else {
            Density::Essential
        }
    }

    /// The menu popup under a row, as wide as it.
    fn row_menu(
        &self,
        body: impl IntoElement,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        gpui_kit::deferred(
            div().absolute().top(dp(36.)).left_0().right_0().child(
                menu::surface(theme)
                    .id("details-menu")
                    .when(self.menu != Some(Menu::Repositories), Styled::w_full)
                    .when(self.menu == Some(Menu::Repositories), |menu| {
                        menu.absolute().max_w_full()
                    })
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                        if !this.over_trigger && !this.submenus.pointer_inside() {
                            this.close_menu(cx);
                        }
                    }))
                    .on_escape(cx.listener(|this, (), _, cx| this.close_menu(cx)))
                    .child(body),
            ),
        )
        .with_priority(2)
        .into_any_element()
    }

    fn card(
        &mut self,
        room: f32,
        inline: bool,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.follow_task_folder(cx);
        let visible = items::visibility(cx);
        let order = items::order(cx);
        let key = format!("{visible:?}{order:?}{:?}", self.shown_for);
        if self.measured_for != key {
            self.measured_for = key;
            self.heights.set([0.; 2]);
        }
        let density = self.density(room);
        let mut content = div().flex().flex_col().w_full();
        let mut group = None;
        let mut any = false;
        let mut section: Option<gpui_kit::Div> = None;
        let mut sections = Vec::new();
        for block in order {
            let Some(rows) = self.block(block, density, &visible, theme, window, cx) else {
                continue;
            };
            // Neighbours of one group share a section; a divider separates sections.
            if group != Some(block.group()) || block.group().is_none() || section.is_none() {
                sections.extend(section.take());
                let first = !any;
                section = Some(div().flex().flex_col().px_2().pt_2().pb(dp(10.)).when(
                    !first,
                    |section| {
                        section
                            .border_t_1()
                            .border_color(theme.border.opacity(0.65))
                    },
                ));
                group = Some(block.group());
            }
            any = true;
            let movable = self.movable(block, rows, theme, cx);
            section = section.map(|section| section.child(movable));
        }
        sections.extend(section);
        content = content.children(sections);
        if !any {
            content = content.child(
                div().p_2().child(
                    rows::row("details-choose", theme)
                        .child(icon("sliders-horizontal", dp(16.), theme.muted_foreground))
                        .child(rows::label(t("Choose what to show")))
                        .on_click(
                            cx.listener(|this, event: &gpui_kit::ClickEvent, window, cx| {
                                this.toggle_menu(Menu::Items(event.position()), window, cx);
                            }),
                        ),
                ),
            );
        }
        let heights = self.heights.clone();
        let this = cx.entity().downgrade();
        let measured = content.relative().child(
            canvas(
                move |bounds, window, cx| {
                    let index = match density {
                        Density::Full => 0,
                        Density::Compact => 1,
                        Density::Essential => return,
                    };
                    let mut all = heights.get();
                    let height = f32::from(bounds.size.height) + 2.;
                    if (all[index] - height).abs() >= 0.5 {
                        all[index] = height;
                        heights.set(all);
                        let this = this.clone();
                        window.defer(cx, move |_, cx| {
                            let _ = this.update(cx, |this, cx| {
                                this.place(cx);
                                cx.notify();
                            });
                        });
                    }
                },
                |_, (), _, _| {},
            )
            .absolute()
            .size_full(),
        );
        popup(theme)
            .shadow(Vec::new())
            .id("thread-details")
            .track_focus(&self.menu_focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| this.on_key(event, cx)))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, event: &gpui_kit::MouseDownEvent, window, cx| {
                    this.menu = None;
                    this.toggle_menu(Menu::Items(event.position), window, cx);
                }),
            )
            .when(!inline, |card| {
                card.on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    let menu_open = this.menu.is_some() || this.toolbar.read(cx).picker_open;
                    if !menu_open && !this.over_header() {
                        this.set_open(false, cx);
                    }
                }))
            })
            .occlude()
            .w(dp(WIDTH))
            .max_h(px(room))
            .rounded(radius_2xl())
            .flex()
            .flex_col()
            .group("thread-details")
            .child(
                div()
                    .id("thread-details-scroll")
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .child(measured),
            )
            .child(crate::ui::scrollbar(&self.scroll, "thread-details", theme))
            .into_any_element()
    }

    /// The header's button toggles the card itself.
    fn over_header(&self) -> bool {
        self.over_toggle.get()
    }

    fn block(
        &mut self,
        block: Block,
        density: Density,
        visible: &items::Visibility,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let full = density == Density::Full;
        if !self.shows(block, density, visible, cx) {
            return None;
        }
        match block {
            Block::Environment => {
                (full && visible.has("environment")).then(|| self.run_context(theme, cx))
            }
            Block::OpenIn => (density != Density::Essential && visible.has("openIn"))
                .then(|| self.open_in(theme, cx)),
            Block::Scripts => visible
                .has("scripts")
                .then(|| self.scripts(theme, cx))
                .flatten(),
            Block::Branch => visible
                .has("branch")
                .then(|| self.branch(theme, window, cx))
                .flatten(),
            Block::Git => self.git(
                full,
                visible.has("gitActions"),
                visible.has("changes"),
                theme,
                cx,
            ),
            Block::Repositories => self.repository_rows(visible.has("gitActions"), theme, cx),
            Block::Servers => self.servers(theme, cx),
            Block::Automations => self.automations(theme, cx),
            Block::Relationships => self.relationships(visible, theme, cx),
            Block::Tasks => self.tasks(!full, theme, cx),
            Block::Usage => self.usage(theme, window, cx),
            Block::Context => self.context(theme, window, cx),
            Block::MachineLoad => self.machine_load(theme, window, cx),
        }
    }

    /// Whether a block below the git rows has a place now; one without it stops reading its data.
    fn shows(
        &mut self,
        block: Block,
        density: Density,
        visible: &items::Visibility,
        cx: &App,
    ) -> bool {
        let full = density == Density::Full;
        let session = self.session.read(cx);
        let thread = matches!(session.selection, Selection::Thread(_));
        match block {
            Block::Repositories => {
                let shown = density != Density::Essential && visible.has("repositories");
                if !shown {
                    self.repositories.unfollow();
                }
                shown
            }
            Block::Servers => {
                let shown = full && thread && visible.has("servers");
                if !shown {
                    self.servers = None;
                }
                shown
            }
            Block::Automations => {
                let shown = full && thread && visible.has("automations");
                if !shown {
                    self.automations = None;
                }
                shown
            }
            Block::Relationships => {
                let shown = full && thread && (visible.has("lineage") || visible.has("sideChats"));
                if !shown {
                    self.relations = None;
                }
                shown
            }
            Block::Tasks => visible.has("tasks"),
            Block::Usage => visible.has("usage"),
            Block::Context => visible.has("context"),
            Block::MachineLoad => {
                let shown = visible.has("machineLoad");
                if !shown {
                    self.load = None;
                }
                shown
            }
            _ => true,
        }
    }

    /// `RunContextSelector` in the panel: the machine, with the workspace at the end.
    fn run_context(&mut self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let session = self.session.read(cx);
        let balance = session.balance_label(cx);
        let offers_balance = session.offers_balance(cx);
        let label = balance.unwrap_or(session.environment_label()).to_owned();
        let machine = if balance.is_some() {
            "scale"
        } else {
            session.icon()
        };
        let path = session.workspace_folder();
        let toolbar = self.toolbar.read(cx);
        let draft = matches!(session.selection, Selection::Draft { .. });
        let machines = toolbar.machines(cx);
        let offers_workspaces = draft && toolbar.offers_workspaces(cx);
        let adds = toolbar.addable(cx);
        let locked = !offers_workspaces && machines.len() < 2 && adds.is_none();
        let (workspace, workspace_label) = toolbar.workspace();
        // A started thread keeps the mark of the worktree made for it (`resolveEffectiveEnvMode`).
        let workspace = match workspace {
            "folder-git" | "folder-git-2" if !toolbar.offers_workspaces(cx) => "folder",
            "folder-git" if !draft => "folder-git-2",
            other => other,
        };
        let fresh = toolbar.is_new_worktree();
        let hint = (path.clone().filter(|_| !fresh)).unwrap_or_else(|| workspace_label.to_string());
        let ink = theme.muted_foreground;
        let content = |row: gpui_kit::Stateful<gpui_kit::Div>| {
            row.child(if balance.is_some() {
                icon(machine, dp(16.), ink)
            } else {
                icon(machine, dp(18.), ink).mx(px(-1.)) // `-mx-px size-4.5`
            })
            .child(rows::label(label.clone()))
            .child(
                div()
                    .id("details-workspace")
                    .flex_none()
                    .child(icon(workspace, dp(16.), ink))
                    .tip(hint.clone()),
            )
        };
        let own_menu = div().relative().when(path.is_some() && !fresh, |row| {
            row.on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, event: &gpui_kit::MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.menu = None;
                    this.toggle_menu(Menu::Path(event.position), window, cx);
                }),
            )
        });
        if locked {
            // `text-foreground/80 dark:text-muted-foreground`.
            let row = content(rows::plain("details-context", theme))
                .when(theme.is_dark(), |row| row.text_color(ink));
            return own_menu.child(row).into_any_element();
        }
        let open = self.menu == Some(Menu::Context);
        let here = session.key;
        let machines: Vec<_> = (machines.into_iter())
            .map(|choice| {
                let machine = session.machine(choice.0);
                let saved = &machine.saved;
                (choice, machine.icon(), saved.label.clone(), saved.pinned)
            })
            .collect();
        let trigger = self.select_row("details-context", Menu::Context, open, theme, cx, content);
        own_menu
            .child(trigger)
            .when(open, |anchor| {
                // `gap-1.5` around a `size-3` glyph; only radio rows pull it out (`-mx-0.5`).
                let content = |glyph: &'static str, pull: f32, label: gpui_kit::SharedString| {
                    let glyph = icon(glyph, dp(12.), theme.foreground).mx(px(-pull));
                    let label = div().flex_1().min_w_0().child(menu::Name(label));
                    let row = div().flex().flex_1().min_w_0().items_center();
                    row.gap(dp(6.)).child(glyph).child(label)
                };
                let leave_submenu = |this: &mut Self, hovered: &bool, cx: &mut Context<Self>| {
                    if *hovered && this.submenus.open.is_some() {
                        this.submenus.close();
                        cx.notify();
                    }
                };
                let option = |index: usize,
                              glyph: &'static str,
                              label: &'static str,
                              cx: &mut Context<Self>| {
                    menu::radio_row(
                        ("details-workspace-option", index),
                        content(glyph, 2., label.into()),
                        fresh == (index == 1),
                        theme,
                    )
                    .on_hover(cx.listener(move |this, hovered, _, cx| {
                        leave_submenu(this, hovered, cx);
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.close_menu(cx);
                        this.toolbar
                            .update(cx, |toolbar, cx| toolbar.set_new_worktree(index == 1, cx));
                    }))
                };
                let picks = machines.len() > 1 || adds.is_some();
                let run_on = picks.then(|| {
                    let mut rows = Vec::new();
                    let mut above = false;
                    if offers_balance {
                        let label = balance.unwrap_or_else(|| t("Auto balance"));
                        let label = content("scale", 2., label.into());
                        let row = menu::radio_row("details-auto", label, balance.is_some(), theme)
                            .on_hover(cx.listener(move |this, hovered, _, cx| {
                                leave_submenu(this, hovered, cx);
                            }))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.close_menu(cx);
                                this.session.update(cx, Session::balance_draft);
                            }));
                        rows.push(row.into_any_element());
                    }
                    for (choice, glyph, label, pinned) in machines {
                        if above && !pinned {
                            rows.push(menu::separator(theme).into_any_element());
                        }
                        above = pinned;
                        let key = choice.0;
                        let group = gpui_kit::SharedString::from(format!("details-run-on-{key}"));
                        let pin = crate::ui::pin_button(
                            ("details-pin", key),
                            group.clone(),
                            &label,
                            pinned,
                            false,
                            theme,
                            cx,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.toolbar
                                .update(cx, |toolbar, cx| toolbar.toggle_machine_pin(key, cx));
                        }));
                        let label = content(glyph, 2., label.into()).child(pin);
                        let row = menu::radio_row(
                            group.clone(),
                            label,
                            key == here && balance.is_none(),
                            theme,
                        )
                        .group(group)
                        .on_hover(cx.listener(move |this, hovered, _, cx| {
                            leave_submenu(this, hovered, cx);
                        }))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.close_menu(cx);
                            let choice = choice.clone();
                            this.toolbar
                                .update(cx, |toolbar, cx| toolbar.run_on(choice, cx));
                        }));
                        rows.push(row.into_any_element());
                    }
                    let add = adds.map(|(project, targets)| {
                        const KEY: &str = "add-to-machine";
                        let faint = if self.submenus.is_open(KEY) { 1. } else { 0.55 };
                        let label =
                            content("plus", 0., t("Add to another machine").into()).opacity(faint);
                        let rows = |cx: &mut Context<Self>| {
                            let targets = targets.into_iter().map(|target| {
                                let machine = self.session.read(cx).machine(target);
                                let label = machine.saved.label.clone().into();
                                let label = content(machine.icon(), 0., label);
                                let project = project.clone();
                                menu::row(("details-add-to-machine", target), theme)
                                    .child(label)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.close_menu(cx);
                                        let request = crate::session::RequestAddToMachine {
                                            project: project.clone(),
                                            target: Some(target),
                                        };
                                        this.session.update(cx, |_, cx| cx.emit(request));
                                    }))
                                    .into_any_element()
                            });
                            targets.collect()
                        };
                        menu::sub(KEY, &self.submenus, None, label, None, theme, cx, rows)
                    });
                    div()
                        .child(menu::group_label(t("Run on"), theme))
                        .children(rows)
                        .children(add)
                });
                let workspaces = offers_workspaces.then(|| {
                    div()
                        .child(menu::group_label(t("Workspace"), theme))
                        .child(option(0, "folder", t("Current checkout"), cx))
                        .child(option(1, "folder-git-2", t("New worktree"), cx))
                });
                let both = run_on.is_some() && workspaces.is_some();
                let body = div()
                    .children(run_on)
                    .children(both.then(|| menu::separator(theme)))
                    .children(workspaces);
                anchor.child(self.row_menu(body, theme, cx))
            })
            .into_any_element()
    }

    /// `OpenInPicker displayMode="panel"`.
    fn open_in(&mut self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let folder = self.session.read(cx).workspace_folder();
        let session = self.session.clone();
        let choice = session.update(cx, |session, cx| session.editor_choice(cx));
        let label = choice.label();
        let open = self.menu == Some(Menu::Editors);
        let enabled = choice.can_open() && folder.is_some();
        let primary = rows::primary("details-open-in", theme)
            .child(crate::editors::mark(choice.preferred, dp(16.), theme))
            .child(rows::label(label.clone()))
            .when(!enabled, |row| row.opacity(0.64).cursor_default())
            .when(enabled && !open, |row| row.tip(label))
            .when(enabled, |row| {
                row.on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(folder) = folder.clone() {
                        this.session.update(cx, |session, cx| {
                            session.open_in_preferred(folder, false, cx);
                        });
                    }
                }))
            });
        let split = self.split(primary, Menu::Editors, t("Choose editor"), true, theme, cx);
        split
            .when(open, |anchor| {
                let body = crate::editors::rows(&choice, theme, cx, Self::close_menu);
                anchor.child(self.row_menu(body, theme, cx))
            })
            .into_any_element()
    }

    /// The branch selector, then the branch's pull request and the linked items.
    fn branch(
        &mut self,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let toolbar = self.toolbar.read(cx);
        let selector = (toolbar.offers_branches(cx) && self.folder_is_repo(cx)).then(|| {
            let open = toolbar.picker_open && toolbar.picker_in_card;
            (toolbar.trigger_label(), open)
        });
        let linked = self.linked_items(theme, cx);
        if selector.is_none() && linked.is_none() {
            return None;
        }
        let selector = selector.map(|(label, open)| {
            let glyph = icon("git-branch", dp(16.), theme.muted_foreground);
            let toolbar = self.toolbar.clone();
            div()
                .relative()
                .child(rows::select(
                    "details-branch",
                    open,
                    theme,
                    |row| {
                        row.child(glyph).child(
                            div()
                                .flex()
                                .flex_1()
                                .min_w_0()
                                .child(crate::ui::middle_truncate(label)),
                        )
                    },
                    cx.listener(|this, hovered: &bool, _, cx| {
                        let hovered = *hovered;
                        this.toolbar
                            .update(cx, |toolbar, _| toolbar.over_trigger = hovered);
                    }),
                    cx.listener(|this, _, window, cx| {
                        this.menu = None;
                        this.toolbar
                            .update(cx, |toolbar, cx| toolbar.toggle_picker(true, window, cx));
                        cx.notify();
                    }),
                ))
                .when(open, |anchor| {
                    let picker = toolbar.update(cx, |toolbar, cx| {
                        toolbar.picker(WIDTH - 18., theme, window, cx)
                    });
                    anchor.child(
                        gpui_kit::deferred(
                            div()
                                .absolute()
                                .top(dp(36.))
                                .left_0()
                                .occlude()
                                .child(picker),
                        )
                        .with_priority(2),
                    )
                })
        });
        Some(
            div()
                .flex()
                .flex_col()
                .children(selector)
                .children(linked)
                .into_any_element(),
        )
    }

    /// `ThreadDetailsControl part="select"` that opens one of the card's menus.
    fn select_row(
        &self,
        id: &'static str,
        menu: Menu,
        open: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
        content: impl FnOnce(gpui_kit::Stateful<gpui_kit::Div>) -> gpui_kit::Stateful<gpui_kit::Div>,
    ) -> AnyElement {
        rows::select(
            id,
            open,
            theme,
            content,
            cx.listener(|this, hovered: &bool, _, _| this.over_trigger = *hovered),
            cx.listener(move |this, _, window, cx| this.toggle_menu(menu, window, cx)),
        )
        .into_any_element()
    }

    /// A row whose primary half acts and whose chevron opens `menu`.
    fn split(
        &self,
        primary: gpui_kit::Stateful<gpui_kit::Div>,
        menu: Menu,
        hint: &'static str,
        enabled: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Div {
        let open = self.menu == Some(menu);
        rows::split(primary, open, theme).child(
            rows::secondary(("details-more", menu.index()), open, enabled, theme)
                .when(!open, |half| half.tip(hint))
                .when(enabled, |half| {
                    half.on_hover(
                        cx.listener(|this, hovered: &bool, _, _| this.over_trigger = *hovered),
                    )
                    .on_click(
                        cx.listener(move |this, _, window, cx| this.toggle_menu(menu, window, cx)),
                    )
                }),
        )
    }
}

impl Menu {
    fn index(self) -> usize {
        match self {
            Self::Items(_) | Self::Path(_) => 0,
            Self::Context => 1,
            Self::Editors => 2,
            Self::Scripts => 3,
            Self::Git => 4,
            Self::Lineage => 5,
            Self::RepositoryGit => 6,
            Self::Repositories => 7,
            Self::Checks(index) => 8 + index,
        }
    }
}

fn state_id(selection: &Selection) -> Value {
    match selection {
        Selection::Thread(id) | Selection::Draft { id, .. } => json!(id),
        Selection::None => Value::Null,
    }
}

impl Render for ThreadDetails {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let container = self.container.clone();
        let this = cx.entity().downgrade();
        let measure = canvas(
            move |bounds, window, cx| {
                if container.replace(bounds) != bounds {
                    let this = this.clone();
                    window.defer(cx, move |_, cx| {
                        let _ = this.update(cx, |this, cx| {
                            this.place(cx);
                            cx.notify();
                        });
                    });
                }
            },
            |_, (), _, _| {},
        )
        .absolute()
        .size_full();
        let root = div().relative().size_full().child(measure);
        if !self.is_open(cx) {
            // A closed card follows nothing.
            self.load = None;
            self.relations = None;
            self.servers = None;
            self.automations = None;
            self.repositories.unfollow();
            return root;
        }
        let inline = self.inline_height();
        let height = f32::from(self.container.get().size.height);
        // `max-h-[calc(100dvh-6.5rem)]` for the popover, whose canvas starts under the top bar.
        let room = inline.unwrap_or((height - 52.).max(160.));
        let card = self.card(room, inline.is_some(), &theme, window, cx);
        let menu = match self.menu {
            Some(Menu::Items(at)) => Some(self.items_menu(at, &theme, cx)),
            Some(Menu::Path(at)) => Some(self.path_menu(at, &theme, cx)),
            _ => None,
        };
        let (top, right) = if inline.is_some() {
            (px(GAP + self.above), px(GAP))
        } else {
            (dp(8.), dp(GAP))
        };
        root.child(div().absolute().top(top).right(right).child(card))
            .children(menu)
    }
}
