//! Settings (`routes/_chat.settings*.tsx`): the `AppRouteModal` over the app, its section
//! navigation with search (`SettingsSidebarNav`), the breadcrumb header and the pages.

pub mod jump;
pub mod lock;
pub mod pages;
pub use pages::appearance::{Card as ThemeCard, cards as theme_cards, set_halves, use_theme};
pub use pages::color_picker::{hex_to_hsv, hsv_to_hex};
pub use pages::diagnostics::{bytes as bytes_text, tracked};
#[cfg(automation)]
pub use pages::scheduled_automation;
pub mod store;
mod value_source;
pub mod widgets;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Animation, AnimationExt as _, AnyElement, AppContext as _, Context, Entity, EventEmitter,
    FocusHandle, Focusable, FontWeight, InteractiveElement, IntoElement, KeyDownEvent,
    ParentElement, Render, ScrollHandle, SharedString, StatefulInteractiveElement, Styled,
    Subscription, Window, div, point, px,
};
use serde_json::{Value, json};
use t3_client::t3_protocol::shell::ServerKey;

use crate::i18n::{known, t};
use crate::palette::search::normalize;
use crate::prefs::dp;
use crate::session::Session;
use crate::session::machine::Machine;
use crate::theme::{Theme, radius, radius_2xl};
use crate::ui::Tipped as _;
use crate::ui::{icon, nav_icon, theme};
use widgets::{fade, nav_bg};

/// `AppRouteModal`'s popup transition (`duration-150`).
pub const MOTION: Duration = Duration::from_millis(150);

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Page {
    General,
    Appearance,
    Chat,
    Diffs,
    Keybindings,
    Voice,
    SnapShot,
    Providers,
    Tools,
    Threads,
    Browser,
    Devices,
    ScheduledTasks,
    Projects,
    SourceControl,
    Worktrees,
    Connections,
    Access,
    Secrets,
    Maintenance,
    Labs,
    About,
    Archived,
    Diagnostics,
    Licenses,
}

impl Page {
    pub const ALL: [Page; 25] = [
        Page::General,
        Page::Appearance,
        Page::Chat,
        Page::Diffs,
        Page::Keybindings,
        Page::Voice,
        Page::SnapShot,
        Page::Providers,
        Page::Tools,
        Page::Threads,
        Page::Browser,
        Page::Devices,
        Page::ScheduledTasks,
        Page::Projects,
        Page::SourceControl,
        Page::Worktrees,
        Page::Connections,
        Page::Access,
        Page::Secrets,
        Page::Maintenance,
        Page::Labs,
        Page::About,
        Page::Archived,
        Page::Diagnostics,
        Page::Licenses,
    ];

    pub fn path(self) -> &'static str {
        match self {
            Page::General => "/settings/general",
            Page::Appearance => "/settings/appearance",
            Page::Chat => "/settings/chat",
            Page::Diffs => "/settings/diffs",
            Page::Keybindings => "/settings/keybindings",
            Page::Voice => "/settings/voice",
            Page::SnapShot => "/settings/snap-shot",
            Page::Providers => "/settings/providers",
            Page::Tools => "/settings/tools",
            Page::Threads => "/settings/threads",
            Page::Browser => "/settings/browser",
            Page::Devices => "/settings/devices",
            Page::ScheduledTasks => "/settings/scheduled-tasks",
            Page::Projects => "/settings/projects",
            Page::SourceControl => "/settings/source-control",
            Page::Worktrees => "/settings/worktrees",
            Page::Connections => "/settings/connections",
            Page::Access => "/settings/access",
            Page::Secrets => "/settings/secrets",
            Page::Maintenance => "/settings/maintenance",
            Page::Labs => "/settings/labs",
            Page::About => "/settings/about",
            Page::Archived => "/settings/archived",
            Page::Diagnostics => "/settings/diagnostics",
            Page::Licenses => "/settings/open-source-licenses",
        }
    }

    /// `/settings/...`, including the renamed paths the route redirects (`beta`, `storage`,
    /// `integrations`).
    pub fn from_path(path: &str) -> Option<Page> {
        let path = path.trim_end_matches('/');
        match path {
            "/settings" | "/settings/" => Some(Page::General),
            "/settings/beta" => Some(Page::Labs),
            "/settings/storage" => Some(Page::Maintenance),
            "/settings/integrations" => Some(Page::Browser),
            _ => Page::ALL.into_iter().find(|page| page.path() == path),
        }
    }

    /// `SETTINGS_NAV_LABELS`.
    fn nav_label(self) -> &'static str {
        use crate::i18n::meaning;
        match self {
            Page::SourceControl => meaning(0xb9bb_3d50_5fb6_423f, "Source control & issues"),
            Page::Access => meaning(0xb583_3e5a_a46f_8faa, "Sharing & access"),
            _ => self.label(),
        }
    }

    /// `SETTINGS_SECTION_LABELS` plus the detail pages' breadcrumb labels.
    pub fn label(self) -> &'static str {
        match self {
            Page::General => t("General"),
            Page::Appearance => t("Appearance"),
            Page::Chat => t("Chat"),
            Page::Diffs => t("Diffs & pull requests"),
            Page::Keybindings => t("Keybindings"),
            Page::Voice => crate::i18n::meaning(0xc9fd_b65e_43b1_029c, "Voice"),
            Page::SnapShot => t("SnapShots"),
            Page::Providers => t("Providers"),
            Page::Tools => crate::i18n::meaning(0x6d09_4f19_f872_ffda, "Tools"),
            Page::Threads => t("Threads"),
            Page::Browser => t("Browser"),
            Page::Devices => t("Devices"),
            Page::ScheduledTasks => t("Scheduled tasks"),
            Page::Projects => t("Projects"),
            Page::SourceControl => t("Source control & issues"),
            Page::Worktrees => t("Worktrees"),
            Page::Connections => t("Environments"),
            Page::Access => t("Sharing & access"),
            Page::Secrets => t("Secrets"),
            Page::Maintenance => t("Maintenance"),
            Page::Labs => t("Labs"),
            Page::About => crate::i18n::meaning(0xb904_8fe2_22bb_7936, "About"),
            Page::Archived => crate::i18n::meaning(0x3da7_3251_e71a_30f9, "Archive"),
            Page::Diagnostics => t("Diagnostics"),
            Page::Licenses => t("Open source licenses"),
        }
    }

    /// `SETTINGS_SECTION_ICONS`.
    pub fn icon(self) -> &'static str {
        match self {
            Page::General => "settings-2",
            Page::Appearance => "palette",
            Page::Chat => "message-square-text",
            Page::Diffs => "file-diff",
            Page::Keybindings => "keyboard",
            Page::Voice => "mic",
            Page::SnapShot => "snap-shot",
            Page::Providers => "bot",
            Page::Tools => "plug",
            Page::Threads => "messages-square",
            Page::Browser => "globe",
            Page::Devices => "smartphone",
            Page::ScheduledTasks => "calendar-clock",
            Page::Projects => "panels-top-left",
            Page::SourceControl => "git-branch",
            Page::Worktrees => "folder-tree",
            Page::Connections => "server",
            Page::Access => "shield-check",
            Page::Secrets => "key-round",
            Page::Maintenance | Page::Diagnostics => "wrench",
            Page::Labs => "flask-conical",
            Page::About | Page::Licenses => "info",
            Page::Archived => "archive",
        }
    }

    /// `SETTINGS_DEVICE_ONLY_PATHS`: pages without the scope sentence.
    pub fn device_only(self) -> bool {
        matches!(
            self,
            Page::General
                | Page::Appearance
                | Page::Chat
                | Page::Diffs
                | Page::SnapShot
                | Page::Connections
                | Page::Access
                | Page::About
                | Page::Licenses
        )
    }

    /// Pages scoped to one environment (`singleEnvironment`).
    pub fn single_environment(self) -> bool {
        matches!(self, Page::Providers | Page::Secrets | Page::Tools)
    }

    /// `SETTINGS_DETAIL_PAGE_PARENTS`: the nav entry a detail page highlights.
    fn nav_page(self) -> Page {
        match self {
            Page::Diagnostics => Page::Maintenance,
            Page::Licenses => Page::About,
            page => page,
        }
    }
}

/// `PROJECT_SCOPED_SERVER_SETTING_KEYS` without the two kept per name.
const PROJECT_KEYS: [&str; 27] = [
    "worktreeCleanup",
    "defaultModelSelection",
    "defaultRuntimeMode",
    "defaultThreadEnvMode",
    "newWorktreesStartFromOrigin",
    "worktreeSubmodules",
    "defaultAutoPull",
    "defaultProjectScripts",
    "enableAgentBrowserAccess",
    "enableAgentDeviceAccess",
    "textGenerationModelSelection",
    "threadTitleInstructions",
    "sourceControlWriterModelSelection",
    "reviewGuideModelSelection",
    "reviewGuideInstructions",
    "sourceControlWritingStyle",
    "removeAgentCreditsOnMerge",
    "branchNamingMode",
    "branchNamePrefix",
    "branchNameInstructions",
    "pullRequestMergeMethod",
    "sidebarAutoSettleOnMerge",
    "sidebarAutoSettleAfterDays",
    "sidebarAutoSettleKeepPullRequests",
    "continueThreadsAfterServerUpdate",
    "responseStreamingMode",
    "speechProjectCustomWords",
];

/// `isNullableProjectSettingsOverride`: these keep `null` as a value of the project's own.
const NULLABLE_IN_PROJECT: [&str; 5] = [
    "defaultModelSelection",
    "sourceControlWriterModelSelection",
    "reviewGuideModelSelection",
    "pullRequestMergeMethod",
    "sidebarAutoSettleAfterDays",
];

pub fn is_project_key(key: &str) -> bool {
    PROJECT_KEYS.contains(&key)
}

/// "Setting not saved", with why.
fn refuse(reason: impl Into<String>, cx: &mut gpui_kit::App) {
    let toast = crate::toast::Toast::new(crate::toast::Kind::Warning, t("Setting not saved"));
    crate::toast::show(toast.description(reason.into()), cx);
}

/// A press and the click it ends in are closer than this.
const SAME_CLICK: Duration = Duration::from_millis(500);

