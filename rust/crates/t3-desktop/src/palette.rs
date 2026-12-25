//! The command palette (`CommandPalette.tsx` on `ui/command.tsx` and `CommandPaletteContent.tsx`):
//! a search field, grouped results and a key-hint footer in a glass dialog. It lists the commands
//! this client can run, recent threads, and with a query also threads, projects and submenu
//! options.

mod finder;
mod messages;
pub(crate) mod search;

use std::collections::HashMap;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Animation, AnimationExt as _, AnyElement, App, AppContext as _, BoxShadow, ClipboardItem,
    Context, Entity, EventEmitter, FontWeight, HighlightStyle, Hsla, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, StyledText, Subscription, Task, Window, div, point, px,
    relative,
};
use serde_json::Value;
use t3_client::ConnectionStatus;
use t3_client::t3_protocol::common::{ProjectId, ThreadId};
use t3_client::t3_protocol::shell::{ServerKey, ThreadShell, ThreadStatus};

use crate::add_project::{self, Entry};
use crate::copy_reference::CopyTarget;
use crate::i18n::t;
use crate::prefs::dp;
use crate::project_icon::project_icon;
use crate::right_panel::Surface;
use crate::session::machine::Machine;
use crate::session::{Folder, OpenProjectSettings, OpenUsage, Page, Selection, Session};
use crate::settings::ThemeCard;
use crate::theme::{Appearance, AppearanceMode, Theme, radius, radius_2xl};
use crate::thread_menu::{self, ThreadAct};
use crate::ui::{Tipped as _, icon, provider_icon, theme};
pub use messages::{FindAt, Host as MessageHost, Messages, look as look_in_messages};
use search::Query;

/// `RECENT_THREAD_LIMIT`.
const RECENT_THREAD_LIMIT: usize = 12;
/// `PALETTE_THREAD_LIMIT`.
const THREAD_LIMIT: usize = 20;
/// `PALETTE_SECONDARY_LIMIT`.
const SECONDARY_LIMIT: usize = 3;
/// `max-h-105`.
const DIALOG_MAX_HEIGHT: f32 = 420.;
/// Where a machine is, as the palette says it (`projectEnvironmentLocationById`): this computer
/// has no icon.
fn location(session: &Session, server: ServerKey) -> (Option<&'static str>, String) {
    if server == session.primary().key {
        return (
            None,
            crate::i18n::meaning(0x2808_4be4_401e_b99b, "Local").into(),
        );
    }
    let machine = session.machine(server);
    (Some(machine.icon()), machine.saved.label.clone())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Root,
    NewThreadIn,
    Theme,
    Appearance,
    /// The open thread's Snooze, Auto-settle behavior, Copy and group submenus.
    Snooze,
    AutoSettle,
    Copy,
    Group,
    /// Which machine a project is added on, asked when there are several.
    AddMachine,
    /// Add project: its sources, the new-project name, and folder browsing.
    AddProject,
    NewProject,
    /// The repository to clone, then where to (`AddProjectCloneFlow`), as a `Browse` view.
    Repository,
    Browse,
    /// The folder a thread goes to (`change-workspace-folder`).
    Folder,
    /// The open project's files, and what they contain (`finder.rs`).
    Files,
    Contents,
}

/// Where a cloned project comes from.
struct Source {
    /// A host's kind, or "url".
    kind: String,
    label: String,
}

/// The thread whose folder is picked (`WorkspaceFolderPickerTarget`).
struct FolderFor {
    thread: ThreadId,
    kind: Folder,
    error: Option<String>,
}

/// `AddProjectCloneFlow`'s confirm step: the repository found.
struct Found {
    title: String,
    address: String,
    remote: String,
    /// The clone's own folder, kept at the end of the destination while folders are browsed.
    folder: String,
}

/// The access page with its dialog for other apps open.
pub const USE_IN_ANOTHER_APP: &str = "/settings/access?use-in-another-app";

