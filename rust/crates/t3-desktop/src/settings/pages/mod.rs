//! The settings pages and the row builders they share.

mod add_provider;
mod agents;
pub mod appearance;
mod balancing;
mod chat;
pub mod color_picker;
mod combobox;
pub mod connections;
mod desktop_only;
mod device_host_editor;
mod devices;
pub mod diagnostics;
mod dialogs;
mod diffs;
mod environments;
mod environments_details;
pub mod environments_map;
mod environments_stack;
pub mod fleet;
mod font_previews;
mod general;
mod issue_trackers;
mod keybinding_when;
pub mod keybindings;
pub mod links;
mod maintenance;
mod mcp_server;
mod model_options;
mod more;
pub mod own_server;
pub mod pairing_link;
mod scheduled_deliveries;
mod scheduled_editor;
pub mod scheduled_tasks;
pub use more::LICENSES_SEARCH_OPEN;
mod project;
mod provider_models;
mod provider_sections;
mod provider_setup;
pub mod providers;
pub mod row_layout;
pub mod source_control;
mod source_control_hosts;
mod storage;
mod theme_collection;
mod threads;
pub(crate) mod tools;
pub mod voice;
pub mod wizard;
mod worktrees;

use gpui_kit::Focusable as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Context, InteractiveElement, IntoElement, KeyDownEvent, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, deferred, div, px,
};
use serde_json::Value;

use super::widgets::{self, Row};
use super::{Page, SettingsView, store};
use crate::i18n::t;
use crate::prefs::dp;
use crate::theme::Theme;
use crate::ui::Tipped as _;

/// `SettingsUnavailableGroup`: an info line, then the rows dimmed.
pub fn unavailable(message: &str, rows: Vec<AnyElement>, theme: &Theme) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .py(dp(6.))
        .bg(widgets::fade(theme.muted, 0.2))
        .child(
            div()
                .flex()
                .items_start()
                .gap_2()
                .px_4()
                .py_2()
                .text_xs()
                .line_height(dp(19.5))
                .text_color(theme.muted_foreground)
                .child(
                    div()
                        .mt(dp(2.))
                        .child(crate::ui::icon("info", dp(14.), theme.warning)),
                )
                .child(message.to_owned()),
        )
        .children(rows)
        .into_any_element()
}

fn theme_of(cx: &App) -> &Theme {
    crate::ui::theme(cx)
}

/// Loads what a page reads from the server when it opens.
pub fn opened(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    match view.page {
        Page::Archived => view.load(
            "archived",
            "orchestration.getArchivedShellSnapshot",
            serde_json::json!({}),
            cx,
        ),
        Page::Licenses => load_licenses(view, cx),
        Page::About => crate::cli_command::refresh(cx),
        // `scheduledTasks.subscribe`'s first snapshot; a server without it answers with an error.
        Page::Diagnostics => diagnostics::load(view, cx),
        Page::Devices => view.load_stream(
            "device-state",
            "subscribeDeviceState",
            serde_json::json!({}),
            cx,
        ),
        Page::Access => {
            view.load_stream(
                "auth-access",
                "subscribeAuthAccess",
                serde_json::json!({}),
                cx,
            );
        }
        Page::ScheduledTasks => view.load_stream(
            "scheduled-tasks",
            "scheduledTasks.subscribe",
            serde_json::json!({}),
            cx,
        ),
        Page::Tools => {
            view.load(
                "mcp-gateway",
                "mcpGateway.servers",
                serde_json::json!({}),
                cx,
            );
            view.load(
                "agent-mcp",
                "tools.agentMcpServers",
                serde_json::json!({}),
                cx,
            );
        }
        Page::SourceControl => {
            view.load(
                "source-control",
                "server.discoverSourceControl",
                serde_json::json!({}),
                cx,
            );
            view.load(
                "issue-trackers",
                "issueTrackers.list",
                serde_json::json!({}),
                cx,
            );
        }
        _ => {}
    }
}

/// `useNowSecond`: repaints with the clock's next second, while the caller keeps asking.
fn tick(view: &mut SettingsView, id: &str, cx: &mut Context<SettingsView>) {
    if view
        .scratch
        .insert(id.to_owned(), Value::Bool(true))
        .is_some()
    {
        return;
    }
    let id = id.to_owned();
    cx.spawn(async move |this, cx| {
        cx.background_executor()
            .timer(crate::time::until_next(1000))
            .await;
        let _ = this.update(cx, |this, cx| {
            this.scratch.remove(&id);
            cx.notify();
        });
    })
    .detach();
}

/// `third-party-licenses.json` from the server's origin, as the web app fetches it from its own.
fn load_licenses(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    if view.data.contains_key("licenses") {
        return;
    }
    view.data.insert("licenses".into(), super::Load::Loading);
    let Some(base) = view.session.read(cx).server_url() else {
        view.data.insert(
            "licenses".into(),
            super::Load::Failed(t("The license manifest could not load.").into()),
        );
        return;
    };
    let url = format!("{}/third-party-licenses.json", base.trim_end_matches('/'));
    let request = crate::bridge::spawn(async move {
        let response = reqwest::get(url).await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        response.json::<Value>().await.ok()
    });
    cx.spawn(async move |this, cx| {
        let result = request.await.flatten();
        let _ = this.update(cx, |this, cx| {
            this.data.insert(
                "licenses".into(),
                match result {
                    Some(manifest) => super::Load::Ready(manifest),
                    None => super::Load::Failed(t("The license manifest could not load.").into()),
                },
            );
            cx.notify();
        });
    })
    .detach();
}