/// `ALL_SETTINGS_NAV_GROUPS`: heading, whether it's hidden, and the pages.
const NAV_GROUPS: [(&str, bool, &[Page]); 5] = [
    (
        "Preferences",
        true,
        &[
            Page::General,
            Page::Appearance,
            Page::Chat,
            Page::Diffs,
            Page::Keybindings,
            Page::Voice,
            Page::SnapShot,
        ],
    ),
    (
        "Agents",
        false,
        &[
            Page::Providers,
            Page::Tools,
            Page::Threads,
            Page::Browser,
            Page::Devices,
            Page::ScheduledTasks,
        ],
    ),
    (
        "Code",
        false,
        &[Page::Projects, Page::SourceControl, Page::Worktrees],
    ),
    (
        "Connections",
        false,
        &[Page::Connections, Page::Access, Page::Secrets],
    ),
    (
        "More",
        true,
        &[Page::Maintenance, Page::Labs, Page::About, Page::Archived],
    ),
];

/// One `SETTINGS_SEARCH_ITEMS` entry (exported from the web into `assets/settings`).
#[derive(Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchItem {
    pub id: String,
    pub title: String,
    pub to: String,
    #[serde(default)]
    pub search_terms: Vec<String>,
    #[serde(default)]
    pub secondary: bool,
    /// The section it is in, where a jump leads instead.
    #[serde(default)]
    pub target_id: Option<String>,
    #[serde(flatten)]
    pub flags: HashMap<String, Value>,
}

impl SearchItem {
    /// The title in the app's language.
    pub fn title(&self) -> SharedString {
        if let Some(command) = self.id.strip_prefix("keybinding-") {
            return pages::keybindings::command_label(command).into();
        }
        if let Some(label) = self.title.strip_suffix(" accounts and token") {
            return tr!("{label} accounts and token", label).into();
        }
        if let Some(label) = self.title.strip_suffix(" credentials") {
            return tr!("{label} credentials", label).into();
        }
        crate::i18n::shown(&self.title).into()
    }

    /// Scrolls the page to it once that is drawn.
    pub fn aim(&self) {
        let section = self.target_id.as_deref().and_then(find);
        let target = section.unwrap_or(self);
        jump::aim(&target.id, target.title());
    }
}

fn find(id: &str) -> Option<&'static SearchItem> {
    SEARCH.iter().find(|item| item.id == id)
}

#[derive(serde::Deserialize)]
struct SearchData {
    items: Vec<SearchItem>,
}

static SEARCH: LazyLock<Vec<SearchItem>> = LazyLock::new(|| {
    serde_json::from_str::<SearchData>(include_str!("../../assets/settings/search.json"))
        .map(|data| data.items)
        .unwrap_or_default()
});

/// A searchable setting's title by its id (`useSearchableSetting`).
pub fn title(id: &str) -> SharedString {
    find(id).map_or_else(|| SharedString::from(id.to_owned()), SearchItem::title)
}

fn title_rank(title: &str, query: &str, tokens: &[&str]) -> u8 {
    if title == query {
        5
    } else if title.starts_with(query) {
        4
    } else if title.contains(query) {
        3
    } else if tokens.iter().all(|token| title.contains(token)) {
        2
    } else {
        0
    }
}

/// `searchSettings` over the items this client shows.
fn search(query: &str, available: impl Fn(&SearchItem) -> bool) -> Vec<&'static SearchItem> {
    let query = normalize(query);
    if query.is_empty() {
        return Vec::new();
    }
    let tokens: Vec<&str> = query.split(' ').collect();
    let mut hits: Vec<(&SearchItem, usize, u8)> = SEARCH
        .iter()
        .enumerate()
        .filter(|(_, item)| available(item))
        .filter_map(|(index, item)| {
            let title = normalize(&item.title);
            // As shown too, so search works in the active language and in English.
            let shown = normalize(&item.title());
            let section = Page::from_path(&item.to).map_or("", Page::label);
            let mut fields = vec![title.clone(), shown.clone(), normalize(section)];
            fields.extend(item.search_terms.iter().map(|term| normalize(term)));
            let translated = item.search_terms.iter().filter_map(|term| known(term));
            fields.extend(translated.map(normalize));
            if !tokens
                .iter()
                .all(|token| fields.iter().any(|field| field.contains(token)))
            {
                return None;
            }
            let rank = title_rank(&title, &query, &tokens)
                .max(title_rank(&shown, &query, &tokens))
                .max(u8::from(fields.iter().any(|field| field.contains(&query))));
            Some((item, index, rank))
        })
        .collect();
    hits.sort_by(|a, b| {
        a.0.secondary
            .cmp(&b.0.secondary)
            .then(b.2.cmp(&a.2))
            .then(a.1.cmp(&b.1))
    });
    hits.into_iter().map(|(item, _, _)| item).collect()
}

/// Whether this client lists a search item: the web app in a browser shows no desktop-only,
/// release-channel, macOS or Windows rows, and gates others on server features.
pub fn available(item: &SearchItem, settings: &Value) -> bool {
    let flag = |name: &str| item.flags.get(name).and_then(Value::as_bool) == Some(true);
    let secret_providers = secret_providers_enabled(settings);
    let mcp_gateway = settings["mcpGatewayEnabled"].as_bool() == Some(true);
    let ported = item.id == "quit-confirmation";
    !((flag("desktopOnly") && !ported)
        || flag("releaseChannelOnly")
        || flag("macOnly")
        || flag("windowsOnly")
        || flag("cloudOnly")
        || flag("wslAvailableOnly")
        || flag("managedTunnelOnly")
        || flag("peerLinksOnly")
        || flag("localBackendManagementOnly")
        || (flag("secretProvidersOnly") && !secret_providers)
        || (flag("mcpGatewayOnly") && !mcp_gateway))
}

/// Every search item this client lists, in the web's order.
pub fn search_items(settings: &Value) -> Vec<&'static SearchItem> {
    SEARCH
        .iter()
        .filter(|item| available(item, settings))
        .collect()
}

/// A page's server data.
#[derive(Clone)]
pub enum Load {
    Loading,
    Ready(Value),
    Failed(String),
}

pub enum SettingsEvent {
    Close,
    /// About's "Welcome page" row: the first-run page, shown again.
    OpenWelcome,
    /// Settings > Projects: the Welcome page with a machine's projects to import.
    ImportProjects(ServerKey),
    /// A destructive step the workspace's confirm dialog asks about first.
    Confirm {
        title: SharedString,
        description: SharedString,
        /// The answer, instead of the destructive "Confirm".
        answer: Option<crate::dialog::Action>,
        action: ConfirmAction,
    },
    /// Signs a machine's MCP gateway in to one of its servers.
    SignIn {
        machine: ServerKey,
        server: String,
    },
    /// Opens the theme editor over the app.
    EditTheme(crate::theme_editor::Session),
    AddTheme,
    /// The editor of an action of a project, or of the defaults; none adds one.
    EditScript {
        project: String,
        script: Option<Value>,
    },
    /// The finder of the project's own images, for its icon.
    PickIconFile {
        server: ServerKey,
        cwd: String,
        project: String,
    },
}

/// The machine a page shows (`useSettingsScope`): the picked one; else this computer's while it is
/// connected, else the first connected one.
fn shown_machine(session: &Session, scope: Option<ServerKey>) -> ServerKey {
    let primary = session.primary();
    let picked = scope.filter(|key| session.machine(*key).key == *key);
    let connected = || {
        session
            .machines
            .iter()
            .find(|machine| machine.is_connected())
    };
    picked.unwrap_or_else(|| match connected() {
        Some(first) if !primary.is_connected() => first.key,
        _ => primary.key,
    })
}

/// `resolveAccessEnvironmentId`: the machine "Sharing & access" is about.
fn access_machine(session: &Session, picked: Option<ServerKey>) -> ServerKey {
    let picked = picked.filter(|key| session.machine(*key).key == *key);
    picked.unwrap_or_else(|| session.primary().key)
}

/// One change on its way to several machines, reported once all have answered.
#[derive(Default)]
struct Saves {
    pending: usize,
    saved: Vec<String>,
    failed: Vec<String>,
    done: Option<SavesDone>,
}

/// Told whether every machine took the change.
type SavesDone = Box<dyn FnOnce(bool, &mut gpui_kit::App)>;

impl Saves {
    fn settle(&mut self, label: String, error: Option<String>, cx: &mut gpui_kit::App) {
        self.pending -= 1;
        match error {
            Some(error) => {
                self.failed
                    .push(tr!("Could not save on {label}: {error}", label, error));
            }
            None => self.saved.push(label),
        }
        if self.pending > 0 {
            return;
        }
        if let Some(done) = self.done.take() {
            done(self.failed.is_empty(), cx);
        }
        if self.failed.is_empty() {
            return;
        }
        let mut lines = std::mem::take(&mut self.failed);
        let title = if self.saved.is_empty() {
            t("Setting not saved")
        } else {
            lines.push(tr!(
                "Saved on {environments}.",
                environments = self.saved.join(", ")
            ));
            t("Setting saved on some environments")
        };
        crate::toast::show(
            crate::toast::Toast::new(crate::toast::Kind::Error, title)
                .description(lines.join("\n")),
            cx,
        );
    }
}

/// A deferred settings action, such as a confirmed step or a menu item.
pub type Action = Rc<dyn Fn(&mut SettingsView, &mut Context<SettingsView>)>;

/// What a confirmed `SettingsEvent::Confirm` runs.
#[derive(Clone)]
pub enum ConfirmAction {
    RestoreDefaults,
    Run(Action),
}

impl EventEmitter<SettingsEvent> for SettingsView {}