#[derive(Clone)]
enum Act {
    Find,
    NewThread(ProjectId),
    Open(View),
    CopyReference,
    Thread(ThreadId),
    /// A thread whose message matches: find opens on the word.
    Message(ThreadId, FindAt),
    Project(ProjectId),
    Appearance(AppearanceMode),
    /// A theme, by its place in `Palette::themes`.
    Theme(usize),
    ToggleThemeEditor,
    CopyPromptLink(String),
    /// Opens settings on a page path.
    Settings(&'static str),
    Setting(&'static crate::settings::SearchItem),
    Page(Page),
    Usage,
    ProjectSettings(ProjectId),
    /// An action on the open thread (`useCommandPaletteThreadActions`).
    OnThread(ThreadId, ThreadAct),
    /// Adds a project, once its machine is known.
    AddProject,
    /// The machine a project is added on.
    On(ServerKey),
    /// Local folder: browse from `addProjectBaseDirectory`.
    BrowseLocal,
    BrowseUp,
    BrowseInto(String),
    /// Clones from a source of `Palette::sources`.
    CloneFrom(usize),
    /// "Add existing project" from the new-project view.
    ExistingProject,
    /// `startScratchThread`: a new thread in "No project".
    NewScratch,
    Triage,
    LinkPullRequest(ThreadId),
    /// Opens a tab of the right panel.
    Panel(Surface),
    /// Opens a file of the project in the right panel.
    OpenFile(String),
}

#[derive(Clone)]
enum ItemIcon {
    Lucide(&'static str),
    /// A source control host's mark.
    Host(String),
    File(String),
    /// An image of the project, by its key and path.
    Picture(String, String),
    Project(ProjectId),
    /// Submenu options draw no icon.
    None,
}

#[derive(Clone)]
enum Detail {
    None,
    /// `ThreadCommandSubtitle`, inline after the title.
    Thread {
        project: Option<ProjectId>,
        project_title: Option<String>,
        server: ServerKey,
        branch: Option<String>,
        worktree: bool,
        provider: String,
        current: bool,
        /// The search names one of its pull requests, so its number shows.
        names_pr: bool,
        /// Why a search lists it when its title does not show it.
        hint: Option<search::Hint>,
    },
    /// `ProjectLocationDescription`, below the title.
    Location {
        current: bool,
        server: ServerKey,
        root: String,
    },
    /// The machines of a project on several, below the title.
    Machines(String),
    /// `Current` at the row's end (the appearance in use).
    Current,
    /// A theme and whether it is in use: `Current` and its colours at the row's end.
    Theme {
        at: usize,
        current: bool,
    },
    /// A muted description after the title (`item.description` shown inline), or below it
    /// on a disabled row.
    Inline(String),
    /// A host that is not set up: what it would do, and what is missing.
    Setup {
        about: String,
        hint: String,
    },
    /// A checked option (`titleTrailingContent`: a check at the row's end).
    Checked,
    /// A file's path after its name, with the letters `searched` for in each.
    File {
        name: Vec<std::ops::Range<usize>>,
        path: String,
        marks: Vec<std::ops::Range<usize>>,
        searched: bool,
    },
}

/// A row that can be pinned: a machine, or a project on each of its machines.
#[derive(Clone)]
struct Pin {
    pinned: bool,
    target: Pinned,
}

#[derive(Clone)]
enum Pinned {
    Machine(ServerKey),
    Project(Vec<(ServerKey, ProjectId)>),
}

#[derive(Clone)]
struct Item {
    key: String,
    icon: ItemIcon,
    title: SharedString,
    /// The byte range drawn `font-semibold` ("New thread in **demo**").
    bold: Option<std::ops::Range<usize>>,
    terms: Vec<String>,
    detail: Detail,
    timestamp: Option<String>,
    /// The web's label spec (`mod+shift+n`), from the server's keybindings when it sent them.
    shortcut: Option<String>,
    submenu: bool,
    /// Listed last in its group (the open thread).
    secondary: bool,
    /// Shown at 64% and skipped by the highlight (`DisabledCommandPaletteResultRow`).
    disabled: bool,
    pin: Option<Pin>,
    /// The search names it in full.
    whole_name: bool,
    act: Act,
}

struct Group {
    label: &'static str,
    items: Vec<Item>,
}

pub enum PaletteEvent {
    /// Close the palette; `focus_composer` when the action opened a thread or draft.
    Close {
        focus_composer: bool,
    },
    /// Close, then find these words in the thread just opened.
    FindInThread(FindAt),
    /// Close, then open settings on this path.
    OpenSettings(&'static str),
    /// Close, then open this tab of the right panel.
    OpenPanel(Surface),
    /// Close, then open a file in the right panel, at a line when one was picked.
    OpenFile {
        path: String,
        line: Option<usize>,
    },
    ToggleThemeEditor,
    LinkPullRequest(ThreadId),
    /// Close, then make this file the icon of the project the settings are about.
    PickIcon(String),
    /// The same with a file from anywhere on this computer.
    BrowseIcon,
    /// Pick a folder in the system's own dialog.
    BrowseFolder,
}

/// The folder listing for the typed directory (`filesystem.browse`).
#[derive(Default)]
struct BrowseState {
    /// The directory query listed, its absolute path, and its folders.
    listing: Option<(String, String, Vec<Entry>)>,
    pending: Option<String>,
    error: Option<String>,
    _task: Option<Task<()>>,
}

pub struct Palette {
    session: Entity<Session>,
    input: Entity<InputState>,
    view: View,
    /// The views under this one and their queries, given back on Back.
    stack: Vec<(View, String)>,
    browse: BrowseState,
    finder: finder::Finder,
    /// Set while the palette only picks a project's icon.
    icon_target: Option<finder::Target>,
    /// The machine picked for a project to add.
    on: Option<ServerKey>,
    /// What Copy thread copies, as the workspace was when the palette opened.
    copy: Option<CopyTarget>,
    /// The composer's text as a link, when the palette opened.
    /// The composer's prompt as a link: alone, and with its repository and model.
    prompt_links: (Option<String>, Option<String>),
    themes: Vec<ThemeCard>,
    /// The theme of the appearance shown.
    theme_in_use: Option<String>,
    /// A new project is being created, or a repository looked up or cloned; Enter waits for it.
    creating: bool,
    /// The source control hosts of the machine a project is added on, once it answered.
    hosts: Option<(ServerKey, Value)>,
    source: Option<Source>,
    found: Option<Found>,
    folder: Option<FolderFor>,
    messages: Messages,
    highlight: Option<String>,
    /// Typing or opening a submenu drops the row highlight until an arrow key brings it back
    /// (`clearTypedHighlight`); Enter still runs the first row.
    highlight_cleared: bool,
    scroll: ScrollHandle,
    /// Set while the close transition plays; the workspace drops the palette after `MOTION`.
    leaving: bool,
    /// What was pinned when the palette opened: pinning keeps the rows in place until it closes.
    pinned_machines: Vec<ServerKey>,
    pinned_projects: Vec<ProjectId>,
    _subscriptions: Vec<Subscription>,
}

/// `transition-all duration-200 ease-in-out` on the backdrop and popup. GPUI can't scale a div,
/// so the popup's `scale-98` start is left out; both fade.
pub const MOTION: std::time::Duration = std::time::Duration::from_millis(200);

impl EventEmitter<PaletteEvent> for Palette {}

impl Palette {
    pub fn new(
        session: Entity<Session>,
        copy: Option<CopyTarget>,
        prompt_links: (Option<String>, Option<String>),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t("Search commands, projects, and threads..."))
        });
        input.update(cx, |input, cx| input.focus(window, cx));
        let subscriptions =
            vec![
                cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.highlight = None;
                        this.highlight_cleared = true;
                        this.scroll.set_offset(point(px(0.), px(0.)));
                        // A browse view leaves when its path is cleared.
                        if this.view == View::Browse && this.query(cx).is_empty() {
                            this.back(window, cx);
                        }
                        this.ensure_listing(cx);
                        this.search_messages(cx);
                        if this.finding() {
                            this.finder_typed(cx);
                        }
                        cx.notify();
                    }
                }),
            ];
        let shown = theme(cx).appearance;
        let shell = session.read(cx);
        let machines = shell.machines.iter().filter(|machine| machine.saved.pinned);
        let pinned_machines = machines.map(|machine| machine.key).collect();
        let projects = shell.shell.projects.iter();
        let pinned_projects = projects
            .filter(|project| crate::project_groups::is_pinned(project))
            .map(|project| project.id.clone())
            .collect();
        Self {
            copy,
            prompt_links,
            themes: crate::settings::theme_cards(cx),
            theme_in_use: crate::theme_half(shown, cx),
            session,
            input,
            view: View::Root,
            stack: Vec::new(),
            browse: BrowseState::default(),
            finder: finder::Finder::default(),
            icon_target: None,
            on: None,
            creating: false,
            hosts: None,
            source: None,
            found: None,
            folder: None,
            messages: Messages::default(),
            highlight: None,
            highlight_cleared: false,
            scroll: ScrollHandle::new(),
            leaving: false,
            pinned_machines,
            pinned_projects,
            _subscriptions: subscriptions,
        }
    }

    /// `openCommandPalette({ open: "new-thread-in" })`: straight to the project picker, with
    /// the root under it.
    pub fn open_new_thread_in(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_view(View::NewThreadIn, window, cx);
    }

    pub fn leave(&mut self, cx: &mut Context<Self>) {
        self.leaving = true;
        cx.notify();
    }

    fn query(&self, cx: &App) -> String {
        self.input.read(cx).value().to_string()
    }

    /// Opens `view` over this one (`pushPaletteView`).
    fn set_view(&mut self, view: View, window: &mut Window, cx: &mut Context<Self>) {
        self.push_view(view, String::new(), window, cx);
    }

    fn push_view(
        &mut self,
        view: View,
        query: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.stack.push((self.view, self.query(cx)));
        self.show(view, query, window, cx);
    }

    /// `theme.select`: the themes, over whatever the palette shows.
    pub fn show_themes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.view != View::Theme {
            self.set_view(View::Theme, window, cx);
        }
    }

    /// Back to the view under this one (`popView`).
    fn back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.picking_icon().is_some() {
            cx.emit(PaletteEvent::Close {
                focus_composer: false,
            });
            return;
        }
        let (view, query) = self.stack.pop().unwrap_or((View::Root, String::new()));
        self.show(view, query, window, cx);
    }

    fn show(&mut self, view: View, query: String, window: &mut Window, cx: &mut Context<Self>) {
        self.view = view;
        self.creating = false;
        if view != View::Browse {
            self.found = None;
        }
        if view == View::AddProject {
            self.load_hosts(cx);
        }
        self.highlight = None;
        self.highlight_cleared = view != View::Root;
        self.scroll.set_offset(point(px(0.), px(0.)));
        // The field holds the new query from here on.
        self.input
            .update(cx, |input, cx| input.set_value(query, window, cx));
        self.open_finder(cx);
        let repository = self
            .source
            .as_ref()
            .map(|source| match source.kind.as_str() {
                "url" => t("Enter Git clone URL").to_owned(),
                kind => tr!(
                    "Enter {source} repository ({hint})",
                    source = source.label,
                    hint = repository_hint(kind)
                ),
            });
        let finder = self.finder_placeholder();
        let placeholder = match view {
            View::Files | View::Contents => &finder,
            View::Repository => repository.as_deref().unwrap_or_default(),
            View::Root => t("Search commands, projects, and threads..."),
            View::NewProject => t("Project name"),
            View::Browse => t("Enter path (e.g. ~/projects/my-app)"),
            View::Folder => t("Choose a workspace folder"),
            _ => t("Search..."),
        };
        self.input.update(cx, |input, cx| {
            input.set_placeholder(placeholder.to_owned(), window, cx);
        });
        self.ensure_listing(cx);
        cx.notify();
    }

    /// Folder browsing: the Local folder view, or a path typed at the root (`root-browse`).
    fn browsing(&self, cx: &App) -> bool {
        self.view == View::Browse
            || (self.is_first() && add_project::is_browse_query(&self.query(cx)))
    }

    /// The view the palette opened with, which has none under it.
    fn is_first(&self) -> bool {
        matches!(self.view, View::Root | View::Folder)
    }

    /// Lists the typed directory unless it is listed or loading.
    fn ensure_listing(&mut self, cx: &mut Context<Self>) {
        if !self.browsing(cx) {
            return;
        }
        let query = self.query(cx);
        let directory = add_project::directory_path(&query).to_owned();
        if directory.is_empty()
            || self.browse.pending.as_ref() == Some(&directory)
            || (self.browse.pending.is_none()
                && self
                    .browse
                    .listing
                    .as_ref()
                    .is_some_and(|(listed, _, _)| *listed == directory))
        {
            return;
        }
        let session = self.session.read(cx);
        let machine = session.machine(self.adding_on(session));
        let Some(client) = machine.client().cloned() else {
            return;
        };
        self.browse.pending = Some(directory.clone());
        let input = serde_json::json!({ "partialPath": directory });
        let request =
            crate::bridge::spawn(
                async move { client.call::<Value>("filesystem.browse", input).await },
            );
        self.browse._task = Some(cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| {
                this.browse.pending = None;
                match result {
                    Some(Ok(value)) => {
                        let entries = value["entries"]
                            .as_array()
                            .map(|entries| {
                                entries
                                    .iter()
                                    .filter_map(|entry| {
                                        Some(Entry {
                                            name: entry["name"].as_str()?.to_owned(),
                                            full_path: entry["fullPath"].as_str()?.to_owned(),
                                        })
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        let parent = value["parentPath"].as_str().unwrap_or_default().to_owned();
                        this.browse.listing = Some((directory, parent, entries));
                        this.browse.error = None;
                    }
                    Some(Err(error)) => {
                        this.browse.listing = None;
                        this.browse.error = Some(error.to_string());
                    }
                    None => {}
                }
                // The query may have moved on while this loaded.
                this.ensure_listing(cx);
                cx.notify();
            });
        }));
    }

    /// The listed folders matching the typed leaf, whether one is named exactly as typed, and
    /// whether the typed directory is listed.
    fn browse_entries(&self, cx: &App) -> (Vec<Entry>, bool, bool) {
        let query = self.query(cx);
        let directory = add_project::directory_path(&query);
        let Some((_, _, entries)) = self
            .browse
            .listing
            .as_ref()
            .filter(|(listed, _, _)| listed == directory)
        else {
            return (Vec::new(), false, false);
        };
        let leaf = add_project::leaf(&query);
        // The clone's own folder names where it goes, not what to look for.
        let own = self
            .found
            .as_ref()
            .is_some_and(|found| found.folder == leaf);
        let (visible, exact) = add_project::filter(entries, if own { "" } else { leaf });
        let exact = exact.is_some() || (own && entries.iter().any(|entry| entry.name == leaf));
        (visible.into_iter().cloned().collect(), exact, true)
    }

    /// `willCreateProjectPath`: Enter would make the folder before adding it.
    fn will_create(&self, items: &[Item], cx: &App) -> bool {
        let query = self.query(cx);
        if self.folder.is_some() || query.trim().is_empty() || self.browse_item_highlighted(items) {
            return false;
        }
        let (_, exact, listed) = self.browse_entries(cx);
        if query.ends_with('/') {
            !listed && self.browse.pending.is_none()
        } else {
            listed && !exact
        }
    }

    fn browse_item_highlighted(&self, items: &[Item]) -> bool {
        self.highlighted_index(items)
            .is_some_and(|at| items[at].key.starts_with("browse:"))
    }

    /// `browseSubmitLabel`: why this app may not add a project on the machine.
    fn refusal(&self, cx: &App) -> Option<&'static str> {
        let session = self.session.read(cx);
        let grants = &session.machine(self.adding_on(session)).grants;
        let operate = grants.deny("orchestration:operate");
        if self.found.is_some() && (operate || grants.deny("source-control:write")) {
            return Some(t(
                "This connection needs permission to write source control and add projects.",
            ));
        }
        operate.then_some(if self.folder.is_some() {
            t("This connection cannot change threads.")
        } else {
            t("This connection cannot add projects.")
        })
    }

    /// `submitBrowseFolder`: adds the typed folder (absolute, via the listing).
    fn submit_browse(&mut self, cx: &mut Context<Self>) {
        let query = self.query(cx);
        if query.trim().is_empty() || self.refusal(cx).is_some() {
            return;
        }
        let listed = self
            .browse
            .listing
            .as_ref()
            .map(|(directory, absolute, _)| (directory.as_str(), absolute.as_str()));
        let path = add_project::resolve(&query, listed);
        self.submit_folder(path, cx);
    }

    /// A folder picked in the system's dialog.
    pub fn picked_folder(&mut self, path: &str, cx: &mut Context<Self>) {
        if self.refusal(cx).is_some() {
            return;
        }
        let path = match &self.found {
            Some(found) => add_project::clone_into(path, &found.folder),
            None => path.to_owned(),
        };
        self.submit_folder(path, cx);
    }

    fn submit_folder(&mut self, path: String, cx: &mut Context<Self>) {
        if self.folder.is_some() {
            self.move_thread(path, cx);
            return;
        }
        let server = self.adding_on(self.session.read(cx));
        if let Some(found) = &self.found {
            let remote = found.remote.clone();
            self.start_clone(server, remote, path, cx);
            return;
        }
        self.session
            .update(cx, |session, cx| session.add_project(server, path, cx));
        cx.emit(PaletteEvent::Close {
            focus_composer: true,
        });
    }

    /// `openThreadWorkspaceDialog` for a folder: the palette picks where `thread` goes on.
    pub fn choose_folder(
        &mut self,
        thread: ThreadId,
        kind: Folder,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let machine = self.session.read(cx).machine_of_thread(&thread);
        self.on = Some(machine.key);
        let path = add_project::initial_query(machine.add_project_base_directory.as_deref());
        let path = if path.starts_with('.') {
            "~/".to_owned()
        } else {
            path
        };
        self.folder = Some(FolderFor {
            thread,
            kind,
            error: None,
        });
        self.stack.clear();
        self.show(View::Folder, path, window, cx);
    }

    fn move_thread(&mut self, path: String, cx: &mut Context<Self>) {
        let Some(folder) = self.folder.as_mut().filter(|_| !self.creating) else {
            return;
        };
        folder.error = None;
        let (thread, kind) = (folder.thread.clone(), folder.kind);
        self.creating = true;
        cx.notify();
        let to = match kind {
            Folder::Project => "project-directory",
            Folder::Thread => "directory",
        };
        let input = serde_json::json!({
            "threadId": thread,
            "target": { "type": to, "path": path },
        });
        let this = cx.weak_entity();
        self.session.update(cx, |session, cx| {
            let server = session.machine_of_thread(&thread).key;
            let method = "threads.moveWorkspace";
            session.rpc_on(server, method, input, cx, move |_, result, cx| {
                use crate::toast::{Kind, Toast, show};
                let failed = result.err();
                if failed.is_none() {
                    let title = match kind {
                        Folder::Project => t("Project folder updated"),
                        Folder::Thread => t("Thread workspace updated"),
                    };
                    show(Toast::new(Kind::Success, title), cx);
                }
                let shown = this.update(cx, |this, cx| {
                    this.creating = false;
                    cx.notify();
                    if this.leaving {
                        return false;
                    }
                    match (&failed, &mut this.folder) {
                        (None, _) => cx.emit(PaletteEvent::Close {
                            focus_composer: true,
                        }),
                        (error, Some(folder)) => folder.error.clone_from(error),
                        _ => return false,
                    }
                    true
                });
                if let Some(error) = failed.filter(|_| !shown.unwrap_or(false)) {
                    let toast = Toast::new(Kind::Error, t("Could not change the workspace."));
                    show(toast.description(error), cx);
                }
            });
        });
    }

    /// Reads which source control hosts the machine can clone from.
    fn load_hosts(&mut self, cx: &mut Context<Self>) {
        let server = self.adding_on(self.session.read(cx));
        if self.hosts.as_ref().is_some_and(|(of, _)| *of == server) {
            return;
        }
        let palette = cx.weak_entity();
        self.session.update(cx, |session, cx| {
            let method = "server.discoverSourceControl";
            session.rpc_on(
                server,
                method,
                serde_json::json!({}),
                cx,
                move |_, result, cx| {
                    let _ = palette.update(cx, |palette, cx| {
                        palette.hosts = result.ok().map(|found| (server, found));
                        cx.notify();
                    });
                },
            );
        });
    }

    /// The hosts offered for a clone, the ones that work first (`sortAddProjectProviderSources`):
    /// kind, label, and what is missing.
    fn clone_hosts(&self, machine: &Machine) -> Vec<(String, String, Option<String>)> {
        let offered = &machine.server_settings["offeredSourceControlProviders"];
        let found = (self.hosts.as_ref())
            .filter(|(server, _)| *server == machine.key)
            .and_then(|(_, found)| found["sourceControlProviders"].as_array());
        let mut hosts: Vec<_> = CLONE_HOSTS
            .iter()
            .filter(|(kind, ..)| offered[*kind].as_bool().unwrap_or(*kind == "github"))
            .map(|(kind, label, _)| {
                let host = found.and_then(|found| found.iter().find(|host| host["kind"] == *kind));
                let missing = match host {
                    None => Some(
                        t("Provider status unavailable. Open Source Control settings and rescan.")
                            .to_owned(),
                    ),
                    Some(host) if host["status"] != "available" => {
                        Some(host["installHint"].as_str().unwrap_or_default().to_owned())
                    }
                    Some(host) if host["auth"]["status"] == "unauthenticated" => {
                        let detail = crate::settings::pages::source_control::option(&host["auth"]["detail"]);
                        Some(detail.map_or_else(
                            || tr!("{provider} is not authenticated. Open Source Control settings for setup guidance.", provider = label),
                            str::to_owned,
                        ))
                    }
                    Some(_) => None,
                };
                ((*kind).to_owned(), (*label).to_owned(), missing)
            })
            .collect();
        hosts.sort_by_key(|(_, label, missing)| (missing.is_some(), label.clone()));
        hosts
    }

    /// `submitAddProjectCloneFlow`'s repository step.
    fn submit_repository(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let typed = self.query(cx).trim().to_owned();
        let Some(source) = self.source.as_ref().filter(|_| !typed.is_empty()) else {
            return;
        };
        if self.creating {
            return;
        }
        if source.kind == "url" {
            let remote = crate::clone_url::normalize(&typed);
            let found = Found {
                title: typed,
                address: remote.clone(),
                folder: String::new(),
                remote,
            };
            let named = found.remote.clone();
            self.pick_destination(found, &named, window, cx);
            return;
        }
        if source.kind == "github"
            && typed.trim_end_matches('/').find('/').is_none()
            && typed.ends_with('/')
        {
            let toast = crate::toast::Toast::new(
                crate::toast::Kind::Error,
                t("Repository name incomplete"),
            );
            let toast = toast.description(t("Enter the full owner/repository name."));
            crate::toast::show(toast, cx);
            return;
        }
        self.creating = true;
        cx.notify();
        let input = serde_json::json!({ "provider": source.kind, "repository": typed });
        let server = self.adding_on(self.session.read(cx));
        let answer = self.session.update(cx, |session, _| {
            session.send_request(server, "sourceControl.lookupRepository", input)
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = answer.await;
            let _ = this.update_in(cx, |this, window, cx| {
                // Another view, or another repository typed since.
                if this.view != View::Repository || this.query(cx).trim() != typed {
                    this.creating = false;
                    return;
                }
                this.creating = false;
                cx.notify();
                let repository = match result {
                    Ok(repository) => repository,
                    Err(error) => {
                        let toast = crate::toast::Toast::new(
                            crate::toast::Kind::Error,
                            t("Repository lookup failed"),
                        );
                        crate::toast::show(toast.description(error), cx);
                        return;
                    }
                };
                let field = |name: &str| repository[name].as_str().unwrap_or_default().to_owned();
                let https = matches!(
                    repository["provider"].as_str(),
                    Some("github" | "cursor-origin" | "forgejo" | "tanstack-source")
                );
                let name = field("nameWithOwner");
                let found = Found {
                    title: name.clone(),
                    address: field("url"),
                    remote: field(if https { "url" } else { "sshUrl" }),
                    folder: String::new(),
                };
                this.pick_destination(found, &name, window, cx);
            });
        })
        .detach();
    }

    /// Asks where the clone goes, from the machine's base folder for projects.
    fn pick_destination(
        &mut self,
        mut found: Found,
        repository: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let session = self.session.read(cx);
        let machine = session.machine(self.adding_on(session));
        let base = add_project::initial_query(machine.add_project_base_directory.as_deref());
        let ghq = machine.server_settings["ghqCloneLayout"] == true;
        let directory = crate::clone_url::directory(&found.remote, ghq, repository);
        found.folder = add_project::leaf(&format!("/{directory}")).to_owned();
        self.found = Some(found);
        self.show(View::Browse, format!("{base}{directory}"), window, cx);
    }

    fn start_clone(
        &mut self,
        server: ServerKey,
        remote: String,
        destination: String,
        cx: &mut Context<Self>,
    ) {
        if self.creating {
            return;
        }
        self.creating = true;
        cx.notify();
        let palette = cx.weak_entity();
        self.session.update(cx, |session, cx| {
            session.start_clone(
                server,
                &remote,
                &destination,
                cx,
                move |session, result, cx| {
                    let open = palette.update(cx, |palette, cx| {
                        let open = palette.creating && !palette.leaving;
                        palette.creating = false;
                        if result.is_ok() && open {
                            cx.emit(PaletteEvent::Close {
                                focus_composer: true,
                            });
                        }
                        cx.notify();
                        open
                    });
                    match result {
                        Ok(started) => {
                            if let Some(project) = started["projectId"].as_str()
                                && matches!(open, Ok(true))
                            {
                                session.start_draft_on(server, project.to_owned(), cx);
                            }
                        }
                        Err(error) => {
                            let toast = crate::toast::Toast::new(
                                crate::toast::Kind::Error,
                                t("Clone failed"),
                            );
                            crate::toast::show(toast.description(error), cx);
                        }
                    }
                },
            );
        });
    }

    /// `submitNewProject`.
    fn submit_new_project(&mut self, cx: &mut Context<Self>) {
        let name = self.query(cx).trim().to_owned();
        if name.is_empty() || self.creating || self.refusal(cx).is_some() {
            return;
        }
        self.creating = true;
        cx.notify();
        let palette = cx.entity().downgrade();
        let server = self.adding_on(self.session.read(cx));
        self.session.update(cx, |session, cx| {
            session.create_new_project(server, name, cx, move |_, created, cx| {
                let _ = palette.update(cx, |palette, cx| {
                    palette.creating = false;
                    if created {
                        cx.emit(PaletteEvent::Close {
                            focus_composer: true,
                        });
                    }
                    cx.notify();
                });
            });
        });
    }

    fn browse_to(&mut self, query: String, window: &mut Window, cx: &mut Context<Self>) {
        self.input
            .update(cx, |input, cx| input.set_value(query, window, cx));
        self.highlight = None;
        self.highlight_cleared = true;
        self.scroll.set_offset(point(px(0.), px(0.)));
        self.ensure_listing(cx);
        cx.notify();
    }

    /// Opens on the Add project sources (the empty states' Add project buttons).
    pub fn open_add_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.view, View::AddProject | View::AddMachine) {
            self.stack.clear();
            self.show(View::Root, String::new(), window, cx);
            self.add_project(window, cx);
        }
    }

    /// `resolveAddProjectEntry`: asks for the machine when there are several.
    fn add_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.on = None;
        match self.session.read(cx).connected_machines().len() {
            0 => cx.emit(PaletteEvent::OpenSettings("/settings/connections")),
            1 => self.set_view(View::AddProject, window, cx),
            _ => self.set_view(View::AddMachine, window, cx),
        }
    }

    /// The machine a project is added on: the one picked, else this computer.
    fn adding_on(&self, session: &Session) -> ServerKey {
        let machines = session.connected_machines();
        let primary = session.primary().key;
        self.on
            .or_else(|| (machines.iter()).find_map(|m| (m.key == primary).then_some(primary)))
            .or_else(|| machines.first().map(|machine| machine.key))
            .unwrap_or(session.key)
    }

    fn was_pinned(&self, group: &crate::project_groups::Group) -> bool {
        (group.members.iter()).any(|member| self.pinned_projects.contains(&member.id))
    }

    fn toggle_pin(&mut self, pin: &Pin, cx: &mut Context<Self>) {
        let pinned = !pin.pinned;
        match &pin.target {
            Pinned::Machine(key) => self.session.update(cx, |session, cx| {
                session.edit_machine(*key, cx, |saved| saved.pinned = pinned);
            }),
            Pinned::Project(members) => {
                crate::project_groups::set_pinned(&self.session, members.clone(), pinned, cx);
            }
        }
        cx.notify();
    }

    /// Pins the highlighted row; false when it has no pin.
    pub fn pin_highlighted(&mut self, cx: &mut Context<Self>) -> bool {
        let items = self.items(cx);
        let at = (self.highlighted_index(&items))
            .or_else(|| items.iter().position(|item| !item.disabled));
        let pin = at.and_then(|at| items[at].pin.clone());
        if let Some(pin) = &pin {
            self.toggle_pin(pin, cx);
        }
        pin.is_some()
    }

    fn machine_items(&self, session: &Session, prefix: &str) -> Vec<Item> {
        let primary = session.primary().key;
        let mut machines = session.connected_machines();
        machines.retain(|machine| prefix != "new-project" || machine.new_projects_root.is_some());
        machines.sort_by_cached_key(|machine| {
            let label = machine.saved.label.to_lowercase();
            let pinned = self.pinned_machines.contains(&machine.key);
            (!pinned, machine.key != primary, label)
        });
        (machines.into_iter())
            .map(|machine| {
                let label = machine.saved.label.as_str();
                let about = if machine.key == primary {
                    t("This device")
                } else {
                    machine.environment_id().unwrap_or_default()
                };
                let mut item = plain_item(
                    &format!("{prefix}:environment:{}", machine.key),
                    machine.icon(),
                    label,
                    &[label, about],
                    Some(about),
                    Act::On(machine.key),
                );
                if prefix == "new-project" && machine.key == self.adding_on(session) {
                    item.detail = Detail::Checked;
                }
                item.pin = Some(Pin {
                    pinned: machine.saved.pinned,
                    target: Pinned::Machine(machine.key),
                });
                item
            })
            .collect()
    }

    /// Automation: types into the search field.
    #[cfg_attr(not(automation), allow(dead_code))]
    pub fn set_query(&mut self, query: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.input
            .update(cx, |input, cx| input.set_value(query, window, cx));
        self.highlight = None;
        self.highlight_cleared = true;
        self.ensure_listing(cx);
        self.search_messages(cx);
        cx.notify();
    }

    /// The Add project sources (`buildAddProjectSourceGroups`).
    fn source_items(&self, session: &Session) -> Vec<Item> {
        let mut items = Vec::new();
        let machine = session.machine(self.adding_on(session));
        if machine.new_projects_root.is_some() {
            items.push(plain_item(
                "add-project:new",
                "folder-git-2",
                t("New project"),
                &["new project", "create", "empty", "repository", "git init"],
                Some(t("Start a new Git repository from a name")),
                Act::Open(View::NewProject),
            ));
        }
        items.push(plain_item(
            "add-project:local",
            "folder-plus",
            t("Local folder"),
            &["local", "folder", "directory", "browse"],
            Some(t("Browse a folder on disk")),
            Act::BrowseLocal,
        ));
        let terms = ["clone", "remote", "repository", "repo", "git"];
        items.push(plain_item(
            "add-project:url",
            "link",
            t("Git URL"),
            &[&terms[..], &[t("Git URL")]].concat(),
            Some(t("Clone from a remote URL")),
            Act::CloneFrom(0),
        ));
        for (at, (kind, label, missing)) in self.clone_hosts(machine).into_iter().enumerate() {
            let about = tr!(
                "Clone {source} {hint}",
                source = label,
                hint = repository_hint(&kind)
            );
            let mut item = plain_item(
                &format!("add-project:{kind}"),
                "link",
                &tr!("{source} repository", source = label),
                &[&terms[..], &[label.as_str()]].concat(),
                Some(&about),
                Act::CloneFrom(at + 1),
            );
            item.icon = ItemIcon::Host(kind);
            if let Some(hint) = missing {
                item.disabled = true;
                item.detail = Detail::Setup { about, hint };
            }
            items.push(item);
        }
        items
    }

    /// The listed folders as rows (`buildBrowseGroups`), `..` first.
    fn browse_items(&self, cx: &App) -> Vec<Item> {
        let query = self.query(cx);
        let directory = add_project::directory_path(&query);
        let mut items = Vec::new();
        if query.ends_with('/') && add_project::parent_path(directory).is_some() {
            items.push(plain_item(
                "browse:up",
                "corner-left-up",
                "..",
                &[],
                None,
                Act::BrowseUp,
            ));
        }
        for entry in self.browse_entries(cx).0 {
            let key = format!("browse:{}", entry.full_path);
            let mut item = plain_item(
                &key,
                "folder",
                &entry.name,
                &[],
                None,
                Act::BrowseInto(entry.name.clone()),
            );
            item.terms = vec![entry.name];
            items.push(item);
        }
        items
    }

    fn project_items(
        &self,
        session: &Session,
        prefix: &str,
        current: Option<&ProjectId>,
        cx: &App,
    ) -> Vec<Item> {
        let open = current.and_then(|id| session.shell.projects.iter().find(|p| p.id == *id));
        let mut groups = crate::project_groups::groups(session, cx);
        groups.retain(|group| !group.is_archived());
        // The current project leads, even ahead of pinned projects.
        crate::project_groups::sort(&mut groups, session, cx);
        groups.sort_by_key(|group| {
            let leads = current.is_some_and(|id| group.contains(id));
            (!leads, !self.was_pinned(group))
        });
        (groups.iter())
            .map(|group| {
                let project = group.target(open);
                let label = |server| location(session, server).1;
                let mut places: Vec<String> = Vec::new();
                for member in &group.members {
                    let place = label(member.server);
                    if !places.contains(&place) {
                        places.push(place);
                    }
                }
                let paths = group.members.iter().flat_map(|member| {
                    let place = label(member.server);
                    [member.title.clone(), member.workspace_root.clone(), place]
                });
                let detail = if prefix == "project" && group.members.len() > 1 {
                    Detail::Machines(places.join(" · "))
                } else {
                    Detail::Location {
                        current: current.is_some_and(|id| group.contains(id)),
                        server: project.server,
                        root: project.workspace_root.clone(),
                    }
                };
                let members = group.members.iter();
                let pin = group.can_pin(session).then(|| Pin {
                    pinned: group.is_pinned(),
                    target: Pinned::Project(
                        members
                            .map(|member| (member.server, member.id.clone()))
                            .collect(),
                    ),
                });
                Item {
                    key: format!("{prefix}:{}", project.id),
                    icon: ItemIcon::Project(project.id.clone()),
                    title: group.label.clone().into(),
                    bold: None,
                    terms: paths.collect(),
                    detail,
                    timestamp: None,
                    shortcut: None,
                    submenu: false,
                    secondary: false,
                    disabled: false,
                    pin,
                    whole_name: false,
                    act: if prefix == "project" {
                        Act::Project(project.id.clone())
                    } else {
                        Act::NewThread(project.id.clone())
                    },
                }
            })
            .collect()
    }

    /// `buildNewThreadInProjectItems` without "No project", which goes in after the pinned
    /// projects and the first other one (`newThreadNoProjectIndex`), while the server offers it.
    fn new_thread_in_items(
        &self,
        session: &Session,
        current: Option<&ProjectId>,
        cx: &App,
    ) -> Vec<Item> {
        let mut items: Vec<Item> = self
            .project_items(session, "new-thread-in", current, cx)
            .into_iter()
            .filter(|item| match &item.act {
                Act::NewThread(id) => !session
                    .shell
                    .projects
                    .iter()
                    .any(|project| &project.id == id && session.is_scratch(project)),
                _ => true,
            })
            .collect();
        if session.scratch_root().is_some() {
            let scratch_current = current.is_some_and(|id| {
                session
                    .shell
                    .projects
                    .iter()
                    .any(|project| &project.id == id && session.is_scratch(project))
            });
            let at = if scratch_current {
                0
            } else {
                let pinned = (crate::project_groups::groups(session, cx).iter())
                    .filter(|group| !group.is_archived() && self.was_pinned(group))
                    .filter(|group| !session.is_scratch(group.representative))
                    .count();
                items.len().min(pinned + 1)
            };
            let mut scratch = plain_item(
                "new-thread-in:no-project",
                "message-square-dashed",
                t("No project"),
                &["no project", "without project", "none"],
                None,
                Act::NewScratch,
            );
            scratch.shortcut =
                crate::keybindings::shortcut("chat.newWithoutProject", "mod+alt+n", cx);
            items.insert(at, scratch);
        }
        items
    }

    fn theme_items(&self) -> Vec<Item> {
        let items = self.themes.iter().enumerate().map(|(at, card)| {
            let key = card
                .id
                .as_deref()
                .map_or("theme:standard".into(), |id| format!("theme:palette:{id}"));
            let mut item = plain_item(
                &key,
                "palette",
                &card.label,
                &["theme", "appearance"],
                None,
                Act::Theme(at),
            );
            item.detail = Detail::Theme {
                at,
                current: card.id == self.theme_in_use,
            };
            item
        });
        items.collect()
    }

    fn appearance_items(cx: &App) -> Vec<Item> {
        let current = crate::appearance_mode(cx);
        AppearanceMode::ALL
            .into_iter()
            .map(|mode| Item {
                key: format!("appearance:{}", mode.label()),
                icon: ItemIcon::Lucide(mode.icon()),
                title: mode.label().into(),
                bold: None,
                terms: vec![mode.label().to_owned(), "appearance".into(), "mode".into()],
                detail: if mode == current {
                    Detail::Current
                } else {
                    Detail::None
                },
                timestamp: None,
                shortcut: None,
                submenu: false,
                secondary: false,
                disabled: false,
                pin: None,
                whole_name: false,
                act: Act::Appearance(mode),
            })
            .collect()
    }

    fn action_items(
        &self,
        session: &Session,
        current_project: Option<&ProjectId>,
        cx: &App,
    ) -> Vec<Item> {
        let mut items = Vec::new();
        if !session.shell.projects.is_empty() {
            if let Some(project) = current_project.and_then(|id| {
                session
                    .shell
                    .projects
                    .iter()
                    .find(|project| &project.id == id)
            }) {
                let words = tr!("New thread in {}", _ = '\u{0}');
                let named = words.find('\u{0}').unwrap_or(words.len());
                let title = words.replace('\u{0}', &project.title);
                items.push(Item {
                    key: "action:new-thread".into(),
                    icon: ItemIcon::Lucide("square-pen"),
                    bold: Some(named..named + project.title.len()),
                    terms: vec![
                        title.clone(),
                        "new thread".into(),
                        "chat".into(),
                        "create".into(),
                        "draft".into(),
                    ],
                    title: title.into(),
                    detail: Detail::None,
                    timestamp: None,
                    shortcut: crate::keybindings::shortcut("chat.newLocal", "mod+shift+n", cx),
                    submenu: false,
                    secondary: false,
                    disabled: false,
                    pin: None,
                    whole_name: false,
                    act: Act::NewThread(project.id.clone()),
                });
            }
            items.push(Item {
                key: "action:new-thread-in".into(),
                icon: ItemIcon::Lucide("square-pen"),
                title: t("New thread in...").into(),
                bold: None,
                terms: [
                    t("New thread in..."),
                    "new thread",
                    "project",
                    "pick",
                    "choose",
                    "select",
                ]
                .map(str::to_owned)
                .to_vec(),
                detail: Detail::None,
                timestamp: None,
                shortcut: None,
                submenu: true,
                secondary: false,
                disabled: false,
                pin: None,
                whole_name: false,
                act: Act::Open(View::NewThreadIn),
            });
        }
        if session.scratch_root().is_some() {
            let mut scratch = plain_item(
                "action:new-thread-without-project",
                "message-square-dashed",
                t("New thread without a project"),
                &[
                    "new thread",
                    "no project",
                    "without project",
                    "none",
                    "chat",
                ],
                None,
                Act::NewScratch,
            );
            scratch.shortcut =
                crate::keybindings::shortcut("chat.newWithoutProject", "mod+alt+n", cx);
            items.push(scratch);
        }
        if session.supports("triage") && !session.grants.deny("orchestration:operate") {
            items.push(plain_item(
                "action:triage",
                "bug",
                t("Triage an issue"),
                &[
                    "triage", "bug", "issue", "report", "broken", "debug", "help", "support",
                ],
                Some(t(
                    "An agent investigates a T3 Code problem and helps file an issue",
                )),
                Act::Triage,
            ));
        }
        if let Some(link) = &self.prompt_links.0 {
            items.push(plain_item(
                "action:copy-prompt-link",
                "link",
                t("Copy prompt link"),
                &["copy", "share", "prompt", "link"],
                None,
                Act::CopyPromptLink(link.clone()),
            ));
        }
        if let Some(link) = &self.prompt_links.1 {
            items.push(plain_item(
                "action:copy-prompt-link-with-context",
                "link",
                t("Copy prompt link with repo and model"),
                &["copy", "share", "prompt", "link", "repository", "model"],
                None,
                Act::CopyPromptLink(link.clone()),
            ));
        }
        if matches!(session.selection, Selection::Thread(_)) && session.finds_in_threads() {
            items.push(Item {
                shortcut: crate::keybindings::shortcut("chat.find", "mod+f", cx),
                ..plain_item(
                    "find-current-thread",
                    "text-search",
                    t("Find in current thread"),
                    &["find", "search", "messages", "plans"],
                    None,
                    Act::Find,
                )
            });
        }
        items.extend(self.thread_action_items(session, cx));
        items.push(Item {
            shortcut: crate::keybindings::shortcut("filePicker.toggle", "mod+p", cx),
            ..plain_item(
                "action:open-file-picker",
                "file-search",
                t("Go to file"),
                &[
                    "go to file",
                    "open file",
                    "file picker",
                    "find file",
                    "quick open",
                ],
                None,
                Act::Open(View::Files),
            )
        });
        items.push(Item {
            shortcut: crate::keybindings::shortcut("projectSearch.toggle", "mod+shift+f", cx),
            ..plain_item(
                "action:search-project-contents",
                "text-search",
                t("Search project contents"),
                &[
                    "search project",
                    "find in files",
                    "grep",
                    "content search",
                    "text search",
                ],
                None,
                Act::Open(View::Contents),
            )
        });
        let makes_projects = |machine: &&Machine| machine.new_projects_root.is_some();
        if session.connected_machines().iter().any(makes_projects) {
            items.push(plain_item(
                "action:new-project",
                "folder-git-2",
                t("New project"),
                &[
                    "new project",
                    "create project",
                    "empty",
                    "repository",
                    "repo",
                    "git init",
                ],
                None,
                Act::Open(View::NewProject),
            ));
        }
        items.push(plain_item(
            "action:add-project",
            "folder-plus",
            t("Add project"),
            &[
                "add project",
                "folder",
                "directory",
                "browse",
                "clone",
                "remote",
                "repository",
                "repo",
                "git",
                "url",
                "environment",
            ],
            None,
            Act::AddProject,
        ));
        items.push(Item {
            submenu: true,
            shortcut: crate::keybindings::shortcut("theme.select", "mod+alt+a", cx),
            ..plain_item(
                "action:change-theme",
                "palette",
                t("Change theme"),
                &["change theme", "appearance", "colors", "palette"],
                None,
                Act::Open(View::Theme),
            )
        });
        items.push(Item {
            key: "action:change-appearance".into(),
            icon: ItemIcon::Lucide("monitor"),
            title: t("Change appearance").into(),
            bold: None,
            terms: [
                t("Change appearance"),
                "change appearance",
                "light",
                "dark",
                "system",
                "mode",
                "toggle",
            ]
            .map(str::to_owned)
            .to_vec(),
            detail: Detail::None,
            timestamp: None,
            shortcut: crate::keybindings::shortcut("appearance.cycle", "mod+alt+shift+a", cx),
            submenu: true,
            secondary: false,
            disabled: false,
            pin: None,
            whole_name: false,
            act: Act::Open(View::Appearance),
        });
        items.push(Item {
            shortcut: crate::keybindings::shortcut("themeEditor.toggle", "mod+alt+shift+t", cx),
            ..plain_item(
                "action:theme-editor",
                "palette",
                t("Toggle theme editor"),
                &["theme", "appearance", "colors", "palette", "customize"],
                None,
                Act::ToggleThemeEditor,
            )
        });
        items.push(plain_item(
            "action:pull-requests",
            "git-pull-request-arrow",
            t("Open pull requests"),
            &[
                "pull requests",
                "merge requests",
                "prs",
                "pr",
                "mrs",
                "mr",
                "github",
                "gitlab",
                "bitbucket",
                "azure",
                "devops",
                "forgejo",
                "review",
                "merge",
                "branch",
            ],
            None,
            Act::Page(Page::PullRequests),
        ));
        if (session.machines.iter()).any(|machine| machine.supports("issues")) {
            items.push(plain_item(
                "action:issues",
                "circle-dot",
                t("Open issues"),
                &["issues", "issue", "bugs", "tracker", "github", "triage"],
                None,
                Act::Page(Page::Issues),
            ));
        }
        items.push(plain_item(
            "action:use-in-another-app",
            "plug",
            t("Use T3 Code in another app (MCP)"),
            &[
                "mcp",
                "connector",
                "another app",
                "poke",
                "claude",
                "chatgpt",
                "grok",
                "muse",
                "instinct",
                "openclaw",
                "hermes",
            ],
            None,
            Act::Settings(USE_IN_ANOTHER_APP),
        ));
        if session.workflow_machines().next().is_some() {
            items.push(plain_item(
                "action:workflows",
                "workflow",
                t("Open workflows"),
                &[
                    "workflows",
                    "workflow",
                    "runs",
                    "automation",
                    "definitions",
                    "schedule",
                ],
                None,
                Act::Page(Page::Workflows),
            ));
        }
        items.push(Item {
            shortcut: crate::keybindings::shortcut("usage.open", "mod+u", cx),
            ..plain_item(
                "action:usage",
                "chart-no-axes-column",
                t("Open usage"),
                &[
                    "usage",
                    "use",
                    "tokens",
                    "cost",
                    "spend",
                    "limits",
                    "stats",
                    "analytics",
                ],
                None,
                Act::Usage,
            )
        });
        items.push(plain_item(
            "action:settings",
            "settings",
            t("Open settings"),
            &["settings", "preferences", "configuration", "keybindings"],
            None,
            Act::Settings("/settings"),
        ));
        let projects = &session.shell.projects;
        let contextual = current_project
            .and_then(|id| projects.iter().find(|project| project.id == *id))
            .or(projects.first());
        if let Some(project) = contextual {
            items.push(plain_item(
                "action:project-settings",
                "folder",
                t("Project settings"),
                &[
                    "project",
                    "settings",
                    "name",
                    "icon",
                    "scripts",
                    "model",
                    "workspace",
                    "grouping",
                    "checkout",
                    "remove",
                    "t3.json",
                ],
                Some(&project.title),
                Act::ProjectSettings(project.id.clone()),
            ));
        }
        items
    }

    /// The open thread's actions (`Copy thread`, then `buildThreadActionMenuItems` as palette
    /// rows).
    fn thread_action_items(&self, session: &Session, cx: &App) -> Vec<Item> {
        let Selection::Thread(id) = &session.selection else {
            return Vec::new();
        };
        let Some(thread) = session.shell.threads.get(id) else {
            return Vec::new();
        };
        let id = id.clone();
        let item = |key: &str, icon_name: &'static str, title: String, act: ThreadAct| Item {
            key: format!("thread-action:{key}"),
            icon: ItemIcon::Lucide(icon_name),
            terms: vec![title.clone()],
            title: title.into(),
            bold: None,
            detail: Detail::None,
            timestamp: None,
            shortcut: None,
            submenu: false,
            secondary: false,
            disabled: false,
            pin: None,
            whole_name: false,
            act: Act::OnThread(id.clone(), act),
        };
        let shortcut = |command: &str, default: &'static str| {
            crate::keybindings::shortcut(command, default, cx)
        };
        let mut items = Vec::new();
        if let Some(target) = &self.copy {
            items.push(Item {
                shortcut: shortcut("thread.copyReference", "mod+shift+c"),
                ..plain_item(
                    "action:copy-thread-reference",
                    "link",
                    target.title,
                    target.terms,
                    Some(&target.description),
                    Act::CopyReference,
                )
            });
        }
        items.push(plain_item(
            "action:link-pull-request",
            "link-2",
            t("Link pull request to thread"),
            &["link", t("pull request"), "pr", "attach", "stack"],
            None,
            Act::LinkPullRequest(id.clone()),
        ));
        items.push(Item {
            disabled: !crate::right_panel::has_linked_items(session),
            ..plain_item(
                "action:open-thread-pull-requests",
                "link-2",
                t("Show linked items"),
                &["pull requests", "issues", "linked", "stack", "prs"],
                None,
                Act::Panel(Surface::LinkedItems),
            )
        });
        items.push(Item {
            disabled: !crate::right_panel::has_subagents(session, cx),
            ..plain_item(
                "action:open-thread-subagents",
                "bot",
                t("Show subagents"),
                &[
                    "subagents",
                    "agents",
                    "lineage",
                    "delegated",
                    "children",
                    "panel",
                ],
                None,
                Act::Panel(Surface::Subagents),
            )
        });
        if crate::guest_share::available(session) {
            items.push(plain_item(
                "action:share-thread-with-guest",
                "user-plus",
                t("Share with guest"),
                &["share", "guest", "invite", "link", "teammate"],
                None,
                Act::OnThread(id.clone(), ThreadAct::ShareWithGuest),
            ));
        }
        items.push(Item {
            key: "action:restart-agent-session".into(),
            terms: [
                t("Restart agent session"),
                "restart",
                "reset",
                "reload",
                "agent",
                "session",
                "skills",
                "plugins",
                "mcp",
            ]
            .map(str::to_owned)
            .to_vec(),
            ..item(
                "restart-agent-session",
                "rotate-ccw",
                t("Restart agent session").into(),
                ThreadAct::RestartSession,
            )
        });
        items.extend(menu_rows(session, thread, None, cx));
        items
            .iter_mut()
            .filter(|item| item.shortcut.as_deref() == Some(""))
            .for_each(|item| item.shortcut = None);
        items
    }

    /// The rows of one of the open thread's submenus.
    fn thread_submenu_items(&self, view: View, session: &Session, cx: &App) -> Vec<Item> {
        let Selection::Thread(id) = &session.selection else {
            return Vec::new();
        };
        let Some(thread) = session.shell.threads.get(id) else {
            return Vec::new();
        };
        menu_rows(session, thread, Some(view), cx)
    }

    /// `buildThreadActionItems` over the searchable threads, most recently used first.
    fn thread_items(&self, session: &Session, now: i64) -> Vec<Item> {
        let current = match &session.selection {
            Selection::Thread(id) => Some(id),
            _ => None,
        };
        let mut threads: Vec<&ThreadShell> = session
            .shell
            .threads
            .values()
            .filter(|thread| searchable(thread))
            .collect();
        threads.sort_by_cached_key(|thread| std::cmp::Reverse(recent_use(thread)));
        threads
            .into_iter()
            .map(|thread| {
                let project = session
                    .shell
                    .projects
                    .iter()
                    .find(|project| project.id == thread.project_id);
                let is_current = current == Some(&thread.id);
                let field = |name: &str| thread.extra.get(name).and_then(Value::as_str);
                let stamp = field("latestUserMessageAt").unwrap_or(&thread.updated_at);
                Item {
                    key: format!("thread:{}", thread.id),
                    icon: ItemIcon::Lucide("message-square"),
                    title: thread.title.clone().into(),
                    bold: None,
                    terms: Vec::new(),
                    detail: Detail::Thread {
                        project: project.map(|project| project.id.clone()),
                        project_title: project.map(|project| project.title.clone()),
                        server: thread.server,
                        branch: thread.branch.clone(),
                        worktree: thread
                            .worktree_path
                            .as_deref()
                            .is_some_and(|path| !path.trim().is_empty()),
                        provider: thread.provider_instance_id.clone(),
                        current: is_current,
                        names_pr: false,
                        hint: None,
                    },
                    timestamp: Some(crate::time::relative_ago(stamp, now)),
                    shortcut: None,
                    submenu: false,
                    secondary: is_current,
                    disabled: false,
                    pin: None,
                    whole_name: false,
                    act: Act::Thread(thread.id.clone()),
                }
            })
            .collect()
    }

    /// The groups to show: the view's own groups for an empty query, else ranked matches
    /// (`filterCommandPaletteGroups`).
    fn groups(&self, cx: &App) -> (Vec<Group>, bool) {
        let session = self.session.read(cx);
        let query = self.query(cx);
        let actions_only = query.starts_with('>');
        let query = Query::new(query.strip_prefix('>').unwrap_or(&query));
        if self.browsing(cx) {
            let items = self.browse_items(cx);
            let groups = if items.is_empty() {
                Vec::new()
            } else {
                vec![Group {
                    label: if self.found.is_some() {
                        t("Select where to clone")
                    } else {
                        t("Directories")
                    },
                    items,
                }]
            };
            return (groups, false);
        }
        match self.view {
            View::Files => return (self.file_group().into_iter().collect(), false),
            View::Contents => return (Vec::new(), false),
            View::NewProject => {
                let machines = self.machine_items(session, "new-project");
                let several = (machines.len() > 1).then_some(Group {
                    label: t("Environments"),
                    items: machines,
                });
                return (
                    several
                        .into_iter()
                        .chain([Group {
                            label: "",
                            items: vec![Item {
                                submenu: true,
                                ..plain_item(
                                    "new-project:existing",
                                    "folder-plus",
                                    t("Add existing project"),
                                    &[],
                                    Some(t("Open a folder or clone a repository")),
                                    Act::ExistingProject,
                                )
                            }],
                        }])
                        .collect(),
                    false,
                );
            }
            View::Repository => return (Vec::new(), false),
            View::AddProject if query.is_none() => {
                return (
                    vec![Group {
                        label: t("Sources"),
                        items: self.source_items(session),
                    }],
                    false,
                );
            }
            _ => {}
        }
        let current_project = session.current_project(cx);
        let now = crate::time::now();
        let actions = self.action_items(session, current_project.as_ref(), cx);
        let group_title = match &session.selection {
            Selection::Thread(id) => session.shell.threads.get(id).map_or("", group_label),
            _ => "",
        };
        let view_groups = match self.view {
            View::Root => {
                let current_thread = match &session.selection {
                    Selection::Thread(id) => Some(format!("thread:{id}")),
                    _ => None,
                };
                let recent: Vec<Item> = self
                    .thread_items(session, now)
                    .into_iter()
                    .filter(|item| Some(&item.key) != current_thread.as_ref())
                    .take(RECENT_THREAD_LIMIT)
                    .collect();
                let mut groups = vec![Group {
                    label: t("Actions"),
                    items: actions.clone(),
                }];
                if !recent.is_empty() && !actions_only {
                    groups.push(Group {
                        label: t("Recent Threads"),
                        items: recent,
                    });
                }
                groups
            }
            View::NewThreadIn => vec![Group {
                label: t("Projects"),
                items: self.new_thread_in_items(session, current_project.as_ref(), cx),
            }],
            View::Theme => vec![Group {
                label: t("Change theme"),
                items: self.theme_items(),
            }],
            View::Appearance => vec![Group {
                label: t("Change appearance"),
                items: Self::appearance_items(cx),
            }],
            View::Snooze => vec![Group {
                label: crate::i18n::meaning(0x05c1_a270_adf3_cba8, "Snooze"),
                items: self.thread_submenu_items(View::Snooze, session, cx),
            }],
            View::AutoSettle => vec![Group {
                label: t("Auto-settle behavior"),
                items: self.thread_submenu_items(View::AutoSettle, session, cx),
            }],
            View::Copy => vec![Group {
                label: t("Copy"),
                items: self.thread_submenu_items(View::Copy, session, cx),
            }],
            View::Group => vec![Group {
                label: group_title,
                items: self.thread_submenu_items(View::Group, session, cx),
            }],
            View::AddMachine => vec![Group {
                label: t("Environments"),
                items: self.machine_items(session, "add-project"),
            }],
            View::AddProject => vec![Group {
                label: t("Sources"),
                items: self.source_items(session),
            }],
            View::NewProject
            | View::Browse
            | View::Folder
            | View::Repository
            | View::Files
            | View::Contents => Vec::new(),
        };
        let Some(query) = query else {
            return (view_groups, actions_only);
        };
        if !self.is_first() {
            let scoped = rank(session, view_groups, &query, |_, _| usize::MAX, |_| false);
            if !scoped.is_empty() {
                return (scoped, actions_only);
            }
        }
        let mut searchable = vec![Group {
            label: t("Actions"),
            items: actions.clone(),
        }];
        if !actions_only {
            let mut nested = Vec::new();
            let top_level: Vec<&str> = actions.iter().map(|item| item.title.as_ref()).collect();
            for (parent, children) in [
                (
                    t("New thread in..."),
                    self.project_items(session, "new-thread-in", None, cx),
                ),
                (t("Change theme"), self.theme_items()),
                (t("Change appearance"), Self::appearance_items(cx)),
                (
                    crate::i18n::meaning(0x05c1_a270_adf3_cba8, "Snooze"),
                    self.thread_submenu_items(View::Snooze, session, cx),
                ),
                (
                    t("Auto-settle behavior"),
                    self.thread_submenu_items(View::AutoSettle, session, cx),
                ),
                (
                    group_title,
                    self.thread_submenu_items(View::Group, session, cx),
                ),
                (
                    t("Copy"),
                    self.thread_submenu_items(View::Copy, session, cx),
                ),
            ] {
                if !actions.iter().any(|item| item.title.as_ref() == parent) {
                    continue;
                }
                let stem = parent.trim_end_matches("...");
                if query.starts(stem) {
                    continue;
                }
                let prefix = if stem == parent {
                    format!("{stem}: ")
                } else {
                    format!("{} ", stem.trim_end())
                };
                for child in children {
                    let title = format!("{prefix}{}", child.title);
                    if top_level.contains(&title.as_str()) {
                        continue;
                    }
                    nested.push(Item {
                        terms: vec![title.clone()],
                        title: title.into(),
                        ..child
                    });
                }
            }
            searchable.push(Group {
                label: t("Suggestions"),
                items: nested,
            });
            searchable.push(Group {
                label: t("Threads"),
                items: self.thread_items(session, now),
            });
            searchable.push(Group {
                label: t("Projects"),
                items: self.project_items(session, "project", None, cx),
            });
            // `useCommandPaletteSettingsItems`: every setting, under "Settings".
            searchable.push(Group {
                label: t("Settings"),
                items: crate::settings::search_items(&session.server_settings)
                    .into_iter()
                    .map(|setting| {
                        let page = crate::settings::Page::from_path(&setting.to)
                            .unwrap_or(crate::settings::Page::General);
                        let shown = setting.title();
                        let mut terms = vec![
                            setting.title.clone(),
                            shown.to_string(),
                            page.label().to_owned(),
                        ];
                        terms.extend(setting.search_terms.iter().cloned());
                        Item {
                            key: format!("setting:{}", setting.id),
                            icon: ItemIcon::Lucide("settings"),
                            title: shown,
                            bold: None,
                            terms,
                            detail: Detail::Inline(page.label().to_owned()),
                            timestamp: None,
                            shortcut: None,
                            submenu: false,
                            secondary: setting.secondary,
                            disabled: false,
                            pin: None,
                            whole_name: false,
                            act: Act::Setting(setting),
                        }
                    })
                    .collect(),
            });
        }
        let (messages, phrases) = if actions_only {
            (Vec::new(), 0)
        } else {
            self.message_items(session, now)
        };
        let is_phrase = |item: &Item| messages[..phrases].iter().any(|row| row.key == item.key);
        let limit = |label: &str, threads: bool| match label {
            _ if label == t("Threads") => THREAD_LIMIT,
            _ if label == t("Suggestions") => SECONDARY_LIMIT,
            _ if threads && !actions_only => SECONDARY_LIMIT,
            _ => usize::MAX,
        };
        let mut groups = rank(session, searchable, &query, limit, is_phrase);
        // Words written as typed go before all but the rows they name in full.
        let mut shown = Vec::new();
        if phrases > 0 {
            for group in &mut groups {
                let items = std::mem::take(&mut group.items);
                let (named, rest) = items.into_iter().partition(|item| item.whole_name);
                group.items = rest;
                shown.push(Group {
                    label: group.label,
                    items: named,
                });
            }
        }
        let listed: std::collections::HashSet<String> = (shown.iter().chain(&groups))
            .flat_map(|group| group.items.iter().map(|item| item.key.clone()))
            .collect();
        let mut messages = messages;
        let others = messages.split_off(phrases);
        let in_messages = |mut items: Vec<Item>| {
            items.retain(|item| !listed.contains(&item.key));
            Group {
                label: t("In messages"),
                items,
            }
        };
        shown.push(in_messages(messages));
        shown.append(&mut groups);
        shown.push(in_messages(others));
        shown.retain(|group| !group.items.is_empty());
        (shown, actions_only)
    }

    fn items(&self, cx: &App) -> Vec<Item> {
        self.groups(cx)
            .0
            .into_iter()
            .flat_map(|group| group.items)
            .collect()
    }

    fn highlighted_index(&self, items: &[Item]) -> Option<usize> {
        if self.highlight_cleared && self.highlight.is_none() {
            return None;
        }
        self.highlight
            .as_ref()
            .and_then(|key| items.iter().position(|item| &item.key == key))
            .filter(|at| !items[*at].disabled)
            .or_else(|| items.iter().position(|item| !item.disabled))
    }

    fn open_picked(&mut self, thread: ThreadId, cx: &mut Context<Self>) {
        let typed = self.query(cx);
        let searched = Query::new(&typed).filter(|_| !typed.starts_with('>'));
        self.session.update(cx, |session, cx| {
            session.picked_for = searched.map(|query| query.picked());
            session.select_thread(thread, cx);
            session.picked_for = None;
        });
    }

    fn run(&mut self, item: Item, window: &mut Window, cx: &mut Context<Self>) {
        if item.disabled {
            return;
        }
        let focus_composer = match item.act {
            Act::OnThread(thread_id, act) => {
                let Some(focus) = thread_menu::run(&self.session, thread_id, act, cx) else {
                    return;
                };
                focus
            }
            Act::CopyReference => {
                if let Some(target) = &self.copy {
                    target.copy(cx);
                }
                false
            }
            Act::Open(view) => {
                self.set_view(view, window, cx);
                return;
            }
            Act::AddProject => {
                self.add_project(window, cx);
                return;
            }
            Act::On(server) => {
                self.on = Some(server);
                if self.view == View::AddMachine {
                    self.set_view(View::AddProject, window, cx);
                }
                cx.notify();
                return;
            }
            Act::BrowseLocal => {
                let session = self.session.read(cx);
                let machine = session.machine(self.adding_on(session));
                let base = machine.add_project_base_directory.clone();
                self.push_view(
                    View::Browse,
                    add_project::initial_query(base.as_deref()),
                    window,
                    cx,
                );
                return;
            }
            Act::BrowseUp => {
                let query = self.query(cx);
                if let Some(parent) = add_project::parent_path(add_project::directory_path(&query))
                {
                    let own = self.found.as_ref().map_or("", |found| &found.folder);
                    self.browse_to(format!("{parent}{own}"), window, cx);
                }
                return;
            }
            Act::BrowseInto(name) => {
                let query = self.query(cx);
                let directory = add_project::directory_path(&query).to_owned();
                let to = match &self.found {
                    Some(found) if found.folder == name => format!("{directory}{name}"),
                    Some(found) => format!("{directory}{name}/{}", found.folder),
                    None => format!("{directory}{name}/"),
                };
                self.browse_to(to, window, cx);
                return;
            }
            Act::CloneFrom(at) => {
                let session = self.session.read(cx);
                let hosts = self.clone_hosts(session.machine(self.adding_on(session)));
                let (kind, label) = match at.checked_sub(1).and_then(|at| hosts.into_iter().nth(at))
                {
                    Some((kind, label, _)) => (kind, label),
                    None => ("url".to_owned(), String::new()),
                };
                self.source = Some(Source { kind, label });
                self.set_view(View::Repository, window, cx);
                return;
            }
            Act::ExistingProject => {
                self.back(window, cx);
                if self.view != View::AddProject {
                    self.add_project(window, cx);
                }
                return;
            }
            Act::NewThread(project) => {
                self.session
                    .update(cx, |session, cx| session.start_draft(project, cx));
                true
            }
            Act::NewScratch => {
                self.session.update(cx, Session::start_scratch);
                true
            }
            Act::Triage => {
                self.session.update(cx, Session::start_triage);
                false
            }
            Act::LinkPullRequest(thread) => {
                cx.emit(PaletteEvent::LinkPullRequest(thread));
                return;
            }
            Act::OpenFile(path) if self.picking_icon().is_some() => {
                if !self.finder_waits() {
                    cx.emit(PaletteEvent::PickIcon(path));
                }
                return;
            }
            Act::OpenFile(path) => {
                cx.emit(PaletteEvent::OpenFile { path, line: None });
                return;
            }
            Act::Panel(surface) => {
                cx.emit(PaletteEvent::OpenPanel(surface));
                return;
            }
            Act::Thread(thread) => {
                self.open_picked(thread, cx);
                true
            }
            Act::Message(thread, find) => {
                self.open_picked(thread, cx);
                cx.emit(PaletteEvent::FindInThread(find));
                return;
            }
            Act::Project(project) => {
                self.session
                    .update(cx, |session, cx| session.open_project(project, cx));
                true
            }
            Act::Theme(at) => {
                if let Some(card) = self.themes.get(at) {
                    crate::settings::use_theme(card, cx);
                }
                false
            }
            Act::ToggleThemeEditor => {
                cx.emit(PaletteEvent::ToggleThemeEditor);
                return;
            }
            Act::CopyPromptLink(link) => {
                cx.write_to_clipboard(ClipboardItem::new_string(link));
                false
            }
            Act::Appearance(mode) => {
                crate::set_appearance_mode(mode, cx);
                false
            }
            Act::Setting(setting) => {
                setting.aim();
                let page = crate::settings::Page::from_path(&setting.to);
                let page = page.unwrap_or(crate::settings::Page::General);
                cx.emit(PaletteEvent::OpenSettings(page.path()));
                return;
            }
            Act::Settings(path) => {
                cx.emit(PaletteEvent::OpenSettings(path));
                return;
            }
            Act::Page(page) => {
                self.session.update(cx, |session, cx| {
                    if page == Page::Workflows {
                        cx.emit(crate::session::OpenWorkflowRuns);
                    }
                    session.open_page(page, cx);
                });
                false
            }
            Act::Find => {
                cx.emit(PaletteEvent::Close {
                    focus_composer: false,
                });
                // The palette gives the focus back first.
                window.defer(cx, |window, cx| {
                    window.dispatch_action(Box::new(crate::FindInThread), cx);
                });
                return;
            }
            Act::Usage => {
                self.session.update(cx, |_, cx| cx.emit(OpenUsage));
                false
            }
            Act::ProjectSettings(project) => {
                self.session
                    .update(cx, |_, cx| cx.emit(OpenProjectSettings(project)));
                false
            }
        };
        cx.emit(PaletteEvent::Close { focus_composer });
    }

    /// Runs a key on the palette; false when the search field keeps it.
    pub fn key(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.finding() {
            match key {
                "escape" => {
                    self.back(window, cx);
                    return true;
                }
                "enter" if self.view == View::Files && self.finder_waits() => return true,
                "backspace" => return false,
                _ if self.view == View::Contents => return self.contents_key(key, cx),
                _ => {}
            }
        }
        let items = self.items(cx);
        match key {
            "up" | "down" => {
                let Some(first) = items.iter().position(|item| !item.disabled) else {
                    return true;
                };
                let Some(at) = self.highlighted_index(&items) else {
                    // The first arrow after typing lands on the first row.
                    self.highlight_cleared = false;
                    self.highlight = Some(items[first].key.clone());
                    self.scroll_to(first, cx);
                    cx.notify();
                    return true;
                };
                let count = items.len();
                let mut next = at;
                for _ in 0..count {
                    next = if key == "down" {
                        (next + 1) % count
                    } else {
                        (next + count - 1) % count
                    };
                    if !items[next].disabled {
                        break;
                    }
                }
                self.highlight = Some(items[next].key.clone());
                self.scroll_to(next, cx);
                cx.notify();
            }
            "enter"
                if self.view == View::NewProject && self.highlighted_index(&items).is_none() =>
            {
                self.submit_new_project(cx);
            }
            "enter" if self.view == View::Repository => self.submit_repository(window, cx),
            "enter" if self.browsing(cx) && !self.browse_item_highlighted(&items) => {
                self.submit_browse(cx);
            }
            "tab" if self.browsing(cx) => {
                let query = self.query(cx);
                let directory = add_project::directory_path(&query).to_owned();
                let highlighted = self
                    .highlighted_index(&items)
                    .map(|at| items[at].act.clone());
                match highlighted {
                    Some(Act::BrowseUp | Act::BrowseInto(_)) => {
                        let item =
                            items[self.highlighted_index(&items).unwrap_or_default()].clone();
                        self.run(item, window, cx);
                    }
                    _ if self.found.is_some() => {}
                    _ => {
                        let (visible, _, _) = self.browse_entries(cx);
                        let visible: Vec<&Entry> = visible.iter().collect();
                        match add_project::tab_completion(&visible, add_project::leaf(&query)) {
                            Some((name, true)) => {
                                self.browse_to(format!("{directory}{name}/"), window, cx);
                            }
                            Some((name, false)) => {
                                self.browse_to(format!("{directory}{name}"), window, cx);
                            }
                            None => {}
                        }
                    }
                }
            }
            "enter" => {
                if let Some(at) = self
                    .highlighted_index(&items)
                    .or_else(|| items.iter().position(|item| !item.disabled))
                {
                    self.run(items[at].clone(), window, cx);
                }
            }
            "escape" => cx.emit(PaletteEvent::Close {
                focus_composer: false,
            }),
            "backspace" if !self.is_first() && self.query(cx).is_empty() => {
                self.back(window, cx);
            }
            _ => return false,
        }
        true
    }

    /// `scrollCommandPaletteRowIntoView`: the first item scrolls to the top.
    fn scroll_to(&self, item_index: usize, cx: &App) {
        if self.view == View::Files {
            self.reveal_file(item_index);
            return;
        }
        if item_index == 0 {
            self.scroll.set_offset(point(px(0.), px(0.)));
            return;
        }
        let mut row = 0;
        let mut seen = 0;
        for group in self.groups(cx).0 {
            row += 1;
            if item_index < seen + group.items.len() {
                self.scroll.scroll_to_item(row + item_index - seen);
                return;
            }
            seen += group.items.len();
            row += group.items.len();
        }
    }

    fn on_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        // mod+Enter submits the typed path or name even with a row highlighted.
        if event.keystroke.key == "enter"
            && modifiers.secondary(cx)
            && !modifiers.alt
            && !modifiers.shift
        {
            if self.view == View::NewProject {
                self.submit_new_project(cx);
                cx.stop_propagation();
            } else if self.view == View::Repository {
                self.submit_repository(window, cx);
                cx.stop_propagation();
            } else if self.browsing(cx) {
                self.submit_browse(cx);
                cx.stop_propagation();
            }
            return;
        }
        if modifiers.control || modifiers.alt || modifiers.platform || modifiers.shift {
            return;
        }
        // Held Escape repeats; only a fresh press steps back.
        let repeated = event.is_held && event.keystroke.key == "escape" && self.finding();
        if repeated || self.key(&event.keystroke.key, window, cx) {
            cx.stop_propagation();
        }
    }
}