/// The page's sections, top to bottom.
pub fn render(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    match view.page {
        Page::General => general::render(view, theme, window, cx),
        Page::Chat => chat::render(view, theme, window, cx),
        Page::Diffs => diffs::render(view, theme, window, cx),
        Page::Threads => threads::render(view, theme, window, cx),
        Page::SnapShot => desktop_only::snap_shot(view, theme, window, cx),
        Page::Browser => desktop_only::browser(view, theme, window, cx),
        Page::Devices => devices::render(view, theme, window, cx),
        Page::Worktrees => worktrees::render(view, theme, window, cx),
        Page::Maintenance => maintenance::render(view, theme, window, cx),
        Page::Labs => more::labs(view, theme, window, cx),
        Page::Keybindings => keybindings::render(view, theme, window, cx),
        Page::Providers => providers::render(view, theme, window, cx),
        Page::Appearance => appearance::render(view, theme, window, cx),
        Page::SourceControl => source_control::render(view, theme, window, cx),
        Page::Projects => agents::projects(view, theme, window, cx),
        Page::ScheduledTasks => scheduled_tasks::page(view, theme, window, cx),
        Page::Tools => tools::render(view, theme, window, cx),
        Page::Connections => environments::render(view, theme, window, cx),
        Page::Access => connections::access(view, theme, window, cx),
        Page::Diagnostics => diagnostics::render(view, theme, window, cx),
        Page::Voice => voice::render(view, theme, window, cx),
        Page::About => more::about(view, theme, window, cx),
        Page::Archived => more::archived(view, theme, window, cx),
        Page::Licenses => more::licenses(view, theme, window, cx),
        page => vec![unported(page, theme)],
    }
}

fn unported(page: Page, theme: &Theme) -> AnyElement {
    div()
        .text_sm()
        .line_height(dp(20.))
        .text_color(theme.muted_foreground)
        .child(format!(
            "{} is not available in this client yet.",
            page.label()
        ))
        .into_any_element()
}

/// One option of a select.
#[derive(Clone)]
pub struct Choice {
    pub value: Value,
    pub label: SharedString,
    /// What the trigger shows when this option is picked, if not the label.
    pub selected_label: Option<SharedString>,
    /// Colour dots before the label (the diff colour schemes).
    pub swatches: Vec<gpui_kit::Hsla>,
    /// A 14px muted icon before the label, in the list and the trigger.
    pub icon: Option<&'static str>,
    /// A second line under the label in the list.
    pub description: Option<SharedString>,
    pub disabled: bool,
    /// The heading of the group this option begins.
    pub heading: Option<SharedString>,
    /// A 16px mark before the label, in the list and the trigger.
    pub mark: Option<Mark>,
    /// Muted words after the label in the trigger.
    pub suffix: Option<SharedString>,
    /// Listed, but dimmed and not to be picked.
    pub inert: bool,
    /// Only the trigger shows it.
    pub hidden: bool,
}

/// Draws a mark, a plain one in the given ink.
pub type Mark = std::rc::Rc<dyn Fn(gpui_kit::Hsla, &Theme) -> AnyElement>;

/// The width of a select that grows with its label from the 160 px every row's one has
/// (`[&_[data-slot=select-trigger]]:min-w-40`).
pub const FIT: f32 = 0.;

/// The `xs`, `sm` and default sizes of a `SelectTrigger`: 24, 28 and 32 px high.
#[derive(Clone, Copy)]
pub enum SelectSize {
    Tiny,
    Small,
    Default,
}

impl SelectSize {
    fn height(self) -> f32 {
        match self {
            Self::Tiny => 24.,
            Self::Small => 28.,
            Self::Default => 32.,
        }
    }
}

impl Choice {
    pub fn new(value: impl Into<Value>, label: impl Into<SharedString>) -> Self {
        Self {
            value: value.into(),
            label: label.into(),
            selected_label: None,
            swatches: Vec::new(),
            icon: None,
            description: None,
            disabled: false,
            heading: None,
            mark: None,
            suffix: None,
            inert: false,
            hidden: false,
        }
    }

    fn is_listed(&self) -> bool {
        !self.disabled && !self.hidden
    }
}

pub fn choices(pairs: &[(&'static str, &'static str)]) -> Vec<Choice> {
    pairs
        .iter()
        .map(|(value, label)| Choice::new(*value, t(label)))
        .collect()
}

fn swatch_row(swatches: &[gpui_kit::Hsla]) -> impl IntoElement {
    div().flex().flex_none().items_center().gap_1().children(
        swatches
            .iter()
            .map(|color| div().size(dp(8.)).rounded_full().bg(*color)),
    )
}