pub struct SettingsView {
    /// The app's own session, which holds every machine.
    pub host: Entity<Session>,
    /// Reads as the one machine whose values the page shows ([`SettingsView::shown_machine`]).
    pub session: Entity<Session>,
    pub page: Page,
    search: Entity<InputState>,
    search_index: usize,
    pub scroll: ScrollHandle,
    nav_scroll: ScrollHandle,
    /// The keyboard went to a page whose row may be out of view.
    nav_reveal: Rc<Cell<bool>>,
    /// The open select or menu, by its id.
    pub open_menu: Option<SharedString>,
    /// The menu a press outside just closed, so its own trigger does not open it again.
    shut: Option<(SharedString, Instant)>,
    /// The highlighted row of the open select, and what its rows do, for the keyboard.
    pub menu_at: Cell<Option<usize>>,
    pub menu_rows: RefCell<Vec<(usize, Action, String)>>,
    /// The highlight went to a row that may be out of view.
    menu_reveal: Cell<bool>,
    select_scroll: ScrollHandle,
    /// Where each select was drawn last, and how high the window is.
    select_places: Rc<RefCell<HashMap<SharedString, gpui_kit::Bounds<gpui_kit::Pixels>>>>,
    window_height: Cell<gpui_kit::Pixels>,
    /// The letters typed into the open select, and when.
    menu_typed: (String, Option<Instant>),
    pub submenus: crate::menu::Submenus,
    /// Text fields by id, made on first render.
    pub inputs: HashMap<String, Entity<InputState>>,
    /// In a window too narrow for the navigation's labels, a search opens them over the page
    /// (`compactSearchOpen`).
    wide_nav: bool,
    /// The text areas, which are another kind of field.
    pub areas: HashMap<String, Entity<gpui_kit::component::input::TextareaState>>,
    /// Open collapsibles ("Advanced", folded cards) by id.
    pub unfolded: HashSet<String>,
    /// The `t3.json` of the checkouts the page is about, `null` for none.
    project_files: HashMap<(ServerKey, String), Value>,
    /// Server data per request key.
    pub data: HashMap<String, Load>,
    /// The scope sentence's environment pick (`?machine=`): "on <env>" instead of "across".
    pub scope: Option<ServerKey>,
    /// The machine picked on "Sharing & access".
    access: Option<ServerKey>,
    /// The keybinding row recording a new shortcut: command, key, when.
    pub recording: Option<(String, String, String)>,
    /// The provider instance the Providers page shows.
    pub selected_provider: Option<String>,
    /// The project the Projects page manages (the scope sentence's project), by id.
    pub selected_project: Option<String>,
    /// The one checkout of that project the pages are about.
    pub(crate) checkout: Option<String>,
    /// Slider states by id (Appearance).
    pub sliders: HashMap<String, Entity<gpui_kit::component::slider::SliderState>>,
    /// Blur/Enter subscriptions of the text fields in `inputs`.
    pub field_subscriptions: Vec<Subscription>,
    /// Page-local state (drafts, open editors, inline errors) by key.
    pub scratch: HashMap<String, Value>,
    /// Scroll handles for nested scroll areas, by element id.
    pub nested_scrolls: HashMap<&'static str, ScrollHandle>,
    /// The Environments map: where it is looked at from, and what is picked on it.
    pub map: pages::environments_map::State,
    pub links: pages::links::State,
    pub own_server: pages::own_server::State,
    pub rows: pages::row_layout::Editor,
    pub voice: pages::voice::State,
    pub leaving: bool,
    /// Only the open dialog shows, over the chat, and closing it closes everything.
    pub alone: bool,
    focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for SettingsView {
    fn focus_handle(&self, _: &gpui_kit::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl SettingsView {
    pub fn new(
        host: Entity<Session>,
        page: Page,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(t("Search")));
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let subscriptions = vec![
            cx.subscribe_in(&search, window, |this, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    this.search_index = 0;
                    cx.notify();
                }
            }),
            cx.observe(&host, |this, _, cx| {
                this.follow_scope(cx);
                cx.notify();
            }),
            // A focused control that leaves the page must not take the keys with it.
            cx.on_focus_lost(window, |this, window, cx| {
                if !this.leaving {
                    window.focus(&this.focus, cx);
                }
            }),
            cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() && this.page == Page::Connections {
                    pages::links::window_shown(this, cx);
                }
                if window.is_window_active() {
                    pages::voice::window_shown(this, cx);
                }
            }),
        ];
        let shown = shown_machine(host.read(cx), None);
        let session = cx.new(|cx| Session::of_machine(host.clone(), shown, cx));
        let mut view = Self {
            host,
            session,
            page,
            search,
            search_index: 0,
            scroll: ScrollHandle::new(),
            nav_scroll: ScrollHandle::new(),
            nav_reveal: Rc::default(),
            open_menu: None,
            shut: None,
            menu_at: Default::default(),
            menu_rows: Default::default(),
            menu_reveal: Cell::new(false),
            select_scroll: ScrollHandle::new(),
            select_places: Rc::default(),
            window_height: Cell::new(px(0.)),
            menu_typed: Default::default(),
            submenus: crate::menu::Submenus::default(),
            inputs: HashMap::new(),
            wide_nav: false,
            areas: HashMap::new(),
            unfolded: HashSet::new(),
            project_files: HashMap::new(),
            data: HashMap::new(),
            scope: None,
            access: None,
            recording: None,
            selected_provider: None,
            selected_project: None,
            checkout: None,
            sliders: HashMap::new(),
            field_subscriptions: Vec::new(),
            scratch: HashMap::new(),
            nested_scrolls: HashMap::new(),
            map: pages::environments_map::State::default(),
            links: pages::links::State::default(),
            own_server: pages::own_server::State::default(),
            rows: pages::row_layout::Editor::default(),
            voice: pages::voice::State::default(),
            leaving: false,
            alone: false,
            focus,
            _subscriptions: subscriptions,
        };
        view.page_opened(cx);
        view
    }

    /// Moves the page to the machine its scope now stands for, reading everything again. Whether
    /// that was another one.
    fn follow_scope(&mut self, cx: &mut Context<Self>) -> bool {
        let host = self.host.clone();
        let shown = match self.page {
            Page::Access => access_machine(host.read(cx), self.access),
            _ => shown_machine(host.read(cx), self.scope),
        };
        if self.session.read(cx).key == shown {
            return false;
        }
        // Answers still on their way to the old session are dropped with it.
        self.session = cx.new(|cx| Session::of_machine(host, shown, cx));
        self.data.clear();
        self.selected_provider = None;
        if self.page != Page::Connections {
            self.close_editors();
        }
        self.page_opened(cx);
        true
    }

    pub fn show_access_of(&mut self, server: ServerKey, cx: &mut Context<Self>) {
        self.access = Some(server);
        self.follow_scope(cx);
        cx.notify();
    }

    pub fn set_scope(&mut self, scope: Option<ServerKey>, cx: &mut Context<Self>) {
        self.scope = scope;
        self.checkout = None;
        self.follow_scope(cx);
        cx.notify();
    }

    fn close_editors(&mut self) {
        self.open_menu = None;
        self.recording = None;
        self.inputs.clear();
        self.sliders.clear();
        self.field_subscriptions.clear();
        self.nested_scrolls.clear();
        self.scratch.clear();
        self.voice = pages::voice::State::default();
    }

    /// Runs what a confirmed `SettingsEvent::Confirm` asked about.
    pub fn run_confirmed(&mut self, action: ConfirmAction, cx: &mut Context<Self>) {
        match action {
            ConfirmAction::RestoreDefaults => {
                pages::apply_restore_defaults(cx);
                self.inputs.clear();
                cx.notify();
            }
            ConfirmAction::Run(run) => run(self, cx),
        }
    }

    pub fn leave(&mut self, cx: &mut Context<Self>) {
        self.leaving = true;
        cx.notify();
    }

    pub fn navigate(&mut self, page: Page, cx: &mut Context<Self>) {
        // `SecretsSettingsRoute`: without secret providers the page redirects to General.
        let page = if page == Page::Secrets
            && !secret_providers_enabled(&self.session.read(cx).server_settings)
        {
            Page::General
        } else {
            page
        };
        if self.page != page {
            if self.page == Page::Voice {
                pages::voice::leave(cx);
            }
            self.page = page;
            self.close_editors();
            self.scroll.set_offset(point(px(0.), px(0.)));
            if !self.follow_scope(cx) {
                self.page_opened(cx);
            }
        }
        cx.notify();
    }

    /// The setting as the page shows it: this device's value for client keys, the server's
    /// otherwise, each falling back to its default.
    pub fn value(&self, key: &str, cx: &mut Context<Self>) -> Value {
        if store::is_client_key(key) {
            return store::client_value(key, cx);
        }
        if let Some((server, _)) = self.project_scope(cx).first() {
            return self.value_on(*server, key, cx);
        }
        let value = &self.session.read(cx).server_settings[key];
        if value.is_null() {
            store::default_of(key)
        } else {
            value.clone()
        }
    }

    pub fn bool(&self, key: &str, cx: &mut Context<Self>) -> bool {
        self.value(key, cx).as_bool().unwrap_or(false)
    }

    pub fn str(&self, key: &str, cx: &mut Context<Self>) -> String {
        self.value(key, cx).as_str().unwrap_or_default().to_owned()
    }

    /// `updateSettings(patch)`: client keys save on this device, the rest go to the server
    /// (shown at once, put back with "Setting not saved" if the server refuses).
    pub fn update(&mut self, patch: Vec<(&str, Value)>, cx: &mut Context<Self>) {
        let (client, server): (Vec<_>, Vec<_>) = patch
            .into_iter()
            .partition(|(key, _)| store::is_client_key(key));
        if !client.is_empty() {
            store::set_client(
                client
                    .into_iter()
                    .map(|(key, value)| (key.to_owned(), value))
                    .collect(),
                cx,
            );
            cx.refresh_windows();
        }
        if server.is_empty() {
            cx.notify();
            return;
        }
        let mut object = serde_json::Map::new();
        for (key, value) in server {
            object.insert(key.to_owned(), value);
        }
        self.update_server(Value::Object(object), cx);
    }

    /// Whether the page is about one project: its settings then override the machines'.
    pub(crate) fn in_project(&self) -> bool {
        self.selected_project.is_some() && !self.page.device_only()
    }

    /// Whether a project's own row belongs to the project the page is about, or to any while it
    /// is about them all.
    pub(crate) fn shows_project(&self, server: ServerKey, id: &str, cx: &gpui_kit::App) -> bool {
        !self.in_project()
            || (self.project_scope(cx).iter()).any(|(at, member)| *at == server && member == id)
    }

    /// What a pressed "All projects" or a project's row does.
    pub(crate) fn pick_project(&mut self, id: Option<String>, cx: &mut Context<Self>) {
        self.selected_project = id;
        self.checkout = None;
        self.close_editors();
        cx.notify();
    }

    /// The connected checkouts of the project the page is about, the picked one first: its
    /// settings are kept per checkout, over the machine's.
    pub(crate) fn project_scope(&self, cx: &gpui_kit::App) -> Vec<(ServerKey, String)> {
        let Some(id) = self.selected_project.as_ref().filter(|_| self.in_project()) else {
            return Vec::new();
        };
        let one = self.shown_scope(cx);
        let host = self.host.read(cx);
        let group = crate::project_groups::groups(host, cx)
            .into_iter()
            .find(|group| group.contains(id));
        let mut members: Vec<(ServerKey, String)> = (group.iter())
            .flat_map(|group| &group.members)
            .filter(|member| one.is_none_or(|one| member.server == one))
            .filter(|member| (self.checkout.as_ref()).is_none_or(|picked| member.id == *picked))
            .filter(|member| host.machine(member.server).is_connected())
            .map(|member| (member.server, member.id.clone()))
            .collect();
        members.sort_by_key(|(_, member)| member != id);
        members
    }

    /// Writes or clears settings of the project itself (`clearProjectSettingsOverrides`): each
    /// checkout's own entry is sent whole.
    pub(crate) fn update_project(
        &mut self,
        set: &serde_json::Map<String, Value>,
        cleared: &[&str],
        cx: &mut Context<Self>,
    ) {
        let change = |_: &Self, _: ServerKey, own: &mut serde_json::Map<String, Value>| {
            for (key, value) in set {
                if value.is_null() && !NULLABLE_IN_PROJECT.contains(&key.as_str()) {
                    // Inheriting: this one has no value that is `null`.
                    own.remove(key);
                } else {
                    own.insert(key.clone(), value.clone());
                }
            }
            own.retain(|key, _| !cleared.contains(&key.as_str()));
        };
        self.change_project(change, cx);
    }

    /// Changes each checkout's own entry of the project the page is about.
    pub(crate) fn change_project(
        &mut self,
        change: impl Fn(&Self, ServerKey, &mut serde_json::Map<String, Value>),
        cx: &mut Context<Self>,
    ) {
        let mut patches: Vec<(ServerKey, serde_json::Map<String, Value>)> = Vec::new();
        for (server, id) in self.project_scope(cx) {
            let settings = &self.host.read(cx).machine(server).server_settings;
            let own = settings["projectSettingsOverrides"][&id].as_object();
            let mut own = own.cloned().unwrap_or_default();
            change(self, server, &mut own);
            let entry = if own.is_empty() {
                Value::Null
            } else {
                Value::Object(own)
            };
            match patches.iter_mut().find(|(known, _)| *known == server) {
                Some((_, entries)) => {
                    entries.insert(id, entry);
                }
                None => patches.push((server, serde_json::Map::from_iter([(id, entry)]))),
            }
        }
        if patches.is_empty() {
            refuse(
                t(
                    "Connect the selected checkouts, or update their environments, to save a project override.",
                ),
                cx,
            );
            return;
        }
        for (server, entries) in patches {
            let patch = json!({ "projectSettingsOverrides": entries });
            self.save_on(vec![server], patch, cx, |_, _, _| {});
        }
    }

    /// The machines a change on this page is written to.
    pub fn targets(&self, cx: &gpui_kit::App) -> Vec<ServerKey> {
        if self.in_project() {
            let mut servers: Vec<ServerKey> = Vec::new();
            for (server, _) in self.project_scope(cx) {
                if !servers.contains(&server) {
                    servers.push(server);
                }
            }
            return servers;
        }
        let host = self.host.read(cx);
        let shown = self.session.read(cx).key;
        let one = self.scope.is_some() || self.page.single_environment();
        (host.machines.iter())
            .filter(|machine| machine.is_connected() && (!one || machine.key == shown))
            .map(|machine| machine.key)
            .collect()
    }

    /// `scopedSettingsAreMixed`: the machines a change would go to differ in this setting now.
    pub fn mixed(&self, key: &str, cx: &gpui_kit::App) -> bool {
        if store::is_client_key(key) {
            return false;
        }
        let targets = self.targets(cx);
        let mut values = targets.iter().map(|target| self.value_on(*target, key, cx));
        let first = values.next();
        values.any(|value| Some(&value) != first.as_ref())
    }

    /// `server.updateSettings` with a raw patch (deep-merged by the server), on every machine in
    /// scope (`updateScopedSettings`).
    pub fn update_server(&mut self, patch: Value, cx: &mut Context<Self>) {
        if self.in_project()
            && let Some(patch) = patch.as_object()
        {
            if patch.keys().all(|key| is_project_key(key)) {
                self.update_project(patch, &[], cx);
            } else {
                refuse(
                    t("This setting is environment-wide and cannot be overridden by a project."),
                    cx,
                );
            }
            return;
        }
        let targets = self.targets(cx);
        if targets.is_empty() {
            let session = self.session.read(cx);
            let description = match self.scope {
                Some(_) => tr!(
                    "Connect {environment} to save this setting.",
                    environment = session.environment_label()
                ),
                None => t("Connect an environment to save this setting.").into(),
            };
            refuse(description, cx);
            return;
        }
        self.save_on(targets, patch, cx, |_, _, _| {});
    }

    /// [`Self::update_server`] for what machines keep whichever project is picked.
    pub fn update_machines(&mut self, patch: Value, cx: &mut Context<Self>) {
        self.save_on(self.targets(cx), patch, cx, |_, _, _| {});
    }

    /// Writes a patch to the given machines, shown at once and put back where one refuses it;
    /// `done` hears whether all of them took it.
    pub fn save_on(
        &mut self,
        targets: Vec<ServerKey>,
        patch: Value,
        cx: &mut Context<Self>,
        done: impl FnOnce(&mut Self, bool, &mut Context<Self>) + 'static,
    ) {
        let view = cx.weak_entity();
        let saves = Rc::new(RefCell::new(Saves {
            pending: targets.len(),
            // Deferred: the session this answers in is still borrowed.
            done: Some(Box::new(move |saved, cx| {
                cx.defer(move |cx| {
                    let _ = view.update(cx, |view, cx| {
                        done(view, saved, cx);
                        cx.notify();
                    });
                });
            })),
            ..Saves::default()
        }));
        self.host.update(cx, |host, cx| {
            for key in targets {
                let settings = &mut host.machine_mut(key).server_settings;
                let previous = settings.clone();
                if let (Some(settings), Some(patch)) = (settings.as_object_mut(), patch.as_object())
                {
                    for (key, value) in patch {
                        // The one group whose changes name a single rule.
                        match (settings.get_mut(key), value) {
                            (Some(Value::Object(held)), Value::Object(rule))
                                if key == "storageCleanup" =>
                            {
                                held.extend(rule.clone());
                            }
                            // An entry replaces the project's own, and none takes it away.
                            (Some(Value::Object(held)), Value::Object(entries))
                                if key == "projectSettingsOverrides" =>
                            {
                                held.extend(entries.clone());
                                held.retain(|_, entry| !entry.is_null());
                            }
                            _ => {
                                settings.insert(key.clone(), value.clone());
                            }
                        }
                    }
                }
                let saves = saves.clone();
                let payload = json!({ "patch": patch });
                host.rpc_on(
                    key,
                    "server.updateSettings",
                    payload,
                    cx,
                    move |host, result, cx| {
                        if result.is_err() {
                            host.machine_mut(key).server_settings = previous;
                        }
                        let label = host.machine(key).environment_label().to_owned();
                        saves.borrow_mut().settle(label, result.err(), cx);
                    },
                );
            }
            cx.notify();
        });
        cx.notify();
    }

    /// Calls a read the page shows, once per key until `reload`.
    pub fn load(
        &mut self,
        key: &str,
        method: &'static str,
        payload: Value,
        cx: &mut Context<Self>,
    ) {
        if self.data.contains_key(key) {
            return;
        }
        self.reload(key, method, payload, cx);
    }

    pub fn reload(
        &mut self,
        key: &str,
        method: &'static str,
        payload: Value,
        cx: &mut Context<Self>,
    ) {
        self.data.entry(key.to_owned()).or_insert(Load::Loading);
        let key = key.to_owned();
        let view = cx.entity().downgrade();
        self.session.update(cx, |session, cx| {
            session.rpc(method, payload, cx, move |_, result, cx| {
                let _ = view.update(cx, |view, cx| {
                    view.data.insert(
                        key,
                        match result {
                            Ok(value) => Load::Ready(value),
                            Err(error) => Load::Failed(error),
                        },
                    );
                    cx.notify();
                });
            });
        });
    }

    /// `reload` of a read from one machine, whichever the page shows.
    pub fn reload_on(
        &mut self,
        server: ServerKey,
        key: &str,
        method: &'static str,
        payload: Value,
        cx: &mut Context<Self>,
    ) {
        self.data.entry(key.to_owned()).or_insert(Load::Loading);
        let key = key.to_owned();
        let answer = self.host.read(cx).call_on(server, method, payload);
        cx.spawn(async move |this, cx| {
            let answer = match answer.await {
                Ok(value) => Load::Ready(value),
                Err(error) => Load::Failed(error.message),
            };
            let _ = this.update(cx, |this, cx| {
                this.data.insert(key, answer);
                cx.notify();
            });
        })
        .detach();
    }

    /// `load` for a stream's first item (`subscribe*` snapshots).
    pub fn load_stream(
        &mut self,
        key: &str,
        method: &'static str,
        payload: Value,
        cx: &mut Context<Self>,
    ) {
        let server = self.session.read(cx).key;
        self.load_stream_on(server, key, method, payload, cx);
    }

    pub fn load_stream_on(
        &mut self,
        server: ServerKey,
        key: &str,
        method: &'static str,
        payload: Value,
        cx: &mut Context<Self>,
    ) {
        if self.data.contains_key(key) {
            return;
        }
        self.data.insert(key.to_owned(), Load::Loading);
        let key = key.to_owned();
        let view = cx.entity().downgrade();
        self.host.update(cx, |session, cx| {
            session.stream_first_on(server, method, payload, cx, move |_, result, cx| {
                let _ = view.update(cx, |view, cx| {
                    view.data.insert(
                        key,
                        match result {
                            Ok(value) => Load::Ready(value),
                            Err(error) => Load::Failed(error),
                        },
                    );
                    cx.notify();
                });
            });
        });
    }

    pub fn loaded(&self, key: &str) -> Option<&Load> {
        self.data.get(key)
    }

    /// A text field kept across renders.
    pub fn input(
        &mut self,
        id: &str,
        placeholder: &str,
        initial: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some(input) = self.inputs.get(id) {
            return input.clone();
        }
        let placeholder = placeholder.to_owned();
        let initial = initial.to_owned();
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(placeholder)
                .default_value(initial)
        });
        self.inputs.insert(id.to_owned(), input.clone());
        input
    }

    pub fn pressed_outside(&mut self, cx: &mut Context<Self>) {
        self.shut = self.open_menu.take().map(|id| (id, Instant::now()));
        cx.notify();
    }

    pub fn toggle_menu(&mut self, id: impl Into<SharedString>, cx: &mut Context<Self>) {
        let id = id.into();
        let shut = self.shut.take();
        if shut.is_some_and(|(shut, at)| shut == id && at.elapsed() < SAME_CLICK) {
            return;
        }
        self.menu_at.set(None);
        self.menu_rows.get_mut().clear();
        self.menu_reveal.set(true);
        self.select_scroll = ScrollHandle::new();
        self.open_menu = if self.open_menu.as_ref() == Some(&id) {
            None
        } else {
            Some(id)
        };
        cx.notify();
    }

    pub fn toggle_fold(&mut self, id: &str, cx: &mut Context<Self>) {
        if !self.unfolded.remove(id) {
            self.unfolded.insert(id.to_owned());
        }
        cx.notify();
    }

    fn query(&self, cx: &gpui_kit::App) -> String {
        self.search.read(cx).value().to_string()
    }

    fn available(&self, item: &SearchItem, cx: &gpui_kit::App) -> bool {
        available(item, &self.session.read(cx).server_settings)
    }

    fn nav_pages(&self, cx: &gpui_kit::App) -> Vec<(&'static str, bool, Vec<Page>)> {
        let settings = &self.session.read(cx).server_settings;
        let secrets = secret_providers_enabled(settings);
        let tools = settings["mcpGatewayEnabled"].as_bool() == Some(true);
        NAV_GROUPS
            .iter()
            .map(|(heading, hidden, pages)| {
                (
                    t(heading),
                    *hidden,
                    pages
                        .iter()
                        .copied()
                        .filter(|page| {
                            (*page != Page::Secrets || secrets) && (*page != Page::Tools || tools)
                        })
                        .collect(),
                )
            })
            .collect()
    }

    fn results(&self, cx: &gpui_kit::App) -> Vec<&'static SearchItem> {
        search(&self.query(cx), |item| self.available(item, cx))
    }

    fn open_result(&mut self, item: &SearchItem, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(page) = Page::from_path(&item.to) {
            self.navigate(page, cx);
            item.aim();
        }
        // The results stay for the next pick, except where they cover the page.
        if narrow(window) {
            self.search
                .update(cx, |search, cx| search.set_value("", window, cx));
            window.focus(&self.focus, cx);
        }
        cx.notify();
    }

    pub fn focus_handle_of(&self) -> FocusHandle {
        self.focus.clone()
    }

    /// A key for the open select, wherever the focus is: it moves the highlight or picks.
    pub fn select_key(&mut self, keys: &gpui_kit::Keystroke, cx: &mut Context<Self>) -> bool {
        let key = keys.key.as_str();
        let rows = self.menu_rows.get_mut();
        if self.open_menu.is_none() || rows.is_empty() {
            return false;
        }
        let at = self.menu_at.get();
        match key {
            "down" | "up" | "home" | "end" => {
                let rows: Vec<usize> = rows.iter().map(|row| row.0).collect();
                self.menu_at.set(widgets::select_step(&rows, at, key));
                self.menu_reveal.set(true);
            }
            "enter" | "space" => {
                let pick = rows
                    .iter()
                    .find(|row| Some(row.0) == at)
                    .map(|row| row.1.clone());
                self.open_menu = None;
                if let Some(pick) = pick {
                    pick(self, cx);
                }
            }
            _ => {
                let rows: Vec<(usize, String)> =
                    rows.iter().map(|row| (row.0, row.2.clone())).collect();
                let Some(typed) = self.typed_so_far(keys) else {
                    return false;
                };
                if let Some(row) = widgets::select_typed(&rows, at, &typed) {
                    self.menu_at.set(Some(row));
                    self.menu_reveal.set(true);
                }
            }
        }
        cx.stop_propagation();
        cx.notify();
        true
    }

    /// The letters typed into a select in a row, with this one. A space only goes on with them.
    fn typed_so_far(&mut self, keys: &gpui_kit::Keystroke) -> Option<String> {
        let held = keys.modifiers;
        if held.control || held.alt || held.platform {
            return None;
        }
        let letter = keys.key_char.as_deref()?;
        let now = Instant::now();
        let (typed, last) = &mut self.menu_typed;
        if last.is_none_or(|last| now - last > crate::menu::TYPING) {
            typed.clear();
        }
        if letter.chars().any(char::is_control) || (typed.is_empty() && letter == " ") {
            return None;
        }
        typed.push_str(&letter.to_lowercase());
        *last = Some(now);
        Some(typed.clone())
    }

    fn on_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.recording.is_some() && self.record_keybinding(event, cx) {
            cx.stop_propagation();
            return;
        }
        if self.select_key(&event.keystroke, cx) {
            return;
        }
        let keys = &event.keystroke;
        let searching = !self.query(cx).trim().is_empty();
        let search_focused = self.search.read(cx).focus_handle(cx).is_focused(window);
        match keys.key.as_str() {
            "escape" => {
                cx.stop_propagation();
                if self.open_menu.take().is_some() {
                    cx.notify();
                } else if pages::wizard::kind(self).is_some() {
                    // Esc closes the topmost dialog only, as Base UI's nested dialogs do.
                    pages::wizard::close(self, cx);
                    window.focus(&self.focus, cx);
                } else if self.scratch.remove(pages::LICENSES_SEARCH_OPEN).is_some() {
                    // The licenses search closes and clears; Settings stays open.
                    if let Some(input) = self.inputs.get("licenses-search").cloned() {
                        input.update(cx, |input, cx| input.set_value("", window, cx));
                    }
                    window.focus(&self.focus, cx);
                    cx.notify();
                } else if searching {
                    self.search
                        .update(cx, |search, cx| search.set_value("", window, cx));
                } else if self.wide_nav && narrow(window) {
                    self.wide_nav = false;
                    window.focus(&self.focus, cx);
                    cx.notify();
                } else {
                    cx.emit(SettingsEvent::Close);
                }
            }
            "down" | "up" if self.open_menu.is_some() && !text_focused(window, cx, self) => {
                cx.stop_propagation();
            }
            "down" | "up" if search_focused && searching => {
                let count = self.results(cx).len().max(1);
                self.search_index = if keys.key == "down" {
                    (self.search_index + 1) % count
                } else {
                    (self.search_index + count - 1) % count
                };
                cx.stop_propagation();
                cx.notify();
            }
            "enter" if search_focused && searching => {
                if let Some(item) = self.results(cx).get(self.search_index).copied() {
                    self.open_result(item, window, cx);
                }
                cx.stop_propagation();
            }
            "f" if keys.modifiers.secondary(cx) && !keys.modifiers.alt && !keys.modifiers.shift => {
                self.focus_search(window, cx);
                cx.stop_propagation();
            }
            "/" if !keys.modifiers.secondary(cx)
                && !keys.modifiers.alt
                && !text_focused(window, cx, self) =>
            {
                self.focus_search(window, cx);
                cx.stop_propagation();
            }
            "down" | "up" if !text_focused(window, cx, self) && !searching => {
                // `handleSettingsSectionKeyDown`: arrows walk the sections.
                let pages: Vec<Page> = self
                    .nav_pages(cx)
                    .into_iter()
                    .flat_map(|(_, _, pages)| pages)
                    .collect();
                let at = pages
                    .iter()
                    .position(|page| *page == self.page.nav_page())
                    .unwrap_or(0);
                let next = if keys.key == "down" {
                    (at + 1).min(pages.len() - 1)
                } else {
                    at.saturating_sub(1)
                };
                self.navigate(pages[next], cx);
                self.nav_reveal.set(true);
                cx.stop_propagation();
            }
            _ => {}
        }
    }

    /// Types a query into the navigation search (automation).
    #[cfg_attr(not(automation), allow(dead_code))]
    pub fn set_search(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let text = text.to_owned();
        self.search
            .update(cx, |search, cx| search.set_value(text, window, cx));
        self.search_index = 0;
        cx.notify();
    }

    pub fn focus_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.wide_nav = true;
        cx.notify();
        self.search.update(cx, |search, cx| {
            search.focus(window, cx);
            search.select_all(window, cx);
        });
    }

    /// Loads what the page needs (`useQuery` on mount).
    fn page_opened(&mut self, cx: &mut Context<Self>) {
        pages::opened(self, cx);
    }

    fn nav(&mut self, theme: &Theme, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let narrow = narrow(window);
        let mut searching = !self.query(cx).trim().is_empty();
        let focused = self.search.read(cx).focus_handle(cx).is_focused(window);
        self.wide_nav = focused || (self.wide_nav && searching);
        if narrow && searching && !self.wide_nav {
            self.search
                .update(cx, |search, cx| search.set_value("", window, cx));
            searching = false;
        }
        // An icon rail; searching lays the whole navigation over the page.
        let rail = narrow && !self.wide_nav;
        let over = narrow && self.wide_nav;
        let active = self.page.nav_page();
        let row_hover = theme.sidebar_row_hover;
        let muted = fade(theme.sidebar_muted_foreground, 0.8);
        let search_row = div()
            .id("settings-search-row")
            .on_click(|_, _, cx| cx.stop_propagation())
            .flex()
            .items_center()
            .gap_2()
            .h(dp(32.))
            .px_2()
            .rounded(radius())
            .hover(move |style| style.bg(row_hover))
            .child(icon(
                "search",
                dp(16.),
                fade(theme.sidebar_muted_foreground, 0.8),
            ))
            .child(
                // 21px centred in 32px: Chromium rounds the half pixel down the page.
                div().flex_1().min_w_0().relative().top(px(0.5)).child(
                    Input::new(&self.search)
                        .appearance(false)
                        .px_0()
                        .h(dp(21.))
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM),
                ),
            )
            .child(if searching {
                div()
                    .id("settings-search-clear")
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(dp(20.))
                    .rounded(dp(4.))
                    .cursor_pointer()
                    .hover(move |style| style.bg(row_hover))
                    .child(icon("x", dp(12.), theme.sidebar_muted_foreground))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.search
                            .update(cx, |search, cx| search.set_value("", window, cx));
                        this.focus_search(window, cx);
                    }))
                    .into_any_element()
            } else {
                widgets::kbd("/", theme).into_any_element()
            });
        let search_row = if rail {
            div()
                .id("settings-search-open")
                .map(|row| widgets::tabbed(row, theme))
                .flex()
                .items_center()
                .h(dp(32.))
                .px(dp(10.))
                // The rows' gap is 8px, and 16px stand between the search and the first section.
                .mb_2()
                .rounded(radius())
                .cursor_pointer()
                .group("settings-search-open")
                .hover(move |style| style.bg(row_hover))
                .child(nav_icon("search", "settings-search-open", false, theme))
                .on_click(cx.listener(|this, _, window, cx| this.focus_search(window, cx)))
                .into_any_element()
        } else {
            search_row.into_any_element()
        };
        let mut body: Vec<AnyElement> = vec![search_row];
        if searching {
            let results = self.results(cx);
            if results.is_empty() {
                body.push(
                    div()
                        .px_2()
                        .py_6()
                        .text_center()
                        .text_xs()
                        .line_height(dp(16.))
                        .text_color(theme.sidebar_muted_foreground)
                        .child(t("No settings found"))
                        .into_any_element(),
                );
            }
            let selected = self.search_index.min(results.len().saturating_sub(1));
            let rows = results.into_iter().enumerate().map(|(index, item)| {
                let page = Page::from_path(&item.to).unwrap_or(Page::General);
                let item_ref: &'static SearchItem = item;
                div()
                    .id(SharedString::from(format!("settings-result-{}", item.id)))
                    .flex()
                    .gap_2()
                    .px(dp(10.))
                    .py_2()
                    .rounded(radius())
                    .when(index == selected, |row| row.bg(theme.sidebar_row_selected))
                    .cursor_pointer()
                    .on_mouse_move(cx.listener(move |this, _, _, cx| {
                        if this.search_index != index {
                            this.search_index = index;
                            cx.notify();
                        }
                    }))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_result(item_ref, window, cx);
                    }))
                    .child(div().flex().items_center().h(dp(20.)).child(icon(
                        page.icon(),
                        dp(16.),
                        theme.sidebar_icon,
                    )))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .child(
                                div()
                                    .text_sm()
                                    .line_height(dp(20.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.sidebar_foreground)
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .child(item.title()),
                            )
                            .child(
                                div()
                                    .text_size(dp(11.))
                                    .line_height(dp(16.))
                                    .text_color(fade(theme.sidebar_muted_foreground, 0.75))
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .child(page.nav_label()),
                            ),
                    )
            });
            body.push(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(rows)
                    .into_any_element(),
            );
        } else {
            let mut groups = div().flex().flex_col().gap_4();
            for (index, (heading, hidden, pages)) in self.nav_pages(cx).into_iter().enumerate() {
                let mut group = div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .when(narrow && index > 0, |group| {
                        group.border_t_1().border_color(theme.sidebar_border).pt_4()
                    });
                if !hidden && !rail {
                    group = group.child(
                        div()
                            .px_2()
                            .text_xs()
                            .line_height(dp(16.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(muted)
                            .child(heading),
                    );
                }
                let mut menu = div().flex().flex_col().gap_1();
                for page in pages {
                    let is_active = page == active;
                    menu = menu.child(
                        div()
                            .id(SharedString::from(format!("settings-nav-{}", page.path())))
                            .flex()
                            .items_center()
                            .gap_2()
                            .h(dp(32.))
                            .px(dp(10.))
                            .rounded(radius())
                            .text_sm()
                            .line_height(dp(20.))
                            .font_weight(FontWeight::MEDIUM)
                            .cursor_pointer()
                            .when(is_active, |row| {
                                row.bg(theme.sidebar_row_selected)
                                    .text_color(theme.sidebar_foreground)
                                    .when(self.nav_reveal.get(), |row| {
                                        let owed = self.nav_reveal.clone();
                                        row.relative()
                                            .child(crate::ui::reveal(&self.nav_scroll, owed))
                                    })
                            })
                            .when(!is_active, |row| {
                                row.text_color(muted)
                                    .hover(move |style| style.bg(row_hover))
                            })
                            .on_click(cx.listener(move |this, _, window, cx| {
                                window.focus(&this.focus, cx);
                                jump::clear();
                                this.navigate(page, cx);
                            }))
                            .group(page.path())
                            .child(nav_icon(page.icon(), page.path(), is_active, theme))
                            .when(!rail, |row| {
                                row.child(
                                    div()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_ellipsis()
                                        .child(page.nav_label()),
                                )
                            }),
                    );
                }
                groups = groups.child(group.child(menu));
            }
            body.push(groups.into_any_element());
        }
        div()
            .id("settings-nav")
            .flex()
            .flex_col()
            .flex_none()
            .h_full()
            .map(|nav| {
                if over {
                    nav.absolute()
                        .top_0()
                        .left_0()
                        .w_full()
                        .occlude()
                        // The search keeps the focus until the click lands: losing it puts the
                        // labels away. So does a click beside the rows.
                        .on_mouse_down(gpui_kit::MouseButton::Left, |_, window, _| {
                            window.prevent_default();
                        })
                        .on_click(cx.listener(|this, _, window, cx| {
                            if this.query(cx).trim().is_empty() {
                                window.focus(&this.focus, cx);
                                cx.notify();
                            }
                        }))
                } else {
                    nav.relative().w(dp(if rail { 56. } else { 240. }))
                }
            })
            .border_r_1()
            .border_color(theme.border)
            .bg(nav_bg(theme))
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .id("settings-nav-scroll")
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .track_scroll(&self.nav_scroll)
                            .p_2()
                            .child(div().flex().flex_col().gap_2().children(body)),
                    )
                    .child(crate::ui::scroll_fades(
                        &self.nav_scroll,
                        12.,
                        nav_bg(theme),
                    )),
            )
            // `SidebarFooter`: the T3 Connect sign-in needs a cloud config this client lacks.
            .when(!narrow, |nav| nav.child(div().flex_none().h(dp(12.))))
            .into_any_element()
    }

    fn header(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let muted = theme.muted_foreground;
        let crumb = |text: &'static str, current: bool| {
            div()
                .text_sm()
                .line_height(dp(20.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(if current { theme.foreground } else { muted })
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .child(text)
        };
        let restore = (self.page == Page::General).then(|| {
            let changed = pages::changed_device_settings(cx);
            widgets::ghost_button(
                "settings-restore-defaults",
                Some("rotate-ccw"),
                Some(t("Restore device defaults").into()),
                24.,
                theme,
            )
            .when(changed.is_empty(), |button| button.opacity(0.64))
            .when(!changed.is_empty(), |button| {
                button.on_click(cx.listener(|this, _, _, cx| {
                    pages::restore_device_defaults(this, cx);
                }))
            })
        });
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap_3()
            .h(dp(48.))
            // Centred on the pixel a browser picks.
            .pt(px(1.))
            .pl_5()
            .pr_2()
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .min_w_0()
                    .child(crumb(t("Settings"), false))
                    .child(
                        div()
                            .text_sm()
                            .line_height(dp(20.))
                            .text_color(muted)
                            .child("/"),
                    )
                    .child(crumb(self.page.label(), true)),
            )
            .child(
                div()
                    .ml_auto()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_1()
                    .children(restore)
                    .child(
                        widgets::ghost_button("settings-close", Some("x"), None, 28., theme)
                            .tip(t("Close (Esc)"))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(SettingsEvent::Close))),
                    ),
            )
            .into_any_element()
    }
}