/// The hosts a repository can be cloned from: kind, label, and how a repository is written.
const CLONE_HOSTS: [(&str, &str, &str); 8] = [
    ("github", "GitHub", "owner/repo"),
    ("gitlab", "GitLab", "group/project"),
    ("bitbucket", "Bitbucket", "workspace/repository"),
    ("azure-devops", "Azure DevOps", "project/repository"),
    ("forgejo", "Forgejo / Gitea", "owner/repo"),
    ("gitcafe", "GitCafe", "owner/repo"),
    ("cursor-origin", "Cursor Origin", "owner/repo"),
    ("tanstack-source", "TanStack Source", "owner/repo"),
];

fn repository_hint(kind: &str) -> &'static str {
    let host = CLONE_HOSTS.iter().find(|(host, ..)| *host == kind);
    host.map_or(t("URL"), |(_, _, hint)| hint)
}

/// The other groups the thread can join (`joinableGroups`).
/// The open thread's menu as rows (`useCommandPaletteThreadActions`), or one of its submenus.
/// Rename and the project's settings have no row; sharing has its own.
fn menu_rows(session: &Session, thread: &ThreadShell, of: Option<View>, cx: &App) -> Vec<Item> {
    let (items, entries) = thread_menu::header_items(session, thread, cx);
    let view = |id: &str| match id {
        "snooze" => Some(View::Snooze),
        "groups" => Some(View::Group),
        "auto-settle" => Some(View::AutoSettle),
        "copy" => Some(View::Copy),
        _ => None,
    };
    let shown = match of {
        None => items,
        Some(of) => {
            let parent = items.into_iter().find(|item| view(&item.id) == Some(of));
            let Some(parent) = parent else {
                return Vec::new();
            };
            let lock = |child: crate::context_menu::Item| {
                let disabled = child.disabled || parent.disabled;
                child.disabled(disabled)
            };
            parent.children.into_iter().map(lock).collect()
        }
    };
    let mut entries: HashMap<SharedString, thread_menu::Entry> = entries.into_iter().collect();
    (shown.into_iter())
        .filter(|item| {
            !matches!(
                item.id.as_ref(),
                "rename" | "project-settings" | "share-guest"
            )
        })
        .filter_map(|item| {
            let act = match (view(&item.id), entries.remove(&item.id)) {
                (Some(view), _) => Act::Open(view),
                (None, Some(thread_menu::Entry::Act(act))) => Act::OnThread(thread.id.clone(), act),
                (None, _) => return None,
            };
            let shortcut = thread_menu::action_shortcut(&item.id);
            Some(Item {
                key: format!("thread-action:{}", item.id),
                icon: item.icon.map_or(ItemIcon::None, ItemIcon::Lucide),
                terms: vec![item.label.to_string()],
                title: item.label,
                bold: None,
                detail: match (item.checked, item.detail) {
                    (Some(true), _) => Detail::Checked,
                    (_, Some(detail)) if shortcut.is_none() => Detail::Inline(detail.to_string()),
                    _ => Detail::None,
                },
                timestamp: None,
                shortcut: shortcut.and_then(|(command, default)| {
                    crate::keybindings::shortcut(command, default, cx)
                }),
                submenu: matches!(act, Act::Open(_)),
                secondary: false,
                disabled: item.disabled,
                pin: None,
                whole_name: false,
                act,
            })
        })
        .collect()
}