/// `(label, changed)` for every device setting `useSettingsRestore` resets that this client keeps.
const RESTORABLE: &[(&str, &str)] = &[
    ("appearanceContrast", "Contrast"),
    ("glassOpacity", "Glass opacity"),
    ("diffColorScheme", "Diff colors"),
    ("chatWidth", "Chat width"),
    ("htmlPreviewWidth", "HTML preview width"),
    ("effortDisplay", "Effort display"),
    ("mathRenderingEnabled", "Render math"),
    ("panelAnimationDurationMs", "Panel animations"),
    (
        "environmentIdentificationMode",
        "Environment identification",
    ),
    ("language", "Language"),
    ("usageLimitsShowUsed", "Show usage consumed"),
    ("timestampFormat", "Time format"),
    ("notificationMode", "Thread notifications"),
    ("inAppNotificationsEnabled", "In-app notifications"),
    ("sidebarProjectGroupingMode", "Project Grouping"),
    ("sidebarProjectSortOrder", "Project order"),
    ("sidebarWorkingShelfEnabled", "Working section"),
    ("wordWrap", "Word wrap"),
    ("persistComposerContextStrip", "Composer context"),
    ("diffFilesCollapsed", "Default diff file state"),
    ("diffIgnoreWhitespace", "Diff whitespace changes"),
    ("diffLayout", "Diff layout"),
    (
        "proactivePanelsEnabled",
        "Open subagents, pull requests, and changes panels proactively",
    ),
    ("showSkillsInSlashMenu", "Show skills in slash menu"),
    ("composerRichTextEnabled", "Rich text composer"),
    ("sendShortcut", "Send shortcut"),
    ("followUpBehavior", "Follow-up behavior"),
    ("sideThreadOpenTarget", "Open subagents and side chats in"),
    ("toolCallVisibility", "Tool calls in chat"),
    ("screenReaderAnnouncements", "Screen reader announcements"),
    ("screenReaderWindowTitle", "Screen reader window title"),
    ("confirmThreadUnpin", "Unpin confirmation"),
    ("confirmThreadArchive", "Archive confirmation"),
    ("confirmTerminalClose", "Terminal close confirmation"),
    ("confirmQuit", "Quit shortcut"),
    ("confirmThreadDelete", "Delete confirmation"),
];

/// The labels "Restore device defaults" would reset (`changedSettingLabels`).
pub fn changed_device_settings(cx: &mut App) -> Vec<&'static str> {
    let mut labels = Vec::new();
    if !store::client_value("hiddenNavigationEntries", cx)
        .as_array()
        .is_none_or(Vec::is_empty)
    {
        labels.push(t("Navigation entries"));
    }
    if crate::appearance_mode(cx) != crate::theme::AppearanceMode::System {
        labels.push(t("Theme"));
    }
    for (key, label) in RESTORABLE {
        if store::client_value(key, cx) != store::default_of(key) {
            labels.push(t(label));
        }
    }
    labels
}

/// Asks, then resets them (`restoreDefaults`).
pub fn restore_device_defaults(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    let labels = changed_device_settings(cx);
    if labels.is_empty() {
        return;
    }
    cx.emit(super::SettingsEvent::Confirm {
        title: t("Restore default settings?").into(),
        description: tr!("This will reset: {settings}.", settings = labels.join(", ")).into(),
        answer: None,
        action: super::ConfirmAction::RestoreDefaults,
    });
    let _ = view;
}

pub fn apply_restore_defaults(cx: &mut App) {
    let mut entries: Vec<(String, Value)> = RESTORABLE
        .iter()
        .map(|(key, _)| ((*key).to_owned(), store::default_of(key)))
        .collect();
    entries.push(("hiddenNavigationEntries".into(), Value::Array(Vec::new())));
    store::set_client(entries, cx);
    crate::set_appearance_mode(crate::theme::AppearanceMode::System, cx);
}

/// The settings whose rows have no `resetAction`.
const WITHOUT_RESET: [&str; 14] = [
    "enableDeviceSupport",
    "enableAgentDeviceAccess",
    "threadGroupsEnabled",
    "guestSharingEnabled",
    "workflowsEnabled",
    "backgroundCompactionEnabled",
    "mcpGatewayEnabled",
    "simlockDeviceHostsEnabled",
    "autoResumeLimitedThreads",
    "snoozeLimitedThreads",
    "sidebarAutoSettleKeepPullRequests",
    "reviewGuidesEnabled",
    "reviewGuideModelSelection",
    "sourceControlWriterModelSelection",
];

impl SettingsView {
    /// `serverConfig.environment.capabilities[name] === true`.
    pub fn capability(&self, name: &str, cx: &App) -> bool {
        self.session
            .read(cx)
            .server_config
            .get("environment")
            .and_then(|environment| environment.get("capabilities"))
            .and_then(|capabilities| capabilities.get(name))
            .and_then(Value::as_bool)
            == Some(true)
    }