impl SettingsView {
    /// `SettingsScopeSentence`: "Applying settings for [All projects] across [All environments]",
    /// or "on [environment]" once one is picked or the page edits one environment, then
    /// "in [checkout]" where one machine has several of the project.
    fn scope_sentence(
        &mut self,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let on = self.scope.is_some() || self.page.single_environment();
        let muted = theme.muted_foreground;
        let word = |text: String| {
            div()
                .flex_none()
                .text_sm()
                .line_height(dp(20.))
                .text_color(muted)
                .child(text)
        };
        // Each language puts the two menus where its sentence has them.
        const MENUS: [char; 3] = ['\u{e000}', '\u{e001}', '\u{e002}'];
        let [first, second, third] = MENUS;
        let checkouts = self.checkout_choices(cx);
        let sentence = match (on, checkouts.is_empty()) {
            (true, true) => tr!("Applying settings for{}on{}", _ = first, _ = second),
            (false, true) => tr!("Applying settings for{}across{}", _ = first, _ = second),
            (true, false) => tr!(
                "Applying settings for{}on{}in{}",
                _ = first,
                _ = second,
                _ = third
            ),
            (false, false) => tr!(
                "Applying settings for{}across{}in{}",
                _ = first,
                _ = second,
                _ = third
            ),
        };
        let mut parts: Vec<AnyElement> = Vec::new();
        for piece in sentence.split_inclusive(MENUS) {
            let words = piece.trim_end_matches(MENUS).trim();
            if !words.is_empty() {
                parts.push(word(words.to_owned()).into_any_element());
            }
            if piece.ends_with(MENUS[0]) {
                parts.push(self.scope_projects(theme, window, cx));
            } else if piece.ends_with(MENUS[1]) {
                parts.push(self.scope_environments(theme, cx));
            } else if piece.ends_with(MENUS[2]) {
                parts.push(self.scope_checkouts(&checkouts, theme, window, cx));
            }
        }
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x(dp(6.))
            .gap_y_1()
            .px_4()
            .children(parts)
            .into_any_element()
    }