fn group_label(thread: &ThreadShell) -> &'static str {
    if crate::thread_list::group(thread).is_some() {
        t("Move to group")
    } else {
        t("Add to group")
    }
}

/// A row with an icon, title, search terms and an optional inline description.
/// `resolveThreadStatusPill`: a thread's status, its colour and its dot's.
fn status_pill(
    session: &Session,
    thread: &ThreadShell,
    theme: &Theme,
) -> Option<(&'static str, Hsla, Hsla)> {
    use t3_client::status::ThreadIndicator;
    let tone = |light: u32, dot: u32, dark: u32, alpha: f32| {
        let hex = |hex: u32| Hsla::from(gpui_kit::rgb(hex));
        if theme.is_dark() {
            (hex(dark).opacity(alpha), hex(dark).opacity(alpha))
        } else {
            (hex(light), hex(dot))
        }
    };
    let muted = theme.sidebar_muted_foreground;
    let working = || tone(0x00_84_d1, 0x00_a6_f4, 0x74_d4_ff, 0.8);
    let flag = |name: &str| thread.extra.get(name) == Some(&Value::Bool(true));
    let indicator = session.shell.family.indicator(thread);
    let active = matches!(
        indicator,
        ThreadIndicator::Working | ThreadIndicator::Preparing | ThreadIndicator::Waiting
    );
    let away = match session.machine(thread.server).status {
        _ if !active => None,
        ConnectionStatus::Connected { .. } => None,
        ConnectionStatus::Connecting => Some(t("Connecting")),
        ConnectionStatus::Reconnecting { .. } => Some(t("Reconnecting")),
        _ => Some(t("Offline")),
    };
    let plan_ready = flag("hasActionableProposedPlan")
        && thread.extra.get("interactionMode").and_then(Value::as_str) == Some("plan");
    let (label, (ink, dot)) = match indicator {
        ThreadIndicator::Approval => (
            t("Pending Approval"),
            tone(0xe1_71_00, 0xfe_9a_00, 0xff_d2_30, 0.9),
        ),
        ThreadIndicator::Input => (
            t("Awaiting Input"),
            tone(0x4f_39_f6, 0x61_5f_ff, 0xa3_b3_ff, 0.9),
        ),
        ThreadIndicator::Request => {
            let ink = crate::guest_share::ink(theme);
            (t("Guest Request"), (ink, ink))
        }
        _ if away.is_some() => (away.unwrap_or_default(), (muted, muted)),
        ThreadIndicator::Waiting => (t("Waiting"), (muted, muted)),
        ThreadIndicator::Working
            if !matches!(thread.status, ThreadStatus::Queued | ThreadStatus::Starting) =>
        {
            (t("Working"), working())
        }
        ThreadIndicator::Working | ThreadIndicator::Preparing => (t("Connecting"), working()),
        ThreadIndicator::Failed | ThreadIndicator::Limited => {
            (t("Failed"), tone(0xe7_00_0b, 0xfb_2c_36, 0xff_a2_a2, 0.9))
        }
        _ if plan_ready => (
            t("Plan Ready"),
            tone(0x7f_22_fe, 0x8e_51_ff, 0xc4_b4_ff, 0.9),
        ),
        ThreadIndicator::Done => (
            t("Completed"),
            tone(0x00_99_66, 0x00_bc_7d, 0x5e_e9_b5, 0.9),
        ),
        ThreadIndicator::Idle => return None,
    };
    Some((label, ink, dot))
}