    /// The input behind `text_field`, without its frame (a number field's middle).
    #[allow(clippy::too_many_arguments)]
    pub fn bare_text_field(
        &mut self,
        id: &str,
        value: &str,
        placeholder: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
        commit: impl Fn(&mut Self, String, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        self.unframed_field(id, value, placeholder, window, cx, commit)
            .into_any_element()
    }

    /// `bare_text_field` while it can still be styled.
    #[allow(clippy::too_many_arguments)]
    pub fn unframed_field(
        &mut self,
        id: &str,
        value: &str,
        placeholder: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
        commit: impl Fn(&mut Self, String, &mut Context<Self>) + 'static,
    ) -> gpui_kit::component::input::Input {
        let fresh = !self.inputs.contains_key(id);
        let input = self.input(id, placeholder, value, window, cx);
        if fresh {
            // A search field re-renders the page as it is typed in.
            let live = id.ends_with("-search")
                || id.starts_with("dialog-")
                || id.starts_with("kb-when-expr:");
            let draft = id.starts_with("dialog-");
            let commit = std::rc::Rc::new(commit);
            let last = std::rc::Rc::new(std::cell::RefCell::new(value.to_owned()));
            self.field_subscriptions.push(cx.subscribe_in(
                &input,
                window,
                move |this, input, event: &gpui_kit::component::input::InputEvent, _, cx| {
                    use gpui_kit::component::input::InputEvent;
                    // Focus and blur too: a dialog field draws its focus ring.
                    if live
                        && matches!(
                            event,
                            InputEvent::Change | InputEvent::Focus | InputEvent::Blur
                        )
                    {
                        cx.notify();
                    }
                    // A dialog draft keeps every keystroke: an unfocused field shows its draft,
                    // and focus can leave without a blur (Tab to the next field).
                    if matches!(event, InputEvent::Blur | InputEvent::PressEnter { .. })
                        || (draft && matches!(event, InputEvent::Change))
                    {
                        let text = input.read(cx).value().to_string();
                        if *last.borrow() != text {
                            *last.borrow_mut() = text.clone();
                            commit(this, text, cx);
                        }
                    }
                },
            ));
        } else if !id.ends_with("-search")
            && !input.read(cx).focus_handle(cx).is_focused(window)
            && input.read(cx).value().as_ref() != value
        {
            let value = value.to_owned();
            input.update(cx, |input, cx| input.set_value(value, window, cx));
        }
        gpui_kit::component::input::Input::new(&input)
            .appearance(false)
            .px_0()
            .h(dp(26.))
            .text_sm()
    }

    /// `DraftInput`: a text field that commits on blur or Enter, showing `value` while unfocused.
    #[allow(clippy::too_many_arguments)]
    pub fn text_field(
        &mut self,
        id: &str,
        value: &str,
        placeholder: &str,
        width: Option<f32>,
        window: &mut Window,
        cx: &mut Context<Self>,
        commit: impl Fn(&mut Self, String, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        let input = self.bare_text_field(id, value, placeholder, window, cx, commit);
        widgets::field(theme_of(cx), width)
            .child(div().flex_1().min_w_0().child(input))
            .into_any_element()
    }

    /// `Textarea rows={4}` under a row's title (`mt-3 max-w-2xl pb-3.5`); saves when it loses the
    /// focus.
    #[allow(clippy::too_many_arguments)]
    pub fn text_area(
        &mut self,
        id: &'static str,
        value: &str,
        hint: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
        commit: impl Fn(&mut Self, String, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        use gpui_kit::AppContext as _;
        use gpui_kit::component::Sizable as _;
        use gpui_kit::component::input::{InputEvent, Textarea, TextareaState};
        let area = if let Some(area) = self.areas.get(id) {
            area.clone()
        } else {
            let area = cx.new(|cx| {
                TextareaState::new(window, cx)
                    .auto_grow(4, 12)
                    .default_value(value.to_owned())
            });
            let edited = std::cell::Cell::new(false);
            self.field_subscriptions.push(cx.subscribe_in(
                &area,
                window,
                move |this, area, event: &InputEvent, _, cx| {
                    match event {
                        InputEvent::Change => edited.set(true),
                        InputEvent::Blur if edited.take() => {
                            let text = area.read(cx).value().trim().to_owned();
                            commit(this, text, cx);
                        }
                        _ => {}
                    }
                    cx.notify();
                },
            ));
            self.areas.insert(id.to_owned(), area.clone());
            area
        };
        let focused = area.read(cx).focus_handle(cx).is_focused(window);
        if !focused && area.read(cx).value().as_ref() != value {
            let value = value.to_owned();
            area.update(cx, |area, cx| area.set_value(value, window, cx));
        }
        let theme = theme_of(cx).clone();
        let frame = div()
            .relative()
            .rounded(crate::theme::radius())
            .border_1()
            .border_color(theme.input)
            .bg(widgets::field_bg(&theme))
            .shadow(widgets::shadow_xs(&theme))
            .text_sm()
            .line_height(dp(20.))
            .when(focused, |frame| widgets::focus_ring(frame, &theme))
            .when(area.read(cx).value().is_empty(), |frame| {
                frame.child(crate::ui::textarea_hint(hint, 11., 5., &theme))
            })
            .child(crate::ui::resizable(id, (90., 254.), move |height| {
                Textarea::new(&area)
                    .appearance(false)
                    .small()
                    .px(dp(3.))
                    .py(dp(3.))
                    .when_some(height, Textarea::h)
                    .into_any_element()
            }));
        div()
            .mt_3()
            .max_w(dp(672.))
            .pb(dp(14.))
            .child(frame)
            .into_any_element()
    }

    /// `AdvancedSettings`: a folded "Advanced" row closing a group; its rows show when open.
    pub fn advanced(
        &self,
        id: &str,
        rows: Vec<AnyElement>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let open = self.unfolded.contains(id);
        let muted = theme.muted_foreground;
        let foreground = theme.foreground;
        let fold_id = id.to_owned();
        let divider = widgets::fade(theme.border, 0.5);
        let ring = gpui_kit::BoxShadow {
            inset: true,
            ..crate::ui::outline(theme)
        };
        div()
            .flex()
            .flex_col()
            .child(
                div()
                    .id(SharedString::from(format!("{id}-advanced")))
                    .tab_index(0)
                    .when(!open, |row| row.rounded_b(dp(12.)))
                    .focus_visible(move |style| style.shadow(vec![ring]))
                    .flex()
                    .items_center()
                    .gap(dp(6.))
                    .min_h(dp(40.))
                    .px_4()
                    .text_xs()
                    .line_height(dp(16.))
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(muted)
                    .cursor_pointer()
                    .hover(move |style| style.text_color(foreground))
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_fold(&fold_id, cx)))
                    .child(crate::ui::icon(
                        if open {
                            "chevron-down"
                        } else {
                            "chevron-right"
                        },
                        dp(14.),
                        muted,
                    ))
                    .child(t("Advanced")),
            )
            .when(open, |fold| {
                fold.child(
                    div()
                        .flex()
                        .flex_col()
                        .border_t_1()
                        .border_color(divider)
                        .children(rows.into_iter().enumerate().map(move |(index, row)| {
                            div()
                                .when(index > 0, |row| row.border_t_1().border_color(divider))
                                .child(row)
                        })),
                )
            })
            .into_any_element()
    }

    /// What a setting's row shows after its title: the reset button while its value differs from
    /// the default, and where a machine's value comes from.
    pub fn reset_for(
        &self,
        id: &str,
        key: &'static str,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> super::lock::Saved {
        let default = store::default_of(key);
        let locked = self.lock(key, cx);
        let scope = self.project_scope(cx);
        if !scope.is_empty() && !store::is_client_key(key) {
            let own = (scope.iter()).any(|(at, _)| self.projects_own(*at, key, cx).is_some());
            let reset = (own && locked.is_none()).then(|| {
                widgets::reset_button(SharedString::from(format!("{id}-reset")), theme)
                    .tip(t("Reset to inherited value"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.update_project(&serde_json::Map::new(), &[key], cx);
                    }))
            });
            let source = self.value_source(id, key, theme, cx);
            let marks = (reset.is_some() || source.is_some()).then(|| {
                let marks = div().flex().gap(dp(6.));
                marks.children(reset).children(source).into_any_element()
            });
            return super::lock::Saved { marks, locked };
        }
        let resets = locked.is_none()
            && !WITHOUT_RESET.contains(&key)
            && (self.mixed(key, cx) || self.value(key, cx) != default);
        let reset = resets.then(|| {
            widgets::reset_button(SharedString::from(format!("{id}-reset")), theme)
                .tip(t("Reset to default"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.update(vec![(key, default.clone())], cx);
                }))
        });
        let source = self.value_source(id, key, theme, cx);
        let marks = (reset.is_some() || source.is_some()).then(|| {
            let marks = div().flex().gap(dp(6.));
            marks.children(reset).children(source).into_any_element()
        });
        super::lock::Saved { marks, locked }
    }

    /// A row whose control is a switch on a boolean setting.
    pub fn switch_row(
        &self,
        id: &str,
        description: impl IntoElement,
        key: &'static str,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.switch_settings(id, description, key, theme, cx)
            .render(theme)
    }

    /// [`Self::switch_row`] before it is drawn, for a row with others under it.
    pub fn switch_settings(
        &self,
        id: &str,
        description: impl IntoElement,
        key: &'static str,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Row {
        // Off for all, when the machines in scope disagree: the next press turns it on for all.
        let mixed = self.mixed(key, cx);
        let checked = !mixed && self.bool(key, cx);
        let toggle = move |this: &mut Self, cx: &mut Context<Self>| {
            this.update(vec![(key, Value::Bool(!checked))], cx);
        };
        let control = if mixed {
            widgets::mixed_switch(SharedString::from(format!("{id}-switch")), theme)
                .on_click(cx.listener(move |this, _, _, cx| toggle(this, cx)))
                .into_any_element()
        } else {
            self.switch(id, checked, toggle, theme, cx)
        };
        Row::new(super::title(id))
            .description_element(description)
            .reset(self.reset_for(id, key, theme, cx))
            .control(control)
    }

    pub fn switch(
        &self,
        id: &str,
        checked: bool,
        on_toggle: impl Fn(&mut Self, &mut Context<Self>) + 'static,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        widgets::switch(
            SharedString::from(format!("{id}-switch")),
            checked,
            false,
            theme,
        )
        .on_click(cx.listener(move |this, _, _, cx| on_toggle(this, cx)))
        .into_any_element()
    }

    /// A row whose control is a select on a string setting.
    #[allow(clippy::too_many_arguments)]
    pub fn select_row(
        &self,
        id: &str,
        description: &str,
        key: &'static str,
        options: Vec<Choice>,
        width: f32,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let current = if self.mixed(key, cx) {
            Value::from(t("Mixed"))
        } else {
            match self.value(key, cx) {
                Value::Null => super::value_source::built_in(key).map_or(Value::Null, Value::from),
                value => value,
            }
        };
        let control = self.select(
            id,
            &current,
            options,
            width,
            theme,
            cx,
            move |this, value, cx| {
                this.update(vec![(key, value)], cx);
            },
        );
        Row::new(super::title(id))
            .description(description.to_owned())
            .reset(self.reset_for(id, key, theme, cx))
            .control(control)
            .render(theme)
    }

    /// `Select` with `SelectPopup align="end" alignItemWithTrigger={false}`: the list opens
    /// under the trigger, right-aligned, at least as wide as it.
    #[allow(clippy::too_many_arguments)]
    pub fn select(
        &self,
        id: &str,
        current: &Value,
        options: Vec<Choice>,
        width: f32,
        theme: &Theme,
        cx: &mut Context<Self>,
        on_pick: impl Fn(&mut Self, Value, &mut Context<Self>) + Clone + 'static,
    ) -> AnyElement {
        let size = SelectSize::Small;
        self.select_as(id, current, options, width, size, theme, cx, on_pick)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn select_as(
        &self,
        id: &str,
        current: &Value,
        options: Vec<Choice>,
        width: f32,
        size: SelectSize,
        theme: &Theme,
        cx: &mut Context<Self>,
        on_pick: impl Fn(&mut Self, Value, &mut Context<Self>) + Clone + 'static,
    ) -> AnyElement {
        let menu_id = SharedString::from(format!("{id}-select"));
        let open = self.open_menu.as_ref() == Some(&menu_id);
        let picked = options.iter().find(|choice| &choice.value == current);
        let label: SharedString = picked.map_or_else(
            || SharedString::from(current.as_str().unwrap_or_default().to_owned()),
            |choice| {
                choice
                    .selected_label
                    .clone()
                    .unwrap_or(choice.label.clone())
            },
        );
        let swatches = picked
            .map(|choice| choice.swatches.clone())
            .unwrap_or_default();
        let picked_icon = picked.and_then(|choice| choice.icon);
        let mark = picked.and_then(|choice| choice.mark.clone());
        let suffix = picked.and_then(|choice| choice.suffix.clone());
        let lead = if !swatches.is_empty() {
            Some(swatch_row(&swatches).into_any_element())
        } else if let Some(mark) = mark {
            let mark = mark(theme.icon_muted, theme);
            // `gap-2` between it and the label, which the trigger itself sets 6px apart.
            let mark = div().mr(dp(2.)).opacity(0.8).child(mark);
            Some(mark.into_any_element())
        } else {
            picked_icon.map(|name| {
                crate::ui::icon(name, dp(14.), theme.muted_foreground).into_any_element()
            })
        };
        // Base UI takes an empty value for none.
        let placeholder = current == "" || picked.is_some_and(|choice| choice.disabled);
        let fits = width == FIT;
        let width = if fits { 160. } else { width };
        // `useTypeahead` of a closed trigger: letters pick at once.
        let at = options.iter().position(|choice| &choice.value == current);
        let listed = options.iter().enumerate();
        let listed = listed.filter(|(_, choice)| !open && choice.is_listed() && !choice.inert);
        let (names, values): (Vec<(usize, String)>, Vec<Value>) = listed
            .map(|(index, choice)| ((index, choice.label.to_string()), choice.value.clone()))
            .unzip();
        let typed_pick = on_pick.clone();
        let trigger =
            widgets::select_trigger_with(menu_id.clone(), lead, label, suffix, width, theme)
                .when(fits, |trigger| {
                    trigger.w_auto().min_w(dp(width)).max_w(dp(288.))
                })
                .map(|trigger| match size {
                    SelectSize::Tiny => trigger
                        .h(dp(24.))
                        .gap(dp(4.))
                        .pl(dp(7.))
                        .pr(dp(5.))
                        .rounded(dp(6.))
                        .text_xs()
                        .line_height(dp(16.)),
                    SelectSize::Small => trigger,
                    SelectSize::Default => trigger.h(dp(32.)).gap(dp(8.)).pl(dp(11.)).pr(dp(7.)),
                })
                .when(placeholder, |trigger| {
                    trigger.text_color(theme.muted_foreground)
                })
                .on_click(cx.listener({
                    let menu_id = menu_id.clone();
                    move |this, _, _, cx| this.toggle_menu(menu_id.clone(), cx)
                }))
                .capture_key_down(cx.listener({
                    let menu_id = menu_id.clone();
                    move |this, event: &KeyDownEvent, _, cx| {
                        let key = event.keystroke.key.as_str();
                        // Before the trigger's own Enter and Space, which would open the list again.
                        if this.open_menu.as_ref() == Some(&menu_id) {
                            this.select_key(&event.keystroke, cx);
                        } else if matches!(key, "down" | "up")
                            && !event.keystroke.modifiers.modified()
                        {
                            this.toggle_menu(menu_id.clone(), cx);
                            cx.stop_propagation();
                        } else if let Some(typed) = this.typed_so_far(&event.keystroke) {
                            cx.stop_propagation();
                            let row = widgets::select_typed(&names, at, &typed);
                            let row = names.iter().position(|(index, _)| Some(*index) == row);
                            if let Some(value) = row.map(|row| &values[row])
                                && at != row.map(|row| names[row].0)
                            {
                                typed_pick(this, value.clone(), cx);
                            }
                        }
                    }
                }));
        let popup = open.then(|| {
            // Where the highlighted row lies among those that are listed.
            let chosen_row = |at: Option<usize>| {
                let at = at?;
                let above = options[..at].iter().filter(|choice| choice.is_listed());
                Some(above.count())
            };
            let highlighted = self
                .menu_at
                .get()
                .or_else(|| options.iter().position(|choice| &choice.value == current));
            self.menu_at.set(highlighted);
            let chosen_row = chosen_row(highlighted);
            *self.menu_rows.borrow_mut() = options
                .iter()
                .enumerate()
                .filter(|(_, choice)| choice.is_listed() && !choice.inert)
                .map(|(index, choice)| {
                    let (on_pick, value) = (on_pick.clone(), choice.value.clone());
                    let pick: super::Action =
                        std::rc::Rc::new(move |this, cx| on_pick(this, value.clone(), cx));
                    (index, pick, choice.label.to_string())
                })
                .collect();
            let rows: Vec<AnyElement> = options
                .into_iter()
                .enumerate()
                .filter(|(_, choice)| choice.is_listed())
                .map(|(index, choice)| {
                    let selected = &choice.value == current;
                    let on_pick = on_pick.clone();
                    let value = choice.value.clone();
                    let lead = (!choice.swatches.is_empty())
                        .then(|| swatch_row(&choice.swatches).into_any_element());
                    let lead = lead.or_else(|| {
                        let mark = choice.mark.as_ref()?;
                        Some(mark(theme.muted_foreground, theme))
                    });
                    let heading = choice.heading.clone();
                    let inert = choice.inert;
                    let row = if let Some(description) = choice.description.clone() {
                        let hover = theme.accent;
                        div()
                            .id(SharedString::from(format!("{id}-option-{index}")))
                            .flex()
                            .flex_col()
                            .gap(dp(2.))
                            .min_w(dp(256.))
                            .px_2()
                            .py(dp(6.))
                            .rounded(dp(6.))
                            .cursor_pointer()
                            .hover(move |style| style.bg(hover))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(dp(6.))
                                    .text_sm()
                                    .line_height(dp(20.))
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(theme.foreground)
                                    .children(choice.icon.map(|name| {
                                        crate::ui::icon(name, dp(14.), theme.muted_foreground)
                                    }))
                                    .child(choice.label.clone()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .line_height(dp(16.))
                                    .text_color(theme.muted_foreground)
                                    .child(description),
                            )
                    } else {
                        widgets::select_item(
                            SharedString::from(format!("{id}-option-{index}")),
                            lead.or_else(|| {
                                choice.icon.map(|name| {
                                    crate::ui::icon(name, dp(14.), theme.muted_foreground)
                                        .into_any_element()
                                })
                            }),
                            choice.label.clone(),
                            selected,
                            false,
                            theme,
                        )
                    }
                    .map(|row| {
                        let highlighted = highlighted == Some(index);
                        widgets::select_row_fill(row, highlighted, selected, theme)
                    });
                    let row = if inert {
                        row.opacity(0.64).cursor_default().into_any_element()
                    } else {
                        row.on_hover(cx.listener(move |this, over: &bool, _, cx| {
                            if *over && this.menu_at.replace(Some(index)) != Some(index) {
                                cx.notify();
                            }
                        }))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open_menu = None;
                            on_pick(this, value.clone(), cx);
                            cx.notify();
                        }))
                        .into_any_element()
                    };
                    match heading {
                        Some(heading) => div()
                            .child(crate::menu::group_label(heading, theme))
                            .child(row)
                            .into_any_element(),
                        None => row,
                    }
                })
                .collect();
            let list = crate::ui::popup(theme)
                .id(SharedString::from(format!("{id}-popup")))
                .min_w(dp(width))
                .on_mouse_down_out(cx.listener(|this, _, _, cx| this.pressed_outside(cx)))
                .child(self.select_list(&menu_id, rows, chosen_row));
            // Above the trigger where there is no room below it.
            let trigger = gpui_kit::size(dp(width), dp(size.height()));
            let trigger = gpui_kit::Bounds::new(gpui_kit::Point::default(), trigger);
            // `align="end"` in a settings row, else `align="start"`.
            let (anchor, corner) = match size {
                SelectSize::Default => (gpui_kit::Anchor::TopLeft, gpui_kit::Anchor::BottomLeft),
                _ => (gpui_kit::Anchor::TopRight, gpui_kit::Anchor::BottomRight),
            };
            deferred(
                div()
                    .absolute()
                    .inset_0()
                    .when(fits, |place| place.left_auto().w(dp(width)))
                    .child(
                        gpui_kit::anchored()
                            .position_mode(gpui_kit::AnchoredPositionMode::Local)
                            .anchor(anchor)
                            .attach(trigger, corner)
                            .offset(gpui_kit::point(px(0.), dp(4.)))
                            .snap_to_window_with_margin(dp(4.))
                            .child(list),
                    ),
            )
            .with_priority(1)
        });
        div()
            .relative()
            .flex_none()
            .child(trigger)
            .child(self.select_place(&menu_id))
            .children(popup)
            .into_any_element()
    }

    /// Notes where a select stands, for the room its list has.
    fn select_place(&self, id: &SharedString) -> impl IntoElement + use<> {
        let (places, id) = (self.select_places.clone(), id.clone());
        gpui_kit::canvas(
            move |bounds, _, _| {
                places.borrow_mut().insert(id, bounds);
            },
            |_, (), _, _| {},
        )
        .absolute()
        .inset_0()
    }

    /// The rows of an open select, scrolled where the window has no room for all of them
    /// (`max-h-(--available-height)`).
    fn select_list(
        &self,
        id: &SharedString,
        rows: Vec<AnyElement>,
        highlighted: Option<usize>,
    ) -> impl IntoElement + use<> {
        let place = self.select_places.borrow().get(id).copied();
        let below = place.map_or(px(0.), |place| self.window_height.get() - place.bottom());
        let above = place.map_or(px(0.), |place| place.top());
        let room = below.max(above) - dp(9.) - px(2.);
        if self.menu_reveal.take()
            && let Some(row) = highlighted
        {
            self.select_scroll.scroll_to_item(row);
        }
        let list = div()
            .id(SharedString::from(format!("{id}-list")))
            .p_1()
            .when(room > px(60.), |list| list.max_h(room))
            .children(rows);
        widgets::nested_scroll(list, &self.select_scroll)
    }
}