    /// The projects the page can be about, by name (`useSettingsProjectGroups`), with what tells
    /// two of one name apart.
    pub(crate) fn project_choices(&self, cx: &gpui_kit::App) -> Vec<ProjectChoice> {
        let host = self.host.read(cx);
        let several = host.machines.len() > 1;
        let mut choices: Vec<(ProjectChoice, String)> = crate::project_groups::groups(host, cx)
            .into_iter()
            .filter(|group| {
                let mut members = group.members.iter();
                (self.scope).is_none_or(|scope| members.any(|member| member.server == scope))
            })
            .map(|group| {
                let mut machines: Vec<String> = Vec::new();
                for member in &group.members {
                    let machine = host.machine(member.server);
                    let label = machine.environment_label();
                    let shown = match machine.address() {
                        Some(address) => format!("{label} · {address}"),
                        None => label.to_owned(),
                    };
                    if !machines.contains(&shown) {
                        machines.push(shown);
                    }
                }
                let picked = (self.selected_project.as_ref()).is_some_and(|id| group.contains(id));
                let choice = ProjectChoice {
                    project: group.representative.clone(),
                    archived: group.is_archived(),
                    label: group.label,
                    place: String::new(),
                    picked,
                };
                (choice, machines.join(", "))
            })
            .collect();
        choices.sort_by_cached_key(|(choice, _)| normalize(&choice.label));
        let names: Vec<(String, String)> = (choices.iter())
            .map(|(choice, machines)| (choice.label.clone(), machines.clone()))
            .collect();
        let listed = choices.into_iter().map(|(mut choice, machines)| {
            let root = choice.project.workspace_root.clone();
            let alike = names.iter().filter(|(name, _)| *name == choice.label);
            let twins = alike.clone().filter(|(_, on)| *on == machines).count() > 1;
            choice.place = match (alike.count() > 1, twins) {
                (false, _) if several => root,
                (false, _) => String::new(),
                (true, true) => format!("{machines} · {root}"),
                (true, false) => machines,
            };
            choice
        });
        listed.collect()
    }