fn plain_item(
    key: &str,
    icon_name: &'static str,
    title: &str,
    terms: &[&str],
    description: Option<&str>,
    act: Act,
) -> Item {
    let mut all_terms = vec![title.to_owned()];
    all_terms.extend(terms.iter().map(|term| (*term).to_owned()));
    Item {
        key: key.to_owned(),
        icon: ItemIcon::Lucide(icon_name),
        title: title.to_owned().into(),
        bold: None,
        terms: all_terms,
        detail: description.map_or(Detail::None, |text| Detail::Inline(text.to_owned())),
        timestamp: None,
        shortcut: None,
        submenu: false,
        secondary: false,
        disabled: false,
        pin: None,
        whole_name: false,
        act,
    }
}

/// `filterSearchableThreads`.
pub(crate) fn searchable(thread: &ThreadShell) -> bool {
    let extra = |name: &str| thread.extra.get(name).filter(|value| !value.is_null());
    thread.archived_at.is_none()
        && thread.deleted_at.is_none()
        && thread.is_listed()
        && extra("delegatedFrom").is_none()
        && extra("handoff")
            .and_then(|handoff| handoff.get("state"))
            .and_then(Value::as_str)
            != Some("departed")
}

/// `searchThreadList`: the threads of a list whose names match, best first.
pub fn rank_names(session: &Session, threads: Vec<ThreadId>, typed: &str) -> Vec<ThreadId> {
    /// Keeps the list bounded when a query matches a large project's name.
    const LIMIT: usize = 50;
    let Some(query) = Query::new(typed).map(Query::without_picks) else {
        return Vec::new();
    };
    let now = crate::time::now_ms();
    let several = session.has_several_machines();
    let ranked = search::rank(&[threads], |id, typos| {
        let thread = session.shell.threads.get(id)?;
        let project = project_title(session, thread);
        let place = several.then(|| location(session, thread.server).1);
        let place = place.as_deref();
        search::score_thread(&query, thread, project, place, now, typos).map(|m| (m, false))
    });
    let items = ranked.into_iter().flat_map(|group| group.items);
    items.map(|(id, _)| id).take(LIMIT).collect()
}