impl SettingsView {
    /// The destructive confirm dialog (`dialogs.confirm`), running `then` on Confirm.
    pub fn confirm(
        &mut self,
        title: impl Into<SharedString>,
        description: impl Into<SharedString>,
        then: impl Fn(&mut SettingsView, &mut Context<SettingsView>) + 'static,
        cx: &mut Context<SettingsView>,
    ) {
        cx.emit(super::SettingsEvent::Confirm {
            title: title.into(),
            description: description.into(),
            answer: None,
            action: super::ConfirmAction::Run(std::rc::Rc::new(then)),
        });
    }

    /// [`Self::confirm`] with the answer's own words, for a step that destroys nothing.
    pub fn confirm_as(
        &mut self,
        title: impl Into<SharedString>,
        description: impl Into<SharedString>,
        answer: &'static str,
        then: impl Fn(&mut SettingsView, &mut Context<SettingsView>) + 'static,
        cx: &mut Context<SettingsView>,
    ) {
        cx.emit(super::SettingsEvent::Confirm {
            title: title.into(),
            description: description.into(),
            answer: Some(crate::dialog::Action {
                label: answer,
                destructive: false,
                small: false,
            }),
            action: super::ConfirmAction::Run(std::rc::Rc::new(then)),
        });
    }

    /// `text_field` stretched to its row (`w-full`), optionally masked (`SecretInput`) or mono.
    #[allow(clippy::too_many_arguments)]
    pub fn wide_text_field(
        &mut self,
        id: &str,
        value: &str,
        placeholder: &str,
        masked: bool,
        mono: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
        commit: impl Fn(&mut Self, String, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        let fresh = !self.inputs.contains_key(id);
        let input = self.bare_text_field(id, value, placeholder, window, cx, commit);
        if fresh
            && masked
            && let Some(state) = self.inputs.get(id).cloned()
        {
            state.update(cx, |state, cx| state.set_masked(true, window, cx));
        }
        widgets::field(theme_of(cx), None)
            .w_full()
            .flex_1()
            .min_w_0()
            .when(mono, |field| field.font_family(crate::prefs::mono_font()))
            .child(div().flex_1().min_w_0().child(input))
            .into_any_element()
    }

    /// `NumberField size="sm"` (`w-32`): minus, the value, plus; commits on blur, Enter or a step.
    #[allow(clippy::too_many_arguments)]
    pub fn number_stepper(
        &mut self,
        id: &str,
        value: i64,
        min: i64,
        step: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
        commit: impl Fn(&mut Self, i64, &mut Context<Self>) + Clone + 'static,
    ) -> AnyElement {
        let theme = theme_of(cx).clone();
        let field = self.unframed_field(id, &value.to_string(), "", window, cx, {
            let commit = commit.clone();
            move |this, text, cx| match text.trim().parse::<i64>() {
                Ok(next) => commit(this, next.max(min), cx),
                Err(_) => cx.notify(),
            }
        });
        let button = |suffix: &str, name: &'static str, next: i64, disabled: bool| {
            let commit = commit.clone();
            div()
                .id(SharedString::from(format!("{id}-{suffix}")))
                .flex()
                .items_center()
                .justify_center()
                .w(dp(34.))
                .h_full()
                .when(disabled, |button| button.opacity(0.64))
                .when(!disabled, |button| {
                    button
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| commit(this, next, cx)))
                })
                .child(crate::ui::icon(name, dp(16.), theme.foreground))
        };
        let minus = button("minus", "minus", (value - step).max(min), value <= min);
        let plus = button("plus", "plus", value + step, false);
        div()
            .flex()
            .flex_none()
            .items_center()
            .w(dp(128.))
            .h(dp(28.))
            .rounded(dp(8.))
            .border_1()
            .border_color(theme.input)
            .bg(widgets::field_bg(&theme))
            .child(minus)
            .child(div().flex_1().min_w_0().flex().child(field.text_center()))
            .child(plus)
            .into_any_element()
    }
}