    /// `ProjectScopeMenu`.
    fn scope_projects(
        &mut self,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let choices = self.project_choices(cx);
        let picked = choices.iter().find(|choice| choice.picked);
        let mark = |choice: &ProjectChoice| {
            let project = Some(&choice.project);
            crate::project_icon::project_icon(project, &choice.project.title, dp(14.), theme)
                .into_any_element()
        };
        let menu = ScopeMenu {
            id: "scope-project",
            search: "scope-project-search",
            placeholder: t("Search projects"),
            leading: picked.map(mark),
            label: match picked {
                Some(choice) => choice.label.clone(),
                None if self.selected_project.is_some() => t("Unavailable project").into(),
                None => t("All projects").into(),
            },
            all: t("All projects"),
            all_picked: self.selected_project.is_none(),
            pick_all: Rc::new(|this, cx| this.pick_project(None, cx)),
        };
        let options = choices.iter().map(|choice| {
            let mut place: Vec<&str> = Vec::new();
            place.extend(choice.archived.then(|| t("Archived")));
            place.extend((!choice.place.is_empty()).then_some(choice.place.as_str()));
            let id = choice.project.id.clone();
            ScopeOption {
                id: id.clone(),
                label: choice.label.clone(),
                place: place.join(" · "),
                mark: Some(mark(choice)),
                picked: choice.picked,
                pick: Rc::new(move |this, cx| this.pick_project(Some(id.clone()), cx)),
            }
        });
        let options = options.collect();
        self.scope_menu(menu, options, theme, window, cx)
    }