/// The thread's pull request and its color, where the search names it.
pub fn named_pull_request(
    session: &Session,
    thread: &ThreadShell,
    typed: &str,
    theme: &Theme,
) -> Option<gpui_kit::Div> {
    let query = Query::new(typed)?;
    search::names_pull_request(&query, thread)
        .then(|| pull_request_number(session, thread, theme))?
}

fn pull_request_number(
    session: &Session,
    thread: &ThreadShell,
    theme: &Theme,
) -> Option<gpui_kit::Div> {
    let pr = session.pr_badge(thread, true, theme)?;
    let settled = thread.settled_override.as_deref() == Some("settled");
    let tone = if settled {
        theme.secondary_label
    } else {
        pr.tone
    };
    Some(
        div()
            .flex()
            .items_center()
            .gap(dp(2.))
            .text_xs()
            .text_color(tone)
            .child(icon(pr.glyph, dp(12.), tone))
            .child(pr.text),
    )
}

/// `ThreadSearchMatchExcerpt` and `SearchMatchHintLine`: why a row matched.
pub fn hint_line(hint: &search::Hint, theme: &Theme) -> gpui_kit::Div {
    let start = hint.label.len() + 2;
    let marked = hint.ranges.iter().map(|range| {
        let mark = HighlightStyle {
            color: Some(theme.foreground),
            font_weight: Some(FontWeight::SEMIBOLD),
            ..Default::default()
        };
        (start + range.start..start + range.end, mark)
    });
    let label = HighlightStyle {
        color: Some(match hint.message {
            Some(true) => theme.info_foreground,
            Some(false) => theme.success_foreground,
            None => theme.muted_foreground.opacity(0.7),
        }),
        ..Default::default()
    };
    div()
        .truncate()
        .text_xs()
        .line_height(dp(16.))
        .text_color(theme.muted_foreground.opacity(0.85))
        .child(
            StyledText::new(format!("{}: {}", hint.label, hint.text))
                .with_highlights(std::iter::once((0..start - 1, label)).chain(marked)),
        )
}

/// `threadRecentUse`: the later of the user's last message and the last open.
pub(crate) fn recent_use(thread: &ThreadShell) -> i64 {
    let field = |name: &str| thread.extra.get(name).and_then(Value::as_str);
    let activity = field("latestUserAuthoredMessageAt")
        .or_else(|| field("latestUserMessageAt"))
        .unwrap_or(&thread.created_at);
    let activity = crate::time::parse_iso_ms(activity).unwrap_or(0);
    let opened = thread
        .extra
        .get("opens")
        .and_then(|opens| opens.get("openedAt"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    activity.max(opened)
}

/// The name of a thread's project, unless it is the one for threads without a project.
fn project_title<'a>(session: &'a Session, thread: &ThreadShell) -> Option<&'a str> {
    let machine = session.machine(thread.server);
    (session.shell.projects.iter())
        .find(|project| project.id == thread.project_id)
        .filter(|project| !machine.is_scratch_project(project))
        .map(|project| project.title.as_str())
}

/// The groups that match, best first, each cut to its limit (`filterCommandPaletteGroups`).
fn rank(
    session: &Session,
    groups: Vec<Group>,
    query: &Query,
    limit: impl Fn(&str, bool) -> usize,
    in_messages: impl Fn(&Item) -> bool,
) -> Vec<Group> {
    let now = crate::time::now_ms();
    let several = session.has_several_machines();
    let (labels, items): (Vec<&'static str>, Vec<Vec<Item>>) = groups
        .into_iter()
        .map(|group| (group.label, group.items))
        .unzip();
    let ranked = search::rank(&items, |item, typos| {
        let found = match &item.detail {
            Detail::Thread { .. } => {
                let Act::Thread(id) = &item.act else {
                    return None;
                };
                let thread = session.shell.threads.get(id)?;
                let project = project_title(session, thread);
                let place = several.then(|| location(session, thread.server).1);
                search::score_thread(query, thread, project, place.as_deref(), now, typos)
            }
            _ => search::score_terms(query, &item.terms, typos),
        };
        found.map(|found| (found, item.secondary))
    });
    let threads_match = ranked
        .iter()
        .any(|group| labels[group.group] == t("Threads"));
    ranked
        .into_iter()
        .map(|group| {
            let label = labels[group.group];
            let items = (group.items.into_iter())
                .filter_map(|(mut item, found)| {
                    item.whole_name = !item.secondary && found.is_whole_name();
                    (item.whole_name || !in_messages(&item)).then_some((item, found))
                })
                .take(limit(label, threads_match));
            Group {
                label,
                items: items
                    .map(|(mut item, found)| {
                        if let Detail::Thread { hint, names_pr, .. } = &mut item.detail
                            && let Act::Thread(id) = &item.act
                        {
                            *hint = found.hint;
                            *names_pr = (session.shell.threads.get(id))
                                .is_some_and(|thread| search::names_pull_request(query, thread));
                        }
                        item
                    })
                    .collect(),
            }
        })
        .collect()
}

/// `Kbd`: a 20px key cap.
fn kbd(content: impl IntoElement, background: Hsla, color: Hsla) -> gpui_kit::Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .h(dp(20.))
        .min_w(dp(20.))
        .px_1()
        .rounded(dp(4.))
        .bg(background)
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .text_color(color)
        .child(content)
}

/// `CommandPaletteMetaDot`.
fn meta_dot(theme: &Theme) -> gpui_kit::Div {
    div()
        .flex_none()
        .text_color(theme.muted_foreground.opacity(0.5))
        .child("·")
}

impl Palette {
    fn detail(&self, item: &Item, theme: &Theme, cx: &App) -> Option<AnyElement> {
        let meta = theme.muted_foreground.opacity(0.7);
        match &item.detail {
            Detail::Thread {
                project,
                project_title,
                server,
                branch,
                worktree,
                provider,
                current,
                hint,
                ..
            } => {
                let session = self.session.read(cx);
                if let Some(hint) = hint {
                    // `ThreadRowContext`: where it is, unless the line below says so.
                    let place =
                        (session.has_several_machines()).then(|| location(session, *server).1);
                    let context: Vec<String> = [project_title.clone(), place]
                        .into_iter()
                        .flatten()
                        .filter(|part| *part != hint.text)
                        .collect();
                    return (!context.is_empty()).then(|| {
                        div()
                            .flex_none()
                            .max_w(relative(0.45))
                            .truncate()
                            .text_xs()
                            .text_color(meta)
                            .child(context.join(" · "))
                            .into_any_element()
                    });
                }
                let project_shell = project.as_ref().and_then(|id| {
                    session
                        .shell
                        .projects
                        .iter()
                        .find(|project| &project.id == id)
                });
                let mut parts: Vec<AnyElement> = Vec::new();
                parts.push(
                    div()
                        .flex()
                        .min_w_0()
                        .items_center()
                        .gap_1()
                        .when_some(project_title.clone(), |row, title| {
                            row.child(project_icon(project_shell, &title, dp(12.), theme))
                                .child(div().min_w_0().truncate().child(title))
                                .child(meta_dot(theme))
                        })
                        .child(div().flex_none().child(location(session, *server).1))
                        .into_any_element(),
                );
                if let Some(branch) = branch.clone() {
                    parts.push(meta_dot(theme).into_any_element());
                    parts.push(
                        div()
                            .flex()
                            .min_w_0()
                            .items_center()
                            .gap_1()
                            .child(icon(
                                if *worktree { "folder-git-2" } else { "folder" },
                                dp(12.),
                                meta,
                            ))
                            .child(crate::ui::middle_truncate(branch))
                            .into_any_element(),
                    );
                }
                parts.push(meta_dot(theme).into_any_element());
                parts.push(
                    div()
                        .flex_none()
                        .opacity(0.7)
                        .child(provider_icon(
                            provider,
                            session.machine(*server),
                            dp(12.),
                            theme,
                        ))
                        .into_any_element(),
                );
                if *current {
                    parts.push(meta_dot(theme).into_any_element());
                    parts.push(
                        div()
                            .flex_none()
                            .child(t("Current thread"))
                            .into_any_element(),
                    );
                }
                Some(
                    div()
                        .flex()
                        .flex_none()
                        .max_w(relative(0.45))
                        .min_w_0()
                        .overflow_hidden()
                        .items_center()
                        .gap_1()
                        .text_xs()
                        .text_color(meta)
                        .children(parts)
                        .into_any_element(),
                )
            }
            _ => None,
        }
    }