/// The debug driver's `sched-*` verbs: open the task editor (new, from a template by index or
/// title, or on a task by title), the Deliveries dialog on a task, save, or close the dialog.
#[cfg_attr(not(automation), allow(dead_code))]
pub fn scheduled_automation(
    view: &mut SettingsView,
    verb: &str,
    rest: &str,
    cx: &mut Context<SettingsView>,
) -> Result<(), String> {
    let task = |view: &SettingsView| {
        let Some(super::Load::Ready(value)) = view.loaded(scheduled_tasks::KEY) else {
            return Err("scheduled tasks not loaded".to_owned());
        };
        value["tasks"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|task| task["title"].as_str() == Some(rest))
            .cloned()
            .ok_or_else(|| format!("no task titled {rest}"))
    };
    match verb {
        "new" => scheduled_editor::open(view, None, None, cx),
        "template" => {
            let index = rest
                .parse::<usize>()
                .ok()
                .or_else(|| scheduled_tasks::TEMPLATES.iter().position(|t| t.2 == rest))
                .ok_or("template <index|title>")?;
            scheduled_editor::open(view, None, Some(index), cx);
        }
        "edit" => {
            let task = task(view)?;
            scheduled_editor::open(view, Some(task), None, cx);
        }
        "deliveries" => {
            let task = task(view)?;
            scheduled_deliveries::open(view, task, cx);
        }
        "save" => scheduled_editor::save(view, cx),
        "close" => wizard::close(view, cx),
        _ => return Err(format!("unknown sched verb {verb}")),
    }
    Ok(())
}