    /// `settingsScopeCheckoutChoices`: the checkouts of the picked project where all in scope are
    /// on one machine, which only their own menu can tell apart.
    fn checkout_choices(&self, cx: &gpui_kit::App) -> Vec<(ServerKey, String, String)> {
        let Some(id) = self.selected_project.as_ref().filter(|_| self.in_project()) else {
            return Vec::new();
        };
        let host = self.host.read(cx);
        let machine = self.shown_scope(cx);
        let groups = crate::project_groups::groups(host, cx);
        let group = groups.iter().find(|group| group.contains(id));
        let members: Vec<(ServerKey, String, String)> = group
            .into_iter()
            .flat_map(|group| &group.members)
            .filter(|member| machine.is_none_or(|machine| member.server == machine))
            .map(|member| {
                let root = member.workspace_root.clone();
                (member.server, member.id.clone(), root)
            })
            .collect();
        let together = members.iter().all(|(server, ..)| *server == members[0].0);
        if members.len() > 1 && together {
            members
        } else {
            Vec::new()
        }
    }

    /// The one machine the scope is about, if it is.
    fn shown_scope(&self, cx: &gpui_kit::App) -> Option<ServerKey> {
        let one = (self.page.single_environment()).then(|| self.session.read(cx).key);
        self.scope.or(one)
    }

    /// `CheckoutScopeMenu`.
    fn scope_checkouts(
        &mut self,
        checkouts: &[(ServerKey, String, String)],
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let name = |root: &str| {
            let folder = root.trim_end_matches(['/', '\\']);
            folder
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(folder)
                .to_owned()
        };
        let is_picked = |id: &String| self.checkout.as_ref() == Some(id);
        let picked = checkouts.iter().find(|(_, id, _)| is_picked(id));
        let label = match picked {
            Some((_, _, root)) => {
                let own = name(root);
                let alike = checkouts.iter().filter(|(_, _, other)| name(other) == own);
                if alike.count() > 1 { root.clone() } else { own }
            }
            None if self.checkout.is_some() => t("Unavailable checkout").into(),
            None => t("All checkouts").into(),
        };
        let menu = ScopeMenu {
            id: "scope-checkout",
            search: "scope-checkout-search",
            placeholder: t("Search checkouts"),
            leading: Some(icon("folder", dp(14.), theme.muted_foreground).into_any_element()),
            label,
            all: t("All checkouts"),
            all_picked: self.checkout.is_none(),
            pick_all: Rc::new(|this, cx| {
                this.checkout = None;
                this.close_editors();
                cx.notify();
            }),
        };
        let options = checkouts.iter().map(|(server, id, root)| {
            let (server, chosen) = (*server, id.clone());
            ScopeOption {
                id: id.clone(),
                label: name(root),
                place: root.clone(),
                mark: None,
                picked: is_picked(id),
                pick: Rc::new(move |this, cx| {
                    this.set_scope(Some(server), cx);
                    this.checkout = Some(chosen.clone());
                    this.close_editors();
                }),
            }
        });
        let options = options.collect();
        self.scope_menu(menu, options, theme, window, cx)
    }

    /// `ScopeMenu`: a menu, or with more than six options a list to search.
    fn scope_menu(
        &mut self,
        menu: ScopeMenu,
        options: Vec<ScopeOption>,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        const SEARCHED_FROM: usize = 7;
        let ScopeMenu {
            id: menu_id,
            search,
            ..
        } = menu;
        let trigger = scope_trigger(menu_id, menu.leading, menu.label, theme, cx);
        if self.open_menu.as_deref() != Some(menu_id) {
            self.inputs.remove(search);
            return div().relative().child(trigger).into_any_element();
        }
        let searched = options.len() >= SEARCHED_FROM;
        let field = searched.then(|| {
            let fresh = !self.inputs.contains_key(search);
            let input = self.input(search, menu.placeholder, "", window, cx);
            if fresh {
                let typed = cx.subscribe(&input, |_, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        cx.notify();
                    }
                });
                self.field_subscriptions.push(typed);
            }
            input
        });
        let query = field.as_ref().map(|input| input.read(cx).value());
        let query = normalize(query.unwrap_or_default().trim());
        let row = |id: String, content: AnyElement, checked: bool, pick: Action| {
            let id = SharedString::from(format!("{menu_id}-{id}"));
            crate::menu::radio_row(id, content, checked, theme)
                .children(crate::menu::tick(checked, theme))
                .on_click(cx.listener(move |this, _, _, cx| pick(this, cx)))
                .into_any_element()
        };
        let mut rows = Vec::new();
        if normalize(menu.all).contains(&query) {
            let all = div().flex_1().min_w_0().truncate().child(menu.all);
            let all = all.into_any_element();
            rows.push(row("all".into(), all, menu.all_picked, menu.pick_all));
            if !searched && !options.is_empty() {
                rows.push(crate::menu::separator(theme).into_any_element());
            }
        }
        for option in options {
            let found = format!("{} {}", option.label, option.place);
            if !normalize(&found).contains(&query) {
                continue;
            }
            let line = div().flex().h(dp(20.)).items_center();
            let place = (!option.place.is_empty()).then(|| {
                div()
                    .truncate()
                    .text_xs()
                    .line_height(dp(16.))
                    .text_color(theme.muted_foreground)
                    .child(option.place)
            });
            let content = div()
                .flex()
                .flex_1()
                .min_w_0()
                .items_start()
                .gap_2()
                .children(option.mark.map(|mark| line.child(mark)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(div().truncate().child(option.label))
                        .children(place),
                );
            let content = content.into_any_element();
            rows.push(row(option.id, content, option.picked, option.pick));
        }
        let popup_id = SharedString::from(format!("{menu_id}-popup"));
        let popup = match field {
            Some(input) => {
                let handle = input.read(cx).focus_handle(cx);
                let focused = handle.is_focused(window);
                let empty = rows.is_empty().then(|| {
                    div()
                        .p_2()
                        .text_center()
                        .text_sm()
                        .line_height(dp(20.))
                        .text_color(theme.muted_foreground)
                        .child(t("No matches found."))
                });
                let list = crate::menu::List::new(SharedString::from(format!("{menu_id}-list")));
                crate::menu::panel(theme)
                    .searched_by(handle, !query.is_empty())
                    .id(popup_id)
                    .w(dp(320.))
                    .child(crate::menu::search_field_sized(
                        &input, focused, None, theme,
                    ))
                    .children(empty)
                    .when(!rows.is_empty(), |popup| {
                        popup.child(list.max_h(dp(288.)).p_1().children(rows))
                    })
            }
            None => crate::menu::surface(theme)
                .id(popup_id)
                .w(dp(298.))
                .children(rows),
        };
        let popup = popup.on_mouse_down_out(cx.listener(|this, _, _, cx| this.pressed_outside(cx)));
        div()
            .relative()
            .child(trigger)
            .child(
                gpui_kit::deferred(div().absolute().top(dp(32.)).left_0().child(popup))
                    .with_priority(1),
            )
            .into_any_element()
    }

    /// `EnvironmentScopeMenu`.
    fn scope_environments(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        const ID: &str = "scope-environment";
        let host = self.host.read(cx);
        let single = self.page.single_environment();
        let picked = (single || self.scope.is_some()).then(|| self.session.read(cx).key);
        let mut machines = host.listed_machines();
        if self.in_project()
            && let Some(id) = &self.selected_project
        {
            let groups = crate::project_groups::groups(host, cx);
            if let Some(group) = groups.iter().find(|group| group.contains(id)) {
                let members = &group.members;
                machines.retain(|machine| members.iter().any(|m| m.server == machine.key));
            }
        }
        let shown = picked.map(|key| host.machine(key));
        let trigger = scope_trigger(
            ID,
            shown.map(|machine| {
                icon(machine.icon(), dp(14.), theme.muted_foreground).into_any_element()
            }),
            shown.map_or_else(
                || t("All environments").into(),
                |machine| host.distinct_label(machine),
            ),
            theme,
            cx,
        );
        let mut rows = Vec::new();
        if self.open_menu.as_deref() == Some(ID) {
            if !single {
                rows.push(
                    crate::menu::radio(
                        "scope-environment-all",
                        Some(icon("layers", dp(14.), theme.foreground).into_any_element()),
                        t("All environments"),
                        picked.is_none(),
                        theme,
                    )
                    .children(crate::menu::tick(picked.is_none(), theme))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.open_menu = None;
                        this.set_scope(None, cx);
                    }))
                    .into_any_element(),
                );
                rows.push(crate::menu::separator(theme).into_any_element());
            }
            for (index, machine) in machines.iter().enumerate() {
                if index > 0 && !machine.saved.pinned && machines[index - 1].saved.pinned {
                    rows.push(crate::menu::separator(theme).into_any_element());
                }
                rows.push(scope_environment(
                    machine,
                    picked == Some(machine.key),
                    machines.len() > 1,
                    theme,
                    cx,
                ));
            }
        }
        let popup = (!rows.is_empty()).then(|| {
            gpui_kit::deferred(
                div().absolute().top(dp(32.)).left_0().child(
                    crate::menu::surface(theme)
                        .id("scope-environment-popup")
                        .w(dp(298.))
                        .on_mouse_down_out(cx.listener(|this, _, _, cx| this.pressed_outside(cx)))
                        .children(rows),
                ),
            )
            .with_priority(1)
        });
        div()
            .relative()
            .child(trigger)
            .children(popup)
            .into_any_element()
    }
}