    /// `ThreadRowLeadingStatus` before a thread's title and `ThreadRowTrailingStatus` after it.
    fn thread_marks(
        &self,
        id: &ThreadId,
        detail: &Detail,
        theme: &Theme,
        cx: &App,
    ) -> (Option<AnyElement>, Option<AnyElement>) {
        let session = self.session.read(cx);
        let Some(thread) = session.shell.threads.get(id) else {
            return (None, None);
        };
        let marks = || div().flex().flex_none().items_center().gap(dp(6.));
        let pr = session.current_pr_mark(thread, theme);
        let status = status_pill(session, thread, theme);
        let leading = (pr.is_some() || status.is_some()).then(|| {
            marks()
                .children(pr.map(|(glyph, tone)| icon(glyph, dp(12.), tone)))
                .children(status.map(|(label, ink, dot)| {
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .text_size(dp(10.))
                        .text_color(ink)
                        .child(div().size(dp(6.)).rounded_full().bg(dot))
                        .child(label)
                }))
                .into_any_element()
        });
        let names_pr = matches!(detail, Detail::Thread { names_pr: true, .. });
        let number = names_pr
            .then(|| pull_request_number(session, thread, theme))
            .flatten();
        let machine = (thread.server != session.primary().key).then(|| {
            let machine = session.machine(thread.server);
            div()
                .id(SharedString::from(format!("palette-machine-{id}")))
                .child(icon(
                    machine.icon(),
                    dp(12.),
                    theme.muted_foreground.opacity(0.6),
                ))
                .tip(machine.saved.label.clone())
        });
        let trailing = (number.is_some() || machine.is_some()).then(|| {
            marks()
                .children(number)
                .children(machine)
                .into_any_element()
        });
        (leading, trailing)
    }

    fn row(
        &self,
        item: &Item,
        index: usize,
        active: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let meta = theme.muted_foreground.opacity(0.7);
        let item_icon = match &item.icon {
            ItemIcon::Lucide(name) => {
                icon(name, dp(16.), theme.muted_foreground).into_any_element()
            }
            ItemIcon::Project(id) => {
                let session = self.session.read(cx);
                let project = session
                    .shell
                    .projects
                    .iter()
                    .find(|project| &project.id == id);
                project_icon(project, &item.title, dp(16.), theme)
            }
            ItemIcon::File(path) => crate::file_icons::entry_icon(path, dp(16.), theme),
            ItemIcon::Picture(key, path) => {
                let picture = crate::project_icon::picture(key).map(|image| {
                    gpui_kit::img(gpui_kit::ImageSource::Image(image))
                        .max_w(dp(32.))
                        .max_h(dp(32.))
                        .rounded(dp(4.))
                        .into_any_element()
                });
                div()
                    .flex()
                    .size(dp(32.))
                    .items_center()
                    .justify_center()
                    .child(
                        picture
                            .unwrap_or_else(|| crate::file_icons::entry_icon(path, dp(16.), theme)),
                    )
                    .into_any_element()
            }
            ItemIcon::Host(kind) => crate::ui::host_mark(kind, dp(16.), theme.muted_foreground),
            ItemIcon::None => div().into_any_element(),
        };
        let has_icon = !matches!(item.icon, ItemIcon::None);
        let pictured = matches!(item.icon, ItemIcon::Picture(..));
        let inline = match &item.detail {
            Detail::Theme { at, .. } => match self.themes[*at].modes()[..] {
                [Appearance::Light] => Some(t("For light mode").to_owned()),
                [Appearance::Dark] => Some(t("For dark mode").to_owned()),
                _ => None,
            },
            Detail::Inline(text) if !item.disabled => Some(text.clone()),
            _ => None,
        };
        // `HighlightedFuzzyText`.
        let marked = |text: SharedString, marks: &[std::ops::Range<usize>]| {
            let mark = HighlightStyle {
                color: Some(theme.foreground),
                font_weight: Some(FontWeight::SEMIBOLD),
                ..Default::default()
            };
            StyledText::new(text)
                .with_highlights(marks.iter().map(|range| (range.clone(), mark)))
                .into_any_element()
        };
        let inline = inline.map(IntoElement::into_any_element);
        let inline = match &item.detail {
            Detail::File { path, marks, .. } => Some(marked(path.clone().into(), marks)),
            _ => inline,
        };
        let searched = matches!(item.detail, Detail::File { searched: true, .. });
        let inline = inline.map(|text| {
            div()
                .flex_none()
                .max_w(relative(0.45))
                .min_w_0()
                .truncate()
                .text_xs()
                .text_color(if searched {
                    theme.muted_foreground
                } else {
                    meta
                })
                .child(text)
        });
        let title: AnyElement = match (&item.detail, &item.bold) {
            (Detail::File { name, .. }, _) => marked(item.title.clone(), name),
            (_, Some(range)) => StyledText::new(item.title.clone())
                .with_highlights(vec![(
                    range.clone(),
                    HighlightStyle {
                        font_weight: Some(FontWeight::SEMIBOLD),
                        ..Default::default()
                    },
                )])
                .into_any_element(),
            (_, None) => item.title.clone().into_any_element(),
        };
        let place = match &item.detail {
            Detail::Location { server, .. } => location(self.session.read(cx), *server),
            _ => Default::default(),
        };
        let below = match &item.detail {
            Detail::Thread {
                hint: Some(hint), ..
            } => Some(hint_line(hint, theme)),
            Detail::Machines(places) => Some(
                div()
                    .truncate()
                    .text_xs()
                    .line_height(dp(16.))
                    .text_color(meta)
                    .child(places.clone()),
            ),
            Detail::Location { current, root, .. } => Some(
                div()
                    .flex()
                    .min_w_0()
                    .items_center()
                    .gap_1()
                    .text_xs()
                    .line_height(dp(16.))
                    .text_color(meta)
                    .when(*current, |row| {
                        row.child(
                            div()
                                .flex_none()
                                .child(crate::i18n::meaning(0xf844_c41f_ac2d_339c, "Current")),
                        )
                        .child(meta_dot(theme))
                    })
                    .children(place.0.map(|name| icon(name, dp(12.), meta)))
                    .child(div().flex_none().child(place.1))
                    .child(meta_dot(theme))
                    .child(div().flex_1().min_w_0().truncate().child(root.clone())),
            ),
            Detail::Setup { about, .. } => Some(
                div()
                    .text_xs()
                    .line_height(dp(16.))
                    .text_color(meta)
                    .child(about.clone()),
            ),
            // A disabled row's description says why; keep all of it.
            Detail::Inline(text) if item.disabled => Some(
                div()
                    .text_xs()
                    .line_height(dp(16.))
                    .text_color(meta)
                    .child(text.clone()),
            ),
            _ => None,
        };
        let (leading, trailing) = match &item.act {
            Act::Thread(id) | Act::Message(id, _) => self.thread_marks(id, &item.detail, theme, cx),
            _ => (None, None),
        };
        let key = item.key.clone();
        let run = item.clone();
        div()
            .id(("palette-item", index))
            .group("palette-item")
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .min_h(dp(32.))
            .px_2()
            .py(dp(6.))
            .rounded(radius())
            .when(item.disabled, |row| row.opacity(0.64))
            .when(!item.disabled, |row| {
                row.cursor_pointer()
                    .when(active, |row| row.bg(theme.accent))
                    .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                        if *hovered && this.highlight.as_ref() != Some(&key) {
                            this.highlight_cleared = false;
                            this.highlight = Some(key.clone());
                            cx.notify();
                        }
                    }))
                    .on_click(
                        cx.listener(move |this, _, window, cx| this.run(run.clone(), window, cx)),
                    )
            })
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .when(pictured, Styled::items_center)
                    // The empty icon column keeps its gap.
                    .when(!has_icon, Styled::pl_2)
                    .when(has_icon, |row| {
                        row.child(
                            div()
                                .flex()
                                .flex_none()
                                .items_center()
                                .h(dp(if pictured { 32. } else { 20. }))
                                .child(item_icon),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .flex()
                                    .min_w_0()
                                    .items_center()
                                    .gap(dp(6.))
                                    .h(dp(20.))
                                    .text_sm()
                                    .text_color(if searched {
                                        theme.muted_foreground
                                    } else {
                                        theme.foreground
                                    })
                                    .children(leading)
                                    .child(div().min_w_0().truncate().child(title))
                                    .children(inline)
                                    .children(self.detail(item, theme, cx)),
                            )
                            .children(below),
                    ),
            )
            .when_some(
                match &item.detail {
                    Detail::Setup { hint, .. } => Some(hint.clone()),
                    _ => None,
                },
                |row, hint| {
                    let hover = theme
                        .warning
                        .opacity(if theme.is_dark() { 0.24 } else { 0.16 });
                    row.child(
                        div()
                            .id(("palette-setup", index))
                            .flex()
                            .flex_none()
                            .items_center()
                            .ml_auto()
                            .h(dp(20.))
                            .px(dp(5.))
                            .rounded(dp(4.))
                            .border_1()
                            .border_color(theme.warning.opacity(0.32))
                            .bg(theme.warning.opacity(0.08))
                            .text_size(dp(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.warning_foreground)
                            .cursor_pointer()
                            .hover(move |style| style.bg(hover))
                            .child(t("Setup Required"))
                            .tip(hint)
                            .on_click(cx.listener(|_, _, _, cx| {
                                cx.emit(PaletteEvent::OpenSettings("/settings/source-control"));
                            })),
                    )
                },
            )
            .when(matches!(item.detail, Detail::Checked), |row| {
                row.child(div().flex_none().ml_auto().child(icon(
                    "check",
                    dp(16.),
                    theme.muted_foreground.opacity(0.7),
                )))
            })
            .when_some(
                match &item.detail {
                    Detail::Theme { at, current } => Some((&self.themes[*at], *current)),
                    _ => None,
                },
                |row, (card, current)| {
                    row.child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap_2()
                            .text_xs()
                            .text_color(meta)
                            .when(current, |end| {
                                end.child(crate::i18n::meaning(0x02c3_40f8_d0bb_7649, "Current"))
                            })
                            .child(
                                div().flex().items_center().gap_1().children(
                                    card.modes().into_iter().map(|mode| card.dot(mode, cx)),
                                ),
                            ),
                    )
                },
            )
            .when(matches!(item.detail, Detail::Current), |row| {
                row.child(
                    div()
                        .flex_none()
                        .text_xs()
                        .text_color(meta)
                        .child(crate::i18n::meaning(0x02c3_40f8_d0bb_7649, "Current")),
                )
            })
            .children(trailing)
            .children(item.pin.clone().map(|pin| {
                let id = ("palette-pin", index);
                crate::ui::pin_button(
                    id,
                    "palette-item",
                    &item.title,
                    pin.pinned,
                    active,
                    theme,
                    cx,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.toggle_pin(&pin, cx);
                }))
            }))
            .when_some(item.timestamp.clone(), |row, stamp| {
                row.child(
                    crate::prefs::tabular(div())
                        .flex_none()
                        .min_w(dp(48.))
                        .flex()
                        .justify_end()
                        .text_xs()
                        .text_color(meta)
                        .child(stamp),
                )
            })
            .when_some(item.shortcut.clone(), |row, spec| {
                row.child(div().flex().flex_none().ml_auto().gap_1().children(
                    crate::keybindings::key_parts(&spec).into_iter().map(|key| {
                        kbd(key, theme.foreground.opacity(0.07), theme.muted_foreground)
                    }),
                ))
            })
            .when(item.submenu, |row| {
                row.child(div().flex_none().ml_auto().mr(dp(-2.)).child(icon(
                    "chevron-right",
                    dp(16.),
                    meta,
                )))
            })
            .into_any_element()
    }

    fn footer(
        &self,
        action: Option<&'static str>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let foreground = theme.foreground;
        // The system's dialog shows this computer's folders only.
        let browses = {
            let session = self.session.read(cx);
            self.browsing(cx) && self.adding_on(session) == session.primary().key
        };
        let elsewhere = (browses || self.picking_icon() == Some(true)).then(|| {
            let manager = if cfg!(target_os = "macos") {
                "Finder"
            } else {
                crate::i18n::meaning(0x3a04_6338_454e_5d36, "Files")
            };
            div()
                .id("palette-elsewhere")
                .px_2()
                .text_xs()
                .child(tr!("Open in {fileManager}", fileManager = manager))
                .when(self.creating, |link| link.opacity(0.64))
                .when(!self.creating, |link| {
                    link.cursor_pointer()
                        .hover(move |style| style.text_color(foreground))
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(if browses {
                                PaletteEvent::BrowseFolder
                            } else {
                                PaletteEvent::BrowseIcon
                            });
                        }))
                })
        });
        let key_bg = theme.foreground.opacity(0.08);
        let hint = |keys: Vec<AnyElement>, label: &'static str| {
            div()
                .flex()
                .items_center()
                .gap_1()
                .children(keys)
                .child(label)
        };
        let text_key =
            |label: &'static str| kbd(label, key_bg, theme.foreground).into_any_element();
        let arrow = |name: &'static str| {
            kbd(
                icon(name, dp(12.), theme.foreground),
                key_bg,
                theme.foreground,
            )
            .into_any_element()
        };
        div()
            .flex()
            .flex_none()
            .items_center()
            .justify_between()
            .gap_2()
            .px_4()
            .py(dp(10.))
            .border_t_1()
            .border_color(theme.foreground.opacity(0.07))
            .bg(theme.foreground.opacity(0.025))
            .rounded_b(radius_2xl() - px(1.))
            .text_sm()
            .line_height(dp(20.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.muted_foreground)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(hint(
                        vec![arrow("arrow-up"), arrow("arrow-down")],
                        t("Navigate"),
                    ))
                    .when_some(action, |row, action| {
                        row.child(hint(vec![text_key("Enter")], action))
                    })
                    .when(!self.is_first() && !self.finding(), |row| {
                        row.child(hint(vec![text_key("Backspace")], t("Back")))
                    })
                    .child(hint(
                        vec![text_key("Esc")],
                        if self.finding() && self.picking_icon().is_none() {
                            t("Back")
                        } else {
                            t("Close")
                        },
                    )),
            )
            .children(elsewhere)
            .when(self.messages.pending(), |footer| {
                footer.child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::NORMAL)
                        .child(t("Searching messages…")),
                )
            })
    }
}