/// One of the menus of the scope sentence.
struct ScopeMenu {
    id: &'static str,
    /// The key of its search field.
    search: &'static str,
    placeholder: &'static str,
    leading: Option<AnyElement>,
    label: String,
    /// The first row, which picks none in particular.
    all: &'static str,
    all_picked: bool,
    pick_all: Action,
}

struct ScopeOption {
    id: String,
    label: String,
    place: String,
    mark: Option<AnyElement>,
    picked: bool,
    pick: Action,
}

/// A project the page can be about.
pub(crate) struct ProjectChoice {
    pub project: t3_client::t3_protocol::shell::ProjectShell,
    pub label: String,
    pub archived: bool,
    /// Its folder or machines, where the name alone would not do.
    pub place: String,
    pub picked: bool,
}

/// A scope menu's button (`Button variant="outline" size="sm"`).
fn scope_trigger(
    id: &'static str,
    leading: Option<AnyElement>,
    label: String,
    theme: &Theme,
    cx: &Context<SettingsView>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    widgets::outline_button_with(id, leading, label, false, theme)
        .child(
            icon("chevron-down", dp(14.), fade(theme.muted_foreground, 0.7))
                .mx(dp(widgets::ICON_INSET)),
        )
        .on_click(cx.listener(move |this, _, _, cx| this.toggle_menu(id, cx)))
}

/// `ScopeOptionLabel`: the machine, its address, "Offline" and its pin.
fn scope_environment(
    machine: &Machine,
    selected: bool,
    addressed: bool,
    theme: &Theme,
    cx: &Context<SettingsView>,
) -> AnyElement {
    let key = machine.key;
    let muted = theme.muted_foreground;
    let pinned = machine.saved.pinned;
    let group = SharedString::from(format!("scope-environment-{key}"));
    let hover = theme.accent;
    let small = |text: SharedString| {
        div()
            .truncate()
            .text_xs()
            .line_height(dp(16.))
            .text_color(muted)
            .child(text)
    };
    let address = machine.address().filter(|_| addressed);
    let content = div()
        .flex()
        .flex_1()
        .min_w_0()
        .items_start()
        .gap_2()
        .child(div().flex().h(dp(20.)).items_center().child(icon(
            machine.icon(),
            dp(14.),
            theme.foreground,
        )))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(div().truncate().child(machine.saved.label.clone()))
                .children(address.map(|address| small(address.into()))),
        );
    crate::menu::radio_row(group.clone(), content, selected, theme)
        .children(crate::menu::tick(selected, theme))
        .group(group.clone())
        .children((!machine.is_connected()).then(|| small(t("Offline").into()).flex_none()))
        .child(
            div()
                .id("pin")
                .flex()
                .flex_none()
                .size(dp(24.))
                .items_center()
                .justify_center()
                .rounded(radius())
                .hover(move |style| style.bg(hover))
                .when(!pinned, |pin| {
                    pin.opacity(0.)
                        .group_hover(group, |style| style.opacity(1.))
                })
                .child(icon("pin", dp(14.), muted))
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.host.update(cx, |host, cx| {
                        host.edit_machine(key, cx, |saved| saved.pinned = !pinned);
                    });
                })),
        )
        .on_click(cx.listener(move |this, _, _, cx| {
            this.open_menu = None;
            this.set_scope(Some(key), cx);
        }))
        .into_any_element()
}

/// `max-md`: no room for the navigation's labels.
fn narrow(window: &Window) -> bool {
    window.viewport_size().width < px(768.)
}

/// Whether a text field has focus, where `/` must type.
fn text_focused(window: &Window, cx: &gpui_kit::App, view: &SettingsView) -> bool {
    view.inputs
        .values()
        .chain(std::iter::once(&view.search))
        .any(|input| input.read(cx).focus_handle(cx).is_focused(window))
}

/// `hasSecretProvidersEnvironment`: some secret provider is configured and enabled.
fn secret_providers_enabled(settings: &Value) -> bool {
    settings["secretProviders"]
        .as_object()
        .is_some_and(|providers| !providers.is_empty())
}

impl Render for SettingsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.window_height.set(window.viewport_size().height);
        let theme = theme(cx).clone();
        if self.alone {
            let dialog = pages::wizard::overlay(self, &theme, window, cx);
            return div()
                .id("settings-alone")
                .absolute()
                .inset_0()
                .children(dialog)
                .into_any_element();
        }
        if let Some(fold) = jump::take_fold() {
            self.unfolded.insert(fold.to_owned());
        }
        jump::follow(&self.scroll);
        self.read_project_files(cx);
        let backdrop = crate::ui::backdrop(&theme);
        let viewport = window.viewport_size();
        // `sm:p-6 lg:p-10`; the popup stops at 80rem x 60rem.
        let inset = if viewport.width >= px(1024.) {
            dp(40.)
        } else if viewport.width >= px(640.) {
            dp(24.)
        } else {
            px(0.)
        };
        let mut nav = Some(self.nav(&theme, window, cx));
        let over = narrow(window) && self.wide_nav;
        let header = self.header(&theme, cx);
        let popup = (viewport.width - inset * 2.).min(dp(1280.)) - px(2.);
        let rail = dp(if narrow(window) { 56. } else { 240. });
        let column = (popup - rail - dp(60.)).min(dp(848.)) - px(2.);
        widgets::set_place(column / dp(1.));
        let mut content = pages::render(self, &theme, window, cx);
        if !self.page.device_only() {
            content.insert(0, self.scope_sentence(&theme, window, cx));
        }
        // `shadow-2xl/40`.
        let shadow = crate::ui::css_shadow(gpui_kit::black().opacity(0.4), 25., 50., -12.);
        let leaving = self.leaving;
        div()
            .id("settings-modal")
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .p(inset)
            .bg(backdrop)
            .child(crate::ui::frost())
            .when(!leaving, |backdrop| {
                backdrop.occlude().on_mouse_down(
                    gpui_kit::MouseButton::Left,
                    cx.listener(|_, _, _, cx| cx.emit(SettingsEvent::Close)),
                )
            })
            .child(
                div()
                    .id("settings-popup")
                    .track_focus(&self.focus)
                    .key_context("Settings")
                    .relative()
                    .flex()
                    .size_full()
                    .max_w(dp(1280.))
                    .max_h(dp(960.))
                    .overflow_hidden()
                    .rounded(if inset > px(0.) { radius_2xl() } else { px(0.) })
                    .when(inset > px(0.), |popup| {
                        popup
                            .border_1()
                            .border_color(theme.border)
                            .shadow(vec![shadow])
                    })
                    .bg(theme.background)
                    .text_color(theme.foreground)
                    .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                        this.on_key(event, window, cx);
                    }))
                    .children((!over).then(|| nav.take()).flatten())
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .child(header)
                            .child(
                                div()
                                    .group("settings-content-area")
                                    .relative()
                                    .flex()
                                    .flex_col()
                                    .flex_1()
                                    .min_h_0()
                                    .child(
                                        div()
                                            .id(SharedString::from(format!(
                                                "settings-page-{}",
                                                self.page.path()
                                            )))
                                            .flex()
                                            .flex_col()
                                            .flex_1()
                                            .min_h_0()
                                            .overflow_y_scroll()
                                            .track_scroll(&self.scroll)
                                            // `scrollbar-gutter-both` + `px-6`.
                                            .px(dp(30.))
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_col()
                                                    .flex_none()
                                                    .min_h_full()
                                                    .w_full()
                                                    .max_w(dp(848.))
                                                    .mx_auto()
                                                    .pt_6()
                                                    .pb_12()
                                                    .gap_8()
                                                    .children(content),
                                            ),
                                    )
                                    .child(crate::ui::top_fade(theme.background))
                                    .child(crate::ui::scrollbar(
                                        &self.scroll,
                                        "settings-content-area",
                                        &theme,
                                    )),
                            ),
                    )
                    .children(nav),
            )
            .children(pages::wizard::overlay(self, &theme, window, cx))
            .with_animation(
                if leaving {
                    "settings-leave"
                } else {
                    "settings-enter"
                },
                Animation::new(MOTION).with_easing(crate::toast::cubic_bezier(0., 0., 0.58, 1.)),
                move |modal, delta| modal.opacity(if leaving { 1. - delta } else { delta }),
            )
            .into_any_element()
    }
}

/// A page section: the shared row group under a title.
pub fn page_section(id: &str, title: &str, rows: Vec<AnyElement>, theme: &Theme) -> AnyElement {
    widgets::section(
        SharedString::from(id.to_owned()),
        title.to_owned(),
        None,
        None,
        widgets::group(rows, theme),
        theme,
    )
    .into_any_element()
}