impl Render for Palette {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let (groups, actions_only) = self.groups(cx);
        let items: Vec<Item> = groups
            .iter()
            .flat_map(|group| group.items.clone())
            .collect();
        let active = self.highlighted_index(&items);
        let viewport = window.viewport_size().height;
        // `sm:pt-[max(min(25vh,calc(90vh-26.25rem)),10vh)]`.
        let top = (viewport * 0.25)
            .min(viewport * 0.9 - dp(DIALOG_MAX_HEIGHT))
            .max(viewport * 0.1)
            .max(dp(16.));
        let dark = theme.is_dark();
        // Opened from the settings, the picker is a nested dialog, which has no backdrop.
        let nested = self.picking_icon().is_some();
        let backdrop = if nested {
            gpui_kit::transparent_black()
        } else {
            crate::ui::backdrop(&theme)
        };
        let border = if dark {
            gpui_kit::white().opacity(0.08)
        } else {
            theme.foreground.opacity(0.1)
        };
        let shadows = if dark {
            vec![
                BoxShadow {
                    color: gpui_kit::white().opacity(0.04),
                    offset: point(px(0.), px(1.)),
                    blur_radius: px(0.),
                    spread_radius: px(0.),
                    inset: true,
                },
                crate::ui::css_shadow(gpui_kit::black().opacity(0.9), 24., 72., -20.),
            ]
        } else {
            vec![crate::ui::css_shadow(
                gpui_kit::black().opacity(0.65),
                24.,
                64.,
                -24.,
            )]
        };

        let mut rows: Vec<AnyElement> = Vec::new();
        let mut index = 0;
        for (group_index, group) in groups.iter().enumerate() {
            if group.label.is_empty() {
                for item in &group.items {
                    rows.push(self.row(item, index, active == Some(index), &theme, cx));
                    index += 1;
                }
                continue;
            }
            rows.push(
                div()
                    .flex_none()
                    .when(group_index > 0, |label| label.pt(dp(6.)))
                    .child(
                        div()
                            .h(dp(28.))
                            .px_2()
                            .py(dp(6.))
                            .text_xs()
                            .line_height(dp(16.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.muted_foreground)
                            .child(self.group_name(group)),
                    )
                    .into_any_element(),
            );
            let count = group.items.len();
            let shown = if self.view == View::Files {
                self.files_on_screen(count)
            } else {
                0..count
            };
            if shown.start > 0 {
                rows.push(self.file_spacer(shown.start));
            }
            self.load_pictures(&group.items[shown.clone()], cx);
            for item in &group.items[shown.clone()] {
                let at = index + shown.start;
                rows.push(self.row(item, at, active == Some(at), &theme, cx));
                index += 1;
            }
            if shown.end < count {
                rows.push(self.file_spacer(count - shown.end));
            }
        }
        let browsing = self.browsing(cx);
        let will_create = browsing && self.will_create(&items, cx);
        let browse_highlighted = browsing && self.browse_item_highlighted(&items);
        let files_message = self.files_message(cx);
        let empty: &str = if self.view == View::Files {
            &files_message
        } else if self.found.is_some() {
            t("Choose a destination path and press Enter to clone.")
        } else if self.view == View::Repository {
            match &self.source {
                Some(source) if source.kind != "url" => {
                    t("Enter a repository path and press Enter to look it up.")
                }
                _ => t("Enter a Git clone URL and press Enter to continue."),
            }
        } else if will_create {
            t("Press Enter to create this folder and add it as a project.")
        } else if actions_only {
            t("No matching actions.")
        } else if self.messages.pending() {
            t("Searching thread messages…")
        } else if self.messages.failed() {
            t("Couldn't search thread messages.")
        } else {
            t("No matching commands, projects, or threads.")
        };
        // Above the list: why a folder can't be listed, or that it is loading.
        let browse_status = if !browsing {
            None
        } else if let Some(error) = (self.browse.error.clone())
            // Cloning makes the folders that are missing.
            .filter(|_| self.found.is_none())
        {
            Some(error)
        } else if self.browse.pending.is_some() && self.browse.listing.is_none() {
            Some(t("Loading folders...").to_owned())
        } else {
            None
        };
        let show_empty = rows.is_empty() && !(browsing && browse_status.is_some());
        let search_icon = if !self.is_first() && !self.finding() {
            div()
                .id("palette-back")
                .cursor_pointer()
                .on_click(cx.listener(|this, _, window, cx| this.back(window, cx)))
                .child(icon("arrow-left", dp(16.), theme.icon_muted))
                .into_any_element()
        } else if browsing {
            let glyph = if self.folder.is_some() {
                "folder"
            } else {
                "folder-plus"
            };
            icon(glyph, dp(16.), theme.icon_muted).into_any_element()
        } else {
            icon("search", dp(16.), theme.icon_muted).into_any_element()
        };
        let modifier = if cfg!(target_os = "macos") {
            "\u{2318}"
        } else {
            "Ctrl"
        };
        let refusal = self.refusal(cx);
        // `CommandPaletteSubmitButton`: Create / Add / Create & Add with its shortcut.
        let accessory = if self.view == View::NewProject {
            let highlighted = active.is_some();
            let label = if self.creating {
                t("Creating")
            } else {
                t("Create")
            };
            let enabled = !self.creating && !self.query(cx).trim().is_empty();
            Some((label, highlighted, enabled && refusal.is_none()))
        } else if browsing {
            let label = match (self.found.is_some(), will_create) {
                _ if self.folder.is_some() && self.creating => t("Saving…"),
                _ if self.folder.is_some() => t("Use folder"),
                (true, true) => t("Create & Clone"),
                (true, false) => t("Clone"),
                (false, true) => t("Create & Add"),
                (false, false) => t("Add"),
            };
            let enabled = !self.creating && refusal.is_none();
            Some((label, browse_highlighted, enabled))
        } else if self.view == View::Repository {
            let url = (self.source.as_ref()).is_some_and(|source| source.kind == "url");
            let enabled = !self.creating && !self.query(cx).trim().is_empty();
            Some((
                if url { t("Continue") } else { t("Lookup") },
                false,
                enabled,
            ))
        } else {
            None
        };
        let accessory = accessory.map(|(label, highlighted, enabled)| {
            let shortcut = if highlighted {
                format!("{modifier} Enter")
            } else {
                "Enter".to_owned()
            };
            let hover = if theme.is_dark() {
                theme.input.opacity(0.64)
            } else {
                theme.accent.opacity(0.5)
            };
            div()
                .id("palette-submit")
                .absolute()
                .right(dp(10.))
                .top(dp(5.))
                .flex()
                .items_center()
                .gap(dp(6.))
                .h(dp(24.))
                .px(dp(7.))
                .rounded(radius())
                .border_1()
                .border_color(theme.input)
                .bg(if theme.is_dark() {
                    theme.input.opacity(0.32)
                } else {
                    theme.popover
                })
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .when(!enabled, |button| button.opacity(0.64))
                .when_some(refusal.filter(|_| browsing), |button, reason| {
                    button.tip(reason)
                })
                .when(enabled, |button| {
                    button
                        .cursor_pointer()
                        .hover(move |style| style.bg(hover))
                        .on_mouse_down(gpui_kit::MouseButton::Left, |_, window, _| {
                            window.prevent_default();
                        })
                        .on_click(cx.listener(|this, _, window, cx| {
                            if this.view == View::NewProject {
                                this.submit_new_project(cx);
                            } else if this.view == View::Repository {
                                this.submit_repository(window, cx);
                            } else {
                                this.submit_browse(cx);
                            }
                        }))
                })
                .child(label)
                .child(
                    div()
                        .flex()
                        .mr(dp(-2.))
                        .gap_1()
                        .children(shortcut.split(' ').map(|key| {
                            kbd(
                                key.to_owned(),
                                theme.foreground.opacity(0.07),
                                theme.muted_foreground,
                            )
                        })),
                )
        });
        // `NewProjectSummary`.
        let summary = (self.view == View::NewProject).then(|| {
            let session = self.session.read(cx);
            let machine = session.machine(self.adding_on(session));
            let root = machine.new_projects_root.clone().unwrap_or_default();
            let several = self.machine_items(session, "new-project").len() > 1;
            let on = several.then(|| machine.saved.label.clone());
            let name = self.query(cx).trim().to_owned();
            let (title, description) = if name.is_empty() {
                (
                    t("New project").to_owned(),
                    match &on {
                        Some(environment) => {
                            tr!("Goes in {root} on {environment}", root, environment)
                        }
                        None => tr!("Goes in {root}", root),
                    },
                )
            } else {
                let path = format!(
                    "{}/{}",
                    root.trim_end_matches('/'),
                    add_project::folder_name(&name)
                );
                let creates = match &on {
                    Some(environment) => tr!("Creates {path} on {environment}", path, environment),
                    None => tr!("Creates {path}", path),
                };
                (name, creates)
            };
            (title, description)
        });
        let row = |glyph: AnyElement, title: String, about: String| {
            div()
                .flex()
                .items_center()
                .gap_2()
                .min_h(dp(32.))
                .px_2()
                .py(dp(6.))
                .child(glyph)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .child(div().truncate().text_sm().line_height(dp(20.)).child(title))
                        .child(
                            div()
                                .truncate()
                                .text_xs()
                                .line_height(dp(16.))
                                .text_color(theme.muted_foreground.opacity(0.85))
                                .child(about),
                        ),
                )
        };
        let summary = summary.map(|(title, about)| {
            let glyph = icon("folder-git-2", dp(16.), theme.muted_foreground);
            let row = row(glyph.into_any_element(), title, about);
            div().flex_none().p_2().pb_0().child(row)
        });
        // `RemoteRepositorySummary`.
        let summary = summary.or_else(|| {
            let found = self.found.as_ref()?;
            let kind = self.source.as_ref().map_or("url", |source| &source.kind);
            let glyph = match kind {
                "url" => icon("link", dp(16.), theme.muted_foreground).into_any_element(),
                kind => crate::ui::host_mark(kind, dp(16.), theme.muted_foreground),
            };
            let heading = div()
                .px_2()
                .py(dp(6.))
                .text_xs()
                .line_height(dp(16.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.muted_foreground)
                .child(t("Repository"));
            let row = row(glyph, found.title.clone(), found.address.clone());
            Some(div().flex_none().p_2().pb_0().child(heading).child(row))
        });
        let options = (self.view == View::Contents).then(|| self.search_options(&theme, cx));
        let contents = (self.view == View::Contents).then(|| self.contents(&theme, cx));
        let footer_action = if self.picking_icon().is_some() {
            Some(t("Select icon"))
        } else if self.finding() {
            Some(t("Open file"))
        } else if self.view == View::NewProject {
            Some(if active.is_none() {
                t("Create")
            } else {
                t("Select")
            })
        } else if browsing && !browse_highlighted {
            None
        } else {
            Some(t("Select"))
        };

        div()
            .id("command-palette")
            .absolute()
            .inset_0()
            .flex()
            .flex_col()
            .items_center()
            .px_4()
            .pt(top)
            .pb(viewport * 0.1)
            .bg(backdrop)
            .children((!nested).then(crate::ui::frost))
            .when(!self.leaving, |backdrop| {
                backdrop.occlude().on_mouse_down(
                    gpui_kit::MouseButton::Left,
                    cx.listener(|_, _, _, cx| {
                        cx.emit(PaletteEvent::Close {
                            focus_composer: false,
                        });
                    }),
                )
            })
            .child(
                div()
                    .id("command-palette-popup")
                    .flex()
                    .flex_col()
                    .w_full()
                    .max_w(dp(576.))
                    .max_h(dp(DIALOG_MAX_HEIGHT))
                    .when(contents.is_some(), |popup| popup.h(dp(DIALOG_MAX_HEIGHT)))
                    .rounded(radius_2xl())
                    .border_1()
                    .border_color(border)
                    // `dialog-glass` is background/80 over a 12px blur of the dimmed page, which is
                    // the background again; GPUI has no backdrop blur and paints shadows under
                    // translucent fills, so the surface is drawn opaque.
                    .bg(theme.background)
                    .shadow(shadows)
                    .text_color(theme.foreground)
                    .when(!self.leaving, |popup| {
                        popup.on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                    })
                    .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                        this.on_key(event, window, cx);
                    }))
                    .child(
                        div().flex_none().px_2().py(dp(6.)).child(
                            div()
                                .relative()
                                .h(dp(36.))
                                .pl(dp(33.))
                                .when(accessory.is_some(), |row| {
                                    let wide = will_create || browse_highlighted;
                                    row.pr(dp(if wide || self.folder.is_some() {
                                        152.
                                    } else {
                                        128.
                                    }))
                                })
                                .when(options.is_some(), |row| row.pr(dp(120.)))
                                .child(
                                    div()
                                        .absolute()
                                        .left(dp(10.))
                                        .top(dp(10.))
                                        .opacity(0.8)
                                        .child(search_icon),
                                )
                                .child(
                                    div().relative().top(px(1.5)).child(
                                        Input::new(&self.input)
                                            .appearance(false)
                                            .disabled(self.finding() && !self.has_target())
                                            .px_0()
                                            .h(dp(36.))
                                            .text_sm(),
                                    ),
                                )
                                .children(accessory)
                                .children(options),
                        ),
                    )
                    .children(summary)
                    .children(
                        (self.folder.as_ref())
                            .and_then(|folder| folder.error.clone())
                            .map(|error| {
                                div()
                                    .flex_none()
                                    .px_4()
                                    .py_3()
                                    .text_sm()
                                    .line_height(dp(20.))
                                    .text_color(theme.destructive)
                                    .child(error)
                            }),
                    )
                    .children(browse_status.map(|status| {
                        div()
                            .flex_none()
                            .px_4()
                            .py_3()
                            .text_sm()
                            .line_height(dp(20.))
                            .text_color(theme.muted_foreground)
                            .child(status)
                    }))
                    .child(if let Some(contents) = contents {
                        contents
                    } else if rows.is_empty() && !show_empty {
                        div().into_any_element()
                    } else if rows.is_empty() {
                        div()
                            .flex_none()
                            .py_10()
                            .text_center()
                            .text_sm()
                            .line_height(dp(20.))
                            .text_color(theme.muted_foreground)
                            .child(empty.to_owned())
                            .into_any_element()
                    } else {
                        // `CommandPanel`'s scroll area: the bar starts 8px down (`mt-2`).
                        div()
                            .group("command-palette-list-area")
                            .relative()
                            .flex()
                            .flex_col()
                            .flex_initial()
                            .min_h_0()
                            .child(
                                div()
                                    .id("command-palette-list")
                                    .flex()
                                    .flex_col()
                                    .flex_initial()
                                    .min_h_0()
                                    .max_h(if self.view == View::Files {
                                        dp(544.).min(viewport * 0.76)
                                    } else {
                                        dp(448.).min(viewport * 0.7)
                                    })
                                    .overflow_y_scroll()
                                    .track_scroll(&self.scroll)
                                    .px_2()
                                    .py_2()
                                    .rounded_t(dp(12.))
                                    .children(rows),
                            )
                            .child(crate::ui::scroll_fades(&self.scroll, 24., theme.background))
                            .child(
                                crate::ui::scrollbar(
                                    &self.scroll,
                                    "command-palette-list-area",
                                    &theme,
                                )
                                .top(dp(12.)),
                            )
                            .into_any_element()
                    })
                    .child(self.footer(footer_action, &theme, cx)),
            )
            .with_animation(
                if self.leaving {
                    "command-palette-leave"
                } else {
                    "command-palette-enter"
                },
                // Tailwind `ease-in-out`.
                Animation::new(MOTION).with_easing(crate::toast::cubic_bezier(0.4, 0., 0.2, 1.)),
                {
                    let leaving = self.leaving;
                    move |palette, delta| palette.opacity(if leaving { 1. - delta } else { delta })
                },
            )
    }
}
